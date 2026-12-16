//! A store as a member of a cluster (`docs/server-storage.md` section 7.1):
//! the operations the consensus core ([`crate::consensus`]) asks of its
//! log, its `state` and its page file. Entries reach the log from the
//! leader, or as the leader's own, without being applied; only what is
//! committed is applied and published, in order, as the open's replay
//! applies it (section 6.7, step 4). A member's open writes no entry of
//! its own.
//!
//! Everything here that changes the store is the crate's alone: outside
//! it, a member's store is reached through [`crate::consensus::Member`],
//! which runs only what its core asks. The single server's writes, its
//! checkpoints with restore points, dropping a restore point, freeing
//! pages on demand and acknowledging incidents are refused on a member
//! (`Store::not_member`); a member's own checkpoint frees what it can as
//! any checkpoint does.
//!
//! A member's open records it in repair, its required end not yet known,
//! when it finds a sign that the member may have lost what it acknowledged
//! (section 7.5; section 7.1, "Repair, as built"), and says so to the core
//! ([`Recovered::repair`]), which fences it. The core then records the
//! required end a leader's answer gives ([`Store::record_required_end`]),
//! and clears the record when the member leaves repair
//! ([`Store::leave_repair`]): each an update of `state` written to both
//! slots.

use std::sync::Arc;

use super::{
    apply_entry, pin_version, CheckpointFailed, NotApplied, OpenError, Opened, PinOf, Purpose,
    Store, Version, WriteError,
};
use crate::apply::Position;
use crate::consensus::{Pos, Wire};
use crate::entry::{Entry, ServerId};
use crate::log::LogError;
use crate::page::{Hash, TreeName};
use crate::pagefile::SpaceError;
use crate::state::Repair;
use crate::sys::Fs;
use crate::sys::Random;

/// The most committed entries applied from one read of the log, and the
/// most payload bytes: a publication of many entries, or of a follower
/// catching up, is applied in pieces of at most this much.
const APPLY_ENTRIES: usize = 64;
const APPLY_BYTES: u64 = 4 << 20;

/// An entry a member applied, its hash, and the hashes of the state's trees
/// right after it ([`Store::take_applied`]).
#[cfg(test)]
pub(crate) type Applied = (u64, [u8; 32], Vec<(TreeName, Hash)>);

/// The hashes of the newest applied state's trees, by name.
#[cfg(test)]
pub(crate) fn newest_root_hashes(pages: &crate::pagefile::PageFile) -> Vec<(TreeName, Hash)> {
    crate::page::PageStore::trees(pages)
        .into_iter()
        .map(|(name, root)| (name, root.hash))
        .collect()
}

/// What the consensus core starts from: the member's `state` and the terms
/// of the entries its log holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovered {
    pub server: ServerId,
    pub start_count: u64,
    pub term: u64,
    pub vote: Option<ServerId>,
    /// The entry before the first one the log holds.
    pub base: Pos,
    /// The terms of the log's entries after `base`, in order: the last is
    /// the durable entry's.
    pub terms: Vec<u64>,
    /// The committed position the marker recorded.
    pub committed: u64,
    /// The entry the recovered state is of.
    pub published: u64,
    /// The log's largest entry after `base`: its index and payload size.
    pub largest: Option<(u64, u64)>,
    /// The member is in repair (section 7.5), and so fenced: what its open
    /// left in force ([`super::Opened::repair`]).
    pub repair: Option<Repair>,
    /// The log ends at a place it could not read (section 6.3): it takes no
    /// entry until a cut from the entry after its durable one gives up
    /// what may follow ([`crate::log::Log::cut`]).
    pub unreadable: bool,
}

/// How a member's open keeps the fence of section 7.5: as that section
/// says, or, in the simulator, with one of its planted defects
/// (`consensus::Plant`), each the breach of one of its rules. Outside the
/// simulator only [`Fencing::Kept`] is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Fencing {
    /// Every sign recorded before anything it guards, and the record kept.
    Kept,
    /// No fence: a passed-over copy with no whole batch after the marker
    /// is recorded as an incident, as on a single server, and the member
    /// goes on; an unreadable end fails the open (before part 2).
    Unfenced,
    /// A sign is in force for the start that found it, and recorded only
    /// after its first answer to another member has gone out.
    AfterAnswer,
    /// A start that finds no sign clears the record of an earlier one.
    ClearedByRestart,
    /// A passed-over copy with no whole batch after the marker settles the
    /// mark with no record, and fences nothing.
    MarkUnsettled,
    /// An unreadable end is in force for the start that found it, and never
    /// recorded.
    UnreadableUnrecorded,
    /// A restart takes the marker's index as the required end when it is
    /// lower than the one recorded.
    EndLoweredByRestart,
    /// An open finishes an install by the shape of the disk, with no
    /// record (`consensus::Plant::InstallFinishedByShape`).
    InstallByShape,
}

impl Fencing {
    /// Whether a sign fences the member at all.
    pub(crate) fn fences(self) -> bool {
        self != Fencing::Unfenced
    }

    /// Whether a passed-over copy with no whole batch after the marker is
    /// recorded before the mark is settled.
    pub(crate) fn records_lost_batch(self) -> bool {
        !matches!(self, Fencing::AfterAnswer | Fencing::MarkUnsettled)
    }

    /// Whether an unreadable end is recorded before the open returns.
    pub(crate) fn records_unreadable_end(self) -> bool {
        !matches!(self, Fencing::AfterAnswer | Fencing::UnreadableUnrecorded)
    }

    /// Whether a passed-over copy left unrecorded is in force all the same.
    pub(crate) fn in_force_unrecorded(self) -> bool {
        self != Fencing::MarkUnsettled
    }

    /// Whether a start that finds no sign clears the record.
    pub(crate) fn clears_on_restart(self) -> bool {
        self == Fencing::ClearedByRestart
    }

    /// Whether a start lowers a known required end to the marker's index.
    pub(crate) fn lowers_end_to_marker(self) -> bool {
        self == Fencing::EndLoweredByRestart
    }

    /// Whether a sign left unrecorded is recorded once the member has
    /// answered another member.
    #[cfg(test)]
    pub(crate) fn records_after_answer(self) -> bool {
        self == Fencing::AfterAnswer
    }
}

impl Store {
    /// Makes a member's store in an empty folder and says its id, which
    /// the cluster's settings name ([`crate::consensus::Config::members`]);
    /// it is opened with [`crate::consensus::Member::open`].
    pub fn create_member(
        fs: Arc<dyn Fs>,
        random: &dyn Random,
        config: super::Config,
    ) -> Result<ServerId, OpenError> {
        let (store, _) = Store::create_as(fs, random, config, true)?;
        Ok(store.server())
    }

    /// Opens the store as a member of a cluster (section 7.1): the replay
    /// applies as far as the committed position its marker recorded, the
    /// term is the one `state` recorded, and the open writes no entry. A
    /// sign that the member may have lost what it acknowledged is recorded
    /// as a repair, before anything it guards, as `fencing` says (section
    /// 7.5).
    pub(crate) fn open_member(
        fs: Arc<dyn Fs>,
        config: super::Config,
        fencing: Fencing,
    ) -> Result<(Store, Opened), OpenError> {
        Store::start_as(fs, config, super::How::Normal, Some(fencing))
    }

    /// The repair `state` records (section 7.5): what the next start of
    /// this member will find in force, whatever it finds besides.
    pub fn repair_record(&self) -> Option<Repair> {
        self.log.state().values().repair
    }

    /// Whether the repair in force is not recorded yet: a planted defect
    /// ([`Fencing::AfterAnswer`]).
    #[cfg(test)]
    pub(crate) fn repair_unrecorded(&self) -> bool {
        self.fence_unrecorded
    }

    /// Records the repair in force, if it is not recorded yet: a planted
    /// defect's late record ([`Fencing::AfterAnswer`]).
    #[cfg(test)]
    pub(crate) fn record_late_repair(&mut self) -> Result<(), WriteError> {
        if !self.fence_unrecorded {
            return Ok(());
        }
        self.usable()?;
        let fence = self.fence;
        let result = self.log.update_state(|v| {
            if v.repair.is_none() {
                v.repair = fence;
            }
        });
        match result {
            Ok(()) => {
                self.fence_unrecorded = false;
                Ok(())
            }
            Err(e) => Err(self.stop_log(format!("the repair's record failed: {e}"), &e)),
        }
    }

    /// Whether the store is a member of a cluster.
    pub fn is_member(&self) -> bool {
        self.member
    }

    /// What the consensus core starts from (reads the log's entries after
    /// its base).
    pub(crate) fn recovered(&self) -> Result<Recovered, WriteError> {
        self.usable()?;
        let values = *self.log.state().values();
        let base = self.log.base();
        let mut terms = Vec::new();
        let mut largest: Option<(u64, u64)> = None;
        if self.log.durable().index > base.index {
            for e in self.log.read(base.index + 1).map_err(WriteError::Log)? {
                let e = e.map_err(WriteError::Log)?;
                terms.push(e.term);
                let size = e.payload.len() as u64;
                if largest.is_none_or(|(_, s)| size > s) {
                    largest = Some((e.index, size));
                }
            }
        }
        Ok(Recovered {
            server: values.server_id.0,
            start_count: values.start_count,
            term: values.term,
            vote: values.vote.map(|v| v.0),
            base: Pos {
                index: base.index,
                term: base.term,
            },
            terms,
            committed: self.log.committed(),
            published: self.published.position.index,
            largest,
            repair: self.fence,
            unreadable: self.log.ends_unreadable(),
        })
    }

    /// Records `end` as the required end of the repair in force (section
    /// 7.5), both slots of `state` flushed: the end a leader's answer gave,
    /// first or lower. Refused when the member is not in repair; whether a
    /// leader's answer allows it is the core's rule.
    pub(crate) fn record_required_end(&mut self, end: u64) -> Result<(), WriteError> {
        self.usable()?;
        if self.log.state().values().repair.is_none() {
            return Err(WriteError::Rule("a required end recorded out of repair"));
        }
        let repair = Some(Repair {
            required_end: Some(end),
        });
        match self.log.update_state(|v| v.repair = repair) {
            Ok(()) => {
                self.fence = repair;
                Ok(())
            }
            Err(e @ LogError::State(crate::state::StateError::Refused(_))) => {
                Err(WriteError::Log(e))
            }
            Err(e) => Err(self.stop_log(format!("the required end's record failed: {e}"), &e)),
        }
    }

    /// Clears the repair record (section 7.5: the member leaves repair),
    /// both slots of `state` flushed, before the member's first vote or
    /// acknowledgement. Refused unless `state` records a known required end
    /// and the log is durable through it; that the log is its leader's
    /// through it, by the hash chain, is the core's to have checked.
    pub(crate) fn leave_repair(&mut self) -> Result<(), WriteError> {
        self.leave_repair_as(true)
    }

    /// [`Store::leave_repair`]; without `durable`, a planted defect
    /// (`consensus::Plant::LeaveUndurable`) that leaves before the log is
    /// durable through the required end.
    pub(crate) fn leave_repair_as(&mut self, durable: bool) -> Result<(), WriteError> {
        self.usable()?;
        let Some(Repair {
            required_end: Some(end),
        }) = self.log.state().values().repair
        else {
            return Err(WriteError::Rule(
                "a repair left with no required end recorded",
            ));
        };
        if durable && self.log.durable().index < end {
            return Err(WriteError::Rule(
                "a repair left before the log is durable through its required end",
            ));
        }
        match self.log.update_state(|v| v.repair = None) {
            Ok(()) => {
                self.fence = None;
                Ok(())
            }
            Err(e) => Err(self.stop_log(format!("the repair's clearing failed: {e}"), &e)),
        }
    }

    /// Sets the planted defect that records a term or a vote alone in one
    /// slot of `state` (`consensus::Plant::TermOneSlot`).
    #[cfg(test)]
    pub(crate) fn plant_term_once(&mut self) {
        self.log.state_mut().term_once = true;
    }

    /// Records the term and the vote in `state`, both slots flushed
    /// (section 7.1: before a vote or an append is answered).
    pub(crate) fn save_term(
        &mut self,
        term: u64,
        vote: Option<ServerId>,
    ) -> Result<(), WriteError> {
        self.usable()?;
        let result = self.log.update_state(|v| {
            v.term = term;
            v.vote = vote.map(crate::state::ServerId);
        });
        match result {
            Ok(()) => Ok(()),
            Err(e) => Err(self.stop_log(format!("the term's record failed: {e}"), &e)),
        }
    }

    /// Appends the leader's entries to the log, unapplied, each checked to
    /// land where the leader has it with the hash it has. A batch the log
    /// cannot hold in one write is flushed in pieces: the entries are
    /// acknowledged only after the flush the core asks for next.
    pub(crate) fn append_wire(&mut self, entries: &[Wire]) -> Result<(), WriteError> {
        self.usable()?;
        for e in entries {
            let mut placed = self.log.append(e.term, e.kind, e.file, &e.payload);
            if let Err(LogError::BatchFull) = placed {
                if let Err(f) = self.log.flush_batch(None) {
                    return Err(self.stop_log(format!("the log's flush failed: {f}"), &f));
                }
                placed = self.log.append(e.term, e.kind, e.file, &e.payload);
            }
            match placed {
                Ok(p) if p.index == e.index && p.hash == e.hash => {}
                Ok(_) => {
                    return Err(self.stop(
                        "the leader's entry does not continue this log's chain where it says",
                    ))
                }
                Err(e) if self.log.is_poisoned() => {
                    return Err(self.stop_log(e.to_string(), &e));
                }
                Err(e) => return Err(WriteError::Log(e)),
            }
        }
        Ok(())
    }

    /// Appends the leader's own entry of term `term` to the log's open
    /// batch, unapplied: it is applied when committed.
    pub(crate) fn propose(
        &mut self,
        term: u64,
        file: u64,
        payload: &crate::entry::Payload,
    ) -> Result<Wire, WriteError> {
        self.usable()?;
        let bytes = payload.encode().map_err(WriteError::Payload)?;
        let kind = payload.kind().code();
        match self.log.append(term, kind, file, &bytes) {
            Ok(p) => Ok(Wire {
                index: p.index,
                term: p.term,
                kind,
                file,
                payload: bytes,
                hash: p.hash,
            }),
            Err(e) if self.log.is_poisoned() => Err(self.stop_log(e.to_string(), &e)),
            Err(e) => Err(WriteError::Log(e)),
        }
    }

    /// Flushes the open batch, recording `committed` in the marker, and
    /// returns the durable entry.
    pub(crate) fn flush_member(&mut self, committed: u64) -> Result<Pos, WriteError> {
        self.usable()?;
        match self.log.flush_batch(Some(committed)) {
            Ok(p) => Ok(Pos {
                index: p.index,
                term: p.term,
            }),
            Err(e) => Err(self.stop_log(format!("the log's flush failed: {e}"), &e)),
        }
    }

    /// Records `committed` in the marker (it never goes down), which also
    /// confirms it for a cut.
    pub(crate) fn set_committed(&mut self, committed: u64) -> Result<(), WriteError> {
        self.usable()?;
        match self.log.set_committed(committed) {
            Ok(()) => Ok(()),
            Err(e @ LogError::Refused(_)) => Err(WriteError::Log(e)),
            Err(e) => Err(self.stop_log(format!("the committed position: {e}"), &e)),
        }
    }

    /// Cuts the log from `from` (section 7.1), after recording `committed`.
    pub(crate) fn cut(&mut self, committed: u64, from: u64) -> Result<(), WriteError> {
        self.set_committed(committed)?;
        match self.log.cut(from) {
            Ok(_) => Ok(()),
            Err(e) if self.log.is_poisoned() => Err(self.stop_log(e.to_string(), &e)),
            Err(e) => Err(WriteError::Log(e)),
        }
    }

    /// Applies the committed entries after the published one, through
    /// `through`, each once, in order, and publishes them (section 7.1).
    /// Never past the committed position the marker records, whatever
    /// `through` says. The entries are read and applied in pieces
    /// ([`APPLY_ENTRIES`], [`APPLY_BYTES`]); when the pages waiting for a
    /// checkpoint pass their budget, what is applied is published and
    /// checkpointed, and the application goes on.
    pub(crate) fn publish(&mut self, through: u64) -> Result<u64, WriteError> {
        self.publish_within(through, self.log.committed())
    }

    /// [`Store::publish`] within `bound`: the committed position, but for
    /// the simulator's planted defect (`consensus::Plant::PublishDurable`).
    pub(crate) fn publish_within(&mut self, through: u64, bound: u64) -> Result<u64, WriteError> {
        self.usable()?;
        let through = through.min(bound).min(self.log.durable().index);
        while self.published.position.index < through {
            let from = self.published.position.index + 1;
            let mut bytes = 0u64;
            let mut piece = Vec::new();
            for e in self.log.read(from).map_err(WriteError::Log)? {
                let e = e.map_err(WriteError::Log)?;
                let len = e.payload.len() as u64;
                // A piece holds one entry whatever its size, and more only
                // within the budget.
                if e.index > through
                    || piece.len() >= APPLY_ENTRIES
                    || (!piece.is_empty() && bytes + len > APPLY_BYTES)
                {
                    break;
                }
                bytes += len;
                piece.push(e);
            }
            if piece.is_empty() {
                return Err(self.stop(format!("the log holds no entry {from} to apply")));
            }
            self.apply_piece(&piece)?;
        }
        Ok(self.published.position.index)
    }

    /// Applies committed entries read from the log, in order, and
    /// publishes the last.
    fn apply_piece(&mut self, piece: &[crate::log::Entry]) -> Result<(), WriteError> {
        let mut last = self.published.position;
        for e in piece {
            let entry = Entry {
                index: e.index,
                term: e.term,
                kind: e.kind,
                file: e.file,
                payload: &e.payload,
                hash: Hash(e.hash),
            };
            let mut applied = apply_entry(&self.pages, &entry, Purpose::Entry);
            if let Err(NotApplied::Space(SpaceError::CheckpointNeeded { .. })) = applied {
                // What is applied is committed and durable.
                self.publish_at(last)?;
                self.checkpoint_member()?;
                applied = apply_entry(&self.pages, &entry, Purpose::Entry);
            }
            match applied {
                Ok(_) => {}
                Err(NotApplied::Space(space)) => {
                    return Err(self.stop(format!(
                        "no space to apply committed entry {}: {space}",
                        entry.index
                    )))
                }
                Err(NotApplied::Apply(error)) => {
                    return Err(self.stop(format!(
                        "committed entry {} cannot be applied: {error}",
                        entry.index
                    )))
                }
            }
            last = Position {
                index: e.index,
                term: e.term,
                hash: Hash(e.hash),
            };
            #[cfg(test)]
            {
                // A schedule of thousands of trees leaves the roots out
                // ([`Store::record_roots`]): each costs every tree's name.
                let roots = if self.record_roots {
                    newest_root_hashes(&self.pages)
                } else {
                    Vec::new()
                };
                self.applied.push((e.index, e.hash, roots));
            }
        }
        self.publish_at(last)
    }

    /// Publishes the version of applied entry `last`.
    pub(super) fn publish_at(&mut self, last: Position) -> Result<(), WriteError> {
        if last.index == self.published.position.index {
            return Ok(());
        }
        let pin = match pin_version(&self.pages, PinOf::Newest(last.index)) {
            Ok(pin) => pin,
            Err(e) => return Err(self.stop(format!("the version of entry {}: {e}", last.index))),
        };
        self.published = Version {
            position: last,
            pin: Arc::new(pin),
        };
        Ok(())
    }

    /// Takes a checkpoint of the published state, which retires the log as
    /// far as the checkpoints kept allow, and frees what it can. Any
    /// failure stops the store: a member that cannot checkpoint cannot
    /// apply what is committed (section 7.5, repair, is not built).
    pub(crate) fn checkpoint_member(&mut self) -> Result<(), WriteError> {
        match self.checkpoint_as(None) {
            Ok(_) => Ok(()),
            Err(CheckpointFailed::Stopped(why)) => Err(WriteError::Stopped(why)),
            Err(CheckpointFailed::NoSpace(why)) if self.stopped.is_some() => {
                Err(WriteError::NoSpace(why))
            }
            Err(e) => Err(self.stop(format!("a member's checkpoint: {e}"))),
        }
    }

    /// The hashes of the published state's trees, by name: equal on every
    /// member at the same entry (section 12).
    pub fn root_hashes(&self) -> Vec<(TreeName, Hash)> {
        self.published
            .pin
            .roots()
            .iter()
            .map(|(name, root)| (name.clone(), root.hash))
            .collect()
    }

    /// Whether each entry applied records the hashes of the state's trees
    /// after it (tests): a fixed schedule that writes thousands of trees
    /// leaves them out while it does, since each record costs every tree.
    #[cfg(test)]
    pub(crate) fn record_roots(&mut self, record: bool) {
        self.record_roots = record;
    }

    /// Each entry applied since the last call, with its hash and the hashes
    /// of the state's trees right after it: what the simulator compares
    /// between members at every entry (section 12).
    #[cfg(test)]
    pub(crate) fn take_applied(&mut self) -> Vec<Applied> {
        std::mem::take(&mut self.applied)
    }

    /// The durable entries from `from` through at most `to`, to send to
    /// another member: the first, then as many more as keep their payloads
    /// within `max_bytes`, and none whose payload is past `max_entry`.
    pub(crate) fn read_wire(
        &self,
        from: u64,
        to: u64,
        max_bytes: u64,
        max_entry: u64,
    ) -> Result<Vec<Wire>, WriteError> {
        self.usable()?;
        let mut out = Vec::new();
        if from > to {
            return Ok(out);
        }
        let mut bytes = 0u64;
        for e in self.log.read(from).map_err(WriteError::Log)? {
            let e = e.map_err(WriteError::Log)?;
            if e.index > to {
                break;
            }
            let len = e.payload.len() as u64;
            if len > max_entry || (!out.is_empty() && bytes + len > max_bytes) {
                break;
            }
            bytes += len;
            out.push(Wire {
                index: e.index,
                term: e.term,
                kind: e.kind,
                file: e.file,
                payload: e.payload,
                hash: e.hash,
            });
        }
        Ok(out)
    }

    /// The term and hash of the log's entry at `index`: the base's, or a
    /// durable entry's; `None` when the log holds none there.
    pub fn entry_at(&self, index: u64) -> Result<Option<(u64, [u8; 32])>, WriteError> {
        let base = self.log.base();
        if index == base.index {
            return Ok(Some((base.term, base.hash)));
        }
        if index < base.index || index > self.log.durable().index {
            return Ok(None);
        }
        let entries = self.read_wire(index, index, u64::MAX, u64::MAX)?;
        Ok(entries
            .first()
            .filter(|e| e.index == index)
            .map(|e| (e.term, e.hash)))
    }

    /// The hash of the log's entry at `index` ([`Store::entry_at`]).
    pub fn entry_hash(&self, index: u64) -> Result<Option<[u8; 32]>, WriteError> {
        Ok(self.entry_at(index)?.map(|e| e.1))
    }

    /// Whether the log ends at a place it could not read and takes no
    /// append until a cut gives up what may follow (section 6.3).
    pub fn log_ends_unreadable(&self) -> bool {
        self.log.ends_unreadable()
    }

    /// The committed position the marker records.
    pub fn committed_position(&self) -> u64 {
        self.log.committed()
    }

    /// The term and vote `state` records.
    pub fn saved_term(&self) -> (u64, Option<ServerId>) {
        let v = self.log.state().values();
        (v.term, v.vote.map(|v| v.0))
    }

    /// The durable entry: its index, term and hash.
    pub fn durable_entry(&self) -> (u64, u64, [u8; 32]) {
        let d = self.log.durable();
        (d.index, d.term, d.hash)
    }

    /// The entry before the first one the log holds: what a member can send
    /// from ([`crate::log::Log::base`]).
    pub fn log_base(&self) -> Pos {
        let b = self.log.base();
        Pos {
            index: b.index,
            term: b.term,
        }
    }
}
