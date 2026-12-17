//! The cluster simulator (`docs/server-storage.md` section 12): 3 and 5
//! members, each a store on its own simulated disk, a simulated network
//! and a simulated clock, all in one thread from one seed, so that a
//! failing seed replays exactly.
//!
//! A schedule draws, step by step, one of: a member's next action
//! ([`Member::perform`]), the delivery of a message that is due, a tick of
//! the clock, a client's entry at the serving leader, a checkpoint, a view
//! taken and held, and a fault. The network delays, drops, repeats and
//! reorders messages, and splits the members in two for a while. The
//! faults are power losses between steps and in the middle of a disk call,
//! a process that stops with the cache kept, and failed writes and flushes:
//! faults after which a disk still holds what it flushed, as Raft assumes.
//! One schedule in three also draws, at a member's start, faults that
//! break it where the store can see it and the member is fenced (section
//! 7.5, [`World::injure`]): a copy of `state` damaged or unreadable, with
//! or without the log's tail after it damaged, cut short or missing, and
//! a place at the log's end that cannot be read. Never a flushed batch lost
//! with both copies of `state` whole and agreeing, which no store can see
//! (section 6.12).
//!
//! **What is committed** is the simulator's own record, taken from the
//! disks, not from any member's core: an entry of term `t` is committed
//! once a majority of the members have held term `t`'s chain through it
//! durable while `state` recorded term `t` on each (Raft's acknowledgement
//! in the entry's own term), as far as each was seen to hold it, up or
//! not, and so is every entry before it. After every step it checks
//! ([`Check`]):
//! - at most one leader per term;
//! - a leader decides an entry is committed only once the disks show it,
//!   and that it is the entry they show;
//! - a leader is elected only with every committed entry in its log;
//! - a leader never loses an entry of its own log while it leads;
//! - two logs that hold an entry of the same index and term hold the same
//!   entry, over the whole range they share, every entry of it readable;
//! - the committed position a member records is a committed entry;
//! - a member applies, and publishes, only committed entries, and every
//!   member's state after the same entry has the same root hashes, while
//!   running and while an open replays;
//! - a view shows only what is committed, and goes on reading the same;
//! - what a member sends agrees with its disk: its term, a vote it grants,
//!   the last entry a vote request gives, an acknowledgement within what
//!   its append checked, on that append's chain and no further than its
//!   durable entry;
//! - a vote goes only to a candidate that asked, with a log as up to date
//!   as the voter's, as the two disks say;
//! - a serving leader's term opens with an `empty` entry of its own,
//!   committed and published, and the leader of the newest term serves
//!   only with every entry committed before its term;
//! - on a healthy network, a follower of a stable leader reaches the
//!   leader's durable entry within a bound ([`World::watch_progress`]);
//! - every member starts from what the faults left, and every error a
//!   member's store returns follows a fault its disk injected during that
//!   very call: an operation the store refuses otherwise is a defect;
//! - a fenced member sends no vote or pre-vote grant and no
//!   acknowledgement, stands for nothing, leads nothing and serves nothing;
//!   an open that found a sign comes up fenced, and so does every later
//!   start of a member that came up fenced once;
//! - a member holds a copy of its leader's state only as the rule allows
//!   (offered by the leader it follows in its term, past its published
//!   entry); an install leaves on the disk every page of the installed
//!   trees checked, both copies of `state` with the marker at or after the
//!   installed entry, and a log that begins after it or holds it; a leader
//!   pins a state only for a member it reports behind that asks within the
//!   bound, and gives pages only from a state it pins and its log still
//!   reaches (section 7.5, "State, as built").
//!
//! At the end the faults stop and the network heals: the client writes at
//! every tick for a while ([`World::steady`]); every member must start,
//! one leader must serve, and every member must hold and publish
//! everything committed, a member behind the leader's base copying the
//! leader's state on the way and a member in repair leaving it (section
//! 7.5). With a majority fenced no leader can be elected, and only the
//! checks of every step are asked. Then a minority goes down for good, and
//! the rest must commit a new entry unless too few of them are free to
//! vote.
//!
//! `OM_STORE_SCALE=<n>` runs `n` times as many seeds, `OM_STORE_SEEDS=<n>`
//! seeds 0 to `n - 1` and `OM_STORE_SEEDS=<a>..<b>` seeds `a` to `b - 1`,
//! `OM_STORE_SEED=<s>` seed `s` alone; `OM_STORE_PLAIN` keeps of them only
//! the seeds whose schedules draw none of the faults that lead to repair.
//! The plant measurement takes `OM_PLANT=<name>[,<name>...]` to measure
//! those defects alone, and `OM_PLANT_LIST` to list each seed's verdict;
//! the cluster run takes `OM_STORE_LIST` to list each seed that ends with a
//! member fenced.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use super::*;
use crate::entry::{Change, FileEvent, Group, GroupPath, Step};
use crate::page::{Hash, TreeName};
use crate::sim::{Fates, Fault, Rates, Rng, Sim};
use crate::store::{self, View};
use crate::tree::Edit;

/// Small pieces, so that schedules cross segments, checkpoint and retire
/// the log.
const STORE: store::Config = store::Config {
    log: crate::log::Config {
        segment_size: 8 << 10,
        max_payload: 4 << 10,
    },
    pages: crate::pagefile::Config {
        cache_bytes: 1 << 20,
        dirty_budget: 96,
        reserve: 32,
        growth: 32,
    },
};

/// The disk faults drawn in this part: none breaks what a flush promised.
fn disk_rates() -> Rates {
    Rates {
        crash: 4_000,
        fail_flush: 5_000,
        fail_write: 5_000,
        writeback: 400,
        ..Rates::default()
    }
}

/// The disk faults counted as a member's: those that make a call fail.
fn disk_faults(sim: &Sim) -> u64 {
    sim.fired()
        .iter()
        .filter(|(f, _)| matches!(f, Fault::Crash | Fault::FailFlush | Fault::FailWrite))
        .map(|(_, n)| n)
        .sum()
}

/// The check a failure breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Check {
    /// Two leaders in one term.
    OneLeader,
    /// A leader decided an entry is committed before the disks show it.
    EarlyCommit,
    /// A leader was elected without a committed entry.
    Completeness,
    /// A leader lost an entry of its own log while it led.
    AppendOnly,
    /// Two logs hold different entries of the same index and term, or a
    /// committed entry reads differently in two places.
    LogMatching,
    /// The committed position a member recorded is not a committed entry.
    RecordedCommitted,
    /// A member applied or published an entry that is not committed.
    Published,
    /// Two members' states after the same entry differ.
    SameState,
    /// A held view no longer reads what it read.
    View,
    /// A store refused what its core asked, with no fault in that call.
    Refused,
    /// A member did not start, with no fault.
    Start,
    /// A member sent what its disk does not yet record: a term `state`
    /// does not hold, a vote it does not hold, an acknowledgement past the
    /// durable entry.
    DurableAnswer,
    /// A vote was granted to a candidate whose log is not as up to date as
    /// the voter's durable log, or ends before its committed position, as
    /// the two disks say.
    Grant,
    /// A leader served a client before its term's `empty` entry was
    /// committed and published, or, leading the newest term, before its
    /// state held every entry committed before its term.
    Serving,
    /// A follower that heard from a stable leader on a healthy network
    /// while writes went on did not reach the leader's durable end within
    /// the bound.
    Progress,
    /// In the steady phase, no leader was in office within the bound of the
    /// phase's start or of the last leader's fall; or a candidate's timer
    /// ran out while a grant of its vote was on its way, request and grant
    /// both sent under the opening election's delay, a network fast enough
    /// for them.
    Election,
    /// The cluster did not settle once the faults stopped.
    Settle,
    /// A fenced member (section 7.5) sent a vote grant, a pre-vote grant or
    /// an acknowledgement, answered an append of its own term otherwise
    /// than with `Fenced`, or took an entry.
    FenceAnswer,
    /// A member released its first message after a start that found a sign
    /// or came up fenced before both copies of its `state` held the repair.
    FenceRecorded,
    /// A fenced member stood for election, led or served.
    FenceStand,
    /// A member that was fenced at an earlier start came up unfenced: its
    /// repair did not outlast a restart or a crash.
    FenceKept,
    /// A member's open found a sign that it may have lost what it
    /// acknowledged, and the member came up unfenced.
    FenceFound,
    /// A member in repair stored an entry before both copies of its
    /// `state` recorded a known required end.
    FenceStore,
    /// A member in repair took an answer that gives its required end, the
    /// first or a lower one, and its core does not hold that end.
    FenceEnd,
    /// A member in repair cleared its record when section 7.5's rule for
    /// leaving does not hold, by the simulator's own record and the disks.
    FenceLeave,
    /// A member's open read a term below one its `state` recorded before.
    TermKept,
    /// A leader counted toward a commit more of a follower than the
    /// acknowledgements the follower sent it said.
    Counted,
    /// A member holds a copy of a state the rule does not allow (section
    /// 7.5, "State, as built"): not offered by the leader it follows in its
    /// term, or not past its published entry.
    StateTaken,
    /// An install left the disk otherwise than the rule says: a page of the
    /// installed trees that does not read back checked, root hashes that
    /// are not those of the committed state at the entry, a marker before
    /// the installed entry in a copy of `state`, or a log that neither
    /// begins after the installed entry nor holds it.
    Installed,
    /// A leader holds a pin the rule does not allow (for a member it does
    /// not report behind, or one that has not asked within the bound, or
    /// older than 64 election timeouts), or gives a state while its log no
    /// longer holds the entry after it.
    Pinned,
    /// A member's page file holds pages taken for a copy it no longer
    /// takes.
    CopyHeld,
}

/// A failed check, with what the simulator saw.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Failure {
    check: Check,
    text: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.check, self.text)
    }
}

type Outcome<T = ()> = Result<T, Failure>;

/// A schedule's settings.
#[derive(Clone, Copy, Debug)]
struct Setup {
    members: usize,
    steps: u64,
    plant: Option<Plant>,
    store: store::Config,
    /// The most entries and payload bytes an append carries, when the
    /// schedule does not draw them.
    batch: Option<(u64, u64)>,
}

/// What a run exercised.
#[derive(Clone, Debug, Default)]
struct Coverage {
    schedules: u64,
    steps: u64,
    /// Faults of every kind: messages dropped and repeated, splits, power
    /// losses, stops, and disk faults that made a call fail.
    faults: u64,
    elections: u64,
    highest_term: u64,
    restarts: u64,
    power_losses: u64,
    /// Of them, right after an answer.
    after_answer: u64,
    /// Splits that isolated a leader right after it sent entries.
    after_append: u64,
    stops: u64,
    disk_faults: u64,
    failed_opens: u64,
    splits: u64,
    sent: u64,
    dropped: u64,
    repeated: u64,
    /// Messages held back for several election timeouts.
    stalled: u64,
    delivered: u64,
    proposed: u64,
    /// Entries committed, by the simulator's own record.
    committed: u64,
    /// Entries applied on a member and compared with every other's.
    applied: u64,
    cuts: u64,
    checkpoints: u64,
    views: u64,
    groups_opened: u64,
    groups_left_open_at_an_election: u64,
    passed_over_state: u64,
    /// Ends with a minority down for good in which the rest committed a new
    /// entry.
    minority_progress: u64,
    /// Progress targets reached, and followers the disks confirmed behind
    /// or blocked while watched.
    progress_reached: u64,
    progress_excused: u64,
    /// Steady phases that closed with a verdict on every member.
    steady_judged: u64,
    /// In steady phases: the longest time without a leader in office, in
    /// ticks, and in tenths of an election attempt (the unit of
    /// [`World::election_deadline`]).
    leaderless_ticks: u64,
    leaderless_tenths: u64,
    /// Schedules in which one member ran with a smaller largest entry
    /// until the steady phase, and the size refusals sent.
    small_limit: u64,
    size_refusals: u64,
    /// Schedules that draw the faults that lead to repair, and those faults
    /// by kind: a copy of `state` damaged, or unreadable, at a start; with
    /// the log's tail damaged, cut short or missing its last batch; a place
    /// at the log's end that cannot be read.
    repair_schedules: u64,
    state_damaged: u64,
    state_unreadable: u64,
    tail_damaged: u64,
    tail_torn: u64,
    tail_missing: u64,
    end_unreadable: u64,
    /// Opens that found each sign (section 7.5), and that came up fenced.
    signs_lost_batch: u64,
    signs_unreadable_end: u64,
    fenced_opens: u64,
    /// `Fenced` answers sent.
    fenced_answers: u64,
    /// Members fenced when the cluster settled; ends in which a majority
    /// was fenced, so that no leader could be elected; and ends with a
    /// minority down for good in which the rest could not commit for the
    /// fences among them.
    fenced_at_end: u64,
    majority_fenced: u64,
    minority_fenced: u64,
    /// Ends with a minority down for good, judged: with the leader among
    /// them (an election follows), and without it (the fenced went down,
    /// as many as may).
    minority_leader_down: u64,
    minority_leader_kept: u64,
    /// Of the ends with a majority fenced, and of those that skipped the
    /// minority phase, the schedules that draw none of the faults that lead
    /// to repair (the crashes alone fenced them).
    majority_fenced_plain: u64,
    minority_fenced_plain: u64,
    /// Steady phases that opened with a majority fenced: no election.
    steady_skipped: u64,
    /// Leaving repair (section 7.5): requests for a required end sent,
    /// answers given; required ends recorded first, and lowered by a later
    /// answer; check points compared equal; clearings of the record, and
    /// those cut short; unreadable ends given up by a leader's cut; and
    /// members that left repair in a steady phase.
    end_requests: u64,
    end_answers: u64,
    ends_recorded: u64,
    ends_lowered: u64,
    compared: u64,
    left: u64,
    leaves_cut_short: u64,
    ends_given_up: u64,
    left_in_steady: u64,
    /// The faults drawn where a rule of leaving repair is at stake: power
    /// losses of a member in repair right after its request, before and
    /// after it records its required end, after the first entry it stores,
    /// before and after it clears its record; leaders cut off or stopped
    /// right after an answer; answers held back.
    repair_losses: u64,
    leaders_cut_after_answer: u64,
    answers_held: u64,
    /// Members in repair cut off with their leader right after asking.
    cut_with_leader: u64,
    /// Leaders cut off alone while a member in repair holds an end only
    /// they reach.
    cut_sole_holder: u64,
    /// Answers for a required end delivered to a member in repair that the
    /// rule does not allow: of an earlier term, and of an earlier start.
    answers_earlier_term: u64,
    answers_earlier_start: u64,
    /// Copies of a leader's state (section 7.5, "State, as built"): offers
    /// sent, copies begun, pages given, installs, members that left repair
    /// by one, pages damaged in flight, power losses of a member copying,
    /// and the most copies one leader held pinned at once.
    offers: u64,
    copies: u64,
    pages_given: u64,
    installs: u64,
    left_by_install: u64,
    page_damage: u64,
    /// The copy's messages damaged in flight ([`World::tamper`]), by kind;
    /// and the complete copies their members refused before the install
    /// wrote anything.
    damage: BTreeMap<&'static str, u64>,
    copies_refused: u64,
    /// Copies dropped as their table was taken, its digest not the
    /// offer's; and rows given the receiving member's own root of their
    /// name ([`World::own_root`]).
    digest_drops: u64,
    own_root_damage: u64,
    copy_losses: u64,
    pins_most: u64,
    /// Requests of a copy held back for three election timeouts, longer
    /// than a pin lasts unasked; and pins ended while their member was
    /// still behind (by those bounds, or its restart).
    wants_held: u64,
    pins_ended_behind: u64,
    /// Installs cut short by a power loss, placed or drawn, at one of their
    /// own disk calls, and the most disk calls an install took that was
    /// not; copies begun by a member whose own durable log reaches the
    /// offered entry; and deposed leaders' tails begun ([`Tail`]) and left
    /// behind.
    installs_cut_short: u64,
    install_calls_most: u64,
    copies_over_own_log: u64,
    tails: u64,
    tails_behind: u64,
    /// Installs that kept their member's log; and installs asked of a
    /// member whose committed position was at or past the state's entry,
    /// whatever they did (none: the core asks for an install only past
    /// its member's published entry, and a member publishes through its
    /// committed position in the step that records it).
    installs_kept_log: u64,
    installs_at_or_before_committed: u64,
}

impl Coverage {
    fn add(&mut self, o: &Coverage) {
        self.schedules += o.schedules;
        self.steps += o.steps;
        self.faults += o.faults;
        self.elections += o.elections;
        self.highest_term = self.highest_term.max(o.highest_term);
        self.restarts += o.restarts;
        self.power_losses += o.power_losses;
        self.after_answer += o.after_answer;
        self.after_append += o.after_append;
        self.stops += o.stops;
        self.disk_faults += o.disk_faults;
        self.failed_opens += o.failed_opens;
        self.splits += o.splits;
        self.sent += o.sent;
        self.dropped += o.dropped;
        self.repeated += o.repeated;
        self.stalled += o.stalled;
        self.delivered += o.delivered;
        self.proposed += o.proposed;
        self.committed += o.committed;
        self.applied += o.applied;
        self.cuts += o.cuts;
        self.checkpoints += o.checkpoints;
        self.views += o.views;
        self.groups_opened += o.groups_opened;
        self.groups_left_open_at_an_election += o.groups_left_open_at_an_election;
        self.passed_over_state += o.passed_over_state;
        self.minority_progress += o.minority_progress;
        self.progress_reached += o.progress_reached;
        self.progress_excused += o.progress_excused;
        self.steady_judged += o.steady_judged;
        self.leaderless_ticks = self.leaderless_ticks.max(o.leaderless_ticks);
        self.leaderless_tenths = self.leaderless_tenths.max(o.leaderless_tenths);
        self.small_limit += o.small_limit;
        self.size_refusals += o.size_refusals;
        self.repair_schedules += o.repair_schedules;
        self.state_damaged += o.state_damaged;
        self.state_unreadable += o.state_unreadable;
        self.tail_damaged += o.tail_damaged;
        self.tail_torn += o.tail_torn;
        self.tail_missing += o.tail_missing;
        self.end_unreadable += o.end_unreadable;
        self.signs_lost_batch += o.signs_lost_batch;
        self.signs_unreadable_end += o.signs_unreadable_end;
        self.fenced_opens += o.fenced_opens;
        self.fenced_answers += o.fenced_answers;
        self.fenced_at_end += o.fenced_at_end;
        self.majority_fenced += o.majority_fenced;
        self.minority_fenced += o.minority_fenced;
        self.minority_leader_down += o.minority_leader_down;
        self.minority_leader_kept += o.minority_leader_kept;
        self.majority_fenced_plain += o.majority_fenced_plain;
        self.minority_fenced_plain += o.minority_fenced_plain;
        self.steady_skipped += o.steady_skipped;
        self.end_requests += o.end_requests;
        self.end_answers += o.end_answers;
        self.ends_recorded += o.ends_recorded;
        self.ends_lowered += o.ends_lowered;
        self.compared += o.compared;
        self.left += o.left;
        self.leaves_cut_short += o.leaves_cut_short;
        self.ends_given_up += o.ends_given_up;
        self.left_in_steady += o.left_in_steady;
        self.repair_losses += o.repair_losses;
        self.leaders_cut_after_answer += o.leaders_cut_after_answer;
        self.answers_held += o.answers_held;
        self.cut_with_leader += o.cut_with_leader;
        self.cut_sole_holder += o.cut_sole_holder;
        self.answers_earlier_term += o.answers_earlier_term;
        self.answers_earlier_start += o.answers_earlier_start;
        self.offers += o.offers;
        self.copies += o.copies;
        self.pages_given += o.pages_given;
        self.installs += o.installs;
        self.left_by_install += o.left_by_install;
        self.page_damage += o.page_damage;
        for (kind, n) in &o.damage {
            *self.damage.entry(kind).or_default() += n;
        }
        self.copies_refused += o.copies_refused;
        self.digest_drops += o.digest_drops;
        self.own_root_damage += o.own_root_damage;
        self.copy_losses += o.copy_losses;
        self.pins_most = self.pins_most.max(o.pins_most);
        self.wants_held += o.wants_held;
        self.pins_ended_behind += o.pins_ended_behind;
        self.installs_cut_short += o.installs_cut_short;
        self.install_calls_most = self.install_calls_most.max(o.install_calls_most);
        self.copies_over_own_log += o.copies_over_own_log;
        self.tails += o.tails;
        self.tails_behind += o.tails_behind;
        self.installs_kept_log += o.installs_kept_log;
        self.installs_at_or_before_committed += o.installs_at_or_before_committed;
    }
}

struct Node {
    sim: Sim,
    member: Option<Member>,
    /// When a member that is down starts again.
    down_until: u64,
    seen_committed: u64,
    seen_published: u64,
    /// The durable entry when last checked: its index and hash.
    seen_durable: (u64, [u8; 32]),
    was_leader: bool,
    /// While it leads: its term and the durable entry it held when last
    /// checked, which it must still hold.
    lead_mark: Option<(u64, u64, [u8; 32])>,
    /// The last vote request delivered to it: from whom, in which term, the
    /// candidate's last entry.
    asked: Option<(ServerId, u64, Pos)>,
    /// The last append delivered to it.
    appended: Option<Appended>,
    /// The tick it last opened.
    up_since: u64,
    /// Whether the last vote or pre-vote request delivered to it went under
    /// the opening election's delay: its answer is the next it sends.
    answering: Option<bool>,
    /// In the opening election, the members whose pre-vote grant it last
    /// counted though grant or request did not go under that delay.
    unruled: BTreeSet<ServerId>,
    /// The tick of the first start at which it came up fenced or found a
    /// sign that it may have lost what it acknowledged (section 7.5): it
    /// is fenced at every start from then on, until it clears its record.
    fenced_at: Option<u64>,
    /// Its last clearing of its record was cut short by a fault: the next
    /// start may find it done or not.
    leave_cut_short: bool,
    /// The simulator's own required end for its repair since `fenced_at`:
    /// the lowest end of the answers delivered to it that the rule allows
    /// (section 7.5), judged by the simulator's record, not the member's.
    end_sim: Option<u64>,
    /// The highest term its `state` recorded, as an update that returned
    /// said: no start reads less (section 6.1).
    term_floor: u64,
    /// A place of its disk that fails every read, for its next start.
    bad: Option<(String, u64)>,
    /// The place the running member's disk fails to read, while it does:
    /// healed once the member's log changes (the place is then past a cut,
    /// and a write over it would remap it).
    bad_live: Option<Place>,
    /// Its log changed since it opened: it stored or cut something.
    wrote: bool,
    /// This start found a sign or came up fenced, and the member has not
    /// yet released a message since: its first must find the repair in
    /// both copies of `state`.
    first_fenced_message: bool,
    /// The last entry of its log when it opened: a fenced member takes no
    /// entry.
    last_at_open: u64,
    /// The last message it sent was an acknowledgement: a fault at its next
    /// start is drawn more often, where a lost write matters.
    acked: bool,
}

/// The simulator's own record (module docs): the committed entries, entry
/// `i` at `[i - 1]` with its term and hash; for each term, the one chain of
/// that term's entries seen on any disk (one leader makes them), by index;
/// for each member and term, how far it held that chain durable while
/// `state` recorded that term, which stays evidence when the member is
/// down later; the root hashes of the state after each applied entry; the
/// leader of each term.
#[derive(Default)]
struct Oracle {
    committed: Vec<(u64, [u8; 32])>,
    chains: BTreeMap<u64, BTreeMap<u64, [u8; 32]>>,
    /// Each term's first entry seen on any disk, its index and kind: the
    /// leader's opening entry, kept after logs retire it.
    opening: BTreeMap<u64, (u64, u16)>,
    /// The payload size of each entry read, by index and hash: what a
    /// refusal for size is checked against once logs retire the entry.
    sizes: BTreeMap<(u64, [u8; 32]), u64>,
    held: Vec<BTreeMap<u64, u64>>,
    roots: BTreeMap<u64, Vec<(TreeName, Hash)>>,
    leaders: BTreeMap<u64, ServerId>,
    /// For each term, the log of its leader as its disk held it while it
    /// led: the hash of each entry from its base when first seen leading
    /// through its durable entry, by index (the leave check's knowledge of
    /// the current term's leader's log, section 7.5).
    lead_logs: BTreeMap<u64, BTreeMap<u64, [u8; 32]>>,
}

impl Oracle {
    fn max(&self) -> u64 {
        self.committed.len() as u64
    }

    fn hash(&self, index: u64) -> Option<[u8; 32]> {
        index
            .checked_sub(1)
            .and_then(|i| self.committed.get(i as usize))
            .map(|e| e.1)
    }
}

/// The client: entries for the serving leader, made against its published
/// state and what it gave it since it began to serve.
#[derive(Default)]
struct Client {
    leader: Option<(ServerId, u64)>,
    /// The groups it opened at that leader and has not closed.
    groups: Vec<(u64, u64)>,
    names: u64,
}

/// A phase of a schedule: the weight of a fault among the events; one
/// message in so many dropped and repeated (0: none); the most ticks a
/// message is delayed.
#[derive(Clone, Copy, Debug)]
struct Storm {
    weight: u64,
    drop: u32,
    repeat: u32,
    delay: u64,
}

const STORMS: [Storm; 4] = [
    Storm {
        weight: 0,
        drop: 0,
        repeat: 0,
        delay: 1,
    },
    Storm {
        weight: 1,
        drop: 30,
        repeat: 40,
        delay: 3,
    },
    Storm {
        weight: 2,
        drop: 12,
        repeat: 20,
        delay: 5,
    },
    Storm {
        weight: 5,
        drop: 6,
        repeat: 10,
        delay: 8,
    },
];

/// [`World::acks`]: by leader, its term and start, follower and the
/// follower's start, the highest entry acknowledged.
type Acks = BTreeMap<(usize, u64, u64, ServerId, u64), u64>;

/// A place of a disk that fails every read, shared with the file system
/// that fails it.
type Place = Arc<std::sync::Mutex<Option<(String, u64)>>>;

/// An append as a member took it: from whom, what it repeats, the entry
/// it named, and its entries' indexes and hashes.
type Appended = (ServerId, Echo, Pos, Vec<(u64, [u8; 32])>);

/// A follower watched for progress: since which tick, the leader's durable
/// entry then (its target), the deadline ([`World::deadline`]), fixed when
/// the target is armed, and which leader in which term.
type Watch = (u64, u64, u64, usize, u64);

/// The history the experiment review's P1-2 needs, brought about step by
/// step in the schedules that draw it: a serving leader `l` and one
/// follower `f` cut off together, the follower's acknowledgements held
/// back; the rest elect a leader, and the split heals so that it cuts
/// `l`'s entries; then `l`, `f` and one third member are cut off from that
/// leader and the fifth member, until `l` leads again with that one real
/// follower and has sent to `f`; then the held acknowledgements arrive.
/// Each stage gives up after a while.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Return {
    Idle,
    /// `l` and `f` apart from the rest, `l` of term `term`.
    Apart {
        l: usize,
        f: usize,
        term: u64,
        since: u64,
    },
    /// The split healed; `other` leads the rest.
    Cut {
        l: usize,
        f: usize,
        other: usize,
        since: u64,
    },
    /// `l`, `f` and a third member `z` apart from the rest, so that `l`
    /// can lead with one real follower; a `z` that leads is swapped for the
    /// fifth member.
    Elect {
        l: usize,
        f: usize,
        z: usize,
        after: u64,
        since: u64,
    },
}

/// A deposed leader's own tail (section 7.5, "State, as built"): a
/// serving leader `l` cut off alone writes `own` entries past `from` that
/// no one else holds, while the rest elect a leader, commit and checkpoint
/// until that leader's log begins past `from`; then the split heals and
/// `l` comes back behind, its own log past the state it is offered (the
/// shape of #1896's first review, finding 1). Gives up after a while.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tail {
    Idle,
    Writing {
        l: usize,
        from: u64,
        own: u64,
        since: u64,
    },
}

/// The disk calls after an install begins among which the simulator places
/// a crash, half the time each: most installs of its states take fewer
/// than 64, one that discards a long log of its own up to 180 (the most
/// seen over the default run's 240 seeds, `install_calls_most`).
const INSTALL_CALLS: [u64; 2] = [64, 256];

/// A state a member installed: the member, the entry, its trees.
type InstalledState = (usize, u64, Vec<(TreeName, Hash)>);

struct World {
    seed: u64,
    setup: Setup,
    /// The most entries and bytes an append carries, drawn for the
    /// schedule: one entry sends a new leader's entries of earlier terms on
    /// their own.
    batch: (u64, u64),
    /// The election timeout and heartbeat in ticks, drawn for the
    /// schedule: a short timeout has candidates stand in the same term.
    timing: (u64, u64),
    /// Whether the schedule churns leaders.
    churn: bool,
    /// Whether the network lags: one message delivered a step whatever is
    /// due, so that deliveries fall behind their time.
    lag: bool,
    /// Whether the schedule makes leaders return (five members,
    /// [`Return`]).
    ret: bool,
    /// Where the returning-leader history stands.
    back: Return,
    /// The draws of copies' faults (a crash inside an install, a deposed
    /// leader's own tail), from a stream of their own, so that the other
    /// schedules are the ones they would be without them; the step at
    /// which a deposed leader's tail is begun, if the schedule draws one;
    /// and where it stands.
    draws: Rng,
    tail_at: Option<u64>,
    tail: Tail,
    /// The next entry is the tail's, written to the leader cut off.
    tail_write: bool,
    /// A follower's acknowledgements held back meanwhile.
    held: Vec<Message>,
    /// For each member, while the network is healthy and a leader stable
    /// ([`World::watch_progress`]).
    watch: Vec<Option<Watch>>,
    /// Whether the client writes at every tick of [`World::run_until`].
    writing: bool,
    /// At the close of the steady phase, the members whose armed progress
    /// target still awaits its verdict; and whether one was dropped
    /// without one.
    closing: Option<Vec<bool>>,
    /// In the steady phase, since when no leader has been in office.
    leaderless: Option<u64>,
    /// The steady phase's opening election is under way: every message
    /// takes [`World::electing_delay`] ticks.
    electing: bool,
    /// The messages in flight sent under that delay, by number: an answer
    /// to a vote or pre-vote request only when the request went under it
    /// too.
    opening: BTreeSet<u64>,
    /// The campaigns (candidate and term) that stood in the opening
    /// election on pre-vote grants that each went, request and answer,
    /// under its delay: the only ones whose win ends it.
    ruled: BTreeSet<(ServerId, u64)>,
    /// The member that runs with a smaller largest entry until the steady
    /// phase, when it starts again with the cluster's (an operator's
    /// mistake and its correction, section 7.1).
    small: Option<usize>,
    /// Whether the schedule draws the faults that lead to repair (section
    /// 7.5), at a member's start, from a stream of its own.
    repair: Option<Rng>,
    /// Whether the checks of the fence are made: not with the fence planted
    /// away, where the checks of consensus must find what it costs.
    judge_fence: bool,
    /// A fixed schedule's fault: the next answer of a copy that carries a
    /// page below a root has that page damaged as it is sent.
    damage_give: bool,
    /// In one schedule in two, while faults are drawn, the messages of
    /// copies damaged in flight ([`World::tamper`]). Drawn from a stream
    /// of its own, so that the other schedules are the ones they would be
    /// without it; the member must never install a state other than the
    /// one its leader pinned, nor elect on one.
    tamper: Option<Rng>,
    /// A fixed schedule's fault: the next answer of a copy that carries
    /// rows has the first row whose name its member holds under another
    /// root given that member's own root's hash ([`World::own_root`]).
    own_root_rows: bool,
    /// A fixed schedule's fault: the next answer of a copy whose rows begin
    /// at the table's first is damaged as it is sent, once ([`RowDamage`]).
    row_damage: Option<RowDamage>,
    /// A fixed schedule's fault: the next answer of a copy that carries
    /// rows is held back here, for the schedule to deliver when it will.
    hold_rows: bool,
    held_give: Option<Message>,
    /// A fixed schedule's fault: every request of a copy is lost.
    lose_wants: bool,
    /// A fixed schedule's record of every request of a copy sent, as it
    /// left: the member, the copy's number, what it asked.
    wants_sent: Option<Vec<(usize, u64, crate::copy::Want)>>,
    /// A fixed schedule's pin, scaled ([`Config::pin_timeouts`]).
    pin_timeouts: Option<u64>,
    /// The table of each checkpoint a leader pinned for a copy, by its
    /// entry's index, as the leader's disk holds it: what a member that
    /// installs the state at that entry must hold (section 7.5, "State, as
    /// built").
    tables: BTreeMap<u64, Vec<(TreeName, Hash)>>,
    /// Each state a member installed: the member, the entry, its trees.
    installed: Vec<InstalledState>,
    /// The latest answers of copies sent to each member, as they left the
    /// leader: what the drawn damage replays and mixes ([`World::tamper`]).
    gives_sent: BTreeMap<usize, VecDeque<Message>>,
    /// A fixed schedule's fault: every answer of a copy is lost.
    lose_gives: bool,
    /// A fixed schedule's fault: every answer of a copy is delivered this
    /// many ticks late.
    delay_gives: u64,
    /// Answers for a required end held back until their member has taken a
    /// higher term than theirs, or until a tick.
    held_answers: Vec<(u64, Message)>,
    /// The highest entry an acknowledgement said a follower held, by the
    /// member it was delivered to, that member's term and start the
    /// acknowledgement repeats, the follower and its start: only an
    /// acknowledgement of the leader's own term and start, from the
    /// follower's latest start the leader heard, can count, so a leader
    /// counts no more of a follower than those said. Lifetime maxima per
    /// pair would let a wrong count hide below an older acknowledgement.
    acks: Acks,
    /// Power losses right after a member answered a vote or an append,
    /// the window in which the answer must already be durable.
    after_answer: u64,
    /// Splits that left a leader alone right after it sent entries.
    after_append: u64,
    rng: Rng,
    now: u64,
    step: u64,
    nodes: Vec<Node>,
    ids: Vec<ServerId>,
    /// Messages in flight: when due, a number for order, the message.
    flight: Vec<(u64, u64, Message)>,
    seq: u64,
    /// The members on each side of a split, and when it heals.
    split: Option<(Vec<bool>, u64)>,
    faults: bool,
    /// How stormy the current phase is.
    storm: Storm,
    oracle: Oracle,
    client: Client,
    views: Vec<(usize, View)>,
    cov: Coverage,
}

impl World {
    fn new(seed: u64, setup: Setup) -> Outcome<World> {
        let mut sims = Vec::new();
        let mut ids = Vec::new();
        for i in 0..setup.members {
            let sim = Sim::new(seed.wrapping_mul(31).wrapping_add(i as u64 + 1));
            let fs: Arc<dyn crate::sys::Fs> = Arc::new(sim.fs());
            let id = Store::create_member(fs, &sim.random(), setup.store).map_err(|e| Failure {
                check: Check::Start,
                text: format!("member {i} was not made: {e}"),
            })?;
            sims.push(sim);
            ids.push(id);
        }
        // One schedule in five gives one member a smaller largest entry
        // until the steady phase. Drawn from a stream of its own, so that
        // the other schedules are the ones they would be without it.
        let small = {
            let mut r = Rng::stream(seed, 11);
            r.one_in(5).then(|| r.below(setup.members as u64) as usize)
        };
        // One schedule in three draws the faults that lead to repair, from
        // a stream of its own, so that the others are the schedules they
        // would be without them.
        let repair = draws_repair(seed).then(|| Rng::stream(seed, 14));
        // One schedule in three leaves a deposed leader behind with a tail
        // of its own, begun at a step drawn in the first three quarters.
        let mut draws = Rng::stream(seed, 17);
        let tail_at = draws
            .one_in(3)
            .then(|| draws.below((setup.steps * 3 / 4).max(1)));
        let mut rng = Rng::stream(seed, 7);
        // One schedule in three churns leaders: short timeouts, one entry
        // an append, and new leaders often cut off (Raft's figure 8).
        let churn = rng.one_in(3);
        // One schedule in six on a network that lags on purpose.
        let lag = rng.one_in(6);
        let ret = setup.members >= 5 && rng.one_in(2);
        let (batch, timing) = if churn {
            (1, (4, 1))
        } else {
            (
                [1, 2, 3, 8][rng.below(4) as usize],
                [(4, 1), (10, 3), (16, 4)][rng.below(3) as usize],
            )
        };
        let mut w = World {
            seed,
            setup,
            batch: setup.batch.unwrap_or((batch, 16 << 10)),
            timing,
            churn,
            lag,
            ret,
            back: Return::Idle,
            draws,
            tail_at,
            tail: Tail::Idle,
            tail_write: false,
            held: Vec::new(),
            watch: vec![None; setup.members],
            writing: false,
            closing: None,
            leaderless: None,
            electing: false,
            opening: BTreeSet::new(),
            ruled: BTreeSet::new(),
            small,
            judge_fence: setup.plant != Some(Plant::Unfenced),
            damage_give: false,
            tamper: {
                let mut r = Rng::stream(seed, 19);
                r.one_in(2).then_some(r)
            },
            own_root_rows: false,
            row_damage: None,
            hold_rows: false,
            held_give: None,
            lose_wants: false,
            wants_sent: None,
            pin_timeouts: None,
            tables: BTreeMap::new(),
            installed: Vec::new(),
            gives_sent: BTreeMap::new(),
            lose_gives: false,
            delay_gives: 0,
            cov: Coverage {
                repair_schedules: u64::from(repair.is_some()),
                ..Coverage::default()
            },
            repair,
            acks: BTreeMap::new(),
            held_answers: Vec::new(),
            after_answer: 0,
            after_append: 0,
            rng,
            now: 0,
            step: 0,
            nodes: Vec::new(),
            ids: ids.clone(),
            flight: Vec::new(),
            seq: 0,
            split: None,
            faults: true,
            storm: STORMS[0],
            oracle: Oracle {
                held: vec![BTreeMap::new(); setup.members],
                ..Oracle::default()
            },
            client: Client::default(),
            views: Vec::new(),
        };
        for (i, sim) in sims.into_iter().enumerate() {
            let fs: Arc<dyn crate::sys::Fs> = Arc::new(sim.fs());
            let (member, _) = Member::open(fs, setup.store, w.config(i))
                .map_err(|e| w.fail(Check::Start, format!("member {i} did not start: {e}")))?;
            sim.set_rates(disk_rates());
            w.nodes.push(Node {
                sim,
                member: Some(member),
                down_until: 0,
                seen_committed: 0,
                seen_published: 0,
                seen_durable: (0, [0; 32]),
                was_leader: false,
                lead_mark: None,
                asked: None,
                appended: None,
                up_since: 0,
                answering: None,
                unruled: BTreeSet::new(),
                fenced_at: None,
                leave_cut_short: false,
                end_sim: None,
                term_floor: 0,
                bad: None,
                bad_live: None,
                wrote: false,
                first_fenced_message: false,
                last_at_open: 0,
                acked: false,
            });
        }
        Ok(w)
    }

    fn config(&self, i: usize) -> Config {
        Config {
            pin_timeouts: self.pin_timeouts,
            me: self.ids[i],
            members: self.ids.clone(),
            election: self.timing.0,
            heartbeat: self.timing.1,
            batch: self.batch.0,
            batch_bytes: self.batch.1,
            max_entry: if self.small == Some(i) {
                SMALL_ENTRY
            } else {
                u64::from(self.setup.store.log.max_payload)
            },
            seed: self.seed,
            plant: self.setup.plant,
        }
    }

    fn fail(&self, check: Check, what: impl std::fmt::Display) -> Failure {
        Failure {
            check,
            text: format!(
                "seed {} ({} members), step {}, tick {}: {what}",
                self.seed, self.setup.members, self.step, self.now
            ),
        }
    }

    /// Runs `f` on member `i` with its disk's faults off: the checks read,
    /// and must neither fail nor change what the disk draws next
    /// differently from one run to the next.
    fn quiet<T>(&self, i: usize, f: impl FnOnce(&Member) -> T) -> Option<T> {
        let node = &self.nodes[i];
        let member = node.member.as_ref()?;
        node.sim.set_rates(Rates::default());
        let out = f(member);
        if self.faults {
            node.sim.set_rates(disk_rates());
        }
        Some(out)
    }

    fn up(&self) -> Vec<usize> {
        (0..self.nodes.len())
            .filter(|i| self.nodes[*i].member.is_some())
            .collect()
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.rng.below(items.len() as u64) as usize]
    }

    fn run(&mut self) -> Outcome {
        while self.step < self.setup.steps {
            self.step += 1;
            self.one_step()?;
        }
        self.steady()?;
        self.settle()?;
        self.check_states_at_end()
    }

    /// Member `i`'s state as it opens, at its published entry: the
    /// checkpoint a leader pinned there, where one did, and the state a
    /// member held right after applying that entry. An install the open
    /// finished is judged here.
    fn check_state_at_open(&mut self, i: usize) -> Outcome {
        let m = self.nodes[i].member.as_ref().unwrap();
        let index = m.core.published();
        let roots = m.store.root_hashes();
        self.check_installed_roots(i, index, &roots)?;
        if self
            .oracle
            .roots
            .get(&index)
            .is_some_and(|known| *known != roots)
        {
            return Err(self.fail(
                Check::SameState,
                format!(
                    "member {i}'s state at its published entry {index}, as it opened, has other \
                     root hashes than a member's that applied it"
                ),
            ));
        }
        Ok(())
    }

    /// At the end of a schedule: every member up holds, at its published
    /// entry, the root hashes a member held right after applying that
    /// entry; and every state a member installed was the checkpoint its
    /// leader pinned at that entry, tree by tree ([`World::check_installed_roots`]).
    fn check_states_at_end(&mut self) -> Outcome {
        for i in self.up() {
            let m = self.nodes[i].member.as_ref().unwrap();
            let index = m.core.published();
            let roots = m.store.root_hashes();
            if self
                .oracle
                .roots
                .get(&index)
                .is_some_and(|known| *known != roots)
            {
                return Err(self.fail(
                    Check::SameState,
                    format!(
                        "member {i}'s state at its published entry {index}, at the end, has \
                         other root hashes than a member's that applied it"
                    ),
                ));
            }
        }
        for (i, at, roots) in self.installed.clone() {
            self.check_installed_roots(i, at, &roots)?;
        }
        Ok(())
    }

    /// The faults stop and every member starts, and the client goes on
    /// writing at every tick for `20 * election` ticks, on a network that
    /// drops nothing and delays every message by one or two ticks: the
    /// progress watch holds every follower to the leader's durable end
    /// while the writes go on ([`World::watch_progress`]).
    fn steady(&mut self) -> Outcome {
        self.calm();
        for i in 0..self.nodes.len() {
            if self.nodes[i].member.is_none() {
                self.open(i)?;
            }
        }
        // With a majority fenced no leader can be elected (section 7.5):
        // the phase has nothing to judge but what every step checks.
        if self.majority_fenced(&self.up()) {
            self.cov.steady_judged += 1;
            self.cov.steady_skipped += 1;
            return Ok(());
        }
        self.writing = true;
        self.leaderless = None;
        let election = self.timing.0;
        // It opens with an election: every member that believes it leads
        // stops and starts again (one deposed that has not heard yet too),
        // and until a leader is in office whose whole campaign, pre-vote
        // and vote, ran after this, every message takes the same time, a
        // vote's round trip less than the shortest timeout. A campaign
        // that counts anything of the faults' network (a vote asked
        // before, a pre-vote grant asked or answered before, which a
        // pre-vote asked again for the same round still counts) may still
        // win: that leader stops and starts again too
        // ([`World::watch_election`]). The election check bounds it.
        let leaders: Vec<usize> = self
            .up()
            .into_iter()
            .filter(|i| self.core_of(*i).role() == Role::Leader)
            .collect();
        for l in leaders {
            self.restart(l)?;
        }
        // The grants a pre-candidate counted before.
        for i in self.up() {
            let core = self.core_of(i);
            let mut before = BTreeSet::new();
            if core.role() == Role::PreCandidate {
                before = core.grants.clone();
                before.remove(&self.ids[i]);
            }
            self.nodes[i].unruled = before;
        }
        self.opening.clear();
        self.ruled.clear();
        self.electing = true;
        self.run_until(1000 * election, |w| !w.electing)?;
        // The member given a smaller largest entry keeps it a while under
        // that leader, which reports it blocked, then starts again with the
        // cluster's (the operator's mistake and its correction).
        if let Some(m) = self.small {
            self.run_until(5 * election, |_| false)?;
            self.small = None;
            self.cov.small_limit += 1;
            self.restart(m)?;
        }
        self.run_until(20 * election, |_| false)?;
        // The close: the writes go on until every member has a verdict
        // under a leader in office, a target reached or the disks
        // confirming it behind or blocked. The election and progress
        // deadlines bound it; the cap only guards the loop.
        self.closing = Some(vec![true; self.nodes.len()]);
        let done = |w: &World| w.closing.as_ref().is_some_and(|p| !p.contains(&true));
        let closed = self.run_until(1000 * election, done)?;
        self.closing = None;
        if !closed {
            return Err(self.fail(
                Check::Progress,
                "the steady phase did not close: a member never had its verdict",
            ));
        }
        self.cov.steady_judged += 1;
        self.writing = false;
        self.leaderless = None;
        Ok(())
    }

    /// Member `i` stops and starts again, with no fault.
    fn restart(&mut self, i: usize) -> Outcome {
        self.nodes[i].member = None;
        self.nodes[i].down_until = self.now;
        self.open(i)
    }

    /// In the steady phase, a leader is in office (a leader of the highest
    /// term any member has) within [`World::election_deadline`] ticks of
    /// the phase's start and of the last leader's fall.
    fn watch_election(&mut self) -> Outcome {
        if !self.writing {
            self.leaderless = None;
            return Ok(());
        }
        let up = self.up();
        if let Some(l) = in_office(up.iter().map(|i| (*i, self.core_of(*i)))) {
            if let Some(since) = self.leaderless.take() {
                let spell = self.now - since;
                self.cov.leaderless_ticks = self.cov.leaderless_ticks.max(spell);
                let tenths = spell * 10 / attempt_ticks(self.timing.0);
                self.cov.leaderless_tenths = self.cov.leaderless_tenths.max(tenths);
            }
            if self.electing && !self.ruled.contains(&(self.ids[l], self.core_of(l).term())) {
                // Elected by a campaign that counted something of the
                // faults' network, not under the opening election's delay:
                // it stops and starts again, a leader's fall, and the
                // election goes on.
                return self.restart(l);
            }
            self.electing = false;
            return Ok(());
        }
        let since = *self.leaderless.get_or_insert(self.now);
        let deadline = self.election_deadline();
        if self.now - since > deadline {
            let state: Vec<String> = up
                .iter()
                .map(|i| {
                    let c = self.core_of(*i);
                    format!("{i}: {:?} t{} last {:?}", c.role(), c.term(), c.last())
                })
                .collect();
            return Err(self.fail(
                Check::Election,
                format!(
                    "no leader in office for {} ticks on a healthy network since tick {since}, \
                     past the bound of {deadline}: {state:?}",
                    self.now - since
                ),
            ));
        }
        Ok(())
    }

    /// How long an election may take in the steady phase, by the members
    /// free of a repair ([`election_bound`], measured). Randomized timeouts
    /// make split votes rare in a full cluster but not impossible, and
    /// frequent with no voter to spare.
    fn election_deadline(&self) -> u64 {
        let voters = (0..self.nodes.len())
            .filter(|i| !self.fenced_on_disk(*i))
            .count();
        election_bound(self.timing.0, self.nodes.len(), voters)
    }

    /// The delay of every message during the steady phase's opening
    /// election: as long as it may be for a vote's round trip to take
    /// fewer ticks than the shortest timeout (section 7.1), so that a
    /// candidate's timer never runs out before its vote's answers arrive.
    fn electing_delay(&self) -> u64 {
        ((self.timing.0 - 1) / 2).max(1)
    }

    fn one_step(&mut self) -> Outcome {
        if self.step % 500 == 1 {
            // Calm phases let leaders commit; stormy ones break them.
            // Calm two phases in five.
            self.storm = STORMS[self.rng.below(5).saturating_sub(1) as usize];
        }
        let busy: Vec<usize> = self
            .up()
            .into_iter()
            .filter(|i| !self.nodes[*i].member.as_ref().unwrap().idle())
            .collect();
        let due = self.flight.iter().any(|f| f.0 <= self.now);
        // Work is done many times faster than the clock ticks: a message
        // and the actions it leads to take a fraction of a tick.
        let mut events: Vec<(u8, u64)> = vec![(b't', 50), (b'p', 100), (b'c', 5), (b'v', 10)];
        // The work keeps up with the clock: weights grow with the members
        // busy and the messages due, but on a lagging network.
        let due_count = self.flight.iter().filter(|f| f.0 <= self.now).count() as u64;
        let (work, deliveries) = if self.lag {
            (400, 300)
        } else {
            (400 * busy.len() as u64, 300 * due_count)
        };
        if !busy.is_empty() {
            events.push((b'a', work));
        }
        if due {
            events.push((b'd', deliveries));
        }
        if self.faults && self.storm.weight > 0 {
            events.push((b'f', self.storm.weight));
        }
        let total: u64 = events.iter().map(|e| e.1).sum();
        let mut at = self.rng.below(total);
        let mut event = events[0].0;
        for (e, weight) in events {
            if at < weight {
                event = e;
                break;
            }
            at -= weight;
        }
        match event {
            b'a' => {
                let i = self.pick(&busy);
                self.act(i)
            }
            b'd' => self.deliver_one(),
            b't' => self.tick(),
            b'p' => self.propose(),
            b'c' => {
                let up = self.up();
                if up.is_empty() {
                    return Ok(());
                }
                let i = self.pick(&up);
                self.checkpoint(i)
            }
            b'v' => self.view(),
            _ => self.fault(),
        }?;
        if self.ret && self.faults {
            self.steer();
        }
        if self.faults {
            self.steer_tail()?;
        }
        Ok(())
    }

    /// Member `i` does its next action.
    fn act(&mut self, i: usize) -> Outcome {
        let before = disk_faults(&self.nodes[i].sim);
        let member = self.nodes[i].member.as_mut().unwrap();
        let front = member.queue.front().cloned();
        let cut = matches!(front, Some(Action::Cut { .. }));
        let in_repair = member.core.repair().is_some();
        let unreadable = member.store.log_ends_unreadable();
        let recorded = member.store.repair_record();
        let wrote = self.nodes[i].wrote;
        // A power loss right before a member in repair records its required
        // end or clears its record: a rule of leaving repair at stake.
        let at_stake = matches!(front, Some(Action::RecordEnd(_) | Action::Leave));
        if self.faults && at_stake && self.rng.one_in(8) {
            self.repair_loss(i);
            return Ok(());
        }
        // A power loss of a member copying its leader's state, right before
        // it takes an answer (one in thirty) or installs (one in four), and
        // of a leader right before it gives one (one in thirty): either side
        // part way (section 7.5, "State, as built").
        let odds = match front {
            Some(Action::Install) => 4,
            Some(Action::TakeState(_) | Action::GiveState { .. }) => 30,
            _ => 0,
        };
        if self.faults && odds > 0 && self.rng.one_in(odds) {
            self.nodes[i].sim.crash(Fates::Drawn);
            self.nodes[i].member = None;
            self.nodes[i].down_until = self.now + 1 + self.rng.below(6);
            self.cov.power_losses += 1;
            self.cov.copy_losses += 1;
            self.cov.faults += 1;
            return Ok(());
        }
        // And one in two of the installs that go ahead loses power at one
        // of its own disk calls, drawn from a stream of its own: the install
        // cut short at any of its steps (section 6.8 of the format), and the
        // next start must come up on the old state or the new one. A crash
        // placed past the install's last call is taken back.
        let install_from = self.nodes[i].sim.steps();
        let inside = self.faults && matches!(front, Some(Action::Install)) && self.draws.one_in(2);
        if inside {
            let span = INSTALL_CALLS[self.draws.below(2) as usize];
            let at = install_from + 1 + self.draws.below(span);
            self.nodes[i].sim.place(at, Fault::Crash);
        }
        if matches!(front, Some(Action::Leave)) {
            self.check_leave(i)?;
        }
        if matches!(front, Some(Action::Install)) {
            let committed = self.nodes[i]
                .member
                .as_ref()
                .unwrap()
                .store
                .committed_position();
            if self
                .core_of(i)
                .receiving()
                .is_some_and(|r| r.at.index <= committed)
            {
                self.cov.installs_at_or_before_committed += 1;
            }
        }
        let member = self.nodes[i].member.as_mut().unwrap();
        let refused = member.store.copy_refusals().len();
        let dropped = member.store.copy_drops().len();
        let result = member.perform();
        if let Some(member) = self.nodes[i].member.as_ref() {
            if member.store.copy_refusals().len() > refused {
                self.cov.copies_refused += 1;
            }
            let drops = member.store.copy_drops();
            if drops.len() > dropped
                && drops[dropped..]
                    .iter()
                    .any(|d| d == crate::copy::TABLE_DIFFERS)
            {
                self.cov.digest_drops += 1;
            }
        }
        if matches!(front, Some(Action::Install)) {
            let sim = &self.nodes[i].sim;
            // The crash placed for the install is taken back whatever
            // ended it, another fault included: left placed, it would fire
            // at a later call, a check's own reads among them (seed
            // 9002846).
            if inside {
                sim.unplace(Fault::Crash);
            }
            if sim.halted() {
                self.cov.installs_cut_short += 1;
                if inside {
                    self.cov.power_losses += 1;
                    self.cov.copy_losses += 1;
                    self.cov.faults += 1;
                }
            } else {
                let calls = sim.steps() - install_from;
                self.cov.install_calls_most = self.cov.install_calls_most.max(calls);
            }
        }
        if let Ok(Some(done)) = &result {
            if let (Some(Action::GiveState { to, copy, .. }), Some(m)) = (&front, &done.sent) {
                self.check_give(i, *to, *copy, m)?;
            }
        }
        let installed = match &result {
            Ok(Some(done)) => done.installed,
            _ => None,
        };
        if matches!(front, Some(Action::BeginCopy { .. })) {
            if let Some(r) = self.core_of(i).receiving() {
                self.cov.copies += 1;
                let durable = self.nodes[i]
                    .member
                    .as_ref()
                    .unwrap()
                    .store
                    .durable_entry()
                    .0;
                if durable >= r.at.index {
                    self.cov.copies_over_own_log += 1;
                }
            }
        }
        if let Some(Action::Unpin(Some(to))) = &front {
            if self.core_of(i).behind().contains(to) {
                self.cov.pins_ended_behind += 1;
            }
        }
        if result.is_ok() {
            self.performed(i, front.as_ref(), in_repair, unreadable, recorded);
            // A clearing that returned has cleared both copies on the device.
            let cleared = self
                .state_copies(i)
                .iter()
                .all(|c| c.is_some_and(|v| v.repair.is_none()));
            if self.judge_fence && matches!(front, Some(Action::Leave)) && !cleared {
                return Err(self.fail(
                    Check::FenceLeave,
                    format!("member {i}'s clearing returned with a copy of its state not cleared"),
                ));
            }
        } else if matches!(front, Some(Action::Leave)) {
            // What reached the disk is not known: the next start may find
            // the record cleared or not.
            self.nodes[i].leave_cut_short = true;
            self.cov.leaves_cut_short += 1;
        }
        if result.is_ok() && self.power_lost(i)? {
            return Ok(());
        }
        // An install that returned, on a member still up: what it left on
        // the disk, read with the faults off.
        if let Some(installed) = installed {
            self.check_installed(i, installed)?;
            self.cov.installs += 1;
            self.cov.installs_kept_log += u64::from(installed.kept_log);
            if self.nodes[i].member.is_none() {
                // It lost power during the check's reads.
                return Ok(());
            }
            let left = self.core_of(i).repair().is_none();
            if in_repair && left {
                self.cov.left_by_install += 1;
            }
        }
        match result {
            Ok(Some(done)) => {
                if cut {
                    self.cov.cuts += 1;
                }
                // A power loss right after an answer: the window in which
                // the answer must already be durable. Votes are fewer than
                // acknowledgements, and drawn more often.
                let mut answered = 0;
                let mut appended = None;
                let sent_body = done.sent.as_ref().map(|m| m.body.clone());
                if let Some(mut m) = done.sent {
                    if matches!(m.body, Body::StateOffer { .. }) {
                        self.record_table(i, m.to)?;
                    }
                    if let Body::StateGive { give, .. } = &mut m.body {
                        if !give.rows.is_empty() && std::mem::take(&mut self.own_root_rows) {
                            let to = self.who(m.to);
                            if self.own_root(to, give).is_none() {
                                self.own_root_rows = true;
                            }
                        }
                        if give.rows.first().is_some_and(|r| r.index == 0) {
                            if let Some(damage) = self.row_damage.take() {
                                let to = self.who(m.to);
                                self.damage_rows(to, give, damage);
                            }
                        }
                    }
                    match &mut m.body {
                        Body::StateOffer { .. } => self.cov.offers += 1,
                        Body::StateGive { give, .. } => {
                            self.cov.pages_given += give.pages.len() as u64;
                            // A page of a copy damaged in flight: the
                            // member must not take it (its hash is not the
                            // one its parent names).
                            let below = give.pages.iter().position(|(p, _)| !p.path.is_empty());
                            if let Some(k) = below.filter(|_| self.damage_give) {
                                self.damage_give = false;
                                let region = &mut give.pages[k].1;
                                let last = region.len() - 1;
                                region[last] ^= 0x40;
                                self.cov.page_damage += 1;
                            } else if self.faults && !give.pages.is_empty() && self.rng.one_in(20) {
                                let k = self.rng.below(give.pages.len() as u64) as usize;
                                let region = &mut give.pages[k].1;
                                if !region.is_empty() {
                                    let at = self.rng.below(region.len() as u64) as usize;
                                    region[at] ^= 1 << self.rng.below(8);
                                    self.cov.page_damage += 1;
                                    self.cov.faults += 1;
                                }
                            }
                        }
                        _ => {}
                    }
                    if matches!(m.body, Body::AppendTooLarge { .. }) {
                        self.cov.size_refusals += 1;
                    }
                    match m.body {
                        Body::Fenced { .. } => self.cov.fenced_answers += 1,
                        Body::End { .. } => self.cov.end_requests += 1,
                        Body::EndReply { .. } => self.cov.end_answers += 1,
                        _ => {}
                    }
                    self.nodes[i].acked = matches!(
                        m.body,
                        Body::AppendReply {
                            matched: Some(_),
                            ..
                        }
                    );
                    answered = match m.body {
                        Body::VoteReply { granted: true } => 6,
                        Body::AppendReply {
                            matched: Some(_), ..
                        } => 60,
                        _ => 0,
                    };
                    if let Body::Append { entries, .. } = &m.body {
                        // A new leader's first entry is `empty`.
                        let empty = crate::entry::Kind::Empty.code();
                        appended = entries
                            .iter()
                            .map(|e| e.kind == empty)
                            .reduce(|a, b| a || b);
                    }
                    self.check_first_fenced_message(i)?;
                    self.check_answer(i, &m)?;
                    let carries =
                        matches!(&m.body, Body::Append { entries, .. } if !entries.is_empty());
                    let serving = self.nodes[i].member.as_ref().unwrap().core.serving();
                    if self.ret
                        && self.faults
                        && carries
                        && serving
                        && self.back == Return::Idle
                        && self.tail == Tail::Idle
                        && self.rng.one_in(8)
                    {
                        // The leader and this follower alone; the follower's
                        // acknowledgements held back.
                        let f = self.who(m.to);
                        let mut side = vec![false; self.nodes.len()];
                        side[i] = true;
                        side[f] = true;
                        self.split = Some((side, u64::MAX));
                        let term = self.nodes[i].member.as_ref().unwrap().core.term();
                        self.back = Return::Apart {
                            l: i,
                            f,
                            term,
                            since: self.now,
                        };
                        self.cov.splits += 1;
                        self.cov.faults += 1;
                    }
                    let success = matches!(
                        m.body,
                        Body::AppendReply {
                            matched: Some(_),
                            ..
                        }
                    );
                    let storm = self.faults && self.storm.weight > 0;
                    if let (Body::StateWant { copy, want }, Some(log)) =
                        (&m.body, self.wants_sent.as_mut())
                    {
                        log.push((i, *copy, want.clone()));
                    }
                    // Damage in flight, once what the member sent is
                    // checked against its disk.
                    if self.faults {
                        for x in self.tamper(&mut m) {
                            self.send(x);
                        }
                    }
                    let want = matches!(m.body, Body::StateWant { .. });
                    let give = matches!(m.body, Body::StateGive { .. });
                    let rows =
                        matches!(&m.body, Body::StateGive { give, .. } if !give.rows.is_empty());
                    if rows && self.hold_rows {
                        self.hold_rows = false;
                        self.cov.sent += 1;
                        self.held_give = Some(m);
                    } else if (want && self.lose_wants) || (give && self.lose_gives) {
                        self.cov.sent += 1;
                        self.cov.dropped += 1;
                    } else if give && self.delay_gives > 0 {
                        self.seq += 1;
                        self.cov.sent += 1;
                        self.flight.push((self.now + self.delay_gives, self.seq, m));
                    } else if want && self.faults && self.rng.one_in(40) {
                        // A copy's request held back for longer than the
                        // leader's pin lasts unasked: the pin ends, and the
                        // leader offers a new copy (section 7.5).
                        let delay = 3 * self.timing.0;
                        self.seq += 1;
                        self.cov.sent += 1;
                        self.cov.wants_held += 1;
                        self.cov.faults += 1;
                        self.flight.push((self.now + delay, self.seq, m));
                    } else if success
                        && self.churn
                        && storm
                        && self.tail == Tail::Idle
                        && self.rng.one_in(6)
                    {
                        // An acknowledgement held back for several election
                        // timeouts, its leader cut off at once: the leader
                        // may be deposed, cut and elected again before it
                        // arrives.
                        let leader = self.ids.iter().position(|x| *x == m.to).unwrap();
                        let delay = self.timing.0 * (3 + self.rng.below(6));
                        self.seq += 1;
                        self.cov.sent += 1;
                        self.cov.stalled += 1;
                        self.cov.faults += 1;
                        self.flight.push((self.now + delay, self.seq, m));
                        let mut side = vec![false; self.nodes.len()];
                        side[leader] = true;
                        self.split = Some((side, self.now + 3 + self.rng.below(50)));
                        self.cov.splits += 1;
                    } else {
                        self.send(m);
                    }
                }
                if done.proposed.is_some() {
                    self.cov.proposed += 1;
                }
                self.check(i)?;
                // A power loss of a member in repair right after it records
                // its required end, after the first entry it stores, and
                // right after it clears its record; with its request out.
                let first_stored = in_repair && !wrote && matches!(front, Some(Action::Append(_)));
                // A request is sent with every append until an answer comes,
                // so the loss right after one is drawn more rarely.
                let asked = matches!(&sent_body, Some(Body::End { .. }));
                let repair_step =
                    matches!(front, Some(Action::RecordEnd(_) | Action::Leave)) || first_stored;
                let odds = if asked { 20 } else { 8 };
                if self.faults && (repair_step || asked) && self.rng.one_in(odds) {
                    self.repair_loss(i);
                    return Ok(());
                }
                // A member in repair storing toward its required end, past
                // what the members but its leader hold.
                if let Some(Body::Fenced {
                    found:
                        Some(Finding {
                            matched: Some(k), ..
                        }),
                    ..
                }) = &sent_body
                {
                    let core = self.core_of(i);
                    let end = core.repair().and_then(|r| r.required_end);
                    let leader = core.leader().map(|l| self.who(l));
                    if let (Some(end), Some(l)) = (end, leader) {
                        if *k < end {
                            self.cut_sole_holder(l, i, *k);
                        }
                    }
                }
                // A member in repair that asked its leader for its required
                // end, cut off with that leader from the others: what the
                // leader writes meanwhile reaches only the member in repair,
                // whose copies count for nothing.
                let leader = self.core_of(i).leader().map(|l| self.who(l));
                if let (true, Some(l)) = (asked, leader) {
                    if self.faults
                        && self.back == Return::Idle
                        && self.tail == Tail::Idle
                        && self.rng.one_in(8)
                    {
                        let mut side = vec![false; self.nodes.len()];
                        side[i] = true;
                        side[l] = true;
                        self.split = Some((side, self.now + 3 + self.rng.below(50)));
                        self.cov.splits += 1;
                        self.cov.faults += 1;
                        self.cov.cut_with_leader += 1;
                    }
                }
                let storm = self.faults && self.storm.weight > 0;
                // A leader cut off right after it sent its first entry, or
                // right after it recorded a commit, before what follows
                // reaches the others.
                let diverged = done.committed.is_some() && self.diverged(i);
                let isolate = match (appended, done.committed, self.churn) {
                    // Another member holds entries of a later term than the
                    // leader's at their place: cut the leader off and give
                    // it its chance (Raft's figure 8).
                    _ if diverged => 2,
                    (Some(true), _, true) => 2,
                    (_, Some(_), true) => 2,
                    (Some(true), _, false) => 6,
                    (_, Some(_), false) => 40,
                    (Some(false), _, _) => 80,
                    _ => 0,
                };
                if storm && self.rng.one_in(answered) {
                    self.nodes[i].sim.crash(Fates::Drawn);
                    self.nodes[i].member = None;
                    self.nodes[i].down_until = self.now + 1 + self.rng.below(6);
                    self.cov.power_losses += 1;
                    self.cov.faults += 1;
                    self.after_answer += 1;
                } else if (storm || diverged && self.faults)
                    && self.back == Return::Idle
                    && self.tail == Tail::Idle
                    && self.rng.one_in(isolate)
                {
                    // The leader alone, right after it sent entries, in place
                    // of any split before: what it sent may reach some and
                    // not others, and the last leader cut off may be back.
                    let mut side = vec![false; self.nodes.len()];
                    side[i] = true;
                    let until = self.now + 3 + self.rng.below(50);
                    self.split = Some((side, until));
                    self.cov.splits += 1;
                    self.cov.faults += 1;
                    self.after_append += 1;
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e) => self.failed(i, before, e.to_string()),
        }
    }

    /// Leader `l` is cut off alone, now and then, when member `m` in repair
    /// takes from it an end, or stores toward one, that no other member
    /// reaches: the next leader's log may end before it (section 7.5, a
    /// required end replaced), and what `m` stored of `l`'s log may then be
    /// another log than the next leader's.
    fn cut_sole_holder(&mut self, l: usize, m: usize, end: u64) -> bool {
        if !self.faults || self.back != Return::Idle {
            return false;
        }
        let others = (0..self.nodes.len())
            .filter(|j| *j != l && *j != m)
            .filter_map(|j| self.nodes[j].member.as_ref())
            .map(|x| x.store.durable_entry().0)
            .max()
            .unwrap_or(0);
        if end <= others + 1 || !self.rng.one_in(2) {
            return false;
        }
        self.cut_alone(l);
        self.cov.cut_sole_holder += 1;
        true
    }

    /// Member `l` alone, for long enough that the others may elect another
    /// leader, in place of any split before.
    fn cut_alone(&mut self, l: usize) {
        if !self.faults || self.back != Return::Idle || self.tail != Tail::Idle {
            return;
        }
        let mut side = vec![false; self.nodes.len()];
        side[l] = true;
        self.split = Some((side, self.now + 2 * self.timing.0 + self.rng.below(40)));
        self.cov.splits += 1;
        self.cov.faults += 1;
    }

    /// Member `i`, in repair, loses power where a rule of leaving repair is
    /// at stake (section 12): its disk settles what was pending.
    fn repair_loss(&mut self, i: usize) {
        self.nodes[i].sim.crash(Fates::Drawn);
        self.nodes[i].member = None;
        self.nodes[i].down_until = self.now + 1 + self.rng.below(6);
        self.cov.power_losses += 1;
        self.cov.repair_losses += 1;
        self.cov.faults += 1;
    }

    /// What member `i` did with an action that returned, for the record:
    /// the repair it left, the required end it recorded, the term its
    /// `state` holds, the log it changed.
    fn performed(
        &mut self,
        i: usize,
        front: Option<&Action>,
        in_repair: bool,
        unreadable: bool,
        recorded: Option<Repair>,
    ) {
        let writing = self.writing;
        let member = self.nodes[i].member.as_ref().unwrap();
        let term = member.store.saved_term().0;
        let still_unreadable = member.store.log_ends_unreadable();
        let node = &mut self.nodes[i];
        node.term_floor = node.term_floor.max(term);
        match front {
            Some(Action::Leave) => {
                node.fenced_at = None;
                node.end_sim = None;
                node.leave_cut_short = false;
                self.cov.left += 1;
                self.cov.left_in_steady += u64::from(writing);
            }
            Some(Action::RecordEnd(_)) => {
                if recorded.is_some_and(|r| r.required_end.is_some()) {
                    self.cov.ends_lowered += 1;
                } else {
                    self.cov.ends_recorded += 1;
                }
            }
            Some(Action::Compare { .. }) => self.cov.compared += 1,
            Some(Action::Cut { .. } | Action::Append(_)) => {
                if matches!(front, Some(Action::Cut { .. })) && unreadable && !still_unreadable {
                    self.cov.ends_given_up += u64::from(in_repair);
                }
                // The log changed: a place that failed reads is past a cut
                // or written over, and heals.
                node.wrote = true;
                node.bad = None;
                if let Some(live) = &node.bad_live {
                    *live.lock().unwrap() = None;
                }
            }
            _ => {}
        }
    }

    /// The copies of `state` on member `i`'s device: each slot's values,
    /// when it holds a valid copy.
    fn state_copies(&self, i: usize) -> [Option<crate::state::Values>; 2] {
        match self.nodes[i].sim.durable(crate::state::FILE) {
            Some(b) => crate::state::copies_in(&b).map(|c| c.map(|(_, v)| v)),
            None => [None, None],
        }
    }

    /// The required end both copies of member `i`'s `state` record, when
    /// both are valid, in repair, and agree on a known end.
    fn end_in_both(&self, i: usize) -> Option<u64> {
        let [Some(a), Some(b)] = self.state_copies(i) else {
            return None;
        };
        let (Some(x), Some(y)) = (a.repair?.required_end, b.repair?.required_end) else {
            return None;
        };
        (x == y).then_some(x)
    }

    /// The leave check (section 12): member `i` is about to clear its
    /// record. Section 7.5's rule must hold by the simulator's own record
    /// and the disks: both copies of `state` record a known required end,
    /// no lower than the lowest the answers delivered to it since it
    /// entered repair allow (`end_sim`); its durable log reaches it; and
    /// its entry at the later of that end and the two logs' bases is the
    /// entry the record holds there of the log of the leader of the term
    /// its `state` records, so that by the hash chain its log through the
    /// end is that leader's.
    fn check_leave(&self, i: usize) -> Outcome {
        if !self.judge_fence {
            return Ok(());
        }
        let Some(end) = self.end_in_both(i) else {
            return Err(self.fail(
                Check::FenceLeave,
                format!(
                    "member {i} clears its record without a known required end in both copies \
                     of its state"
                ),
            ));
        };
        let node = &self.nodes[i];
        match node.end_sim {
            None => {
                return Err(self.fail(
                    Check::FenceLeave,
                    format!(
                        "member {i} clears its record with required end {end}, which no answer \
                         the rule allows gave it"
                    ),
                ))
            }
            Some(lowest) if end < lowest => {
                return Err(self.fail(
                    Check::FenceLeave,
                    format!(
                        "member {i} clears its record with required end {end}, below {lowest}, \
                         the lowest the answers the rule allows gave it"
                    ),
                ))
            }
            Some(_) => {}
        }
        let store = &node.member.as_ref().unwrap().store;
        let (durable, _, _) = store.durable_entry();
        if durable < end {
            return Err(self.fail(
                Check::FenceLeave,
                format!(
                    "member {i} clears its record with required end {end}, its log durable \
                     through {durable}"
                ),
            ));
        }
        let (term, _) = store.saved_term();
        let Some(log) = self.oracle.lead_logs.get(&term) else {
            return Err(self.fail(
                Check::FenceLeave,
                format!("member {i} clears its record in term {term}, which no leader led"),
            ));
        };
        let lead_base = log.keys().next().copied().unwrap_or(0);
        let at = end.max(store.log_base().index).max(lead_base);
        let want = log.get(&at).copied();
        let have = self
            .quiet(i, |m| m.store.entry_hash(at))
            .unwrap()
            .map_err(|e| self.fail(Check::FenceLeave, format!("member {i}'s log: {e}")))?;
        if want.is_none() || have != want {
            return Err(self.fail(
                Check::FenceLeave,
                format!(
                    "member {i} clears its record with required end {end} in term {term}, its \
                     entry {at} not the one the leader of that term held there (it holds {}, \
                     the record {})",
                    if have.is_some() { "one" } else { "none" },
                    if want.is_some() { "one" } else { "none" },
                ),
            ));
        }
        Ok(())
    }

    /// Moves the returning-leader history on ([`Return`]), after each step.
    fn steer(&mut self) {
        let limit = 20 * self.timing.0;
        let leading = |w: &World, i: usize| {
            w.nodes[i]
                .member
                .as_ref()
                .is_some_and(|m| m.core.role() == Role::Leader)
        };
        let apart = |w: &mut World, members: &[usize]| {
            let mut side = vec![false; w.nodes.len()];
            for &i in members {
                side[i] = true;
            }
            w.split = Some((side, u64::MAX));
            w.cov.splits += 1;
            w.cov.faults += 1;
        };
        let n = self.nodes.len();
        match self.back {
            Return::Idle => {}
            Return::Apart { l, f, term, since } => {
                // The rest lead themselves: heal, so that their leader cuts
                // `l`'s entries.
                let other = (0..self.nodes.len()).find(|j| {
                    *j != l
                        && *j != f
                        && self.nodes[*j]
                            .member
                            .as_ref()
                            .is_some_and(|m| m.core.serving() && m.core.term() > term)
                });
                if let Some(other) = other {
                    self.split = None;
                    self.back = Return::Cut {
                        l,
                        f,
                        other,
                        since: self.now,
                    };
                } else if self.now > since + limit {
                    self.release();
                }
            }
            Return::Cut { l, f, other, since } => {
                let theirs = self.nodes[other].member.as_ref().map(|m| m.core.term());
                let cut = self.nodes[l].member.as_ref().is_some_and(|m| {
                    theirs.is_some_and(|t| m.core.term() >= t && m.core.last().term >= t)
                });
                if cut {
                    let after = theirs.unwrap();
                    let z = (0..n).find(|j| ![l, f, other].contains(j)).unwrap();
                    apart(self, &[l, f, z]);
                    self.back = Return::Elect {
                        l,
                        f,
                        z,
                        after,
                        since: self.now,
                    };
                } else if self.now > since + limit {
                    self.release();
                }
            }
            Return::Elect {
                l,
                f,
                z,
                after,
                since,
            } => {
                if leading(self, z) {
                    // Swap the third member for the fifth.
                    let y = (0..n)
                        .find(|j| ![l, f, z].contains(j) && !leading(self, *j))
                        .unwrap_or(z);
                    if y != z {
                        apart(self, &[l, f, y]);
                        self.back = Return::Elect {
                            l,
                            f,
                            z: y,
                            after,
                            since,
                        };
                    }
                }
                // `l` leads again and has sent `f` its `empty` entry.
                let led = self.nodes[l].member.as_ref().is_some_and(|m| {
                    m.core.role() == Role::Leader
                        && m.core.term() > after
                        && m.core
                            .progress
                            .get(&self.ids[f])
                            .is_some_and(|p| p.sent >= m.core.empty)
                });
                if led || self.now > since + limit {
                    self.release();
                }
            }
        }
    }

    /// Brings about a deposed leader's own tail ([`Tail`]) step by step.
    fn steer_tail(&mut self) -> Outcome {
        let election = self.timing.0;
        match self.tail {
            Tail::Idle => {
                if self.tail_at.is_none_or(|at| self.step < at)
                    || self.split.is_some()
                    || self.back != Return::Idle
                {
                    return Ok(());
                }
                let Some(l) = self.leading() else {
                    return Ok(());
                };
                let core = self.core_of(l);
                if !core.serving() {
                    return Ok(());
                }
                let from = core.last().index;
                self.tail_at = None;
                let own = 16 + self.draws.below(48);
                let mut side = vec![false; self.nodes.len()];
                side[l] = true;
                self.split = Some((side, u64::MAX));
                self.cov.splits += 1;
                self.cov.faults += 1;
                self.cov.tails += 1;
                self.tail = Tail::Writing {
                    l,
                    from,
                    own,
                    since: self.now,
                };
            }
            Tail::Writing {
                l,
                from,
                own,
                since,
            } => {
                // While it still leads, at every step the client writes to
                // `l` when it is idle: a leader cut off steps down once an
                // election timeout passes without a majority.
                let writes = self.nodes[l].member.as_ref().is_some_and(|m| {
                    m.core.serving() && m.idle() && m.core.last().index < from + own
                });
                if writes {
                    self.tail_write = true;
                    self.propose()?;
                    self.tail_write = false;
                }
                // The rest's leader, of a later term than `l`'s: once its
                // log begins past `from` the split heals, and `l` is
                // behind. It checkpoints whenever it has published more,
                // so that its log is retired past `from` soon.
                let term = self.nodes[l].member.as_ref().map(|m| m.core.term());
                let other = (0..self.nodes.len()).find(|j| {
                    *j != l
                        && self.nodes[*j].member.as_ref().is_some_and(|m| {
                            m.core.serving() && term.is_none_or(|t| m.core.term() > t)
                        })
                });
                if let Some(o) = other {
                    let store = &self.nodes[o].member.as_ref().unwrap().store;
                    let base = store.log_base().index;
                    let published = store.published().index;
                    let newest = store.checkpoints().iter().map(|c| c.entry.index).max();
                    if base > from {
                        self.split = None;
                        self.tail = Tail::Idle;
                        self.cov.tails_behind += 1;
                        return Ok(());
                    }
                    if published > from && newest.is_none_or(|n| published > n) {
                        self.checkpoint(o)?;
                    }
                }
                if self.now > since + 40 * election {
                    self.split = None;
                    self.tail = Tail::Idle;
                }
            }
        }
        Ok(())
    }

    /// The held acknowledgements go into the network, due now, and the
    /// history is over.
    fn release(&mut self) {
        for m in std::mem::take(&mut self.held) {
            self.seq += 1;
            self.flight.push((self.now, self.seq, m));
        }
        if self.back != Return::Idle {
            self.split = None;
        }
        self.back = Return::Idle;
    }

    /// Whether member `i`'s disk lost power in a call that returned: a
    /// failure in work the store does not report, such as freeing pages
    /// after a checkpoint. The process is gone all the same.
    fn power_lost(&mut self, i: usize) -> Outcome<bool> {
        if !self.nodes[i].sim.halted() {
            return Ok(false);
        }
        // What it applied before, it applied.
        self.check_applied(i)?;
        let down_until = self.now + 1 + self.rng.below(8);
        let node = &mut self.nodes[i];
        node.member = None;
        node.down_until = down_until;
        Ok(true)
    }

    /// What member `i` sends agrees with what its disk records: the
    /// message's term is the term `state` holds; a granted vote is the vote
    /// it holds, given to a candidate as up to date as the voter's durable
    /// log and not ending before its committed position; an acknowledgement
    /// is at or before the durable entry.
    fn check_answer(&self, i: usize, m: &Message) -> Outcome {
        self.check_fenced_answer(i, m)?;
        let store = &self.nodes[i].member.as_ref().unwrap().store;
        let (term, vote) = store.saved_term();
        let (durable, durable_term, _) = store.durable_entry();
        if m.term != term {
            return Err(self.fail(
                Check::DurableAnswer,
                format!(
                    "member {i} sent a message of term {}; its state records {term}",
                    m.term
                ),
            ));
        }
        let own = Pos {
            index: durable,
            term: durable_term,
        };
        match &m.body {
            // A candidate's claim to its log is its disk's.
            Body::Vote { last } | Body::PreVote { last, .. } if *last != own => {
                return Err(self.fail(
                    Check::DurableAnswer,
                    format!(
                        "member {i} asked for a vote with its log ending at {last:?}; its disk \
                         ends at {own:?}"
                    ),
                ));
            }
            Body::VoteReply { granted: true } => {
                if vote != Some(m.to) {
                    return Err(self.fail(
                        Check::DurableAnswer,
                        format!("member {i} granted a vote its state does not record"),
                    ));
                }
                // Every grant answers a request, whose candidate's log is
                // as up to date as the voter's durable log.
                let Some((from, asked_term, last)) = self.nodes[i].asked else {
                    return Err(self.fail(
                        Check::Grant,
                        format!("member {i} granted a vote nobody asked it for"),
                    ));
                };
                if from != m.to || asked_term != m.term {
                    return Err(self.fail(
                        Check::Grant,
                        format!("member {i} granted a vote other than the one it was asked for"),
                    ));
                }
                let committed = store.committed_position();
                if !last.at_least(&own) || last.index < committed {
                    return Err(self.fail(
                        Check::Grant,
                        format!(
                            "member {i} granted its vote to a log ending at {last:?}; its own \
                             ends at {own:?}, committed through {committed}"
                        ),
                    ));
                }
            }
            Body::AppendReply {
                echo,
                matched: Some(k),
                ..
            } => {
                let k = *k;
                if k > durable {
                    return Err(self.fail(
                        Check::DurableAnswer,
                        format!(
                            "member {i} acknowledged entry {k}; its durable entry is {durable}"
                        ),
                    ));
                }
                // Within what the append it answers checked, and on the
                // chain that append named.
                let Some((from, took, prev, carried)) = &self.nodes[i].appended else {
                    return Err(self.fail(
                        Check::DurableAnswer,
                        format!("member {i} acknowledged an append it did not take"),
                    ));
                };
                let last = carried.last().map_or(prev.index, |e| e.0);
                if *from != m.to || took != echo || k < prev.index || k > last {
                    return Err(self.fail(
                        Check::DurableAnswer,
                        format!(
                            "member {i} acknowledged entry {k}; the append it answers checked \
                             {} to {last}",
                            prev.index
                        ),
                    ));
                }
                // At or past the log's base, against the disk (at the base,
                // the checkpoint's entry); before it, against the record of
                // what is committed, which is all the disk keeps of it.
                let base = store.log_base().index;
                let held = if k >= base {
                    self.quiet(i, |m| m.store.entry_at(k))
                        .unwrap()
                        .map_err(|e| self.fail(Check::DurableAnswer, format!("its log: {e}")))?
                } else {
                    k.checked_sub(1)
                        .and_then(|at| self.oracle.committed.get(at as usize))
                        .copied()
                };
                let right = if k == prev.index {
                    held.is_some_and(|(t, _)| t == prev.term)
                } else {
                    let want = carried.iter().find(|e| e.0 == k).map(|e| e.1);
                    want.is_some() && held.map(|h| h.1) == want
                };
                if !right {
                    return Err(self.fail(
                        Check::DurableAnswer,
                        format!(
                            "member {i} acknowledged entry {k}, which is not the entry the \
                             append it answers carried there"
                        ),
                    ));
                }
            }
            // A leader's answer for a required end is its disk's: its last
            // durable entry, and the entry it gives with its hash.
            Body::EndReply { last, at, hash, .. } => {
                let given = self
                    .quiet(i, |m| m.store.entry_at(at.index))
                    .unwrap()
                    .map_err(|e| self.fail(Check::DurableAnswer, format!("its log: {e}")))?;
                if *last != durable || given != Some((at.term, *hash)) {
                    return Err(self.fail(
                        Check::DurableAnswer,
                        format!(
                            "member {i} answered a request for a required end with its last \
                             entry {last} and entry {at:?}; its disk ends at {durable}"
                        ),
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether member `i` is in repair, and so fenced (section 7.5): its
    /// core says so, or it came up fenced at a start since which no
    /// clearing of its record has run (the clearing writes both copies of
    /// `state` before it returns, so until then a copy records it).
    fn fenced(&self, i: usize) -> bool {
        self.nodes[i].fenced_at.is_some()
            || self.nodes[i]
                .member
                .as_ref()
                .is_some_and(|m| m.core.repair().is_some())
    }

    /// A fenced member sends no vote grant, no pre-vote grant and no
    /// acknowledgement, answers an append of its own term only with
    /// `Fenced` or, for an entry past its largest, `AppendTooLarge`, and
    /// asks for no vote or pre-vote (it does not stand).
    fn check_fenced_answer(&self, i: usize, m: &Message) -> Outcome {
        // Judged by the disk too, whatever the member and the simulator's
        // own bookkeeping say: no grant or acknowledgement goes out while
        // either valid copy of its `state` on the device records repair.
        let grant = matches!(
            m.body,
            Body::VoteReply { granted: true }
                | Body::PreVoteReply { granted: true, .. }
                | Body::AppendReply {
                    matched: Some(_),
                    ..
                }
        );
        let recorded = || {
            self.state_copies(i)
                .iter()
                .any(|c| c.is_some_and(|v| v.repair.is_some()))
        };
        if self.judge_fence && grant && recorded() {
            return Err(self.fail(
                Check::FenceAnswer,
                format!(
                    "member {i} sent {:?} while a copy of its state on its disk records repair",
                    m.body
                ),
            ));
        }
        if !self.judge_fence || !self.fenced(i) {
            return Ok(());
        }
        let what = match m.body {
            Body::VoteReply { granted: true } => "granted a vote",
            Body::PreVoteReply { granted: true, .. } => "granted a pre-vote",
            Body::AppendReply {
                matched: Some(_), ..
            } => "acknowledged an entry",
            // An append of its own term is answered with `Fenced`: an
            // ordinary refusal is only for an append of an earlier term.
            Body::AppendReply { echo, .. } if echo.term == m.term => {
                "refused an append of its own term instead of answering `Fenced`"
            }
            Body::PreVote { .. } | Body::Vote { .. } => {
                return Err(self.fail(
                    Check::FenceStand,
                    format!(
                        "member {i}, fenced, asked for a vote in round {}",
                        m.term + 1
                    ),
                ));
            }
            _ => return Ok(()),
        };
        Err(self.fail(Check::FenceAnswer, format!("member {i}, fenced, {what}")))
    }

    /// The first message member `i` releases after a start that found a
    /// sign, or came up fenced, finds its repair in both copies of `state`
    /// on its disk (section 7.5: recorded before the server answers anyone).
    fn check_first_fenced_message(&mut self, i: usize) -> Outcome {
        if !self.judge_fence || !self.nodes[i].first_fenced_message {
            return Ok(());
        }
        self.nodes[i].first_fenced_message = false;
        let image = self.nodes[i].sim.image();
        let state = image
            .iter()
            .find(|(p, _)| p == crate::state::FILE)
            .and_then(|(_, b)| b.as_ref())
            .map(|b| crate::state::copies_in(b))
            .unwrap_or([None, None]);
        let held = state
            .iter()
            .filter(|c| c.is_some_and(|(_, v)| v.repair.is_some()))
            .count();
        if held < 2 {
            return Err(self.fail(
                Check::FenceRecorded,
                format!(
                    "member {i} released its first message after a start that found a sign \
                     with its repair in {held} of the two copies of its state"
                ),
            ));
        }
        Ok(())
    }

    /// Member `i`'s store returned an error in a call made when its disk
    /// had fired `before` faults: the fault's, when one fired in that very
    /// call; otherwise a defect.
    fn failed(&mut self, i: usize, before: u64, e: String) -> Outcome {
        let node = &self.nodes[i];
        if !node.sim.halted() && disk_faults(&node.sim) == before {
            return Err(self.fail(
                Check::Refused,
                format!("member {i}'s store refused what its core asked, with no fault: {e}"),
            ));
        }
        // What it applied before the error, it applied.
        self.check_applied(i)?;
        let down_until = self.now + 1 + self.rng.below(8);
        let node = &mut self.nodes[i];
        node.member = None;
        node.down_until = down_until;
        Ok(())
    }

    fn send(&mut self, m: Message) {
        self.cov.sent += 1;
        // An answer to a vote or pre-vote request goes under the opening
        // election's delay, for its checks, only if the request did too.
        let request_ruled = match m.body {
            Body::PreVoteReply { .. } | Body::VoteReply { .. } => {
                let i = self.ids.iter().position(|x| *x == m.from).unwrap();
                self.nodes[i].answering.take() == Some(true)
            }
            _ => true,
        };
        let mut copies = 1;
        let storm = if self.faults { self.storm } else { STORMS[0] };
        if self.rng.one_in(storm.drop) {
            self.cov.dropped += 1;
            self.cov.faults += 1;
            return;
        }
        if self.rng.one_in(storm.repeat) {
            self.cov.repeated += 1;
            self.cov.faults += 1;
            copies = 2;
        }
        for _ in 0..copies {
            // Never longer than an election timeout, which would leave no
            // election able to finish; but now and then, in a storm, a
            // message held back for several, as a stalled connection
            // delivers late: a reply of an earlier term arrives after a new
            // election.
            // An acknowledgement is held back more often when leaders churn:
            // a success of an earlier term arriving after the same member
            // leads again.
            let success = matches!(
                m.body,
                Body::AppendReply {
                    matched: Some(_),
                    ..
                }
            );
            let held = match self.back {
                Return::Apart { l, f, .. }
                | Return::Cut { l, f, .. }
                | Return::Elect { l, f, .. } => {
                    success && self.who(m.from) == f && self.who(m.to) == l
                }
                Return::Idle => false,
            };
            if held {
                self.cov.stalled += 1;
                self.held.push(m.clone());
                continue;
            }
            let stall = if success && self.churn { 25 } else { 300 };
            // An answer for a required end held back now and then, so that
            // it arrives after its member started again or a new term began.
            let answer = matches!(m.body, Body::EndReply { .. });
            let (delay, opening) = if self.faults && answer && self.rng.one_in(3) {
                self.cov.answers_held += 1;
                self.cov.faults += 1;
                // Its member starts again meanwhile, now and then: the
                // answer then names an earlier start.
                let to = self.who(m.to);
                if self.nodes[to].member.is_some() && self.rng.one_in(3) {
                    // Arriving once the member, started again, follows that
                    // leader: an answer to a request of an earlier start.
                    self.repair_loss(to);
                    let until = self.now + 4 * self.timing.0;
                    self.held_answers.push((until, m.clone()));
                    continue;
                } else if self.nodes.len() >= 5 && self.split.is_none() {
                    // Or its leader is cut off meanwhile, and the others
                    // elect another: the answer arrives once its member has
                    // taken a higher term, an answer of an earlier term.
                    let from = self.who(m.from);
                    self.cut_alone(from);
                    self.cov.leaders_cut_after_answer += 1;
                    let until = self.now + 40 * self.timing.0;
                    self.held_answers.push((until, m.clone()));
                    continue;
                } else {
                    (1 + self.rng.below(2 * self.timing.0), false)
                }
            } else if self.faults && storm.weight > 0 && self.rng.one_in(stall) {
                self.cov.stalled += 1;
                self.cov.faults += 1;
                (self.timing.0 * (2 + self.rng.below(6)), false)
            } else if self.writing && self.electing {
                // The steady phase's opening election: every message takes
                // the same time, a round trip less than the shortest
                // timeout.
                (self.electing_delay(), true)
            } else if self.writing {
                // The rest of the steady phase: one or two ticks, so that
                // appends to a follower cross, and no answer arrives before
                // the next entry's append has gone out.
                (1 + self.rng.below(2), false)
            } else {
                (self.rng.below(storm.delay.min(self.timing.0) + 1), false)
            };
            self.seq += 1;
            if opening && request_ruled {
                self.opening.insert(self.seq);
            }
            self.flight.push((self.now + delay, self.seq, m.clone()));
        }
    }

    fn apart(&self, a: ServerId, b: ServerId) -> bool {
        let Some((side, _)) = &self.split else {
            return false;
        };
        let of = |id| self.ids.iter().position(|x| *x == id).map(|i| side[i]);
        of(a) != of(b)
    }

    /// Delivers one message that is due, drawn among them.
    fn deliver_one(&mut self) -> Outcome {
        let due: Vec<usize> = (0..self.flight.len())
            .filter(|k| self.flight[*k].0 <= self.now)
            .collect();
        if due.is_empty() {
            return Ok(());
        }
        let k = self.pick(&due);
        self.deliver(k)
    }

    fn deliver(&mut self, k: usize) -> Outcome {
        let (_, seq, m) = self.flight.remove(k);
        // Whether it went under the opening election's delay (an answer,
        // with its request).
        let ruled = self.opening.remove(&seq);
        let Some(i) = self.ids.iter().position(|x| *x == m.to) else {
            return Ok(());
        };
        if self.apart(m.from, m.to) || self.nodes[i].member.is_none() {
            self.cov.dropped += 1;
            return Ok(());
        }
        let member = self.nodes[i].member.as_mut().unwrap();
        if !member.idle() {
            // It takes messages only when done with the last: this one waits.
            self.seq += 1;
            if ruled {
                self.opening.insert(self.seq);
            }
            self.flight.push((self.now, self.seq, m));
            return self.act(i);
        }
        if matches!(m.body, Body::PreVote { .. } | Body::Vote { .. }) {
            self.nodes[i].answering = Some(ruled);
        }
        if let Body::Vote { last } = m.body {
            self.nodes[i].asked = Some((m.from, m.term, last));
        }
        if let Body::Append { prev, entries, .. } = &m.body {
            let echo = Echo {
                term: m.term,
                start: m.start,
                prev: prev.index,
            };
            let carried = entries.iter().map(|e| (e.index, e.hash)).collect();
            self.nodes[i].appended = Some((m.from, echo, *prev, carried));
        }
        if ruled && matches!(m.body, Body::VoteReply { granted: true }) {
            // A grant whose request and answer both went under the opening
            // election's delay, judged also after that election ended. It
            // arrives two delays after its candidate stood, which sent the
            // request before the next tick, the voter answering before the
            // tick after it arrived: a round trip shorter than any timeout
            // drawn (section 7.1), and standing restarted the timer. So on
            // correct code the candidate still stands in that term, has
            // won, or follows a leader or a newer term; a leader this
            // phase stops and starts again has a full timeout ahead, longer
            // than what is left of that round trip. Only a timer that ran
            // out puts it back to asking for a pre-vote in that term. A
            // request or an answer sent outside that delay (before the
            // phase, or after the opening election, one or two ticks) is
            // not judged: that delay does not bound its round trip.
            let core = &self.nodes[i].member.as_ref().unwrap().core;
            if core.term() == m.term && core.role() == Role::PreCandidate {
                return Err(self.fail(
                    Check::Election,
                    format!(
                        "member {i}'s timer ran out while the answer to its vote of term {} \
                         was on its way: a round trip takes {} ticks, its shortest timeout {}",
                        m.term,
                        2 * self.electing_delay(),
                        self.timing.0
                    ),
                ));
            }
        }
        // In the opening election, a pre-vote grant the member counts: if
        // it stands on grants that each went, request and answer, under
        // the opening election's delay, its campaign ran under it.
        let mut counted = None;
        if let (
            true,
            Body::PreVoteReply {
                round,
                granted: true,
            },
        ) = (self.electing, &m.body)
        {
            let node = &mut self.nodes[i];
            let core = &node.member.as_ref().unwrap().core;
            if core.role() == Role::PreCandidate && core.term() + 1 == *round {
                if ruled {
                    node.unruled.remove(&m.from);
                } else {
                    node.unruled.insert(m.from);
                }
                let clean = !node.unruled.contains(&m.from)
                    && core.grants.iter().all(|g| !node.unruled.contains(g));
                counted = Some(clean);
            }
        }
        // An answer for a required end (section 7.5): the simulator's own
        // record keeps the lowest end of the answers the rule allows, and a
        // member that must take one is checked to hold its end.
        let mut must_hold = None;
        let mut must_not_take = None;
        let mut answered_by = None;
        if let Body::EndReply { start, last, .. } = m.body {
            let core = &self.nodes[i].member.as_ref().unwrap().core;
            if let Some(repair) = core.repair() {
                let allowed = m.term >= core.term()
                    && start == core.start()
                    && self.oracle.leaders.get(&m.term) == Some(&m.from);
                self.cov.answers_earlier_term += u64::from(m.term < core.term());
                self.cov.answers_earlier_start += u64::from(start != core.start());
                if allowed {
                    let node = &mut self.nodes[i];
                    node.end_sim = Some(node.end_sim.map_or(last, |e| e.min(last)));
                }
                let core = &self.nodes[i].member.as_ref().unwrap().core;
                // An answer of an earlier start of the leader than the member
                // has heard is passed over, as any message is (section 7.1).
                let current_start = core.starts.get(&m.from).is_none_or(|s| m.start >= *s);
                if allowed
                    && current_start
                    && m.term == core.term()
                    && core.leader() == Some(m.from)
                {
                    must_hold = Some(repair.required_end.map_or(last, |e| e.min(last)));
                    answered_by = Some((self.who(m.from), last));
                } else if !allowed {
                    // An answer the rule does not allow changes nothing.
                    must_not_take = Some((core.repair(), core.answered, core.chain, core.term()));
                }
            }
        }
        if let Body::AppendReply {
            echo,
            matched: Some(k),
            ..
        } = m.body
        {
            // Of the receiver's own term and start, from the follower's
            // latest start: what the leader may take; a stale delivery
            // counts for nothing.
            let core = &self.nodes[i].member.as_ref().unwrap().core;
            let latest = core.starts.get(&m.from).is_none_or(|s| m.start >= *s);
            if echo.term == core.term() && echo.start == core.start() && latest {
                let key = (i, echo.term, echo.start, m.from, m.start);
                let seen = self.acks.entry(key).or_insert(0);
                *seen = (*seen).max(k);
            }
        }
        let member = self.nodes[i].member.as_mut().unwrap();
        member.receive(m);
        if let Some(want) = must_hold.filter(|_| self.judge_fence) {
            // Out of repair at once: the leave check judges the clearing.
            let held = member.core.repair().map(|r| r.required_end);
            if held.is_some_and(|h| h != Some(want)) {
                return Err(self.fail(
                    Check::FenceEnd,
                    format!(
                        "member {i}, in repair, took an answer of its leader that gives required \
                         end {want}, and holds {held:?}"
                    ),
                ));
            }
        }
        if let Some(before) = must_not_take.filter(|_| self.judge_fence) {
            let c = &member.core;
            let after = (c.repair(), c.answered, c.chain, before.3);
            let waiting = member.waiting();
            if after != before || waiting > 0 {
                return Err(self.fail(
                    Check::FenceEnd,
                    format!(
                        "member {i}, in repair, took an answer the rule does not allow (of an \
                         earlier term or start, or not of its term's leader): {before:?} became \
                         {after:?}, with {waiting} actions"
                    ),
                ));
            }
        }
        // A rule at stake: the member in repair took an answer. Its leader
        // is cut off now and then, so that the member recovers across a
        // change of leader and term; more often when the end it gave is one
        // only that leader reaches, so that the next leader's log may end
        // before it.
        if let Some((l, last)) = answered_by {
            if !self.cut_sole_holder(l, i, last) && self.faults && self.rng.one_in(8) {
                self.cut_alone(l);
                self.cov.leaders_cut_after_answer += 1;
            }
        }
        let member = self.nodes[i].member.as_ref().unwrap();
        if let Some(clean) = counted {
            let core = &member.core;
            if clean && core.role() == Role::Candidate {
                self.ruled.insert((self.ids[i], core.term()));
            }
        }
        self.cov.delivered += 1;
        self.check(i)
    }

    fn tick(&mut self) -> Outcome {
        self.now += 1;
        // Held answers go once their member took a higher term, or at their
        // tick.
        let mut k = 0;
        while k < self.held_answers.len() {
            let (until, m) = &self.held_answers[k];
            let to = self.who(m.to);
            let Body::EndReply { start, .. } = m.body else {
                unreachable!("only answers are held")
            };
            let due = self.nodes[to].member.as_ref().is_some_and(|x| {
                x.core.term() > m.term
                    || (x.core.start() > start && x.core.leader() == Some(m.from))
            });
            if due || *until <= self.now {
                let (_, m) = self.held_answers.remove(k);
                self.seq += 1;
                self.cov.sent += 1;
                self.flight.push((self.now, self.seq, m));
            } else {
                k += 1;
            }
        }
        if let Some((_, until)) = &self.split {
            if *until <= self.now {
                self.split = None;
            }
        }
        for i in 0..self.nodes.len() {
            if self.nodes[i].member.is_none() {
                if self.nodes[i].down_until <= self.now {
                    self.open(i)?;
                }
                continue;
            }
            // In the fault phase a tick a busy member refuses is dropped, as
            // one more fault (a slow clock); `run_until` ticks only idle
            // members.
            let member = self.nodes[i].member.as_mut().unwrap();
            if member.tick() {
                self.check(i)?;
            }
        }
        self.watch_progress()?;
        self.watch_election()
    }

    /// While the network is healthy (no fault drawn, no split, every
    /// member up, delivery keeping up) and one leader leads the newest term
    /// unchanged, every follower it does not report behind or blocked
    /// comes to hold the leader's durable entry, as it was when the watch
    /// began, by a deadline ([`World::deadline`]). The watch starts again
    /// from each entry reached, so it holds while writes go on.
    fn watch_progress(&mut self) -> Outcome {
        let healthy = self.split.is_none()
            && self.back == Return::Idle
            && !self.lose_gives
            && self.delay_gives == 0
            && self.nodes.iter().all(|n| n.member.is_some())
            && (!self.faults || (self.storm.weight == 0 && !self.lag));
        let newest = self.oracle.leaders.keys().next_back().copied();
        let leader = self
            .leading()
            .filter(|l| Some(self.core_of(*l).term()) == newest);
        let Some(l) = leader.filter(|_| healthy) else {
            for f in 0..self.nodes.len() {
                self.unwatch(f);
            }
            return Ok(());
        };
        let term = self.core_of(l).term();
        let to_durable = self.core_of(l).durable().index;
        for f in 0..self.nodes.len() {
            // A watch of another leader or term ends without a verdict.
            if f == l || self.watch[f].is_some_and(|w| w.3 != l || w.4 != term) {
                self.unwatch(f);
            }
            if f == l {
                // The leader is not judged.
                self.judged(f);
                continue;
            }
            if self.excused(l, f)? {
                if self.watch[f].take().is_some() {
                    self.cov.progress_excused += 1;
                }
                self.judged(f);
                continue;
            }
            let durable = self.nodes[f]
                .member
                .as_ref()
                .unwrap()
                .store
                .durable_entry()
                .0;
            if let Some((start, target, deadline, _, _)) = self.watch[f] {
                // A member in repair must also have left it (section 7.5).
                let left = !self.fenced_on_disk(f);
                if durable >= target && self.meet(f, l).is_some_and(|m| m >= target) && left {
                    self.cov.progress_reached += 1;
                    self.judged(f);
                    self.watch[f] = None;
                } else if self.now >= deadline {
                    let knows = self.core_of(l).progress.get(&self.ids[f]).copied();
                    let reported = (
                        self.core_of(l).behind().contains(&self.ids[f]),
                        self.core_of(l)
                            .blocked()
                            .into_iter()
                            .find(|b| b.0 == self.ids[f]),
                    );
                    let fc = self.core_of(f);
                    let (fr, ft, fl, fe) = (fc.role(), fc.term(), fc.last().index, fc.repair());
                    return Err(self.fail(
                        Check::Progress,
                        format!(
                            "member {f} heard from leader {l} of term {term} on a healthy \
                             network since tick {start}, and is at {durable}, short of \
                             {target} or still in repair ({fe:?}); the leader knows {knows:?}; \
                             reported (behind, blocked) {reported:?}, which the disks do not \
                             confirm; the follower is {fr:?} in term {ft}, last {fl}"
                        ),
                    ));
                }
            }
            // A new target, unless the phase is closing and the member has
            // its verdict.
            let pending = self.closing.as_ref().is_none_or(|p| p[f]);
            if self.watch[f].is_none() && pending {
                let deadline = self.deadline(f, l, to_durable);
                self.watch[f] = Some((self.now, to_durable, deadline, l, term));
            }
        }
        Ok(())
    }

    /// Member `f`'s watch ends without a verdict: in the close, it is
    /// watched again under the next leader in office.
    fn unwatch(&mut self, f: usize) {
        self.watch[f] = None;
    }

    /// Member `f`'s target has its verdict.
    fn judged(&mut self, f: usize) {
        if let Some(pending) = self.closing.as_mut() {
            pending[f] = false;
        }
    }

    /// Whether leader `l` reports follower `f` behind or blocked and the
    /// disks confirm it: what `f` lacks is retired from `l`'s log (their
    /// logs agree nowhere at or after `l`'s base), or the entry it refused
    /// was in `l`'s log (or is in the record, retired) and is larger than
    /// `f`'s largest.
    fn excused(&self, l: usize, f: usize) -> Outcome<bool> {
        let core = self.core_of(l);
        // In repair is no excuse: a member in repair recovers from the
        // leader in office (section 7.5). Nor is behind: the member copies
        // the leader's state.
        let Some((_, oversize)) = core.blocked().into_iter().find(|b| b.0 == self.ids[f]) else {
            return Ok(false);
        };
        // The entry's size: from the leader's log, or, once it retired the
        // entry (committed), from the record's entry there.
        let at = oversize.index;
        let size = if at > self.base_of(l) {
            let read = self
                .quiet(l, |m| m.store.read_wire(at, at, u64::MAX, u64::MAX))
                .unwrap()
                .map_err(|e| self.fail(Check::Progress, format!("member {l}'s log: {e}")))?;
            read.first()
                .filter(|e| e.index == at)
                .map(|e| e.payload.len() as u64)
        } else {
            self.oracle
                .hash(at)
                .and_then(|h| self.oracle.sizes.get(&(at, h)).copied())
        };
        let limit = self.config(f).max_entry;
        Ok(size.is_some_and(|size| size > limit))
    }

    /// By when follower `f` must hold leader `l`'s entry `target`: six
    /// election timeouts and ten ticks, and four ticks (a round trip of
    /// the slowest healthy network) for each entry of its log past where
    /// the two logs meet (a refusal steps back at least one run of a
    /// term) and for each batch it lacks from there; for a member in
    /// repair, a heartbeat and a round trip more, its request for its
    /// required end. The disks say where the logs meet.
    fn deadline(&self, f: usize, l: usize, target: u64) -> u64 {
        let (election, batch) = (self.timing.0, self.batch.0.max(1));
        let durable = self.nodes[f]
            .member
            .as_ref()
            .unwrap()
            .store
            .durable_entry()
            .0;
        // Where the logs meet, read from both disks once: each step back
        // reads and hashes an entry on each.
        let met = self.meet(f, l);
        let meet = met.unwrap_or(0);
        let back = durable.saturating_sub(meet) + 1;
        let forward = target.saturating_sub(meet) / batch + 1;
        let repair = if self.fenced_on_disk(f) {
            self.timing.1 + 4
        } else {
            0
        };
        // Behind the leader's base: the copy of its state, a round trip for
        // each answer's pages and the pin's end and a new offer if the copy
        // fails, on top.
        let copy = if met.is_none() {
            let pages = self
                .quiet(l, |m| m.store.trees_whole().unwrap_or(0))
                .unwrap_or(0);
            4 * pages + 8 * election
        } else {
            0
        };
        self.now + 6 * election + 4 * (back + forward) + 10 + repair + copy
    }

    /// The copies of section 7.5, "State, as built", after every step of
    /// member `i`: a copy it takes is one the rule allows (offered by the
    /// leader it follows in its term, of a state past its published entry);
    /// a pin it holds as a leader is one its core still holds, of a member
    /// it reports behind, asked within the bound, unless the action that
    /// ends it is queued.
    fn check_copies(&mut self, i: usize) -> Outcome {
        let member = self.nodes[i].member.as_ref().unwrap();
        let core = &member.core;
        if let Some(r) = core.receiving() {
            let follows = core.role() == Role::Follower && core.leader() == Some(r.leader);
            if !follows || r.term != core.term() || r.at.index <= core.published() {
                return Err(self.fail(
                    Check::StateTaken,
                    format!(
                        "member {i} holds a copy the rule does not allow: {r:?}, while {:?} in \
                         term {} following {:?}, published {}",
                        core.role(),
                        core.term(),
                        core.leader(),
                        core.published()
                    ),
                ));
            }
        }
        let pinned = member.store.pinned();
        self.cov.pins_most = self.cov.pins_most.max(pinned.len() as u64);
        let ending = |to: ServerId| {
            member
                .queue
                .iter()
                .any(|a| matches!(a, Action::Unpin(None)) || *a == Action::Unpin(Some(to)))
        };
        let bound = 2 * self.timing.0 + 1;
        let age = 64 * self.timing.0 + 1;
        for (to, copy, start, entry) in pinned {
            let held = core.role() == Role::Leader
                && core.behind().contains(&to)
                && core.progress.get(&to).is_some_and(|p| {
                    p.copy.is_some_and(|c| {
                        c.copy == copy
                            && c.start == start
                            && core.ticks - c.heard <= bound
                            && core.ticks - c.opened <= age
                    })
                });
            if !held && !ending(to) {
                return Err(self.fail(
                    Check::Pinned,
                    format!(
                        "member {i}, {:?} in term {}, holds a pin of entry {entry} for copy \
                         {copy} of member {} (start {start}), which its core does not hold \
                         for a member it reports behind and that asked within the bound",
                        core.role(),
                        core.term(),
                        self.who(to)
                    ),
                ));
            }
        }
        // Between steps no unit is open: a page held is a copy's, and the
        // member takes no copy (section 7.5: a copy dropped gives back what
        // it took).
        let held = member.store.space().held;
        if held > 0 && !member.store.copy_open() {
            return Err(self.fail(
                Check::CopyHeld,
                format!("member {i}'s page file holds {held} pages, and it takes no copy"),
            ));
        }
        Ok(())
    }

    /// A leader gives a copy's pages only from a state it still pins, and
    /// while its log still holds the entry after that state (section 7.5).
    fn check_give(&mut self, i: usize, to: ServerId, copy: u64, m: &Message) -> Outcome {
        if !matches!(m.body, Body::StateGive { .. }) {
            return Ok(());
        }
        let store = &self.nodes[i].member.as_ref().unwrap().store;
        let pinned = store
            .pinned()
            .into_iter()
            .find(|p| p.0 == to && p.1 == copy);
        let base = store.log_base().index;
        match pinned {
            Some((_, _, _, entry)) if base <= entry => Ok(()),
            _ => Err(self.fail(
                Check::Pinned,
                format!(
                    "member {i} gave copy {copy} to member {} from {pinned:?}, its log's base \
                     at {base}: the state is not pinned, or the log retired past it",
                    self.who(to)
                ),
            )),
        }
    }

    /// What an install left on member `i`'s disk (section 7.5; format
    /// section 6.8): every page of the installed trees reads back checked;
    /// both copies of `state` have the marker at or after the installed
    /// entry; the log begins after it or holds it with its hash. Its root
    /// hashes are compared with every other member's at that entry as an
    /// applied entry's are ([`World::check_applied`]).
    /// The drawn damage of a copy's messages in flight, in one schedule in
    /// two, from a stream of its own (section 7.1, "Trust"; the narrow
    /// re-check of #1896's round 4). Half the answers that carry rows have
    /// one row's hash replaced by the receiving member's own root of that
    /// name, where it holds one ([`World::own_root`]): the value that
    /// passes every check of pages. Otherwise one answer that carries rows
    /// in two, half the time in its rows, and one other message of a copy
    /// in three, an offer, a request or an answer, has one field changed,
    /// drawn among all of them, or is replayed, mixed or doubled: besides a
    /// bit flipped, an earlier answer to the same member, of any copy and
    /// pin, sent again under this answer's copy number, and the rows of
    /// this answer replaced by an earlier answer's of another copy at the
    /// same positions. The
    /// envelope's term is raised or lowered by one, and its start lowered:
    /// a start raised makes the receiver pass over the sender until its
    /// next start passes it, a rule of every message that only the
    /// transport's authentication guards (section 7.1), so it is not
    /// drawn. What is sent besides the message, by kind, counted.
    fn tamper(&mut self, m: &mut Message) -> Vec<Message> {
        let to = self.who(m.to);
        let Some(r) = self.tamper.as_mut() else {
            return Vec::new();
        };
        let copy_message = matches!(
            m.body,
            Body::StateOffer { .. } | Body::StateWant { .. } | Body::StateGive { .. }
        );
        if !copy_message {
            return Vec::new();
        }
        let honest = m.clone();
        let mut extra = Vec::new();
        let mut kind = None;
        // Half the answers that carry rows get the receiver's own root in
        // one, where it holds a tree of that name under another root: the
        // value a check of pages alone passes, drawn often enough that a
        // check of the table left out is found by seeds.
        let rows = matches!(&m.body, Body::StateGive { give, .. } if !give.rows.is_empty());
        if rows && r.one_in(2) {
            if let Body::StateGive { give, .. } = &mut m.body {
                kind = self
                    .own_root(to, give)
                    .map(|_| "answer: a row given the member's own root");
            }
        }
        let r = self.tamper.as_mut().expect("drawn above");
        // Of the rest, an answer that carries rows is damaged one time in
        // two, and in its rows most often; any other message one in three.
        let odds = if rows { 2 } else { 3 };
        if kind.is_none() && r.one_in(odds) {
            let bit = |r: &mut Rng, bits: u64| 1u64 << r.below(bits);
            let envelope = r.one_in(8);
            if envelope {
                kind = Some(match r.below(3) {
                    0 if m.term < MAX_TERM => {
                        m.term += 1;
                        "envelope: term raised"
                    }
                    1 if m.term > 1 => {
                        m.term -= 1;
                        "envelope: term lowered"
                    }
                    _ if m.start > 0 => {
                        m.start -= 1;
                        "envelope: start lowered"
                    }
                    _ => {
                        m.term += 1;
                        "envelope: term raised"
                    }
                });
            } else {
                let term = m.term;
                kind = match &mut m.body {
                    Body::StateOffer {
                        start,
                        copy,
                        at,
                        hash,
                        format,
                        trees,
                        pages,
                        digest,
                    } => Some(match r.below(9) {
                        0 => {
                            *start ^= bit(r, 8);
                            "offer: member's start"
                        }
                        1 => {
                            *copy ^= bit(r, 8);
                            "offer: copy number"
                        }
                        2 if at.index < crate::log::MAX_INDEX => {
                            at.index += 1;
                            "offer: entry's index"
                        }
                        3 if at.term < term => {
                            at.term += 1;
                            "offer: entry's term"
                        }
                        4 => {
                            *format ^= 1 << r.below(8);
                            "offer: tree format"
                        }
                        5 => {
                            *trees ^= 1 << r.below(12);
                            "offer: number of trees"
                        }
                        6 => {
                            *pages ^= bit(r, 16);
                            "offer: pages declared"
                        }
                        7 => {
                            digest[r.below(32) as usize] ^= 1 << r.below(8);
                            "offer: digest"
                        }
                        _ => {
                            hash[r.below(32) as usize] ^= 1 << r.below(8);
                            "offer: entry's hash"
                        }
                    }),
                    Body::StateWant { copy, want } => Some(match r.below(5) {
                        0 => {
                            *copy ^= bit(r, 8);
                            "request: copy number"
                        }
                        1 => {
                            want.rows = match want.rows {
                                Some(k) if r.one_in(2) => Some(k ^ (1 << r.below(12))),
                                Some(_) => None,
                                None => Some(r.below(8) as u32),
                            };
                            "request: rows from"
                        }
                        2 if !want.places.is_empty() => {
                            let k = r.below(want.places.len() as u64) as usize;
                            want.places[k].tree ^= 1 << r.below(4);
                            "request: a place's tree"
                        }
                        3 if !want.places.is_empty() => {
                            let k = r.below(want.places.len() as u64) as usize;
                            let path = &mut want.places[k].path;
                            match path.last_mut() {
                                Some(step) => *step ^= 1 << r.below(4),
                                None => path.push(r.below(4) as u16),
                            }
                            "request: a place's path"
                        }
                        _ if !want.places.is_empty() => {
                            let k = r.below(want.places.len() as u64) as usize;
                            want.places.remove(k);
                            "request: a place left out"
                        }
                        _ => {
                            *copy ^= 1;
                            "request: copy number"
                        }
                    }),
                    Body::StateGive { copy, give } => {
                        let rows = !give.rows.is_empty();
                        let pages = !give.pages.is_empty();
                        let pick = if rows && r.one_in(2) {
                            [2, 3, 4, 5, 8][r.below(5) as usize]
                        } else {
                            1 + r.below(10)
                        };
                        match pick {
                            1 => {
                                *copy ^= bit(r, 8);
                                Some("answer: copy number")
                            }
                            2 if rows => {
                                let k = r.below(give.rows.len() as u64) as usize;
                                give.rows[k].index ^= 1 << r.below(12);
                                Some("answer: a row's position")
                            }
                            3 if rows => {
                                let k = r.below(give.rows.len() as u64) as usize;
                                let row = &mut give.rows[k];
                                let mut name = row.name.as_bytes().to_vec();
                                let last = name.len() - 1;
                                name[last] ^= 1 << r.below(3);
                                row.name = TreeName::new(name).expect("a name of the same length");
                                Some("answer: a row's name")
                            }
                            4 if rows => {
                                let k = r.below(give.rows.len() as u64) as usize;
                                give.rows[k].hash.0[r.below(32) as usize] ^= 1 << r.below(8);
                                Some("answer: a row's hash")
                            }
                            5 if rows => {
                                if r.one_in(2) {
                                    give.rows.pop();
                                } else {
                                    give.rows.remove(0);
                                }
                                Some("answer: a row left out")
                            }
                            6 if pages => {
                                let k = r.below(give.pages.len() as u64) as usize;
                                let place = &mut give.pages[k].0;
                                match place.path.last_mut() {
                                    Some(step) if r.one_in(2) => *step ^= 1 << r.below(4),
                                    _ => place.tree ^= 1 << r.below(4),
                                }
                                Some("answer: a page's place")
                            }
                            7 => {
                                // An earlier answer to this member, of any
                                // copy and pin, under this one's number.
                                let past = self.gives_sent.get(&to).filter(|p| !p.is_empty());
                                past.map(|p| {
                                    let mut again = p[r.below(p.len() as u64) as usize].clone();
                                    if let Body::StateGive { copy: c, .. } = &mut again.body {
                                        *c = *copy;
                                    }
                                    again.term = honest.term;
                                    again.start = honest.start;
                                    extra.push(again);
                                    "answer: an earlier one replayed under this copy"
                                })
                            }
                            8 if rows => {
                                // The rows of an earlier answer of another
                                // copy at the same positions.
                                let first = give.rows[0].index;
                                let other = self.gives_sent.get(&to).and_then(|p| {
                                    p.iter().rev().find_map(|x| match &x.body {
                                        Body::StateGive { copy: c, give: g }
                                            if *c != *copy
                                                && g.rows
                                                    .first()
                                                    .is_some_and(|w| w.index == first) =>
                                        {
                                            Some(g.rows.clone())
                                        }
                                        _ => None,
                                    })
                                });
                                other.and_then(|rows| {
                                    let n = rows.len().min(give.rows.len());
                                    let cut = 1 + r.below(n as u64) as usize;
                                    (give.rows[..cut] != rows[..cut]).then(|| {
                                        give.rows[..cut].clone_from_slice(&rows[..cut]);
                                        "answer: rows mixed with another copy's"
                                    })
                                })
                            }
                            9 => {
                                extra.push(honest.clone());
                                Some("answer: doubled")
                            }
                            _ => {
                                *copy ^= 1;
                                Some("answer: copy number")
                            }
                        }
                    }
                    _ => None,
                };
            }
        }
        if let Some(kind) = kind {
            *self.cov.damage.entry(kind).or_default() += 1;
        }
        if matches!(honest.body, Body::StateGive { .. }) {
            let past = self.gives_sent.entry(to).or_default();
            past.push_back(honest);
            if past.len() > 16 {
                past.pop_front();
            }
        }
        extra
    }

    /// Records the table of the checkpoint leader `i` pinned for the member
    /// it offers a copy to, as its disk holds it: two leaders' checkpoints
    /// at the same entry hold the same state.
    fn record_table(&mut self, i: usize, to: ServerId) -> Outcome {
        let store = &self.nodes[i].member.as_ref().unwrap().store;
        let Some((index, table)) = store.pinned_table(to) else {
            return Ok(());
        };
        match self.tables.get(&index) {
            Some(known) if *known != table => Err(self.fail(
                Check::SameState,
                format!(
                    "member {i} pinned a checkpoint at entry {index} with other root hashes than \
                     another leader's there"
                ),
            )),
            Some(_) => Ok(()),
            None => {
                self.tables.insert(index, table);
                Ok(())
            }
        }
    }

    /// Gives the first row of `give` whose name member `to` holds under
    /// another root the hash of `to`'s own: a value that passes every
    /// check a page could make, since `to` keeps its own tree and asks for
    /// nothing of it. The row changed, when there is one.
    fn own_root(&mut self, to: usize, give: &mut crate::copy::Give) -> Option<usize> {
        let own = self.nodes[to].member.as_ref()?.store.root_hashes();
        let (k, hash) = give.rows.iter().enumerate().find_map(|(k, row)| {
            own.iter()
                .find(|(n, h)| *n == row.name && *h != row.hash)
                .map(|(_, h)| (k, *h))
        })?;
        give.rows[k].hash = hash;
        self.cov.own_root_damage += 1;
        Some(k)
    }

    /// Damages the rows of `give`, an answer to member `to`, as `damage`
    /// says: a fixed schedule's one fault of a kind [`World::tamper`] draws.
    fn damage_rows(&mut self, to: usize, give: &mut crate::copy::Give, damage: RowDamage) {
        let last = give.rows.len() - 1;
        match damage {
            RowDamage::Name => {
                let mut name = give.rows[last].name.as_bytes().to_vec();
                name[0] ^= 0x10;
                give.rows[last].name = TreeName::new(name).expect("a name of the same length");
            }
            RowDamage::Hash => give.rows[last].hash.0[0] ^= 1,
            RowDamage::Position => give.rows[1].index ^= 1 << 4,
            RowDamage::LastLeftOut => {
                give.rows.pop();
            }
            RowDamage::FirstLeftOut => {
                give.rows.remove(0);
            }
            RowDamage::OwnRoot => {
                assert!(
                    self.own_root(to, give).is_some(),
                    "no row to give an own root"
                );
            }
            RowDamage::Mixed(rows) => {
                let n = rows.len().min(give.rows.len());
                give.rows[..n].clone_from_slice(&rows[..n]);
            }
        }
    }

    /// Member `i`'s state at entry `at`, once it installed the state there
    /// or opened on it, against the checkpoint a leader pinned there: every
    /// tree's name and root hash the same (section 7.5, "State, as
    /// built"). A table changed in flight, a row given another root, an
    /// answer of another copy or a stale one taken: a member that installs
    /// any of them holds another tree than the state it was offered, also
    /// when the open after a crash finishes the install.
    fn check_installed_roots(&self, i: usize, at: u64, roots: &[(TreeName, Hash)]) -> Outcome {
        let Some(table) = self.tables.get(&at) else {
            return Ok(());
        };
        if roots == table.as_slice() {
            return Ok(());
        }
        let differs = table
            .iter()
            .zip(roots)
            .find(|(a, b)| a != b)
            .map(|((n, _), (m, _))| format!("{n} where it holds {m}"))
            .unwrap_or_else(|| format!("{} trees where it holds {}", table.len(), roots.len()));
        Err(self.fail(
            Check::Installed,
            format!(
                "member {i}'s state at entry {at}, installed or opened on, has other root hashes \
                 than the checkpoint a leader pinned there: the first that differs, {differs}"
            ),
        ))
    }

    fn check_installed(&mut self, i: usize, installed: crate::store::Installed) -> Outcome {
        let at = installed.at;
        // The installed trees, against the checkpoint the leader pinned at
        // that entry; again at the end of the schedule.
        let roots = self.nodes[i].member.as_ref().unwrap().store.root_hashes();
        self.check_installed_roots(i, at.index, &roots)?;
        self.installed.push((i, at.index, roots));
        // Every read of the disk here with the faults off.
        let (whole, base, holds, durable) = self
            .quiet(i, |m| {
                let holds = m
                    .store
                    .entry_at(at.index)
                    .ok()
                    .flatten()
                    .is_some_and(|(t, h)| t == at.term && h == at.hash.0);
                (
                    m.store.trees_whole(),
                    m.store.log_base(),
                    holds,
                    m.store.durable_entry().0,
                )
            })
            .unwrap();
        // A crash placed at a disk call these reads made: the member lost
        // power there, and nothing is judged of a disk it no longer reads.
        if self.power_lost(i)? {
            return Ok(());
        }
        if let Err(e) = whole {
            return Err(self.fail(
                Check::Installed,
                format!(
                    "member {i} installed a state at {} with a page that fails: {e}",
                    at.index
                ),
            ));
        }
        let markers: Vec<Option<u64>> = self
            .state_copies(i)
            .iter()
            .map(|c| c.map(|v| v.marker.index))
            .collect();
        if markers.iter().flatten().any(|m| *m < at.index) {
            return Err(self.fail(
                Check::Installed,
                format!(
                    "member {i} installed a state at {} with a copy of its state's marker \
                     before it: {markers:?}",
                    at.index
                ),
            ));
        }
        // The state installed is the committed one at its entry: the entry's
        // term and hash too, which the offer gave.
        let committed = at
            .index
            .checked_sub(1)
            .and_then(|k| self.oracle.committed.get(k as usize).copied());
        if committed.is_some_and(|c| c != (at.term, at.hash.0)) {
            return Err(self.fail(
                Check::Installed,
                format!(
                    "member {i} installed a state under entry {} of term {}, which is not the \
                     committed entry there: {:?}",
                    at.index,
                    at.term,
                    committed.map(|(t, _)| t)
                ),
            ));
        }
        if !(base.index == at.index || (holds && base.index < at.index)) || durable < at.index {
            return Err(self.fail(
                Check::Installed,
                format!(
                    "member {i} installed a state at {} and its log's base is {base:?}, its \
                     durable entry {durable}: the log neither begins after the state's entry nor \
                     holds it",
                    at.index
                ),
            ));
        }
        Ok(())
    }

    /// Opens member `i`'s store again. In a schedule that draws them, a
    /// fault that leads to repair is drawn first ([`World::injure`]). The
    /// open must come up fenced when it found a sign that the member may
    /// have lost what it acknowledged, and at every start after one that
    /// came up fenced until the member cleared its record (section 7.5); a
    /// clearing cut short may have landed or not. Its term is never below
    /// one its `state` recorded before.
    fn open(&mut self, i: usize) -> Outcome {
        let cfg = self.config(i);
        let store = self.setup.store;
        self.nodes[i].sim.restart();
        if self.faults {
            self.injure(i);
        }
        let node = &mut self.nodes[i];
        let before = disk_faults(&node.sim);
        node.bad_live = None;
        let fs: Arc<dyn crate::sys::Fs> = match &node.bad {
            Some(place) => {
                let flaky = crate::store::tests::Flaky::new(&node.sim);
                *flaky.bad.lock().unwrap() = Some(place.clone());
                node.bad_live = Some(flaky.bad.clone());
                Arc::new(flaky)
            }
            None => Arc::new(node.sim.fs()),
        };
        let opened = Member::open(fs, store, cfg).map_err(|e| e.to_string());
        let halted = node.sim.halted();
        let faulted = disk_faults(&node.sim) != before;
        match opened {
            Ok(_) if halted => {
                // The power failed in work the open does not report.
                self.cov.failed_opens += 1;
                self.nodes[i].down_until = self.now + 1 + self.rng.below(4);
                Ok(())
            }
            Ok((member, opened)) => {
                if opened.passed_over_state.is_some() {
                    self.cov.passed_over_state += 1;
                }
                let lost_batch = opened.last_batch_may_be_lost;
                let unreadable = opened.log.unreadable_end.is_some();
                self.cov.signs_lost_batch += u64::from(lost_batch);
                self.cov.signs_unreadable_end += u64::from(unreadable);
                let fenced = member.core().repair().is_some();
                self.cov.fenced_opens += u64::from(fenced);
                let earlier = self.nodes[i].fenced_at;
                let cut_short = std::mem::take(&mut self.nodes[i].leave_cut_short);
                let term = member.core().term();
                let floor = self.nodes[i].term_floor;
                if term < floor {
                    return Err(self.fail(
                        Check::TermKept,
                        format!(
                            "member {i} came up in term {term}; its state recorded term {floor} \
                             before"
                        ),
                    ));
                }
                if self.judge_fence {
                    if (lost_batch || unreadable) && !fenced {
                        return Err(self.fail(
                            Check::FenceFound,
                            format!(
                                "member {i}'s open found a sign that it may have lost what it \
                                 acknowledged (no whole batch after a copy of state passed \
                                 over: {lost_batch}; an unreadable end: {unreadable}), and it \
                                 came up unfenced"
                            ),
                        ));
                    }
                    if let Some(at) = earlier.filter(|_| !fenced && !cut_short) {
                        return Err(self.fail(
                            Check::FenceKept,
                            format!(
                                "member {i} was fenced at its start at tick {at}, and came up \
                                 unfenced"
                            ),
                        ));
                    }
                }
                let now = self.now;
                let last = member.core().last().index;
                let node = &mut self.nodes[i];
                if !fenced && cut_short {
                    // The clearing that was cut short landed.
                    node.fenced_at = None;
                    node.end_sim = None;
                }
                if fenced || lost_batch || unreadable {
                    if node.fenced_at.is_none() {
                        // A repair begins: no answer has given it an end.
                        node.end_sim = None;
                    }
                    node.fenced_at.get_or_insert(now);
                }
                node.term_floor = node.term_floor.max(term);
                node.wrote = false;
                node.first_fenced_message = fenced || lost_batch || unreadable;
                node.last_at_open = last;
                node.member = Some(member);
                node.seen_committed = 0;
                node.seen_published = 0;
                node.seen_durable = (0, [0; 32]);
                node.was_leader = false;
                node.lead_mark = None;
                node.up_since = self.now;
                node.answering = None;
                node.unruled.clear();
                node.acked = false;
                self.cov.restarts += 1;
                self.check_state_at_open(i)?;
                self.check(i)
            }
            Err(e) => {
                // With the fence planted away, an unreadable end fails the
                // open, as it did before part 2.
                let unfenced = !self.judge_fence && self.nodes[i].bad.is_some();
                if !halted && !faulted && !unfenced {
                    return Err(self.fail(
                        Check::Start,
                        format!("member {i} did not start, with no fault: {e}"),
                    ));
                }
                self.cov.failed_opens += 1;
                let node = &mut self.nodes[i];
                node.down_until = self.now + 1 + self.rng.below(4);
                Ok(())
            }
        }
    }

    /// In a schedule that draws them, a fault that leads to repair (section
    /// 7.5) on member `i`'s disk before it starts, each leaving what a real
    /// disk could leave: the newest copy of `state` damaged, or unreadable,
    /// alone, or with the log's tail after the marker the other copy holds
    /// damaged, cut short or missing its batch; a place at the log's end
    /// that cannot be read, alone or with a damaged copy. Never a flushed
    /// batch lost with both copies whole and agreeing (section 6.12, "What
    /// is not found"), never both copies, and never a place at or before
    /// the marker. Drawn more often after the member acknowledged an entry,
    /// where a lost advance matters. An unreadable place in a fenced member's
    /// log stays for the next start half the time; one in `state` lasts a
    /// start, since the open writes over the slot it passed over.
    fn injure(&mut self, i: usize) {
        let Some(mut r) = self.repair.take() else {
            return;
        };
        let node = &mut self.nodes[i];
        // A place stays only where nothing writes over it: in the log of a
        // fenced member, which appends nothing. One in `state` lasts a
        // start: the open writes a new copy over the slot it passed over,
        // and a sector that failed that copy's reads too would be a second
        // fault, which with the other slot torn by a crash leaves no valid
        // copy (seed 1000202), a case the simulator does not draw.
        let stays = node.bad.as_ref().is_some_and(|(path, _)| {
            path != crate::state::FILE && node.fenced_at.is_some() && !node.wrote
        });
        if node.bad.is_some() && (!stays || r.one_in(2)) {
            node.bad = None;
        }
        let acked = node.acked;
        node.acked = false;
        if node.bad.is_none() && r.one_in(if acked { 2 } else { 10 }) {
            // After an acknowledgement, mostly a lost advance with its batch.
            let shape = if acked && r.one_in(2) {
                [2, 3, 5][r.below(3) as usize]
            } else {
                r.below(6)
            };
            let tail = r.below(3);
            node.sim.set_rates(Rates::default());
            let done = injure(&node.sim, shape, tail, node.seen_published);
            if let Some((state, tail, bad)) = done {
                node.bad = bad;
                let c = &mut self.cov;
                match state {
                    Some(true) => c.state_unreadable += 1,
                    Some(false) => c.state_damaged += 1,
                    None => {}
                }
                match tail {
                    Some(0) => c.tail_damaged += 1,
                    Some(1) => c.tail_torn += 1,
                    Some(_) => c.tail_missing += 1,
                    None => {}
                }
                if shape >= 4 {
                    c.end_unreadable += 1;
                }
            }
        }
        self.repair = Some(r);
    }

    /// A client's entry at the serving leader, if one serves and is idle.
    fn propose(&mut self) -> Outcome {
        // While a returning leader's acknowledgements are held back, the
        // client writes only to it: its entries the others will cut grow
        // past what the next leader commits.
        let only = match self.back {
            Return::Apart { l, .. } | Return::Cut { l, .. } | Return::Elect { l, .. } => Some(l),
            Return::Idle => None,
        };
        // A deposed leader's tail ([`Tail`]): the leader cut off takes the
        // entries [`World::steer_tail`] writes to it, as far as `own` past
        // where it was cut off, and no others.
        let tail = match self.tail {
            Tail::Writing { l, from, own, .. } => Some((l, from + own)),
            Tail::Idle => None,
        };
        let to_tail = std::mem::take(&mut self.tail_write);
        let Some(i) = self.up().into_iter().find(|i| {
            // A client waits for its answers: at most four entries the
            // leader has not committed.
            let m = self.nodes[*i].member.as_ref().unwrap();
            let room = match tail {
                Some((l, upto)) if l == *i => to_tail && m.core.last().index < upto,
                _ => !to_tail && m.core.last().index < m.core.committed() + 4,
            };
            only.is_none_or(|o| o == *i) && m.core.serving() && m.idle() && room
        }) else {
            return Ok(());
        };
        let (id, term) = {
            let core = &self.nodes[i].member.as_ref().unwrap().core;
            (core.me(), core.term())
        };
        if self.client.leader != Some((id, term)) {
            // A new leader: the groups opened at the last one are its
            // `empty` entry's to discard.
            self.client.leader = Some((id, term));
            self.client.groups.clear();
        }
        let files = self
            .quiet(i, |m| -> Result<Vec<u64>, String> {
                let view = m.store.view().map_err(|e| e.to_string())?;
                let tree = view.store_tree().map_err(|e| e.to_string())?;
                let files = match tree {
                    Some(t) => t.files().map_err(|e| e.to_string())?,
                    None => Vec::new(),
                };
                Ok(files.into_iter().map(|(id, _)| id).collect())
            })
            .unwrap()
            .map_err(|e| self.fail(Check::View, format!("the leader's view: {e}")))?;
        let next = self.nodes[i].member.as_ref().unwrap().core.last().index + 1;
        let value = |rng: &mut Rng| {
            let mut v = vec![0u8; rng.below(80) as usize];
            rng.fill(&mut v);
            v
        };
        let (file, payload) = if files.is_empty() || self.rng.one_in(25) {
            self.client.names += 1;
            let name = format!("file {}", self.client.names).into_bytes();
            let added = FileEvent::Added {
                name,
                flags: 0,
                page0: vec![7; 16],
            };
            (next, Payload::File(added))
        } else if self.client.groups.len() < 2 && self.rng.one_in(12) {
            let file = self.pick(&files);
            let path = vec![b"g".to_vec(), next.to_be_bytes().to_vec()];
            let mut leaf = path.clone();
            leaf.push(vec![0]);
            let change = Change {
                group: Some(Group {
                    id: next,
                    step: Step::Open(vec![GroupPath { file, path }]),
                }),
                edits: vec![Edit::leaf(leaf, value(&mut self.rng))],
                ..Change::default()
            };
            self.client.groups.push((next, file));
            self.cov.groups_opened += 1;
            (file, Payload::Change(change))
        } else if !self.client.groups.is_empty() && self.rng.one_in(3) {
            let k = self.rng.below(self.client.groups.len() as u64) as usize;
            let (id, file) = self.client.groups[k];
            let change = if self.rng.one_in(3) {
                self.client.groups.remove(k);
                Change {
                    group: Some(Group {
                        id,
                        step: Step::Close,
                    }),
                    ..Change::default()
                }
            } else {
                let leaf = vec![
                    b"g".to_vec(),
                    id.to_be_bytes().to_vec(),
                    vec![self.rng.below(8) as u8],
                ];
                Change {
                    group: Some(Group {
                        id,
                        step: Step::Part,
                    }),
                    edits: vec![Edit::leaf(leaf, value(&mut self.rng))],
                    ..Change::default()
                }
            };
            (file, Payload::Change(change))
        } else {
            let file = self.pick(&files);
            let mut edits = Vec::new();
            for _ in 0..1 + self.rng.below(3) {
                let path = vec![b"r".to_vec(), vec![self.rng.below(24) as u8]];
                if self.rng.one_in(6) {
                    edits.push(Edit::delete(path));
                } else {
                    edits.push(Edit::leaf(path, value(&mut self.rng)));
                }
            }
            if self.small.is_some() && self.rng.one_in(5) {
                // An entry past the smaller largest entry.
                let path = vec![b"big".to_vec()];
                edits.push(Edit::leaf(path, vec![1; 2 * SMALL_ENTRY as usize]));
            }
            let change = Change {
                edits,
                ..Change::default()
            };
            (file, Payload::Change(change))
        };
        let member = self.nodes[i].member.as_mut().unwrap();
        if member.propose(file, payload) {
            self.check(i)?;
        }
        Ok(())
    }

    /// A leader that serves has its term's `empty` entry in its log,
    /// committed (the record's entry there) and published: what lets it
    /// serve (section 7.1). The leader of the newest term also holds every
    /// entry committed before its term; a deposed leader that has not heard
    /// yet serves too, which Raft allows, so only the newest term's is held
    /// to that.
    fn check_serving(&self, i: usize) -> Outcome {
        if self.nodes[i].sim.halted() {
            // Its power failed in this step: it is taken down next.
            return Ok(());
        }
        let member = self.nodes[i].member.as_ref().unwrap();
        let term = member.core.term();
        let empty = member.core.empty;
        let published = member.store.published().index;
        let base = member.store.log_base().index;
        // The term's first entry, as the disks showed it when it was
        // written (kept after logs retire it), is an `empty` at `empty`.
        let opening = self.oracle.opening.get(&term).copied();
        if opening != Some((empty, crate::entry::Kind::Empty.code())) {
            return Err(self.fail(
                Check::Serving,
                format!(
                    "leader {i} of term {term} serves, but its term opens with {opening:?} \
                     (index, kind), not an `empty` entry at {empty}"
                ),
            ));
        }
        let ours = if empty < base {
            // Retired by a checkpoint: the record's entry there is of its
            // term, which only it makes.
            let recorded = empty
                .checked_sub(1)
                .and_then(|k| self.oracle.committed.get(k as usize));
            recorded.is_some_and(|e| e.0 == term)
        } else {
            let entry = self
                .quiet(i, |m| m.store.entry_at(empty))
                .unwrap()
                .map_err(|e| self.fail(Check::Serving, format!("its log: {e}")))?;
            entry.is_some_and(|(t, h)| t == term && self.oracle.hash(empty) == Some(h))
        };
        if !ours || published < empty {
            return Err(self.fail(
                Check::Serving,
                format!(
                    "leader {i} of term {term} serves with its `empty` entry {empty} not its own, \
                     committed and published (published {published})"
                ),
            ));
        }
        if self.oracle.leaders.keys().next_back() != Some(&term) {
            return Ok(());
        }
        let before = self
            .oracle
            .committed
            .iter()
            .rposition(|e| e.0 < term)
            .map_or(0, |k| k as u64 + 1);
        if published < before {
            return Err(self.fail(
                Check::Serving,
                format!(
                    "leader {i} of term {term} serves with its state at entry {published}, \
                     before entry {before} committed in an earlier term"
                ),
            ));
        }
        Ok(())
    }

    fn checkpoint(&mut self, i: usize) -> Outcome {
        let before = disk_faults(&self.nodes[i].sim);
        let member = self.nodes[i].member.as_mut().unwrap();
        let result = member.checkpoint();
        if result.is_ok() && self.power_lost(i)? {
            return Ok(());
        }
        match result {
            Ok(true) => {
                self.cov.checkpoints += 1;
                self.check(i)
            }
            Ok(false) => Ok(()),
            Err(e) => self.failed(i, before, e.to_string()),
        }
    }

    /// A view taken on a member and held; the oldest of more than four is
    /// let go, after a last check that it reads what it read.
    fn view(&mut self) -> Outcome {
        let up = self.up();
        if up.is_empty() {
            return Ok(());
        }
        let i = self.pick(&up);
        let Some(Ok(view)) = self.quiet(i, |m| m.store.view()) else {
            return Ok(());
        };
        self.cov.views += 1;
        self.check_view(&view)?;
        self.views.push((i, view));
        if self.views.len() > 4 {
            let (_, old) = self.views.remove(0);
            self.check_view(&old)?;
        }
        Ok(())
    }

    /// A view is of a committed entry, and its trees are those of the
    /// state after that entry on every member that applied it.
    fn check_view(&self, view: &View) -> Outcome {
        let at = view.position();
        if at.index == 0 {
            return Ok(());
        }
        if self.oracle.hash(at.index) != Some(at.hash.0) {
            return Err(self.fail(
                Check::Published,
                format!("a view shows entry {}, which is not committed", at.index),
            ));
        }
        let roots: BTreeMap<TreeName, Hash> =
            view.roots().into_iter().map(|(n, r)| (n, r.hash)).collect();
        if let Some(known) = self.oracle.roots.get(&at.index) {
            let known: BTreeMap<TreeName, Hash> = known
                .iter()
                .filter(|(n, _)| !is_group(n))
                .cloned()
                .collect();
            if known != roots {
                return Err(self.fail(
                    Check::View,
                    format!(
                        "a view of entry {} reads other trees than the state there",
                        at.index
                    ),
                ));
            }
        }
        if let Err(e) = view.store_tree() {
            return Err(self.fail(Check::View, format!("a held view no longer reads: {e}")));
        }
        Ok(())
    }

    /// Whether a member other than leader `i` ends its log with an entry
    /// of a later term than the leader's entry at that place.
    fn diverged(&self, i: usize) -> bool {
        let Some(lead) = self.nodes[i].member.as_ref() else {
            return false;
        };
        self.nodes.iter().enumerate().any(|(j, n)| {
            let Some(m) = n.member.as_ref().filter(|_| j != i) else {
                return false;
            };
            let last = m.core.last();
            last.index > lead.core.base().index
                && lead.core.term_at(last.index).is_none_or(|t| t < last.term)
        })
    }

    /// The member that leads, if one is up and leads.
    fn leading(&self) -> Option<usize> {
        self.up()
            .into_iter()
            .find(|i| self.nodes[*i].member.as_ref().unwrap().core.role() == Role::Leader)
    }

    /// A member that is up to fault: the leader half the time.
    fn victim(&mut self, up: &[usize]) -> usize {
        match self.leading() {
            Some(l) if self.rng.one_in(2) => l,
            _ => self.pick(up),
        }
    }

    fn fault(&mut self) -> Outcome {
        let up = self.up();
        match self.rng.below(9) {
            0..=2 if !up.is_empty() => {
                let i = self.victim(&up);
                self.nodes[i].sim.crash(Fates::Drawn);
                self.nodes[i].member = None;
                self.nodes[i].down_until = self.now + 1 + self.rng.below(25);
                self.cov.power_losses += 1;
                self.cov.faults += 1;
            }
            3 | 4 if !up.is_empty() => {
                let i = self.victim(&up);
                self.nodes[i].member = None;
                self.nodes[i].down_until = self.now + 1 + self.rng.below(25);
                self.cov.stops += 1;
                self.cov.faults += 1;
            }
            5..=7
                if self.split.is_none() && self.back == Return::Idle && self.tail == Tail::Idle =>
            {
                let n = self.nodes.len();
                let mut side = vec![false; n];
                let leader = self.leading();
                if self.rng.one_in(2) {
                    // One member alone, the leader half the time.
                    let i = match leader {
                        Some(l) if self.rng.one_in(2) => l,
                        _ => self.rng.below(n as u64) as usize,
                    };
                    side[i] = true;
                } else {
                    for s in side.iter_mut() {
                        *s = self.rng.one_in(2);
                    }
                }
                let until = self.now + 5 + self.rng.below(40);
                self.split = Some((side, until));
                self.cov.splits += 1;
                self.cov.faults += 1;
            }
            _ if self.back == Return::Idle && self.tail == Tail::Idle => self.split = None,
            _ => {}
        }
        Ok(())
    }

    /// The simulator's record learns member `i`'s durable entry and the
    /// term its `state` records (module docs). The term's entries it holds
    /// join the term's chain, which one leader makes, so that two different
    /// entries of one term at one index are a breach. An entry is committed
    /// when a majority held that chain through it in its own term, as far as
    /// each was seen to hold it, whether or not they are up now. What it
    /// records it reads from member `i`'s disk.
    fn observe(&mut self, i: usize) -> Outcome {
        self.observe_as(i, false)
    }

    /// [`World::observe`]; with `again`, also when member `i` holds nothing
    /// new.
    fn observe_as(&mut self, i: usize, again: bool) -> Outcome {
        let Some(m) = self.nodes[i].member.as_ref() else {
            return Ok(());
        };
        let (index, term, tip) = m.store.durable_entry();
        let (saved, _) = m.store.saved_term();
        // What a member in repair holds counts for nothing (section 7.5).
        if index == 0 || term != saved || m.store.repair_record().is_some() {
            return Ok(());
        }
        let known = self.oracle.held[i].get(&term).copied().unwrap_or(0);
        if index > known {
            let base = m.store.log_base().index;
            let from = known.max(base) + 1;
            let read = self
                .quiet(i, |m| m.store.read_wire(from, index, u64::MAX, u64::MAX))
                .unwrap()
                .map_err(|e| self.fail(Check::LogMatching, format!("member {i}'s log: {e}")))?;
            let at_base = if index == base {
                self.quiet(i, |m| m.store.entry_at(base))
                    .unwrap()
                    .map_err(|e| self.fail(Check::LogMatching, format!("member {i}'s log: {e}")))?
            } else {
                None
            };
            self.record_held(i, term, index, tip, &read, at_base)?;
        } else if !again {
            return Ok(());
        }
        self.check_majority(i, term)
    }

    /// The record learns that member `i` holds term `term`'s chain through
    /// its durable entry `index`, of hash `tip`, from what its disk read:
    /// the term's entries after what it held before (`read`), and the
    /// checkpoint's entry when the tip is the log's base (`at_base`). The
    /// tip is counted only when that read shows it.
    fn record_held(
        &mut self,
        i: usize,
        term: u64,
        index: u64,
        tip: [u8; 32],
        read: &[Wire],
        at_base: Option<(u64, [u8; 32])>,
    ) -> Outcome {
        let shown = match at_base {
            Some(entry) => entry == (term, tip),
            None => read
                .iter()
                .any(|e| e.index == index && e.term == term && e.hash == tip),
        };
        if !shown {
            return Err(self.fail(
                Check::LogMatching,
                format!(
                    "member {i}'s durable entry {index} of term {term} is not in what its log \
                     reads"
                ),
            ));
        }
        for e in read {
            self.oracle
                .sizes
                .insert((e.index, e.hash), e.payload.len() as u64);
        }
        // One leader makes a term's entries, so two at one index are a
        // breach.
        let entries = read
            .iter()
            .filter(|e| e.term == term)
            .map(|e| (e.index, e.hash, Some(e.kind)))
            .chain(at_base.map(|(_, h)| (index, h, None)));
        for (at, hash, kind) in entries.collect::<Vec<_>>() {
            let chain = self.oracle.chains.entry(term).or_default();
            match chain.get(&at) {
                Some(h) if *h != hash => {
                    return Err(self.fail(
                        Check::LogMatching,
                        format!(
                            "member {i} holds another entry {at} of term {term} than the term's \
                             chain"
                        ),
                    ));
                }
                Some(_) => {}
                None => {
                    chain.insert(at, hash);
                }
            }
            if let Some(kind) = kind {
                let opening = self.oracle.opening.entry(term).or_insert((at, kind));
                if at < opening.0 {
                    *opening = (at, kind);
                }
            }
        }
        self.oracle.held[i].insert(term, index);
        Ok(())
    }

    /// The position of term `term`'s chain a majority has held: inside the
    /// record it must be the recorded entry, by the hash counted; past it,
    /// the record grows from member `i`'s disk if it holds that far.
    fn check_majority(&mut self, i: usize, term: u64) -> Outcome {
        let index = self.oracle.held[i].get(&term).copied().unwrap_or(0);
        let mut levels: Vec<u64> = self
            .oracle
            .held
            .iter()
            .map(|h| h.get(&term).copied().unwrap_or(0))
            .collect();
        levels.sort_unstable_by(|a, b| b.cmp(a));
        let committed = levels[self.nodes.len() / 2];
        let max = self.oracle.max();
        if committed == 0 {
            return Ok(());
        }
        let ours = |at: u64| {
            self.oracle
                .chains
                .get(&term)
                .and_then(|c| c.get(&at))
                .copied()
        };
        if committed <= max {
            // Every held position was counted with its hash: the majority's
            // must be there, and be the recorded entry.
            let Some(hash) = ours(committed) else {
                return Err(self.fail(
                    Check::LogMatching,
                    format!(
                        "a majority held term {term}'s chain through {committed}, but the record \
                         has no entry of the term there"
                    ),
                ));
            };
            if Some(hash) != self.oracle.hash(committed) {
                return Err(self.fail(
                    Check::LogMatching,
                    format!(
                        "entry {committed} of term {term}, held by a majority, is not the \
                         committed one"
                    ),
                ));
            }
            return Ok(());
        }
        // Past the record: where the record ends, the chain's entry, if the
        // term has one there, is the recorded one.
        if let (Some(hash), Some(recorded)) = (ours(max), self.oracle.hash(max)) {
            if hash != recorded {
                return Err(self.fail(
                    Check::LogMatching,
                    format!(
                        "entry {max} of term {term}, held by a majority, is not the committed one"
                    ),
                ));
            }
        }
        if index < committed {
            return Ok(());
        }
        if max > 0 {
            self.check_entry(i, max, Check::LogMatching, "the last committed entry")?;
        }
        let read = self
            .quiet(i, |m| {
                m.store.read_wire(max + 1, committed, u64::MAX, u64::MAX)
            })
            .unwrap()
            .map_err(|e| self.fail(Check::LogMatching, format!("member {i}'s log: {e}")))?;
        if read.len() as u64 != committed - max || read.first().map(|e| e.index) != Some(max + 1) {
            return Err(self.fail(
                Check::LogMatching,
                format!("member {i} holds entry {committed} without those after {max}"),
            ));
        }
        if read.last().map(|e| e.hash) != ours(committed) {
            return Err(self.fail(
                Check::LogMatching,
                format!("member {i}'s entry {committed} is not the one a majority held"),
            ));
        }
        for e in read {
            let size = e.payload.len() as u64;
            self.oracle.sizes.insert((e.index, e.hash), size);
            self.oracle.committed.push((e.term, e.hash));
        }
        Ok(())
    }

    /// The record of the log of term `term`'s leader `i` grows to its
    /// durable entry, read from its disk: from its base the first time it
    /// is seen leading, then each entry it made durable since.
    fn record_lead_log(&mut self, i: usize, term: u64) -> Outcome {
        let (durable, base) = self
            .quiet(i, |m| (m.store.durable_entry().0, m.store.log_base().index))
            .unwrap();
        let known = self
            .oracle
            .lead_logs
            .get(&term)
            .and_then(|l| l.keys().next_back().copied());
        if known.is_some_and(|k| k >= durable) {
            return Ok(());
        }
        let from = match known {
            Some(k) => k + 1,
            None => base,
        };
        let mut read: Vec<(u64, [u8; 32])> = Vec::new();
        if from == base {
            let at_base = self
                .quiet(i, |m| m.store.entry_at(base))
                .unwrap()
                .map_err(|e| self.fail(Check::LogMatching, format!("member {i}'s log: {e}")))?;
            read.extend(at_base.map(|(_, h)| (base, h)));
        }
        let first = from.max(base + 1);
        if first <= durable {
            let wire = self
                .quiet(i, |m| m.store.read_wire(first, durable, u64::MAX, u64::MAX))
                .unwrap()
                .map_err(|e| self.fail(Check::LogMatching, format!("member {i}'s log: {e}")))?;
            read.extend(wire.into_iter().map(|e| (e.index, e.hash)));
        }
        self.oracle.lead_logs.entry(term).or_default().extend(read);
        Ok(())
    }

    /// Logs `i` and `j` hold the same entry where they hold one of the same
    /// index and term: at the highest such place, which by the chain of
    /// hashes covers every place below it.
    fn check_matching(&self, i: usize, j: usize) -> Outcome {
        if self.nodes[i].sim.halted() || self.nodes[j].sim.halted() {
            // Its power failed in this step: it is taken down next.
            return Ok(());
        }
        let ends =
            |k: usize| self.quiet(k, |m| (m.store.durable_entry().0, m.store.log_base().index));
        let (Some((tip_i, base_i)), Some((tip_j, base_j))) = (ends(i), ends(j)) else {
            return Ok(());
        };
        let floor = base_i.max(base_j);
        let mut at = tip_i.min(tip_j);
        while at >= floor && at > 0 {
            // Inside the range both hold, every read must find an entry.
            let read = |k: usize| self.quiet(k, |m| m.store.entry_at(at)).unwrap();
            let (Ok(Some((t_i, h_i))), Ok(Some((t_j, h_j)))) = (read(i), read(j)) else {
                return Err(self.fail(
                    Check::LogMatching,
                    format!("members {i} and {j} both hold entry {at}, but it could not be read"),
                ));
            };
            if t_i == t_j {
                if h_i != h_j {
                    return Err(self.fail(
                        Check::LogMatching,
                        format!("members {i} and {j} hold different entries {at} of term {t_i}"),
                    ));
                }
                return Ok(());
            }
            at -= 1;
        }
        Ok(())
    }

    /// Member `i`'s log holds entry `index` as committed. An entry its log
    /// retired is covered by a checkpoint at the log's base, which must
    /// then be committed itself.
    fn check_entry(&self, i: usize, index: u64, check: Check, what: &str) -> Outcome {
        let base = self.quiet(i, |m| m.store.log_base().index).unwrap();
        if index < base {
            let at = self
                .quiet(i, |m| m.store.entry_hash(base))
                .unwrap()
                .map_err(|e| self.fail(check, format!("member {i}'s log: {e}")))?;
            if at.is_none() || at != self.oracle.hash(base) {
                return Err(self.fail(
                    Check::Published,
                    format!(
                        "member {i}'s log starts after entry {base}, which is not committed                          ({} committed)",
                        self.oracle.max()
                    ),
                ));
            }
            return Ok(());
        }
        let want = self.oracle.hash(index);
        let have = self
            .quiet(i, |m| m.store.entry_hash(index))
            .unwrap()
            .map_err(|e| self.fail(check, format!("member {i}'s log: {e}")))?;
        if want.is_none() || have != want {
            return Err(self.fail(
                check,
                format!(
                    "member {i}'s entry {index}, {what}, is not the committed entry ({} committed)",
                    self.oracle.max()
                ),
            ));
        }
        Ok(())
    }

    /// Every entry member `i` applied since the last check is committed,
    /// and its state after it has the root hashes of every other member's
    /// after the same entry.
    fn check_applied(&mut self, i: usize) -> Outcome {
        let applied = self.nodes[i].member.as_mut().unwrap().store.take_applied();
        for (index, hash, roots) in applied {
            self.cov.applied += 1;
            if self.oracle.hash(index) != Some(hash) {
                return Err(self.fail(
                    Check::Published,
                    format!(
                        "member {i} applied entry {index}, which is not committed ({} committed)",
                        self.oracle.max()
                    ),
                ));
            }
            // Not recorded by a schedule of thousands of trees.
            if roots.is_empty() {
                continue;
            }
            match self.oracle.roots.get(&index) {
                Some(known) if *known != roots => {
                    return Err(self.fail(
                        Check::SameState,
                        format!(
                            "member {i}'s state after entry {index} has other root hashes than \
                             another member's"
                        ),
                    ));
                }
                Some(_) => {}
                None => {
                    self.oracle.roots.insert(index, roots);
                }
            }
        }
        Ok(())
    }

    /// The checks after a step that involved member `i` (module docs).
    fn check(&mut self, i: usize) -> Outcome {
        if self.nodes[i].member.is_none() {
            return Ok(());
        }
        self.observe(i)?;
        self.check_applied(i)?;
        let member = self.nodes[i].member.as_ref().unwrap();
        let core = &member.core;
        let (role, term, id) = (core.role(), core.term(), core.me());
        // A member in repair stores nothing from a leader until both
        // copies of its `state` record a known required end (section 7.5).
        let last = core.last().index;
        let stored = last != self.nodes[i].last_at_open || self.nodes[i].wrote;
        if self.judge_fence && self.fenced(i) && stored && self.end_in_both(i).is_none() {
            return Err(self.fail(
                Check::FenceStore,
                format!(
                    "member {i}, in repair, took entries (its log ends at {last}, at {} when it \
                     opened) before both copies of its state recorded a known required end",
                    self.nodes[i].last_at_open
                ),
            ));
        }
        // A fenced member stands for nothing, leads nothing and serves
        // nothing (section 7.5).
        if self.judge_fence && self.fenced(i) && (role != Role::Follower || core.serving()) {
            return Err(self.fail(
                Check::FenceStand,
                format!(
                    "member {i}, fenced, is {role:?} in term {term}, serving: {}",
                    core.serving()
                ),
            ));
        }
        self.check_copies(i)?;
        let member = self.nodes[i].member.as_ref().unwrap();
        let core = &member.core;
        let decided = core.committed();
        let (d_index, _, d_hash) = member.store.durable_entry();
        self.cov.highest_term = self.cov.highest_term.max(term);
        if role == Role::Leader && decided > 0 {
            if decided > self.oracle.max() {
                // The record from the leader's own chain, before judging.
                self.observe_as(i, true)?;
            }
            if decided > self.oracle.max() {
                return Err(self.fail(
                    Check::EarlyCommit,
                    format!(
                        "leader {i} decided entry {decided} is committed; the disks show {}",
                        self.oracle.max()
                    ),
                ));
            }
            self.check_entry(
                i,
                decided,
                Check::EarlyCommit,
                "the committed entry it decided",
            )?;
        }
        if role == Role::Leader && self.nodes[i].member.as_ref().unwrap().core.serving() {
            self.check_serving(i)?;
        }
        // At most one leader per term; a leader holds every committed
        // entry.
        if role == Role::Leader && !self.nodes[i].was_leader {
            self.nodes[i].was_leader = true;
            match self.oracle.leaders.get(&term) {
                Some(other) if *other != id => {
                    return Err(self.fail(Check::OneLeader, format!("two leaders in term {term}")));
                }
                Some(_) => {}
                None => {
                    self.oracle.leaders.insert(term, id);
                    self.cov.elections += 1;
                    let open = self
                        .quiet(i, |m| {
                            m.store
                                .view()
                                .ok()
                                .and_then(|v| v.store_tree().ok().flatten()?.groups().ok())
                                .map_or(0, |g| g.len() as u64)
                        })
                        .unwrap();
                    self.cov.groups_left_open_at_an_election += open;
                }
            }
            let max = self.oracle.max();
            if max > 0 {
                if d_index < max {
                    return Err(self.fail(
                        Check::Completeness,
                        format!(
                            "member {i} was elected in term {term} with its log ending at \
                             {d_index}, before committed entry {max}"
                        ),
                    ));
                }
                self.check_entry(i, max, Check::Completeness, "at its election")?;
            }
        }
        if role != Role::Leader {
            self.nodes[i].was_leader = false;
        }
        // A leader keeps every entry of its log while it leads.
        if role == Role::Leader {
            if let Some((t, index, hash)) = self.nodes[i].lead_mark {
                if t == term && (index, hash) != (d_index, d_hash) {
                    let have = self
                        .quiet(i, |m| m.store.entry_hash(index))
                        .unwrap()
                        .map_err(|e| self.fail(Check::AppendOnly, format!("its log: {e}")))?;
                    if have != Some(hash) {
                        return Err(self.fail(
                            Check::AppendOnly,
                            format!("leader {i} of term {term} lost its entry {index}"),
                        ));
                    }
                }
            }
            self.nodes[i].lead_mark = Some((term, d_index, d_hash));
            self.record_lead_log(i, term)?;
            // It counts of each follower no more than the follower's
            // acknowledgements said (what a member in repair stored counts
            // for nothing, section 7.5).
            let core = &self.nodes[i].member.as_ref().unwrap().core;
            for (f, p) in &core.progress {
                let start = core.starts.get(f).copied().unwrap_or(0);
                let key = (i, core.term(), core.start(), *f, start);
                let acked = self.acks.get(&key).copied().unwrap_or(0);
                if p.matched > acked {
                    return Err(self.fail(
                        Check::Counted,
                        format!(
                            "leader {i} counts follower {} through entry {}; its \
                             acknowledgements said {acked}",
                            self.who(*f),
                            p.matched
                        ),
                    ));
                }
            }
        } else {
            self.nodes[i].lead_mark = None;
        }
        // Logs that hold an entry of the same index and term hold the same
        // entry.
        if (d_index, d_hash) != self.nodes[i].seen_durable {
            self.nodes[i].seen_durable = (d_index, d_hash);
            for j in self.up() {
                if j != i {
                    self.check_matching(i, j)?;
                }
            }
        }
        // The committed position it recorded is committed.
        let member = self.nodes[i].member.as_ref().unwrap();
        let committed = member.store.committed_position();
        if committed > self.nodes[i].seen_committed {
            self.nodes[i].seen_committed = committed;
            self.check_entry(
                i,
                committed,
                Check::RecordedCommitted,
                "its recorded committed position",
            )?;
        }
        // It publishes only what is committed.
        let member = self.nodes[i].member.as_ref().unwrap();
        let published = member.store.published();
        if published.index != self.nodes[i].seen_published {
            self.nodes[i].seen_published = published.index;
            if published.index > 0 && self.oracle.hash(published.index) != Some(published.hash.0) {
                return Err(self.fail(
                    Check::Published,
                    format!(
                        "member {i} published entry {}, which is not committed ({} committed)",
                        published.index,
                        self.oracle.max()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// The faults stop and the network heals: every member starts, one
    /// leader serves, and every member holds and publishes everything
    /// committed, or is one the leader reports as behind.
    fn settle(&mut self) -> Outcome {
        self.calm();
        for i in 0..self.nodes.len() {
            if self.nodes[i].member.is_none() {
                self.open(i)?;
                if self.nodes[i].member.is_none() {
                    return Err(self.fail(
                        Check::Start,
                        format!("member {i} did not start once faults stopped"),
                    ));
                }
            }
        }
        if self.run_until(600, |w| w.settled().is_some())? {
            let fenced = self.settled().unwrap_or_default();
            self.cov.fenced_at_end += fenced;
            if self.majority_fenced(&self.up()) {
                self.cov.majority_fenced += 1;
                self.cov.majority_fenced_plain += u64::from(self.repair.is_none());
            }
            return Ok(());
        }
        let state: Vec<String> = self
            .nodes
            .iter()
            .map(|n| match &n.member {
                Some(m) => format!(
                    "{:?} term {} start {} last {} durable {} committed {} published {} base {} \
                     repair {:?} (recorded {:?}){}",
                    m.core.role(),
                    m.core.term(),
                    m.core.start(),
                    m.core.last().index,
                    m.store.durable_entry().0,
                    m.core.committed(),
                    m.core.published(),
                    m.core.base().index,
                    m.core.repair(),
                    m.store.repair_record(),
                    if m.core.role() == Role::Leader {
                        // What the leader knows of each follower.
                        let progress: Vec<String> = m
                            .core
                            .progress
                            .values()
                            .map(|p| {
                                format!(
                                    "next {} matched {} sent {} probe {:?} probing {} fenced {}",
                                    p.next, p.matched, p.sent, p.probe, p.probing, p.fenced
                                )
                            })
                            .collect();
                        format!(", knows {progress:?}, behind {}", m.core.behind().len())
                    } else {
                        String::new()
                    }
                ),
                None => "down".into(),
            })
            .collect();
        Err(self.fail(
            Check::Settle,
            format!("the cluster did not settle: {state:?}"),
        ))
    }

    /// After the cluster settled, a minority goes down for good, the fenced
    /// first, then the leader if the number allows: the rest must elect a
    /// leader that serves, or keep the one in office, and commit a new
    /// entry. Where they cannot because one of them is behind (its log ends
    /// before another's base: state transfer, #849, is not built), the end
    /// is counted, not failed.
    fn settle_minority(&mut self) -> Outcome {
        let n = self.nodes.len();
        let minority = (n - 1) / 2;
        // More fenced than may go down (section 7.5): what is left cannot
        // elect, whoever goes down, and the run is counted, not judged.
        let fenced: Vec<usize> = (0..n).filter(|i| self.fenced_on_disk(*i)).collect();
        if fenced.len() > minority {
            self.cov.minority_fenced += 1;
            self.cov.minority_fenced_plain += u64::from(self.repair.is_none());
            return Ok(());
        }
        // The fenced first, as part of the minority the cluster can lose,
        // then the leader if the number allows, then the lowest-numbered.
        let leader = self.leading();
        let mut order = fenced.clone();
        order.extend(leader.filter(|l| !fenced.contains(l)));
        let rest: Vec<usize> = (0..n).filter(|i| !order.contains(i)).collect();
        order.extend(rest);
        let down: Vec<usize> = order.into_iter().take(minority).collect();
        if leader.is_some_and(|l| down.contains(&l)) {
            self.cov.minority_leader_down += 1;
        } else {
            self.cov.minority_leader_kept += 1;
        }
        for &i in &down {
            self.nodes[i].member = None;
            self.nodes[i].down_until = u64::MAX;
        }
        let serving = |w: &World| {
            w.up()
                .into_iter()
                .find(|i| w.nodes[*i].member.as_ref().unwrap().core.serving())
        };
        let mut progress = false;
        if self.run_until(600, |w| serving(w).is_some())? {
            let leader = serving(self).unwrap();
            let proposed = self.cov.proposed;
            self.propose()?;
            let member = self.nodes[leader].member.as_ref().unwrap();
            let target = member.core.last().index;
            if self.cov.proposed > proposed || member.waiting() > 0 {
                progress = self.run_until(600, |w| {
                    serving(w).is_some_and(|l| {
                        w.nodes[l].member.as_ref().unwrap().core.committed() >= target
                    })
                })?;
            }
        }
        if progress {
            self.cov.minority_progress += 1;
            return Ok(());
        }
        // No barrier excuses it now: a survivor whose log no longer reaches
        // the base of the log that would send it what it lacks copies that
        // leader's state (section 7.5).
        let ups = self.up();
        let ends: Vec<(u64, u64)> = ups
            .iter()
            .map(|i| {
                let store = &self.nodes[*i].member.as_ref().unwrap().store;
                (store.durable_entry().0, store.log_base().index)
            })
            .collect();
        let views: Vec<String> = self
            .up()
            .into_iter()
            .map(|i| {
                let c = &self.nodes[i].member.as_ref().unwrap().core;
                format!(
                    "{i}: {:?} t{} last {:?} committed {} knows {:?}",
                    c.role(),
                    c.term(),
                    c.last(),
                    c.committed(),
                    c.progress
                        .values()
                        .map(|p| (p.next, p.matched, p.sent, p.probe, p.probing))
                        .collect::<Vec<_>>()
                )
            })
            .collect();
        Err(self.fail(
            Check::Settle,
            format!("with a minority down for good the rest made no progress: {ends:?} {views:?}"),
        ))
    }

    fn base_of(&self, i: usize) -> u64 {
        self.nodes[i]
            .member
            .as_ref()
            .unwrap()
            .store
            .log_base()
            .index
    }

    /// The last entry at which the logs of `j` and `k` agree, read from the
    /// two disks; `None` when they agree nowhere both can read.
    fn meet(&self, j: usize, k: usize) -> Option<u64> {
        let store = |i: usize| &self.nodes[i].member.as_ref().unwrap().store;
        let (tip_j, tip_k) = (store(j).durable_entry().0, store(k).durable_entry().0);
        let floor = self.base_of(j).max(self.base_of(k));
        let mut at = tip_j.min(tip_k);
        loop {
            let a = self
                .quiet(j, |m| m.store.entry_hash(at))
                .unwrap()
                .ok()
                .flatten();
            let b = self
                .quiet(k, |m| m.store.entry_hash(at))
                .unwrap()
                .ok()
                .flatten();
            if a.is_some() && a == b {
                return Some(at);
            }
            if at <= floor {
                return None;
            }
            at -= 1;
        }
    }

    /// No more faults, and the network heals.
    fn calm(&mut self) {
        self.faults = false;
        self.split = None;
        self.tail = Tail::Idle;
        self.release();
        for (_, m) in std::mem::take(&mut self.held_answers) {
            self.seq += 1;
            self.flight.push((self.now, self.seq, m));
        }
        for n in &mut self.nodes {
            n.sim.set_rates(Rates::default());
            n.bad = None;
        }
    }

    /// Whether member `i`'s disk records it in repair (section 7.5).
    fn fenced_on_disk(&self, i: usize) -> bool {
        self.nodes[i]
            .member
            .as_ref()
            .is_some_and(|m| m.store.repair_record().is_some())
    }

    /// Whether, of the members `up`, too few are free of a repair their
    /// disks record to make a majority of all members: no leader can be
    /// elected, since fenced members neither vote nor stand (section 7.5).
    fn majority_fenced(&self, up: &[usize]) -> bool {
        let free = up.iter().filter(|i| !self.fenced_on_disk(**i)).count();
        free < self.nodes.len() / 2 + 1
    }

    /// Runs the members with everything due delivered and done before
    /// each tick, for at most `ticks` ticks, until `done`.
    fn run_until(&mut self, ticks: u64, done: impl Fn(&World) -> bool) -> Outcome<bool> {
        for _ in 0..ticks {
            loop {
                let busy = self
                    .up()
                    .into_iter()
                    .find(|i| !self.nodes[*i].member.as_ref().unwrap().idle());
                if let Some(i) = busy {
                    self.act(i)?;
                    continue;
                }
                let due = (0..self.flight.len())
                    .filter(|k| self.flight[*k].0 <= self.now)
                    .min_by_key(|k| (self.flight[*k].0, self.flight[*k].1));
                match due {
                    Some(k) => self.deliver(k)?,
                    None => break,
                }
            }
            if done(self) {
                return Ok(true);
            }
            // Every member is idle now, so each takes its tick: a member
            // takes nothing while busy, and a client entry before the tick
            // would keep the leader busy at every one, so that it could
            // send no heartbeat. The entry follows once the tick's work is
            // done. This order is the simulator's own, standing for the
            // duty section 7.1 gives a member's driver, not a rule of the
            // core, so no check holds it; the client's limit of four
            // uncommitted entries would leave a leader idle often enough to
            // hide it anyway.
            self.step += 1;
            self.tick()?;
            if self.writing {
                while let Some(i) = self
                    .up()
                    .into_iter()
                    .find(|i| !self.nodes[*i].member.as_ref().unwrap().idle())
                {
                    self.act(i)?;
                }
                self.propose()?;
            }
        }
        Ok(false)
    }

    /// Whether the cluster settled, and how many members it left fenced.
    /// With a majority fenced (their disks recording the repair) no leader
    /// can be elected, and nothing more is asked. Otherwise one leader
    /// serves with every entry of its log committed, and every member holds
    /// its log and publishes what it committed: none is left in repair or
    /// behind, since each recovers from the leader in office, by its log or
    /// a copy of the leader's state (section 7.5).
    fn settled(&self) -> Option<u64> {
        let fenced: Vec<usize> = (0..self.nodes.len())
            .filter(|i| self.fenced_on_disk(*i))
            .collect();
        if self.majority_fenced(&self.up()) {
            return Some(fenced.len() as u64);
        }
        let members: Vec<&Member> = self
            .nodes
            .iter()
            .filter_map(|n| n.member.as_ref())
            .collect();
        // The one leader that serves; with members fenced, which can keep
        // a leader from committing its `empty`, the leader in office, of
        // the newest term any member leads.
        let serving: Vec<&&Member> = members.iter().filter(|m| m.core.serving()).collect();
        let lead = match serving[..] {
            [leader] => &leader.core,
            _ if !fenced.is_empty() => {
                let top = members
                    .iter()
                    .filter(|m| m.core.role() == Role::Leader)
                    .map(|m| m.core.term())
                    .max()?;
                let leaders: Vec<&&Member> = members
                    .iter()
                    .filter(|m| m.core.role() == Role::Leader && m.core.term() == top)
                    .collect();
                let [leader] = leaders[..] else {
                    return None;
                };
                &leader.core
            }
            _ => return None,
        };
        let mut able = Vec::new();
        for m in &members {
            // A member in repair leaves it from the leader in office, by
            // its log or by a copy of the leader's state; a member behind
            // the leader's base copies that state (section 7.5).
            if fenced.contains(&self.who(m.core.me())) || lead.behind().contains(&m.core.me()) {
                return None;
            }
            able.push(m);
        }
        // Too few to commit for the fences among them: the leader's last
        // entries, its `empty` among them perhaps, wait, and it may not
        // serve. With nothing fenced the rule is as before part 2.
        if !lead.serving() || lead.committed() != lead.last().index {
            return None;
        }
        for m in able {
            if m.core.committed() != lead.committed()
                || m.core.published() != lead.committed()
                || m.core.last() != lead.last()
            {
                return None;
            }
        }
        Some(0)
    }
}

/// The member in office among `cores` (index and core): one that leads in
/// the highest term any of them has. The steady phase's election check
/// ([`World::watch_election`]) and the measurement its deadlines come from
/// ([`election_ticks_by_voters`]) both stop at it.
fn in_office<'a>(cores: impl IntoIterator<Item = (usize, &'a Core)>) -> Option<usize> {
    let cores: Vec<(usize, &Core)> = cores.into_iter().collect();
    let top = cores.iter().map(|(_, c)| c.term()).max()?;
    cores
        .iter()
        .find(|(_, c)| c.role() == Role::Leader && c.term() == top)
        .map(|(i, _)| *i)
}

/// What [`injure`] did: the copy of `state` it made unreadable (`true`) or
/// damaged (`false`), the log's tail it damaged (0), cut short (1) or
/// emptied (2), and the place left failing every read.
type Injured = (Option<bool>, Option<u64>, Option<(String, u64)>);

/// The batches of a segment's bytes from its header on, as the log's walk
/// finds them (format section 3.5): each one's offset, first index, the
/// entries the walk reads in it, and the bytes they take. Rule 2: inside a
/// batch, a valid header of the index expected next that names the entry
/// just read as the one before it ends the batch (a cut wrote it there,
/// section 3.9); rule 3: between batches, only such a header begins one. A
/// helper that stepped from header to header by each batch's length would
/// pass over a batch a cut wrote inside an earlier one, and place a fault
/// in a stale batch's bytes (the first review of #1821, on `main`).
fn batches_in(seg: &[u8]) -> Vec<(u64, u64, u64, u64)> {
    batches_in_from(seg, 128)
}

/// [`batches_in`] from offset `from` of the segment, where a batch header
/// is taken whatever it follows.
fn batches_in_from(seg: &[u8], from: u64) -> Vec<(u64, u64, u64, u64)> {
    let u64_at = |i: usize| u64::from_le_bytes(seg[i..i + 8].try_into().unwrap());
    // A header's entry count, first index, length and the hash of the
    // entry before its first, when one begins at `at` and fits.
    let header = |at: usize| -> Option<(u64, u64, u64, [u8; 32])> {
        if seg.len() < at.checked_add(136)? || seg[at..at + 8] != *b"OMBATCH\0" {
            return None;
        }
        let count = u64::from(u32::from_le_bytes(
            seg[at + 12..at + 16].try_into().unwrap(),
        ));
        let (first, len) = (u64_at(at + 16), u64_at(at + 24));
        let end = (at as u64).checked_add(136)?.checked_add(len)?;
        (end <= seg.len() as u64)
            .then(|| (count, first, len, seg[at + 40..at + 72].try_into().unwrap()))
    };
    let mut out = Vec::new();
    let mut at = from as usize;
    // The index expected next and the hash of the entry just read.
    let mut expect: Option<(u64, [u8; 32])> = None;
    while let Some((count, first, _, prev)) = header(at) {
        if expect.is_some_and(|(next, hash)| next != first || hash != prev) {
            break;
        }
        let (mut place, mut read, mut last) = (at + 136, 0u64, prev);
        let mut cut = None;
        while read < count {
            let later = header(place).filter(|(_, f, _, p)| *f == first + read && *p == last);
            if read > 0 && later.is_some() {
                cut = Some(place);
                break;
            }
            let Some(len) = seg.get(place + 28..place + 32) else {
                break;
            };
            let end = place + 32 + u32::from_le_bytes(len.try_into().unwrap()) as usize + 32;
            if end > seg.len() {
                break;
            }
            last = seg[end - 32..end].try_into().unwrap();
            place = end;
            read += 1;
        }
        out.push((at as u64, first, read, (place - at - 136) as u64));
        expect = Some((first + read, last));
        match cut {
            Some(next) => at = next,
            None if read == count => at = place,
            None => break,
        }
    }
    out
}

/// The place right after entry `index` in the segments `segs` (paths and
/// bytes, in order): found by the batch headers to the batch that holds it,
/// then by its entries' lengths (format section 3.4: 32 fixed bytes, the
/// payload, whose length is at byte 28, and a 32-byte hash).
fn place_after(segs: &[(String, Vec<u8>)], index: u64) -> Option<(String, u64)> {
    for (path, seg) in segs {
        for (at, first, count, _) in batches_in(seg) {
            if !(first..first.saturating_add(count)).contains(&index) {
                continue;
            }
            let mut place = at + 136;
            for k in first..=index {
                let p = place as usize;
                let len = seg.get(p + 28..p + 32)?;
                let len = u64::from(u32::from_le_bytes(len.try_into().ok()?));
                place += 32 + len + 32;
                if k == index {
                    return Some((path.clone(), place));
                }
            }
        }
    }
    None
}

/// The simulator's fault placement on a segment a cut wrote into: four
/// entries in one batch, a cut at entry 3, then a longer entry 3 written as
/// a batch at the old entry 3's place, inside the first batch (format
/// section 3.5, rule 2), and entry 4 after it. The walk sees three batches,
/// and the place after entry 3 is where entry 4's batch begins. (Stepping
/// from header to header by the first batch's length found two, and put
/// the place after the old, shorter entry 3, inside the live batch.)
#[test]
fn the_place_after_an_entry_follows_a_batch_a_cut_wrote_inside_another() {
    let sim = Sim::new(51);
    let fs: Arc<dyn crate::sys::Fs> = Arc::new(sim.fs());
    Store::create_member(fs.clone(), &sim.random(), STORE).unwrap();
    let (mut store, _) = Store::open_member(fs, STORE, crate::store::Fencing::Kept).unwrap();
    for _ in 0..4 {
        store.propose(1, 0, &Payload::Empty).unwrap();
    }
    store.flush_member(0).unwrap();
    store.cut(0, 3).unwrap();
    store.propose(2, 0, &put(&[7; 200])).unwrap();
    store.flush_member(0).unwrap();
    store.propose(2, 0, &Payload::Empty).unwrap();
    store.flush_member(0).unwrap();
    let folder = format!("{}/", crate::log::FOLDER);
    let segs: Vec<(String, Vec<u8>)> = sim
        .image()
        .into_iter()
        .filter(|(p, _)| p.starts_with(&folder))
        .filter_map(|(p, b)| Some((p, b?)))
        .collect();
    assert_eq!(
        segs.len(),
        1,
        "{:?}",
        segs.iter().map(|s| &s.0).collect::<Vec<_>>()
    );
    let batches = batches_in(&segs[0].1);
    let shape: Vec<(u64, u64)> = batches.iter().map(|b| (b.1, b.2)).collect();
    assert_eq!(shape, vec![(1, 2), (3, 1), (4, 1)], "{batches:?}");
    // The batch of entry 3 begins inside the first one's bytes.
    assert!(batches[1].0 < batches[0].0 + 136 + 4 * (32 + 32));
    assert_eq!(
        place_after(&segs, 3),
        Some((segs[0].0.clone(), batches[2].0))
    );
    assert_eq!(
        place_after(&segs, 2),
        Some((segs[0].0.clone(), batches[1].0))
    );
}

/// Brings about one shape of fault that leads to repair on `sim`'s device
/// (the member stopped, its disk as the device holds it): 0, the newest
/// copy of `state` damaged; 1, it unreadable; 2 and 3, the same with the
/// batch after the marker the other copy holds damaged, cut short or
/// emptied (`tail` 0, 1, 2); 4, the place right after the marker's entry
/// failing every read; 5, the newest copy damaged and that place, after
/// the other copy's marker, failing. The log is touched only after the
/// marker's own entry, and only when that entry is at or past `published`
/// (a checkpoint can cover what is published, and a log cannot be read
/// short of its checkpoint's entry); nothing is done unless both copies
/// are valid, and unless the device holds what the next open will read of
/// `state` and of every listed segment (no write pending on them). `None`
/// when the disk does not allow the shape.
fn injure(sim: &Sim, shape: u64, tail: u64, published: u64) -> Option<Injured> {
    let image = sim.image();
    // What the device holds of a file, when the next open reads the same:
    // a process that stopped with a write pending leaves the system's cache
    // showing other bytes, which the open reads and which damage to the
    // device does not reach, so nothing is planned on such a file.
    let bytes = |path: &str| {
        image
            .iter()
            .find(|(p, _)| p == path)
            .and_then(|(_, b)| b.clone())
            .filter(|b| sim.visible(path).as_ref() == Some(b))
    };
    let [Some(a), Some(b)] = crate::state::copies_in(&bytes(crate::state::FILE)?) else {
        return None;
    };
    let newest = usize::from(b.0 > a.0);
    let (new, old) = if newest == 1 { (b.1, a.1) } else { (a.1, b.1) };
    let hits_state = shape != 4;
    // The copy the open will read.
    let read = if hits_state { old } else { new };
    let marker = read.marker.index;
    let run = read.segments;
    let mut segs: Vec<(String, Vec<u8>)> = Vec::new();
    for n in run.first..run.first.saturating_add(run.count) {
        let path = format!("{}/{n:016x}", crate::log::FOLDER);
        segs.push((path.clone(), bytes(&path)?));
    }
    // The place right after the marker's entry, where the open reads next
    // (a cut can leave the marker inside a batch), and the batch that
    // begins there, if one does. Nothing at or before the published entry
    // is touched: a checkpoint can cover it.
    let touches_log = shape >= 2;
    if touches_log && marker < published.max(1) {
        return None;
    }
    let end_place = place_after(&segs, marker);
    if touches_log && end_place.is_none() {
        return None;
    }
    let header = |seg: &[u8], at: u64| {
        batches_in_from(seg, at)
            .first()
            .copied()
            .filter(|b| b.1 == marker + 1)
    };
    let after = end_place.as_ref().and_then(|(path, place)| {
        let k = segs.iter().position(|(p, _)| p == path)?;
        header(&segs[k].1, *place)
            .map(|b| (path.clone(), b))
            .or_else(|| {
                // The marker ends its segment: the batch after it begins
                // the next one.
                let (next, seg) = segs.get(k + 1)?;
                header(seg, 128).map(|b| (next.clone(), b))
            })
    });
    let unreadable = matches!(shape, 1 | 3);
    let mut bad = None;
    if hits_state {
        if unreadable {
            bad = Some((
                crate::state::FILE.to_owned(),
                (newest * crate::state::SLOT + 100) as u64,
            ));
        } else {
            crate::store::tests::damage_newest_state(sim);
        }
    }
    let mut done_tail = None;
    if let (2 | 3, Some((path, (at, _, _, len)))) = (shape, &after) {
        let zero = |from: u64, to: u64| {
            let file = sim.fs().open(path, crate::sys::FileOptions::PLAIN).unwrap();
            file.write_at(from, &vec![0; (to - from) as usize]).unwrap();
            file.flush().unwrap();
        };
        let end = at + 136 + len;
        match tail {
            // The first entry's term: its hash no longer matches.
            0 => sim.damage(path, at + 136 + 8, 8).unwrap(),
            // Its second half never reached the device.
            1 => zero(at + 136 + len / 2, end),
            // None of it did.
            _ => zero(*at, end),
        }
        done_tail = Some(tail);
    }
    if shape >= 4 {
        bad = end_place;
    }
    Some((hits_state.then_some(unreadable), done_tail, bad))
}

/// Runs one schedule.
fn run(seed: u64, setup: Setup) -> Outcome<Coverage> {
    run_counting(seed, setup).0
}

/// [`run`], and how many opens came up fenced, whatever the outcome.
fn run_counting(seed: u64, setup: Setup) -> (Outcome<Coverage>, u64) {
    let mut w = match World::new(seed, setup) {
        Ok(w) => w,
        Err(e) => return (Err(e), 0),
    };
    let outcome = w.run().and_then(|()| w.settle_minority()).and_then(|()| {
        for (_, view) in &w.views {
            w.check_view(view)?;
        }
        Ok(())
    });
    let fenced = w.cov.fenced_opens;
    if let Err(e) = outcome {
        return (Err(e), fenced);
    }
    w.cov.schedules = 1;
    w.cov.steps = w.step;
    w.cov.committed = w.oracle.max();
    w.cov.after_answer = w.after_answer;
    w.cov.after_append = w.after_append;
    w.cov.disk_faults = w.nodes.iter().map(|n| disk_faults(&n.sim)).sum();
    w.cov.faults += w.cov.disk_faults;
    (Ok(w.cov), fenced)
}

/// Whether seed `seed`'s schedule draws the faults that lead to repair
/// ([`World::new`]).
fn draws_repair(seed: u64) -> bool {
    Rng::stream(seed, 13).one_in(3)
}

/// The seeds of a run: `default` of them, scaled; with `OM_STORE_PLAIN`
/// set, only those whose schedules draw none of the faults that lead to
/// repair.
fn seeds(default: u64) -> Vec<u64> {
    let mut all = all_seeds(default);
    if std::env::var("OM_STORE_PLAIN").is_ok() {
        all.retain(|s| !draws_repair(*s));
    }
    all
}

fn all_seeds(default: u64) -> Vec<u64> {
    let read = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    if let Some(seed) = read("OM_STORE_SEED") {
        return vec![seed];
    }
    // `OM_STORE_SEEDS=<n>` for seeds 0 to n - 1, `<a>..<b>` for a to b - 1.
    if let Ok(v) = std::env::var("OM_STORE_SEEDS") {
        let (a, b) = v.split_once("..").unwrap_or(("0", &v));
        if let (Ok(a), Ok(b)) = (a.parse::<u64>(), b.parse::<u64>()) {
            return (a..b).collect();
        }
    }
    (0..default.saturating_mul(read("OM_STORE_SCALE").unwrap_or(1))).collect()
}

/// A seed's schedule: even seeds run 3 members, odd ones 5.
fn setup(seed: u64, steps: u64, plant: Option<Plant>) -> Setup {
    Setup {
        members: if seed % 2 == 0 { 3 } else { 5 },
        steps,
        plant,
        store: STORE,
        batch: None,
    }
}

const STEPS: u64 = 5_000;
const SEEDS: u64 = 60;

fn report(name: &str, cov: &Coverage, secs: f64) {
    let per = |n: u64| n as f64 / cov.schedules.max(1) as f64;
    eprintln!(
        "{name}: {} schedules in {secs:.1} s ({:.1} per second); per schedule {:.0} steps, \
         {:.1} faults; in all {cov:?}",
        cov.schedules,
        cov.schedules as f64 / secs,
        per(cov.steps),
        per(cov.faults),
    );
}

fn run_all(name: &str, seeds: Vec<u64>, steps: u64) {
    let started = Instant::now();
    let mut total = Coverage::default();
    // With `OM_STORE_LIST`, a line for each seed whose run ends with a
    // member fenced.
    let list = std::env::var("OM_STORE_LIST").is_ok();
    // The seeds that cut an install short, that began a copy over the
    // member's own log, and that left a deposed leader behind with a tail.
    let mut met = [0u64; 3];
    // The seeds that drew each kind of damage of a copy's messages.
    let mut drew: BTreeMap<&'static str, u64> = BTreeMap::new();
    for seed in seeds {
        match run(seed, setup(seed, steps, None)) {
            Ok(cov) => {
                for kind in cov.damage.keys() {
                    *drew.entry(kind).or_default() += 1;
                }
                met[0] += u64::from(cov.installs_cut_short > 0);
                met[1] += u64::from(cov.copies_over_own_log > 0);
                met[2] += u64::from(cov.tails_behind > 0);
                if list && cov.fenced_at_end > 0 {
                    eprintln!(
                        "seed {seed}: repair faults {}, fenced at the end {}, steady phase \
                         skipped {}, minority phase skipped {}",
                        draws_repair(seed),
                        cov.fenced_at_end,
                        cov.steady_skipped,
                        cov.minority_fenced,
                    );
                }
                total.add(&cov)
            }
            Err(e) => panic!("{e}"),
        }
    }
    report(name, &total, started.elapsed().as_secs_f64());
    eprintln!(
        "{name}: seeds with an install cut short {}, with a copy over the member's own log {}, \
         with a deposed leader's tail left behind {}",
        met[0], met[1], met[2]
    );
    eprintln!(
        "{name}: copies: {} offers, {} begun, {} installs, {} installs cut short, {} copies \
         dropped by their digest, {} complete copies refused before the record",
        total.offers,
        total.copies,
        total.installs,
        total.installs_cut_short,
        total.digest_drops,
        total.copies_refused
    );
    eprintln!(
        "{name}: installs that kept their log {}, installs asked with the state at or before \
         the member's committed position {}",
        total.installs_kept_log, total.installs_at_or_before_committed
    );
    for (kind, n) in &total.damage {
        eprintln!(
            "{name}: damage {kind}: {n} times, in {} seeds",
            drew.get(kind).copied().unwrap_or(0)
        );
    }
    assert!(total.elections > 0 && total.committed > 0, "{total:?}");
    // Every steady phase ends with a verdict on every member, or the run
    // fails.
    assert_eq!(total.steady_judged, total.schedules, "{total:?}");
}

/// The largest entry of the member given a smaller one (`World::small`).
const SMALL_ENTRY: u64 = 512;

/// The longest an election attempt of the steady phase takes, with an
/// election timeout of `election` ticks, the unit the runs give the longest
/// spell without a leader in: a timeout running out (at most twice the
/// election timeout less a tick) and two round trips, the pre-vote's and
/// the vote's, each at most twice the larger of the opening election's
/// delay and the phase's later largest delay, two ticks.
fn attempt_ticks(election: u64) -> u64 {
    2 * election - 1 + 2 * 2 * longest_delay(election)
}

/// The longest a message takes in the steady phase, with an election
/// timeout of `election` ticks: the opening election's delay, or the two
/// ticks of later in the phase.
fn longest_delay(election: u64) -> u64 {
    ((election - 1) / 2).max(1).max(2)
}

/// How long an election may take in the steady phase, with an election
/// timeout of `election` ticks and `voters` of `members` free of a repair
/// ([`World::election_deadline`]), from what [`election_ticks_by_voters`]
/// measured: the ticks from a leader's restart to a leader in office, over
/// 200,000 elections of each case, at the phase's longest delays. The
/// deadline is half again the largest count seen, rounded up to ten ticks:
/// an empirical choice, which says nothing of how rare a longer election
/// is. Fewer voters leave fewer to break a tie, and their elections take
/// longer.
fn election_bound(election: u64, members: usize, voters: usize) -> u64 {
    // The largest of 200,000 at timeouts of 4, 10 and 16.
    let largest: [u64; 3] = match (members, voters) {
        (3, 3) => [79, 329, 600],
        (3, 2) => [231, 651, 1189],
        (5, 5) => [92, 292, 595],
        (5, 4) => [140, 382, 776],
        // Three of five, and what the simulator does not draw.
        _ => [315, 1063, 2308],
    };
    let at = match election {
        4 => 0,
        10 => 1,
        // 16, and timings the simulator does not draw.
        _ => 2,
    };
    (largest[at] * 3 / 2).div_ceil(10) * 10
}

#[test]
fn clusters_keep_the_rules_of_consensus() {
    run_all("default", seeds(SEEDS), STEPS);
}

#[test]
#[ignore = "long: run in release, OM_STORE_SCALE to scale"]
fn long_clusters_keep_the_rules_of_consensus() {
    run_all("long", seeds(SEEDS * 20), STEPS * 4);
}

/// The planted defects a seed of the default run must find.
const PLANTS: [Plant; 39] = [
    Plant::VoteUnflushed,
    Plant::CountOlderTerm,
    Plant::CommitUnchecked,
    Plant::CutAtChecked,
    Plant::PublishDurable,
    Plant::CountStaleSuccess,
    Plant::AppendTermUnsaved,
    Plant::VoteNoUpToDate,
    Plant::VoteLastIndexOnly,
    Plant::VoteLastTermOnly,
    Plant::VoteForgotten,
    Plant::AckBeforeFlush,
    Plant::AckLastEntry,
    Plant::PublishLeaderCommitted,
    Plant::ServeBeforeEmpty,
    Plant::RefusalLatestOnly,
    Plant::OpenWithoutEmpty,
    Plant::StandWithoutRestart,
    Plant::BlockedKeptAcrossRestart,
    Plant::FenceGrantsVote,
    Plant::FenceGrantsPreVote,
    Plant::FenceAcknowledges,
    Plant::FenceStands,
    Plant::RepairAfterAnswer,
    Plant::RepairClearedByRestart,
    Plant::MarkUnsettled,
    Plant::UnreadableUnrecorded,
    Plant::EndRecordedLate,
    Plant::EndLoweredByRestart,
    Plant::LeaveUndurable,
    Plant::AckBeforeClearing,
    Plant::StoredCounted,
    Plant::TermOneSlot,
    Plant::InstallOlderThanPublished,
    Plant::LogKeptAcrossInstall,
    Plant::MarkerNotMoved,
    Plant::PinReleasedEarly,
    Plant::PinNeverReleased,
    // Also required of its fixed schedules (`SCHEDULED`): the seeds find
    // it through the drawn damage of copies ([`World::tamper`]).
    Plant::DigestUnchecked,
];

/// Planted defects measured but not required, each held by a fixed test
/// instead: a success past what the leader sent comes only from a member
/// that lies, which the trust rule leaves out; a follower that follows the
/// protocol never refuses for its size an entry it has acknowledged within
/// one start (it refuses before it takes anything, and a new start makes
/// the leader forget what it acknowledged); a fenced core never leads, so
/// whether it would serve is reached only by another defect; and the fence
/// taken away whole is found only through a double fault followed by the
/// right election, which few seeds draw (its guard is the fixed schedule
/// of a member that lost an acknowledged entry); and a leader kept in
/// office by fenced members, which costs nothing on a network split in two
/// sides, the only kind the simulator draws (its guard is the fixed test of
/// one cut link); an open that finishes an install by the disk's shape, and
/// a kept page taken unread, which need a batch lost past a checkpoint with
/// the only copy of `state` that records it, or a member's own page damaged
/// before a copy keeps it, neither of which the simulator draws (their
/// guards are the store's tests of those disks); and an offer past what its
/// leader has shown, and a copy past the pages its offer declared, which
/// only a lying leader sends (their guards are the core test of taking an
/// offer and the store's test of a copy's declared pages); and an install's
/// record left on a
/// failed install, alone and with its checkpoint number shared, which
/// needs a read that fails at a root's read-back and the member catching up
/// by itself (their guard is the store's test of that history).
const MEASURED: [Plant; 11] = [
    Plant::CountPastSent,
    Plant::SizeRefusalAtMatched,
    Plant::FenceServes,
    Plant::Unfenced,
    Plant::FencedKeepsLeader,
    Plant::InstallFinishedByShape,
    Plant::KeptUnchecked,
    Plant::OfferUnbounded,
    Plant::CopyUncapped,
    Plant::RecordLeftOnFailure,
    Plant::InstallNumberShared,
];

/// Planted defects of leaving repair and of copies that need a history the
/// seeded runs draw too rarely to rest on (an answer held across a change
/// of term, a later leader whose log ends before the end, one on another
/// branch, a member elected right after it compared a log that takes no
/// append, an answer that lost its point to the member's own checkpoint
/// behind an idle leader; a copy across a change of term, one of more pages
/// than an answer carries, a page damaged in flight, a member in repair
/// whose leader's state lies before or at its required end, a copy dropped
/// part way, a copy that outlasts its pin, a copy over the member's own log
/// past the state, cut short or whole, a copy the member's own publishing
/// passes part way): each must be
/// found by a case of its fixed schedule ([`scheduled_case`]), whatever the
/// seeds find, and the seeded runs only measure them.
const SCHEDULED: [Plant; 23] = [
    Plant::EndOfEarlierTerm,
    Plant::EndOfEarlierStart,
    Plant::EndNotReplaced,
    Plant::LeaveUnchecked,
    Plant::LeaveCheckedEarlierTerm,
    Plant::LeaveUnreadable,
    Plant::UncomparedAnswerCounts,
    Plant::StateOfEarlierTerm,
    Plant::InstalledPartWay,
    Plant::PageHashUnchecked,
    Plant::LeaveByStateBeforeEnd,
    Plant::LeaveByStateEarlierTerm,
    Plant::AckBeforeStateClearing,
    Plant::InstallUnrecorded,
    Plant::LogKeptByIndex,
    Plant::CopyPagesKept,
    Plant::PinAgeless,
    Plant::CopyNotContinued,
    Plant::CopyKeptWhilePublishing,
    Plant::OfferUnchecked,
    Plant::TableUnchecked,
    Plant::DigestUnchecked,
    Plant::RowsComparedAgain,
];

/// How many cases the fixed schedule that must find `plant` has.
fn scheduled_cases(plant: Plant) -> usize {
    match plant {
        Plant::LeaveUnreadable => 2,
        Plant::UncomparedAnswerCounts | Plant::EndOfEarlierStart => 1,
        Plant::InstallUnrecorded => 61,
        Plant::LogKeptByIndex => 1,
        Plant::CopyKeptWhilePublishing => OVERTAKEN_AT.len(),
        Plant::OfferUnchecked => OFFER_CHANGES.len(),
        Plant::DigestUnchecked => 2,
        _ if copy_case(plant).is_some() => 1,
        _ => late_orders().len(),
    }
}

/// The case of [`copy_behind`] that must find a planted defect of a copy.
fn copy_case(plant: Plant) -> Option<usize> {
    match plant {
        Plant::InstalledPartWay | Plant::PageHashUnchecked => Some(0),
        Plant::CopyPagesKept => Some(3),
        Plant::PinAgeless => Some(4),
        Plant::CopyNotContinued => Some(5),
        Plant::TableUnchecked => Some(6),
        Plant::RowsComparedAgain => Some(8),
        Plant::AckBeforeStateClearing => Some(1),
        Plant::LeaveByStateBeforeEnd => Some(2),
        Plant::StateOfEarlierTerm | Plant::LeaveByStateEarlierTerm => Some(3),
        _ => None,
    }
}

/// Case `k` of the fixed schedule that must find `plant`, with `plant` in:
/// [`unreadable_end_left_behind`] (the election first),
/// [`answer_past_own_checkpoint`], [`answer_of_earlier_start`], or an order
/// of [`across_two_leaders`].
fn scheduled_case(plant: Plant, k: usize) -> Outcome<World> {
    match plant {
        Plant::LeaveUnreadable => unreadable_end_left_behind(Some(plant), k == 1),
        Plant::UncomparedAnswerCounts => answer_past_own_checkpoint(Some(plant)),
        Plant::EndOfEarlierStart => answer_of_earlier_start(Some(plant)),
        // A crash at each of the last 61 disk calls of the copy over M's
        // own log.
        Plant::LogKeptByIndex => copy_over_own_tail(Some(plant), None).map(|(w, _)| w),
        Plant::CopyKeptWhilePublishing => copy_overtaken(Some(plant), OVERTAKEN_AT[k]),
        Plant::OfferUnchecked => offer_against_its_state(Some(plant), k),
        Plant::DigestUnchecked if k == 0 => copy_behind(Some(plant), 7),
        Plant::DigestUnchecked => rows_of_an_earlier_copy(Some(plant)),
        Plant::InstallUnrecorded => {
            let (_, calls) = copy_over_own_tail(Some(plant), None)?;
            let at = (calls + k as u64).saturating_sub(60);
            copy_over_own_tail(Some(plant), Some(at)).map(|(w, _)| w)
        }
        _ if copy_case(plant).is_some() => {
            copy_behind(Some(plant), copy_case(plant).unwrap_or_default())
        }
        _ => {
            let (order, before) = late_orders()[k];
            across_two_leaders(Some(plant), order, before)
        }
    }
}

/// The checks a planted defect must break, and for a refusal (when the
/// list is not empty) what the store must have refused.
fn expected(plant: Plant) -> (&'static [Check], &'static [&'static str]) {
    match plant {
        // A vote answered before its record: the answer disagrees with the
        // disk; or, if that is missed, two leaders in one term or a leader
        // without an entry committed meanwhile.
        Plant::VoteUnflushed => (
            &[Check::DurableAnswer, Check::OneLeader, Check::Completeness],
            &[],
        ),
        Plant::CountOlderTerm => (&[Check::EarlyCommit], &[]),
        Plant::CommitUnchecked => (&[Check::RecordedCommitted], &[]),
        // The log refuses a cut at its committed position; past it, the cut
        // takes a matching entry and the next one no longer continues the
        // chain.
        Plant::CutAtChecked => (
            &[Check::Refused],
            &[
                "entries at or before the committed position are never cut",
                "does not continue this log's chain",
            ],
        ),
        Plant::PublishDurable | Plant::PublishLeaderCommitted => (&[Check::Published], &[]),
        // A success of an earlier term counted in this one: the leader
        // counts a copy the follower does not hold.
        // A success counted that the follower does not hold: an early
        // commit, or a follower the leader never sends what it lacks.
        Plant::CountStaleSuccess | Plant::CountPastSent => (
            &[
                Check::EarlyCommit,
                Check::Completeness,
                Check::Settle,
                Check::Counted,
            ],
            &[],
        ),
        // An acknowledgement past what its append checked, against the
        // append's interval and chain.
        Plant::AckLastEntry => (&[Check::DurableAnswer], &[]),
        // A refusal passed over because a newer append went out: a follower
        // left behind while writes go on.
        Plant::RefusalLatestOnly => (&[Check::Progress], &[]),
        // A term opened with an ordinary entry: the leader serves without
        // its `empty`.
        Plant::OpenWithoutEmpty => (&[Check::Serving], &[]),
        // Elections that must fit two round trips in one timeout: no leader
        // for longer than an election may take.
        Plant::StandWithoutRestart => (&[Check::Election], &[]),
        // A follower that started again with the cluster's limit, still
        // sent nothing but empty heartbeats.
        Plant::BlockedKeptAcrossRestart => (&[Check::Progress], &[]),
        Plant::SizeRefusalAtMatched => (&[Check::Progress], &[]),
        Plant::AppendTermUnsaved | Plant::VoteForgotten | Plant::AckBeforeFlush => {
            (&[Check::DurableAnswer], &[])
        }
        Plant::VoteNoUpToDate | Plant::VoteLastIndexOnly | Plant::VoteLastTermOnly => {
            (&[Check::Grant], &[])
        }
        Plant::ServeBeforeEmpty => (&[Check::Serving], &[]),
        // A fenced member's grant or acknowledgement, seen as it is sent; a
        // fenced member that takes entries past an unreadable end has them
        // refused by its log.
        Plant::FenceGrantsVote | Plant::FenceGrantsPreVote => (&[Check::FenceAnswer], &[]),
        // A fenced member that takes entries, refuses or acknowledges as a
        // follower does: seen as it answers, or as it takes them before its
        // required end is recorded.
        Plant::FenceAcknowledges => (&[Check::FenceAnswer, Check::FenceStore], &[]),
        Plant::FenceStands | Plant::FenceServes => (&[Check::FenceStand], &[]),
        // A first answer out before the record.
        Plant::RepairAfterAnswer => (&[Check::FenceRecorded], &[]),
        // A repair that does not outlast the start that found it.
        Plant::RepairClearedByRestart => (&[Check::FenceKept], &[]),
        // A fence never recorded: seen at the member's first answer, or,
        // when it starts again before answering anyone and the place then
        // reads, at that start.
        Plant::UnreadableUnrecorded => (&[Check::FenceRecorded, Check::FenceKept], &[]),
        Plant::MarkUnsettled => (&[Check::FenceFound], &[]),
        // A leader kept in office by fenced members, which cannot elect
        // another: the simulator's splits put every member on one side or
        // the other, where staying costs nothing, so only the fixed test of
        // a cut link holds it; were it found, by a missing election.
        Plant::FencedKeepsLeader => (&[Check::Election, Check::Settle], &[]),
        // An end lower than the rule allows, a log not durable through it,
        // or not the current leader's: seen as the clearing is about to run.
        // An answer the rule does not allow, taken as it arrives, or what it
        // leads to at the clearing.
        Plant::EndOfEarlierTerm | Plant::EndOfEarlierStart => {
            (&[Check::FenceEnd, Check::FenceLeave], &[])
        }
        Plant::EndLoweredByRestart
        | Plant::LeaveUndurable
        | Plant::LeaveUnchecked
        | Plant::LeaveCheckedEarlierTerm => (&[Check::FenceLeave], &[]),
        // Entries stored before the end is recorded.
        Plant::EndRecordedLate => (&[Check::FenceStore], &[]),
        // An answer whose leader's log ends before the end, not taken.
        Plant::EndNotReplaced => (&[Check::FenceEnd], &[]),
        // The acknowledgement out while the disk still records the repair.
        Plant::AckBeforeClearing => (&[Check::FenceAnswer], &[]),
        // A member out of repair with a log that takes no append: elected,
        // its store refuses its `empty` entry; in its leader's term, the
        // schedule's own check sees it leave before the cut.
        Plant::LeaveUnreadable => (
            &[Check::Refused, Check::FenceLeave],
            &["the log refuses appends"],
        ),
        // A member caught up behind an idle leader that never leaves: the
        // progress check, or the schedule's own deadline.
        Plant::UncomparedAnswerCounts => (&[Check::Progress, Check::Settle], &[]),
        // The copies of section 7.5, "State, as built".
        Plant::StateOfEarlierTerm | Plant::InstallOlderThanPublished => (&[Check::StateTaken], &[]),
        Plant::PageHashUnchecked | Plant::LogKeptAcrossInstall | Plant::MarkerNotMoved => {
            (&[Check::Installed], &[])
        }
        // A page missing under the installed trees, or a tree's root not
        // received, which the page file's install refuses.
        Plant::InstalledPartWay => (
            &[Check::Installed, Check::Refused],
            &["is neither a page of the copy nor its root now"],
        ),
        Plant::PinReleasedEarly | Plant::PinNeverReleased => {
            (&[Check::Pinned, Check::Progress], &[])
        }
        // Leaving short of the end: the leave check, or the store's refusal
        // to clear a record its durable log does not reach.
        Plant::LeaveByStateBeforeEnd => (
            &[Check::FenceLeave, Check::Refused],
            &["before the log is durable through its required end"],
        ),
        // A copy kept across a higher term, which is itself a copy the rule
        // does not allow, and the leaving it gives.
        Plant::LeaveByStateEarlierTerm => (&[Check::FenceLeave, Check::StateTaken], &[]),
        Plant::AckBeforeStateClearing => (&[Check::FenceAnswer], &[]),
        // An install cut short that the open cannot finish: the member does
        // not start again.
        Plant::InstallUnrecorded => (&[Check::Start], &[]),
        Plant::LogKeptByIndex => (&[Check::Installed], &[]),
        Plant::CopyPagesKept => (&[Check::CopyHeld], &[]),
        Plant::PinAgeless => (&[Check::Pinned], &[]),
        // A copy that outlasts its pin never completes.
        Plant::CopyNotContinued => (&[Check::Settle], &[]),
        // Only a lying leader offers past what it has shown: held by the
        // core test of taking an offer.
        Plant::OfferUnbounded => (&[Check::StateTaken], &[]),
        // Only a lying leader declares fewer pages than its state has: held
        // by the store's test of a copy's declared pages.
        Plant::CopyUncapped => (&[Check::Installed], &[]),
        // A copy kept once the member's publishing reaches it.
        // A copy kept while the member publishes short of its state: its
        // install refused by the store, which stops the member.
        Plant::CopyKeptWhilePublishing => (&[Check::Refused], &[]),
        // Held by the store's test of a failed install: a stale record
        // finished at the open loses committed entries, which the record of
        // the run sees as a member that does not hold them.
        Plant::RecordLeftOnFailure | Plant::InstallNumberShared => {
            (&[Check::Installed, Check::Start, Check::LogMatching], &[])
        }
        // A state installed under an entry its offer changed: an installed
        // entry that is not the committed one, a state applied under it, or
        // a leader elected on it without a committed entry.
        Plant::OfferUnchecked => (
            &[Check::Installed, Check::Published, Check::Completeness],
            &[],
        ),
        // A state installed with a tree under a name its store tree does
        // not account for: root hashes other than the committed state's at
        // that entry, or a store that refuses the next entry of the file
        // whose tree it lost.
        Plant::TableUnchecked => (&[Check::SameState, Check::Installed, Check::Refused], &[]),
        // A row's root hash bound to nothing: a state installed with a
        // tree that is not its leader's checkpoint's, or a view that reads
        // it.
        Plant::DigestUnchecked => (&[Check::Installed, Check::SameState, Check::View], &[]),
        // A copy that never gets past the rows a pin allows, or asks for
        // them again.
        Plant::RowsComparedAgain => (&[Check::Settle], &[]),
        // Held by the store's own tests: no cluster schedule reaches them.
        Plant::InstallFinishedByShape | Plant::KeptUnchecked => (&[Check::Installed], &[]),
        // What a member in repair stored counted as acknowledged, seen in
        // the leader's count, or as a commit the record does not count.
        Plant::StoredCounted => (&[Check::Counted, Check::EarlyCommit], &[]),
        // A term lost with the one slot that held it.
        Plant::TermOneSlot => (&[Check::TermKept], &[]),
        // No fence: a member that lost an acknowledged entry helps elect a
        // leader without it, and what follows from that.
        Plant::Unfenced => (
            &[
                Check::Completeness,
                Check::EarlyCommit,
                Check::LogMatching,
                Check::RecordedCommitted,
                Check::Published,
                Check::Refused,
                Check::Settle,
            ],
            &[],
        ),
    }
}

fn is_expected(plant: Plant, failure: &Failure) -> bool {
    let (checks, reasons) = expected(plant);
    checks.contains(&failure.check)
        && (failure.check != Check::Refused
            || reasons.is_empty()
            || reasons.iter().any(|r| failure.text.contains(r)))
}

/// Every planted defect is found by a seed of the default run, by the
/// check it breaks, and that seed fails again the same way.
#[test]
fn planted_defects_are_found() {
    for plant in PLANTS {
        // A leader counting a success of an earlier term needs the
        // returning-leader history and then an acknowledgement past the
        // new `empty`: few seeds find it, and its guard is the fixed
        // returning-leader test.
        let found = (0..SEEDS).find_map(|seed| {
            run(seed, setup(seed, STEPS, Some(plant)))
                .err()
                .map(|e| (seed, e))
        });
        let Some((seed, failure)) = found else {
            panic!("{plant:?} is not found in the default run's {SEEDS} seeds");
        };
        eprintln!("{plant:?}: {failure}");
        assert!(
            is_expected(plant, &failure),
            "{plant:?} must break {:?}: {failure}",
            expected(plant)
        );
        let again = run(seed, setup(seed, STEPS, Some(plant))).err();
        assert_eq!(again.as_ref(), Some(&failure), "{plant:?} replays");
    }
    // The thin plants of leaving repair, by their fixed schedules.
    for plant in SCHEDULED {
        let found = (0..scheduled_cases(plant))
            .find_map(|k| scheduled_case(plant, k).err().map(|e| (k, e)));
        let Some((k, failure)) = found else {
            panic!("{plant:?} is not found by its fixed schedule");
        };
        eprintln!("{plant:?}: {failure}");
        assert!(
            is_expected(plant, &failure),
            "{plant:?} must break {:?}: {failure}",
            expected(plant)
        );
        let again = scheduled_case(plant, k).err();
        assert_eq!(again.as_ref(), Some(&failure), "{plant:?} replays");
    }
}

/// How many seeds of a run find each planted defect, by which check, and
/// the first.
#[test]
#[ignore = "a measurement: run in release, OM_STORE_SCALE to scale"]
fn planted_defects_found_by_how_many_seeds() {
    // `OM_PLANT=<name>[,<name>...]` measures those defects alone.
    let only = std::env::var("OM_PLANT").ok();
    let mut measured = BTreeSet::new();
    for plant in PLANTS.into_iter().chain(SCHEDULED).chain(MEASURED) {
        let name = format!("{plant:?}");
        if !measured.insert(name.clone()) {
            continue;
        }
        if only
            .as_ref()
            .is_some_and(|o| !o.split(',').any(|n| n == name))
        {
            continue;
        }
        let seeds = seeds(SEEDS);
        let mut kinds: BTreeMap<String, (u64, u64, String)> = BTreeMap::new();
        // With `OM_PLANT_LIST`, each seed's verdict, and whether an open of
        // that run came up fenced.
        let list = std::env::var("OM_PLANT_LIST").is_ok();
        let mut listed = Vec::new();
        for seed in &seeds {
            let (outcome, fenced) = run_counting(*seed, setup(*seed, STEPS, Some(plant)));
            if list {
                let fenced = if fenced > 0 { "fenced" } else { "unfenced" };
                let found = if outcome.is_err() { "found" } else { "missed" };
                listed.push(format!("{seed} {found} {fenced}"));
            }
            if let Err(e) = outcome {
                let what = e.text.split_once(": ").map_or(e.text.as_str(), |(_, w)| w);
                let what: String = what
                    .chars()
                    .map(|c| if c.is_ascii_digit() { '#' } else { c })
                    .collect();
                let kind = format!(
                    "{:?} ({}): {what}",
                    e.check,
                    if is_expected(plant, &e) {
                        "expected"
                    } else {
                        "NOT EXPECTED"
                    }
                );
                kinds.entry(kind).or_insert((0, *seed, e.text.clone())).0 += 1;
            }
        }
        let found: u64 = kinds.values().map(|k| k.0).sum();
        eprintln!("{plant:?}: found by {found} of {} seeds", seeds.len());
        if SCHEDULED.contains(&plant) {
            let (cases, first) = scheduled_finds(plant);
            eprintln!(
                "  and by {cases} of the {} cases of its fixed schedule; the first: {}",
                scheduled_cases(plant),
                first.map_or(String::new(), |f| f.to_string())
            );
        }
        if list {
            eprintln!("  each seed: {}", listed.join(", "));
        }
        for (kind, (n, first, text)) in kinds {
            eprintln!("  {n} seeds, the first {first}: {kind}");
            eprintln!("    in full: {text}");
        }
    }
}

/// Whether a tree name is an open group's (`group:` and its id).
fn is_group(name: &TreeName) -> bool {
    matches!(
        crate::apply::TreeId::from_name(name.as_bytes()),
        Some(crate::apply::TreeId::Group(_))
    )
}

/// A member's id in the core-level tests.
fn id(n: u8) -> ServerId {
    [n; 16]
}

/// The core of member `me` of three, its log holding entries of `terms`.
fn core_of(me: u8, terms: &[u64], term: u64) -> Core {
    let cfg = Config {
        pin_timeouts: None,
        me: id(me),
        members: vec![id(1), id(2), id(3)],
        election: 4,
        heartbeat: 1,
        batch: 2,
        batch_bytes: 1 << 10,
        max_entry: 1 << 10,
        seed: 5,
        plant: None,
    };
    let rec = Recovered {
        server: id(me),
        start_count: 1,
        term,
        vote: None,
        base: Pos::default(),
        terms: terms.to_vec(),
        committed: 0,
        published: 0,
        largest: None,
        repair: None,
        unreadable: false,
    };
    Core::new(cfg, &rec).unwrap()
}

/// Makes `a` the leader of the next term with `voter`'s votes, its `empty`
/// entry durable, and returns the appends it sends then: to whom, `prev`,
/// and the first and last entries.
fn elect(a: &mut Core, voter: ServerId) -> Vec<(ServerId, Pos, u64, u64)> {
    for _ in 0..100 {
        if a.role() == Role::PreCandidate {
            break;
        }
        a.tick();
    }
    let ask = |a: &Core, body| Message {
        from: voter,
        to: a.me(),
        term: a.term(),
        start: 1,
        body,
    };
    let round = a.term() + 1;
    a.receive(ask(
        a,
        Body::PreVoteReply {
            round,
            granted: true,
        },
    ));
    assert_eq!(a.role(), Role::Candidate);
    a.receive(ask(a, Body::VoteReply { granted: true }));
    assert_eq!(a.role(), Role::Leader);
    let out = a.flushed(a.last());
    sends(a, &out)
}

/// The appends a message leads to, reported sent ([`sends`]).
fn recv(a: &mut Core, m: Message) -> Vec<(ServerId, Pos, u64, u64)> {
    let out = a.receive(m);
    sends(a, &out)
}

/// The appends among `actions`, each reported sent whole as a member
/// does ([`Core::sent`]): to whom, `prev`, the first and last entries.
fn sends(a: &mut Core, actions: &[Action]) -> Vec<(ServerId, Pos, u64, u64)> {
    let out: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::SendAppend {
                to,
                prev,
                first,
                last,
                ..
            } => Some((*to, *prev, *first, *last)),
            _ => None,
        })
        .collect();
    for (to, prev, _, last) in &out {
        a.sent(*to, prev.index, (*last).max(prev.index));
    }
    out
}

/// Member `from`'s answer, in `term` and its `start`, to an append of
/// member 1 that named `prev`, in `echo_term` and start `echo_start`.
#[allow(clippy::too_many_arguments)]
fn reply_to(
    from: u8,
    term: u64,
    start: u64,
    echo_term: u64,
    echo_start: u64,
    prev: u64,
    matched: Option<u64>,
    hint: u64,
) -> Message {
    Message {
        from: id(from),
        to: id(1),
        term,
        start,
        body: Body::AppendReply {
            echo: Echo {
                term: echo_term,
                start: echo_start,
                prev,
            },
            matched,
            hint,
        },
    }
}

/// Member `from`'s answer, in the leader's term, to the append it has out
/// now.
fn reply(from: u8, term: u64, prev: u64, matched: Option<u64>, hint: u64) -> Message {
    reply_to(from, term, 1, term, 1, prev, matched, hint)
}

/// A reply counts only against the append it repeats and no further than
/// the leader sent; a refusal only of the append out now; a malformed
/// message changes nothing; a higher term is taken from any message; an
/// append that is not whole changes nothing else (section 7.1, trust).
#[test]
fn a_core_takes_from_a_message_only_what_it_asked_for() {
    let mut a = core_of(1, &[1, 1, 1], 1);
    let sent = elect(&mut a, id(2));
    let term = a.term();
    let (_, prev, first, last) = sent.iter().copied().find(|s| s.0 == id(2)).unwrap();
    assert_eq!((prev.index, first, last), (3, 4, 4));
    // A success repeating an earlier term, or another start, of the leader:
    // passed over.
    a.receive(reply_to(2, term, 1, term - 1, 1, 3, Some(4), 0));
    a.receive(reply_to(2, term, 1, term, 9, 3, Some(4), 0));
    assert_eq!((a.progress[&id(2)].matched, a.committed()), (0, 0));
    // A refusal of an append not out now: passed over. (The first append
    // to a follower is a probe: `next` stays until a success.)
    assert!(a.receive(reply(2, term, 1, None, 0)).is_empty());
    assert_eq!(a.progress[&id(2)].next, 4);
    // A success claiming past what was sent counts only as far as was sent:
    // the leader's entry 4 is committed, nothing past it.
    a.receive(reply(2, term, 3, Some(9), 9));
    assert_eq!((a.progress[&id(2)].matched, a.committed()), (4, 4));
    // A term past the bound: malformed, nothing changes.
    let past = Message {
        term: u64::MAX,
        ..reply(3, term, 0, None, 0)
    };
    assert!(a.receive(past).is_empty());
    assert_eq!((a.term(), a.role()), (term, Role::Leader));
    // A higher term, from a reply that answers nothing: taken and recorded.
    let stray = Message {
        from: id(3),
        to: id(1),
        term: term + 5,
        start: 1,
        body: Body::PreVoteReply {
            round: 0,
            granted: false,
        },
    };
    let out = a.receive(stray);
    assert!(matches!(out[..], [Action::SaveTerm { term: t, vote: None }] if t == term + 5));
    assert_eq!(a.role(), Role::Follower);
    // A malformed append changes nothing, the term and start included:
    // entries past its term, more than a batch's entries, more than a
    // batch's bytes in more than one entry. (An entry past the largest is
    // refused with its reason: the blocked follower's test.)
    let wire = |index, term, len: usize| Wire {
        index,
        term,
        kind: crate::entry::Kind::Empty.code(),
        file: 0,
        payload: vec![0; len],
        hash: [0; 32],
    };
    for entries in [
        vec![wire(1, 3, 0)],
        vec![wire(1, 2, 0), wire(2, 2, 0), wire(3, 2, 0)],
        vec![wire(1, 2, 600), wire(2, 2, 600)],
    ] {
        let mut f = core_of(3, &[], 0);
        let append = Message {
            from: id(1),
            to: id(3),
            term: 2,
            start: 1,
            body: Body::Append {
                prev: Pos::default(),
                entries,
                committed: MAX_INDEX,
            },
        };
        let out = f.receive(append);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(f.term(), 0);
        assert!(f.starts.is_empty());
    }
}

/// A refusal delivered twice, the second after the follower caught up and
/// the leader's log was retired past the refusal's hint, leaves the
/// follower where it is; a follower is called behind only when it refuses
/// a probe at the log's base as it is when the refusal arrives.
#[test]
fn a_delayed_rejection_does_not_strand_a_follower() {
    let mut a = core_of(1, &[1; 10], 1);
    let sent = elect(&mut a, id(3));
    let term = a.term();
    let (_, prev, _, _) = sent.iter().copied().find(|s| s.0 == id(2)).unwrap();
    assert_eq!(prev.index, 10);
    // B's log ends at 5: it refuses the probe, and the refusal is repeated
    // in the network.
    let refusal = reply(2, term, 10, None, 5);
    let (_, prev, _, last) = recv(&mut a, refusal.clone())[0];
    assert_eq!((prev.index, last), (5, 7));
    let (_, prev, _, last) = recv(&mut a, reply(2, term, 5, Some(7), 7))[0];
    assert_eq!((prev.index, last), (7, 9));
    let (_, prev, _, last) = recv(&mut a, reply(2, term, 7, Some(9), 9))[0];
    assert_eq!((prev.index, last), (9, 11));
    a.compacted(Pos { index: 8, term: 1 });
    // The repeated refusal names an entry B has not acknowledged: B is
    // probed again, after what it acknowledged, and is not behind.
    let (_, prev, _, _) = recv(&mut a, refusal)[0];
    assert_eq!(prev.index, 9);
    assert!(!a.behind().contains(&id(2)));
    // B's answer to that probe: it holds everything, and appends follow
    // one another again.
    assert!(recv(&mut a, reply(2, term, 9, Some(11), 11)).is_empty());
    let p = a.progress[&id(2)];
    assert_eq!((p.matched, p.next, p.probing), (11, 12, false));
    // A refusal that truly asks for what is retired comes only from a later
    // start of B, which makes the leader forget what B held: a probe at the
    // base first, and behind only once that is refused.
    let later = |prev, hint| reply_to(2, term, 2, term, 1, prev, None, hint);
    // B's first message of its new start: the leader forgets, and the
    // refusal answers no append out now.
    assert!(recv(&mut a, later(9, 5)).is_empty());
    let out = {
        let out = a.tick();
        sends(&mut a, &out)
    };
    let (_, prev, _, _) = out.iter().copied().find(|s| s.0 == id(2)).unwrap();
    assert_eq!(prev.index, 11);
    let (_, prev, _, _) = recv(&mut a, later(11, 5))[0];
    assert_eq!(prev.index, 8);
    assert!(!a.behind().contains(&id(2)));
    // The base moves on before B's answer to the probe at 8 arrives: that
    // answer is of the probe out now, but not at the base as it is now, so
    // B is probed at the new base, and is behind only once it refuses that.
    a.compacted(Pos { index: 10, term: 1 });
    let out = recv(&mut a, later(8, 5));
    assert!(!a.behind().contains(&id(2)));
    assert_eq!(out[0].1.index, 10);
    recv(&mut a, later(10, 5));
    assert!(a.behind().contains(&id(2)));
}

/// After an action fails, a member takes nothing more: the vote queued
/// after the failed record of it is not sent (section 7.1).
#[test]
fn a_member_takes_nothing_after_a_failed_action() {
    let sims: Vec<Sim> = (0..3).map(|i| Sim::new(900 + i)).collect();
    let ids: Vec<ServerId> = sims
        .iter()
        .map(|s| Store::create_member(Arc::new(s.fs()), &s.random(), STORE).unwrap())
        .collect();
    let cfg = Config {
        pin_timeouts: None,
        me: ids[1],
        members: ids.clone(),
        election: 10,
        heartbeat: 3,
        batch: 3,
        batch_bytes: 16 << 10,
        max_entry: u64::from(STORE.log.max_payload),
        seed: 1,
        plant: None,
    };
    let (mut b, _) = Member::open(Arc::new(sims[1].fs()), STORE, cfg).unwrap();
    let ask = Message {
        from: ids[0],
        to: ids[1],
        term: 1,
        start: 1,
        body: Body::Vote {
            last: Pos::default(),
        },
    };
    assert!(b.receive(ask.clone()));
    assert_eq!(b.waiting(), 2);
    sims[1].place(sims[1].steps() + 1, Fault::FailWrite);
    assert!(b.perform().is_err());
    assert!(matches!(b.perform(), Err(WriteError::Stopped(_))));
    assert!(b.stopped().is_some());
    assert!(!b.receive(ask));
    assert!(!b.tick());
    assert!(b.checkpoint().is_err());
}

/// A follower that is behind by entries near the largest payload, more of
/// them than its log can hold in one write, catches up (the leader's
/// appends carry up to eight).
#[test]
fn a_follower_catches_up_through_entries_larger_than_a_batch() {
    let store = store::Config {
        pages: crate::pagefile::Config {
            dirty_budget: 1 << 14,
            ..STORE.pages
        },
        ..STORE
    };
    let setup = Setup {
        members: 3,
        steps: 0,
        plant: None,
        store,
        batch: Some((8, 64 << 10)),
    };
    let mut w = World::new(11, setup).unwrap();
    w.calm();
    w.settle().unwrap();
    let lead = w.leading().unwrap();
    let b = (0..3).find(|i| *i != lead).unwrap();
    w.nodes[b].member = None;
    w.nodes[b].down_until = u64::MAX;
    // A file, then sixteen entries of about 3.9 KiB, committed by the
    // other two.
    let next = w.nodes[lead].member.as_ref().unwrap().core.last().index + 1;
    let added = FileEvent::Added {
        name: b"large".to_vec(),
        flags: 0,
        page0: vec![7; 16],
    };
    assert!(w.nodes[lead]
        .member
        .as_mut()
        .unwrap()
        .propose(next, Payload::File(added)));
    for k in 0..17u8 {
        let committed = |w: &World| {
            let c = &w.nodes[lead].member.as_ref().unwrap().core;
            c.serving() && c.committed() == c.last().index
        };
        assert!(w.run_until(100, committed).unwrap(), "entry {k}");
        if k == 16 {
            break;
        }
        let change = Change {
            edits: vec![Edit::leaf(vec![vec![k]], vec![k; 3_900])],
            ..Change::default()
        };
        let member = w.nodes[lead].member.as_mut().unwrap();
        assert!(member.propose(next, Payload::Change(change)));
    }
    w.nodes[b].down_until = 0;
    w.settle().unwrap();
    let lead = w.leading().unwrap();
    let leader = &w.nodes[lead].member.as_ref().unwrap().core;
    let follower = &w.nodes[b].member.as_ref().unwrap().core;
    assert!(!leader.behind().contains(&follower.me()));
    assert_eq!(follower.published(), leader.committed());
}

/// A fixed schedule's world: no faults, and nothing moves but what the
/// script does.
impl World {
    /// [`World::scripted`] with appends of at most `batch` entries and the
    /// election timeout and heartbeat `timing`, every member started again
    /// with them.
    fn scripted_with(
        members: usize,
        plant: Option<Plant>,
        batch: u64,
        timing: (u64, u64),
    ) -> World {
        let setup = Setup {
            members,
            steps: 0,
            plant,
            store: STORE,
            batch: Some((batch, 16 << 10)),
        };
        let mut w = World::new(7, setup).unwrap();
        w.calm();
        w.small = None;
        w.timing = timing;
        for i in 0..members {
            w.restart(i).unwrap();
        }
        w
    }

    fn scripted(members: usize, plant: Option<Plant>) -> World {
        World::scripted_seed(7, members, plant)
    }

    /// The same, with seed `seed`'s settings (timing, the regimes drawn).
    fn scripted_seed(seed: u64, members: usize, plant: Option<Plant>) -> World {
        let setup = Setup {
            members,
            steps: 0,
            plant,
            store: STORE,
            batch: Some((8, 16 << 10)),
        };
        let mut w = World::new(seed, setup).unwrap();
        w.calm();
        w
    }

    fn who(&self, id: ServerId) -> usize {
        self.ids.iter().position(|x| *x == id).unwrap()
    }

    fn core_of(&self, i: usize) -> &Core {
        &self.nodes[i].member.as_ref().unwrap().core
    }

    /// Member `i`'s actions, all of them; what it sends goes into the
    /// network.
    fn drain(&mut self, i: usize) -> Outcome {
        while self.nodes[i].member.as_ref().is_some_and(|m| !m.idle()) {
            self.act(i)?;
        }
        Ok(())
    }

    /// Delivers, oldest first, every message in the network `pick` chooses
    /// (by message, sender and receiver), and what each leads to, until
    /// none is left that it chooses.
    fn pass(&mut self, pick: impl Fn(&Message, usize, usize) -> bool) -> Outcome {
        loop {
            let chosen = (0..self.flight.len()).find(|k| {
                let m = &self.flight[*k].2;
                pick(m, self.who(m.from), self.who(m.to))
            });
            let Some(k) = chosen else {
                return Ok(());
            };
            let to = self.who(self.flight[k].2.to);
            self.drain(to)?;
            self.deliver(k)?;
            self.drain(to)?;
        }
    }

    /// Delivers the oldest message in the network `pick` chooses (by
    /// message, sender and receiver), and what it leads to at its receiver;
    /// whether there was one.
    fn one(&mut self, pick: impl Fn(&Message, usize, usize) -> bool) -> Outcome<bool> {
        let chosen = (0..self.flight.len()).find(|k| {
            let m = &self.flight[*k].2;
            pick(m, self.who(m.from), self.who(m.to))
        });
        let Some(k) = chosen else {
            return Ok(false);
        };
        let to = self.who(self.flight[k].2.to);
        self.drain(to)?;
        self.deliver(k)?;
        self.drain(to)?;
        Ok(true)
    }

    /// Takes out of the network every message `pick` chooses.
    fn take(&mut self, pick: impl Fn(&Message, usize, usize) -> bool) -> Vec<Message> {
        let mut taken = Vec::new();
        let mut k = 0;
        while k < self.flight.len() {
            let m = &self.flight[k].2;
            if pick(m, self.who(m.from), self.who(m.to)) {
                taken.push(self.flight.remove(k).2);
            } else {
                k += 1;
            }
        }
        taken
    }

    /// Member `i` alone ticks `n` times.
    fn tick_member(&mut self, i: usize, n: u64) -> Outcome {
        for _ in 0..n {
            self.nodes[i].member.as_mut().unwrap().tick();
            self.drain(i)?;
        }
        Ok(())
    }

    /// Member `c` wins an election with the votes of `voters`, who first
    /// stop hearing from any leader; whatever else the election sends is
    /// dropped. It leads with its `empty` entry durable.
    fn win(&mut self, c: usize, voters: &[usize]) -> Outcome {
        let election = self.timing.0;
        for &v in voters {
            self.tick_member(v, election)?;
        }
        let ballot = |m: &Message| {
            matches!(
                m.body,
                Body::PreVote { .. }
                    | Body::Vote { .. }
                    | Body::PreVoteReply { .. }
                    | Body::VoteReply { .. }
            )
        };
        self.take(|m, _, _| ballot(m));
        // A round refused for a voter's higher term teaches the candidate
        // that term: it asks again on its next timeout.
        for _ in 0..3 {
            for _ in 0..4 * election {
                if self.core_of(c).role() == Role::PreCandidate {
                    break;
                }
                self.tick_member(c, 1)?;
            }
            assert_eq!(self.core_of(c).role(), Role::PreCandidate);
            self.pass(|m, f, t| {
                ballot(m) && ((f == c && voters.contains(&t)) || (t == c && voters.contains(&f)))
            })?;
            self.take(|m, _, _| ballot(m));
            if self.core_of(c).role() == Role::Leader {
                break;
            }
        }
        assert_eq!(self.core_of(c).role(), Role::Leader);
        self.take(|m, _, _| ballot(m));
        Ok(())
    }

    /// Appends and their answers between `leader` and `followers`.
    fn exchange(&mut self, leader: usize, followers: &[usize]) -> Outcome {
        self.pass(|m, f, t| {
            (f == leader && followers.contains(&t) && matches!(m.body, Body::Append { .. }))
                || (t == leader
                    && followers.contains(&f)
                    && matches!(m.body, Body::AppendReply { .. }))
        })
    }

    /// A client's entry at `leader`.
    fn write(&mut self, leader: usize, payload: Payload) -> Outcome {
        let next = self.core_of(leader).last().index + 1;
        let file = match payload {
            Payload::File(_) => next,
            _ => next - 1,
        };
        assert!(self.nodes[leader]
            .member
            .as_mut()
            .unwrap()
            .propose(file, payload));
        self.drain(leader)
    }
}

/// The schedule of the experiment review's P1-2 (five members): a leader
/// that was deposed and cut leads again, and an acknowledgement of its
/// earlier term, held back meanwhile, arrives. It must not be counted.
fn returning_leader(plant: Option<Plant>) -> Outcome {
    let (a, b, c, d, e) = (0, 1, 2, 3, 4);
    let mut w = World::scripted(5, plant);
    // A leads term 1; its `empty` reaches everyone.
    w.win(a, &[b, c, d, e])?;
    w.exchange(a, &[b, c, d, e])?;
    // Entries 2 and 3 of term 1 reach B only, and B's acknowledgements are
    // held back.
    let added = FileEvent::Added {
        name: b"f".to_vec(),
        flags: 0,
        page0: vec![7; 16],
    };
    w.write(a, Payload::File(added))?;
    w.write(
        a,
        Payload::Change(Change {
            edits: vec![Edit::leaf(vec![b"k".to_vec()], b"v".to_vec())],
            ..Change::default()
        }),
    )?;
    w.take(|m, f, t| f == a && t != b && matches!(m.body, Body::Append { .. }));
    w.pass(|m, f, t| f == a && t == b && matches!(m.body, Body::Append { .. }))?;
    let held = w.take(|_, f, t| f == b && t == a);
    assert!(!held.is_empty());
    // C leads term 2 with D and E; its `empty` at 2 reaches A, D and E: A
    // cuts its 2 and 3, and C commits 2.
    w.win(c, &[d, e])?;
    w.take(|_, f, t| f == c && t == b);
    w.exchange(c, &[a, d, e])?;
    assert_eq!(w.core_of(a).last().index, 2);
    // C stops. A leads term 3 with D and E; its `empty` at 3 reaches D only.
    w.nodes[c].member = None;
    w.nodes[c].down_until = u64::MAX;
    w.win(a, &[d, e])?;
    w.take(|m, f, t| f == a && t != d && matches!(m.body, Body::Append { .. }));
    w.exchange(a, &[d])?;
    // B's held acknowledgements of term 1 arrive.
    for m in held {
        w.seq += 1;
        w.flight.push((w.now, w.seq, m));
    }
    w.pass(|_, f, t| f == b && t == a)?;
    // A stops; C, back, stands with B and E and may lead: entry 3 was never
    // committed.
    w.nodes[a].member = None;
    w.nodes[a].down_until = u64::MAX;
    w.nodes[c].down_until = 0;
    w.open(c)?;
    w.win(c, &[b, e])?;
    w.exchange(c, &[b, e])
}

/// A leader that leads again after it was deposed and cut never counts an
/// acknowledgement of its earlier term; planted, it does, and the
/// simulator finds it.
#[test]
fn a_returning_leader_does_not_count_an_old_acknowledgement() {
    returning_leader(None).unwrap();
    let planted = returning_leader(Some(Plant::CountStaleSuccess)).unwrap_err();
    eprintln!("{planted}");
    assert!(is_expected(Plant::CountStaleSuccess, &planted), "{planted}");
}

/// Three bare cores on a network the test drives. Each does its actions as
/// a member would, its flushes and publications done at once, without a
/// store: entries carry no payload.
struct Net {
    cores: Vec<Core>,
    flight: Vec<Message>,
    /// Members whose messages are dropped, both ways.
    down: Vec<bool>,
}

impl Net {
    /// Logs holding entries of `logs`' terms, every member in `term`.
    fn with_logs(batch: u64, plant: Option<Plant>, logs: [&[u64]; 3], term: u64) -> Net {
        let cores = (1..=3u8)
            .zip(logs)
            .map(|(me, terms)| {
                let cfg = Config {
                    pin_timeouts: None,
                    me: id(me),
                    members: vec![id(1), id(2), id(3)],
                    election: 4,
                    heartbeat: 1,
                    batch,
                    batch_bytes: 1 << 10,
                    max_entry: 1 << 10,
                    seed: 9,
                    plant,
                };
                let rec = Recovered {
                    server: id(me),
                    start_count: 1,
                    term,
                    vote: None,
                    base: Pos::default(),
                    terms: terms.to_vec(),
                    committed: 0,
                    published: 0,
                    largest: None,
                    repair: None,
                    unreadable: false,
                };
                Core::new(cfg, &rec).unwrap()
            })
            .collect();
        Net {
            cores,
            flight: Vec::new(),
            down: vec![false; 3],
        }
    }

    /// Empty logs.
    fn new(batch: u64, plant: Option<Plant>) -> Net {
        Net::with_logs(batch, plant, [&[], &[], &[]], 0)
    }

    fn at(id: ServerId) -> usize {
        usize::from(id[0]) - 1
    }

    fn post(&mut self, m: Message) {
        if !self.down[Net::at(m.from)] && !self.down[Net::at(m.to)] {
            self.flight.push(m);
        }
    }

    /// Member `i` does `actions`.
    fn act(&mut self, i: usize, actions: Vec<Action>) {
        let mut queue: VecDeque<Action> = actions.into();
        while let Some(a) = queue.pop_front() {
            let c = &mut self.cores[i];
            match a {
                Action::Flush { .. } => {
                    let last = c.last();
                    queue.extend(c.flushed(last));
                }
                Action::Publish(through) => {
                    let to = through.min(c.durable().index);
                    c.published_to(to);
                }
                Action::Send(m) => self.post(m),
                Action::SendAppend {
                    to,
                    term,
                    start,
                    prev,
                    first,
                    last,
                    committed,
                } => {
                    let entries: Vec<Wire> = (first..=last)
                        .map(|index| Wire {
                            index,
                            term: c.term_at(index).unwrap(),
                            kind: crate::entry::Kind::Empty.code(),
                            file: 0,
                            payload: Vec::new(),
                            hash: [0; 32],
                        })
                        .collect();
                    c.sent(to, prev.index, last.max(prev.index));
                    let m = Message {
                        from: c.me(),
                        to,
                        term,
                        start,
                        body: Body::Append {
                            prev,
                            entries,
                            committed,
                        },
                    };
                    self.post(m);
                }
                _ => {}
            }
        }
    }

    fn tick(&mut self, i: usize) {
        let actions = self.cores[i].tick();
        self.act(i, actions);
    }

    /// Delivers message `k` in the network.
    fn deliver(&mut self, k: usize) {
        let m = self.flight.remove(k);
        let to = Net::at(m.to);
        let actions = self.cores[to].receive(m);
        self.act(to, actions);
    }

    /// The first message in the network from `from` to `to`.
    fn find(&self, from: usize, to: usize) -> Option<usize> {
        self.flight
            .iter()
            .position(|m| Net::at(m.from) == from && Net::at(m.to) == to)
    }

    /// Delivers, oldest first, every message from `from` to `to` in the
    /// network now (not those they lead to).
    fn pass(&mut self, from: usize, to: usize) -> usize {
        let n = self
            .flight
            .iter()
            .filter(|m| Net::at(m.from) == from && Net::at(m.to) == to)
            .count();
        for _ in 0..n {
            let k = self.find(from, to).unwrap();
            self.deliver(k);
        }
        n
    }

    /// Delivers everything between `x` and `y`, what it leads to included.
    fn settle(&mut self, x: usize, y: usize) {
        for _ in 0..10_000 {
            if self.pass(x, y) + self.pass(y, x) == 0 {
                return;
            }
        }
        panic!("the network does not drain");
    }

    /// Member 1 leads with member 3's vote, member 2 heard or not.
    fn elect_first(&mut self) {
        for _ in 0..100 {
            if self.cores[0].role() == Role::PreCandidate {
                break;
            }
            self.tick(0);
        }
        self.settle(0, 2);
        self.settle(0, 1);
        assert_eq!(self.cores[0].role(), Role::Leader);
    }

    /// A client's entry at member 1.
    fn write(&mut self) {
        let actions = self.cores[0].propose(0, Payload::Empty).unwrap();
        self.act(0, actions);
    }

    fn last(&self, i: usize) -> u64 {
        self.cores[i].last().index
    }

    /// Member `i` starts again from what it holds, with `max_entry` and its
    /// next start count.
    fn restart(&mut self, i: usize, max_entry: u64) {
        let c = &self.cores[i];
        let cfg = Config {
            pin_timeouts: None,
            max_entry,
            ..c.cfg.clone()
        };
        let rec = Recovered {
            server: c.me(),
            start_count: c.start() + 1,
            term: c.term(),
            vote: c.vote,
            base: c.base(),
            terms: c.terms.clone(),
            committed: c.committed(),
            published: c.published(),
            largest: None,
            repair: None,
            unreadable: false,
        };
        self.cores[i] = Core::new(cfg, &rec).unwrap();
    }
}

/// Round 3's finding 1: member 1 leads; member 2 gets the append of entry
/// 3 before that of entry 2 and refuses it. From then on, a newer append
/// goes out before each of member 2's answers arrives, while member 3
/// keeps up and writes go on. `stop` stops member 3 after that many
/// writes. Returns member 2's last entry, the leader's, and the leader's
/// committed position.
fn overtaken(plant: Option<Plant>, stop: Option<usize>) -> (u64, u64, u64) {
    let (a, b, c) = (0, 1, 2);
    let mut net = Net::new(4, plant);
    net.elect_first();
    net.write();
    net.write();
    let k = net.find(a, b).unwrap();
    let first = net.flight.remove(k);
    let k = net.find(a, b).unwrap();
    net.deliver(k);
    net.flight.push(first);
    for round in 0..40 {
        if stop == Some(round) {
            net.down[c] = true;
            net.flight
                .retain(|m| Net::at(m.from) != c && Net::at(m.to) != c);
        }
        net.write();
        net.settle(a, c);
        net.pass(b, a);
        net.pass(a, b);
    }
    (net.last(b), net.last(a), net.cores[a].committed())
}

/// While writes go on, a follower each of whose refusals is overtaken by a
/// newer append catches up within a few rounds: a refusal of any append
/// above what it acknowledged puts it to probing at once. With round 2's
/// rule (a refusal counts only if it answers the last append sent), it
/// stays where it was for as long as the writes go on.
#[test]
fn a_follower_whose_refusals_are_overtaken_catches_up() {
    let (follower, leader, _) = overtaken(None, None);
    assert_eq!(follower, leader);
    let (follower, leader, _) = overtaken(Some(Plant::RefusalLatestOnly), None);
    assert!(
        leader - follower > 35,
        "planted: at {follower}, the leader at {leader}"
    );
}

/// The standstill: the follower that kept the commits going stops after
/// the other was left behind. The one left behind catches up and the
/// leader commits on; planted, it commits nothing more.
#[test]
fn commits_go_on_when_the_follower_that_kept_up_stops() {
    let (follower, leader, committed) = overtaken(None, Some(0));
    assert_eq!(follower, leader);
    assert!(
        committed + 1 >= leader,
        "committed {committed}, the leader at {leader}"
    );
    let (_, leader, committed) = overtaken(Some(Plant::RefusalLatestOnly), Some(0));
    assert!(
        committed <= 3,
        "planted: committed {committed}, the leader at {leader}"
    );
}

/// Round 3's finding 2: a refusal held back while the follower caught up
/// and the leader's log was retired to the entry the refusal names is old
/// news (it names an entry the follower acknowledged), so the follower is
/// not called behind.
#[test]
fn an_old_refusal_at_the_base_does_not_call_a_follower_behind() {
    let (a, b, c) = (0, 1, 2);
    let mut net = Net::new(2, None);
    net.elect_first();
    net.write();
    net.settle(a, b);
    net.settle(a, c);
    // The append of entry 3 to B is held; the next, naming 3, is refused.
    net.write();
    let k = net.find(a, b).unwrap();
    let held = net.flight.remove(k);
    net.write();
    let k = net.find(a, b).unwrap();
    net.deliver(k);
    let k = net.find(b, a).unwrap();
    let refusal = net.flight.remove(k);
    // C commits through 4, and the leader retires its log through 3.
    net.settle(a, c);
    assert_eq!(net.cores[a].committed(), 4);
    let term = net.cores[a].term_at(3).unwrap();
    net.cores[a].compacted(Pos { index: 3, term });
    assert_eq!(net.cores[a].base().index, 3);
    // The held append reaches B, and its success the leader.
    net.flight.push(held);
    net.pass(a, b);
    net.pass(b, a);
    assert_eq!(net.cores[a].progress[&id(2)].matched, 3);
    // The old refusal names the base as it is now.
    net.flight.push(refusal);
    net.pass(b, a);
    assert!(!net.cores[a].behind().contains(&id(2)));
    assert!(!net.cores[a].progress[&id(2)].probing);
}

/// Seed 190's loop (round 2): a follower with a tail of an older term, a
/// heartbeat out between each step back and its refusal. Round 2's first
/// echoes moved `next` on with every append sent, so the heartbeat probed
/// past the step back, the step back's refusal no longer answered the
/// append out now, and the leader went back and forth between two
/// entries. A probed follower's `next` stays until a success, a heartbeat
/// repeats the probe, and only the refusal of the probe out now moves it;
/// the refusals now taken at once while appends follow one another do not
/// change that, since a probed follower is never in that state.
#[test]
fn a_heartbeat_does_not_probe_past_a_step_back() {
    let (a, b) = (0, 1);
    let ours: &[u64] = &[1, 2, 2, 2, 2, 2];
    let mut net = Net::with_logs(1, None, [ours, &[1, 1, 1], ours], 2);
    net.down[b] = true;
    net.elect_first();
    net.down[b] = false;
    let mut caught = None;
    for round in 0..12 {
        net.tick(a);
        net.pass(a, b);
        net.pass(b, a);
        if net.last(b) == net.last(a) && net.cores[b].term_at(3) == Some(2) {
            caught = Some(round);
            break;
        }
    }
    assert!(caught.is_some(), "member 2 at {:?}", net.cores[b].last());
}

/// A follower given a lower largest entry refuses a larger one with its
/// reason; the leader reports it blocked, apart from behind, and sends it
/// only empty heartbeats, which read nothing from the log.
#[test]
fn a_follower_that_takes_no_entry_that_large_is_blocked() {
    let (a, b) = (0, 1);
    let mut net = Net::new(1, None);
    net.elect_first();
    net.write();
    let k = net.find(a, b).unwrap();
    let Body::Append { prev, .. } = net.flight.remove(k).body else {
        panic!("an append");
    };
    let term = net.cores[a].term();
    net.flight.push(Message {
        from: id(2),
        to: id(1),
        term,
        start: 1,
        body: Body::AppendTooLarge {
            echo: Echo {
                term,
                start: 1,
                prev: prev.index,
            },
            index: prev.index + 1,
            size: 4096,
            limit: 1024,
        },
    });
    net.pass(b, a);
    let oversize = Oversize {
        index: prev.index + 1,
        size: 4096,
        limit: 1024,
    };
    assert_eq!(net.cores[a].blocked(), vec![(id(2), oversize)]);
    assert!(net.cores[a].behind().is_empty());
    for _ in 0..3 {
        net.write();
        net.tick(a);
        for m in net.flight.iter().filter(|m| Net::at(m.to) == b) {
            assert!(matches!(&m.body, Body::Append { entries, .. } if entries.is_empty()));
        }
        net.settle(a, b);
        net.settle(a, 2);
    }
    assert_eq!(net.cores[a].blocked().len(), 1);
    // The follower's own refusal, of an entry past its limit.
    let mut f = core_of(3, &[], 0);
    let big = Message {
        from: id(1),
        to: id(3),
        term: 2,
        start: 1,
        body: Body::Append {
            prev: Pos::default(),
            entries: vec![Wire {
                index: 1,
                term: 2,
                kind: crate::entry::Kind::Empty.code(),
                file: 0,
                payload: vec![0; 2 << 10],
                hash: [0; 32],
            }],
            committed: 0,
        },
    };
    let out = f.receive(big);
    assert!(
        out.iter().any(|a| matches!(
            a,
            Action::Send(Message {
                body: Body::AppendTooLarge {
                    index: 1,
                    size: 2048,
                    limit: 1024,
                    ..
                },
                ..
            })
        )),
        "{out:?}"
    );
    assert_eq!(f.last().index, 0);
}

/// A member does not open with a largest entry below one its log holds;
/// the refusal names the entry, its size and the limit asked for. A larger
/// limit opens.
#[test]
fn a_member_does_not_open_below_the_largest_entry_it_holds() {
    let sim = Sim::new(77);
    let fs = || -> Arc<dyn crate::sys::Fs> { Arc::new(sim.fs()) };
    let me = Store::create_member(fs(), &sim.random(), STORE).unwrap();
    let cfg = |max_entry| Config {
        pin_timeouts: None,
        me,
        members: vec![me],
        election: 4,
        heartbeat: 1,
        batch: 4,
        batch_bytes: 16 << 10,
        max_entry,
        seed: 1,
        plant: None,
    };
    let (mut m, _) = Member::open(fs(), STORE, cfg(4096)).unwrap();
    let run = |m: &mut Member| while m.perform().unwrap().is_some() {};
    for _ in 0..20 {
        m.tick();
        run(&mut m);
    }
    assert!(m.core().serving());
    let next = m.core().last().index + 1;
    let added = FileEvent::Added {
        name: b"f".to_vec(),
        flags: 0,
        page0: vec![7; 16],
    };
    assert!(m.propose(next, Payload::File(added)));
    run(&mut m);
    let change = Change {
        edits: vec![Edit::leaf(vec![b"k".to_vec()], vec![1; 3_000])],
        ..Change::default()
    };
    assert!(m.propose(next, Payload::Change(change)));
    run(&mut m);
    let large = m.core().last().index;
    assert_eq!(m.core().durable().index, large);
    drop(m);
    sim.restart();
    let refused = Member::open(fs(), STORE, cfg(1_000)).err().unwrap();
    assert!(
        matches!(refused, MemberError::EntryTooLarge { index, size, limit: 1_000 }
            if index == large && size > 3_000),
        "{refused}"
    );
    sim.restart();
    assert!(Member::open(fs(), STORE, cfg(4096)).is_ok());
}

/// Round 4's findings 1 and 2. A follower that retired a large entry and
/// opened again with a smaller largest entry takes a replay of the append
/// that carried it: what is at or before its base is not refused for its
/// size. A leader takes a size refusal only for an entry it carried to that
/// follower and the follower has not acknowledged.
#[test]
fn a_size_refusal_counts_only_for_an_entry_carried_and_not_acknowledged() {
    let (a, b) = (0, 1);
    let mut net = Net::new(1, None);
    net.elect_first();
    for _ in 0..3 {
        net.write();
        net.settle(a, b);
        net.settle(a, 2);
    }
    let term = net.cores[a].term();
    assert_eq!(net.cores[a].progress[&id(2)].matched, 4);
    // A copy of the append that carried entry 3, as if 2 KiB, held back.
    let wire = |index, len| Wire {
        index,
        term,
        kind: crate::entry::Kind::Empty.code(),
        file: 0,
        payload: vec![0; len],
        hash: [0; 32],
    };
    let replay = Message {
        from: id(1),
        to: id(2),
        term,
        start: 1,
        body: Body::Append {
            prev: Pos { index: 2, term },
            entries: vec![wire(3, 2 << 10)],
            committed: 4,
        },
    };
    // B retires through 4 and opens again, its largest entry 512 bytes.
    let cfg = Config {
        pin_timeouts: None,
        me: id(2),
        members: vec![id(1), id(2), id(3)],
        election: 4,
        heartbeat: 1,
        batch: 1,
        batch_bytes: 1 << 10,
        max_entry: 512,
        seed: 9,
        plant: None,
    };
    let rec = Recovered {
        server: id(2),
        start_count: 2,
        term,
        vote: None,
        base: Pos { index: 4, term },
        terms: Vec::new(),
        committed: 4,
        published: 4,
        largest: None,
        repair: None,
        unreadable: false,
    };
    net.cores[b] = Core::new(cfg, &rec).unwrap();
    // A hears B's new start and its success through 4.
    for _ in 0..3 {
        net.tick(a);
        net.settle(a, b);
    }
    assert_eq!(net.cores[a].progress[&id(2)].matched, 4);
    // The replay reaches B: taken, not refused for its size.
    let out = net.cores[b].receive(replay);
    assert!(
        !out.iter().any(|x| matches!(
            x,
            Action::Send(Message {
                body: Body::AppendTooLarge { .. },
                ..
            })
        )),
        "{out:?}"
    );
    // A size refusal as a follower that still checked retired entries
    // would send it: of an entry B acknowledged, old news.
    let refusal = |start, prev, index| Message {
        from: id(2),
        to: id(1),
        term,
        start,
        body: Body::AppendTooLarge {
            echo: Echo {
                term,
                start: 1,
                prev,
            },
            index,
            size: 2 << 10,
            limit: 512,
        },
    };
    let heard = net.cores[a].progress[&id(2)].heard_at;
    for _ in 0..2 {
        net.tick(a);
    }
    net.flight.clear();
    assert!(net.cores[a].receive(refusal(2, 2, 3)).is_empty());
    // Of an entry past any A carried to B since its new start: the last
    // append to B named 4 and carried nothing, so `sent` is 4 and what was
    // carried less; neither 5 nor 4 was carried.
    assert!(net.cores[a].receive(refusal(2, 4, 5)).is_empty());
    assert!(net.cores[a].receive(refusal(2, 3, 4)).is_empty());
    let p = net.cores[a].progress[&id(2)];
    assert!(net.cores[a].blocked().is_empty());
    assert_eq!((p.heard_at, p.carried), (heard, 0));
}

/// Three members settled, with entries written and committed: the ground
/// for the checker's hand-built cases.
fn settled(seed: u64) -> World {
    let setup = Setup {
        members: 3,
        steps: 0,
        plant: None,
        store: STORE,
        batch: Some((8, 64 << 10)),
    };
    let mut w = World::new(seed, setup).unwrap();
    w.calm();
    w.settle().unwrap();
    w.writing = true;
    w.run_until(40, |_| false).unwrap();
    w.writing = false;
    w.run_until(20, |_| false).unwrap();
    w
}

/// Round 4's finding 6: the commit record counts a holder's position only
/// with the entry its disk shows there, and a position a majority held
/// inside the record only with the hash it counted, compared.
#[test]
fn the_commit_record_counts_a_holder_only_with_its_entry() {
    let mut w = settled(21);
    let l = w.leading().unwrap();
    let term = w.core_of(l).term();
    let f = (0..3).find(|i| *i != l).unwrap();
    let max = w.oracle.max();
    // A durable entry its read does not show: not counted.
    let short = w.record_held(f, term, max + 5, [7; 32], &[], None);
    let failure = short.unwrap_err();
    eprintln!("a tip its read does not show: {failure}");
    assert_eq!(failure.check, Check::LogMatching);
    assert!(w.oracle.held[f].get(&term).is_none_or(|k| *k <= max));
    // A majority position inside the record whose hash was not counted.
    let at = w.oracle.held[l][&term];
    assert!(at <= max);
    w.oracle.chains.get_mut(&term).unwrap().remove(&at);
    let failure = w.check_majority(l, term).unwrap_err();
    eprintln!("a majority position without its hash: {failure}");
    assert_eq!(failure.check, Check::LogMatching);
}

/// Round 4's finding 7: an acknowledgement of the entry at the follower's
/// log base is checked against the checkpoint's entry there.
#[test]
fn an_acknowledgement_at_the_base_is_the_checkpoint_entry() {
    let mut w = settled(22);
    let l = w.leading().unwrap();
    let f = (0..3).find(|i| *i != l).unwrap();
    // Write and checkpoint until the follower's log retires a segment.
    for _ in 0..20 {
        w.writing = true;
        w.run_until(40, |_| false).unwrap();
        w.writing = false;
        w.run_until(10, |_| false).unwrap();
        w.checkpoint(f).unwrap();
        if w.base_of(f) > 0 {
            break;
        }
    }
    let base = w.base_of(f);
    assert!(base > 0);
    let leader = w.ids[l];
    let (saved, _) = w.nodes[f].member.as_ref().unwrap().store.saved_term();
    let echo = Echo {
        term: saved,
        start: w.core_of(l).start(),
        prev: base - 1,
    };
    let prev = Pos {
        index: base - 1,
        term: saved,
    };
    // The append carried, at the base, an entry other than the one the
    // checkpoint keeps.
    w.nodes[f].appended = Some((leader, echo, prev, vec![(base, [9; 32])]));
    let reply = Message {
        from: w.ids[f],
        to: leader,
        term: saved,
        start: w.core_of(f).start(),
        body: Body::AppendReply {
            echo,
            matched: Some(base),
            hint: base,
        },
    };
    let failure = w.check_answer(f, &reply).unwrap_err();
    eprintln!("an acknowledgement at the base: {failure}");
    assert_eq!(failure.check, Check::DurableAnswer);
}

/// A leader's report that a follower is behind exempts it from nothing: the
/// follower copies the leader's state and catches up (section 7.5).
#[test]
fn a_report_of_behind_exempts_a_follower_from_nothing() {
    let mut w = settled(23);
    let l = w.leading().unwrap();
    let f = (0..3).find(|i| *i != l).unwrap();
    let id = w.ids[f];
    w.nodes[l].member.as_mut().unwrap().core.behind.insert(id);
    assert!(w.core_of(l).behind().contains(&id));
    assert!(!w.excused(l, f).unwrap());
}

/// The first tick at which a member leads, within `ticks`, of three bare
/// cores (election timeout 4, heartbeat 1) ticked each tick, on a network
/// that delivers every message exactly `delay` ticks after it is sent.
fn first_leader(delay: u64, ticks: u64, plant: Option<Plant>) -> Option<u64> {
    let mut net = Net::new(1, plant);
    let mut queue: Vec<(u64, Message)> = Vec::new();
    let post = |net: &mut Net, queue: &mut Vec<(u64, Message)>, now: u64| {
        queue.extend(net.flight.drain(..).map(|m| (now + delay, m)));
    };
    for now in 1..=ticks {
        while let Some(k) = queue.iter().position(|(due, _)| *due <= now) {
            let (_, m) = queue.remove(k);
            net.flight.push(m);
            let last = net.flight.len() - 1;
            net.deliver(last);
            post(&mut net, &mut queue, now);
        }
        for i in 0..3 {
            net.tick(i);
            post(&mut net, &mut queue, now);
        }
        if net.cores.iter().any(|c| c.role() == Role::Leader) {
            return Some(now);
        }
    }
    None
}

/// Round 5's finding 1 (the second review by experiment): members that
/// follow the protocol, every message delivered two ticks late, elect a
/// leader. Standing restarts the election timer, so the vote has a full
/// timeout of its own; without that (planted), the pre-vote and the vote
/// must share one, and no leader comes in 400 ticks.
#[test]
fn a_candidate_has_a_full_timeout_for_its_vote() {
    let first = first_leader(2, 400, None);
    assert!(first.is_some_and(|t| t <= 100), "{first:?}");
    assert_eq!(first_leader(2, 400, Some(Plant::StandWithoutRestart)), None);
}

/// A follower blocked for its size starts again with the cluster's limit,
/// and writes go on: it catches up (the leader forgets it was blocked with
/// the rest of what it held of it). Planted, the leader keeps it blocked.
fn blocked_restart(plant: Option<Plant>) -> (u64, u64) {
    let (a, b) = (0, 1);
    let mut net = Net::new(1, plant);
    net.elect_first();
    net.write();
    let k = net.find(a, b).unwrap();
    let Body::Append { prev, .. } = net.flight.remove(k).body else {
        panic!("an append");
    };
    let term = net.cores[a].term();
    net.flight.push(Message {
        from: id(2),
        to: id(1),
        term,
        start: 1,
        body: Body::AppendTooLarge {
            echo: Echo {
                term,
                start: 1,
                prev: prev.index,
            },
            index: prev.index + 1,
            size: 4096,
            limit: 1024,
        },
    });
    net.pass(b, a);
    assert_eq!(net.cores[a].blocked().len(), 1);
    net.restart(b, 1 << 10);
    for _ in 0..20 {
        net.write();
        net.tick(a);
        net.settle(a, b);
        net.settle(a, 2);
    }
    (net.last(b), net.last(a))
}

#[test]
fn a_blocked_follower_that_starts_again_catches_up() {
    let (follower, leader) = blocked_restart(None);
    assert_eq!(follower, leader);
    let (follower, leader) = blocked_restart(Some(Plant::BlockedKeptAcrossRestart));
    assert!(
        leader - follower > 15,
        "planted: at {follower}, the leader at {leader}"
    );
}

/// Within one start, a size refusal of an entry the follower acknowledged is
/// old news, even when the leader carried that entry to it: the `matched`
/// half of the rule on its own (round 5's finding 3). Planted, it blocks
/// the follower.
fn size_refusal_at_matched(plant: Option<Plant>) -> bool {
    let (a, b) = (0, 1);
    let mut net = Net::new(1, plant);
    net.elect_first();
    for _ in 0..3 {
        net.write();
        net.settle(a, b);
        net.settle(a, 2);
    }
    let p = net.cores[a].progress[&id(2)];
    assert!(p.matched >= 3 && p.carried >= 3);
    let term = net.cores[a].term();
    let refusal = Message {
        from: id(2),
        to: id(1),
        term,
        start: 1,
        body: Body::AppendTooLarge {
            echo: Echo {
                term,
                start: 1,
                prev: 2,
            },
            index: 3,
            size: 4096,
            limit: 1024,
        },
    };
    net.cores[a].receive(refusal);
    net.cores[a].blocked().is_empty()
}

#[test]
fn a_size_refusal_of_an_acknowledged_entry_is_old_news() {
    assert!(size_refusal_at_matched(None));
    assert!(!size_refusal_at_matched(Some(Plant::SizeRefusalAtMatched)));
}

/// Every check of a message's shape (`Core::well_formed`), each broken alone
/// by one message: the receiver answers nothing and changes nothing, not
/// even the start count it records of a sender it has not heard from, so
/// that without that one check the message would change something (round
/// 5's finding 2). Section 7.1 lists the relations.
#[test]
fn a_message_that_breaks_one_relation_changes_nothing() {
    use crate::entry::Kind;
    // A follower of term 1 holding two entries of term 1; a leader of term
    // 2 (its empty at 4); a pre-candidate asking for round 2.
    let follower = core_of(3, &[1, 1], 1);
    let mut leader = core_of(1, &[1, 1, 1], 1);
    elect(&mut leader, id(2));
    assert_eq!(leader.term(), 2);
    let mut precandidate = core_of(2, &[1], 1);
    for _ in 0..100 {
        if precandidate.role() == Role::PreCandidate {
            break;
        }
        precandidate.tick();
    }
    assert_eq!(precandidate.role(), Role::PreCandidate);
    // A member in repair, its required end not yet known, that follows the
    // leader of term 2: a well-formed answer of it gives its end.
    let mut repairing = core_of(3, &[1, 1], 1);
    repairing.repair = Some(Repair { required_end: None });
    repairing.receive(Message {
        from: id(1),
        to: id(3),
        term: 2,
        start: 1,
        body: Body::Append {
            prev: Pos { index: 2, term: 1 },
            entries: Vec::new(),
            committed: 0,
        },
    });
    assert_eq!(repairing.leader(), Some(id(1)));
    let pos = |index, term| Pos { index, term };
    let wire = |index, term, len: usize| Wire {
        index,
        term,
        kind: Kind::Empty.code(),
        file: 0,
        payload: vec![0; len],
        hash: [0; 32],
    };
    let message = |from: u8, to: u8, term, body| Message {
        from: id(from),
        to: id(to),
        term,
        start: 1,
        body,
    };
    let append = |term, prev, entries| {
        let body = Body::Append {
            prev,
            entries,
            committed: 0,
        };
        message(1, 3, term, body)
    };
    let echo = |prev| Echo {
        term: 2,
        start: 1,
        prev,
    };
    let reply = |term, prev, matched, hint| {
        let body = Body::AppendReply {
            echo: echo(prev),
            matched,
            hint,
        };
        message(3, 1, term, body)
    };
    let too_large = |term, index, size| {
        let body = Body::AppendTooLarge {
            echo: echo(3),
            index,
            size,
            limit: 1024,
        };
        message(3, 1, term, body)
    };
    let fenced = |term, prev, matched, hint| {
        let body = Body::Fenced {
            echo: echo(prev),
            found: Some(Finding { matched, hint }),
        };
        message(3, 1, term, body)
    };
    let end = |term, last, at: Pos| {
        let body = Body::EndReply {
            start: repairing.start(),
            last,
            at,
            hash: [0; 32],
        };
        message(1, 3, term, body)
    };
    // Well formed, each changes what it reaches.
    let changes = |core: &Core, m: Message| {
        let mut c = core.clone();
        c.receive(m);
        format!("{c:?}") != format!("{core:?}")
    };
    assert!(changes(&leader, fenced(2, 3, Some(4), 4)));
    assert!(changes(&repairing, end(2, 2, pos(2, 1))));
    let prevote = |round, last| Body::PreVote { round, last };
    let (f, l, p, r) = (0, 1, 2, 3);
    let cases = [
        (
            "the term past its bound",
            f,
            append(MAX_TERM + 1, pos(2, 1), vec![]),
        ),
        (
            "an index past its bound",
            f,
            append(2, pos(MAX_INDEX + 1, 1), vec![]),
        ),
        (
            "prevote_position",
            f,
            message(1, 3, 1, prevote(2, pos(0, 1))),
        ),
        ("prevote_round", f, message(1, 3, 1, prevote(5, pos(2, 1)))),
        (
            "prevote_last_term",
            f,
            message(1, 3, 1, prevote(2, pos(2, 3))),
        ),
        (
            "granted_round",
            p,
            message(
                1,
                2,
                2,
                Body::PreVoteReply {
                    round: 2,
                    granted: true,
                },
            ),
        ),
        (
            "vote_position",
            f,
            message(1, 3, 2, Body::Vote { last: pos(5, 0) }),
        ),
        (
            "vote_last_term",
            f,
            message(1, 3, 2, Body::Vote { last: pos(2, 3) }),
        ),
        (
            "append_count",
            f,
            append(
                2,
                pos(2, 1),
                vec![wire(3, 2, 0), wire(4, 2, 0), wire(5, 2, 0)],
            ),
        ),
        (
            "append_bytes",
            f,
            append(2, pos(2, 1), vec![wire(3, 2, 600), wire(4, 2, 600)]),
        ),
        (
            "append_follows",
            f,
            append(2, pos(2, 1), vec![wire(4, 2, 0)]),
        ),
        (
            "append_entry_terms",
            f,
            append(2, pos(2, 1), vec![wire(3, 3, 0)]),
        ),
        (
            "append_rising",
            f,
            append(2, pos(2, 1), vec![wire(3, 2, 0), wire(4, 1, 0)]),
        ),
        ("append_position", f, append(2, pos(2, 0), vec![])),
        ("append_prev_term", f, append(2, pos(2, 3), vec![])),
        ("reply_term", l, reply(1, 3, Some(4), 4)),
        ("success_reaches", l, reply(3, 3, Some(2), 3)),
        ("success_hint", l, reply(2, 3, Some(4), 3)),
        ("refusal_hint", l, reply(2, 3, None, 3)),
        ("too_large_term", l, too_large(1, 4, 2048)),
        ("too_large_index", l, too_large(2, 3, 2048)),
        ("too_large_size", l, too_large(2, 4, 1024)),
        (
            "fenced_term",
            l,
            message(
                3,
                1,
                1,
                Body::Fenced {
                    echo: echo(3),
                    found: None,
                },
            ),
        ),
        ("fenced_reaches", l, fenced(3, 3, Some(2), 3)),
        ("fenced_hint", l, fenced(2, 3, Some(4), 3)),
        ("fenced_refusal", l, fenced(2, 3, None, 3)),
        ("end_position", r, end(2, 2, pos(0, 1))),
        ("end_within", r, end(2, 2, pos(3, 1))),
        ("end_term", r, end(2, 2, pos(2, 3))),
        ("an end past its bound", r, end(2, MAX_INDEX + 1, pos(2, 1))),
    ];
    let receivers = [follower, leader, precandidate, repairing];
    for (relation, to, m) in cases {
        let mut core = receivers[to].clone();
        let before = format!("{core:?}");
        let out = core.receive(m);
        assert!(out.is_empty(), "{relation}: {out:?}");
        assert_eq!(format!("{core:?}"), before, "{relation}");
    }
}

/// The terms whose leaders the simulator has seen.
fn led_terms(w: &World) -> Vec<u64> {
    w.oracle.leaders.keys().copied().collect()
}

/// Issue #1188, 1: the steady phase opens with an election run under its
/// rule, whatever the faults left (seed 1's settings, five members). The
/// review's schedule: a member still believes it leads term 1 while
/// another leads term 2; the phase stopped only the first leader it found
/// and took the other at once, with no election. And a campaign under way
/// when the phase opens, its votes asked on the faults' network, which
/// wins in the phase: it was taken as the phase's election.
#[test]
fn the_steady_phase_opens_with_an_election_under_its_rule() {
    let mut w = World::scripted_seed(1, 5, None);
    w.win(0, &[1, 2]).unwrap();
    // Nothing of member 0's reaches anyone again before the phase.
    w.take(|_, from, _| from == 0);
    w.win(2, &[3, 4]).unwrap();
    let led = |w: &World, i| (w.core_of(i).role(), w.core_of(i).term());
    assert_eq!(led(&w, 0), (Role::Leader, 1));
    assert_eq!(led(&w, 2), (Role::Leader, 2));
    w.steady().unwrap();
    let terms = led_terms(&w);
    assert!(terms.iter().any(|t| *t > 2), "leaders of terms {terms:?}");

    let mut w = World::scripted_seed(1, 5, None);
    for _ in 0..4 * w.timing.0 {
        if w.core_of(0).role() == Role::PreCandidate {
            break;
        }
        w.tick_member(0, 1).unwrap();
    }
    w.pass(|m, f, t| {
        matches!(m.body, Body::PreVote { .. } | Body::PreVoteReply { .. }) && (f == 0 || t == 0)
    })
    .unwrap();
    assert_eq!(led(&w, 0), (Role::Candidate, 1));
    let asked = w
        .flight
        .iter()
        .filter(|f| matches!(f.2.body, Body::Vote { .. }));
    assert_eq!(asked.count(), 4);
    w.steady().unwrap();
    let terms = led_terms(&w);
    assert!(terms.iter().any(|t| *t > 1), "leaders of terms {terms:?}");
}

/// Issue #1188, 2 (the review's schedule, seed 22's settings: a timeout of
/// 10, so a delay of 4 in the opening election): a vote asked just before
/// the steady phase opens, delayed as the faults' network may delay it,
/// comes back granted after its candidate's timer ran out in the phase.
/// That breaks no rule: the opening election's timing check judges only
/// the vote requests sent under its delay, and every check holds.
#[test]
fn a_vote_asked_before_the_opening_election_is_not_held_to_its_timing() {
    let mut w = World::scripted_seed(22, 3, None);
    let election = w.timing.0;
    assert_eq!((election, w.electing_delay()), (10, 4));
    let ballot = |m: &Message| {
        matches!(
            m.body,
            Body::PreVote { .. }
                | Body::Vote { .. }
                | Body::PreVoteReply { .. }
                | Body::VoteReply { .. }
        )
    };
    // Member 0's pre-vote is granted by member 1, and it stands.
    for _ in 0..4 * election {
        if w.core_of(0).role() == Role::PreCandidate {
            break;
        }
        w.tick_member(0, 1).unwrap();
    }
    w.pass(|m, f, t| {
        matches!(m.body, Body::PreVote { .. } | Body::PreVoteReply { .. })
            && ((f == 0 && t == 1) || (f == 1 && t == 0))
    })
    .unwrap();
    assert_eq!(w.core_of(0).role(), Role::Candidate);
    // Only its vote request to member 1 is left on the network.
    w.take(|m, f, t| ballot(m) && !(f == 0 && t == 1));
    assert_eq!(w.flight.iter().filter(|f| ballot(&f.2)).count(), 1);
    // Its timer runs out after the shortest timeout, the others' later.
    let set = |w: &mut World, i: usize, timeout| {
        let core = &mut w.nodes[i].member.as_mut().unwrap().core;
        core.elapsed = 0;
        core.timeout = timeout;
    };
    set(&mut w, 0, election);
    set(&mut w, 1, 2 * election - 1);
    set(&mut w, 2, 2 * election - 1);
    // The request takes 6 ticks, as the faults' network may delay it, and
    // the grant the opening election's 4: it arrives on the tick member 0's
    // timer runs out, after it.
    let due = w.now + election - w.electing_delay();
    for f in w.flight.iter_mut() {
        if matches!(f.2.body, Body::Vote { .. }) {
            f.0 = due;
        }
    }
    w.steady().unwrap();
}

/// The core of member `me` of five, with an election timeout of 4.
fn core_of_five(me: u8, plant: Option<Plant>) -> Core {
    let cfg = Config {
        pin_timeouts: None,
        me: id(me),
        members: (1..=5).map(id).collect(),
        election: 4,
        heartbeat: 1,
        batch: 2,
        batch_bytes: 1 << 10,
        max_entry: 1 << 10,
        seed: 5,
        plant,
    };
    let rec = Recovered {
        server: id(me),
        start_count: 1,
        term: 0,
        vote: None,
        base: Pos::default(),
        terms: Vec::new(),
        committed: 0,
        published: 0,
        largest: None,
        repair: None,
        unreadable: false,
    };
    Core::new(cfg, &rec).unwrap()
}

/// Issue #1188, 3, and the review of #1222, 3: section 7.1's timing rule
/// at its boundary, five members, an election timeout of 4 and one tick a
/// leg (an ask goes out on a tick, or when the member stands, and its
/// answer is processed after the second tick from then). A candidate leads
/// only on votes from a quorum processed before the tick on which its
/// timeout falls due: on that tick it turns to a new pre-vote, and votes
/// after it are lost. A pre-vote's attempt ends on that tick: the member
/// asks again for the same round, having forgotten the grants it had, and
/// grants processed after the tick count toward the new attempt. So a
/// quorum's grants all before the tick, or all after it, make it stand,
/// and a quorum split across the tick does not. One round trip, two ticks,
/// fits in a timeout of 4. The pre-vote's and the vote's together, four
/// ticks, fit only because standing restarts the timer: without that
/// (planted), the votes are processed after the tick the one timeout falls
/// due.
#[test]
fn answers_on_either_side_of_the_tick_the_timeout_falls_due() {
    let me = 1;
    // A pre-candidate that asked on the tick its timer fell due, its next
    // timeout 4.
    let asking = |plant| {
        let mut c = core_of_five(me, plant);
        for _ in 0..100 {
            if c.role() == Role::PreCandidate {
                break;
            }
            c.tick();
        }
        assert_eq!(c.role(), Role::PreCandidate);
        c.timeout = 4;
        c
    };
    let ticks = |c: &mut Core, n| {
        for _ in 0..n {
            c.tick();
        }
    };
    let answer = |c: &Core, from: u8, body| Message {
        from: id(from),
        to: id(me),
        term: c.term(),
        start: 1,
        body,
    };
    let grant = |c: &Core, from| {
        let round = c.term() + 1;
        answer(
            c,
            from,
            Body::PreVoteReply {
                round,
                granted: true,
            },
        )
    };
    let vote = |c: &Core, from| answer(c, from, Body::VoteReply { granted: true });
    // The pre-vote: a quorum's grants (two and its own) after the third
    // tick, and it stands.
    let mut c = asking(None);
    ticks(&mut c, 3);
    c.receive(grant(&c, 2));
    c.receive(grant(&c, 3));
    assert_eq!(c.role(), Role::Candidate);
    // One after the third tick and one after the fourth: the fourth asked
    // again and forgot the first, and one grant is no quorum.
    let mut c = asking(None);
    ticks(&mut c, 3);
    c.receive(grant(&c, 2));
    ticks(&mut c, 1);
    c.receive(grant(&c, 3));
    assert_eq!(c.role(), Role::PreCandidate);
    // Both after the fourth: they count toward the attempt that tick
    // began, which asks for the same round, and it stands.
    let mut c = asking(None);
    ticks(&mut c, 4);
    c.receive(grant(&c, 2));
    c.receive(grant(&c, 3));
    assert_eq!(c.role(), Role::Candidate);
    // The vote, on a timeout of 4 from standing, after the pre-vote's round
    // trip of two ticks.
    let standing = |plant| {
        let mut c = asking(plant);
        ticks(&mut c, 2);
        c.receive(grant(&c, 2));
        c.receive(grant(&c, 3));
        assert_eq!(c.role(), Role::Candidate);
        if plant.is_none() {
            c.timeout = 4;
        }
        c
    };
    let voted = |mut c: Core, n| {
        ticks(&mut c, n);
        c.receive(vote(&c, 2));
        c.receive(vote(&c, 3));
        c.role()
    };
    // Votes after the third tick: it leads; after the fourth, it has turned
    // to a new pre-vote and they are lost.
    assert_eq!(voted(standing(None), 3), Role::Leader);
    assert_eq!(voted(standing(None), 4), Role::PreCandidate);
    // Both round trips at one tick a leg, the votes two ticks after it
    // stood: within the vote's own timeout, it leads. Planted, the timer
    // not restarted, they come after the fourth tick of the pre-vote's.
    assert_eq!(voted(standing(None), 2), Role::Leader);
    let planted = Some(Plant::StandWithoutRestart);
    assert_eq!(voted(standing(planted), 2), Role::PreCandidate);
}

/// Member `c` of `w` asks for a pre-vote, and its asks to `voters` are
/// granted, the grants left on the network; its other asks are lost.
fn grants_in_flight(w: &mut World, c: usize, voters: &[usize]) {
    for _ in 0..4 * w.timing.0 {
        if w.core_of(c).role() == Role::PreCandidate {
            break;
        }
        w.tick_member(c, 1).unwrap();
    }
    assert_eq!(w.core_of(c).role(), Role::PreCandidate);
    w.pass(|m, f, t| matches!(m.body, Body::PreVote { .. }) && f == c && voters.contains(&t))
        .unwrap();
    w.take(|m, f, _| matches!(m.body, Body::PreVote { .. }) && f == c);
    let granted = |m: &Message| matches!(m.body, Body::PreVoteReply { granted: true, .. });
    let n = w.flight.iter().filter(|f| granted(&f.2)).count();
    assert_eq!(n, voters.len());
}

/// Review of #1222, finding 1 (seed 1's settings, five members): a member
/// that asked for a pre-vote before the steady phase opened, its grants
/// still on the network, stands on them in the phase and wins: its
/// pre-vote did not run under the opening election's delay, so that win
/// does not end the opening election, which goes on. Two schedules: the
/// grants due when the phase opens; and due after the member asked again
/// in the phase, for the same round, so that they count for the new ask.
#[test]
fn a_pre_vote_asked_before_the_phase_does_not_end_its_election() {
    for again in [false, true] {
        let mut w = World::scripted_seed(1, 5, None);
        grants_in_flight(&mut w, 0, &[1, 2]);
        assert_eq!(w.core_of(0).term(), 0);
        let due = if again {
            // Its timer runs out on the phase's second tick; the grants
            // come on the third.
            let core = &mut w.nodes[0].member.as_mut().unwrap().core;
            core.elapsed = core.timeout - 2;
            w.now + 3
        } else {
            w.now
        };
        for f in w.flight.iter_mut() {
            f.0 = due;
        }
        w.steady().unwrap();
        let terms = led_terms(&w);
        assert!(
            terms.iter().any(|t| *t > 1),
            "again {again}: leaders of terms {terms:?}"
        );
    }
}

/// Review of #1222, finding 2 (seed 4's settings: five members, a timeout
/// of 10, a delay of 4 in the opening election). Two campaigns in term 2
/// under the opening election's delay: member 1 asks on the phase's first
/// tick, stands on the ninth and wins on the seventeenth, which ends the
/// opening election; member 0 asks on the third tick and stands on the
/// eleventh. Member 4, whose log is newer than member 1's, refuses member
/// 1 and grants member 0, the grant due on the nineteenth tick, after the
/// opening election ended. Planted, member 0's timer is not restarted
/// when it stands: it runs out on the thirteenth tick, with that grant on
/// its way, which the election check must catch though the opening
/// election has ended. Without the plant every check holds.
#[test]
fn a_vote_asked_in_the_opening_election_is_judged_after_it_ends() {
    let run = |plant| {
        let mut w = World::scripted_seed(4, 5, plant);
        let election = w.timing.0;
        assert_eq!((election, w.electing_delay()), (10, 4));
        // Member 0 leads term 1 with the votes of 1, 2 and 3; its `empty`
        // entry reaches member 4 alone, and it steps down.
        w.win(0, &[1, 2, 3]).unwrap();
        w.exchange(0, &[4]).unwrap();
        w.take(|_, f, _| f == 0);
        w.tick_member(0, election).unwrap();
        w.take(|_, f, _| f == 0);
        assert_eq!(w.core_of(0).role(), Role::Follower);
        assert!(w.flight.is_empty());
        let (a, b) = (w.core_of(0).last(), w.core_of(1).last());
        assert!(a > b && w.core_of(4).last() == a, "{a:?} {b:?}");
        // Timers: member 1 runs out on the first tick and draws 19, member
        // 0 on the third and draws 10; the others later.
        let drawing = |n: u64| (0..).find(|r| mix(*r) % election == n).unwrap();
        let set = |w: &mut World, i: usize, elapsed: u64, timeout: u64, rng: Option<u64>| {
            let core = &mut w.nodes[i].member.as_mut().unwrap().core;
            core.elapsed = elapsed;
            core.timeout = timeout;
            if let Some(r) = rng {
                core.rng = r;
            }
        };
        set(&mut w, 1, election - 1, election, Some(drawing(9)));
        set(&mut w, 0, election - 3, election, Some(drawing(0)));
        for i in 2..5 {
            set(&mut w, i, 0, 2 * election - 1, None);
        }
        w.steady()
    };
    let failure = run(Some(Plant::StandWithoutRestart)).unwrap_err();
    eprintln!("planted: {failure}");
    assert_eq!(failure.check, Check::Election, "{failure}");
    run(None).unwrap();
}

/// A change of one leaf at `k`, for the fixed schedules.
fn put(k: &[u8]) -> Payload {
    Payload::Change(Change {
        edits: vec![Edit::leaf(vec![k.to_vec()], b"v".to_vec())],
        ..Change::default()
    })
}

/// Of three members, B acknowledges entry 3 and A commits it with B, C not
/// having it; B's power fails right after its acknowledgement, and the
/// fault drawn at its start is shape `shape` of [`injure`]: 2, its newest
/// copy of `state` (the marker's advance over entry 3) damaged and entry
/// 3's batch emptied, so that it lost what it acknowledged; 4, a place
/// right after entry 3's batch that cannot be read, which loses nothing.
/// Returns the world with B down and A up, B's place that fails reads
/// set.
fn acknowledged_then_lost(plant: Option<Plant>, shape: u64) -> Result<World, Failure> {
    let (a, b, c) = (0, 1, 2);
    let mut w = World::scripted(3, plant);
    w.win(a, &[b, c])?;
    w.exchange(a, &[b, c])?;
    let added = FileEvent::Added {
        name: b"f".to_vec(),
        flags: 0,
        page0: vec![7; 16],
    };
    w.write(a, Payload::File(added))?;
    w.exchange(a, &[b, c])?;
    // A heartbeat gives both A's committed position.
    w.tick_member(a, w.timing.1)?;
    w.exchange(a, &[b, c])?;
    // Entry 3 reaches B only.
    w.write(a, put(b"k"))?;
    w.take(|m, f, t| f == a && t == c && matches!(m.body, Body::Append { .. }));
    w.pass(|m, f, t| f == a && t == b && matches!(m.body, Body::Append { .. }))?;
    // B's power fails right after it acknowledged; A counts the
    // acknowledgement and commits entry 3.
    w.nodes[b].sim.crash(Fates::KeepAll);
    w.nodes[b].member = None;
    w.nodes[b].down_until = u64::MAX;
    w.pass(|_, f, t| f == b && t == a)?;
    assert_eq!(w.core_of(a).committed(), 3);
    assert_eq!(w.oracle.max(), 3);
    // What B's next start finds.
    w.nodes[b].sim.restart();
    let injured = injure(&w.nodes[b].sim, shape, 2, 0);
    match shape {
        2 => assert!(
            matches!(injured, Some((Some(false), Some(2), None))),
            "{injured:?}"
        ),
        _ => {
            let Some((None, None, Some(place))) = injured else {
                panic!("{injured:?}");
            };
            w.nodes[b].bad = Some(place);
        }
    }
    Ok(w)
}

/// The fence's purpose (section 7.5): B, having lost entry 3 that it
/// acknowledged and A committed, starts again while A is down. Without the
/// fence B and C, neither holding entry 3, elect one of them (the
/// completeness check: B is elected with C's vote). With it, no leader is
/// elected without A; A, back, leads with C and commits, so one fenced
/// member of three costs nothing; and B recovers from A: it asks A for its
/// required end, records it before it stores anything, stores A's log
/// without acknowledging it, and leaves repair holding entry 3, both copies
/// of its `state` cleared, after which its first acknowledgement ends A's
/// report. Every check holds throughout.
#[test]
fn a_member_that_lost_an_acknowledged_entry_helps_elect_no_leader_without_it() {
    let (a, b) = (0, 1);
    let start = |plant| -> Result<World, Failure> {
        let mut w = acknowledged_then_lost(plant, 2)?;
        w.nodes[a].member = None;
        w.nodes[a].down_until = u64::MAX;
        w.take(|_, f, t| f == a || t == a);
        w.open(b)?;
        Ok(w)
    };
    let mut planted = start(Some(Plant::Unfenced)).unwrap();
    let election = planted.timing.0;
    let failure = planted
        .run_until(20 * election, |w| w.leading().is_some())
        .expect_err("without the fence, a leader is elected without entry 3");
    eprintln!("{failure}");
    assert_eq!(failure.check, Check::Completeness, "{failure}");

    let mut w = start(None).unwrap();
    assert!(w.core_of(b).repair().is_some());
    assert!(!w
        .run_until(20 * election, |w| w.leading().is_some())
        .unwrap());
    // A starts again, leads with C, and commits.
    w.nodes[a].down_until = 0;
    let serving = |w: &World| w.leading().is_some_and(|l| w.core_of(l).serving());
    assert!(w.run_until(20 * election, serving).unwrap());
    assert_eq!(w.leading(), Some(a));
    assert!(w.nodes[a]
        .member
        .as_mut()
        .unwrap()
        .propose(2, put(b"after")));
    w.drain(a).unwrap();
    let target = w.core_of(a).last().index;
    let committed = |w: &World| w.core_of(a).committed() >= target;
    assert!(w.run_until(20 * election, committed).unwrap());
    // B recovers from A and leaves repair; A's report of it ends.
    let left = |w: &World| {
        w.core_of(b).repair().is_none()
            && w.core_of(a).fenced().is_empty()
            && w.core_of(b).committed() >= target
    };
    assert!(w.run_until(20 * election, left).unwrap());
    assert!(w.cov.ends_recorded >= 1 && w.cov.left >= 1, "{:?}", w.cov);
    assert_eq!(w.end_in_both(b), None);
    assert!(w
        .state_copies(b)
        .iter()
        .all(|c| c.is_some_and(|v| v.repair.is_none())));
    w.check_entry(b, 3, Check::Completeness, "held again")
        .unwrap();
    w.check_entry(b, target, Check::Completeness, "held")
        .unwrap();
}

/// An event of the last step of [`across_two_leaders`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Late {
    /// B's first append of term 3 reaches M.
    Append,
    /// M's request for its required end reaches B.
    Request,
    /// B's answer reaches M.
    Answer,
    /// A's answer of term 1, held back, reaches M.
    Held,
    /// M starts again.
    Restart,
}

/// The orders of the last step of [`across_two_leaders`]: the five events
/// in every order in which B's append comes before M's request, and that
/// before B's answer (20), each with A's held answer given before or after
/// A's writes (40).
fn late_orders() -> Vec<([Late; 5], bool)> {
    use Late::*;
    let all = [Append, Request, Answer, Held, Restart];
    let mut orders = Vec::new();
    let mut order = [Append; 5];
    // Each way of giving the five places the five events, each once.
    for code in 0..5u32.pow(5) {
        let mut used = [false; 5];
        let mut ok = true;
        for (k, slot) in order.iter_mut().enumerate() {
            let e = (code / 5u32.pow(k as u32) % 5) as usize;
            if used[e] {
                ok = false;
                break;
            }
            used[e] = true;
            *slot = all[e];
        }
        let at = |e: Late| order.iter().position(|x| *x == e);
        if ok && at(Append) < at(Request) && at(Request) < at(Answer) {
            for before in [true, false] {
                orders.push((order, before));
            }
        }
    }
    orders
}

/// A member in repair across two leaders on different branches (the first
/// review of #1821; five members A, B, C, D and M, appends of two entries,
/// a timeout of 40 and a heartbeat of 1, every message delivered by hand):
///
/// 1. A leads term 1, its `empty` entry (1) everywhere and committed.
/// 2. M starts again with a place after its marker that cannot be read: it
///    is in repair, its required end not yet known.
/// 3. A writes entries 2 to 6, which reach no one else.
/// 4. M asks twice; A answers both. M takes one (end 6); the other is held
///    back, given before A's writes (its end 1) or after them (6).
/// 5. A stores 2 to 5 at M: M's log through 5 is A's, by the hash chain.
/// 6. B leads term 2 alone (its `empty` at 2), starts again, and leads term
///    3 with C and D (its `empty` at 3); M refuses B's vote and so takes
///    term 3.
/// 7. The five events of `order`, then everything flows until M leaves.
///
/// B's first append of term 3 is refused at M (its entry 2 is A's), so what
/// M checked against A is still there when B's answer lowers its end to 3:
/// only the rule that a higher term discards it keeps M from leaving with
/// A's entry 3. M must leave holding B's log through 3; each planted rule of
/// leaving repair this reaches breaks a check of the simulator's.
fn across_two_leaders(plant: Option<Plant>, order: [Late; 5], before: bool) -> Outcome<World> {
    let (a, b, c, d, m) = (0, 1, 2, 3, 4);
    let mut w = World::scripted_with(5, plant, 2, (40, 1));
    let election = w.timing.0;
    let is_append = |x: &Message| matches!(x.body, Body::Append { .. });
    // 1.
    w.win(a, &[b, c, d, m])?;
    w.exchange(a, &[b, c, d, m])?;
    w.tick_member(a, 1)?;
    w.exchange(a, &[b, c, d, m])?;
    assert_eq!(w.core_of(a).committed(), 1);
    // 2.
    w.nodes[m].member = None;
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.nodes[m].sim.restart();
    let Some((None, None, Some(place))) = injure(&w.nodes[m].sim, 4, 0, 0) else {
        panic!("no place after M's marker");
    };
    w.nodes[m].bad = Some(place);
    w.take(|_, f, t| f == m || t == m);
    w.open(m)?;
    assert_eq!(w.core_of(m).repair(), Some(Repair { required_end: None }));
    // A's appends reach M alone from here.
    let writes = |w: &mut World| -> Outcome {
        for _ in 0..5 {
            w.write(a, Payload::Empty)?;
            w.take(|_, f, _| f == a);
        }
        Ok(())
    };
    // M asks: A's heartbeat reaches it, its request reaches A, and A's
    // answer is out.
    let ask = |w: &mut World| -> Outcome<Message> {
        w.tick_member(a, 1)?;
        w.take(|x, f, t| f == a && t != m && is_append(x));
        w.one(|x, f, t| f == a && t == m && is_append(x))?;
        w.pass(|_, f, t| f == m && t == a)?;
        let answers = w.take(|x, f, t| f == a && t == m && matches!(x.body, Body::EndReply { .. }));
        assert_eq!(answers.len(), 1);
        Ok(answers.into_iter().next().unwrap())
    };
    // 3 and 4.
    let held = if before {
        let held = ask(&mut w)?;
        writes(&mut w)?;
        let taken = ask(&mut w)?;
        w.flight.push((w.now, 0, taken));
        held
    } else {
        writes(&mut w)?;
        let taken = ask(&mut w)?;
        let held = ask(&mut w)?;
        w.flight.push((w.now, 0, taken));
        held
    };
    w.one(|x, _, t| t == m && matches!(x.body, Body::EndReply { .. }))?;
    assert_eq!(w.core_of(m).repair().unwrap().required_end, Some(6));
    // 5. Entry 6 stays with A.
    w.tick_member(a, 1)?;
    w.take(|x, f, t| f == a && t != m && is_append(x));
    let through_5 = |x: &Message| match &x.body {
        Body::Append { entries, .. } => entries.iter().all(|e| e.index <= 5),
        _ => false,
    };
    w.pass(|x, f, t| (f == a && t == m && through_5(x)) || (f == m && t == a))?;
    w.take(|_, f, _| f == a);
    assert_eq!(w.core_of(m).durable().index, 5);
    assert_eq!(w.core_of(m).chain, Some((1, 5)));
    // 6.
    w.win(b, &[c, d])?;
    w.take(|_, f, _| f == b);
    w.restart(b)?;
    w.win(b, &[c, d, m])?;
    assert_eq!(w.core_of(m).term(), 3);
    w.exchange(b, &[c, d])?;
    assert_eq!(w.core_of(b).committed(), 3);
    // 7.
    for event in order {
        match event {
            Late::Append => {
                assert!(w.one(|x, f, t| f == b && t == m && is_append(x))?);
            }
            Late::Request => {
                assert!(w.one(|x, f, t| f == m && t == b && matches!(x.body, Body::End { .. }))?);
                w.drain(b)?;
            }
            Late::Answer => {
                let answer =
                    |x: &Message, f, t| f == b && t == m && matches!(x.body, Body::EndReply { .. });
                assert!(w.one(answer)?);
            }
            Late::Held => {
                w.flight.push((w.now, 0, held.clone()));
                assert!(
                    w.one(|x, f, t| f == a && t == m && matches!(x.body, Body::EndReply { .. }))?
                );
            }
            Late::Restart => w.restart(m)?,
        }
    }
    let left = |w: &World| {
        w.nodes[m]
            .member
            .as_ref()
            .is_some_and(|x| x.core.repair().is_none() && x.store.repair_record().is_none())
    };
    if !w.run_until(40 * election, left)? {
        return Err(w.fail(
            Check::Settle,
            "M did not leave repair across the two leaders",
        ));
    }
    Ok(w)
}

/// A member in repair whose log ends at a place it could not read (the
/// second review of #1821, finding 1): of three, A leads with B and M, entry
/// 1 committed everywhere; M starts again with a place right after entry 1
/// that cannot be read (in repair, its end not yet known); A's heartbeat
/// gets it to ask, and A's answer gives the end 1 and the entry 1, which M
/// holds: what M compared shows its log is A's through its end, but the log
/// still takes no append. With `same_term`, A's next heartbeat checks M's
/// last readable entry, M cuts the place away, and that cut and its flush
/// finish the repair without another answer. Otherwise A stops right after
/// the comparison and M, out of repair, would be elected with B's vote and
/// fail its own `empty` entry, leaving B alone; in repair it stands for
/// nothing, so nobody is elected until A returns, and M leaves under A's
/// next term. Planted (`LeaveUnreadable`), M leaves at the comparison, wins
/// and its store refuses the `empty` entry.
fn unreadable_end_left_behind(plant: Option<Plant>, same_term: bool) -> Outcome<World> {
    let (a, b, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, plant, 8, (40, 1));
    let election = w.timing.0;
    let is_append = |x: &Message| matches!(x.body, Body::Append { .. });
    w.win(a, &[b, m])?;
    w.exchange(a, &[b, m])?;
    w.tick_member(a, 1)?;
    w.exchange(a, &[b, m])?;
    assert_eq!(w.core_of(a).committed(), 1);
    w.nodes[m].member = None;
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.nodes[m].sim.restart();
    let Some((None, None, Some(place))) = injure(&w.nodes[m].sim, 4, 0, 0) else {
        panic!("no place after M's marker");
    };
    w.nodes[m].bad = Some(place);
    w.take(|_, f, t| f == m || t == m);
    w.open(m)?;
    assert!(w.core_of(m).unreadable);
    // A's heartbeat: M asks; A's answer, the end 1 and its entry 1.
    w.tick_member(a, 1)?;
    w.take(|x, f, t| f == a && t != m && is_append(x));
    assert!(w.one(|x, f, t| f == a && t == m && is_append(x))?);
    w.pass(|_, f, t| f == m && t == a)?;
    assert!(w.one(|x, f, t| f == a && t == m && matches!(x.body, Body::EndReply { .. }))?);
    let compared = w.cov.compared;
    assert_eq!(compared, 1, "{:?}", w.cov);
    let in_repair = |w: &World| w.core_of(m).repair().is_some();
    if same_term {
        if !in_repair(&w) {
            return Err(w.fail(
                Check::FenceLeave,
                "M left repair with a log that takes no append",
            ));
        }
        // A's next heartbeat checks M's last readable entry: the cut, its
        // flush, and M leaves, asking nothing more.
        w.tick_member(a, 1)?;
        w.take(|x, f, t| f == a && t != m && is_append(x));
        let answers = w.cov.end_answers;
        w.pass(|x, f, t| (f == a && t == m && is_append(x)) || (f == m && t == a))?;
        assert!(!w.core_of(m).unreadable);
        assert!(!in_repair(&w), "M is still in repair after the cut");
        assert_eq!(w.cov.end_answers, answers, "M asked again");
        return Ok(w);
    }
    // A stops before its next append; M stands if it may, with B's vote.
    w.nodes[a].member = None;
    w.nodes[a].down_until = u64::MAX;
    w.take(|_, f, t| f == a || t == a);
    w.tick_member(b, election)?;
    for _ in 0..4 * election {
        if w.core_of(m).role() != Role::Follower {
            break;
        }
        w.tick_member(m, 1)?;
    }
    let ballot = |x: &Message| {
        matches!(
            x.body,
            Body::PreVote { .. }
                | Body::Vote { .. }
                | Body::PreVoteReply { .. }
                | Body::VoteReply { .. }
        )
    };
    w.pass(|x, f, t| ballot(x) && (f == m || t == m))?;
    w.drain(m)?;
    assert_ne!(w.core_of(m).role(), Role::Leader);
    // A returns and leads again; M recovers under its next term.
    w.nodes[a].down_until = 0;
    let left = |w: &World| {
        w.nodes[m]
            .member
            .as_ref()
            .is_some_and(|x| x.core.repair().is_none() && x.store.repair_record().is_none())
    };
    if !w.run_until(40 * election, left)? {
        return Err(w.fail(Check::Settle, "M did not leave repair once A returned"));
    }
    Ok(w)
}

#[test]
fn a_member_whose_log_ends_unreadable_leaves_only_once_its_leader_cut_it() {
    for same_term in [true, false] {
        unreadable_end_left_behind(None, same_term)
            .unwrap_or_else(|e| panic!("same term {same_term}: {e}"));
    }
}

/// An answer to a request of an earlier start (section 7.5): of three, A
/// leads with B and M, entry 1 committed; M starts again with a place after
/// entry 1 that cannot be read and asks A, whose answer is held back; M
/// starts again, hears A's heartbeat in its new start, and asks again; then
/// the held answer arrives. It names the earlier start and must change
/// nothing; M leaves on the answer of its new start. Planted
/// (`EndOfEarlierStart`), M takes it, which the end check sees.
fn answer_of_earlier_start(plant: Option<Plant>) -> Outcome<World> {
    let (a, b, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, plant, 8, (40, 1));
    let election = w.timing.0;
    let is_append = |x: &Message| matches!(x.body, Body::Append { .. });
    let is_answer = |x: &Message| matches!(x.body, Body::EndReply { .. });
    w.win(a, &[b, m])?;
    w.exchange(a, &[b, m])?;
    w.tick_member(a, 1)?;
    w.exchange(a, &[b, m])?;
    w.nodes[m].member = None;
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.nodes[m].sim.restart();
    let Some((None, None, Some(place))) = injure(&w.nodes[m].sim, 4, 0, 0) else {
        panic!("no place after M's marker");
    };
    w.nodes[m].bad = Some(place);
    w.take(|_, f, t| f == m || t == m);
    w.open(m)?;
    // M asks; A's answer is held.
    let ask = |w: &mut World| -> Outcome {
        w.tick_member(a, 1)?;
        w.take(|x, f, t| f == a && t != m && is_append(x));
        assert!(w.one(|x, f, t| f == a && t == m && is_append(x))?);
        w.pass(|_, f, t| f == m && t == a)
    };
    ask(&mut w)?;
    let held = w.take(|x, f, t| f == a && t == m && is_answer(x));
    assert_eq!(held.len(), 1);
    // M starts again, hears A and asks again; the held answer arrives.
    w.restart(m)?;
    ask(&mut w)?;
    let fresh = w.take(|x, f, t| f == a && t == m && is_answer(x));
    w.flight.push((w.now, 0, held.into_iter().next().unwrap()));
    assert!(w.one(|x, f, t| f == a && t == m && is_answer(x))?);
    assert_eq!(w.core_of(m).repair(), Some(Repair { required_end: None }));
    for x in fresh {
        w.flight.push((w.now, 0, x));
    }
    let left = |w: &World| {
        w.nodes[m]
            .member
            .as_ref()
            .is_some_and(|x| x.core.repair().is_none() && x.store.repair_record().is_none())
    };
    if !w.run_until(40 * election, left)? {
        return Err(w.fail(
            Check::Settle,
            "M did not leave repair on its new start's answer",
        ));
    }
    Ok(w)
}

#[test]
fn an_answer_of_an_earlier_start_changes_nothing() {
    answer_of_earlier_start(None).unwrap_or_else(|e| panic!("{e}"));
}

/// A member in repair caught up behind an idle leader (the second review of
/// #1821, finding 2): of three, A leads with B and M, entry 1 committed; M
/// starts again with a place after entry 1 that cannot be read; A writes
/// entry 2 (a file) and M, asking, records the end 2, which it does not hold
/// yet; A writes 3 to 10, large enough to fill M's first segment, and B
/// commits them; A sends M 2 to 10 in one append, and M loses power after
/// its flush, before it clears its record. It opens again with the end 2,
/// its log durable through 10 and nothing checked in memory; A's heartbeat
/// gets it to ask, at 2, and A's answer is held while M checkpoints twice,
/// retiring entry 2. That answer then names an entry M no longer holds: it
/// must not count as the term's answer, or the idle leader, which sends M
/// no new entry, leaves M in repair for good. M asks again at the next
/// heartbeat, at its log's base, compares, and leaves. Planted
/// (`UncomparedAnswerCounts`), M stays in repair.
fn answer_past_own_checkpoint(plant: Option<Plant>) -> Outcome<World> {
    let (a, b, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, plant, 16, (40, 1));
    let election = w.timing.0;
    let is_append = |x: &Message| matches!(x.body, Body::Append { .. });
    let is_answer = |x: &Message| matches!(x.body, Body::EndReply { .. });
    w.win(a, &[b, m])?;
    w.exchange(a, &[b, m])?;
    w.tick_member(a, 1)?;
    w.exchange(a, &[b, m])?;
    w.nodes[m].member = None;
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.nodes[m].sim.restart();
    let Some((None, None, Some(place))) = injure(&w.nodes[m].sim, 4, 0, 0) else {
        panic!("no place after M's marker");
    };
    w.nodes[m].bad = Some(place);
    w.take(|_, f, t| f == m || t == m);
    w.open(m)?;
    // Entry 2 at A and B; M asks and records the end 2.
    let added = FileEvent::Added {
        name: b"f".to_vec(),
        flags: 0,
        page0: vec![7; 16],
    };
    w.write(a, Payload::File(added))?;
    w.take(|x, f, t| f == a && t == m && is_append(x));
    w.exchange(a, &[b])?;
    w.tick_member(a, 1)?;
    w.take(|x, f, t| f == a && t != m && is_append(x));
    assert!(w.one(|x, f, t| f == a && t == m && is_append(x))?);
    w.pass(|_, f, t| f == m && t == a)?;
    w.take(|x, f, t| f == a && t == m && is_append(x));
    assert!(w.one(|x, f, t| f == a && t == m && is_answer(x))?);
    assert_eq!(w.core_of(m).repair().unwrap().required_end, Some(2));
    // Entries 3 to 10, committed by A and B, none to M yet.
    for k in 3..=10u8 {
        let change = Change {
            edits: vec![Edit::leaf(vec![vec![k]], vec![k; 1100])],
            ..Change::default()
        };
        assert!(w.nodes[a]
            .member
            .as_mut()
            .unwrap()
            .propose(2, Payload::Change(change)));
        w.drain(a)?;
        w.take(|x, f, t| f == a && t == m && is_append(x));
        w.exchange(a, &[b])?;
    }
    assert_eq!(w.core_of(a).committed(), 10);
    // A sends M 2 to 10; M loses power after the flush, before the clearing.
    w.tick_member(a, 1)?;
    w.take(|x, f, t| f == a && t != m && is_append(x));
    loop {
        if w.core_of(m).durable().index == 10 {
            break;
        }
        let k = (0..w.flight.len()).find(|k| {
            let x = &w.flight[*k].2;
            w.who(x.from) == a && w.who(x.to) == m && is_append(x)
                || w.who(x.from) == m && w.who(x.to) == a
        });
        let Some(k) = k else {
            panic!("no message between A and M before M held entry 10");
        };
        let to = w.who(w.flight[k].2.to);
        w.deliver(k)?;
        while w.nodes[to].member.as_ref().is_some_and(|x| !x.idle()) {
            if to == m && w.core_of(m).durable().index == 10 {
                break;
            }
            w.act(to)?;
        }
    }
    let queued = &w.nodes[m].member.as_ref().unwrap().queue;
    assert!(queued.contains(&Action::Leave), "{queued:?}");
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.nodes[m].member = None;
    w.take(|_, f, t| f == m || t == m);
    w.open(m)?;
    assert_eq!(w.core_of(m).durable().index, 10);
    assert_eq!(w.core_of(m).repair().unwrap().required_end, Some(2));
    // A's heartbeat: M asks at 2; the answer is held.
    w.tick_member(a, 1)?;
    w.take(|x, f, t| f == a && t != m && is_append(x));
    assert!(w.one(|x, f, t| f == a && t == m && is_append(x))?);
    w.pass(|_, f, t| f == m && t == a)?;
    let held = w.take(|x, f, t| f == a && t == m && is_answer(x));
    assert_eq!(held.len(), 1);
    w.pass(|x, f, t| f == a && t == m && is_append(x))?;
    w.pass(|_, f, t| f == m && t == a)?;
    assert_eq!(w.core_of(m).published(), 10);
    // M checkpoints twice, retiring entry 2.
    for _ in 0..2 {
        w.checkpoint(m)?;
    }
    assert!(
        w.core_of(m).base().index > 2,
        "base {:?}",
        w.core_of(m).base()
    );
    w.flight.push((w.now, 0, held.into_iter().next().unwrap()));
    assert!(w.one(|x, f, t| f == a && t == m && is_answer(x))?);
    // The leader idle: M leaves on its next answer, or never.
    let left = |w: &World| {
        w.nodes[m]
            .member
            .as_ref()
            .is_some_and(|x| x.core.repair().is_none() && x.store.repair_record().is_none())
    };
    if !w.run_until(40 * election, left)? {
        return Err(w.fail(
            Check::Settle,
            "M, caught up behind an idle leader, did not leave repair after its own checkpoint",
        ));
    }
    Ok(w)
}

#[test]
fn a_member_caught_up_behind_an_idle_leader_leaves_after_its_own_checkpoint() {
    answer_past_own_checkpoint(None).unwrap_or_else(|e| panic!("{e}"));
}

/// [`across_two_leaders`] in each of its 40 orders, with nothing planted:
/// M leaves, holding B's log through its end, lowered to 3, and every check
/// of the simulator holds on the way.
#[test]
fn a_member_in_repair_leaves_across_two_leaders_in_every_order() {
    let (b, m) = (1, 4);
    for (order, before) in late_orders() {
        let w = across_two_leaders(None, order, before)
            .unwrap_or_else(|e| panic!("{order:?}, held before the writes {before}: {e}"));
        assert!(w.cov.ends_lowered >= 1, "{order:?} {before}: {:?}", w.cov);
        for index in 1..=3 {
            let ours = w.quiet(m, |x| x.store.entry_hash(index)).unwrap().unwrap();
            let theirs = w.quiet(b, |x| x.store.entry_hash(index)).unwrap().unwrap();
            assert_eq!(ours, theirs, "{order:?} {before}: entry {index}");
        }
    }
    assert_eq!(late_orders().len(), 40);
}

/// How many cases of its fixed schedule find `plant`, each by a check it
/// names, and the first finding.
fn scheduled_finds(plant: Plant) -> (usize, Option<Failure>) {
    let mut found = 0;
    let mut first = None;
    for k in 0..scheduled_cases(plant) {
        if let Err(e) = scheduled_case(plant, k) {
            assert!(
                is_expected(plant, &e),
                "{plant:?} must break {:?}: {e}",
                expected(plant)
            );
            found += 1;
            first.get_or_insert(e);
        }
    }
    (found, first)
}

/// With two of three in repair the cluster waits (section 7.5): B lost
/// entry 3, as above, and C's start finds an unreadable end; once A starts
/// again no leader is elected, for neither fenced member votes or stands,
/// so neither can recover, nothing more is committed, and nothing
/// committed is lost.
#[test]
fn with_two_of_three_in_repair_the_cluster_waits() {
    let (a, b, c) = (0, 1, 2);
    let mut w = acknowledged_then_lost(None, 2).unwrap();
    let election = w.timing.0;
    w.nodes[a].member = None;
    w.nodes[a].down_until = u64::MAX;
    w.take(|_, f, t| f == a || t == a);
    w.open(b).unwrap();
    assert!(w.core_of(b).repair().is_some());
    // C's next start finds an unreadable end.
    w.nodes[c].member = None;
    w.nodes[c].sim.crash(Fates::KeepAll);
    w.nodes[c].sim.restart();
    let injured = injure(&w.nodes[c].sim, 4, 0, 0);
    let Some((None, None, Some(place))) = injured else {
        panic!("{injured:?}");
    };
    w.nodes[c].bad = Some(place);
    w.open(c).unwrap();
    assert!(w.core_of(c).repair().is_some());
    let held = w.oracle.max();
    // A starts again: nothing can be elected.
    w.nodes[a].down_until = 0;
    assert!(!w
        .run_until(40 * election, |w| w.leading().is_some())
        .unwrap());
    assert!(w.majority_fenced(&w.up()));
    assert!(w.core_of(b).repair().is_some() && w.core_of(c).repair().is_some());
    assert_eq!(w.oracle.max(), held);
    w.check_entry(a, held, Check::Completeness, "kept").unwrap();
}

/// Member B's open in [`acknowledged_then_lost`]'s world, with its disk's
/// place that fails reads, if any.
fn open_member(w: &World, i: usize) -> Result<(Member, Opened), MemberError> {
    let node = &w.nodes[i];
    let fs: Arc<dyn crate::sys::Fs> = match &node.bad {
        Some(place) => {
            let flaky = crate::store::tests::Flaky::new(&node.sim);
            *flaky.bad.lock().unwrap() = Some(place.clone());
            Arc::new(flaky)
        }
        None => Arc::new(node.sim.fs()),
    };
    Member::open(fs, w.setup.store, w.config(i))
}

/// What the copy of `state` the next open reads holds of the fence: its
/// mark, or a copy it will pass over (and so mark again), and its repair
/// (format section 1.3).
fn fence_on_disk(sim: &Sim) -> (bool, bool) {
    let image = sim.image();
    let state = image
        .iter()
        .find(|(p, _)| p == crate::state::FILE)
        .and_then(|(_, b)| b.clone())
        .unwrap();
    let copies = crate::state::copies_in(&state);
    let passed_over = copies.iter().any(|c| c.is_none());
    let read = copies
        .into_iter()
        .flatten()
        .max_by_key(|(number, _)| *number)
        .unwrap()
        .1;
    (read.mark.is_some() || passed_over, read.repair.is_some())
}

/// The repair outlasts a crash at every step of the open that records it
/// (section 7.5), each settled three ways. After a passed-over copy with no
/// whole batch after the marker, every crash leaves the mark or the record
/// in the copy the next open reads, and that open is fenced. After an
/// unreadable end, the next open is fenced while the place cannot be read;
/// once it reads, the open is fenced exactly when the crashed one had made
/// its record durable, and otherwise judges the log as it reads it, the
/// batch after entry 2 there.
#[test]
fn the_repair_outlasts_a_crash_at_every_step_of_the_open_that_records_it() {
    let b = 1;
    for shape in [2, 4] {
        let steps = {
            let w = acknowledged_then_lost(None, shape).unwrap();
            w.nodes[b].sim.restart();
            let begin = w.nodes[b].sim.steps();
            let (member, _) = open_member(&w, b).unwrap();
            assert!(member.core().repair().is_some());
            w.nodes[b].sim.steps() - begin
        };
        let mut fenced_after_healing = [0u64; 2];
        for step in 1..=steps {
            for fates in [Fates::KeepAll, Fates::LoseAll, Fates::Drawn] {
                for healed in [false, true] {
                    if shape == 2 && healed {
                        continue;
                    }
                    let mut w = acknowledged_then_lost(None, shape).unwrap();
                    let sim = w.nodes[b].sim.clone();
                    sim.restart();
                    sim.set_crash_fates(fates);
                    sim.place(sim.steps() + step, Fault::Crash);
                    let crashed = open_member(&w, b);
                    assert!(
                        sim.halted(),
                        "shape {shape}, step {step}: {:?}",
                        crashed.err()
                    );
                    drop(crashed);
                    sim.restart();
                    sim.set_crash_fates(Fates::Drawn);
                    let (mark, recorded) = fence_on_disk(&sim);
                    if shape == 2 {
                        assert!(mark || recorded, "shape {shape}, step {step}");
                    }
                    if healed {
                        w.nodes[b].bad = None;
                    }
                    let (member, opened) = open_member(&w, b).unwrap();
                    let fenced = member.core().repair().is_some();
                    if healed {
                        assert_eq!(fenced, recorded, "step {step}");
                        fenced_after_healing[usize::from(fenced)] += 1;
                        if !fenced {
                            // Read as it is: the batch after entry 2 is there.
                            assert!(opened.log.unreadable_end.is_none());
                            assert_eq!(member.core().durable().index, 3, "step {step}");
                        }
                    } else {
                        assert!(fenced, "shape {shape}, step {step}");
                        assert!(member.store.repair_record().is_some());
                    }
                }
            }
        }
        if shape == 4 {
            // Both outcomes were reached.
            assert!(
                fenced_after_healing.iter().all(|n| *n > 0),
                "{fenced_after_healing:?}"
            );
        }
    }
}

/// A fenced core (section 7.5): it refuses a pre-vote and a vote, takes and
/// records a higher term, answers an append with `Fenced` and takes nothing
/// of it, does not stand when its timer runs out, and does not serve even
/// as a leader. Planted, it serves: no seed can find that, since a fenced
/// core never leads, so this test holds it.
#[test]
fn a_fenced_core_votes_acknowledges_stands_and_serves_for_nothing() {
    let fenced = |plant| {
        let mut core = core_of(3, &[1, 1], 1);
        core.repair = Some(Repair { required_end: None });
        core.cfg.plant = plant;
        core
    };
    let message = |term, body| Message {
        from: id(1),
        to: id(3),
        term,
        start: 1,
        body,
    };
    let last = Pos { index: 2, term: 1 };
    let mut f = fenced(None);
    let out = f.receive(message(1, Body::PreVote { round: 2, last }));
    assert!(
        matches!(
            &out[..],
            [Action::Send(Message {
                body: Body::PreVoteReply { granted: false, .. },
                ..
            })]
        ),
        "{out:?}"
    );
    let out = f.receive(message(2, Body::Vote { last }));
    assert!(
        matches!(
            &out[..],
            [
                Action::SaveTerm {
                    term: 2,
                    vote: None
                },
                Action::Send(Message {
                    body: Body::VoteReply { granted: false },
                    ..
                })
            ]
        ),
        "{out:?}"
    );
    let entry = Wire {
        index: 3,
        term: 3,
        kind: crate::entry::Kind::Empty.code(),
        file: 0,
        payload: Vec::new(),
        hash: [0; 32],
    };
    let append = Body::Append {
        prev: last,
        entries: vec![entry],
        committed: 3,
    };
    let out = f.receive(message(3, append));
    let echo = Echo {
        term: 3,
        start: 1,
        prev: 2,
    };
    assert_eq!(
        out,
        vec![
            Action::SaveTerm {
                term: 3,
                vote: None
            },
            Action::Send(Message {
                from: id(3),
                to: id(1),
                term: 3,
                start: 1,
                body: Body::Fenced { echo, found: None },
            }),
            Action::Send(Message {
                from: id(3),
                to: id(1),
                term: 3,
                start: 1,
                body: Body::End { at: None },
            }),
        ]
    );
    assert_eq!(
        (f.last().index, f.committed(), f.leader()),
        (2, 0, Some(id(1)))
    );
    for _ in 0..100 {
        assert!(f.tick().is_empty());
        assert_eq!(f.role(), Role::Follower);
    }
    f.role = Role::Leader;
    assert!(!f.serving());
    // Planted, each rule gives way.
    let mut g = fenced(Some(Plant::FenceServes));
    g.role = Role::Leader;
    assert!(g.serving());
    let mut g = fenced(Some(Plant::FenceGrantsPreVote));
    let out = g.receive(message(1, Body::PreVote { round: 2, last }));
    assert!(matches!(
        &out[..],
        [Action::Send(Message {
            body: Body::PreVoteReply { granted: true, .. },
            ..
        })]
    ));
    let mut g = fenced(Some(Plant::FenceStands));
    assert!((0..100).any(|_| !g.tick().is_empty()));
}

/// A leader takes `Fenced` only for an append it sent that follower: then
/// it reports the follower and sends it only empty heartbeats while the
/// other follower gets the entries, across the follower's restart, until it
/// acknowledges an entry (section 7.1, "Repair, as built").
#[test]
fn a_leader_reports_a_fenced_follower_and_sends_it_nothing() {
    let mut a = core_of(1, &[1, 1, 1], 1);
    let sent = elect(&mut a, id(2));
    let term = a.term();
    let (_, prev, _, _) = sent.iter().copied().find(|s| s.0 == id(3)).unwrap();
    let fenced = |start, echo_term, echo_start, prev| Message {
        from: id(3),
        to: id(1),
        term,
        start,
        body: Body::Fenced {
            echo: Echo {
                term: echo_term,
                start: echo_start,
                prev,
            },
            found: None,
        },
    };
    // Answering no append it sent: another term or start of the leader, or
    // an entry past what it sent.
    for m in [
        fenced(1, term - 1, 1, prev.index),
        fenced(1, term, 9, prev.index),
        fenced(1, term, 1, prev.index + 5),
    ] {
        assert!(a.receive(m).is_empty());
    }
    assert!(a.fenced().is_empty());
    assert!(a.receive(fenced(1, term, 1, prev.index)).is_empty());
    assert_eq!(a.fenced(), vec![id(3)]);
    // B commits the leader's `empty`; the leader serves and writes.
    recv(&mut a, reply(2, term, prev.index, Some(4), 4));
    a.published_to(4);
    assert!(a.serving());
    let out = a.propose(4, put(b"k")).unwrap();
    let out = {
        assert!(matches!(
            out[..],
            [Action::Propose { .. }, Action::Flush { .. }]
        ));
        let flushed = a.flushed(Pos { index: 5, term });
        sends(&mut a, &flushed)
    };
    assert_eq!(out.iter().map(|s| s.0).collect::<Vec<_>>(), vec![id(2)]);
    // A heartbeat to it carries nothing.
    let beats: Vec<_> = (0..2)
        .flat_map(|_| {
            let out = a.tick();
            sends(&mut a, &out)
        })
        .collect();
    let to_c: Vec<_> = beats.into_iter().filter(|s| s.0 == id(3)).collect();
    assert!(!to_c.is_empty(), "{to_c:?}");
    assert!(to_c
        .iter()
        .all(|(_, prev, first, last)| *last < *first && prev.index == first - 1));
    assert_eq!(a.fenced(), vec![id(3)]);
    // It starts again, still in repair: still reported, and sent nothing
    // but empty heartbeats, though its first answer repeats an append of
    // before its restart, which the leader no longer takes.
    a.receive(fenced(2, term, 1, prev.index));
    assert_eq!(a.fenced(), vec![id(3)]);
    let out = a.propose(4, put(b"j")).unwrap();
    assert!(matches!(
        out[..],
        [Action::Propose { .. }, Action::Flush { .. }]
    ));
    let flushed = a.flushed(Pos { index: 6, term });
    let out = sends(&mut a, &flushed);
    assert_eq!(out.iter().map(|s| s.0).collect::<Vec<_>>(), vec![id(2)]);
    let beat = a.tick();
    let to_c: Vec<_> = sends(&mut a, &beat)
        .into_iter()
        .filter(|s| s.0 == id(3))
        .collect();
    assert!(to_c.iter().all(|(_, _, first, last)| *last < *first));
    // An ordinary acknowledgement ends the report: the member left repair.
    let (_, beat_prev, _, _) = to_c[0];
    let ack = reply_to(
        3,
        term,
        2,
        term,
        1,
        beat_prev.index,
        Some(beat_prev.index),
        6,
    );
    recv(&mut a, ack);
    assert!(a.fenced().is_empty());
}

/// Bare cores on a network the test drives tick by tick, as the steady
/// phase does: every message takes a delay drawn from `delay` (inclusive),
/// links can be cut both ways, and flushes and publications are done at
/// once, as [`Net`] does them. Members `fenced` are in repair from their
/// start (section 7.5).
struct Timed {
    cores: Vec<Core>,
    /// Messages in flight: when due, a number for order, the message.
    flight: Vec<(u64, u64, Message)>,
    now: u64,
    seq: u64,
    cut: BTreeSet<(usize, usize)>,
    delay: (u64, u64),
    rng: Rng,
}

impl Timed {
    fn new(n: usize, fenced: &[usize], timing: (u64, u64), delay: (u64, u64), seed: u64) -> Timed {
        Timed::planted(n, fenced, timing, delay, seed, None)
    }

    fn planted(
        n: usize,
        fenced: &[usize],
        timing: (u64, u64),
        delay: (u64, u64),
        seed: u64,
        plant: Option<Plant>,
    ) -> Timed {
        let members: Vec<ServerId> = (1..=n as u8).map(id).collect();
        let cores = (0..n)
            .map(|i| {
                let cfg = Config {
                    pin_timeouts: None,
                    me: members[i],
                    members: members.clone(),
                    election: timing.0,
                    heartbeat: timing.1,
                    batch: 8,
                    batch_bytes: 1 << 10,
                    max_entry: 1 << 10,
                    seed,
                    plant,
                };
                let rec = Recovered {
                    server: members[i],
                    start_count: 1,
                    term: 1,
                    vote: None,
                    base: Pos::default(),
                    terms: vec![1],
                    committed: 0,
                    published: 0,
                    largest: None,
                    repair: fenced.contains(&i).then_some(Repair { required_end: None }),
                    unreadable: false,
                };
                Core::new(cfg, &rec).unwrap()
            })
            .collect();
        Timed {
            cores,
            flight: Vec::new(),
            now: 0,
            seq: 0,
            cut: BTreeSet::new(),
            delay,
            rng: Rng::stream(seed, 31),
        }
    }

    fn post(&mut self, m: Message) {
        let (from, to) = (usize::from(m.from[0]) - 1, usize::from(m.to[0]) - 1);
        if self.cut.contains(&(from, to)) {
            return;
        }
        let (lo, hi) = self.delay;
        let delay = lo + self.rng.below(hi - lo + 1);
        self.seq += 1;
        self.flight.push((self.now + delay, self.seq, m));
    }

    /// Member `i` does `actions`, as [`Net::act`] does.
    fn act(&mut self, i: usize, actions: Vec<Action>) {
        let mut queue: VecDeque<Action> = actions.into();
        while let Some(a) = queue.pop_front() {
            let c = &mut self.cores[i];
            match a {
                Action::Flush { .. } => {
                    let last = c.last();
                    queue.extend(c.flushed(last));
                }
                Action::Publish(through) => {
                    let to = through.min(c.durable().index);
                    c.published_to(to);
                }
                Action::Send(m) => self.post(m),
                Action::SendAppend {
                    to,
                    term,
                    start,
                    prev,
                    first,
                    last,
                    committed,
                } => {
                    let entries: Vec<Wire> = (first..=last)
                        .map(|index| Wire {
                            index,
                            term: c.term_at(index).unwrap(),
                            kind: crate::entry::Kind::Empty.code(),
                            file: 0,
                            payload: Vec::new(),
                            hash: [0; 32],
                        })
                        .collect();
                    c.sent(to, prev.index, last.max(prev.index));
                    let body = Body::Append {
                        prev,
                        entries,
                        committed,
                    };
                    let m = Message {
                        from: c.me(),
                        to,
                        term,
                        start,
                        body,
                    };
                    self.post(m);
                }
                _ => {}
            }
        }
    }

    /// One tick: every message due delivered, in order, then every member
    /// ticks (a message sent now is due a tick later at the earliest).
    fn step(&mut self) {
        while let Some(k) = (0..self.flight.len())
            .filter(|k| self.flight[*k].0 <= self.now)
            .min_by_key(|k| (self.flight[*k].0, self.flight[*k].1))
        {
            let (_, _, m) = self.flight.remove(k);
            let to = usize::from(m.to[0]) - 1;
            let actions = self.cores[to].receive(m);
            self.act(to, actions);
        }
        self.now += 1;
        for i in 0..self.cores.len() {
            let actions = self.cores[i].tick();
            self.act(i, actions);
        }
    }

    /// Member `i` starts again from what it holds: a fresh timer, its next
    /// start count, its messages in flight left to arrive.
    fn restart(&mut self, i: usize) {
        let c = &self.cores[i];
        let rec = Recovered {
            server: c.me(),
            start_count: c.start() + 1,
            term: c.term(),
            vote: c.vote,
            base: c.base(),
            terms: c.terms.clone(),
            committed: c.committed(),
            published: c.published(),
            largest: None,
            repair: c.repair(),
            unreadable: false,
        };
        self.cores[i] = Core::new(c.cfg.clone(), &rec).unwrap();
    }

    /// The leader of the newest term any member leads.
    fn leader(&self) -> Option<usize> {
        (0..self.cores.len())
            .filter(|i| self.cores[*i].role() == Role::Leader)
            .max_by_key(|i| self.cores[*i].term())
    }

    /// Steps until a leader is in office as the steady phase's election
    /// check counts one ([`in_office`]), at most `ticks`.
    fn elect(&mut self, ticks: u64) -> Option<usize> {
        for _ in 0..ticks {
            if let Some(l) = in_office(self.cores.iter().enumerate()) {
                return Some(l);
            }
            self.step();
        }
        in_office(self.cores.iter().enumerate())
    }

    /// A client's entry at leader `l`, when it serves.
    fn write(&mut self, l: usize) -> bool {
        match self.cores[l].propose(0, Payload::Empty) {
            Some(actions) => {
                self.act(l, actions);
                true
            }
            None => false,
        }
    }
}

/// The review by experiment's cut link (section 7.1, "Repair, as built"):
/// five members, two fenced; a leader of the other three commits; then the
/// link between it and one of its unfenced followers is cut both ways. The
/// leader hears only one member that may vote, steps down after an election
/// timeout, and the follower that still heard it is elected with the votes
/// of the old leader and the cut-off follower, and commits. Planted, the
/// fenced members' answers keep the old leader in office, where it can
/// never commit, and no other leader is elected: no seed finds that (the
/// simulator splits members into two sides, where staying costs nothing),
/// so this test holds it.
fn cut_link(plant: Option<Plant>) -> (u64, u64) {
    let mut net = Timed::planted(5, &[1, 2], (10, 3), (1, 1), 4, plant);
    let l = net.elect(1_000).expect("the three unfenced elect a leader");
    assert!(![1, 2].contains(&l));
    for _ in 0..20 {
        net.step();
    }
    assert!(net.cores[l].serving());
    let before = net.cores[l].committed();
    // The link to one unfenced follower, cut both ways.
    let e = [0, 3, 4].into_iter().find(|i| *i != l).unwrap();
    net.cut.insert((l, e));
    net.cut.insert((e, l));
    let mut written = 0;
    for _ in 0..1_000 {
        net.step();
        if let Some(k) = net.leader().filter(|k| net.cores[*k].serving()) {
            if net.cores[k].last().index < net.cores[k].committed() + 4 && net.write(k) {
                written += 1;
            }
        }
    }
    let after = (0..5).map(|i| net.cores[i].committed()).max().unwrap();
    assert!(written > 0);
    (before, after)
}

/// A member the leader reports in repair does not count toward staying in
/// office, however recently it answered before (section 7.1): of three,
/// the leader hears C's acknowledgements while B is silent, past its first
/// election timeout; C then restarts into repair and answers `Fenced`, an
/// append sent before its restart; the leader reports it at once and steps
/// down at its next tick, not an election timeout after C's last
/// acknowledgement. Planted (a fenced answer counted as hearing, round 0's
/// rule), it stays. A `Fenced` of the start in which C acknowledged
/// (`restarted` false) is old: C left repair in that start, so the leader
/// changes nothing and stays.
fn reported_member_counts(plant: Option<Plant>, restarted: bool) -> Role {
    let mut a = core_of(1, &[1, 1, 1], 1);
    a.cfg.plant = plant;
    let sent = elect(&mut a, id(2));
    let term = a.term();
    let (_, mut prev, _, _) = sent.iter().copied().find(|s| s.0 == id(3)).unwrap();
    for _ in 0..6 {
        let last = a.last().index;
        recv(&mut a, reply(3, term, prev.index, Some(last), last));
        let beat = a.tick();
        let to_c = sends(&mut a, &beat).into_iter().find(|s| s.0 == id(3));
        prev = to_c.expect("a heartbeat to C").1;
    }
    assert_eq!(a.role(), Role::Leader);
    // C's last acknowledgement, then its restart in repair.
    let last = a.last().index;
    recv(&mut a, reply(3, term, prev.index, Some(last), last));
    let beat = a.tick();
    prev = sends(&mut a, &beat)
        .into_iter()
        .find(|s| s.0 == id(3))
        .unwrap()
        .1;
    let fenced = Message {
        from: id(3),
        to: id(1),
        term,
        start: if restarted { 2 } else { 1 },
        body: Body::Fenced {
            echo: Echo {
                term,
                start: 1,
                prev: prev.index,
            },
            found: None,
        },
    };
    a.receive(fenced);
    assert_eq!(a.fenced().is_empty(), !restarted);
    a.tick();
    a.role()
}

#[test]
fn a_member_reported_in_repair_counts_not_toward_staying_in_office() {
    assert_eq!(reported_member_counts(None, true), Role::Follower);
    assert_eq!(
        reported_member_counts(Some(Plant::FencedKeepsLeader), true),
        Role::Leader
    );
    assert_eq!(reported_member_counts(None, false), Role::Leader);
}

/// A member not yet reported in repair that restarts into repair is
/// reported by its first answer, though that answer repeats an append sent
/// before its restart, which the leader's new record of it no longer
/// reaches (section 7.1), also when another message of the restart came
/// first (#1506): from then on the leader sends it only empty heartbeats
/// while the other follower gets the entries. An answer of the same restart that repeats an append of another
/// term or start of the leader, or names an entry it never sent, changes
/// nothing.
#[test]
fn a_member_restarting_into_repair_is_reported_by_its_first_answer() {
    let setup = || {
        let mut a = core_of(1, &[1, 1, 1], 1);
        let sent = elect(&mut a, id(2));
        let term = a.term();
        for (to, prev, _, _) in sent {
            recv(&mut a, reply(to[0], term, prev.index, Some(4), 4));
        }
        a.published_to(4);
        assert!(a.serving());
        let beat = a.tick();
        let beats = sends(&mut a, &beat);
        let prev = beats.iter().find(|s| s.0 == id(3)).unwrap().1;
        (a, term, prev.index)
    };
    let restarted = |term, echo_term, echo_start, prev| Message {
        from: id(3),
        to: id(1),
        term,
        start: 2,
        body: Body::Fenced {
            echo: Echo {
                term: echo_term,
                start: echo_start,
                prev,
            },
            found: None,
        },
    };
    for (echo_term, echo_start, past) in [(0, 1, 0), (1, 9, 0), (1, 1, 5)] {
        let (mut a, term, prev) = setup();
        let echo_term = if echo_term == 0 { term - 1 } else { term };
        assert!(a
            .receive(restarted(term, echo_term, echo_start, prev + past))
            .is_empty());
        assert!(a.fenced().is_empty());
    }
    // Another message of the restart first (#1506): a vote denial brings
    // the rise; the `Fenced` that follows, before the leader sent C
    // anything since, is still tested against what it sent before.
    let denial = Message {
        from: id(3),
        to: id(1),
        term: 1,
        start: 2,
        body: Body::VoteReply { granted: false },
    };
    let (mut a, term, prev) = setup();
    a.receive(denial.clone());
    assert!(a.fenced().is_empty());
    a.receive(restarted(term, term, 1, prev));
    assert_eq!(a.fenced(), vec![id(3)]);
    let (mut a, term, prev) = setup();
    assert!(a.receive(restarted(term, term, 1, prev)).is_empty());
    assert_eq!(a.fenced(), vec![id(3)]);
    let out = a.propose(4, put(b"k")).unwrap();
    assert!(matches!(
        out[..],
        [Action::Propose { .. }, Action::Flush { .. }]
    ));
    let flushed = a.flushed(Pos { index: 5, term });
    let out = sends(&mut a, &flushed);
    assert_eq!(out.iter().map(|s| s.0).collect::<Vec<_>>(), vec![id(2)]);
    let beat = a.tick();
    let to_c: Vec<_> = sends(&mut a, &beat)
        .into_iter()
        .filter(|s| s.0 == id(3))
        .collect();
    assert!(!to_c.is_empty());
    assert!(to_c.iter().all(|(_, _, first, last)| *last < *first));
}

/// A member in repair takes an answer for its required end only from the
/// leader it follows in its term, naming its start (section 7.5), records
/// the end first, and replaces a known end only by a lower one: answers of
/// another member, an earlier start or an earlier term change nothing (the
/// term of a higher one is still taken). Planted, an answer of an earlier
/// term is taken (`EndOfEarlierTerm`) and a lower end is not
/// (`EndNotReplaced`). What it checked against the leader of an earlier
/// term counts for nothing after a higher term: planted
/// (`LeaveCheckedEarlierTerm`), it leaves on it. The simulator's schedules
/// almost never show that plant: a member asks a new term's leader only
/// while it takes that leader's first append, which carries the leader's
/// `empty` entry and, where the two logs agree before it, replaces what the
/// member checked before any answer arrives (section 12).
#[test]
fn a_member_in_repair_takes_its_required_end_only_from_its_leader_of_its_start() {
    let follow = |plant| {
        let mut f = core_of(3, &[1, 1, 1, 1, 1, 1, 1, 1, 1, 1], 2);
        f.repair = Some(Repair { required_end: None });
        f.cfg.plant = plant;
        let beat = Message {
            from: id(1),
            to: id(3),
            term: 2,
            start: 1,
            body: Body::Append {
                prev: Pos { index: 10, term: 1 },
                entries: Vec::new(),
                committed: 0,
            },
        };
        let out = f.receive(beat);
        assert!(out.iter().any(|a| matches!(
            a,
            Action::Send(Message {
                body: Body::End { at: None },
                ..
            })
        )));
        f
    };
    let answer = |from: u8, term: u64, start: u64, last: u64| Message {
        from: id(from),
        to: id(3),
        term,
        start,
        body: Body::EndReply {
            start,
            last,
            at: Pos {
                index: last,
                term: 1,
            },
            hash: [9; 32],
        },
    };
    let mut f = follow(None);
    let start = f.start();
    // Not its leader, not its start, an earlier term: nothing.
    for m in [
        answer(2, 2, start, 12),
        answer(1, 2, start - 1, 12),
        answer(1, 1, start, 12),
    ] {
        assert!(f.receive(m).is_empty());
        assert_eq!(f.repair(), Some(Repair { required_end: None }));
    }
    // Its leader's: the end recorded first, and its own entry compared.
    let out = f.receive(answer(1, 2, start, 12));
    assert_eq!(out, vec![Action::RecordEnd(12)]);
    assert_eq!(f.repair().unwrap().required_end, Some(12));
    // A later end replaces it not; a lower one does.
    assert!(f.receive(answer(1, 2, start, 14)).is_empty());
    let out = f.receive(answer(1, 2, start, 9));
    assert_eq!(out[0], Action::RecordEnd(9));
    assert!(matches!(out[1], Action::Compare { term: 2, .. }));
    assert_eq!(f.repair().unwrap().required_end, Some(9));
    // Compared equal: its log through 9 is its leader's, and it leaves.
    assert_eq!(f.compared(2, 9), vec![Action::Leave]);
    assert!(f.repair().is_none());

    // Planted, an answer of an earlier term gives the end; a lower end is
    // not taken.
    let mut g = follow(Some(Plant::EndOfEarlierTerm));
    assert_eq!(
        g.receive(answer(1, 1, start, 12)),
        vec![Action::RecordEnd(12)]
    );
    let mut g = follow(Some(Plant::EndNotReplaced));
    g.receive(answer(1, 2, start, 12));
    assert!(!g
        .receive(answer(1, 2, start, 9))
        .contains(&Action::RecordEnd(9)));
    assert_eq!(g.repair().unwrap().required_end, Some(12));

    // What it checked against term 2's leader, through 9, does not count in
    // term 3, where that leader's log ends at 8; planted, it does.
    for plant in [None, Some(Plant::LeaveCheckedEarlierTerm)] {
        let mut f = follow(plant);
        f.receive(answer(1, 2, start, 12));
        f.compared(2, 9);
        let beat = Message {
            from: id(2),
            to: id(3),
            term: 3,
            start: 1,
            body: Body::Append {
                prev: Pos { index: 7, term: 1 },
                entries: Vec::new(),
                committed: 0,
            },
        };
        f.receive(beat);
        let mut lower = answer(2, 3, start, 8);
        if let Body::EndReply { at, .. } = &mut lower.body {
            *at = Pos { index: 8, term: 3 };
        }
        let out = f.receive(lower);
        assert_eq!(out[0], Action::RecordEnd(8));
        assert_eq!(out.contains(&Action::Leave), plant.is_some(), "{plant:?}");
    }
}

#[test]
fn a_leader_whose_majority_is_fenced_or_cut_off_gives_way() {
    let (before, after) = cut_link(None);
    assert!(after > before + 100, "{before} -> {after}");
    let (before, after) = cut_link(Some(Plant::FencedKeepsLeader));
    assert_eq!(after, before, "planted, nothing more is committed");
}

/// How long the steady phase's elections take (section 12, the election
/// check), by the members free of a repair: bare cores of `members`,
/// `fenced` of them in repair, a leader in office that its followers have
/// heard for a while, every message taking the phase's longest delay at
/// that timing (the opening election's; at a timeout of 4, whose opening
/// delay is one tick, the later network's one or two ticks, drawn); then
/// the leader starts again, with a
/// fresh timer and its messages in flight still delivered, as the steady
/// phase restarts a leader, and the ticks until a leader is in office are
/// counted, as the steady phase's election check counts them ([`in_office`]:
/// a leader of the highest term any member has), the cores carrying their
/// timers and messages from one attempt to the next. Prints, for each timing, the largest count seen, the
/// counts that 1 in 10,000 and 1 in 100,000 elections exceed, and the
/// deadline in force ([`election_bound`]), with how many passed it.
#[test]
#[ignore = "a measurement: run in release"]
fn election_ticks_by_voters() {
    let trials: usize = std::env::var("OM_TRIALS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200_000);
    for (members, fenced) in [(3, 0), (3, 1), (5, 0), (5, 1), (5, 2)] {
        let fenced: Vec<usize> = (1..=fenced).collect();
        for timing in [(4, 1), (10, 3), (16, 4)] {
            // The phase's longest messages: the opening election's delay;
            // at a timeout of 4 (an opening delay of one tick), the later
            // network's one or two ticks.
            let opening = ((timing.0 - 1) / 2).max(1);
            let delay = if opening >= 2 {
                (opening, opening)
            } else {
                (1, 2)
            };
            let bound = election_bound(timing.0, members, members - fenced.len());
            let mut ticks = Vec::with_capacity(trials);
            for seed in 0..trials as u64 {
                let mut net = Timed::new(members, &fenced, timing, delay, seed);
                net.elect(100_000).expect("a first leader");
                // Heard a while, for a random part of a timeout more.
                let heard = 2 * timing.0 + net.rng.below(2 * timing.0);
                for _ in 0..heard {
                    net.step();
                }
                let l = net.elect(100_000).expect("a leader in office");
                net.restart(l);
                let from = net.now;
                net.elect(1_000_000).expect("a leader");
                ticks.push(net.now - from);
            }
            ticks.sort_unstable();
            let n = ticks.len();
            let (largest, one_in_10k, one_in_100k) = (
                ticks[n - 1],
                ticks[n - 1 - n / 10_000],
                ticks[n - 1 - n / 100_000],
            );
            let over = ticks.iter().filter(|t| **t > bound).count();
            eprintln!(
                "members {members}, fenced {}, timeout {}, delay {delay:?}: median {}, largest \
                 {largest}, exceeded by 1 in 10,000: {one_in_10k}, by 1 in 100,000: \
                 {one_in_100k}; deadline {bound}, passed by {over} of {n}",
                fenced.len(),
                timing.0,
                ticks[n / 2],
            );
        }
    }
}

/// A change of `k`'s: three values of 400 bytes in the file's tree, enough
/// that the log crosses segments and the file's tree has more than one
/// page.
fn copy_change(k: u64) -> Payload {
    let edits = (0..3u64)
        .map(|j| {
            let key = vec![b"c".to_vec(), ((k * 3 + j) % 90).to_be_bytes().to_vec()];
            Edit::leaf(key, vec![(k + j) as u8; 400])
        })
        .collect();
    Payload::Change(Change {
        edits,
        ..Change::default()
    })
}

/// Copies of a leader's state, by hand (section 7.5, "State, as built"):
/// of three, A leads term 1 with B and M; a file and 8 changes are
/// committed everywhere; M stops while A and B commit 30 more and
/// checkpoint twice, which retires the log M would need; M starts again,
/// A finds it behind and offers it a copy of its newest checkpoint, and M
/// copies it and catches up. The cases:
/// - 0: one page of the copy, below a root, is damaged in flight, and M
///   must not take it;
/// - 1: M starts again in repair (a place after its marker it cannot read);
///   it asks for its required end, which A's checkpoint taken right after
///   reaches: M leaves repair on the install;
/// - 2: the same with A's checkpoint before M's required end, A having
///   committed two more entries: M leaves by the entries A sends after the
///   install;
/// - 3: B is elected in term 2 with M's vote while M copies A's state of
///   term 1: M drops the copy and copies B's;
/// - 4: every answer of the copy is lost for 70 election timeouts while M
///   keeps asking: A ends its pin once the copy has been open 64, and
///   offers again; then the answers flow and M goes on with the copy and
///   catches up;
/// - 5: every answer of the copy arrives 25 election timeouts late, so that
///   the copy outlasts its pin: A offers its state again, and M goes on
///   with what it took and catches up;
/// - 6: A gives its table with its first row's name changed by a bit
///   (`file:2` to `file:3`, still in order) and its digest computed over
///   it, every page honest (a leader's own mistake, which the digest does
///   not hold against): M refuses the install before it writes anything
///   (the fourth review by reading of #1896, finding 2); A then gives its
///   honest table, and M copies it and catches up;
/// - 8: half way through the pages, the whole table taken and pages
///   received, every request M sends is lost for two election timeouts:
///   A's pin ends unasked, and A offers a new copy of the same state. M
///   goes on under it with every row and page it took, asks for no row
///   again, and catches up;
/// - 7: the first answer that carries the table's rows reaches M with the
///   row of the file, `file:2`, given M's own root of `file:2` (the narrow
///   re-check of #1896's round 4, its first case): M would keep its own
///   tree of entry 10 and ask for nothing of it, and the honest store tree
///   passes both checks of the staged state. M drops the copy as it takes
///   the table, its digest not the offer's, copies A's state again from
///   the first row and catches up.
fn copy_behind(plant: Option<Plant>, case: usize) -> Outcome<World> {
    let (a, b, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, plant, 8, (40, 1));
    let election = w.timing.0;
    w.win(a, &[b, m])?;
    w.exchange(a, &[b, m])?;
    w.write(
        a,
        Payload::File(FileEvent::Added {
            name: b"copied".to_vec(),
            flags: 0,
            page0: vec![7; 16],
        }),
    )?;
    w.exchange(a, &[b, m])?;
    // The file's id is the index of the entry that added it.
    let file = w.core_of(a).last().index;
    let change = |w: &mut World, k: u64| -> Outcome {
        assert!(w.nodes[a]
            .member
            .as_mut()
            .unwrap()
            .propose(file, copy_change(k)));
        w.drain(a)
    };
    for k in 0..8 {
        change(&mut w, k)?;
        w.exchange(a, &[b, m])?;
    }
    w.tick_member(a, 1)?;
    w.exchange(a, &[b, m])?;
    // M stops; A and B go on, and checkpoint twice.
    w.nodes[m].member = None;
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.take(|_, f, t| f == m || t == m);
    let more = |w: &mut World, from: u64, to: u64| -> Outcome {
        for k in from..to {
            change(w, k)?;
            w.exchange(a, &[b])?;
        }
        w.tick_member(a, 1)?;
        w.exchange(a, &[b])?;
        w.take(|_, _, t| t == m);
        Ok(())
    };
    more(&mut w, 8, 23)?;
    w.checkpoint(a)?;
    w.checkpoint(b)?;
    more(&mut w, 23, 38)?;
    w.checkpoint(a)?;
    w.checkpoint(b)?;
    if case == 2 {
        more(&mut w, 38, 40)?;
    }
    assert!(
        w.base_of(a) > 11,
        "A's log still reaches M's: base {}",
        w.base_of(a)
    );
    // M starts again: in repair in cases 1 and 2.
    w.nodes[m].sim.restart();
    if case == 1 || case == 2 {
        let Some((None, None, Some(place))) = injure(&w.nodes[m].sim, 4, 0, 0) else {
            panic!("no place after M's marker");
        };
        w.nodes[m].bad = Some(place);
    }
    w.open(m)?;
    if case == 1 {
        // A's checkpoint, taken once M has recorded the end A's answer gave.
        let recorded = |w: &World| {
            w.nodes[m].member.as_ref().is_some_and(|x| {
                x.store
                    .repair_record()
                    .is_some_and(|r| r.required_end.is_some())
            })
        };
        if !w.run_until(20 * election, recorded)? {
            return Err(w.fail(Check::Settle, "M did not record its required end"));
        }
        w.checkpoint(a)?;
    }
    // In case 0, the first answer carrying a page below a root, damaged as
    // A sends it.
    w.damage_give = case == 0;
    if case == 6 {
        w.nodes[a]
            .member
            .as_mut()
            .unwrap()
            .store
            .forge_pins(Some(|_, trees| {
                let mut name = trees[0].0.as_bytes().to_vec();
                let last = name.len() - 1;
                name[last] ^= 1;
                trees[0].0 = TreeName::new(name).expect("a name of the same length");
            }));
        if !w.run_until(40 * election, |w| w.cov.copies_refused > 0)? {
            return Err(w.fail(Check::Settle, "M refused no copy of A's own table"));
        }
        let id = w.ids[m];
        let store = &mut w.nodes[a].member.as_mut().unwrap().store;
        store.forge_pins(None);
        store.unpin(Some(id));
    }
    // The narrow re-check of round 4, its first case: a row given M's own
    // root of its name.
    w.own_root_rows = case == 7;
    w.wants_sent = (case == 8).then(Vec::new);
    let copying = |w: &World| {
        w.nodes[m]
            .member
            .as_ref()
            .is_some_and(|x| x.core.receiving().is_some())
    };
    if !w.run_until(20 * election, copying)? {
        return Err(w.fail(Check::Settle, "M began no copy of A's state"));
    }
    if case == 4 {
        w.lose_gives = true;
        w.run_until(70 * election, |_| false)?;
        w.lose_gives = false;
    }
    if case == 8 {
        // Half way through its pages: the whole table taken and pages
        // received, more still asked for.
        let progress = |w: &World| {
            w.nodes[m]
                .member
                .as_ref()
                .and_then(|x| x.store.copy_progress())
        };
        let half = |w: &World| progress(w).is_some_and(|(table, received)| table && received >= 3);
        if !w.run_until(20 * election, half)? {
            return Err(w.fail(Check::Settle, "M's copy took no table and pages"));
        }
        let copy = w.core_of(m).receiving().unwrap().copy;
        let (_, received) = progress(&w).unwrap();
        // Its requests lost: A's pin ends unasked, and A offers again.
        w.lose_wants = true;
        let moved = |w: &World| w.core_of(m).receiving().is_some_and(|r| r.copy != copy);
        if !w.run_until(10 * election, moved)? {
            return Err(w.fail(Check::Settle, "A offered no new copy of its state"));
        }
        w.lose_wants = false;
        let now = w.core_of(m).receiving().unwrap().copy;
        let kept = progress(&w);
        let first = w
            .wants_sent
            .as_ref()
            .and_then(|l| l.iter().find(|(i, c, _)| *i == m && *c == now))
            .map(|(_, _, want)| want.clone());
        let asks_again = first.as_ref().is_none_or(|want| want.rows.is_some());
        // An answer to a request sent before may still have arrived.
        let all_kept = kept.is_some_and(|(table, now)| table && now >= received);
        if !all_kept || asks_again {
            return Err(w.fail(
                Check::Settle,
                format!(
                    "M went on under copy {now} with {kept:?}, having taken the table and \
                     {received} pages, and asked {first:?}: not every row and page it took kept, \
                     or rows asked again"
                ),
            ));
        }
    }
    let began = w.now;
    if case == 5 {
        w.delay_gives = 25 * election;
    }
    if case == 3 {
        // Part way: M's copy has taken pages of A's state.
        let taken = |w: &World| {
            w.nodes[m]
                .member
                .as_ref()
                .is_some_and(|x| x.store.space().held > 0)
        };
        if !w.run_until(20 * election, taken)? {
            return Err(w.fail(Check::Settle, "M's copy took no page of A's state"));
        }
        // A is cut off; B wins term 2 with M's vote, M's copy part way.
        w.take(|_, f, t| f == a || t == a);
        w.win(b, &[m])?;
        w.take(|_, f, t| f == a || t == a);
        w.nodes[a].member = None;
        w.nodes[a].down_until = u64::MAX;
        let held = |w: &World| {
            w.core_of(m)
                .receiving()
                .is_some_and(|r| r.leader == w.ids[a])
        };
        if held(&w) {
            return Err(w.fail(Check::StateTaken, "M kept its copy of A's state in term 2"));
        }
    }
    let lead = if case == 3 { b } else { a };
    let caught_up = |w: &World| {
        let l = &w.nodes[lead].member.as_ref().unwrap().core;
        w.nodes[m].member.as_ref().is_some_and(|x| {
            x.core.repair().is_none()
                && x.store.repair_record().is_none()
                && x.core.published() >= l.committed()
                && x.core.receiving().is_none()
                && !l.behind().contains(&x.core.me())
        })
    };
    let within = if case == 5 { 600 } else { 60 };
    if !w.run_until(within * election, caught_up)? {
        let c = w.core_of(m);
        let text = format!(
            "M did not catch up: {:?}, published {}, receiving {:?}; the leader's committed {}",
            c.repair(),
            c.published(),
            c.receiving(),
            w.core_of(lead).committed()
        );
        return Err(w.fail(Check::Settle, text));
    }
    if w.cov.installs == 0 {
        return Err(w.fail(Check::Settle, "M caught up without an install"));
    }
    if case == 5 {
        w.delay_gives = 0;
        if w.now - began <= 64 * election || w.cov.copies != 1 {
            let text = format!(
                "the copy took {} ticks in {} copies begun: it did not outlast its pin in one",
                w.now - began,
                w.cov.copies
            );
            return Err(w.fail(Check::Settle, text));
        }
    }
    if case == 0 && (w.damage_give || w.cov.page_damage != 1) {
        return Err(w.fail(Check::Settle, "no page below a root was damaged in flight"));
    }
    if case == 6 && w.cov.copies_refused != 1 {
        return Err(w.fail(Check::Settle, "M did not refuse one copy"));
    }
    if case == 7 && (w.cov.own_root_damage != 1 || w.cov.digest_drops != 1) {
        return Err(w.fail(
            Check::Settle,
            "no row was given M's own root, or M did not drop the copy by its digest",
        ));
    }
    // The leader's pin of the copy ends once M is caught up.
    let unpinned = |w: &World| {
        w.nodes[lead]
            .member
            .as_ref()
            .unwrap()
            .store
            .pinned()
            .is_empty()
    };
    if !w.run_until(4 * election, unpinned)? {
        return Err(w.fail(Check::Pinned, "the leader's pin outlived M's copy"));
    }
    Ok(w)
}

/// [`copy_behind`] in each of its cases, with nothing planted: M copies
/// the leader's state, installs it and catches up, leaving repair where it
/// was in it, every check holding on the way.
#[test]
fn a_member_behind_the_leader_s_base_copies_its_state_and_catches_up() {
    for case in 0..9 {
        let w = copy_behind(None, case).unwrap_or_else(|e| panic!("case {case}: {e}"));
        let left = w.cov.left_by_install;
        assert_eq!(left, u64::from(case == 1), "case {case}: {:?}", w.cov);
    }
}

/// The narrow re-check of #1896's round 4, its finding on continued
/// copies, as a fixed schedule: a stable checkpoint whose table takes
/// longer than a pin to give. Of three, A leads term 1 with B and M, an
/// election timeout of 10 ticks and a heartbeat of 3 (the re-check's); M
/// stops, and A writes 4,095 files, the most a page file holds with the
/// store tree in the crate's tests (`MAX_TREES`, 4,096 trees), and A and B
/// checkpoint until A's log no longer reaches M's. M starts again, and A
/// offers it a copy. Every answer reaches M four ticks late (a round trip
/// of four or five ticks), nothing is lost and nothing more is written.
///
/// The table takes 16 answers of 256 rows. A pin lasts 6 election
/// timeouts (60 ticks) here, where it lasts 64: scaled by the table. A
/// copy that asks for its rows again from the first under each new pin
/// (round 4's rule) never takes more rows than one pin allows, whatever
/// the number of pins, so whether it ever completes is decided by the
/// table's answers of rows against the most round trips a pin allows. At
/// the production limit (40,960 trees) that is 160 answers against 128
/// round trips of five ticks in 640 ticks, 1.25; here 16 against 15 in 60
/// ticks, 1.07: above 1 in both.
///
/// With `round_4_first`, M first copies under round 4's rule
/// (`Plant::RowsComparedAgain`, `d85fb9bcb`'s code) for 40 pins and must
/// never complete; it then starts again with the rule fixed. Either way M
/// must then complete the copy across several pins and catch up.
fn table_past_a_pin(round_4_first: bool) -> Outcome<World> {
    let (a, b, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, None, 64, (10, 3));
    let election = w.timing.0;
    w.batch = (64, 1 << 20);
    w.pin_timeouts = Some(6);
    for i in 0..3 {
        w.restart(i)?;
    }
    w.win(a, &[b, m])?;
    w.exchange(a, &[b, m])?;
    // M stops; A writes the files, and A and B checkpoint. Every entry's
    // state is compared between members by its root hashes, which costs
    // every tree at every entry: left out while the files are written. The
    // install is compared with the leader's checkpoint all the same
    // ([`World::check_installed_roots`]).
    w.nodes[m].member = None;
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.take(|_, f, t| f == m || t == m);
    for i in [a, b] {
        w.nodes[i]
            .member
            .as_mut()
            .unwrap()
            .store
            .record_roots(false);
    }
    let trees = crate::pagefile::MAX_TREES as u32;
    for k in 0..trees - 1 {
        let added = Payload::File(FileEvent::Added {
            name: format!("f{k}").into_bytes(),
            flags: 0,
            page0: vec![7; 16],
        });
        w.write(a, added)?;
        if k % 64 == 63 {
            w.exchange(a, &[b])?;
        }
    }
    w.tick_member(a, 1)?;
    w.exchange(a, &[b])?;
    w.take(|_, _, t| t == m);
    for i in [a, b] {
        w.nodes[i].member.as_mut().unwrap().store.record_roots(true);
    }
    for _ in 0..2 {
        w.checkpoint(a)?;
        w.checkpoint(b)?;
    }
    assert!(w.base_of(a) > 2, "A's log still reaches M's");
    w.delay_gives = 4;
    let caught_up = |w: &World| {
        let l = &w.nodes[a].member.as_ref().unwrap().core;
        w.nodes[m].member.as_ref().is_some_and(|x| {
            x.core.published() >= l.committed()
                && x.core.receiving().is_none()
                && !l.behind().contains(&x.core.me())
        })
    };
    let pins = 40 * 6 * election;
    for planted in [true, false] {
        if planted && !round_4_first {
            continue;
        }
        w.setup.plant = planted.then_some(Plant::RowsComparedAgain);
        if w.nodes[m].member.is_some() {
            w.restart(m)?;
        } else {
            w.nodes[m].sim.restart();
            w.open(m)?;
        }
        let copying = |w: &World| w.core_of(m).receiving().is_some();
        if !w.run_until(20 * election, copying)? {
            return Err(w.fail(Check::Settle, "M began no copy of A's state"));
        }
        if w.core_of(m).receiving().unwrap().trees != trees {
            return Err(w.fail(Check::Settle, "A's table is not at the limit"));
        }
        let first = w.core_of(m).receiving().unwrap().copy;
        let offered = w.core_of(a).copies;
        let done = w.run_until(pins, caught_up)?;
        let last = w.core_of(m).receiving().map(|r| r.copy);
        let progress = w.nodes[m].member.as_ref().unwrap().store.copy_progress();
        if planted {
            // Round 4's rule: never past the rows the first pin took.
            if done || progress.is_none_or(|(table, _)| table) {
                return Err(w.fail(
                    Check::Settle,
                    format!(
                        "under round 4's rule M took the whole table: copies {first} to \
                         {last:?}, {progress:?}"
                    ),
                ));
            }
            continue;
        }
        let across = w.core_of(a).copies - offered + 1;
        if !done || across < 3 {
            return Err(w.fail(
                Check::Settle,
                format!(
                    "M did not complete the copy across pins: done {done}, {across} pins, \
                     copies {first} to {last:?}, {progress:?}"
                ),
            ));
        }
    }
    if w.cov.installs != 1 {
        return Err(w.fail(Check::Settle, "M did not install once"));
    }
    Ok(w)
}

/// [`table_past_a_pin`]: under round 4's rule the copy never completes;
/// with the rule fixed it completes across several pins, and M catches up.
#[test]
fn a_table_that_takes_longer_than_a_pin_is_copied_across_pins() {
    table_past_a_pin(true).unwrap_or_else(|e| panic!("{e}"));
}

/// The narrow re-check of #1896's round 4, its second case, as a fixed
/// schedule: an answer of an earlier copy, delayed, taken under a later
/// copy's number, with an honest leader. Of three, A leads term 1 with B
/// and M; 256 files are added and committed everywhere, so that A's table
/// has 257 rows and its first answer of rows carries the 256 files' alone.
/// M stops while A and B commit entries that change no file and
/// checkpoint twice, which retires the log M would need; M starts again,
/// and A offers copy 1 of its checkpoint, whose files all match M's. Copy
/// 1's first answer, the 256 rows, is held back. Then, in the same term
/// and starts, every request of M is lost: A changes one file and
/// checkpoints, copy 1's pin ends unasked, A offers copy 2 of its new
/// checkpoint and copy 2's pin ends the same way, and A offers copy 3 of
/// the same state. The held answer reaches M first under copy 3, one bit
/// of its copy number flipped. M takes the 256 rows, all its own trees,
/// and row 256 and the pages from copy 3. The digest of that table is not
/// copy 3's: M drops the copy, copies A's state again from the first row
/// and catches up. Planted (`Plant::DigestUnchecked`, `d85fb9bcb`'s code),
/// M installs copy 3's entry with the changed file's tree from before its
/// change.
fn rows_of_an_earlier_copy(plant: Option<Plant>) -> Outcome<World> {
    let (a, b, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, plant, 64, (40, 1));
    let election = w.timing.0;
    w.win(a, &[b, m])?;
    w.exchange(a, &[b, m])?;
    let mut files = Vec::new();
    for k in 0..256u32 {
        let added = Payload::File(FileEvent::Added {
            name: format!("file {k}").into_bytes(),
            flags: 0,
            page0: vec![7; 16],
        });
        w.write(a, added)?;
        files.push(w.core_of(a).last().index);
        if k % 32 == 31 {
            w.exchange(a, &[b, m])?;
        }
    }
    w.tick_member(a, 1)?;
    w.exchange(a, &[b, m])?;
    // M stops; A and B commit entries that change no file's tree, and
    // checkpoint twice.
    w.nodes[m].member = None;
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.take(|_, f, t| f == m || t == m);
    let quiet = |w: &mut World, n: usize| -> Outcome {
        for _ in 0..n {
            let nothing = Payload::Change(Change::default());
            assert!(w.nodes[a]
                .member
                .as_mut()
                .unwrap()
                .propose(files[0], nothing));
            w.drain(a)?;
            w.exchange(a, &[b])?;
        }
        w.tick_member(a, 1)?;
        w.exchange(a, &[b])?;
        w.take(|_, _, t| t == m);
        Ok(())
    };
    let last = w.core_of(a).last().index;
    for _ in 0..8 {
        quiet(&mut w, 40)?;
        w.checkpoint(a)?;
        w.checkpoint(b)?;
        if w.base_of(a) > last + 1 {
            break;
        }
    }
    assert!(
        w.base_of(a) > last + 1,
        "A's log still reaches M's: base {}",
        w.base_of(a)
    );
    // M starts again: copy 1's first answer of rows is held back.
    w.hold_rows = true;
    w.nodes[m].sim.restart();
    w.open(m)?;
    if !w.run_until(20 * election, |w| w.held_give.is_some())? {
        return Err(w.fail(Check::Settle, "A gave M no rows of copy 1"));
    }
    let copy_of = |w: &World| w.core_of(m).receiving().map(|r| r.copy);
    if copy_of(&w) != Some(1) {
        return Err(w.fail(Check::Settle, "M's copy is not copy 1"));
    }
    // Every request lost: A changes a file and checkpoints; copy 1's pin
    // ends unasked, then copy 2's.
    w.lose_wants = true;
    w.lose_gives = true;
    let changed = files[100];
    assert!(w.nodes[a]
        .member
        .as_mut()
        .unwrap()
        .propose(changed, copy_change(1)));
    w.drain(a)?;
    w.exchange(a, &[b])?;
    w.tick_member(a, 1)?;
    w.exchange(a, &[b])?;
    w.checkpoint(a)?;
    w.checkpoint(b)?;
    if !w.run_until(40 * election, |w| copy_of(w) == Some(3))? {
        return Err(w.fail(Check::Settle, "M did not reach copy 3"));
    }
    // The held answer, first, under copy 3: one bit flipped.
    w.lose_wants = false;
    w.lose_gives = false;
    let mut held = w.held_give.take().unwrap();
    if let Body::StateGive { copy, give } = &mut held.body {
        assert_eq!((*copy, give.rows.len()), (1, 256));
        *copy ^= 2;
    }
    w.seq += 1;
    w.flight.insert(0, (w.now, w.seq, held));
    let caught_up = |w: &World| {
        let l = &w.nodes[a].member.as_ref().unwrap().core;
        w.nodes[m].member.as_ref().is_some_and(|x| {
            x.core.published() >= l.committed()
                && x.core.receiving().is_none()
                && !l.behind().contains(&x.core.me())
        })
    };
    if !w.run_until(60 * election, caught_up)? {
        return Err(w.fail(Check::Settle, "M did not catch up"));
    }
    if w.cov.digest_drops != 1 || w.cov.installs == 0 {
        return Err(w.fail(
            Check::Settle,
            format!(
                "M dropped {} copies by their digest and installed {}",
                w.cov.digest_drops, w.cov.installs
            ),
        ));
    }
    Ok(w)
}

/// [`rows_of_an_earlier_copy`], nothing planted: M drops the mixed copy by
/// its digest and installs A's state.
#[test]
fn rows_of_an_earlier_copy_are_bound_out_by_the_table_s_digest() {
    rows_of_an_earlier_copy(None).unwrap_or_else(|e| panic!("{e}"));
}

/// One fault of a kind the simulator draws for an answer's rows
/// ([`World::tamper`]), given by a fixed schedule to the first answer of a
/// copy's rows ([`World::row_damage`], [`damaged_first_answer`]).
#[derive(Clone)]
enum RowDamage {
    /// The first byte of the answer's last row's name, its bit 0x10: the
    /// re-check's case (`file:` to `vile:`), a name that still sorts within
    /// the answer, and after the first row of the next.
    Name,
    /// A bit of the answer's last row's root hash.
    Hash,
    /// The position of the answer's second row.
    Position,
    /// The answer's last row left out.
    LastLeftOut,
    /// The answer's first row left out.
    FirstLeftOut,
    /// The first row whose tree the member holds under another root given
    /// that root's hash ([`World::own_root`]).
    OwnRoot,
    /// The answer's rows replaced by another copy's at the same positions.
    /// [`damaged_first_answer`] gives the rows: those a copy of the
    /// leader's state before its file changed gives first.
    Mixed(Vec<crate::copy::Row>),
}

impl RowDamage {
    /// The kind, as [`World::tamper`] counts it.
    fn kind(&self) -> &'static str {
        match self {
            RowDamage::Name => "a row's name",
            RowDamage::Hash => "a row's hash",
            RowDamage::Position => "a row's position",
            RowDamage::LastLeftOut => "a row left out, the last",
            RowDamage::FirstLeftOut => "a row left out, the first",
            RowDamage::OwnRoot => "a row given the member's own root",
            RowDamage::Mixed(_) => "rows mixed with another copy's",
        }
    }
}

/// What [`damaged_first_answer`] saw: the leader's pins the member's copy
/// took, and the member's copies dropped for the table's digest, and for
/// any other reason, each reason.
#[derive(Debug)]
struct Damaged {
    pins: u64,
    digest: usize,
    other: Vec<String>,
}

/// The re-check of #1896's round 6, its first finding, as a fixed
/// schedule, and the same fixture with each other kind of damage the
/// simulator draws for an answer's rows. Of three, A leads term 1 with B
/// and M, an election timeout of 40 ticks, a heartbeat of 1 and a pin of 4
/// election timeouts, scaled ([`World::pin_timeouts`]); 256 files are added
/// and committed everywhere, so that A's table has 257 rows, the 256
/// files' and the store tree's, and its first answer of rows carries the
/// files' alone. M stops; A changes one file, and A and B commit entries
/// that change no file and checkpoint until A's log no longer reaches M's.
/// A's checkpoint stays as it is from then on. M starts again and copies
/// A's state: the first answer of its rows is damaged once, as `damage`
/// says, and every message from then on is delivered as it was sent. M
/// must catch up within `pins` of A's pins.
fn damaged_first_answer(damage: RowDamage, pins: u64) -> Outcome<(World, Damaged)> {
    let (a, b, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, None, 64, (40, 1));
    let election = w.timing.0;
    w.pin_timeouts = Some(4);
    for i in 0..3 {
        w.restart(i)?;
    }
    w.win(a, &[b, m])?;
    w.exchange(a, &[b, m])?;
    let mut files = Vec::new();
    for k in 0..256u32 {
        let added = Payload::File(FileEvent::Added {
            name: format!("file {k}").into_bytes(),
            flags: 0,
            page0: vec![7; 16],
        });
        w.write(a, added)?;
        files.push(w.core_of(a).last().index);
        if k % 32 == 31 {
            w.exchange(a, &[b, m])?;
        }
    }
    w.tick_member(a, 1)?;
    w.exchange(a, &[b, m])?;
    // The rows a copy of A's state now gives first: the files', which M
    // holds too.
    let earlier: Vec<crate::copy::Row> = w.nodes[a]
        .member
        .as_ref()
        .unwrap()
        .store
        .root_hashes()
        .into_iter()
        .take(256)
        .enumerate()
        .map(|(i, (name, hash))| crate::copy::Row {
            index: i as u32,
            name,
            hash,
        })
        .collect();
    let damage = match damage {
        RowDamage::Mixed(_) => RowDamage::Mixed(earlier),
        other => other,
    };
    // M stops; A changes a file, and A and B commit entries that change no
    // file's tree, and checkpoint.
    w.nodes[m].member = None;
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.take(|_, f, t| f == m || t == m);
    assert!(w.nodes[a]
        .member
        .as_mut()
        .unwrap()
        .propose(files[100], copy_change(1)));
    w.drain(a)?;
    w.exchange(a, &[b])?;
    let quiet = |w: &mut World, n: usize| -> Outcome {
        for _ in 0..n {
            let nothing = Payload::Change(Change::default());
            assert!(w.nodes[a]
                .member
                .as_mut()
                .unwrap()
                .propose(files[0], nothing));
            w.drain(a)?;
            w.exchange(a, &[b])?;
        }
        w.tick_member(a, 1)?;
        w.exchange(a, &[b])?;
        w.take(|_, _, t| t == m);
        Ok(())
    };
    let last = w.core_of(a).last().index;
    for _ in 0..8 {
        quiet(&mut w, 40)?;
        w.checkpoint(a)?;
        w.checkpoint(b)?;
        if w.base_of(a) > last + 1 {
            break;
        }
    }
    assert!(
        w.base_of(a) > last + 1,
        "A's log still reaches M's: base {}",
        w.base_of(a)
    );
    // M starts again; the first answer of its rows is damaged.
    let offered = w.core_of(a).copies;
    w.row_damage = Some(damage.clone());
    w.nodes[m].sim.restart();
    w.open(m)?;
    let caught_up = |w: &World| {
        let l = &w.nodes[a].member.as_ref().unwrap().core;
        w.nodes[m].member.as_ref().is_some_and(|x| {
            x.core.published() >= l.committed()
                && x.core.receiving().is_none()
                && !l.behind().contains(&x.core.me())
        })
    };
    let pin = w.pin_timeouts.unwrap() * election;
    let done = w.run_until(20 * election + pins * pin, caught_up)?;
    let store = &w.nodes[m].member.as_ref().unwrap().store;
    let progress = store.copy_progress();
    let drops = store.copy_drops();
    let seen = Damaged {
        pins: w.core_of(a).copies - offered,
        digest: drops
            .iter()
            .filter(|d| *d == crate::copy::TABLE_DIFFERS)
            .count(),
        other: drops
            .iter()
            .filter(|d| *d != crate::copy::TABLE_DIFFERS)
            .cloned()
            .collect(),
    };
    if w.row_damage.is_some() {
        return Err(w.fail(
            Check::Settle,
            format!("{}: no answer was damaged", damage.kind()),
        ));
    }
    if !done || seen.pins > pins {
        let receiving = w.core_of(m).receiving().map(|r| r.copy);
        return Err(w.fail(
            Check::Settle,
            format!(
                "{}: M did not catch up within {pins} pins: {seen:?}, copy {receiving:?}, \
                 progress {progress:?}",
                damage.kind()
            ),
        ));
    }
    if w.cov.installs != 1 {
        return Err(w.fail(Check::Settle, "M did not install once"));
    }
    Ok((w, seen))
}

/// [`damaged_first_answer`] in each kind of damage: M catches up within
/// the pin its copy began in. A row's name that sorts after the next
/// answer's first row (the re-check's case) drops the copy at that row, and
/// the leader's next offer, of the same pin, begins it again from the first
/// row; `40c5315df`'s code passed that row over, and M stayed behind for
/// 17 pins, until the schedule's check of progress failed. A row's hash, a
/// row given M's own root and rows of another copy drop the copy by its
/// digest once the second answer makes the table whole; an answer whose
/// rows are out of position is passed over whole, and one with a row left
/// out is taken up to it.
#[test]
fn a_long_table_s_first_answer_damaged_holds_no_copy_back() {
    use crate::copy::ROWS_OUT_OF_ORDER;
    // The damage, and M's copies dropped for the digest and for the order.
    let kinds = [
        (RowDamage::Name, 0, 1),
        (RowDamage::Hash, 1, 0),
        (RowDamage::Position, 0, 0),
        (RowDamage::LastLeftOut, 0, 0),
        (RowDamage::FirstLeftOut, 0, 0),
        (RowDamage::OwnRoot, 1, 0),
        (RowDamage::Mixed(Vec::new()), 1, 0),
    ];
    for (damage, digest, order) in kinds {
        let (_, seen) = damaged_first_answer(damage.clone(), 1).unwrap_or_else(|e| panic!("{e}"));
        let ordered = seen
            .other
            .iter()
            .filter(|d| *d == ROWS_OUT_OF_ORDER)
            .count();
        assert_eq!(
            (seen.pins, seen.digest, ordered, seen.other.len()),
            (1, digest, order, order),
            "{}: {seen:?}",
            damage.kind()
        );
    }
}

/// The messages of a copy keep their bounds (section 7.5, "State, as
/// built"), so that nothing is allocated by a number a message gives: an
/// offer of more trees than a page file holds, a request of more places
/// than a request names or a path longer than any tree, an answer of more
/// pages or rows than an answer carries or a region longer than a page,
/// each is malformed and changes nothing.
#[test]
fn a_copy_s_messages_past_their_bounds_are_malformed() {
    use crate::copy::{Give, Place, Row, Want, MAX_PAGES, MAX_PATH, MAX_PLACES, MAX_ROWS};
    let place = |n: usize| Place {
        tree: 0,
        path: vec![0; n],
    };
    let row = |i: u32| Row {
        index: i,
        name: crate::page::TreeName::new(vec![b'a', i as u8]).unwrap(),
        hash: Hash::default(),
    };
    let offer = |trees: u32| Body::StateOffer {
        start: 1,
        copy: 1,
        at: Pos { index: 3, term: 1 },
        hash: [0; 32],
        format: crate::page::FORMAT_VERSION,
        trees,
        pages: u64::from(trees),
        digest: [0; 32],
    };
    let want = |places: Vec<Place>| Body::StateWant {
        copy: 1,
        want: Want { rows: None, places },
    };
    let give = |pages: Vec<(Place, Vec<u8>)>, rows: Vec<Row>| Body::StateGive {
        copy: 1,
        give: Give { rows, pages },
    };
    let max = crate::pagefile::MAX_TREES as u32;
    assert!(offer(max).bounded() && !offer(max + 1).bounded());
    assert!(want(vec![place(MAX_PATH)]).bounded());
    assert!(!want(vec![place(MAX_PATH + 1)]).bounded());
    assert!(!want(vec![place(0); MAX_PLACES + 1]).bounded());
    assert!(give(vec![(place(0), vec![0; crate::page::PAGE_SIZE])], vec![]).bounded());
    assert!(!give(
        vec![(place(0), vec![0; crate::page::PAGE_SIZE + 1])],
        vec![]
    )
    .bounded());
    assert!(!give(vec![(place(0), vec![1]); MAX_PAGES + 1], vec![]).bounded());
    assert!(!give(vec![], (0..=MAX_ROWS as u32).map(row).collect()).bounded());
    // Rows out of order in one answer, and an offer of a state at entry 0
    // or of a later term than its sender's, are malformed too.
    let net = Net::new(1, None);
    let core = &net.cores[1];
    let message = |term: u64, body: Body| Message {
        from: id(0),
        to: id(1),
        term,
        start: 1,
        body,
    };
    assert!(core.well_formed(&message(1, give(vec![], vec![row(0), row(1)]))));
    assert!(!core.well_formed(&message(1, give(vec![], vec![row(1), row(0)]))));
    assert!(core.well_formed(&message(1, offer(2))));
    let at = |index, term| Body::StateOffer {
        start: 1,
        copy: 1,
        at: Pos { index, term },
        hash: [0; 32],
        format: crate::page::FORMAT_VERSION,
        trees: 2,
        pages: 2,
        digest: [0; 32],
    };
    assert!(!core.well_formed(&message(1, at(0, 0))));
    assert!(!core.well_formed(&message(1, at(3, 2))));
    // A state at the log's last index, after which no log can begin: the
    // member could not finish its install's discard.
    assert!(!core.well_formed(&message(1, at(MAX_INDEX, 1))));
    assert!(core.well_formed(&message(1, at(MAX_INDEX - 1, 1))));
    // Fewer pages than trees, each of which has a root.
    let short = Body::StateOffer {
        start: 1,
        copy: 1,
        at: Pos { index: 3, term: 1 },
        hash: [0; 32],
        format: crate::page::FORMAT_VERSION,
        trees: 2,
        pages: 1,
        digest: [0; 32],
    };
    assert!(!core.well_formed(&message(1, short)));
}

/// A member takes an offer of its leader's state only as section 7.5 says
/// ("State, as built"): from the leader it follows in its term, naming its
/// start, in its tree format, of a state past its published entry and at
/// or before the highest committed position that leader has sent it, and,
/// in repair, once its required end is known. Any other offer, a repeat of
/// the copy it takes, and an answer of another copy change nothing; a
/// higher term drops the copy. Planted (`Plant::OfferUnbounded`), an offer
/// past what the leader has shown is taken.
#[test]
fn a_member_takes_an_offer_only_from_its_leader_of_its_term_and_start() {
    let core_with = |repair: Option<Repair>, plant: Option<Plant>| {
        let cfg = Config {
            pin_timeouts: None,
            me: id(2),
            members: vec![id(1), id(2), id(3)],
            election: 4,
            heartbeat: 1,
            batch: 8,
            batch_bytes: 1 << 10,
            max_entry: 1 << 10,
            seed: 9,
            plant,
        };
        let rec = Recovered {
            server: id(2),
            start_count: 3,
            term: 2,
            vote: None,
            base: Pos { index: 5, term: 1 },
            terms: Vec::new(),
            committed: 5,
            published: 5,
            largest: None,
            repair,
            unreadable: false,
        };
        let mut c = Core::new(cfg, &rec).unwrap();
        // It hears its leader of term 2, A, which has committed 12.
        c.receive(Message {
            from: id(1),
            to: id(2),
            term: 2,
            start: 1,
            body: Body::Append {
                prev: Pos { index: 5, term: 1 },
                entries: Vec::new(),
                committed: 12,
            },
        });
        assert_eq!(c.leader(), Some(id(1)));
        c
    };
    let core = |repair: Option<Repair>| core_with(repair, None);
    let offer = |from: u8, term: u64, start: u64, format: u8, index: u64| Message {
        from: id(from),
        to: id(2),
        term,
        start: 1,
        body: Body::StateOffer {
            start,
            copy: 7,
            at: Pos { index, term: 1 },
            hash: [4; 32],
            format,
            trees: 2,
            pages: 40,
            digest: [4; 32],
        },
    };
    let begins = |actions: &[Action]| {
        actions
            .iter()
            .any(|a| matches!(a, Action::BeginCopy { .. }))
    };
    let format = crate::page::FORMAT_VERSION;
    let mut c = core(None);
    assert!(
        !begins(&c.receive(offer(3, 2, 3, format, 9))),
        "not its leader"
    );
    assert!(
        !begins(&c.receive(offer(1, 2, 2, format, 9))),
        "an earlier start"
    );
    assert!(
        !begins(&c.receive(offer(1, 2, 3, format + 1, 9))),
        "another format"
    );
    assert!(
        !begins(&c.receive(offer(1, 2, 3, format, 5))),
        "not past published"
    );
    assert!(
        !begins(&c.receive(offer(1, 2, 3, format, 13))),
        "past what its leader has shown"
    );
    let mut planted = core_with(None, Some(Plant::OfferUnbounded));
    assert!(begins(&planted.receive(offer(1, 2, 3, format, 13))));
    assert!(begins(&c.receive(offer(1, 2, 3, format, 9))));
    assert!(
        !begins(&c.receive(offer(1, 2, 3, format, 9))),
        "the copy it takes"
    );
    let r = c.receiving().unwrap();
    assert_eq!((r.leader, r.term, r.copy, r.at.index), (id(1), 2, 7, 9));
    // An answer of another copy is not taken; one of its own is.
    let give = |copy: u64| Message {
        from: id(1),
        to: id(2),
        term: 2,
        start: 1,
        body: Body::StateGive {
            copy,
            give: crate::copy::Give::default(),
        },
    };
    let takes = |actions: &[Action]| actions.iter().any(|a| matches!(a, Action::TakeState(_)));
    assert!(!takes(&c.receive(give(8))));
    assert!(takes(&c.receive(give(7))));
    // A new copy of the same state from the same leader and start goes on
    // with what was taken, under the new number; one of another state,
    // at the same entry or another, begins again.
    let copy_with = |copy: u64, index: u64, hash: u8, digest: u8| Message {
        from: id(1),
        to: id(2),
        term: 2,
        start: 1,
        body: Body::StateOffer {
            start: 3,
            copy,
            at: Pos { index, term: 1 },
            hash: [hash; 32],
            format,
            trees: 2,
            pages: 40,
            digest: [digest; 32],
        },
    };
    let copy_of = |copy: u64, index: u64, hash: u8| copy_with(copy, index, hash, hash);
    let went_on = c.receive(copy_of(8, 9, 4));
    assert!(!begins(&went_on));
    assert!(went_on
        .iter()
        .any(|a| matches!(a, Action::WantState { copy: 8, .. })));
    assert_eq!(c.receiving().unwrap().copy, 8);
    assert!(
        begins(&c.receive(copy_with(9, 9, 4, 5))),
        "the same entry and hash, another digest"
    );
    assert!(!begins(&c.receive(copy_with(10, 9, 4, 5))), "and on");
    assert!(
        begins(&c.receive(copy_of(11, 9, 5))),
        "another state at the same entry"
    );
    assert!(begins(&c.receive(copy_of(12, 11, 5))), "another state");
    // A higher term drops the copy.
    let higher = c.receive(Message {
        from: id(3),
        to: id(2),
        term: 3,
        start: 1,
        body: Body::Vote {
            last: Pos { index: 5, term: 1 },
        },
    });
    assert!(higher.contains(&Action::DropCopy));
    assert!(c.receiving().is_none());
    // An earlier term's offer: not taken.
    assert!(!begins(&c.receive(offer(1, 2, 3, format, 9))));
    // In repair: only once the required end is known.
    let mut c = core(Some(Repair { required_end: None }));
    assert!(
        !begins(&c.receive(offer(1, 2, 3, format, 9))),
        "its end not known"
    );
    let mut c = core(Some(Repair {
        required_end: Some(7),
    }));
    assert!(begins(&c.receive(offer(1, 2, 3, format, 9))));
    // A copy is dropped as soon as the member publishes past the entry it
    // had published when the copy began (5): it can no longer be installed.
    // A publish that moves nothing keeps it. Planted
    // (`Plant::CopyKeptWhilePublishing`), it is kept until publishing
    // reaches its state.
    let mut c = core(None);
    assert!(begins(&c.receive(offer(1, 2, 3, format, 9))));
    assert!(c.published_to(5).is_empty());
    assert!(c.receiving().is_some());
    assert_eq!(c.published_to(6), vec![Action::DropCopy]);
    assert!(c.receiving().is_none());
    let mut planted = core_with(None, Some(Plant::CopyKeptWhilePublishing));
    assert!(begins(&planted.receive(offer(1, 2, 3, format, 9))));
    assert!(planted.published_to(8).is_empty());
    assert!(planted.receiving().is_some());
    assert_eq!(planted.published_to(9), vec![Action::DropCopy]);
    // The bound is what the offering leader has shown in its own term: a
    // later term's leader that has shown committed 7 offers nothing past
    // it, though the earlier leader showed 12.
    let mut c = core(None);
    c.receive(Message {
        from: id(3),
        to: id(2),
        term: 3,
        start: 1,
        body: Body::Append {
            prev: Pos { index: 5, term: 1 },
            entries: Vec::new(),
            committed: 7,
        },
    });
    assert_eq!(c.leader(), Some(id(3)));
    assert!(
        !begins(&c.receive(offer(3, 3, 3, format, 9))),
        "past what this leader has shown"
    );
    assert!(begins(&c.receive(offer(3, 3, 3, format, 7))));
}

/// A copy over a member's own log past the state (section 7.5, "State, as
/// built"; the review by experiment's R1c and R1d): of three, M leads term
/// 1 with A and B, a file and 3 changes committed everywhere; cut off, M
/// appends 60 changes of its own, never committed, its marker at 65; A
/// wins term 2 with B, commits 30 changes, and both checkpoint twice; M
/// comes back behind and copies A's newest checkpoint, at an entry where
/// M's own log holds another entry, so the install discards M's log while
/// M's marker lies past the state until the install's last step. With
/// `crash`, M loses power at that disk call counted from the copy's start
/// (its first page write), and must start again, on its old state or the
/// installed one, and catch up. The disk calls of the whole copy and
/// install are returned.
fn copy_over_own_tail(plant: Option<Plant>, crash: Option<u64>) -> Outcome<(World, u64)> {
    let (a, b, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, plant, 8, (40, 1));
    let election = w.timing.0;
    w.win(m, &[a, b])?;
    w.exchange(m, &[a, b])?;
    w.write(
        m,
        Payload::File(FileEvent::Added {
            name: b"tail".to_vec(),
            flags: 0,
            page0: vec![7; 16],
        }),
    )?;
    w.exchange(m, &[a, b])?;
    let file = w.core_of(m).last().index;
    let change = |w: &mut World, at: usize, k: u64| -> Outcome {
        assert!(w.nodes[at]
            .member
            .as_mut()
            .unwrap()
            .propose(file, copy_change(k)));
        w.drain(at)
    };
    for k in 0..3 {
        change(&mut w, m, k)?;
        w.exchange(m, &[a, b])?;
    }
    w.tick_member(m, 1)?;
    w.exchange(m, &[a, b])?;
    // M alone: 60 changes of its own, which reach no one.
    for k in 100..160 {
        change(&mut w, m, k)?;
        w.take(|_, f, _| f == m);
    }
    assert!(w.nodes[m].member.as_ref().unwrap().store.durable_entry().0 >= 65);
    // A leads term 2 with B, commits 30 changes, and both checkpoint twice.
    w.take(|_, f, t| f == m || t == m);
    w.win(a, &[b])?;
    w.take(|_, f, t| f == m || t == m);
    // A's `empty` committed and published, so that it serves.
    w.exchange(a, &[b])?;
    w.tick_member(a, 1)?;
    w.exchange(a, &[b])?;
    w.take(|_, f, t| f == m || t == m);
    let more = |w: &mut World, from: u64, to: u64| -> Outcome {
        for k in from..to {
            change(w, a, k)?;
            w.exchange(a, &[b])?;
            w.take(|_, f, t| f == m || t == m);
        }
        w.tick_member(a, 1)?;
        w.exchange(a, &[b])?;
        w.take(|_, f, t| f == m || t == m);
        Ok(())
    };
    more(&mut w, 3, 18)?;
    w.checkpoint(a)?;
    w.checkpoint(b)?;
    more(&mut w, 18, 33)?;
    w.checkpoint(a)?;
    w.checkpoint(b)?;
    let state_at = w.core_of(a).published();
    assert!(
        state_at < 65,
        "A's state at {state_at} lies past M's own log"
    );
    // M comes back: it hears A's term 2, is behind, and copies.
    let copying = |w: &World| {
        w.nodes[m]
            .member
            .as_ref()
            .is_some_and(|x| x.core.receiving().is_some())
    };
    if !w.run_until(20 * election, copying)? {
        return Err(w.fail(Check::Settle, "M began no copy of A's state"));
    }
    let begin = w.nodes[m].sim.steps();
    if let Some(k) = crash {
        w.nodes[m].sim.place(begin + k, Fault::Crash);
    }
    let caught_up = |w: &World| {
        let l = w.core_of(a);
        w.nodes[m].member.as_ref().is_some_and(|x| {
            x.core.published() >= l.committed()
                && x.core.receiving().is_none()
                && !l.behind().contains(&x.core.me())
        })
    };
    let mut calls = None;
    for _ in 0..60 * election {
        if w.run_until(1, caught_up)? {
            break;
        }
        if calls.is_none() && w.cov.installs > 0 {
            calls = Some(w.nodes[m].sim.steps() - begin);
        }
    }
    if !caught_up(&w) {
        let text = format!(
            "M did not catch up over its own log: published {:?}, {:?}",
            w.nodes[m].member.as_ref().map(|x| x.core.published()),
            w.nodes[m].member.as_ref().map(|x| x.core.receiving())
        );
        return Err(w.fail(Check::Settle, text));
    }
    let calls = calls.unwrap_or_else(|| w.nodes[m].sim.steps() - begin);
    Ok((w, calls))
}

/// [`copy_over_own_tail`] whole, and with M's power lost at each of the
/// last 60 disk calls of its copy and install: every open comes up, on the
/// old state or the installed one, and M catches up, every check holding.
#[test]
fn a_member_whose_own_log_runs_past_the_state_copies_it_through_a_crash_at_every_disk_call() {
    let (w, calls) = copy_over_own_tail(None, None).unwrap_or_else(|e| panic!("{e}"));
    assert!(w.cov.installs >= 1, "{:?}", w.cov);
    for k in calls.saturating_sub(60)..=calls {
        copy_over_own_tail(None, Some(k))
            .unwrap_or_else(|e| panic!("crash at {k} of {calls}: {e}"));
    }
}

/// The entries through which [`copy_overtaken`]'s member catches up by
/// entries before its copy's last answers: short of the copy's state (37),
/// at it, and past it.
const OVERTAKEN_AT: [u64; 5] = [30, 35, 36, 37, 40];

/// A copy the member's own publishing passes part way (the second review by
/// experiment's finding 3, its B4): of three, A leads term 1 with B and M,
/// and entries through 27 are committed and published everywhere; M is cut
/// off while A and B go on through 40, A checkpointing at 37. Then by hand:
/// an append of A's that M refuses (its `prev` past M's log) shows
/// committed 40; A's offer of its checkpoint at 37 reaches M, and M begins
/// the copy and takes A's first answer; A answers M's next request, and
/// that answer is held while A's entries 28 to `upto` reach M first. From
/// its first publish past 27, M can no longer install the copy (its store
/// installs only over the version the copy began on), so it must drop it
/// at once, take the held answers as answers of no copy, and never ask its
/// store to install: the store would refuse, and the member stop. Then the
/// network heals and M catches up by A's entries.
fn copy_overtaken(plant: Option<Plant>, upto: u64) -> Outcome<World> {
    let (a, b, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, plant, 8, (40, 1));
    let election = w.timing.0;
    w.win(a, &[b, m])?;
    w.exchange(a, &[b, m])?;
    w.write(
        a,
        Payload::File(FileEvent::Added {
            name: b"overtaken".to_vec(),
            flags: 0,
            page0: vec![7; 16],
        }),
    )?;
    w.exchange(a, &[b, m])?;
    let file = w.core_of(a).last().index;
    let change = |w: &mut World, k: u64| -> Outcome {
        assert!(w.nodes[a]
            .member
            .as_mut()
            .unwrap()
            .propose(file, copy_change(k)));
        w.drain(a)
    };
    let mut k = 0;
    while w.core_of(a).last().index < 27 {
        change(&mut w, k)?;
        k += 1;
        w.exchange(a, &[b, m])?;
    }
    w.tick_member(a, 1)?;
    w.exchange(a, &[b, m])?;
    if w.core_of(m).published() != 27 {
        let text = format!("M published {}, not 27", w.core_of(m).published());
        return Err(w.fail(Check::Settle, text));
    }
    // M cut off; A and B go on through 40, A checkpointing at 37.
    let cut = |w: &mut World| {
        w.take(|_, f, t| f == m || t == m);
    };
    cut(&mut w);
    let mut checkpointed = false;
    while w.core_of(a).committed() < 40 {
        if w.core_of(a).last().index < 40 {
            change(&mut w, k)?;
            k += 1;
        }
        w.exchange(a, &[b])?;
        w.tick_member(a, 1)?;
        w.exchange(a, &[b])?;
        cut(&mut w);
        if !checkpointed && w.core_of(a).published() >= 37 {
            w.checkpoint(a)?;
            checkpointed = true;
        }
    }
    w.tick_member(a, 1)?;
    w.exchange(a, &[b])?;
    cut(&mut w);
    let state_at = w.nodes[a]
        .member
        .as_ref()
        .unwrap()
        .store
        .checkpoints()
        .iter()
        .map(|c| c.entry.index)
        .max();
    if state_at != Some(37) || w.core_of(a).published() < 40 {
        let text = format!(
            "A's checkpoint at {state_at:?}, published {}",
            w.core_of(a).published()
        );
        return Err(w.fail(Check::Settle, text));
    }
    // By hand from here: A's core does not report M behind.
    let (ida, idm) = (w.ids[a], w.ids[m]);
    let (term, a_start) = (w.core_of(a).term(), w.core_of(a).start());
    let m_start = w.core_of(m).start();
    let from_a = move |body: Body| Message {
        from: ida,
        to: idm,
        term,
        start: a_start,
        body,
    };
    // Through the network's own delivery, which the checks record.
    let hand = |w: &mut World, msg: Message| -> Outcome {
        w.seq += 1;
        let seq = w.seq;
        w.flight.push((w.now, seq, msg));
        let k = w.flight.iter().position(|f| f.1 == seq).unwrap();
        w.deliver(k)?;
        w.drain(m)
    };
    hand(
        &mut w,
        from_a(Body::Append {
            prev: Pos { index: 40, term },
            entries: Vec::new(),
            committed: 40,
        }),
    )?;
    let offered = w.nodes[a]
        .member
        .as_mut()
        .unwrap()
        .store
        .offer_state(idm, 1, m_start)
        .map_err(|e| w.fail(Check::Settle, format!("A's offer: {e}")))?
        .expect("a checkpoint to pin");
    hand(
        &mut w,
        from_a(Body::StateOffer {
            start: m_start,
            copy: 1,
            at: Pos {
                index: offered.at.index,
                term: offered.at.term,
            },
            hash: offered.at.hash.0,
            format: crate::page::FORMAT_VERSION,
            trees: offered.trees,
            pages: offered.pages,
            digest: offered.digest.0,
        }),
    )?;
    if w.core_of(m).receiving().is_none() {
        return Err(w.fail(Check::Settle, "M took no copy of A's state"));
    }
    // A's answers to what M asks, by hand.
    let answers = |w: &mut World| -> Vec<Message> {
        let wants = w.take(|msg, f, _| f == m && matches!(msg.body, Body::StateWant { .. }));
        let store = &w.nodes[a].member.as_ref().unwrap().store;
        wants
            .into_iter()
            .filter_map(|msg| match msg.body {
                Body::StateWant { copy, want } => store
                    .give_state(idm, copy, &want, 16 << 10)
                    .map(|give| from_a(Body::StateGive { copy, give })),
                _ => None,
            })
            .collect()
    };
    for msg in answers(&mut w) {
        hand(&mut w, msg)?;
    }
    let held = answers(&mut w);
    // A's entries 28 to `upto`, committed 40, reach M first.
    let mut prev = 27;
    while prev < upto {
        let last = (prev + 8).min(upto);
        let entries = w.nodes[a]
            .member
            .as_ref()
            .unwrap()
            .store
            .read_wire(prev + 1, last, u64::MAX, u64::MAX)
            .map_err(|e| w.fail(Check::Settle, format!("A's entries: {e}")))?;
        let prev_term = w.core_of(a).term_at(prev).unwrap_or_default();
        hand(
            &mut w,
            from_a(Body::Append {
                prev: Pos {
                    index: prev,
                    term: prev_term,
                },
                entries,
                committed: 40,
            }),
        )?;
        prev = last;
    }
    if w.core_of(m).published() != upto {
        let text = format!("M published {}, not {upto}", w.core_of(m).published());
        return Err(w.fail(Check::Settle, text));
    }
    // The held answers, then whatever M asks.
    for msg in held {
        hand(&mut w, msg)?;
    }
    for _ in 0..40 {
        let more = answers(&mut w);
        if more.is_empty() {
            break;
        }
        for msg in more {
            hand(&mut w, msg)?;
        }
    }
    if w.core_of(m).receiving().is_some() {
        return Err(w.fail(Check::StateTaken, "M kept a copy it can no longer install"));
    }
    // The network heals: M catches up by A's entries. The pin made by hand
    // goes first, since A's core holds no copy for M.
    w.nodes[a].member.as_mut().unwrap().store.unpin(Some(idm));
    cut(&mut w);
    let caught_up = |w: &World| {
        let l = w.core_of(a);
        w.nodes[m]
            .member
            .as_ref()
            .is_some_and(|x| x.core.published() >= l.committed() && x.core.receiving().is_none())
    };
    if !w.run_until(20 * election, caught_up)? {
        let text = format!("M did not catch up: published {}", w.core_of(m).published());
        return Err(w.fail(Check::Settle, text));
    }
    Ok(w)
}

/// A copy the member's own publishing passes part way is dropped at once,
/// at each order of [`copy_overtaken`], and the member runs on and catches
/// up; planted (`Plant::CopyKeptWhilePublishing`), the copy is kept short
/// of its state, its install refused, and the member stops.
#[test]
fn a_copy_the_member_publishes_past_is_dropped_and_the_member_runs_on() {
    for upto in OVERTAKEN_AT {
        copy_overtaken(None, upto).unwrap_or_else(|e| panic!("upto {upto}: {e}"));
    }
}

/// The changes [`offer_against_its_state`] makes to every offer as it is
/// sent, each within the bounds a member checks: its entry's term raised
/// to the leader's own, a bit of its hash flipped, its index raised by one
/// to an entry the leader has shown committed.
const OFFER_CHANGES: [crate::copy::Forge; 3] = [
    |at, _| at.term = 2,
    |at, _| at.hash.0[3] ^= 0x20,
    |at, _| at.index += 1,
];

/// The fourth review by reading of #1896, finding 1, as a fixed schedule:
/// an offer whose entry contradicts the state it copies. Of three, L leads
/// term 1 with A and M; a file and 4 changes are committed everywhere. M
/// stops while L and A commit through entry 36 and checkpoint twice, the
/// second time at 36, so that L's log no longer reaches M's. Then L and A
/// make 37 durable and L commits it, but A never hears the commit. L starts
/// again and wins term 2 with A's vote, and its appends to A are lost from
/// then on. M starts again; L finds it behind and offers its checkpoint at
/// 36 of term 1, the entry it offers changed by [`OFFER_CHANGES`]`[case]`
/// and its table's digest computed over it (a leader's own mistake, which
/// the digest does not hold against: section 7.1, "Trust"; changed in
/// flight, the digest drops the copy), every page honest. M must refuse the install,
/// its member as it was. Then L is cut off; A and M elect a leader, which
/// must hold 37. Planted (`Plant::OfferUnchecked`, `b413de041`'s install),
/// M installs the state under the offer's entry: with the term raised, A
/// grants M its vote, since (term 2, 36) outranks (1, 37), and M leads
/// without 37; with the hash or the index changed, M holds an installed
/// entry that is not the committed one.
fn offer_against_its_state(plant: Option<Plant>, case: usize) -> Outcome<World> {
    let (l, a, m) = (0, 1, 2);
    let mut w = World::scripted_with(3, plant, 8, (40, 1));
    let election = w.timing.0;
    w.win(l, &[a, m])?;
    w.exchange(l, &[a, m])?;
    w.write(
        l,
        Payload::File(FileEvent::Added {
            name: b"copied".to_vec(),
            flags: 0,
            page0: vec![7; 16],
        }),
    )?;
    w.exchange(l, &[a, m])?;
    let file = w.core_of(l).last().index;
    let change = |w: &mut World, k: u64| -> Outcome {
        assert!(w.nodes[l]
            .member
            .as_mut()
            .unwrap()
            .propose(file, copy_change(k)));
        w.drain(l)
    };
    for k in 0..4 {
        change(&mut w, k)?;
        w.exchange(l, &[a, m])?;
    }
    w.tick_member(l, 1)?;
    w.exchange(l, &[a, m])?;
    // M stops; L and A go on through 36, and checkpoint twice.
    w.nodes[m].member = None;
    w.nodes[m].sim.crash(Fates::KeepAll);
    w.take(|_, f, t| f == m || t == m);
    let more = |w: &mut World, from: u64, to: u64| -> Outcome {
        for k in from..to {
            change(w, k)?;
            w.exchange(l, &[a])?;
        }
        w.tick_member(l, 1)?;
        w.exchange(l, &[a])?;
        w.take(|_, _, t| t == m);
        Ok(())
    };
    more(&mut w, 4, 20)?;
    w.checkpoint(l)?;
    w.checkpoint(a)?;
    more(&mut w, 20, 34)?;
    w.checkpoint(l)?;
    w.checkpoint(a)?;
    let at = w.core_of(l).last().index;
    assert_eq!((at, w.core_of(a).committed()), (36, 36));
    assert!(w.base_of(l) > 6, "L's log still reaches M's");
    // 37: durable on L and A, committed by L alone.
    change(&mut w, 34)?;
    let append = |m: &Message| matches!(m.body, Body::Append { .. });
    let reply = |m: &Message| matches!(m.body, Body::AppendReply { .. });
    assert!(w.one(|x, f, t| f == l && t == a && append(x))?);
    assert!(w.one(|x, f, t| f == a && t == l && reply(x))?);
    w.take(|_, f, t| f == l || t == m);
    assert_eq!(
        (w.core_of(l).committed(), w.core_of(a).committed()),
        (37, 36)
    );
    // L starts again and wins term 2 with A's vote; then nothing of L
    // reaches A.
    w.restart(l)?;
    w.win(l, &[a])?;
    w.take(|_, f, t| f == l && t == a);
    w.split = Some((vec![true, false, true], u64::MAX));
    // M starts again, behind: L offers its checkpoint at 36, changed.
    w.nodes[l]
        .member
        .as_mut()
        .unwrap()
        .store
        .forge_pins(Some(OFFER_CHANGES[case]));
    w.nodes[m].sim.restart();
    w.open(m)?;
    let done = |w: &World| {
        w.nodes[m]
            .member
            .as_ref()
            .is_some_and(|x| !x.store.copy_refusals().is_empty() || x.core.published() >= 36)
    };
    if !w.run_until(40 * election, done)? {
        return Err(w.fail(Check::Settle, "M neither refused nor installed a copy"));
    }
    if plant.is_none() && (w.cov.installs > 0 || w.core_of(m).published() >= 36) {
        return Err(w.fail(
            Check::Installed,
            "M installed a state its offer contradicts",
        ));
    }
    // L is cut off: A and M elect a leader of the two.
    w.split = Some((vec![true, false, false], u64::MAX));
    let elected = |w: &World| {
        [a, m].into_iter().find(|i| {
            w.nodes[*i]
                .member
                .as_ref()
                .is_some_and(|x| x.core.role() == Role::Leader && x.core.term() > 2)
        })
    };
    if !w.run_until(40 * election, |w| elected(w).is_some())? {
        return Err(w.fail(Check::Election, "A and M elected no leader"));
    }
    let leader = elected(&w).unwrap();
    w.check_entry(leader, 37, Check::Completeness, "held by the new leader")?;
    Ok(w)
}

/// [`offer_against_its_state`] in each of its cases, nothing planted: M
/// refuses each copy before its install writes anything, and the leader A
/// and M elect holds 37.
#[test]
fn an_offer_that_contradicts_its_state_is_never_installed_or_elected_on() {
    for case in 0..OFFER_CHANGES.len() {
        let w = offer_against_its_state(None, case).unwrap_or_else(|e| panic!("case {case}: {e}"));
        let refusals = w.nodes[2].member.as_ref().unwrap().store.copy_refusals();
        assert!(
            refusals
                .iter()
                .all(|r| r.contains("the state's own last entry applied")),
            "case {case}: {refusals:?}"
        );
        assert_eq!(w.cov.installs, 0, "case {case}");
    }
}
