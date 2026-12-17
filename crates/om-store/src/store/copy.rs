//! A copy of a member's state between stores (`docs/server-storage.md`
//! section 7.5, "State, as built"): a leader's pins and answers, and a
//! member's walk and install. Reached only through
//! [`crate::consensus::Member`], which runs what its core asks.
//!
//! A copy that cannot go on for its member's own reasons (no room, a page
//! that fails to write, a root that does not read back) is dropped and the
//! member goes on: the leader offers again. A failure the page file latches
//! (a growth whose allocation failed to write, say) stops the store, as any
//! does, and so does a failure from the install's flush on; the store
//! opens on the old state or the installed one (server-storage-format.md
//! 6.8).

use std::sync::Arc;

use super::{Position, Store, WriteError};
use crate::apply::{StoreTree, TreeId};
use crate::copy::{Give, Receiving, Serving, Taken, Want};
use crate::entry::ServerId;
use crate::log::{self, LogError};
use crate::page::{Fault, Hash, Page, PageNo, PageStore, Root, StoreError, TreeName};
use crate::pagefile::{CopyError, EntryId, PageFile, Purpose, Unit};

/// The page file as a copy's staged state is read before its install: every
/// page from memory or the file, never through the cache, since nothing
/// names the copy's pages yet and a copy dropped gives their numbers back.
/// Only read: it takes no unit of work.
struct Fresh<'a>(&'a PageFile);

impl PageStore for Fresh<'_> {
    type Entry<'b>
        = Unit<'b>
    where
        Self: 'b;

    fn read(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault> {
        self.0.read_fresh(number, hash)
    }

    fn trees(&self) -> Vec<(TreeName, Root)> {
        self.0.trees()
    }

    fn root(&self, name: &TreeName) -> Option<Root> {
        self.0.root(name)
    }

    fn begin(&self) -> Result<Unit<'_>, StoreError> {
        Err(StoreError::Failed(
            "a copy's staged state is only read".into(),
        ))
    }
}

/// What a leader offers for a copy: the state's entry and its number of
/// trees, in this build's tree format, and the digest of its table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offered {
    pub at: EntryId,
    pub trees: u32,
    /// The most pages the state can have: the pages the leader's file held
    /// in use when it pinned it.
    pub pages: u64,
    /// The digest of the state's table ([`crate::copy::table_digest`]).
    pub digest: Hash,
}

/// What a complete copy's staged state holds, read before its install.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Staged {
    /// Its open groups.
    groups: u64,
    /// The pages they hold together for their later application.
    held: u64,
}

/// What an install did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Installed {
    pub at: EntryId,
    /// The log held the installed entry and was kept; otherwise it was
    /// discarded and begins after it.
    pub kept_log: bool,
}

/// A copy a leader holds, as the simulator sees it: the member, the copy's
/// number, the member's start and the entry pinned.
#[cfg(test)]
pub(crate) type Pinned = (ServerId, u64, u64, u64);

impl Store {
    /// The offer of copy `copy` to member `to`'s start `start`: the one
    /// already pinned for it, or the newest checkpoint pinned anew, which
    /// replaces any other copy for that member. `None` when no checkpoint
    /// can be pinned now: nothing is offered.
    pub(crate) fn offer_state(
        &mut self,
        to: ServerId,
        copy: u64,
        start: u64,
    ) -> Result<Option<Offered>, WriteError> {
        self.usable()?;
        if !self
            .serving
            .get(&to)
            .is_some_and(|s| s.copy == copy && s.start == start)
        {
            self.serving.remove(&to);
            match Serving::pin(&self.pages, copy, start) {
                #[allow(unused_mut)]
                Ok(mut serving) => {
                    #[cfg(test)]
                    if let Some(forge) = self.forge_pins {
                        serving.forge(forge);
                    }
                    self.serving.insert(to, serving);
                }
                Err(_) => return Ok(None),
            }
        }
        let s = &self.serving[&to];
        Ok(Some(Offered {
            at: s.at,
            trees: s.trees().len() as u32,
            pages: s.pages,
            digest: s.digest,
        }))
    }

    /// What copy `copy` to member `to` gives for `want`, within
    /// `max_bytes`; `None` when no such copy is pinned.
    pub(crate) fn give_state(
        &self,
        to: ServerId,
        copy: u64,
        want: &Want,
        max_bytes: u64,
    ) -> Option<Give> {
        let s = self.serving.get(&to).filter(|s| s.copy == copy)?;
        Some(s.give(&self.pages, want, max_bytes))
    }

    /// Ends the copy pinned for member `to`, or every copy.
    pub(crate) fn unpin(&mut self, to: Option<ServerId>) {
        match to {
            Some(to) => {
                self.serving.remove(&to);
            }
            None => self.serving.clear(),
        }
    }

    /// Whether a copy is under way.
    #[cfg(test)]
    pub(crate) fn copy_open(&self) -> bool {
        self.copying.is_some()
    }

    /// The member's own pages the copy under way keeps.
    #[cfg(test)]
    pub(crate) fn copy_kept_pages(&self) -> Vec<crate::page::PageNo> {
        self.copying
            .as_ref()
            .map(|r| r.kept_pages())
            .unwrap_or_default()
    }

    /// Why each complete copy was refused before its install wrote
    /// anything, oldest first.
    #[cfg(test)]
    pub(crate) fn copy_refusals(&self) -> &[String] {
        &self.copy_refusals
    }

    /// Sets the planted defect of a copy (`consensus::Plant`).
    #[cfg(test)]
    pub(crate) fn plant_copy(&mut self, plant: super::CopyPlant) {
        self.copy_plant = Some(plant);
    }

    /// The copy under way: whether its whole table is taken, and the pages
    /// it received.
    #[cfg(test)]
    pub(crate) fn copy_progress(&self) -> Option<(bool, u64)> {
        self.copying.as_ref().map(|r| r.progress())
    }

    /// Why each copy was dropped part way, oldest first.
    #[cfg(test)]
    pub(crate) fn copy_drops(&self) -> &[String] {
        &self.copy_drops
    }

    /// Makes this store a leader whose offers and tables are wrong, its
    /// digests computed over them ([`crate::copy::Serving::forge`]), from
    /// its next pin on.
    #[cfg(test)]
    pub(crate) fn forge_pins(&mut self, forge: Option<crate::copy::Forge>) {
        self.forge_pins = forge;
    }

    /// The checkpoint pinned for member `to`, as it is on the leader's disk
    /// whatever a test forged: its entry's index, and each tree's name and
    /// its root's hash.
    #[cfg(test)]
    pub(crate) fn pinned_table(&self, to: ServerId) -> Option<(u64, Vec<(TreeName, Hash)>)> {
        let s = self.serving.get(&to)?;
        Some((s.entry()?, s.pinned_table()?))
    }

    /// Every page of every tree of the newest version read back, each
    /// checked against the hash its parent holds: the number of pages, or
    /// the first that fails.
    #[cfg(test)]
    pub(crate) fn trees_whole(&self) -> Result<u64, String> {
        use crate::page::PageStore;
        let mut pages = 0;
        for (name, root) in self.pages.trees() {
            let mut stack = vec![(root.page, root.hash)];
            while let Some((n, h)) = stack.pop() {
                let page = self
                    .pages
                    .read_fresh(n, &h)
                    .map_err(|f| format!("tree {name}, page {n}: {f}"))?;
                pages += 1;
                stack.extend(page.references());
            }
        }
        Ok(pages)
    }

    /// The copies pinned.
    #[cfg(test)]
    pub(crate) fn pinned(&self) -> Vec<Pinned> {
        self.serving
            .iter()
            .filter_map(|(to, s)| Some((*to, s.copy, s.start, s.entry()?)))
            .collect()
    }

    /// Planted (`consensus::Plant::PinReleasedEarly`): the pin of the copy
    /// for member `to` ends while the copy goes on.
    #[cfg(test)]
    pub(crate) fn release_pin_early(&mut self, to: ServerId) {
        if let Some(s) = self.serving.get_mut(&to) {
            s.release_pin();
        }
    }

    /// Begins a copy of a state at `at` of `trees` trees, whose table has
    /// the digest `digest`, and at most `pages` pages, replacing any other.
    /// Not begun (`false`) when the state is not past the published entry,
    /// or the page file refuses it: the page file's versions only move on,
    /// and the pages the copy must take at the least do not fit.
    pub(crate) fn begin_state_copy(
        &mut self,
        at: EntryId,
        trees: u32,
        pages: u64,
        digest: Hash,
    ) -> Result<bool, WriteError> {
        self.usable()?;
        self.copying = None;
        if at.index <= self.published.position.index {
            return Ok(false);
        }
        let own = self.published.pin.clone();
        match Receiving::begin(&self.pages, own, at, trees, digest, pages) {
            #[allow(unused_mut)]
            Ok(mut r) => {
                #[cfg(test)]
                if let Some(plant) = self.copy_plant {
                    r.plant(plant);
                }
                self.copying = Some(r);
                Ok(true)
            }
            // A failure the page file latched (an allocation that failed
            // to write, say) stops the store, as any latched failure does;
            // anything else refuses the copy, and the member goes on.
            Err(e) if self.pages.failed() => {
                Err(self.stop(format!("a copy's page file failed: {e}")))
            }
            Err(_) => Ok(false),
        }
    }

    /// Planted (`consensus::Plant::RowsComparedAgain`): the copy, going on
    /// under a new offer of the same state, compares its rows again
    /// ([`Receiving::continued`]).
    #[cfg(test)]
    pub(crate) fn continue_state_copy(&mut self) {
        if let Some(r) = self.copying.as_mut() {
            r.continued();
        }
    }

    /// What the copy asks next; `None` without a copy.
    pub(crate) fn state_want(&self) -> Option<Want> {
        self.copying.as_ref().map(|r| r.want())
    }

    /// Takes an answer into the copy: what it took, and whether the copy is
    /// complete. `None` without a copy, or when the copy could not go on
    /// and was dropped.
    pub(crate) fn take_state(&mut self, give: &Give) -> Result<Option<(Taken, bool)>, WriteError> {
        self.usable()?;
        let Some(r) = self.copying.as_mut() else {
            return Ok(None);
        };
        match r.take(give) {
            Ok(taken) => Ok(Some((taken, r.complete()))),
            Err(e) => {
                self.copying = None;
                if self.pages.failed() {
                    return Err(self.stop(format!("a copy's page file failed: {e}")));
                }
                #[cfg(test)]
                self.copy_drops.push(e.to_string());
                Ok(None)
            }
        }
    }

    /// Drops the copy: what it took is given back.
    pub(crate) fn drop_state_copy(&mut self) {
        self.copying = None;
    }

    /// Installs the complete copy (section 7.5; server-storage-format.md
    /// 6.8): the page file's install, then the log kept when it holds the
    /// installed entry durable with the same term and hash, otherwise
    /// discarded, then the installed entry published. `None` when there is
    /// nothing to install or the copy could not go on and was dropped.
    /// Refused when the copy is not complete, or the published entry moved
    /// since it began. A failure from the install's flush on stops the
    /// store.
    pub(crate) fn install_state(&mut self) -> Result<Option<Installed>, WriteError> {
        self.usable()?;
        let Some(r) = self.copying.take() else {
            return Ok(None);
        };
        let at = r.at();
        // Refused before anything is written: the log discards no batch
        // that is open (a member's appends are flushed by the actions that
        // follow them, before anything else).
        if self.log.batch_len() > 0 {
            self.copying = Some(r);
            return Err(WriteError::Rule("a copy installed while a batch is open"));
        }
        if r.own_entry() != self.published.position.index || at.index <= r.own_entry() {
            return Err(WriteError::Rule(
                "a copy installed over another version than the one it was compared with",
            ));
        }
        let Some((trees, released)) = r.plan() else {
            return Err(WriteError::Rule("a copy installed before it is complete"));
        };
        // A member that has committed past the state reaches it by its own
        // log: refused, the member as it was (format section 6.8, "Before
        // step 0"). Installed, it kept its log, and every open after it
        // replayed the committed entries past the state from the installed
        // checkpoint, the older one retired, with no room the install had
        // set aside for them (the fourth review by experiment of #1896,
        // finding 1). The core never asks for it: it takes an offer only
        // past its published entry, and a member publishes through its
        // committed position in the step that records it.
        let committed = self.log.committed();
        if committed > at.index {
            return self.copy_refused(format!(
                "the member has committed through entry {committed}, past the state at entry {}: \
                 it reaches that state by its own log",
                at.index
            ));
        }
        // The staged state, read before anything is written: it must be
        // the state the offer named (format section 6.8, "Before step 0").
        // A contradiction drops the copy, the member as it was.
        let staged = match self.staged(at, &trees) {
            Ok(staged) => staged,
            Err(why) => return self.copy_refused(why),
        };
        // Pages of the published version waiting in memory are written
        // first: the install's checkpoint writes only what its new trees
        // reach through pages in memory.
        if self.pages.waiting() > 0 {
            self.checkpoint_member()?;
        }
        // Whether the log is kept: it holds the state's entry, durable, with
        // its hash. Decided now, and recorded with the install in `state`,
        // both slots flushed, before the install's checkpoint: an open after
        // a crash finishes the install as the record says, never by the
        // shape of the disk (format section 6.8).
        let holds = at.index <= self.log.durable().index
            && self.entry_at(at.index)? == Some((at.term, at.hash.0));
        // Planted: kept whenever the log reaches the state's index.
        #[cfg(test)]
        let holds = holds
            || (self.copy_plant == Some(super::CopyPlant::KeptByIndex)
                && at.index <= self.log.durable().index);
        // Everything the rest of the install could refuse for a reason
        // known now is checked before the record (format section 6.8,
        // "Before step 0"): the page file's own rules of the install, and
        // what the log's discard needs, a state before the log's last index
        // and a number for the segment that begins after it. Without them,
        // a state at the last index was installed and retired the older
        // checkpoint before its discard was refused, and every open then
        // refused it the same way (the fourth review by reading of #1896,
        // finding 4).
        let mut copy = r.into_copy();
        match copy.check(&trees, &released) {
            Ok(()) => {}
            Err(CopyError::Refused(why)) if !self.pages.failed() => {
                return Err(self.stop(format!("a copy's install was refused: {why}")));
            }
            Err(e) => return Err(self.stop(format!("a copy's install failed: {e}"))),
        }
        let position = log::Position {
            index: at.index,
            term: at.term,
            hash: at.hash.0,
        };
        #[cfg(test)]
        let discard_unchecked = self.copy_plant == Some(super::CopyPlant::DiscardUnchecked);
        #[cfg(not(test))]
        let discard_unchecked = false;
        if !holds && !discard_unchecked {
            match self.log.discardable(position) {
                Ok(()) => {}
                Err(e @ LogError::Refused(_)) => {
                    return self.copy_refused(format!("the log's discard: {e}"));
                }
                Err(e) => return Err(self.stop_log(format!("the log's discard: {e}"), &e)),
            }
            // The segment the discard begins is made now, its room
            // allocated and flushed (`Log::prepare`), so that a disk with
            // room for the copy and less than a segment refuses the
            // install here, rather than after the older checkpoint is
            // retired, when every open would need that segment again.
            match self.log.prepare() {
                Ok(()) => {}
                Err(e @ (LogError::NoSpace(_) | LogError::Refused(_))) => {
                    return self.copy_refused(format!("the log's next segment: {e}"));
                }
                Err(e) => return Err(self.stop_log(format!("the log's next segment: {e}"), &e)),
            }
        }
        // The room the installed state and the open after it need, set
        // aside before the record (format section 6.8, "Before step 0"),
        // the copy's pages set aside and not taken given back first: what
        // the installed state's open groups hold for their later
        // application (section 6.9) past what the member's own hold now,
        // set aside; and, free besides, the install's checkpoint's meta
        // stream for the new table and the floor an open computes from
        // that table. Measured against the table now, the install could
        // succeed and every open after it find no room for the new
        // table's floor (the narrow re-check of #1896's round 4). A disk
        // that cannot give it refuses the install, the member as it was
        // (the log's next segment made); from the record on, the groups'
        // room only goes back.
        copy.release_promise();
        let room = self.pages.space().groups;
        let more = staged.held.saturating_sub(room);
        let names: usize = trees.iter().map(|(n, _)| n.as_bytes().len()).sum();
        #[cfg(test)]
        let old_floor = self.copy_plant == Some(super::CopyPlant::RoomOfOldTable);
        #[cfg(not(test))]
        let old_floor = false;
        #[cfg(test)]
        let after_record = self.copy_plant == Some(super::CopyPlant::RoomAfterRecord);
        #[cfg(not(test))]
        let after_record = false;
        let held = if after_record {
            Ok(())
        } else if old_floor {
            self.pages.hold(at.index + 1, more, Purpose::Recovery)
        } else {
            self.pages
                .hold_install(at.index + 1, more, trees.len(), names)
        };
        if let Err(e) = held {
            return self.copy_refused(format!(
                "the room the installed state and its next open need: {e}"
            ));
        }
        // The number of the install's checkpoint, taken now from the page
        // file's sequence: no other checkpoint of this process is given it,
        // whether or not this install writes its checkpoint. The record
        // names it, so in this process only the checkpoint this install
        // writes can match the record, whether or not a failed install
        // cleared it; after a restart, the open clears a record whose
        // checkpoint is not the newest before it takes any checkpoint
        // (format section 6.8). Planted
        // (`consensus::Plant::InstallNumberShared`): the number left free
        // for the member's own next checkpoint, and the record left on a
        // failed install.
        #[cfg(test)]
        let shared = self.copy_plant == Some(super::CopyPlant::NumberShared);
        #[cfg(not(test))]
        let shared = false;
        let number = if shared {
            self.pages.next_checkpoint()
        } else {
            match self.pages.reserve_checkpoint_number() {
                Some(n) => n,
                None => {
                    self.pages.unhold(more);
                    return Err(WriteError::Rule("checkpoint numbers are exhausted"));
                }
            }
        };
        let record = crate::state::Install {
            checkpoint: number,
            index: at.index,
            term: at.term,
            hash: at.hash.0,
            keep_log: holds,
        };
        #[cfg(test)]
        let unrecorded = self.copy_plant == Some(super::CopyPlant::Unrecorded);
        #[cfg(not(test))]
        let unrecorded = false;
        if !unrecorded {
            if let Err(e) = self.log.update_state(|v| v.install = Some(record)) {
                return Err(self.stop_log(format!("the install's record: {e}"), &e));
            }
        }
        match copy.install(&trees, &released, (!shared).then_some(number)) {
            Ok(_) => {}
            Err(CopyError::Space(_) | CopyError::Root { .. }) if !self.pages.failed() => {
                // The install never took effect: its record goes. Left in
                // place, it is still never obeyed: it names a checkpoint
                // number no checkpoint will carry. Planted
                // (`consensus::Plant::RecordLeftOnFailure`): left.
                #[cfg(test)]
                let left = shared || self.copy_plant == Some(super::CopyPlant::RecordLeft);
                #[cfg(not(test))]
                let left = false;
                self.pages.unhold(more);
                if !left {
                    if let Err(e) = self.log.update_state(|v| v.install = None) {
                        return Err(self.stop_log(format!("the install's record: {e}"), &e));
                    }
                }
                return Ok(None);
            }
            Err(CopyError::Refused(why)) if !self.pages.failed() => {
                return Err(self.stop(format!("a copy's install was refused: {why}")));
            }
            Err(e) => return Err(self.stop(format!("a copy's install failed: {e}"))),
        }
        // Planted (`RoomAfterRecord`, `b413de041`'s install): the groups'
        // room held only now, once the older checkpoint is retired.
        if after_record {
            if let Err(e) = self.pages.hold(at.index + 1, more, Purpose::Recovery) {
                return Err(self.stop(format!(
                    "the room the installed state's open groups hold: {e}"
                )));
            }
        }
        // The groups the installed state has open hold the room for their
        // later application, as at an open (section 6.9): set aside before
        // the record, and what the old state's groups held past it goes
        // back now.
        self.pages.unhold(room.saturating_sub(staged.held));
        self.groups = staged.groups;
        #[cfg(test)]
        let marker_kept = self.copy_plant == Some(super::CopyPlant::MarkerKept);
        #[cfg(not(test))]
        let marker_kept = false;
        #[cfg(test)]
        let log_kept = self.copy_plant == Some(super::CopyPlant::LogKept);
        #[cfg(not(test))]
        let log_kept = false;
        if log_kept || holds {
            // Planted (`log_kept`): the log left as it is, whatever it holds.
            if holds && self.log.committed() < at.index {
                self.set_committed(at.index)?;
            }
            if let Err(e) = self.log.update_state(|v| v.install = None) {
                return Err(self.stop_log(format!("the install's record: {e}"), &e));
            }
        } else if let Err(e) = self.log.discard_as(position, !marker_kept) {
            return Err(self.stop_log(format!("the log's discard for an install: {e}"), &e));
        }
        self.publish_at(Position {
            index: at.index,
            term: at.term,
            hash: Hash(at.hash.0),
        })?;
        #[cfg(test)]
        self.applied.push((
            at.index,
            at.hash.0,
            super::member::newest_root_hashes(&self.pages),
        ));
        Ok(Some(Installed {
            at,
            kept_log: holds,
        }))
    }

    /// Reads the staged state of a complete copy at `at`, its table of
    /// trees `trees` in name order, before the install writes anything
    /// (format section 6.8, "Before step 0"), through its store tree, every
    /// page read from memory or the file:
    /// - the state's own last entry applied must be the offer's, index,
    ///   term and hash (a state past entry 0 has a store tree);
    /// - the table must name exactly the trees the store tree accounts for
    ///   (format section 5.3): itself, a file's tree for each file of its
    ///   catalog, and a group's tree for each open group.
    ///
    /// The offer's entry and the state's, and the table and the state's
    /// trees, are fields the protocol relates, so a copy that breaks one is
    /// malformed (section 7.1, "Trust"). Why, when it is refused.
    fn staged(&self, at: EntryId, trees: &[(TreeName, Root)]) -> Result<Staged, String> {
        let fresh = Fresh(&self.pages);
        let store = TreeId::Store.name();
        let Some((_, root)) = trees.iter().find(|(n, _)| *n == store) else {
            return Err(format!("a state at entry {} has no store tree", at.index));
        };
        let state = StoreTree::open(&fresh, *root).map_err(|e| e.to_string())?;
        let applied = state.applied().map_err(|e| e.to_string())?;
        #[cfg(test)]
        let unchecked = self.copy_plant == Some(super::CopyPlant::OfferUnchecked);
        #[cfg(not(test))]
        let unchecked = false;
        if (applied.index, applied.term, applied.hash) != (at.index, at.term, at.hash) && !unchecked
        {
            return Err(format!(
                "the offer names entry {} of term {}, and the state's own last entry applied is \
                 {} of term {}{}",
                at.index,
                at.term,
                applied.index,
                applied.term,
                if (applied.index, applied.term) == (at.index, at.term) {
                    ", another hash"
                } else {
                    ""
                }
            ));
        }
        // The table against the trees the store tree accounts for: each one
        // the table holds, and as many. One past the table's count stops
        // the listing, so nothing is held by a count the state gives.
        #[cfg(test)]
        let unchecked = self.copy_plant == Some(super::CopyPlant::TableUnchecked);
        #[cfg(not(test))]
        let unchecked = false;
        let held = |name: &TreeName| trees.binary_search_by(|(n, _)| n.cmp(name)).is_ok();
        let mut counted = 1usize;
        let mut other = None;
        let mut count = |name: TreeName| {
            counted += 1;
            if !held(&name) {
                other.get_or_insert(name);
            }
            if counted > trees.len() {
                return Err(crate::apply::Error::Malformed("more trees than the table"));
            }
            Ok(())
        };
        let mut staged = Staged { groups: 0, held: 0 };
        let listed =
            state
                .each_file_id(|id| count(TreeId::File(id).name()))
                .and_then(|()| {
                    state.each_group(|id, row| {
                        // The room its open groups hold, added with a check: a
                        // count a state gives is not room the member has.
                        staged.groups += 1;
                        staged.held = staged.held.checked_add(row.held).ok_or(
                            crate::apply::Error::Malformed(
                                "open groups that hold more pages than a count holds",
                            ),
                        )?;
                        count(TreeId::Group(id).name())
                    })
                });
        match listed {
            Ok(()) => {}
            Err(crate::apply::Error::Malformed("more trees than the table")) => {}
            Err(e) => return Err(e.to_string()),
        }
        if (counted != trees.len() || other.is_some()) && !unchecked {
            let accounted = if counted > trees.len() {
                format!("more than {}", trees.len())
            } else {
                counted.to_string()
            };
            return Err(format!(
                "the table names {} trees, and the state's store tree accounts for {accounted}{}",
                trees.len(),
                other.map_or(String::new(), |n| format!(
                    ", {n} among them, which the table does not name"
                ))
            ));
        }
        // The room the open groups hold, against what a page file can
        // have: more is room no member can set aside, and the page file's
        // projection of its growth sized a meta stream for a file of that
        // many pages (the re-check of #1896's round 6, finding 2).
        if staged.held > crate::pagefile::MAX_FILE_PAGES {
            return Err(format!(
                "open groups that hold {} pages, more pages than a page file can have",
                staged.held
            ));
        }
        Ok(staged)
    }

    /// A complete copy refused before its install wrote anything: dropped,
    /// what it took given back, and the member goes on as it was; unless
    /// the page file latched a failure meanwhile, which stops the store.
    fn copy_refused(&mut self, why: String) -> Result<Option<Installed>, WriteError> {
        self.copying = None;
        if self.pages.failed() {
            return Err(self.stop(format!("a copy's install: {why}")));
        }
        #[cfg(test)]
        {
            self.copy_refusals.push(why);
        }
        Ok(None)
    }
}
