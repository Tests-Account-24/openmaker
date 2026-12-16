//! The consensus core (`docs/server-storage.md` section 7.1): Raft with the
//! rules that section adds, as a state machine with no I/O of its own.
//!
//! The core is given ticks of a clock, messages, a leader's client entries
//! and the results of its own log operations. It gives back the operations
//! to perform and the messages to send, in the order they must happen
//! ([`Action`]): a term or a vote is recorded before the answer that
//! depends on it, and an entry is flushed before it is acknowledged or
//! counted. [`Member`] runs a member's actions one at a time, and takes
//! the next input only when all of them are done, so a simulator can stop
//! a member between any two (section 12). A member's store is reached only
//! through [`Member`]: nothing outside it can make the store do what the
//! core did not ask.
//!
//! What the core keeps of the log is the term of each entry after the
//! log's base (the entry before the first one the log holds), the durable
//! entry and the committed position, as the member's store reports them
//! when it opens ([`crate::store::Recovered`]).
//!
//! **Trust** (section 7.1, OpenMaker's rule). Members will authenticate
//! each other. The core does not defend against a member that lies within
//! the protocol, as Raft does not. On any decoded message, from anyone,
//! it never panics, never overflows, never allocates by a number the
//! message gives, and never acts outside what it asked for. Before a
//! message is matched to anything, two things of its envelope count: a
//! start count of its sender higher than the last heard makes a leader
//! forget what it held of that member, and a higher term is taken and
//! recorded (Raft's rule). Everything else of a reply counts only against
//! the request it answers, which the reply names by repeating it
//! ([`Echo`]).
//!
//! **Repair** (section 7.5; section 7.1, "Repair, as built"). A member whose
//! open found a sign that it may have lost what it acknowledged, or whose
//! `state` records it in repair, is fenced ([`Core::repair`]): it casts no
//! vote, grants no pre-vote, does not stand, acknowledges nothing and does
//! not serve, and answers its leader's appends with [`Body::Fenced`]. It
//! still takes and records a higher term. It asks each leader it follows
//! for its required end ([`Body::End`]), records the end the answer gives
//! ([`Body::EndReply`], [`Action::RecordEnd`]) before it stores anything,
//! then stores the leader's log as a follower does without acknowledging
//! it, and leaves repair ([`Action::Leave`]) once its durable log is the
//! log of its term's leader through the required end, by the hash chain.
//! The leader reports it ([`Core::fenced`]), sends it entries once it
//! says it stores them, and counts none of its answers.
//!
//! **State** (section 7.5, "State, as built"). A leader offers a member it
//! reports behind ([`Core::behind`]) a copy of its newest checkpoint,
//! pinned ([`Body::StateOffer`], [`Action::OfferState`]), at each
//! heartbeat, and ends the pin when the member is no longer behind, starts
//! again, or has not asked within the bounds, or when it leaves office. The
//! member takes an offer only from the leader it follows in its term,
//! naming its start, of a state past its published entry, and in repair
//! once its required end is recorded; it asks for what it lacks
//! ([`Body::StateWant`], [`Body::StateGive`]) and installs the copy
//! ([`Action::Install`]); a member in repair leaves on the install when
//! the state reaches its required end. The walk and the install are the
//! store's ([`crate::copy`]).
//!
//! Not built here, and where it will act:
//! - a member whose log does not hold every entry through its marker, or
//!   that has no usable checkpoint, does not open at all
//!   ([#1227](https://github.com/OpenMaker-Dev/openmaker/issues/1227));
//! - the members of section 7.6: [`Config::members`] is the fixed set
//!   given when the cluster is made. The latest `members` entry in the log
//!   would replace it in [`Core::members`], which elections, votes and
//!   counting ask;
//! - sessions and locks in the log (section 7.3), clients (section 7.4)
//!   and checking an operation against the leader's working state before
//!   it is proposed (section 7.2). Until that check exists, proposing is
//!   not offered outside the crate: every member applies what is committed,
//!   and an entry that cannot be applied stops each member that learns it
//!   is committed.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use crate::copy::{Give, Want};
use crate::entry::{Payload, ServerId};
use crate::log::MAX_INDEX;
use crate::state::Repair;
use crate::store::{Fencing, OpenError, Opened, Recovered, Store, View, WriteError};
use crate::sys::Fs;

/// Whether the simulator planted a defect (always false outside tests).
macro_rules! planted {
    ($core:expr, $plant:ident) => {{
        #[cfg(test)]
        let planted = $core.cfg.plant == Some(Plant::$plant);
        #[cfg(not(test))]
        let planted = false;
        planted
    }};
}

/// The highest term a message may carry, far enough below the integer's
/// end that no addition the core makes on a term can overflow. A message
/// past it, or with an index past [`MAX_INDEX`], is malformed and changes
/// nothing; a member whose term reaches it no longer stands.
pub const MAX_TERM: u64 = 1 << 62;

/// The longest election timeout the settings may give, in ticks.
pub const MAX_TICKS: u64 = 1 << 32;

/// A cluster's settings for one member, the same on every member but
/// `me`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub me: ServerId,
    /// The members, this one included: fixed when the cluster is made
    /// (module docs).
    pub members: Vec<ServerId>,
    /// Ticks without hearing from a leader before a follower asks whether
    /// it would win an election, drawn anew each time between this and
    /// twice this. A follower that heard from its leader within this many
    /// ticks refuses to say it would vote for another; a leader that has
    /// not heard from a majority within this many ticks steps down. From 2
    /// to [`MAX_TICKS`], so that members can draw different timeouts.
    pub election: u64,
    /// Ticks between a leader's appends to a follower that has nothing new.
    /// At least 1 and below `election`.
    pub heartbeat: u64,
    /// The most entries one append carries.
    pub batch: u64,
    /// The most payload bytes one append carries, unless it carries a
    /// single entry.
    pub batch_bytes: u64,
    /// The largest payload of an entry: no member proposes, sends or takes
    /// a larger one. At most the log's own limit on every member
    /// (`log::Config::max_payload`, checked when a member opens).
    pub max_entry: u64,
    /// Seeds the drawn election timeouts. A server takes it from the
    /// operating system's randomness, once at its start; the simulator
    /// from its seed.
    pub seed: u64,
    /// A defect planted for the simulator to find (section 12).
    #[cfg(test)]
    pub plant: Option<Plant>,
    /// A fixed schedule's pin, scaled down: the election timeouts a copy
    /// stays open for, in place of [`PIN_TIMEOUTS`].
    #[cfg(test)]
    pub pin_timeouts: Option<u64>,
}

/// The election timeouts a copy stays open for at most (section 7.5, "The
/// pin"; OpenMaker's bound): its leader then ends its pin, and offers again.
pub const PIN_TIMEOUTS: u64 = 64;

impl Config {
    /// Refused settings: members missing or repeated, this member not
    /// among them, timings that leave no room to differ or that overflow,
    /// or appends that cannot carry an entry.
    pub fn check(&self) -> Result<(), &'static str> {
        let unique: BTreeSet<&ServerId> = self.members.iter().collect();
        if self.members.is_empty() || unique.len() != self.members.len() {
            return Err("the members are missing or repeated");
        }
        if !unique.contains(&self.me) {
            return Err("this member is not among the members");
        }
        if !(2..=MAX_TICKS).contains(&self.election) {
            return Err("the election timeout must be from 2 ticks to 2^32");
        }
        if self.heartbeat == 0 || self.heartbeat >= self.election {
            return Err("the heartbeat must be at least 1 tick and below the election timeout");
        }
        if self.batch == 0 || self.batch_bytes == 0 || self.max_entry == 0 {
            return Err("an append must be able to carry an entry");
        }
        Ok(())
    }
}

/// The defects the simulator's checks must find (section 12), each the
/// breach of one rule of section 7.1.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Plant {
    /// A vote is answered before the term and vote are recorded.
    VoteUnflushed,
    /// The leader commits an entry of an earlier term by counting copies.
    CountOlderTerm,
    /// A follower records the leader's committed position bounded by its
    /// own last entry, not by the last it checked against the leader's.
    CommitUnchecked,
    /// A follower cuts from the entry before the first that differs: the
    /// entry the leader checked, which can be its committed position.
    CutAtChecked,
    /// A follower publishes what is durable, not what is committed.
    PublishDurable,
    /// A leader counts a success whatever term and start of its own the
    /// success repeats.
    CountStaleSuccess,
    /// A leader counts a success past what it sent the follower.
    CountPastSent,
    /// A follower answers an append without recording the leader's term.
    AppendTermUnsaved,
    /// A vote is granted without the up-to-date check (the pre-vote still
    /// checks).
    VoteNoUpToDate,
    /// Vote and pre-vote compare only the last index of the logs.
    VoteLastIndexOnly,
    /// Vote and pre-vote compare only the last term of the logs.
    VoteLastTermOnly,
    /// The term is recorded with a vote but not the vote: a restart
    /// forgets it.
    VoteForgotten,
    /// A follower acknowledges an append before its flush.
    AckBeforeFlush,
    /// A follower acknowledges its last entry, not the last the append
    /// checked.
    AckLastEntry,
    /// A follower publishes as far as the leader's committed position, not
    /// the one it records (and its store's bound goes too).
    PublishLeaderCommitted,
    /// A leader serves before its `empty` entry is committed and published.
    ServeBeforeEmpty,
    /// While appends follow one another, a refusal counts only when it
    /// answers the last append sent (round 2's rule, which can leave a
    /// follower behind for as long as writes go on).
    RefusalLatestOnly,
    /// A new leader opens its term with an ordinary entry in place of its
    /// `empty` one, which would have discarded the groups left open.
    OpenWithoutEmpty,
    /// A member that stands does not restart its election timer: the
    /// pre-vote and the vote must both finish within one timeout.
    StandWithoutRestart,
    /// The leader keeps a follower blocked when the follower starts again
    /// (with a larger limit).
    BlockedKeptAcrossRestart,
    /// The leader takes a size refusal of an entry the follower has
    /// acknowledged.
    SizeRefusalAtMatched,
    /// A fenced member grants a vote by the ordinary rules.
    FenceGrantsVote,
    /// A fenced member grants a pre-vote by the ordinary rules.
    FenceGrantsPreVote,
    /// A fenced member takes its leader's entries and acknowledges them, as
    /// any follower does.
    FenceAcknowledges,
    /// A fenced member stands for election when its timer runs out.
    FenceStands,
    /// A fenced member that leads serves.
    FenceServes,
    /// No fence at all (before part 2): a member's open that passed over a
    /// copy of `state` and found no whole batch after the marker records the
    /// possible loss as a single server does and goes on; an unreadable end
    /// fails the open.
    Unfenced,
    /// A sign fences the start that found it, but its record is written only
    /// after the start's first answer to another member has gone out, not
    /// before it.
    RepairAfterAnswer,
    /// A start that finds no sign clears the repair record.
    RepairClearedByRestart,
    /// A passed-over copy with no whole batch after the marker has its mark
    /// removed with no record and no fence: neither moved over a whole
    /// batch nor recorded in repair.
    MarkUnsettled,
    /// An unreadable end fences the start that found it, and is never
    /// recorded.
    UnreadableUnrecorded,
    /// A leader counts a fenced member's answer as hearing from it, and a
    /// member it reports in repair toward staying in office, so that fenced
    /// members keep it in office though it cannot commit.
    FencedKeepsLeader,
    /// A member in repair takes a leader's answer of a term below its own.
    EndOfEarlierTerm,
    /// A member in repair takes an answer to a request of an earlier start.
    EndOfEarlierStart,
    /// A member in repair records the required end an answer gave only
    /// after the flush of the entries it stores next.
    EndRecordedLate,
    /// A restart lowers a known required end to the marker's index.
    EndLoweredByRestart,
    /// A known required end is not replaced when the leader's log ends
    /// before it.
    EndNotReplaced,
    /// A member in repair leaves once its appended log reaches its required
    /// end, before it is durable (and its store does not refuse it).
    LeaveUndurable,
    /// A member in repair leaves once its durable log reaches its required
    /// end, with nothing of it checked against the leader.
    LeaveUnchecked,
    /// What a member in repair checked against a leader still counts after
    /// it learned a higher term.
    LeaveCheckedEarlierTerm,
    /// A member that leaves repair sends the acknowledgement that follows
    /// before the clearing of its record has run.
    AckBeforeClearing,
    /// A leader counts what a member in repair says it stored as an
    /// acknowledgement.
    StoredCounted,
    /// A term or a vote recorded alone is written to one slot of `state`,
    /// as a marker advance is.
    TermOneSlot,
    /// A member in repair leaves while its log still ends at a place it
    /// could not read, and so takes no append.
    LeaveUnreadable,
    /// An answer whose check point the member cannot compare still counts
    /// as its term's answer: the member asks no more in that term.
    UncomparedAnswerCounts,
    /// A member takes a copy of a state offered by a leader of an earlier
    /// term than its own (section 7.5, "State, as built").
    StateOfEarlierTerm,
    /// A copy is installed before every page of it is taken.
    InstalledPartWay,
    /// A page of a copy is taken without its hash compared with the one its
    /// parent names.
    PageHashUnchecked,
    /// A member not in repair takes a copy of a state older than the one it
    /// has published.
    InstallOlderThanPublished,
    /// An install keeps the log although it does not hold the installed
    /// entry.
    LogKeptAcrossInstall,
    /// An install that discards the log leaves the marker where it was.
    MarkerNotMoved,
    /// A leader's pin of the state it offers ends as soon as it is offered.
    PinReleasedEarly,
    /// A leader's pins never end.
    PinNeverReleased,
    /// A member in repair leaves on an install of a state before its
    /// required end.
    LeaveByStateBeforeEnd,
    /// A member in repair keeps its copy across a higher term and leaves on
    /// its install, a state of an earlier term's leader.
    LeaveByStateEarlierTerm,
    /// A member in repair that leaves on an install acknowledges the next
    /// append before its clearing runs.
    AckBeforeStateClearing,
    /// An install records nothing in `state` before its checkpoint, so an
    /// open after a crash cannot tell that it was under way.
    InstallUnrecorded,
    /// An open finishes an install by the shape of the disk, with no
    /// record: the newest checkpoint past the marker, and the log not
    /// holding its entry.
    InstallFinishedByShape,
    /// The log is kept across an install whenever it reaches the state's
    /// index, whatever entry it holds there.
    LogKeptByIndex,
    /// A copy dropped keeps the pages it took held.
    CopyPagesKept,
    /// A leader's pin has no bound on its age: a member that keeps asking
    /// holds it, and the leader's log, for good.
    PinAgeless,
    /// A page the member keeps under the copy is taken without reading and
    /// checking it.
    KeptUnchecked,
    /// A new copy of the state a member is copying, from the same leader,
    /// begins again from nothing.
    CopyNotContinued,
    /// A member takes an offer of a state past every committed position its
    /// leader has sent it.
    OfferUnbounded,
    /// A member's copy takes pages past the count the offer declared.
    CopyUncapped,
    /// A member keeps a copy while it publishes short of the copy's state:
    /// dropped only once its publishing reaches it (round 1's rule), though
    /// its store installs a copy only over the version it began on.
    CopyKeptWhilePublishing,
    /// The install's record left in `state` when the install fails before
    /// its checkpoint.
    RecordLeftOnFailure,
    /// The install's checkpoint number left free for the member's own next
    /// checkpoint, and the record left on a failed install.
    InstallNumberShared,
    /// A copy is installed without comparing its state's own last entry
    /// applied with the entry the offer named.
    OfferUnchecked,
    /// A copy is installed without comparing its table of trees with the
    /// trees its store tree accounts for.
    TableUnchecked,
    /// A copy's table is taken without comparing its digest with the one
    /// the offer gave.
    DigestUnchecked,
    /// A copy that goes on under a new offer of the same state asks for the
    /// rows it took again, from the first, and compares them (round 4's
    /// rule, `d85fb9bcb`): a table that takes longer than a pin to give is
    /// never got past.
    RowsComparedAgain,
}

/// How a member's open keeps the fence, by the planted defect.
fn fencing(cfg: &Config) -> Fencing {
    #[cfg(test)]
    {
        match cfg.plant {
            Some(Plant::Unfenced) => Fencing::Unfenced,
            Some(Plant::RepairAfterAnswer) => Fencing::AfterAnswer,
            Some(Plant::RepairClearedByRestart) => Fencing::ClearedByRestart,
            Some(Plant::MarkUnsettled) => Fencing::MarkUnsettled,
            Some(Plant::UnreadableUnrecorded) => Fencing::UnreadableUnrecorded,
            Some(Plant::EndLoweredByRestart) => Fencing::EndLoweredByRestart,
            Some(Plant::InstallFinishedByShape) => Fencing::InstallByShape,
            _ => Fencing::Kept,
        }
    }
    #[cfg(not(test))]
    {
        let _ = cfg;
        Fencing::Kept
    }
}

/// An entry's place: its index and term. Raft compares logs by their last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pos {
    pub index: u64,
    pub term: u64,
}

impl Pos {
    /// Raft's rule: a log ending at `self` is at least as up to date as
    /// one ending at `other` when its last term is higher, or the same and
    /// it is at least as long.
    pub fn at_least(&self, other: &Pos) -> bool {
        (self.term, self.index) >= (other.term, other.index)
    }

    fn bounded(&self) -> bool {
        self.index <= MAX_INDEX && self.term <= MAX_TERM
    }
}

/// An entry as it travels between members, as the log holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wire {
    pub index: u64,
    pub term: u64,
    pub kind: u16,
    pub file: u64,
    pub payload: Vec<u8>,
    pub hash: [u8; 32],
}

/// A message between members. Every message carries its sender's term and
/// start count (section 7.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub from: ServerId,
    pub to: ServerId,
    pub term: u64,
    pub start: u64,
    pub body: Body,
}

/// What a reply repeats of the append it answers: the leader's term and
/// start count as the append gave them, and the entry its consistency
/// check named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Echo {
    pub term: u64,
    pub start: u64,
    pub prev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// Would you vote for me in term `round`, the sender's term plus one,
    /// which it has not taken? Its durable log ends at `last`.
    PreVote {
        round: u64,
        last: Pos,
    },
    PreVoteReply {
        round: u64,
        granted: bool,
    },
    /// Vote for me in this term; my durable log ends at `last`.
    Vote {
        last: Pos,
    },
    VoteReply {
        granted: bool,
    },
    /// The leader's entries after `prev`, and its committed position.
    Append {
        prev: Pos,
        entries: Vec<Wire>,
        committed: u64,
    },
    /// The answer to the append `echo` names. `matched`: the last entry
    /// that append checked, which matches the leader's log and which the
    /// sender's marker covered when it sent this. `None` when the entry at
    /// `echo.prev` did not match: the leader tries again after `hint`.
    AppendReply {
        echo: Echo,
        matched: Option<u64>,
        hint: u64,
    },
    /// The append `echo` names carried entry `index`, of `size` payload
    /// bytes, past the largest entry this member takes (`limit`, its
    /// [`Config::max_entry`]): it took nothing of it.
    AppendTooLarge {
        echo: Echo,
        index: u64,
        size: u64,
        limit: u64,
    },
    /// The append `echo` names reached a member in repair (section 7.5),
    /// which acknowledges nothing until it leaves repair. `found`: `None`
    /// when it took nothing of the append (its required end not yet known);
    /// otherwise what the append's consistency check found, as
    /// [`Body::AppendReply`] gives it, which counts for nothing.
    Fenced {
        echo: Echo,
        found: Option<Finding>,
    },
    /// A member in repair asks its leader for its required end (section
    /// 7.5), its start count in the envelope: `at` is `None` while that end
    /// is not yet known, otherwise the later of its required end and its
    /// log's base, the entry it asks the leader for.
    End {
        at: Option<u64>,
    },
    /// The leader's answer to the request of the member's start `start`:
    /// `last`, its last durable entry; `at` and `hash`, its entry at the
    /// index asked, held within its log (its base when that index is
    /// retired, its last durable entry when its log ends before it or none
    /// was asked).
    EndReply {
        start: u64,
        last: u64,
        at: Pos,
        hash: [u8; 32],
    },
    /// The leader offers the member's start `start` a copy of its state
    /// (section 7.5, "State, as built"): copy `copy`, the state at entry
    /// `at` with its `hash`, in tree format `format`, of `trees` trees and
    /// at most `pages` pages, its table's digest `digest`
    /// ([`crate::copy::table_digest`]).
    StateOffer {
        start: u64,
        copy: u64,
        at: Pos,
        hash: [u8; 32],
        format: u8,
        trees: u32,
        pages: u64,
        digest: [u8; 32],
    },
    /// The member asks for what it lacks of copy `copy`.
    StateWant {
        copy: u64,
        want: Want,
    },
    /// The leader gives what a request of copy `copy` asked.
    StateGive {
        copy: u64,
        give: Give,
    },
}

/// What an append's consistency check found at a member in repair: the
/// last entry the append checked, which the member now holds durable, or,
/// `None`, where to try next (`hint`), as [`Body::AppendReply`] says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finding {
    pub matched: Option<u64>,
    pub hint: u64,
}

/// An entry a follower refused for its size: its index, its payload's size
/// and the largest the follower takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Oversize {
    pub index: u64,
    pub size: u64,
    pub limit: u64,
}

impl Body {
    /// Whether every term and index the body gives is within bounds.
    fn bounded(&self) -> bool {
        match self {
            Body::PreVote { round, last } => *round <= MAX_TERM && last.bounded(),
            Body::PreVoteReply { round, .. } => *round <= MAX_TERM,
            Body::Vote { last } => last.bounded(),
            Body::VoteReply { .. } => true,
            Body::Append {
                prev,
                entries,
                committed,
            } => {
                prev.bounded()
                    && *committed <= MAX_INDEX
                    && entries
                        .iter()
                        .all(|e| e.index <= MAX_INDEX && e.term <= MAX_TERM)
            }
            Body::AppendReply {
                echo,
                matched,
                hint,
            } => {
                echo.term <= MAX_TERM
                    && echo.prev <= MAX_INDEX
                    && matched.is_none_or(|m| m <= MAX_INDEX)
                    && *hint <= MAX_INDEX
            }
            Body::AppendTooLarge { echo, index, .. } => {
                echo.term <= MAX_TERM && echo.prev <= MAX_INDEX && *index <= MAX_INDEX
            }
            Body::Fenced { echo, found } => {
                echo.term <= MAX_TERM
                    && echo.prev <= MAX_INDEX
                    && found.is_none_or(|c| {
                        c.matched.is_none_or(|m| m <= MAX_INDEX) && c.hint <= MAX_INDEX
                    })
            }
            Body::End { at } => at.is_none_or(|a| a <= MAX_INDEX),
            Body::EndReply { last, at, .. } => *last <= MAX_INDEX && at.bounded(),
            Body::StateOffer { at, trees, .. } => {
                at.bounded() && *trees as usize <= crate::pagefile::MAX_TREES
            }
            Body::StateWant { want, .. } => want.bounded(),
            Body::StateGive { give, .. } => give.bounded(),
        }
    }
}

/// What the core asks of its member, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Record the term and the vote in `state`, both copies flushed.
    SaveTerm {
        term: u64,
        vote: Option<ServerId>,
    },
    /// Record `committed`, which confirms a committed position for this
    /// start, then cut the log from `from`.
    Cut {
        committed: u64,
        from: u64,
    },
    /// Append the leader's entries.
    Append(Vec<Wire>),
    /// Append the leader's own entry in `term`.
    Propose {
        term: u64,
        file: u64,
        payload: Payload,
    },
    /// Flush the open batch, recording `committed` in the marker; then
    /// report the durable entry ([`Core::flushed`]).
    Flush {
        committed: u64,
    },
    /// Record the committed position `committed` alone: the leader's.
    Committed(u64),
    /// Apply and publish the committed entries through this one; then
    /// report how far ([`Core::published_to`]).
    Publish(u64),
    Send(Message),
    /// Record `end` as the required end of the repair in force, both
    /// slots of `state` flushed (section 7.5).
    RecordEnd(u64),
    /// Compare the log's durable entry at `at` with `hash`, a leader's
    /// answer's of term `term`; then report it when equal
    /// ([`Core::compared`]).
    Compare {
        term: u64,
        at: Pos,
        hash: [u8; 32],
    },
    /// Clear the repair record, both slots of `state` flushed: the member
    /// leaves repair (section 7.5).
    Leave,
    /// Answer the request for a required end of `to`'s start `asked`
    /// ([`Body::EndReply`]): the last durable entry, and the entry at `at`
    /// held within the log, with its hash.
    SendEnd {
        to: ServerId,
        term: u64,
        start: u64,
        asked: u64,
        at: Option<u64>,
    },
    /// Pin the newest checkpoint for copy `copy` of member `to`'s start
    /// `member_start`, or keep the one pinned for it, and offer it
    /// ([`Body::StateOffer`]); nothing when none can be pinned.
    OfferState {
        to: ServerId,
        term: u64,
        start: u64,
        copy: u64,
        member_start: u64,
    },
    /// Answer `to`'s request of copy `copy` from the state pinned for it
    /// ([`Body::StateGive`]).
    GiveState {
        to: ServerId,
        term: u64,
        start: u64,
        copy: u64,
        want: Want,
    },
    /// End the copy pinned for that member, or for every member.
    Unpin(Option<ServerId>),
    /// Begin a copy of the state at `at`, with `hash`, of `trees` trees
    /// whose table has the digest `digest`, and at most `pages` pages,
    /// replacing any other; then report it ([`Core::copy_begun`]).
    BeginCopy {
        at: Pos,
        hash: [u8; 32],
        trees: u32,
        pages: u64,
        digest: [u8; 32],
    },
    /// Planted (`Plant::RowsComparedAgain`): go on with the copy under a
    /// new offer of the same state, asking for the rows it took again and
    /// comparing them.
    #[cfg(test)]
    ContinueCopy,
    /// Ask `to` for what copy `copy` lacks ([`Body::StateWant`]).
    WantState {
        to: ServerId,
        term: u64,
        start: u64,
        copy: u64,
    },
    /// Take what an answer gives into the copy; then report it
    /// ([`Core::state_taken`]).
    TakeState(Give),
    /// Install the complete copy; then report it ([`Core::installed`]).
    Install,
    /// Drop the copy: what it took is given back.
    DropCopy,
    /// Send `to` the durable entries from `first`, at most through `last`
    /// and within `batch_bytes`, none past `max_entry`, after `prev`, as
    /// [`Body::Append`] (none when `last < first`: a heartbeat); then
    /// report the last entry sent ([`Core::sent`]).
    SendAppend {
        to: ServerId,
        term: u64,
        start: u64,
        prev: Pos,
        first: u64,
        last: u64,
        committed: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Follower,
    /// Asking whether it would win an election (section 7.1), its term
    /// unchanged.
    PreCandidate,
    Candidate,
    Leader,
}

/// What a leader knows of a follower, in its term and since the start of
/// the follower it last heard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Progress {
    /// The next entry to send.
    next: u64,
    /// The last entry the follower acknowledged.
    matched: u64,
    /// The highest entry any append to it named or carried: what an
    /// append can have checked, so a success counts no further and a reply
    /// names no later entry.
    sent: u64,
    /// The highest entry any append to it carried: a size refusal names no
    /// later entry.
    carried: u64,
    /// The entry the last append sent to it named.
    probe: Option<u64>,
    /// Whether it is probed (section 7.1): after a refusal, or before the
    /// leader heard a success from it, one probe position at a time
    /// without moving `next` on: each heartbeat sends an append naming
    /// `next - 1` again, carrying what the log holds from there, and only
    /// the refusal of that position moves it. The core does not bound how
    /// many of those are unanswered. A success that reaches the probe's
    /// entry ends it. Otherwise appends follow one another (replicating),
    /// and a refusal of any of them puts the follower back to probing.
    probing: bool,
    /// An entry it refused for its size: nothing more is sent to it but
    /// empty heartbeats until it starts again.
    blocked: Option<Oversize>,
    /// It answered as a member in repair ([`Body::Fenced`]), and has not
    /// acknowledged an entry since: reported across its restarts, sent
    /// only empty heartbeats unless it `stores`, and not counted toward
    /// staying in office.
    fenced: bool,
    /// Reported in repair, its last answer said what the append's check
    /// found: it stores the leader's entries, which are sent to it as to
    /// any follower.
    stores: bool,
    /// The last entry the follower said it holds: by an acknowledgement, or
    /// by a member in repair's answer, which counts for nothing else. The
    /// next entry sent never goes back before it.
    held: u64,
    /// It acknowledged an entry in this start: it is out of repair for the
    /// rest of the start, and a `Fenced` of the start is old.
    acked: bool,
    /// What the leader had sent the follower before its start count last
    /// rose, kept until the leader sends it an append: a `Fenced` that
    /// answers an append sent before the restart is tested against it.
    before_rise: Option<u64>,
    /// The leader's tick when the follower last answered: a new leader
    /// takes every follower as heard when it begins.
    heard_at: u64,
    /// The copy of the leader's state offered to it, while it is behind.
    copy: Option<CopyOut>,
}

/// A copy of its state a leader offered a member (section 7.5, "State, as
/// built").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CopyOut {
    copy: u64,
    /// The member's start the copy is for.
    start: u64,
    /// The leader's ticks when it was offered, and when the member last
    /// asked for it.
    opened: u64,
    heard: u64,
}

/// A copy of its leader's state a member takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyIn {
    pub leader: ServerId,
    pub term: u64,
    /// The leader's start count.
    pub leader_start: u64,
    pub copy: u64,
    pub at: Pos,
    pub hash: [u8; 32],
    /// The number of trees the offer gave.
    pub trees: u32,
    /// The digest of the state's table the offer gave.
    pub digest: [u8; 32],
    /// Its clock when it last asked, or was last answered.
    asked: u64,
    /// Every page is taken: it is installed once nothing is pending.
    complete: bool,
}

impl Progress {
    fn new(next: u64, now: u64) -> Progress {
        Progress {
            next,
            matched: 0,
            sent: 0,
            carried: 0,
            probe: None,
            probing: true,
            blocked: None,
            fenced: false,
            stores: false,
            held: 0,
            acked: false,
            before_rise: None,
            heard_at: now,
            copy: None,
        }
    }
}

/// A follower's acknowledgement waiting for its flush.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending {
    leader: ServerId,
    /// The leader's committed position the append gave.
    given: u64,
    /// Whether the answer went before the flush (a planted defect).
    answered: bool,
    /// The follower's term when it took the append.
    term: u64,
    echo: Echo,
    /// The last entry checked against the leader's log.
    checked: u64,
}

/// The consensus core of one member (module docs).
#[derive(Clone, Debug)]
pub struct Core {
    cfg: Config,
    start: u64,
    term: u64,
    vote: Option<ServerId>,
    /// The term and vote `state` holds, as far as the actions given say.
    saved: (u64, Option<ServerId>),
    base: Pos,
    terms: Vec<u64>,
    durable: u64,
    committed: u64,
    published: u64,
    role: Role,
    leader: Option<ServerId>,
    elapsed: u64,
    timeout: u64,
    beat: u64,
    /// The leader's ticks since it began to lead.
    ticks: u64,
    grants: BTreeSet<ServerId>,
    progress: BTreeMap<ServerId, Progress>,
    /// The highest start count heard from each member.
    starts: BTreeMap<ServerId, u64>,
    /// The leader's `empty` entry of its term.
    empty: u64,
    /// The leader's base when it took office: no append of its term named
    /// an entry before it (the base only moves on).
    floor: u64,
    pending: Option<Pending>,
    behind: BTreeSet<ServerId>,
    /// This member is in repair, and so fenced (section 7.5): what its
    /// open left in force, its required end as an answer gave it since,
    /// until it leaves.
    repair: Option<Repair>,
    /// The term of the leader's answer this member in repair took, in this
    /// start: it asks the leader of its term until it has one.
    answered: Option<u64>,
    /// Its log through this index is the log of the leader of this term,
    /// by the hash chain: entries appended from that leader in that term,
    /// or that leader's answer compared equal (section 7.5, leaving).
    chain: Option<(u64, u64)>,
    /// The log ends at a place it could not read (section 6.3): it takes
    /// no entry until a cut gives up what may follow.
    unreadable: bool,
    /// Planted (`Plant::EndRecordedLate`): the required end taken is
    /// recorded after the next flush.
    #[cfg(test)]
    late_end: bool,
    /// Planted (`Plant::AckBeforeStateClearing`): the clearing an install
    /// asked for, held until after the next acknowledgement.
    #[cfg(test)]
    late_leave: Vec<Action>,
    /// The copies a leader offered, counted: the next one's number.
    copies: u64,
    /// The leader asked for a pin since it last ended them all.
    pinning: bool,
    /// Ticks taken, in every role.
    clock: u64,
    /// The copy of its leader's state this member takes.
    receiving: Option<CopyIn>,
    /// The leader of a term and the highest committed position it has sent
    /// this member in its appends: no state it offers lies past it.
    shown: Option<(ServerId, u64, u64)>,
    rng: u64,
}

impl Core {
    /// The core of a member that opened with `rec`; refused when the
    /// settings are ([`Config::check`]).
    pub fn new(cfg: Config, rec: &Recovered) -> Result<Core, &'static str> {
        cfg.check()?;
        let held = u64::try_from(rec.terms.len()).map_err(|_| "the log is too long")?;
        let durable = rec
            .base
            .index
            .checked_add(held)
            .ok_or("the log is too long")?;
        // The whole id, the seed and the start count, mixed.
        let (a, b) = cfg.me.split_at(8);
        let id = u64::from_le_bytes(a.try_into().expect("8 bytes"))
            ^ mix(u64::from_le_bytes(b.try_into().expect("8 bytes")));
        let mut rng = mix(cfg.seed ^ mix(id ^ mix(rec.start_count)));
        let timeout = draw(&mut rng, cfg.election);
        Ok(Core {
            start: rec.start_count,
            term: rec.term,
            vote: rec.vote,
            saved: (rec.term, rec.vote),
            base: rec.base,
            terms: rec.terms.clone(),
            durable,
            committed: rec.committed,
            published: rec.published,
            role: Role::Follower,
            leader: None,
            elapsed: 0,
            timeout,
            beat: 0,
            ticks: 0,
            grants: BTreeSet::new(),
            progress: BTreeMap::new(),
            starts: BTreeMap::new(),
            empty: 0,
            floor: 0,
            pending: None,
            behind: BTreeSet::new(),
            repair: rec.repair,
            answered: None,
            chain: None,
            unreadable: rec.unreadable,
            #[cfg(test)]
            late_end: false,
            #[cfg(test)]
            late_leave: Vec::new(),
            copies: 0,
            pinning: false,
            clock: 0,
            receiving: None,
            shown: None,
            rng,
            cfg,
        })
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn term(&self) -> u64 {
        self.term
    }

    pub fn vote(&self) -> Option<ServerId> {
        self.vote
    }

    pub fn leader(&self) -> Option<ServerId> {
        self.leader
    }

    pub fn me(&self) -> ServerId {
        self.cfg.me
    }

    /// This start's count, which every message carries.
    pub fn start(&self) -> u64 {
        self.start
    }

    /// The last entry of the log, appended, durable or not.
    pub fn last(&self) -> Pos {
        Pos {
            index: self.base.index + self.terms.len() as u64,
            term: self.terms.last().copied().unwrap_or(self.base.term),
        }
    }

    /// The durable entry.
    pub fn durable(&self) -> Pos {
        Pos {
            index: self.durable,
            term: self.term_at(self.durable).unwrap_or(0),
        }
    }

    /// The entry before the first one the log holds.
    pub fn base(&self) -> Pos {
        self.base
    }

    /// The last entry known to be committed.
    pub fn committed(&self) -> u64 {
        self.committed
    }

    pub fn published(&self) -> u64 {
        self.published
    }

    /// The members elections and counting ask about. Section 7.6's
    /// `members` entries will set them; they are fixed now (module docs).
    pub fn members(&self) -> &[ServerId] {
        &self.cfg.members
    }

    /// Whether this member leads and may answer clients: its `empty`
    /// entry committed and published (section 7.1), and it is not fenced
    /// (section 7.5; a fenced member never leads anyway).
    pub fn serving(&self) -> bool {
        let fenced = self.repair.is_some() && !planted!(self, FenceServes);
        if planted!(self, ServeBeforeEmpty) {
            return self.role == Role::Leader && !fenced;
        }
        self.role == Role::Leader
            && self.committed >= self.empty
            && self.published >= self.empty
            && !fenced
    }

    /// Whether this member is in repair, and so fenced (section 7.5), and
    /// its required end (`None` inside while not yet known): it casts no
    /// vote, grants no pre-vote, does not stand, acknowledges nothing and
    /// does not serve. Whatever runs the member reports it.
    pub fn repair(&self) -> Option<Repair> {
        self.repair
    }

    /// The followers that answered the leader as members in repair
    /// ([`Body::Fenced`]), until they acknowledge an entry (a restart ends
    /// no repair): they count neither for a commit nor toward staying in
    /// office, and are sent entries only once they say they store them.
    /// Whatever drives the cluster reports them.
    pub fn fenced(&self) -> Vec<ServerId> {
        self.progress
            .iter()
            .filter(|(_, p)| p.fenced)
            .map(|(id, _)| *id)
            .collect()
    }

    /// The followers the leader's log no longer reaches back for: a probe
    /// at its base was refused. Each is offered a copy of the leader's
    /// state at every heartbeat (section 7.5). A follower that refused an
    /// entry for its size is [`Core::blocked`] instead.
    pub fn behind(&self) -> &BTreeSet<ServerId> {
        &self.behind
    }

    /// The followers that refused an entry for its size, with the entry: a
    /// member given a lower [`Config::max_entry`] than the leader's log
    /// needs. Nothing more is sent to them but empty heartbeats until they
    /// start again.
    pub fn blocked(&self) -> Vec<(ServerId, Oversize)> {
        self.progress
            .iter()
            .filter_map(|(id, p)| p.blocked.map(|b| (*id, b)))
            .collect()
    }

    /// The term of the entry at `index`, when the log knows it.
    pub fn term_at(&self, index: u64) -> Option<u64> {
        if index == self.base.index {
            return Some(self.base.term);
        }
        let k = index.checked_sub(self.base.index)?.checked_sub(1)?;
        self.terms.get(usize::try_from(k).ok()?).copied()
    }

    /// Raft's up-to-date rule against this member's durable log, and never
    /// a log that ends before its committed position.
    fn up_to_date(&self, last: &Pos) -> bool {
        let durable = self.durable();
        let ok = if planted!(self, VoteLastIndexOnly) {
            last.index >= durable.index
        } else if planted!(self, VoteLastTermOnly) {
            last.term >= durable.term
        } else {
            last.at_least(&durable)
        };
        ok && last.index >= self.committed
    }

    fn majority(&self) -> usize {
        self.members().len() / 2 + 1
    }

    fn others(&self) -> Vec<ServerId> {
        self.members()
            .iter()
            .copied()
            .filter(|m| *m != self.cfg.me)
            .collect()
    }

    fn send(&self, out: &mut Vec<Action>, to: ServerId, body: Body) {
        out.push(Action::Send(Message {
            from: self.cfg.me,
            to,
            term: self.term,
            start: self.start,
            body,
        }));
    }

    /// The term and vote recorded, before what follows (section 7.1).
    fn persist(&mut self, out: &mut Vec<Action>) {
        if self.saved != (self.term, self.vote) {
            self.saved = (self.term, self.vote);
            out.push(Action::SaveTerm {
                term: self.term,
                vote: self.vote,
            });
        }
    }

    /// A higher term seen: follow, with no vote in it yet.
    fn see_term(&mut self, term: u64) {
        if term > self.term {
            self.term = term;
            self.vote = None;
            self.follow(None);
        }
    }

    fn follow(&mut self, leader: Option<ServerId>) {
        self.role = Role::Follower;
        self.leader = leader;
        self.grants.clear();
        self.progress.clear();
        self.behind.clear();
    }

    /// A tick of the clock.
    pub fn tick(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        self.clock = self.clock.saturating_add(1);
        self.tick_in(&mut out);
        self.copies_due(&mut out);
        self.copies_held(&mut out);
        out
    }

    /// The election timeouts a copy stays open for ([`PIN_TIMEOUTS`]).
    fn pin_timeouts(&self) -> u64 {
        #[cfg(test)]
        if let Some(n) = self.cfg.pin_timeouts {
            return n;
        }
        PIN_TIMEOUTS
    }

    fn tick_in(&mut self, out: &mut Vec<Action>) {
        let out = &mut *out;
        if self.role == Role::Leader {
            self.beat = self.beat.saturating_add(1);
            self.ticks = self.ticks.saturating_add(1);
            // A leader that has not heard from a majority within an
            // election timeout steps down. A member it reports in repair
            // does not count, whenever it was last heard: it could elect no
            // other leader (section 7.1, "Repair, as built").
            let (now, election) = (self.ticks, self.cfg.election);
            let counts_fenced = planted!(self, FencedKeepsLeader);
            let heard = self
                .progress
                .values()
                .filter(|p| (!p.fenced || counts_fenced) && now - p.heard_at < election)
                .count()
                + 1;
            if heard < self.majority() {
                self.follow(None);
                self.elapsed = 0;
                return;
            }
            // A copy ends when its member has not asked for it within two
            // election timeouts, or once it has been open for 64
            // (OpenMaker's bounds, section 7.5): no member holds the
            // leader's pin, and with it its space and log, for longer.
            let ended: Vec<ServerId> = self
                .progress
                .iter()
                .filter(|(_, p)| {
                    p.copy.is_some_and(|c| {
                        let aged = now - c.opened >= self.pin_timeouts().saturating_mul(election)
                            && !planted!(self, PinAgeless);
                        now - c.heard >= 2 * election || aged
                    })
                })
                .map(|(id, _)| *id)
                .collect();
            for to in ended {
                self.end_copy(out, to);
            }
            if self.beat >= self.cfg.heartbeat {
                self.beat = 0;
                for to in self.others() {
                    self.replicate(out, to, true);
                }
            }
            return;
        }
        self.elapsed = self.elapsed.saturating_add(1);
        if self.elapsed >= self.timeout {
            self.elapsed = 0;
            self.timeout = draw(&mut self.rng, self.cfg.election);
            self.pre_vote(out);
        }
    }

    /// Asks the others whether they would vote for it (section 7.1), its
    /// term unchanged. It does not stand when its log ends before its
    /// committed position, or at the highest term.
    fn pre_vote(&mut self, out: &mut Vec<Action>) {
        if self.durable < self.committed || self.term >= MAX_TERM {
            return;
        }
        // A fenced member does not stand (section 7.5).
        if self.repair.is_some() && !planted!(self, FenceStands) {
            return;
        }
        let round = self.term + 1;
        self.role = Role::PreCandidate;
        self.leader = None;
        self.grants = BTreeSet::from([self.cfg.me]);
        if self.grants.len() >= self.majority() {
            self.stand(out);
            return;
        }
        let last = self.durable();
        for to in self.others() {
            self.send(out, to, Body::PreVote { round, last });
        }
    }

    /// Stands for election in the next term, its vote for itself recorded
    /// first.
    fn stand(&mut self, out: &mut Vec<Action>) {
        if self.term >= MAX_TERM {
            return;
        }
        self.term += 1;
        self.vote = Some(self.cfg.me);
        self.role = Role::Candidate;
        self.leader = None;
        self.grants = BTreeSet::from([self.cfg.me]);
        // A full timeout for the vote, as Raft's candidate has: the
        // pre-vote used the one drawn when it began.
        if !planted!(self, StandWithoutRestart) {
            self.elapsed = 0;
            self.timeout = draw(&mut self.rng, self.cfg.election);
        }
        self.persist(out);
        if self.grants.len() >= self.majority() {
            self.lead(out);
            return;
        }
        let last = self.durable();
        for to in self.others() {
            self.send(out, to, Body::Vote { last });
        }
    }

    /// Leads its term: its first entry is `empty` (section 7.1).
    fn lead(&mut self, out: &mut Vec<Action>) {
        self.role = Role::Leader;
        self.leader = Some(self.cfg.me);
        self.beat = 0;
        self.ticks = 0;
        let next = self.last().index + 1;
        self.progress = self
            .others()
            .into_iter()
            .map(|m| (m, Progress::new(next, 0)))
            .collect();
        self.behind.clear();
        self.floor = self.base.index;
        self.terms.push(self.term);
        self.empty = self.last().index;
        let payload = if planted!(self, OpenWithoutEmpty) {
            Payload::Mark(crate::entry::Mark {
                purpose: crate::entry::Purpose::Comparison,
                name: b"open".to_vec(),
            })
        } else {
            Payload::Empty
        };
        out.push(Action::Propose {
            term: self.term,
            file: 0,
            payload,
        });
        out.push(Action::Flush {
            committed: self.committed,
        });
    }

    /// A client's entry at the leader, appended, flushed, then sent; `None`
    /// unless this member leads and serves (section 7.1). Not offered
    /// outside the crate until the leader checks an operation against its
    /// working state (section 7.2; module docs).
    // Only the simulator proposes until then.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn propose(&mut self, file: u64, payload: Payload) -> Option<Vec<Action>> {
        if !self.serving() {
            return None;
        }
        self.terms.push(self.term);
        Some(vec![
            Action::Propose {
                term: self.term,
                file,
                payload,
            },
            Action::Flush {
                committed: self.committed,
            },
        ])
    }

    /// The flush the core asked for is done: `durable` is the durable entry.
    pub fn flushed(&mut self, durable: Pos) -> Vec<Action> {
        let mut out = Vec::new();
        self.durable = durable.index;
        if self.role == Role::Leader {
            self.advance(&mut out);
            for to in self.others() {
                self.replicate(&mut out, to, false);
            }
        }
        if let Some(p) = self.pending.take() {
            // Planted: the required end taken recorded only now, after the
            // flush of what was stored.
            #[cfg(test)]
            if std::mem::take(&mut self.late_end) {
                if let Some(end) = self.repair.and_then(|r| r.required_end) {
                    out.push(Action::RecordEnd(end));
                }
            }
            // A member in repair leaves once this flush made its log
            // durable through its required end (section 7.5): the clearing
            // runs before the acknowledgement that answers the append.
            let leave = self.leave_if_due();
            let late = planted!(self, AckBeforeClearing);
            if !late {
                out.extend(leave.clone());
            }
            if p.term == self.term && self.leader == Some(p.leader) && !p.answered {
                let matched = if planted!(self, AckLastEntry) {
                    self.last().index
                } else {
                    p.checked
                };
                let matched = Some(matched.min(self.durable));
                let hint = self.last().index;
                let body = if self.repair.is_some() {
                    Body::Fenced {
                        echo: p.echo,
                        found: Some(Finding { matched, hint }),
                    }
                } else {
                    Body::AppendReply {
                        echo: p.echo,
                        matched,
                        hint,
                    }
                };
                self.send(&mut out, p.leader, body);
            }
            if late {
                out.extend(leave);
            }
            // Planted: an install's clearing, after the acknowledgement.
            #[cfg(test)]
            out.append(&mut self.late_leave);
            let through = if planted!(self, PublishDurable) {
                self.durable
            } else if planted!(self, PublishLeaderCommitted) {
                p.given.min(self.durable)
            } else {
                self.committed
            };
            out.push(Action::Publish(through));
        }
        out
    }

    /// The publish the core asked for is done, through `published`. A copy
    /// open while the member publishes past the entry it had published is
    /// dropped at once (section 7.5): it is compared with the version the
    /// member had published when it began, and its store installs it only
    /// over that version, so from that publish on it can never be
    /// installed. So it goes when the member catches up by its leader's
    /// entries after all while it copies, whether or not it has reached the
    /// copy's state.
    pub fn published_to(&mut self, published: u64) -> Vec<Action> {
        let before = self.published;
        self.published = self.published.max(published);
        let mut out = Vec::new();
        let passed = self.receiving.is_some_and(|r| {
            if planted!(self, CopyKeptWhilePublishing) {
                r.at.index <= self.published
            } else {
                self.published > before
            }
        });
        if passed {
            self.receiving = None;
            out.push(Action::DropCopy);
        }
        out
    }

    /// The comparison the core asked for ([`Action::Compare`]) found this
    /// log's entry `index` equal, by its hash, to the answer of the leader
    /// of term `term`: the log through it is that leader's (section 7.5).
    pub fn compared(&mut self, term: u64, index: u64) -> Vec<Action> {
        let mut out = Vec::new();
        if self.repair.is_none() || term != self.term {
            return out;
        }
        let through = match self.chain {
            Some((t, i)) if t == term => i.max(index),
            _ => index,
        };
        self.chain = Some((term, through));
        out.extend(self.leave_if_due());
        out
    }

    /// Whether this member in repair leaves now (section 7.5): its
    /// required end known, its durable log through it, and its log through
    /// at least it the log of the leader of its term, by the hash chain.
    /// Leaving, the core is out of repair at once, and the clearing it
    /// returns runs before whatever it asks after it.
    fn leave_if_due(&mut self) -> Option<Action> {
        let end = self.repair?.required_end?;
        #[cfg(test)]
        if self.late_end {
            return None;
        }
        // A log that takes no append is not one to leave with: it ends at a
        // place it could not read until its leader's check reaches its last
        // readable entry and the cut that gives the place up is made (the
        // cut is queued ahead of whatever follows it).
        if self.unreadable && !planted!(self, LeaveUnreadable) {
            return None;
        }
        let checked = if planted!(self, LeaveUnchecked) {
            u64::MAX
        } else {
            match self.chain {
                Some((t, i)) if t == self.term || planted!(self, LeaveCheckedEarlierTerm) => i,
                _ => return None,
            }
        };
        let held = if planted!(self, LeaveUndurable) {
            self.last().index
        } else {
            self.durable
        };
        if checked < end || held < end {
            return None;
        }
        self.repair = None;
        self.chain = None;
        self.answered = None;
        Some(Action::Leave)
    }

    /// The append to `to` that named `prev` went with the entries through
    /// `last`: as many as fit in an append's bytes.
    pub fn sent(&mut self, to: ServerId, prev: u64, last: u64) {
        let Some(p) = self.progress.get_mut(&to) else {
            return;
        };
        if p.probe != Some(prev) || last < prev {
            return;
        }
        p.sent = p.sent.max(last);
        if last > prev {
            p.carried = p.carried.max(last);
        }
        if p.next > last + 1 {
            p.next = last + 1;
        }
    }

    /// The log retired its entries through `base` (a checkpoint).
    pub fn compacted(&mut self, base: Pos) {
        if base.index <= self.base.index || base.index > self.durable {
            return;
        }
        let Ok(drop) = usize::try_from(base.index - self.base.index) else {
            return;
        };
        self.terms.drain(..drop.min(self.terms.len()));
        self.base = base;
    }

    /// The leader sends `to` what it lacks, or with `heartbeat` an append
    /// that may carry nothing. A follower whose next entry the log no
    /// longer holds is probed at the log's base first.
    fn replicate(&mut self, out: &mut Vec<Action>, to: ServerId, heartbeat: bool) {
        if !self.progress.contains_key(&to) {
            return;
        }
        self.send_append(out, to, heartbeat);
        // Behind: at each heartbeat the member is offered a copy of the
        // leader's state (section 7.5, "State, as built"), after the append
        // that tells it the committed position the state lies within.
        if heartbeat && self.behind.contains(&to) {
            self.offer(out, to);
        }
    }

    /// The append [`Core::replicate`] sends `to`, if any.
    fn send_append(&mut self, out: &mut Vec<Action>, to: ServerId, heartbeat: bool) {
        let base = self.base;
        let (durable, batch, term, start, committed) = (
            self.durable,
            self.cfg.batch,
            self.term,
            self.start,
            self.committed,
        );
        let Some(p) = self.progress.get(&to) else {
            return;
        };
        let next = p.next.max(base.index + 1);
        // Behind, blocked, or in repair and storing nothing: empty
        // heartbeats only. Probed: one position at a time, a heartbeat
        // sending it again with what the log holds from there.
        let empty = self.behind.contains(&to) || p.blocked.is_some() || (p.fenced && !p.stores);
        if (empty || (p.probing && p.probe.is_some())) && !heartbeat {
            return;
        }
        let prev_index = next - 1;
        let Some(prev_term) = self.term_at(prev_index) else {
            return;
        };
        let last = if empty {
            prev_index
        } else {
            durable.min(next.saturating_add(batch) - 1)
        };
        if last < next && !heartbeat {
            return;
        }
        let p = self.progress.get_mut(&to).expect("looked up above");
        p.next = next;
        p.probe = Some(prev_index);
        // Sent something since the member's restart: its answers are tested
        // against what is sent from now on.
        p.before_rise = None;
        // A probe checks its `prev`; entries count once they are sent.
        p.sent = p.sent.max(prev_index);
        if last >= next && !p.probing {
            p.next = last + 1;
        }
        out.push(Action::SendAppend {
            to,
            term,
            start,
            prev: Pos {
                index: prev_index,
                term: prev_term,
            },
            first: next,
            last,
            committed,
        });
    }

    /// Offers member `to`, which is behind, a copy of the leader's state:
    /// the copy offered to its start already, again, or a new one, whose
    /// number the member's answers must name.
    fn offer(&mut self, out: &mut Vec<Action>, to: ServerId) {
        let now = self.ticks;
        let member_start = self.starts.get(&to).copied().unwrap_or(0);
        let next = self.copies.saturating_add(1);
        let Some(p) = self.progress.get_mut(&to) else {
            return;
        };
        let copy = match p.copy {
            Some(c) if c.start == member_start => c.copy,
            _ => {
                p.copy = Some(CopyOut {
                    copy: next,
                    start: member_start,
                    opened: now,
                    heard: now,
                });
                self.copies = next;
                next
            }
        };
        self.pinning = true;
        out.push(Action::OfferState {
            to,
            term: self.term,
            start: self.start,
            copy,
            member_start,
        });
    }

    /// Ends the copy offered to `to`, and its pin.
    fn end_copy(&mut self, out: &mut Vec<Action>, to: ServerId) {
        if let Some(p) = self.progress.get_mut(&to) {
            if p.copy.take().is_some() && !planted!(self, PinNeverReleased) {
                out.push(Action::Unpin(Some(to)));
            }
        }
    }

    /// The leader commits the last entry of its own term that a majority
    /// holds durable, its own copy counting as one (section 7.1).
    fn advance(&mut self, out: &mut Vec<Action>) {
        let mut held: Vec<u64> = self.progress.values().map(|p| p.matched).collect();
        held.push(self.durable);
        held.sort_unstable_by(|a, b| b.cmp(a));
        let n = held[self.majority() - 1];
        let own_term = self.term_at(n) == Some(self.term);
        if n > self.committed && (own_term || planted!(self, CountOlderTerm)) {
            self.committed = n;
            out.push(Action::Committed(n));
            out.push(Action::Publish(n));
        }
    }

    /// A message from another member.
    pub fn receive(&mut self, m: Message) -> Vec<Action> {
        let mut out = self.receive_in(m);
        self.copies_held(&mut out);
        out
    }

    fn receive_in(&mut self, m: Message) -> Vec<Action> {
        let mut out = Vec::new();
        if m.to != self.cfg.me || m.from == self.cfg.me || !self.members().contains(&m.from) {
            return out;
        }
        // A malformed message changes nothing, the sender's start count
        // and the term included (section 7.1).
        if !self.well_formed(&m) {
            return out;
        }
        // Every member passes over a message of an earlier start of its
        // sender. A later one makes the leader forget what it held of that
        // member, whatever else the message is; the first count heard is
        // not a rise, nothing having been held before (section 7.1).
        let seen = self.starts.entry(m.from).or_insert(0);
        if m.start < *seen {
            return out;
        }
        if m.start > *seen {
            let rose = *seen > 0;
            *seen = m.start;
            let next = self.last().index + 1;
            let now = self.ticks;
            let keep_blocked = planted!(self, BlockedKeptAcrossRestart);
            if let Some(p) = self.progress.get_mut(&m.from).filter(|_| rose) {
                let (heard_at, blocked, fenced) = (p.heard_at, p.blocked, p.fenced);
                // What this leader had sent the member before its start
                // rose, kept until it sends the member an append: the bound
                // the member's answer to an append sent before its restart
                // is tested against, when that answer says it is in repair
                // (section 7.1, "Repair, as built").
                let before = p.before_rise.map_or(p.sent, |b| b.max(p.sent));
                // A copy offered to the earlier start ends with it.
                let ended = p.copy.is_some() && !planted!(self, PinNeverReleased);
                *p = Progress::new(next, now);
                if ended {
                    out.push(Action::Unpin(Some(m.from)));
                }
                p.heard_at = heard_at;
                if keep_blocked {
                    p.blocked = blocked;
                }
                // A restart ends no repair (section 7.5): the member stays
                // reported, and on empty heartbeats, until it says again
                // that it stores entries or acknowledges one.
                p.fenced = fenced;
                p.before_rise = Some(before);
            }
        }
        // Raft's rule, for every message: a higher term is taken and
        // recorded before anything else. A vote request's is recorded with
        // the vote, in one write, before the answer.
        if m.term > self.term {
            self.see_term(m.term);
            let unsaved =
                planted!(self, AppendTermUnsaved) && matches!(m.body, Body::Append { .. });
            if !matches!(m.body, Body::Vote { .. }) && !unsaved {
                self.persist(&mut out);
            }
        }
        match m.body {
            Body::PreVote { round, last } => {
                // Granted with no change of term or vote: not for a term it
                // has reached, not while it hears from a leader, and by the
                // rules of a vote.
                let hears = self.role == Role::Leader
                    || (self.leader.is_some() && self.elapsed < self.cfg.election);
                // A grant promises the vote this member would cast, and a
                // fenced one casts none (section 7.5).
                let fenced = self.repair.is_some() && !planted!(self, FenceGrantsPreVote);
                let granted = round > self.term && !hears && self.up_to_date(&last) && !fenced;
                self.send(&mut out, m.from, Body::PreVoteReply { round, granted });
            }
            Body::PreVoteReply { round, granted } => {
                // Only an answer to the round it asks.
                let asked = self.role == Role::PreCandidate && self.term + 1 == round;
                if asked && granted {
                    self.grants.insert(m.from);
                    if self.grants.len() >= self.majority() {
                        self.stand(&mut out);
                    }
                }
            }
            Body::Vote { last } => {
                let checked = planted!(self, VoteNoUpToDate) || self.up_to_date(&last);
                // A fenced member casts no vote (section 7.5).
                let fenced = self.repair.is_some() && !planted!(self, FenceGrantsVote);
                let granted = m.term == self.term
                    && matches!(self.role, Role::Follower | Role::PreCandidate)
                    && self.vote.is_none_or(|v| v == m.from)
                    && checked
                    && !fenced;
                if granted {
                    self.vote = Some(m.from);
                    self.elapsed = 0;
                    self.follow(None);
                }
                // The term and vote recorded before the answer; planted,
                // they stay in memory until something else records them, or
                // the vote is left out of the record.
                if planted!(self, VoteForgotten) && self.saved != (self.term, self.vote) {
                    self.saved = (self.term, self.vote);
                    out.push(Action::SaveTerm {
                        term: self.term,
                        vote: None,
                    });
                } else if !planted!(self, VoteUnflushed) {
                    self.persist(&mut out);
                }
                self.send(&mut out, m.from, Body::VoteReply { granted });
            }
            Body::VoteReply { granted } => {
                // Only an answer to the election it stands in.
                if self.role == Role::Candidate && m.term == self.term && granted {
                    self.grants.insert(m.from);
                    if self.grants.len() >= self.majority() {
                        self.lead(&mut out);
                    }
                }
            }
            Body::Append {
                prev,
                entries,
                committed,
            } => {
                let echo = Echo {
                    term: m.term,
                    start: m.start,
                    prev: prev.index,
                };
                self.on_append(&mut out, m.from, echo, prev, entries, committed);
            }
            Body::AppendReply {
                echo,
                matched,
                hint,
            } => self.on_reply(&mut out, m.from, echo, matched, hint),
            Body::AppendTooLarge {
                echo,
                index,
                size,
                limit,
            } => {
                let oversize = Oversize { index, size, limit };
                self.on_too_large(&mut out, m.from, echo, oversize);
            }
            Body::Fenced { echo, found } => self.on_fenced(&mut out, m.from, echo, found),
            Body::End { at } => {
                // A leader answers a request of its own term at once, from
                // its store (section 7.5).
                if self.role == Role::Leader && m.term == self.term {
                    out.push(Action::SendEnd {
                        to: m.from,
                        term: self.term,
                        start: self.start,
                        asked: m.start,
                        at,
                    });
                }
            }
            Body::EndReply {
                start,
                last,
                at,
                hash,
            } => self.on_end(&mut out, m.from, m.term, start, last, at, hash),
            Body::StateOffer {
                start,
                copy,
                at,
                hash,
                format,
                trees,
                pages,
                digest,
            } => {
                let offer = CopyIn {
                    leader: m.from,
                    term: m.term,
                    leader_start: m.start,
                    copy,
                    at,
                    hash,
                    trees,
                    digest,
                    asked: self.clock,
                    complete: false,
                };
                self.on_offer(&mut out, offer, start, format, trees, pages);
            }
            Body::StateWant { copy, want } => {
                // The leader answers a request of its own term for the copy
                // it offered that member's start.
                let now = self.ticks;
                let (term, start) = (self.term, self.start);
                let ours = self.role == Role::Leader && m.term == self.term;
                let copy_of = self.progress.get_mut(&m.from).and_then(|p| p.copy.as_mut());
                if let Some(c) = copy_of.filter(|c| ours && c.copy == copy && c.start == m.start) {
                    c.heard = now;
                    out.push(Action::GiveState {
                        to: m.from,
                        term,
                        start,
                        copy,
                        want,
                    });
                }
            }
            Body::StateGive { copy, give } => {
                // Only the answer of the copy taken, from its leader, in its
                // term and that leader's start.
                let ours = self.receiving.is_some_and(|r| {
                    r.leader == m.from
                        && r.term == m.term
                        && r.leader_start == m.start
                        && r.copy == copy
                        && !r.complete
                });
                if ours {
                    if let Some(r) = self.receiving.as_mut() {
                        r.asked = self.clock;
                    }
                    out.push(Action::TakeState(give));
                }
            }
        }
        out
    }

    /// A member takes a copy its leader offered (section 7.5, "State, as
    /// built"): only from the leader it follows in its term, naming its
    /// start, in its tree format, of a state past its published entry, and,
    /// in repair, once its required end is recorded. An offer of the copy
    /// it takes already changes nothing; another replaces it.
    fn on_offer(
        &mut self,
        out: &mut Vec<Action>,
        offer: CopyIn,
        start: u64,
        format: u8,
        trees: u32,
        pages: u64,
    ) {
        let earlier = offer.term < self.term && planted!(self, StateOfEarlierTerm);
        let current = offer.term == self.term
            && self.role == Role::Follower
            && self.leader == Some(offer.leader);
        let past = offer.at.index > self.published || planted!(self, InstallOlderThanPublished);
        let end_known = self.repair.is_none_or(|r| r.required_end.is_some());
        // Of no entry past what this leader has said it committed, in its
        // appends of this term (OpenMaker's decision: the member cannot
        // check the state's entry, but a leader offers only its checkpoint,
        // which it has committed and sent before it offers).
        let shown = self
            .shown
            .is_some_and(|(l, t, c)| (l, t) == (offer.leader, offer.term) && offer.at.index <= c);
        let bounded = shown || earlier || planted!(self, OfferUnbounded);
        if !(current || earlier)
            || !bounded
            || start != self.start
            || format != crate::page::FORMAT_VERSION
            || !past
            || !end_known
        {
            return;
        }
        let Some(r) = self.receiving.as_mut() else {
            self.receiving = Some(offer);
            out.push(Action::BeginCopy {
                at: offer.at,
                hash: offer.hash,
                trees,
                pages,
                digest: offer.digest,
            });
            return;
        };
        let leader = (r.leader, r.term, r.leader_start);
        if leader == (offer.leader, offer.term, offer.leader_start) {
            if r.copy == offer.copy {
                return;
            }
            // A new copy of the same state from the same leader and start,
            // its last pin ended (by age, or by a pause in the member's
            // requests): the member goes on with every row and page it
            // took, under the new copy's number, and asks for nothing again
            // (OpenMaker's decision: the same digest names the same table,
            // so what it took is that state's; a table that takes longer
            // than a pin to give is still got past). An offer of the same
            // entry with another digest is another state.
            if (r.at, r.hash, r.trees, r.digest)
                == (offer.at, offer.hash, offer.trees, offer.digest)
                && !planted!(self, CopyNotContinued)
            {
                r.copy = offer.copy;
                #[cfg(test)]
                if planted!(self, RowsComparedAgain) {
                    out.push(Action::ContinueCopy);
                }
                if !r.complete {
                    self.want(out);
                }
                return;
            }
        }
        self.receiving = Some(offer);
        out.push(Action::BeginCopy {
            at: offer.at,
            hash: offer.hash,
            trees,
            pages,
            digest: offer.digest,
        });
    }

    /// The copy began, or (`begun` false) could not: the member asks for
    /// what it lacks, or forgets the copy.
    pub fn copy_begun(&mut self, begun: bool) -> Vec<Action> {
        let mut out = Vec::new();
        if !begun {
            self.receiving = None;
            return out;
        }
        self.want(&mut out);
        out
    }

    /// The copy took an answer: something `new`, and whether it is now
    /// `complete`. Complete, it is installed once nothing is pending;
    /// otherwise the member asks again when the answer brought something.
    pub fn state_taken(&mut self, new: bool, complete: bool) -> Vec<Action> {
        let mut out = Vec::new();
        let Some(r) = self.receiving.as_mut() else {
            return out;
        };
        if complete {
            r.complete = true;
            self.copies_due(&mut out);
        } else if new {
            self.want(&mut out);
        }
        out
    }

    /// The copy could not go on, and was dropped: a later offer begins
    /// another.
    pub fn copy_dropped(&mut self) {
        self.receiving = None;
    }

    /// The copy is installed: the store's log and positions are now `rec`'s.
    /// A member in repair counts the state for the entries it covers when
    /// the leader of its term offered it (section 7.5), and leaves when that
    /// reaches its required end, its clearing ahead of anything else.
    pub fn installed(&mut self, rec: &Recovered) -> Vec<Action> {
        let mut out = Vec::new();
        let Some(r) = self.receiving.take() else {
            return out;
        };
        let held = u64::try_from(rec.terms.len()).unwrap_or(u64::MAX);
        self.base = rec.base;
        self.terms = rec.terms.clone();
        self.durable = rec.base.index.saturating_add(held);
        self.committed = self.committed.max(rec.committed);
        self.published = rec.published;
        self.unreadable = rec.unreadable;
        let counts = r.term == self.term || planted!(self, LeaveByStateEarlierTerm);
        if self.repair.is_some() && counts {
            let through = match self.chain {
                Some((t, i)) if t == self.term => i.max(r.at.index),
                _ => r.at.index,
            };
            self.chain = Some((self.term, through));
            let leave = if planted!(self, LeaveByStateBeforeEnd) {
                // Planted: the state counts for leaving whatever the end.
                self.repair = None;
                self.chain = None;
                self.answered = None;
                vec![Action::Leave]
            } else {
                self.leave_if_due().into_iter().collect()
            };
            if planted!(self, AckBeforeStateClearing) {
                // Planted: the clearing waits for the next flush, after the
                // acknowledgement it answers.
                #[cfg(test)]
                self.late_leave.extend(leave);
            } else {
                out.extend(leave);
            }
        }
        out
    }

    /// The copy this member takes, if any.
    pub fn receiving(&self) -> Option<CopyIn> {
        self.receiving
    }

    /// Asks the copy's leader for what it lacks.
    fn want(&mut self, out: &mut Vec<Action>) {
        let (term, start) = (self.term, self.start);
        if let Some(r) = self.receiving.as_mut() {
            r.asked = self.clock;
            out.push(Action::WantState {
                to: r.leader,
                term,
                start,
                copy: r.copy,
            });
        }
    }

    /// A member's copy, on the clock: installed once complete and nothing
    /// is pending; asked again when nothing came for two heartbeats.
    fn copies_due(&mut self, out: &mut Vec<Action>) {
        let Some(r) = self.receiving else {
            return;
        };
        if r.complete {
            // Asked once: the install's report clears the copy.
            if self.pending.is_none() && r.asked != u64::MAX {
                out.push(Action::Install);
                if let Some(r) = self.receiving.as_mut() {
                    r.asked = u64::MAX;
                }
            }
            return;
        }
        if self.clock.saturating_sub(r.asked) >= 2 * self.cfg.heartbeat {
            self.want(out);
        }
    }

    /// What the roles allow of copies, after every input: a member keeps
    /// its copy only while it follows the copy's leader in the copy's term;
    /// a leader's pins end when it no longer leads.
    fn copies_held(&mut self, out: &mut Vec<Action>) {
        let kept = planted!(self, StateOfEarlierTerm) || planted!(self, LeaveByStateEarlierTerm);
        if let Some(r) = self.receiving {
            let follows = self.role == Role::Follower && self.leader == Some(r.leader);
            let held = follows && self.term == r.term;
            if !held && !kept {
                self.receiving = None;
                out.push(Action::DropCopy);
            }
        }
        if self.pinning && self.role != Role::Leader {
            self.pinning = false;
            if !planted!(self, PinNeverReleased) {
                out.push(Action::Unpin(None));
            }
        }
    }

    /// Whether a message is well formed: every term and index within its
    /// bound, and the fields the protocol relates related as it defines
    /// them (section 7.1 lists them): a log position at index 0 is of term
    /// 0 and no other is; a pre-vote's round is its sender's term plus one;
    /// a log a vote request gives, and an append's entries, never pass the
    /// sender's term; an append within the batch's entries and bytes (a
    /// single entry of any size), its entries following the entry it names
    /// one by one, with terms that never go down; a granted pre-vote is for
    /// a round past the granter's term; a reply's term is at least the
    /// term it repeats (the follower recorded it first); a success checked
    /// at least the entry it names and the follower's log reaches it; a
    /// refusal in the term it repeats names where to try next before the
    /// entry the append named; a size refusal is of an entry after the one
    /// named, larger than the limit it gives; a fenced answer's term is at
    /// least the term it repeats, and what it says the append's check found
    /// keeps a reply's relations; an answer for a required end gives an
    /// entry at or before the last it gives, of no later term than its
    /// sender's. What is not changes nothing (section 7.1). An entry past this member's largest is not
    /// malformed: it is refused with its reason ([`Body::AppendTooLarge`]).
    // Each relation is a named binding, the single ones too.
    #[allow(clippy::let_and_return)]
    fn well_formed(&self, m: &Message) -> bool {
        if m.term > MAX_TERM || !m.body.bounded() {
            return false;
        }
        // One relation a line, each named, so that a test can play a
        // message that breaks exactly one (section 7.1 lists them).
        let pos = |p: &Pos| (p.index == 0) == (p.term == 0);
        match &m.body {
            Body::PreVote { round, last } => {
                let prevote_position = pos(last);
                let prevote_round = m.term.checked_add(1) == Some(*round);
                let prevote_last_term = last.term <= m.term;
                prevote_position && prevote_round && prevote_last_term
            }
            Body::PreVoteReply { round, granted } => {
                let granted_round = !granted || *round > m.term;
                granted_round
            }
            Body::Vote { last } => {
                let vote_position = pos(last);
                let vote_last_term = last.term <= m.term;
                vote_position && vote_last_term
            }
            Body::VoteReply { .. } => true,
            Body::Append { prev, entries, .. } => {
                let count = entries.len() as u64;
                let bytes: u64 = entries.iter().map(|e| e.payload.len() as u64).sum();
                let append_count = count <= self.cfg.batch;
                let append_bytes = count <= 1 || bytes <= self.cfg.batch_bytes;
                let append_follows = entries
                    .iter()
                    .enumerate()
                    .all(|(k, e)| Some(e.index) == prev.index.checked_add(k as u64 + 1));
                let append_entry_terms = entries.iter().all(|e| e.term <= m.term);
                let append_rising = entries
                    .iter()
                    .try_fold(prev.term, |t, e| (e.term >= t).then_some(e.term))
                    .is_some();
                let append_position = pos(prev);
                let append_prev_term = prev.term <= m.term;
                append_count
                    && append_bytes
                    && append_follows
                    && append_entry_terms
                    && append_rising
                    && append_position
                    && append_prev_term
            }
            Body::AppendReply {
                echo,
                matched,
                hint,
            } => {
                let reply_term = m.term >= echo.term;
                let (success_reaches, success_hint, refusal_hint) = match matched {
                    Some(k) => (*k >= echo.prev, *hint >= *k, true),
                    None => (true, true, m.term > echo.term || *hint < echo.prev),
                };
                reply_term && success_reaches && success_hint && refusal_hint
            }
            Body::AppendTooLarge {
                echo,
                index,
                size,
                limit,
            } => {
                let too_large_term = m.term >= echo.term;
                let too_large_index = *index > echo.prev;
                let too_large_size = size > limit;
                too_large_term && too_large_index && too_large_size
            }
            Body::Fenced { echo, found } => {
                let fenced_term = m.term >= echo.term;
                let (fenced_reaches, fenced_hint, fenced_refusal) = match found {
                    None => (true, true, true),
                    Some(Finding {
                        matched: Some(k),
                        hint,
                    }) => (*k >= echo.prev, *hint >= *k, true),
                    Some(Finding {
                        matched: None,
                        hint,
                    }) => (true, true, m.term > echo.term || *hint < echo.prev),
                };
                fenced_term && fenced_reaches && fenced_hint && fenced_refusal
            }
            Body::End { .. } => true,
            Body::EndReply { last, at, .. } => {
                let end_position = pos(at);
                let end_within = at.index <= *last;
                let end_term = at.term <= m.term;
                end_position && end_within && end_term
            }
            Body::StateOffer {
                at, trees, pages, ..
            } => {
                // A state is of a committed entry, at or after the first,
                // of no later term than its sender's, with a root page for
                // each of its trees; and before the log's last index, since
                // a member that installs it begins its log after it.
                let offer_position = pos(at) && at.index > 0;
                let offer_before_last = at.index < MAX_INDEX;
                let offer_term = at.term <= m.term;
                let offer_pages = *pages >= u64::from(*trees);
                offer_position && offer_before_last && offer_term && offer_pages
            }
            Body::StateWant { .. } => true,
            Body::StateGive { give, .. } => {
                // Rows in order, one position after another.
                let give_rows = give
                    .rows
                    .windows(2)
                    .all(|w| w[1].index == w[0].index.wrapping_add(1) && w[0].name < w[1].name);
                give_rows
            }
        }
    }

    /// Whether a reply could answer an append this leader sent that
    /// follower in this term and start: its own term and start repeated,
    /// naming an entry no later than it sent that follower and not before
    /// its base when it took office. `sent` is the follower's highest such
    /// entry, so this does not tell which append a reply answers; an
    /// honest follower reports only what its append checked (section 7.1).
    fn answers(&self, from: ServerId, echo: &Echo) -> bool {
        echo.term == self.term
            && echo.start == self.start
            && echo.prev >= self.floor
            && self
                .progress
                .get(&from)
                .is_some_and(|p| echo.prev <= p.sent)
    }

    /// A follower refused an entry for its size: it is blocked, and sent
    /// only empty heartbeats until it starts again with a larger limit.
    /// Taken only for an entry this leader carried to it and it has not
    /// acknowledged; anything else changes nothing.
    fn on_too_large(
        &mut self,
        out: &mut Vec<Action>,
        from: ServerId,
        echo: Echo,
        oversize: Oversize,
    ) {
        if self.role != Role::Leader || !self.answers(from, &echo) {
            return;
        }
        let at_matched = planted!(self, SizeRefusalAtMatched);
        let ours = self.progress.get(&from).is_some_and(|p| {
            oversize.index <= p.carried && (oversize.index > p.matched || at_matched)
        });
        if !ours {
            return;
        }
        let now = self.ticks;
        if let Some(p) = self.progress.get_mut(&from) {
            p.heard_at = now;
            p.blocked = Some(oversize);
            p.probe = None;
            p.probing = true;
            p.next = p.held.max(echo.prev) + 1;
        }
        self.replicate(out, from, true);
    }

    /// A follower answered as a member in repair (section 7.5): taken only
    /// for an append this leader sent it ([`Core::answers`]), and not after
    /// it acknowledged an entry in the same start (it left repair). It is
    /// reported ([`Core::fenced`]); with no finding it is sent only empty
    /// heartbeats; with one, its finding moves the next entry sent, as an
    /// append reply would, and entries go to it. Nothing of it counts: not
    /// for a commit, not as hearing from it, and a reported member not
    /// toward staying in office, since it could elect no other leader
    /// (section 7.1, "Repair, as built").
    ///
    /// An answer of a member that restarted, before the leader sent it
    /// anything since, is tested against what the leader had sent it before
    /// the rise (`before_rise`): so the leader learns of the repair from
    /// the first answer that says so, whatever message of that start came
    /// first. Its finding, of a log before the restart's, moves nothing.
    fn on_fenced(
        &mut self,
        out: &mut Vec<Action>,
        from: ServerId,
        echo: Echo,
        found: Option<Finding>,
    ) {
        if self.role != Role::Leader {
            return;
        }
        let current = self.answers(from, &echo);
        let (term, start, floor, now) = (self.term, self.start, self.floor, self.ticks);
        let heard = planted!(self, FencedKeepsLeader);
        let Some(p) = self.progress.get_mut(&from) else {
            return;
        };
        if p.acked {
            // It acknowledged an entry in this start: an older answer.
            return;
        }
        let before_rise = p.before_rise.is_some_and(|sent| {
            echo.term == term && echo.start == start && echo.prev >= floor && echo.prev <= sent
        });
        if !current && !before_rise {
            return;
        }
        if heard {
            p.heard_at = now;
        }
        p.fenced = true;
        p.stores = found.is_some();
        if let (Some(c), true) = (found, current) {
            self.on_check(out, from, echo, c.matched, c.hint, false);
        }
    }

    /// A leader takes a follower's answer to an append it sent it
    /// ([`Core::answers`]): an acknowledgement or a refusal
    /// ([`Core::on_check`]).
    fn on_reply(
        &mut self,
        out: &mut Vec<Action>,
        from: ServerId,
        echo: Echo,
        matched: Option<u64>,
        hint: u64,
    ) {
        if self.role != Role::Leader {
            return;
        }
        let stale_counted = matched.is_some() && planted!(self, CountStaleSuccess);
        if !self.answers(from, &echo) && !stale_counted {
            return;
        }
        self.on_check(out, from, echo, matched, hint, true);
    }

    /// What an append's check found at follower `from`, the answer taken:
    /// an acknowledgement (`ack`), or a member in repair's finding, which
    /// moves what is sent next and counts for nothing else. A success
    /// counts no further than the leader sent and holds, and only if it
    /// then still reaches the entry it names. A refusal of an entry the
    /// follower said it holds is old news. While appends follow one
    /// another, a refusal of any of them puts the follower to probing at
    /// once; while it is probed, only the refusal of the probe out now
    /// moves it (section 7.1).
    fn on_check(
        &mut self,
        out: &mut Vec<Action>,
        from: ServerId,
        echo: Echo,
        matched: Option<u64>,
        hint: u64,
        ack: bool,
    ) {
        let base = self.base.index;
        let durable = self.durable;
        let now = self.ticks;
        let past_sent = planted!(self, CountPastSent);
        let latest_only = planted!(self, RefusalLatestOnly);
        // Planted: what a member in repair stored counted as acknowledged.
        let counted = ack || planted!(self, StoredCounted);
        let Some(p) = self.progress.get_mut(&from) else {
            return;
        };
        match matched {
            Some(k) => {
                let bound = if past_sent {
                    durable
                } else {
                    p.sent.min(durable)
                };
                let k = k.min(bound);
                if k < echo.prev {
                    // Not a success of anything this leader sent.
                    return;
                }
                if ack {
                    // It left repair, if it was in it: the report ends.
                    p.heard_at = now;
                    p.fenced = false;
                    p.stores = false;
                    p.acked = true;
                }
                if counted {
                    p.matched = p.matched.max(k);
                }
                p.held = p.held.max(k);
                if !p.probing {
                    p.next = p.next.max(k + 1);
                } else if p.probe.is_some_and(|probe| k >= probe) {
                    // The probe found where the logs meet: appends follow one
                    // another from there.
                    p.probing = false;
                    p.next = p.held + 1;
                }
                self.behind.remove(&from);
                // No longer behind: the copy, installed or not, has ended.
                self.end_copy(out, from);
                if counted {
                    self.advance(out);
                }
            }
            None => {
                if echo.prev <= p.held {
                    // It said it holds that entry since: old news.
                    return;
                }
                let answers_probe = p.probe == Some(echo.prev);
                if (p.probing || latest_only) && !answers_probe {
                    // Probed, only the probe out now moves it: a heartbeat
                    // repeats it.
                    return;
                }
                if ack {
                    p.heard_at = now;
                }
                p.probe = None;
                p.probing = true;
                // Before the entry the append named, never before what the
                // follower said it holds.
                let before = hint.min(echo.prev - 1);
                p.next = before.max(p.held) + 1;
                if echo.prev == base && hint < base {
                    // A probe at the base, as it is now, refused: what it
                    // needs is gone.
                    self.behind.insert(from);
                }
            }
        }
        self.replicate(out, from, false);
    }

    /// A member in repair takes the answer `from` gave, in term `term`, to
    /// a request of start `start` (section 7.5): only while in repair, of
    /// its own term once it took any higher one, from the leader it follows
    /// in it, naming its start. The leader's log ending at `last` gives its
    /// required end when that is not yet known or lies past it, recorded
    /// first; the entry `at`, at or after the required end, is compared
    /// with its own by the hash (`hash`).
    #[allow(clippy::too_many_arguments)]
    fn on_end(
        &mut self,
        out: &mut Vec<Action>,
        from: ServerId,
        term: u64,
        start: u64,
        last: u64,
        at: Pos,
        hash: [u8; 32],
    ) {
        let Some(repair) = self.repair else {
            return;
        };
        let current = term == self.term && self.leader == Some(from);
        let earlier = term < self.term && planted!(self, EndOfEarlierTerm);
        let ours = start == self.start || planted!(self, EndOfEarlierStart);
        if !(current || earlier) || !ours {
            return;
        }
        let end = match repair.required_end {
            None => Some(last),
            Some(e) if last < e && !planted!(self, EndNotReplaced) => Some(last),
            Some(_) => None,
        };
        if let Some(e) = end {
            self.repair = Some(Repair {
                required_end: Some(e),
            });
            if planted!(self, EndRecordedLate) {
                // Planted: recorded after the next flush.
                #[cfg(test)]
                {
                    self.late_end = true;
                }
            } else {
                out.push(Action::RecordEnd(e));
            }
        }
        let end = self.repair.and_then(|r| r.required_end).unwrap_or(last);
        let held = at.index >= end
            && at.index >= self.base.index
            && at.index <= self.durable
            && self.term_at(at.index) == Some(at.term);
        if held {
            // The term's answer: no more requests in this term.
            self.answered = Some(self.term);
            out.push(Action::Compare {
                term: self.term,
                at,
                hash,
            });
        } else {
            // A point it cannot compare (retired since it asked, past its
            // durable log, or of another term here) is no answer to rest
            // on: the next append asks again, at the later of its end and
            // its base, as entries appended meanwhile may leave it anyway.
            if planted!(self, UncomparedAnswerCounts) {
                self.answered = Some(self.term);
            }
            out.extend(self.leave_if_due());
        }
    }

    /// The comparison the core asked for found no entry where it asked
    /// (none can be retired or cut while it waits, so this is a guard):
    /// nothing was checked, and the member asks again.
    pub fn uncompared(&mut self, term: u64) {
        if term == self.term {
            self.answered = None;
        }
    }

    /// A follower takes the leader's entries (section 7.1). A member in
    /// repair asks that leader for its required end until it has an answer
    /// of this term, takes nothing while that end is not yet known, and
    /// otherwise takes the append as a follower does but answers it with
    /// [`Body::Fenced`], acknowledging nothing (section 7.5).
    fn on_append(
        &mut self,
        out: &mut Vec<Action>,
        from: ServerId,
        echo: Echo,
        prev: Pos,
        entries: Vec<Wire>,
        committed: u64,
    ) {
        // Its shape was checked before anything changed (`well_formed`).
        let term = echo.term;
        if term < self.term {
            let hint = self.last().index;
            let body = Body::AppendReply {
                echo,
                matched: None,
                hint,
            };
            self.send(out, from, body);
            return;
        }
        if self.role == Role::Leader {
            // Two leaders in one term: the simulator's check reports it.
            return;
        }
        if self.role != Role::Follower || self.leader != Some(from) {
            self.follow(Some(from));
        }
        self.elapsed = 0;
        // What this leader has shown of its committed position, in this
        // term: an offer of a state past it is not taken (section 7.5).
        let shown = self
            .shown
            .filter(|(l, t, _)| (*l, *t) == (from, term))
            .map_or(0, |(_, _, c)| c);
        self.shown = Some((from, term, shown.max(committed)));
        // Its term recorded before it answers, however it came by it.
        if !planted!(self, AppendTermUnsaved) {
            self.persist(out);
        }
        let fenced = self.repair.is_some() && !planted!(self, FenceAcknowledges);
        if fenced {
            // It takes nothing from a leader while its required end is not
            // yet known, and acknowledges nothing (section 7.5): it says so.
            let known = self.repair.and_then(|r| r.required_end);
            if known.is_none() {
                self.send(out, from, Body::Fenced { echo, found: None });
            }
            if self.answered != Some(self.term) {
                let at = known.map(|e| e.max(self.base.index));
                self.send(out, from, Body::End { at });
            }
            if known.is_none() {
                return;
            }
        }
        // A refusal: an ordinary one, or a member in repair's finding.
        let refuse = |core: &Core, out: &mut Vec<Action>, hint: u64| {
            let body = if fenced {
                Body::Fenced {
                    echo,
                    found: Some(Finding {
                        matched: None,
                        hint,
                    }),
                }
            } else {
                Body::AppendReply {
                    echo,
                    matched: None,
                    hint,
                }
            };
            core.send(out, from, body);
        };
        // An entry past this member's largest is refused with its reason:
        // nothing of the append is taken. An entry at or before its base is
        // retired (committed and applied) and is not taken anyway.
        let base = self.base.index;
        if let Some(e) = entries
            .iter()
            .find(|e| e.index > base && e.payload.len() as u64 > self.cfg.max_entry)
        {
            let body = Body::AppendTooLarge {
                echo,
                index: e.index,
                size: e.payload.len() as u64,
                limit: self.cfg.max_entry,
            };
            self.send(out, from, body);
            return;
        }
        let last = self.last();
        if prev.index > last.index {
            refuse(self, out, last.index);
            return;
        }
        if prev.index >= self.base.index {
            if let Some(t) = self.term_at(prev.index).filter(|t| *t != prev.term) {
                // Where to try next: before this log's run of that term,
                // never before what it knows is committed.
                let mut first = prev.index;
                while first > self.base.index + 1 && self.term_at(first - 1) == Some(t) {
                    first -= 1;
                }
                let hint = first
                    .saturating_sub(1)
                    .max(self.committed)
                    .max(self.base.index)
                    .min(prev.index.saturating_sub(1));
                refuse(self, out, hint);
                return;
            }
        }
        // The entries at or before the base are committed, and so the
        // leader's too. The first that differs from this log's is cut from.
        let mut cut = None;
        let mut new = Vec::new();
        let mut checked = prev.index;
        for e in entries {
            if e.index <= self.base.index {
                continue;
            }
            checked = checked.max(e.index);
            if cut.is_none() && new.is_empty() {
                match self.term_at(e.index) {
                    Some(t) if t == e.term => continue,
                    Some(_) => cut = Some(e.index),
                    None => {}
                }
            }
            new.push(e);
        }
        // A log that ends at a place it could not read: once the leader has
        // checked its last readable entry, it cuts from the entry after it,
        // which gives up what may follow that place, whether or not the
        // leader has an entry to send there (sections 6.3 and 7.1).
        if cut.is_none() && self.unreadable && checked >= self.durable {
            cut = Some(self.durable + 1);
        }
        if let Some(c) = cut {
            // Every entry before `c` matches the leader's: the committed
            // position given first, which confirms one for this start, is
            // the leader's bounded by them (section 7.1).
            let from = if planted!(self, CutAtChecked) {
                (c - 1).max(self.base.index + 1)
            } else {
                c
            };
            let record = committed.min(c - 1);
            out.push(Action::Cut {
                committed: record,
                from,
            });
            self.committed = self.committed.max(record);
            let keep = usize::try_from(from - self.base.index - 1).unwrap_or(usize::MAX);
            self.terms.truncate(keep);
            self.durable = self.durable.min(from - 1);
            // Whatever the cut, what lay past an unreadable end is gone.
            self.unreadable = false;
            if let Some((t, i)) = self.chain {
                self.chain = Some((t, i.min(from - 1)));
            }
        }
        if !new.is_empty() {
            self.terms.extend(new.iter().map(|e| e.term));
            // The log appends an entry only with the hash the leader sent,
            // which covers every entry before it: through the last one, the
            // log is this leader's (section 7.5, leaving).
            if self.repair.is_some() {
                let through = new.last().map_or(0, |e| e.index);
                let through = match self.chain {
                    Some((t, i)) if t == self.term => i.max(through),
                    _ => through,
                };
                self.chain = Some((self.term, through));
            }
            out.push(Action::Append(new));
        }
        // The committed position recorded: the leader's, never past the
        // last entry checked against the leader's log (section 6.3).
        let bound = if planted!(self, CommitUnchecked) {
            self.last().index
        } else {
            checked
        };
        let record = committed.min(bound);
        self.committed = self.committed.max(record);
        let answered = planted!(self, AckBeforeFlush) && !fenced;
        if answered {
            let body = Body::AppendReply {
                echo,
                matched: Some(checked),
                hint: self.last().index,
            };
            self.send(out, from, body);
        }
        // Planted: a member in repair that leaves once its appended log
        // reaches its required end, before the flush.
        if planted!(self, LeaveUndurable) {
            out.extend(self.leave_if_due());
        }
        out.push(Action::Flush { committed: record });
        self.pending = Some(Pending {
            leader: from,
            given: committed,
            answered,
            term: self.term,
            echo,
            checked,
        });
    }
}

/// SplitMix64's finalizer: every bit of the input moves every bit out.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A timeout drawn between `base` and twice it (`base` at most
/// [`MAX_TICKS`]).
fn draw(rng: &mut u64, base: u64) -> u64 {
    *rng = mix(*rng);
    base + *rng % base.max(1)
}

/// What one of [`Member::perform`]'s actions did.
#[derive(Debug, Default)]
pub struct Performed {
    /// The message to send.
    pub sent: Option<Message>,
    /// The entry a leader's [`Action::Propose`] appended.
    pub proposed: Option<Wire>,
    /// The committed position a leader recorded ([`Action::Committed`]).
    pub committed: Option<u64>,
    /// How far an [`Action::Publish`] published.
    pub published: Option<u64>,
    /// The copy an [`Action::Install`] installed.
    pub installed: Option<crate::store::Installed>,
}

/// Why a member did not open.
#[derive(Debug)]
pub enum MemberError {
    /// The store did not open ([`Store::open`]'s reasons).
    Open(OpenError),
    /// The store opened but could not say what the core starts from.
    Store(WriteError),
    /// The settings are refused ([`Config::check`]), are another member's,
    /// or allow an entry larger than the store's log takes.
    Config(&'static str),
    /// The log holds entry `index` of `size` payload bytes, past the
    /// largest entry the settings give (`limit`): a member's largest entry
    /// is never lowered below what its log holds (section 7.1).
    EntryTooLarge { index: u64, size: u64, limit: u64 },
}

impl std::fmt::Display for MemberError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MemberError::Open(e) => write!(f, "the store did not open: {e}"),
            MemberError::Store(e) => write!(f, "the store: {e}"),
            MemberError::Config(why) => write!(f, "the settings: {why}"),
            MemberError::EntryTooLarge { index, size, limit } => write!(
                f,
                "the log holds entry {index} of {size} bytes, past the largest entry asked for, \
                 {limit} bytes"
            ),
        }
    }
}

/// A member: its store and its core, and the actions waiting to be done,
/// one at a time (module docs). The store is reached only through it.
pub struct Member {
    store: Store,
    core: Core,
    queue: VecDeque<Action>,
    /// Why it stopped: after any error it takes nothing more, and is
    /// opened again.
    stopped: Option<String>,
    /// Planted (`Plant::RepairAfterAnswer`): its next step records the
    /// repair, its first answer having gone out without it.
    #[cfg(test)]
    late_record: bool,
}

impl Member {
    /// Opens the member whose store is in `fs`, made with
    /// [`Store::create_member`] (section 7.1).
    pub fn open(
        fs: Arc<dyn Fs>,
        config: crate::store::Config,
        cfg: Config,
    ) -> Result<(Member, Opened), MemberError> {
        cfg.check().map_err(MemberError::Config)?;
        if cfg.max_entry > u64::from(config.log.max_payload) {
            return Err(MemberError::Config(
                "the largest entry is past what the store's log takes",
            ));
        }
        #[allow(unused_mut)]
        let (mut store, opened) =
            Store::open_member(fs, config, fencing(&cfg)).map_err(MemberError::Open)?;
        #[cfg(test)]
        if cfg.plant == Some(Plant::TermOneSlot) {
            store.plant_term_once();
        }
        #[cfg(test)]
        {
            use crate::store::CopyPlant;
            let copy = match cfg.plant {
                Some(Plant::PageHashUnchecked) => Some(CopyPlant::HashUnchecked),
                Some(Plant::InstalledPartWay) => Some(CopyPlant::PartWay),
                Some(Plant::LogKeptAcrossInstall) => Some(CopyPlant::LogKept),
                Some(Plant::MarkerNotMoved) => Some(CopyPlant::MarkerKept),
                Some(Plant::InstallUnrecorded) => Some(CopyPlant::Unrecorded),
                Some(Plant::LogKeptByIndex) => Some(CopyPlant::KeptByIndex),
                Some(Plant::CopyPagesKept) => Some(CopyPlant::PagesKept),
                Some(Plant::KeptUnchecked) => Some(CopyPlant::KeptUnchecked),
                Some(Plant::CopyUncapped) => Some(CopyPlant::Uncapped),
                Some(Plant::RecordLeftOnFailure) => Some(CopyPlant::RecordLeft),
                Some(Plant::InstallNumberShared) => Some(CopyPlant::NumberShared),
                Some(Plant::OfferUnchecked) => Some(CopyPlant::OfferUnchecked),
                Some(Plant::TableUnchecked) => Some(CopyPlant::TableUnchecked),
                Some(Plant::DigestUnchecked) => Some(CopyPlant::DigestUnchecked),
                Some(Plant::RowsComparedAgain) => Some(CopyPlant::RowsAgain),
                _ => None,
            };
            if let Some(copy) = copy {
                store.plant_copy(copy);
            }
        }
        if store.server() != cfg.me {
            return Err(MemberError::Config("the store is another member's"));
        }
        let rec = store.recovered().map_err(MemberError::Store)?;
        if let Some((index, size)) = rec.largest.filter(|(_, size)| *size > cfg.max_entry) {
            return Err(MemberError::EntryTooLarge {
                index,
                size,
                limit: cfg.max_entry,
            });
        }
        let core = Core::new(cfg, &rec).map_err(MemberError::Config)?;
        Ok((
            Member {
                store,
                core,
                queue: VecDeque::new(),
                stopped: None,
                #[cfg(test)]
                late_record: false,
            },
            opened,
        ))
    }

    /// A view of the member's own published state (section 6.6), for
    /// inspection and comparison, whatever the member's role: of a
    /// follower and of a member in repair too. Whether a client may be
    /// served from this member is [`Core::serving`], which a follower and a
    /// member in repair answer no; what serves clients asks it before it
    /// reads (section 7.1, "Not built yet").
    pub fn view(&self) -> Result<View, WriteError> {
        self.store.view()
    }

    /// The entry the published state is of.
    pub fn published(&self) -> crate::apply::Position {
        self.store.published()
    }

    /// The member's core, to read: role, term, positions.
    pub fn core(&self) -> &Core {
        &self.core
    }

    /// Why the member stopped, if it did: it takes nothing more until it
    /// is opened again.
    pub fn stopped(&self) -> Option<&str> {
        self.stopped.as_deref()
    }

    /// Whether every action is done, so that it takes the next input.
    pub fn idle(&self) -> bool {
        #[cfg(test)]
        if self.late_record {
            return false;
        }
        self.queue.is_empty()
    }

    /// The actions waiting.
    pub fn waiting(&self) -> usize {
        self.queue.len()
    }

    fn ready(&self) -> bool {
        self.stopped.is_none() && self.idle()
    }

    /// A tick of the clock, taken when idle and not stopped.
    pub fn tick(&mut self) -> bool {
        if !self.ready() {
            return false;
        }
        let actions = self.core.tick();
        self.queue.extend(actions);
        true
    }

    /// A message, taken when idle and not stopped.
    pub fn receive(&mut self, m: Message) -> bool {
        if !self.ready() {
            return false;
        }
        let actions = self.core.receive(m);
        self.queue.extend(actions);
        true
    }

    /// A client's entry, taken when idle, not stopped, serving and no
    /// larger than the settings' largest entry. Not offered outside the
    /// crate (module docs).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn propose(&mut self, file: u64, payload: Payload) -> bool {
        if !self.ready() {
            return false;
        }
        match payload.encode() {
            Ok(bytes) if bytes.len() as u64 <= self.core.cfg.max_entry => {}
            _ => return false,
        }
        match self.core.propose(file, payload) {
            Some(actions) => {
                self.queue.extend(actions);
                true
            }
            None => false,
        }
    }

    /// Takes a checkpoint of the published state when idle, which retires
    /// the log as far as the checkpoints kept allow. An error stops the
    /// member.
    pub fn checkpoint(&mut self) -> Result<bool, WriteError> {
        if let Some(why) = &self.stopped {
            return Err(WriteError::Stopped(why.clone()));
        }
        if !self.idle() {
            return Ok(false);
        }
        match self.store.checkpoint_member() {
            Ok(()) => {
                self.core.compacted(self.store.log_base());
                Ok(true)
            }
            Err(e) => Err(self.stop(e)),
        }
    }

    /// The member stops for `e`: its queue is dropped and it takes nothing
    /// more until it is opened again.
    fn stop(&mut self, e: WriteError) -> WriteError {
        self.queue.clear();
        self.stopped = Some(e.to_string());
        e
    }

    /// Does the next action waiting. An error stops the member: its
    /// store stopped, or the action was refused, which a correct core
    /// never asks; either way what was queued after it is dropped.
    pub fn perform(&mut self) -> Result<Option<Performed>, WriteError> {
        if let Some(why) = &self.stopped {
            return Err(WriteError::Stopped(why.clone()));
        }
        // Planted: the repair recorded only after the start's first answer
        // went out, as the member's next step.
        #[cfg(test)]
        if self.late_record {
            self.late_record = false;
            return match self.store.record_late_repair() {
                Ok(()) => Ok(Some(Performed::default())),
                Err(e) => Err(self.stop(e)),
            };
        }
        let Some(action) = self.queue.pop_front() else {
            return Ok(None);
        };
        match self.run(action) {
            Ok(done) => Ok(Some(done)),
            Err(e) => Err(self.stop(e)),
        }
    }

    fn run(&mut self, action: Action) -> Result<Performed, WriteError> {
        let mut done = Performed::default();
        match action {
            Action::SaveTerm { term, vote } => self.store.save_term(term, vote)?,
            Action::Cut { committed, from } => self.store.cut(committed, from)?,
            Action::Append(entries) => self.store.append_wire(&entries)?,
            Action::Propose {
                term,
                file,
                payload,
            } => {
                let wire = self.store.propose(term, file, &payload)?;
                if self.core.term_at(wire.index) != Some(wire.term) {
                    return Err(WriteError::Rule(
                        "the log placed the leader's entry elsewhere than its core",
                    ));
                }
                done.proposed = Some(wire);
            }
            Action::Flush { committed } => {
                let durable = self.store.flush_member(committed)?;
                if durable != self.core.last() {
                    return Err(WriteError::Rule(
                        "the flush made another entry durable than its core appended",
                    ));
                }
                let next = self.core.flushed(durable);
                self.queue.extend(next);
            }
            Action::Committed(c) => {
                self.store.set_committed(c)?;
                done.committed = Some(c);
            }
            Action::RecordEnd(end) => self.store.record_required_end(end)?,
            Action::Compare { term, at, hash } => match self.store.entry_at(at.index)? {
                Some((t, h)) if t == at.term && h == hash => {
                    let next = self.core.compared(term, at.index);
                    self.queue.extend(next);
                }
                Some((t, _)) if t == at.term => {
                    return Err(WriteError::Rule(
                        "the log holds another entry than its leader's of the same index and term",
                    ));
                }
                // No longer held as the core asked: nothing is checked.
                _ => self.core.uncompared(term),
            },
            Action::Leave => {
                if planted!(self.core, LeaveUndurable) {
                    self.store.leave_repair_as(false)?;
                } else {
                    self.store.leave_repair()?;
                }
            }
            Action::SendEnd {
                to,
                term,
                start,
                asked,
                at,
            } => {
                let (last, _, _) = self.store.durable_entry();
                let base = self.store.log_base().index;
                let index = at.map_or(last, |a| a.clamp(base, last));
                let Some((entry_term, hash)) = self.store.entry_at(index)? else {
                    return Err(WriteError::Rule(
                        "the log holds no entry between its base and its durable one",
                    ));
                };
                done.sent = Some(Message {
                    from: self.core.me(),
                    to,
                    term,
                    start,
                    body: Body::EndReply {
                        start: asked,
                        last,
                        at: Pos {
                            index,
                            term: entry_term,
                        },
                        hash,
                    },
                });
            }
            Action::Publish(through) => {
                // Planted, the store's own bound goes too.
                let lifted = planted!(self.core, PublishDurable)
                    || planted!(self.core, PublishLeaderCommitted);
                let published = if lifted {
                    self.store.publish_within(through, u64::MAX)?
                } else {
                    self.store.publish(through)?
                };
                let next = self.core.published_to(published);
                self.queue.extend(next);
                self.core.compacted(self.store.log_base());
                done.published = Some(published);
            }
            Action::Send(m) => {
                // Planted: the repair recorded only once this answer is out.
                #[cfg(test)]
                {
                    self.late_record = self.store.repair_unrecorded();
                }
                done.sent = Some(m);
            }
            Action::OfferState {
                to,
                term,
                start,
                copy,
                member_start,
            } => {
                if let Some(offered) = self.store.offer_state(to, copy, member_start)? {
                    #[cfg(test)]
                    if planted!(self.core, PinReleasedEarly) {
                        self.store.release_pin_early(to);
                    }
                    done.sent = Some(Message {
                        from: self.core.me(),
                        to,
                        term,
                        start,
                        body: Body::StateOffer {
                            start: member_start,
                            copy,
                            at: Pos {
                                index: offered.at.index,
                                term: offered.at.term,
                            },
                            hash: offered.at.hash.0,
                            format: crate::page::FORMAT_VERSION,
                            trees: offered.trees,
                            pages: offered.pages,
                            digest: offered.digest.0,
                        },
                    });
                }
            }
            Action::GiveState {
                to,
                term,
                start,
                copy,
                want,
            } => {
                let bytes = self.core.cfg.batch_bytes;
                if let Some(give) = self.store.give_state(to, copy, &want, bytes) {
                    done.sent = Some(Message {
                        from: self.core.me(),
                        to,
                        term,
                        start,
                        body: Body::StateGive { copy, give },
                    });
                }
            }
            Action::Unpin(to) => self.store.unpin(to),
            Action::BeginCopy {
                at,
                hash,
                trees,
                pages,
                digest,
            } => {
                let at = crate::pagefile::EntryId {
                    index: at.index,
                    term: at.term,
                    hash: crate::page::Hash(hash),
                };
                let digest = crate::page::Hash(digest);
                let begun = self.store.begin_state_copy(at, trees, pages, digest)?;
                let next = self.core.copy_begun(begun);
                self.queue.extend(next);
            }
            Action::WantState {
                to,
                term,
                start,
                copy,
            } => {
                if let Some(want) = self.store.state_want() {
                    done.sent = Some(Message {
                        from: self.core.me(),
                        to,
                        term,
                        start,
                        body: Body::StateWant { copy, want },
                    });
                }
            }
            Action::TakeState(give) => match self.store.take_state(&give)? {
                Some((taken, complete)) => {
                    let next = self.core.state_taken(taken.new > 0, complete);
                    self.queue.extend(next);
                }
                None => self.core.copy_dropped(),
            },
            Action::Install => match self.store.install_state()? {
                Some(installed) => {
                    let rec = self.store.recovered()?;
                    let next = self.core.installed(&rec);
                    self.queue.extend(next);
                    done.installed = Some(installed);
                }
                None => self.core.copy_dropped(),
            },
            Action::DropCopy => self.store.drop_state_copy(),
            #[cfg(test)]
            Action::ContinueCopy => self.store.continue_state_copy(),
            Action::SendAppend {
                to,
                term,
                start,
                prev,
                first,
                last,
                committed,
            } => {
                if first <= self.store.log_base().index && first <= last {
                    // A checkpoint queued before it retired what it was to
                    // carry: nothing goes, and the follower is probed at
                    // the base next time.
                    self.core.sent(to, prev.index, prev.index);
                    return Ok(done);
                }
                let max_entry = self.core.cfg.max_entry;
                let entries =
                    self.store
                        .read_wire(first, last, self.core.cfg.batch_bytes, max_entry)?;
                if entries.is_empty() && first <= last {
                    // The open refuses a largest entry below what the log
                    // holds, so this cannot be.
                    return Err(WriteError::Rule(
                        "the log holds an entry past the largest the settings allow",
                    ));
                }
                let sent = entries.last().map_or(prev.index, |e| e.index);
                self.core.sent(to, prev.index, sent);
                done.sent = Some(Message {
                    from: self.core.me(),
                    to,
                    term,
                    start,
                    body: Body::Append {
                        prev,
                        entries,
                        committed,
                    },
                });
            }
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests;
