//! What an operation runs against ([`super::run`]): the file's tree as the
//! engine holds it ([`Hold`], [`Transaction`]) and its lock table
//! ([`Locks`]). Both keep what the engine needs to take the operation's
//! effects back when they cannot be stored.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use om_hbam::slot::be_uint;
use om_hbam::OwnedNode;
use om_protocol::write::{Conflict, KeyPath};

#[cfg(any(test, debug_assertions))]
use om_store::draft::Frozen;

#[cfg(any(test, debug_assertions))]
use super::backing::store::Beneath;
use super::backing::{Backing, SavepointEnd};
#[cfg(any(test, debug_assertions))]
use super::paged::PagedView;
use super::view::{Child, Direction, Head, ReadError, Step, Version, View};
use crate::derived::Derived;
use crate::locks::{LockTable, LockUser};
use crate::recalc::TableBasis;
use crate::store::{IndexId, Store, Writing, Written};

/// How many paths a transaction keeps for [`View::changed_since`] before it
/// keeps an ancestor of some in their stead ([`Changed`]).
const PATHS_KEPT: usize = 1_024;

/// The paths a transaction's writes changed, for [`View::changed_since`]:
/// kept paths in path order, each standing for itself and everything
/// beneath it, none beneath another, and for each proper prefix of a kept
/// path how many kept paths are beneath it. Recording a path looks up its
/// prefixes, so it costs O(d log n) for a path d keys long among n kept
/// paths, whatever the number of writes before it, and the paths it takes
/// in place of are taken out once each. At most [`PATHS_KEPT`] paths are
/// kept, with at most d counts each: past that, the paths beneath the
/// deepest ancestor of the newest path that has two or more beneath it are
/// kept as that ancestor, until the bound holds again (the records of a
/// table op73 or a large commit writes as its records node `[T, 05]`, the
/// counts of a library's members as `[T, 1f, 05]`; at worst, writes spread
/// over more than that many tables, the root). So an answer may be true
/// where nothing changed, never false where something did.
#[derive(Default)]
struct Changed {
    kept: BTreeSet<Vec<Vec<u8>>>,
    beneath: HashMap<Vec<Vec<u8>>, usize>,
}

impl Changed {
    /// Whether `path` or an ancestor of it is kept.
    fn covers(&self, path: &[Vec<u8>]) -> bool {
        (0..=path.len()).any(|n| self.kept.contains(&path[..n]))
    }

    /// Whether `path` is at, above or beneath a kept path.
    fn touches(&self, path: &[Vec<u8>]) -> bool {
        self.covers(path)
            || self
                .kept
                .range::<[Vec<u8>], _>((Bound::Excluded(path), Bound::Unbounded))
                .next()
                .is_some_and(|next| next.starts_with(path))
    }

    /// `path` changed.
    fn add(&mut self, path: Vec<Vec<u8>>) {
        if self.covers(&path) {
            return;
        }
        self.keep(&path);
        let mut at = path;
        while self.kept.len() > PATHS_KEPT {
            let crowded = (0..at.len())
                .rev()
                .find(|&n| self.beneath.get(&at[..n]).is_some_and(|&count| count >= 2));
            let Some(n) = crowded else { break };
            at.truncate(n);
            self.keep(&at);
        }
    }

    /// Keep `path`, which no kept path covers, in place of the kept paths
    /// beneath it.
    fn keep(&mut self, path: &[Vec<u8>]) {
        let below: Vec<Vec<Vec<u8>>> = self
            .kept
            .range::<[Vec<u8>], _>((Bound::Excluded(path), Bound::Unbounded))
            .take_while(|kept| kept.starts_with(path))
            .cloned()
            .collect();
        for kept in below {
            for n in 0..kept.len() {
                if let Some(count) = self.beneath.get_mut(&kept[..n]) {
                    *count -= 1;
                    if *count == 0 {
                        self.beneath.remove(&kept[..n]);
                    }
                }
            }
            self.kept.remove(&kept);
        }
        for n in 0..path.len() {
            match self.beneath.get_mut(&path[..n]) {
                Some(count) => *count += 1,
                None => {
                    self.beneath.insert(path[..n].to_vec(), 1);
                }
            }
        }
        self.kept.insert(path.to_vec());
    }

    /// How many paths are kept (a test's, `checking::tests`).
    #[cfg(all(test, debug_assertions))]
    pub(super) fn len(&self) -> usize {
        self.kept.len()
    }
}

/// What the engine holds of a file for an operation: what the operation
/// needs, and no more (`FileEngine::submit`).
pub enum Hold<'h, 'a> {
    /// Nothing of the tree: only the lock table (op61, op62, op65, a
    /// server script's lock and its release, a session's end).
    LockTable,
    /// The tree, for reading (op60).
    View(&'h Store),
    /// A transaction on the tree (op70, op71, op72, op13, op73, op86's
    /// writes and a find's indexes, op87, op88, op240, a server script's
    /// commit, Set Next Serial Value, the account edits, deferred field work
    /// and a saved found set).
    Transaction(&'h mut Transaction<'a>),
}

/// Why a write of the transaction was not made ([`Transaction::replace`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// What the file cannot hold there, or a write the operation may not
    /// make: the reason, for a log line or a reply.
    Refused(String),
    /// A read the write needed failed (the store engine's; the file
    /// engine's never fail): the transaction met a failed read and is never
    /// stored (docs/server-storage.md 5, "A read that fails").
    Unread(ReadError),
}

/// A refusal's reason; for a failed read, that a read failed and no more:
/// the error names the path read in full (a record's key, an index's key,
/// which is the text indexed) and the storage's own reason, and an
/// operation's answer and the log print a write's error as it is (a
/// commit's refusal, `Transaction::refuse`).
impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::Refused(reason) => f.write_str(reason),
            WriteError::Unread(_) => f.write_str("a read the write needed failed"),
        }
    }
}

impl From<WriteError> for String {
    fn from(error: WriteError) -> String {
        error.to_string()
    }
}

/// A transaction on a file's tree, over the file engine's store: what an
/// operation reads and the changes it makes, kept so that the engine can
/// store them or take them back (docs/server-storage.md 5, "The
/// operations' transaction").
///
/// It is a view ([`View`]) of the version the operation started on with
/// the operation's own writes applied, its derived state
/// ([`Self::derived`]), and a closed set of writes, those the store
/// engine's entries hold (`om_store::tree::Edit`): put a node
/// ([`Self::put`]), remove one with everything under it
/// ([`Self::remove`]), replace a subtree ([`Self::replace`]). An operation
/// moved onto it reads and changes the tree through these alone.
///
/// What it answers about its own writes, the contract every engine's
/// transaction keeps: every read gives the tree as written so far; a write
/// that leaves the tree as it was is no change (nothing to store or take
/// back, the tree not counted as changed); [`Self::derived`] is the state
/// of the tree as written, its catalog and its accounts both;
/// [`View::changed_since`] is true for a path at, above or below one the
/// transaction changed, a parent a put created or turned into a list
/// included (it may be true where nothing changed, never false where
/// something did); [`View::version`] stays the version the operation
/// started on.
///
/// Every operation that changes the tree reads and writes through it
/// alone. Every change goes
/// into one `Journal`, which keeps what each replaced: a commit's record
/// writes (with a server script's container data and reference counts), an
/// authoring edit's and an account edit's catalog members, Set Next Serial
/// Value's value, a window's saved found set, op71's last issued id, op72's
/// serial value, op13's and op86's catalog writes (moved into it, not
/// copied), the member keys op86 writes, a find's stored indexes, op87's
/// and op88's library entries, and op73's records, work list, global
/// values, indexes, library entries and basis, which the deferred field
/// work finished at opening keeps the same way.
pub struct Transaction<'a> {
    /// What it reads and writes through: the file engine's store and the
    /// journal of the change ([`Backing`]).
    pub(super) backing: Backing<'a>,
    /// Whether the operation began a commit ([`Self::begin_commit`]), which
    /// is saved even if it writes nothing.
    pub(super) committing: bool,
    /// Whether op71 reserved ids, which are saved before they are answered.
    pub(super) reserved: bool,
    /// Log lines that say a change was made, written once it is stored.
    pub(super) stored_lines: Vec<String>,
    /// The container libraries deleted tables took with them
    /// ([`Self::release_library`]), whose thumbnails the engine forgets.
    pub(super) released_libraries: Vec<Vec<Vec<u8>>>,
    /// The libraries of tables a server script's commit left without
    /// records ([`Self::drop_emptied_library`]), whose thumbnails the
    /// engine forgets once the commit is stored.
    pub(super) emptied_libraries: Vec<Vec<Vec<u8>>>,
    /// Whether the run began writing member keys
    /// ([`Self::wrote_member_keys`]).
    pub(super) wrote_member_keys: bool,
    /// Whether a write reached what the derived state reads, which is read
    /// again before the derived state is next used ([`Self::derived`]) or
    /// the operation ends ([`Self::settle`]).
    schema_pending: bool,
    /// The paths the transaction's writes changed, each the shortest
    /// prefix of a written path whose node changed, for
    /// [`View::changed_since`].
    written: Changed,
    /// Whether the writes are made in the upkeep scope ([`Self::upkeep`]).
    upkeep: bool,
    /// The path of the subtree lent out ([`Self::lend`]), for as long as
    /// the loan lasts.
    lent: Option<Vec<Vec<u8>>>,
    /// Whether the change was past its first write when the innermost
    /// savepoint began ([`Self::savepoint`]): the journal in use is the
    /// savepoint's own, and the change's writes before it are in the
    /// journals it nests in.
    written_before_savepoint: bool,
    /// Whether the change had changed anything beside the tree when the
    /// innermost savepoint began (a test's count, [`READ_FAULT_BESIDE`]).
    #[cfg(test)]
    beside_before_savepoint: bool,
    /// The check of its writes, in tests (`super::checking`).
    #[cfg(debug_assertions)]
    pub(super) check: Option<Box<super::checking::Check>>,
    /// The first read of the transaction that failed: through it, by its
    /// loan or by a write's own read ([`Self::failed_read`]).
    unread: std::sync::OnceLock<ReadError>,
}

/// `write` run over a transaction of `store`, its writes checked as the
/// engine checks an operation's (`super::checking`), for tests of what an
/// operation writes.
#[cfg(test)]
pub(crate) fn written<T>(store: &mut Store, write: impl FnOnce(&mut Transaction<'_>) -> T) -> T {
    let mut tx = Transaction::new(store);
    #[cfg(debug_assertions)]
    tx.checked();
    let out = write(&mut tx);
    tx.settle();
    #[cfg(debug_assertions)]
    let check = tx.check.take();
    // Read by the debug-only check alone; held to the end in either build,
    // so the journal is dropped where it always was.
    #[cfg_attr(not(debug_assertions), allow(unused_variables))]
    let journal = tx.backing.take_journal();
    drop(tx);
    #[cfg(debug_assertions)]
    if let Some(check) = check {
        check.finish(store, &journal);
    }
    out
}

/// `write` run over a checked transaction of `store`, as [`written`] runs
/// it, then taken back as a save that failed takes a change back, the
/// roll-back checked too (`checking::Settled::after_roll_back`).
#[cfg(test)]
pub(crate) fn taken_back<T>(store: &mut Store, write: impl FnOnce(&mut Transaction<'_>) -> T) -> T {
    let mut tx = Transaction::new(store);
    #[cfg(debug_assertions)]
    tx.checked();
    let out = write(&mut tx);
    tx.settle();
    #[cfg(debug_assertions)]
    let check = tx.check.take();
    let journal = tx.backing.take_journal();
    drop(tx);
    #[cfg(debug_assertions)]
    let settled = check.map(|check| check.finish(store, &journal));
    store.roll_back(journal);
    #[cfg(debug_assertions)]
    if let Some(settled) = settled {
        settled.after_roll_back(store);
    }
    out
}

impl<'a> Transaction<'a> {
    pub(super) fn new(store: &'a mut Store) -> Self {
        Self::over(Backing::file(store))
    }

    /// A transaction over `backing`: the file engine's ([`Self::new`]) or
    /// the store engine's.
    pub(crate) fn over(backing: Backing<'a>) -> Self {
        Transaction {
            backing,
            committing: false,
            reserved: false,
            stored_lines: Vec::new(),
            released_libraries: Vec::new(),
            emptied_libraries: Vec::new(),
            wrote_member_keys: false,
            schema_pending: false,
            written: Changed::default(),
            upkeep: false,
            lent: None,
            written_before_savepoint: false,
            #[cfg(test)]
            beside_before_savepoint: false,
            #[cfg(debug_assertions)]
            check: None,
            unread: std::sync::OnceLock::new(),
        }
    }

    /// `written`, a write's answer, its failed read noted
    /// ([`Self::failed_read`]).
    fn noted<T>(&self, written: Result<T, WriteError>) -> Result<T, WriteError> {
        if let Err(WriteError::Unread(error)) = &written {
            self.note(error);
        }
        written
    }

    /// Note `error`, a read of the transaction that failed: the first is
    /// kept ([`Self::failed_read`]). A read refused for its limit
    /// (`ReadError::TooLarge`) is no failed read.
    fn note(&self, error: &ReadError) {
        if matches!(error, ReadError::Unreadable { .. }) {
            let _ = self.unread.set(error.clone());
        }
    }

    /// `read`, a read's answer, its failure noted ([`Self::failed_read`]).
    fn read<T>(&self, read: Result<T, ReadError>) -> Result<T, ReadError> {
        if let Err(error) = &read {
            self.note(error);
        }
        read
    }

    /// The first read of the transaction that failed, if one did: a read
    /// through it ([`View`]), its loan's, a write's own, or one the store
    /// engine's backing made for itself or that broke its draft (its
    /// `failed`). A transaction that met one is never stored
    /// (docs/server-storage.md 5, "A read that fails"); the file engine's
    /// reads never fail, so on it only a test's failed read is met.
    pub fn failed_read(&self) -> Option<ReadError> {
        self.unread
            .get()
            .cloned()
            .or_else(|| self.backing.read_failure())
    }

    /// Check the operation's reads and writes (`super::checking`).
    #[cfg(debug_assertions)]
    pub(super) fn checked(&mut self) {
        if let Some(store) = self.backing.file_store() {
            self.check = Some(Box::new(super::checking::Check::new(store)));
        }
    }

    /// Put `node` (with its children) at `path`, replacing whatever is
    /// there and everything under it (`om_store::tree::Edit::Put`, then a
    /// put of each node under it): missing parents become lists, and a
    /// parent that holds an empty value becomes an empty list, as
    /// `OwnedNode::put` puts it. A put the file cannot hold there
    /// (`om_hbam::writer::put_refusals`) is refused, for a log line, and
    /// changes nothing; within a commit's upkeep ([`Self::upkeep`]) it is
    /// not asked.
    pub fn replace(&mut self, path: Vec<Vec<u8>>, node: OwnedNode) -> Result<(), WriteError> {
        self.put_node(path, node, false)
    }

    /// [`Self::replace`] of a record a commit writes, a change even when it
    /// is the record there: the commit is saved, and a save that fails
    /// answers that it was not stored, as a commit always answered for the
    /// records it wrote (`main`'s behaviour, kept: what FileMaker Server
    /// does with a record uploaded as it is stored is unmeasured). The
    /// store engine's entry carries it as any put of the record, the
    /// record's node and then each node under it.
    pub(super) fn replace_counted(
        &mut self,
        path: Vec<Vec<u8>>,
        node: OwnedNode,
    ) -> Result<(), WriteError> {
        self.put_node(path, node, true)
    }

    /// [`Self::replace`] of a server script's commit's change to a
    /// container library, outside the upkeep ([`Self::upkeep`]), put
    /// without the check of what the file can hold beneath the library
    /// (`om_hbam::writer::put_refusals`): the commit
    /// always changed the library in place, beneath whatever it held (a
    /// header held as a value among them), asking only the library's own
    /// rules first (`library::refusal`), and a node the file cannot hold
    /// then failed its save, which took the commit back. Kept so: what
    /// FileMaker Server does with such a library is unmeasured. The store
    /// engine, which has no save to fail, will have to refuse such a node
    /// before it logs the entry.
    pub(super) fn replace_unchecked(
        &mut self,
        path: Vec<Vec<u8>>,
        node: OwnedNode,
    ) -> Result<(), WriteError> {
        let how = Writing {
            upkeep: self.upkeep,
            counted: false,
            unchecked: true,
        };
        self.write_node(path, node, how)
    }

    fn put_node(
        &mut self,
        path: Vec<Vec<u8>>,
        node: OwnedNode,
        counted: bool,
    ) -> Result<(), WriteError> {
        let how = Writing {
            upkeep: self.upkeep,
            counted,
            unchecked: self.upkeep,
        };
        self.write_node(path, node, how)
    }

    fn write_node(
        &mut self,
        path: Vec<Vec<u8>>,
        node: OwnedNode,
        how: Writing,
    ) -> Result<(), WriteError> {
        self.assert_not_lent(&path, true);
        #[cfg(debug_assertions)]
        let recorded = self.check.as_ref().map(|_| node.clone());
        let written = self.backing.write(&path, Some(node), how);
        let Some(written) = self.noted(written)? else {
            return Ok(());
        };
        #[cfg(debug_assertions)]
        if let (Some(check), Some(node)) = (&mut self.check, recorded) {
            check.wrote(&path, Some(&node));
        }
        self.forget_table_basis(&path);
        self.wrote(path, written);
        Ok(())
    }

    /// Put `node`, without children, at `path` ([`Self::replace`]).
    pub fn put(&mut self, path: Vec<Vec<u8>>, node: OwnedNode) -> Result<(), WriteError> {
        let node = OwnedNode {
            children: Vec::new(),
            ..node
        };
        self.replace(path, node)
    }

    /// Remove the node at `path` and everything under it
    /// (`om_store::tree::Edit::Delete`).
    pub fn remove(&mut self, path: Vec<Vec<u8>>) -> Result<(), WriteError> {
        self.assert_not_lent(&path, true);
        let how = Writing {
            upkeep: self.upkeep,
            counted: false,
            unchecked: false,
        };
        let written = self.backing.write(&path, None, how);
        let Some(written) = self.noted(written)? else {
            return Ok(());
        };
        #[cfg(debug_assertions)]
        if let Some(check) = &mut self.check {
            check.wrote(&path, None);
        }
        self.forget_table_basis(&path);
        self.wrote(path, written);
        Ok(())
    }

    /// Run `work` in the upkeep scope: writes an operation makes as it has
    /// always made them, in place on the tree, after asking its own
    /// questions of the tree as it stands then. Inside it two things are
    /// the operation's to answer for, not the transaction's:
    ///
    /// - **The verified-index marks and the kept counts.** No write in the
    ///   scope forgets a mark or a count by its path (`Store::forget_verified`),
    ///   and a parent a put makes or turns into a list does not count as
    ///   feeding the derived state. A commit (`engine::records`) keeps the
    ///   mark of an index it kept current entry by entry, says the others
    ///   ([`Self::mark_index`]: a value the rules key to nothing marks its
    ///   index as disagreeing, and an index marked so stays so, swept rather
    ///   than kept), and keeps the counts it knows ([`Self::keep_counts`]).
    ///   op73's field work and the deferred work at opening
    ///   (`engine::field_work`) keep none: when they changed anything they
    ///   forget every mark and count of the file at their end
    ///   ([`Self::forget_marks`]), as the store's own work always did, and
    ///   nothing they do between reads a mark or a count. Its guard is the
    ///   check, at the end of every checked operation, that every mark
    ///   saying an index agrees holds for the tree and every kept count is
    ///   what its index holds (`checking::marks_hold`).
    /// - **What the file can hold.** No put in the scope is asked it
    ///   (`om_hbam::writer::put_refusals`); a removal is refused only at the
    ///   root. The operation asks its questions before it writes, of the
    ///   tree as it stands then (a commit's `records::record_refusal` before
    ///   each record; field work's at the points the store's work asked
    ///   them, `engine::field_work`), and none of its writes after them may
    ///   be refused part way by a shape its writes left a moment before (an
    ///   index node that reads as a value once a move took out its last
    ///   entry beside a length header: the second review of
    ///   [#1241](https://github.com/OpenMaker-Dev/openmaker/pull/1241)), as
    ///   none could be when the store's tree was edited in place. A node the
    ///   file cannot hold fails the operation's save, which takes it back.
    ///
    /// Only these two kinds of operation open the scope; an upload into an
    /// index or a record does not.
    pub(super) fn upkeep<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        let outer = std::mem::replace(&mut self.upkeep, true);
        let done = work(self);
        self.upkeep = outer;
        done
    }

    /// Run `work` with the subtree at `path` lent to it, whole and
    /// read-only, as a [`Lent`] that `work` may hand to what cannot borrow
    /// the transaction (a calculation's container reader, which the
    /// evaluator holds as `'static`), and take it back when `work` returns
    /// or unwinds: op73's recalculation reads container data from its
    /// table's library this way while it rewrites the table's records
    /// (`engine::field_work`). While the loan lasts `work` writes elsewhere
    /// and nothing writes beneath `path` (a debug build panics if it does);
    /// nothing reads `path` or beneath it through the transaction either,
    /// so that every read of the lent subtree is one of the loan's, nor
    /// lists, counts, walks or reads whole a node above it, nor replaces or
    /// removes one, each of which would answer or leave the tree otherwise
    /// on each backing (a debug build panics on either; a head read above
    /// it answers the same). A read of the loan that failed
    /// (the store engine's) fails the loan: `work`'s answer is replaced by
    /// that read's error.
    ///
    /// The file engine moves the node out of its tree, uncopied, into the
    /// loan, and puts it back where it was at the end, as the store's work
    /// always lent its library to its calculations; nothing of it goes into
    /// the journal or counts as a change, since the tree after the loan is
    /// the tree before it. The checking transaction takes the same node out
    /// of its own tree for the loan, so that every read in between is
    /// compared on the same tree. The store engine will give an owned,
    /// read-only view of the subtree as the transaction holds it at the
    /// loan: the version's pages beneath `path` with the transaction's
    /// earlier writes beneath it laid over (op73 releases container data
    /// before its recalculation lends the library), frozen for the loan,
    /// which is the same thing, since nothing beneath `path` is written
    /// while it lasts. A read that fails as the store engine looks for the
    /// node fails the loan before `work` runs; a read of the lent subtree
    /// that fails there (the store engine's; the file engine's never fail)
    /// is noted by the loan and answered as a member the library does not
    /// hold, and the loan then fails. Either is a read that failed for the
    /// operation (docs/server-storage.md 5, "A read that fails"), which
    /// takes its change back. A loan cannot outlive the operation: it
    /// ends when `work` returns, and loans do not nest.
    pub(super) fn lend<T>(
        &mut self,
        path: &[Vec<u8>],
        work: impl FnOnce(&mut Self, Option<Lent>) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        assert!(self.lent.is_none(), "a loan while another lasts");
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        // A read that fails as the store engine looks for the node fails
        // the loan before `work` runs.
        let taken = self.backing.lend(&segments);
        let taken = self.read(taken)?;
        #[cfg(debug_assertions)]
        if let Some(check) = &mut self.check {
            check.lend(path);
        }
        self.lent = Some(path.to_vec());
        let back = taken.clone();
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(self, taken)));
        self.lent = None;
        let failed = back.as_ref().and_then(Lent::failed);
        if let Some(lent) = back {
            self.backing.give_back(&segments, lent);
        }
        #[cfg(debug_assertions)]
        if let Some(check) = &mut self.check {
            check.returned(path);
        }
        let done = done.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        match failed {
            Some(error) => {
                self.note(&error);
                Err(error)
            }
            None => done,
        }
    }

    /// A debug build's guard of a loan ([`Self::lend`]): nothing writes or
    /// reads at or beneath the lent path while it lasts, and, when `above`
    /// (a write, a listing, a count, a walk or a subtree), nothing does at
    /// a proper ancestor of it either. The file engine's tree lacks the
    /// lent node while the loan lasts, as it moved it out, and the store
    /// engine's holds it: such a read would answer otherwise on each
    /// backing, and a node above replaced or removed would take the lent
    /// one with it on the store engine alone (the file engine puts its
    /// loan back, parents and all). A head read of an ancestor answers the
    /// same on both.
    fn assert_not_lent<S: AsRef<[u8]>>(&self, path: &[S], above: bool) {
        if let Some(lent) = &self.lent {
            let shared = lent
                .iter()
                .zip(path)
                .take_while(|(l, p)| l.as_slice() == p.as_ref())
                .count();
            debug_assert!(
                shared < lent.len(),
                "a write or read beneath the subtree lent out at {}",
                super::backing::shown_path(lent)
            );
            debug_assert!(
                !(above && shared == path.len()),
                "a write or a whole read above the subtree lent out at {}",
                super::backing::shown_path(lent)
            );
        }
    }

    /// Run `work` from a savepoint of the operation's change: when it
    /// answers `Err`, everything it changed is taken back to the savepoint,
    /// in the tree and beside it (the derived state with its marks and kept
    /// counts, the bases, whether the file counts as changed, the log lines
    /// it left to write once stored, the libraries it released or emptied,
    /// whether the derived state is to be read again), and the operation
    /// goes on; when it answers `Ok`, its changes stay part of the change,
    /// kept to be taken back with the rest. Its two users: op73's field
    /// work and the deferred work at opening run whole from one, so that a
    /// read that fails takes back whatever they changed before it
    /// (`schema::update_table`), and each record's recomputed container data
    /// is stored from one, so that a refusal of the library's leaves that
    /// record's container values as they were and the rest of the work
    /// stands (`engine::field_work`).
    ///
    /// It is the store's nesting of journals, which the store's own work
    /// always used for it: `work` writes into a journal of its own, begun
    /// at the savepoint, which `Store::roll_back` takes back (newest
    /// first, every node as it was at the savepoint) or the change's journal
    /// takes in (`Journal::absorb`). A node written before the savepoint and
    /// again after it is kept by both, and a roll-back of the whole change
    /// puts back the older state last. When `work` unwinds, its writes are
    /// taken back (`Store::roll_back_unwound`) and the unwind goes on, for
    /// the engine to take back the rest. The paths it wrote stay among those
    /// [`View::changed_since`] answers for, which may answer true where
    /// nothing changed. The checking transaction checks a change taken back
    /// to a savepoint as it checks a roll-back: the tree, the bases, the
    /// marks and the kept counts must be those at the savepoint. In the
    /// store engine's vocabulary the writes taken back are not in the entry.
    pub(super) fn savepoint<T, E>(
        &mut self,
        work: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let past = self.past_first_write();
        let before = std::mem::replace(&mut self.written_before_savepoint, past);
        #[cfg(test)]
        let beside = self.changed_beside_tree();
        #[cfg(test)]
        let beside = std::mem::replace(&mut self.beside_before_savepoint, beside);
        // What the transaction keeps beside the journal, as at the
        // savepoint.
        let at = (
            self.stored_lines.len(),
            self.released_libraries.len(),
            self.emptied_libraries.len(),
            self.schema_pending,
            self.wrote_member_keys,
        );
        let begun = self.backing.begin_savepoint();
        #[cfg(debug_assertions)]
        if let (Some(check), Some(store)) = (&mut self.check, self.backing.file_store()) {
            check.savepoint(store);
        }
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(self)));
        self.written_before_savepoint = before;
        #[cfg(test)]
        {
            self.beside_before_savepoint = beside;
        }
        match done {
            Ok(Ok(value)) => {
                self.backing.end_savepoint(begun, SavepointEnd::Kept);
                #[cfg(debug_assertions)]
                if let Some(check) = &mut self.check {
                    check.kept();
                }
                Ok(value)
            }
            Ok(Err(error)) => {
                self.backing.end_savepoint(begun, SavepointEnd::TakenBack);
                let (lines, released, emptied, pending, member_keys) = at;
                self.stored_lines.truncate(lines);
                self.released_libraries.truncate(released);
                self.emptied_libraries.truncate(emptied);
                self.schema_pending = pending;
                self.wrote_member_keys = member_keys;
                #[cfg(debug_assertions)]
                if let (Some(check), Some(store)) = (&mut self.check, self.backing.file_store()) {
                    check.taken_back(store);
                }
                Err(error)
            }
            Err(panic) => {
                self.backing.end_savepoint(begun, SavepointEnd::Unwound);
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// Count the file as changed since its save, whether or not the
    /// operation's writes changed the tree: op73's field work that says it
    /// changed the file always counted so, the work list's removal, an
    /// index it could not build in its language or values it found nothing
    /// to remove from included, so that its save writes the file, and a
    /// save that fails answers that the work was not stored. A roll-back
    /// puts back what the file counted before. The store engine keeps no
    /// such count: its change is the entry, empty or not.
    pub(super) fn count_as_changed(&mut self) {
        self.backing.count_as_changed();
    }

    /// op73's field work changed the file: every verified-index mark and
    /// kept count of the file is forgotten, and on the file engine the
    /// generation advances, so the accounts are decoded again after the
    /// operation (`Store::forget_every_mark`), as the store's own work
    /// always did. A write of the version's derived state, which the
    /// journal keeps to take back; the store engine keeps the marks and
    /// counts as each server's cache, never logged, and has no generation.
    pub(super) fn forget_marks(&mut self) {
        self.backing.forget_every_mark();
    }

    /// Keep the verified-index mark of index `id`, that it agrees with its
    /// records or not: a write of the version's derived state, not of the
    /// tree, which the journal keeps to take back (`Store::keep_mark`). The
    /// store engine keeps the marks as each server's own cache, carried
    /// with a version and never logged (docs/server-storage.md 5, "The
    /// verified-index marks").
    pub(super) fn mark_index(&mut self, id: IndexId, agrees: bool) {
        self.backing.keep_mark(id, agrees);
    }

    /// Keep `counts` as index `id`'s counts (its entries' records together
    /// and its entries): a write of the version's derived state, as
    /// [`Self::mark_index`] keeps a mark, which the journal keeps to take
    /// back (`Store::keep_counts`). Only a commit's upkeep keeps counts, of
    /// an index it counted whole or whose entries it changed itself from
    /// counts it knew (`engine::records`).
    pub(super) fn keep_counts(&mut self, id: IndexId, counts: (u64, u64)) {
        self.backing.keep_counts(id, counts);
    }

    /// A write of a table's own node `[T]`, its delete or its subtree
    /// replaced whole, takes the table's stored values with it, and what
    /// they were computed with: the table is as one an upload makes,
    /// without a basis of stored calculations until op73 or a load makes
    /// one (docs/server-storage.md 5, "The basis of stored calculations").
    /// Only a table has a basis, so a write of any other top node forgets
    /// none.
    fn forget_table_basis(&mut self, path: &[Vec<u8>]) {
        if let [table] = path {
            self.set_basis(table, None);
        }
    }

    /// What a write at `path` changed: the derived state to read again, and
    /// for [`View::changed_since`] the shortest prefix of `path` it changed
    /// (a parent the put created or turned into a list included), kept as
    /// [`Changed`] keeps it.
    fn wrote(&mut self, mut path: Vec<Vec<u8>>, written: Written) {
        self.schema_pending |= written.feeds;
        path.truncate(written.from);
        self.written.add(path);
    }

    /// The paths the transaction's writes changed, each standing for itself
    /// and everything beneath it ([`Changed`]): where the shadow compares
    /// its twin's tree (`super::shadow`).
    #[cfg(debug_assertions)]
    pub(super) fn written_paths(&self) -> Vec<Vec<Vec<u8>>> {
        self.written.kept.iter().cloned().collect()
    }

    /// How many paths the transaction keeps for [`View::changed_since`] (a
    /// test's, `checking::tests`).
    #[cfg(all(test, debug_assertions))]
    pub(super) fn paths_kept(&self) -> usize {
        self.written.len()
    }

    /// The state derived from the tree as the transaction has it (the
    /// catalog, the accounts, the locale), read again after writes that
    /// reach it: an account the operation wrote reads as written.
    pub fn derived(&mut self) -> Arc<Derived> {
        self.settle();
        self.backing.derived().clone()
    }

    /// Read the derived state again after writes that reached it, the
    /// accounts with it, the state before them kept to take back: before
    /// the derived state is used, and when the operation ends
    /// (`FileEngine::submit`).
    pub(super) fn settle(&mut self) {
        if std::mem::take(&mut self.schema_pending) {
            self.backing.settle_schema();
        }
    }

    /// Whether the file may not be written.
    pub fn is_read_only(&self) -> bool {
        self.backing.is_read_only()
    }

    /// A write the operation needed was refused ([`Self::replace`]): the
    /// engine takes back the rest of its commit and fails its save, as
    /// content the file cannot hold.
    pub fn refuse(&mut self, reason: impl Into<String>) {
        self.backing.refuse(reason.into());
    }

    /// GenerateMemberKey's issued keys are being written (op86).
    pub fn wrote_member_keys(&mut self) {
        self.wrote_member_keys = true;
    }

    /// A deleted table took the library at `path` with it, whose thumbnails
    /// the engine forgets once the change is stored.
    pub fn release_library(&mut self, path: Vec<Vec<u8>>) {
        self.released_libraries.push(path);
    }

    /// The operation reserved record ids (op71), which the engine saves
    /// before they are answered, or takes back byte for byte when the save
    /// fails; a reservation is not a commit.
    pub fn reserved_ids(&mut self) {
        self.reserved = true;
    }

    /// Start the commit the record writes go into, which the engine saves
    /// whole or takes back (`Store::save_commit`), even if it writes
    /// nothing.
    pub fn begin_commit(&mut self) {
        self.committing = true;
    }

    /// Whether the operation is past its first write, as its journal knows:
    /// it wrote the tree, or a write of it was refused ([`Self::refuse`]),
    /// whose save must fail with the refusal's reason, logged, as a refused
    /// write's does. It decides how a commit answers a read that fails: not
    /// past it, the commit is refused, not taken back, every upload given
    /// back (`writes::commit`, `writes::commit_records`), as nothing it
    /// changed is left to take back then ([`Self::withdraw_commit`]); past
    /// it, the commit is refused, so that its save takes it back. op73's
    /// field work and the deferred work at opening do not ask: a read that
    /// fails takes them back whole wherever it came (`schema::update_table`).
    pub fn past_first_write(&self) -> bool {
        self.written_before_savepoint || self.backing.wrote_tree() || self.backing.is_refused()
    }

    /// The commit begun ([`Self::begin_commit`]) is refused before its
    /// first write: like one refused before it began, it is not saved, and
    /// its journal is let go, not taken back. Before its first write a
    /// commit has changed nothing but, at most, verified-index marks: those
    /// of the checks it completed (`records::index_agrees`), true of the
    /// tree as it is, and none other, since a value its rules key to
    /// nothing is marked just before the write of the record that holds it,
    /// which is the first write or one that changed nothing. It sets no
    /// basis, keeps counts only at its end, after its records, counts
    /// nothing as changed, and logs only once stored; a debug build checks
    /// that its journal holds nothing a roll-back would put back but the
    /// derived state, and that the kept counts are as they were.
    pub fn withdraw_commit(&mut self) {
        debug_assert!(
            !self.past_first_write(),
            "a commit withdrawn after it wrote or had a write refused"
        );
        #[cfg(debug_assertions)]
        assert!(
            !self.backing.changed()
                && self
                    .backing
                    .kept_schema()
                    .is_none_or(|kept| kept.counts() == self.backing.derived().counts()),
            "a commit withdrawn with a change beside the tree to put back"
        );
        self.committing = false;
    }

    /// Run `work`: when it panics, the operation's changes are put back
    /// before the panic goes on, as `Store::guarded` does, so the store a
    /// poisoned lock hands to the next request is the one before the
    /// operation, counted as changed since its last save
    /// (`Store::roll_back_unwound`).
    pub fn guarded<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(self)));
        match done {
            Ok(value) => value,
            Err(panic) => {
                self.backing.unwind();
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// Log `line` once the transaction is stored, and not if it is not.
    pub fn once_stored(&mut self, line: String) {
        self.stored_lines.push(line);
    }

    /// The basis of `table`'s stored calculations at the transaction's
    /// version (`Store::set_basis_in`; docs/server-storage.md 5, "The
    /// basis of stored calculations").
    pub fn basis(&self, table: &[u8]) -> Option<&TableBasis> {
        self.backing.bases().get(table)
    }

    /// Set `table`'s basis (`None`: it has none), a write of the version's
    /// own state that a roll-back takes back and the check records.
    pub fn set_basis(&mut self, table: &[u8], basis: Option<TableBasis>) {
        #[cfg(debug_assertions)]
        let recorded = self.check.as_ref().map(|_| basis.clone());
        if self.backing.set_basis(table, basis) {
            #[cfg(debug_assertions)]
            if let (Some(check), Some(basis)) = (&mut self.check, recorded) {
                check.wrote_basis(table, basis);
            }
        }
    }

    /// Count field `field` of `table`, which the operation added, as
    /// computed with its definition as the transaction reads it: a new
    /// field has no stored values to recompute (op240's Create Field). A
    /// table without a basis keeps none.
    pub fn add_field_basis(&mut self, table: &[u8], field: u64) {
        let derived = self.derived();
        let Some(definition) = be_uint(table).and_then(|t| derived.catalog().table(t)) else {
            return;
        };
        let Some(field) = definition.field(field) else {
            return;
        };
        let Some(mut basis) = self.basis(table).cloned() else {
            return;
        };
        let view: &dyn View = self;
        let Ok(entry) = crate::recalc::field_basis(view, definition.id, field) else {
            return;
        };
        basis.insert(field.id, entry);
        self.set_basis(table, Some(basis));
    }
}

/// A subtree lent out of the transaction for the length of a loan
/// ([`Transaction::lend`]), whole and read-only, owned so that what cannot
/// borrow the transaction may hold it.
#[derive(Clone)]
pub(crate) struct Lent(Loan);

#[derive(Clone)]
enum Loan {
    /// The file engine's: the node moved out of its tree.
    File(Arc<OwnedNode>),
    /// The store engine's: a frozen version of the tree as written, read
    /// at the lent path, the values held in pieces at or beneath it (read
    /// whole), and the first read of it that failed.
    #[cfg(any(test, debug_assertions))]
    Store {
        frozen: Frozen<Beneath>,
        path: Vec<Vec<u8>>,
        split: Vec<Vec<Vec<u8>>>,
        failed: Arc<Mutex<Option<ReadError>>>,
    },
}

impl Lent {
    /// The file engine's loan: the node moved out of its tree.
    pub(crate) fn file(node: OwnedNode) -> Lent {
        Lent(Loan::File(Arc::new(node)))
    }

    /// The store engine's loan of the subtree at `path` of `frozen`, the
    /// values the store holds in pieces at or beneath it (`split`) read
    /// whole, as the file engine's tree holds them.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn store(
        frozen: Frozen<Beneath>,
        path: Vec<Vec<u8>>,
        split: Vec<Vec<Vec<u8>>>,
    ) -> Lent {
        Lent(Loan::Store {
            frozen,
            path,
            split,
            failed: Arc::default(),
        })
    }

    /// The lent node, to put back where it was: uncopied when the loan is
    /// its last holder; nothing for the store engine's, which took nothing
    /// out.
    pub(crate) fn into_node(self) -> Option<OwnedNode> {
        match self.0 {
            Loan::File(node) => Some(Arc::try_unwrap(node).unwrap_or_else(|node| (*node).clone())),
            #[cfg(any(test, debug_assertions))]
            Loan::Store { .. } => None,
        }
    }

    /// The node at `path` below the lent one, if it is there. On the store
    /// engine a read that fails is noted ([`Self::failed`]) and answered as
    /// nothing there.
    pub(crate) fn at(&self, path: &[&[u8]]) -> Option<Cow<'_, OwnedNode>> {
        match &self.0 {
            Loan::File(node) => node.at(path).map(Cow::Borrowed),
            #[cfg(any(test, debug_assertions))]
            Loan::Store {
                frozen,
                path: lent,
                split,
                failed,
            } => {
                let mut full: Vec<&[u8]> = lent.iter().map(Vec::as_slice).collect();
                full.extend_from_slice(path);
                // Beneath a value held in pieces: nothing there.
                let pieces = |at: &Vec<Vec<u8>>| {
                    at.len() < full.len() && at.iter().zip(&full).all(|(a, f)| a.as_slice() == *f)
                };
                if split.iter().any(pieces) {
                    return None;
                }
                let read = PagedView::open(frozen.reader(), frozen.root()).and_then(|view| {
                    match view.subtree(&full, super::NO_LIMIT)? {
                        Some(node) => {
                            super::backing::store::made_whole(&full, node.into_owned(), split)
                                .map(Some)
                        }
                        None => Ok(None),
                    }
                });
                match read {
                    Ok(node) => node.map(Cow::Owned),
                    Err(error) => {
                        failed
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .get_or_insert(error);
                        None
                    }
                }
            }
        }
    }

    /// The first read of the loan that failed: the store engine's.
    fn failed(&self) -> Option<ReadError> {
        match &self.0 {
            Loan::File(_) => None,
            #[cfg(any(test, debug_assertions))]
            Loan::Store { failed, .. } => failed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        }
    }
}

/// The transaction's reads: the tree as the operation's writes left it,
/// at the version it started on. In tests each answer is checked against
/// the starting tree with the writes applied in order (`super::checking`).
impl View for Transaction<'_> {
    fn version(&self) -> Version {
        self.backing.version()
    }

    fn node(&self, path: &[&[u8]]) -> Result<Option<Head<'_>>, ReadError> {
        self.assert_not_lent(path, false);
        #[cfg(test)]
        self.read(self.read_fault(path))?;
        let ours = self.read(self.backing.head(path))?;
        #[cfg(debug_assertions)]
        if let Some(check) = &self.check {
            let owned = ours.clone().map(Head::into_owned);
            check.read("node", path, &owned, |view| {
                view.node(path).ok().flatten().map(Head::into_owned)
            });
        }
        Ok(ours)
    }

    fn subtree(
        &self,
        path: &[&[u8]],
        limit: usize,
    ) -> Result<Option<Cow<'_, OwnedNode>>, ReadError> {
        self.assert_not_lent(path, true);
        #[cfg(test)]
        self.read(self.read_fault(path))?;
        let ours = self.read(self.backing.subtree(path, limit));
        #[cfg(debug_assertions)]
        if let Some(check) = &self.check {
            let owned = ours.clone().map(|node| node.map(Cow::into_owned));
            check.read("subtree", path, &owned, |view| {
                view.subtree(path, limit)
                    .map(|node| node.map(Cow::into_owned))
            });
        }
        ours
    }

    fn children_page<'v>(
        &'v self,
        path: &[&[u8]],
        from: Bound<&[u8]>,
        direction: Direction,
        max: usize,
        out: &mut Vec<Child<'v>>,
    ) -> Result<bool, ReadError> {
        self.assert_not_lent(path, true);
        #[cfg(test)]
        self.read(self.read_fault(path))?;
        let given = out.len();
        let more = self.read(self.backing.children_page(path, from, direction, max, out))?;
        #[cfg(debug_assertions)]
        if let Some(check) = &self.check {
            let owned = (owned_children(&out[given..]), more);
            check.read("listing", path, &owned, |view| {
                let mut page = Vec::new();
                let more = view
                    .children_page(path, from, direction, max, &mut page)
                    .unwrap_or_default();
                (owned_children(&page), more)
            });
        }
        #[cfg(not(debug_assertions))]
        let _ = given;
        Ok(more)
    }

    fn subtrees_page<'v>(
        &'v self,
        path: &[&[u8]],
        from: Bound<&[u8]>,
        direction: Direction,
        max: usize,
        limit: usize,
        out: &mut Vec<Cow<'v, OwnedNode>>,
    ) -> Result<bool, ReadError> {
        self.assert_not_lent(path, true);
        #[cfg(test)]
        self.read(self.read_fault(path))?;
        let given = out.len();
        let more = self.read(
            self.backing
                .subtrees_page(path, from, direction, max, limit, out),
        );
        #[cfg(debug_assertions)]
        if let Some(check) = &self.check {
            let owned = more.clone().map(|more| {
                let page: Vec<OwnedNode> = out[given..]
                    .iter()
                    .map(|n| n.clone().into_owned())
                    .collect();
                (page, more)
            });
            check.read("subtrees", path, &owned, |view| {
                let mut page = Vec::new();
                view.subtrees_page(path, from, direction, max, limit, &mut page)
                    .map(|more| (page.into_iter().map(Cow::into_owned).collect(), more))
            });
        }
        #[cfg(not(debug_assertions))]
        let _ = given;
        more
    }

    fn walk_page<'v>(
        &'v self,
        path: &[&[u8]],
        after: Option<&[Vec<u8>]>,
        max: usize,
        out: &mut Vec<Step<'v>>,
    ) -> Result<Option<Vec<Vec<u8>>>, ReadError> {
        self.assert_not_lent(path, true);
        #[cfg(test)]
        self.read(self.read_fault(path))?;
        let given = out.len();
        let resume = self.read(self.backing.walk_page(path, after, max, out))?;
        #[cfg(debug_assertions)]
        if let Some(check) = &self.check {
            let owned = (owned_steps(&out[given..]), resume.clone());
            check.read("walk", path, &owned, |view| {
                let mut page = Vec::new();
                let resume = view.walk_page(path, after, max, &mut page).ok().flatten();
                (owned_steps(&page), resume)
            });
        }
        #[cfg(not(debug_assertions))]
        let _ = given;
        Ok(resume)
    }

    /// True for a path at, above or below one the transaction's writes
    /// changed (a parent a put created or turned into a list included),
    /// besides what changed between versions.
    fn changed_since(&self, path: &[&[u8]], since: Version) -> Result<bool, ReadError> {
        let owned: Vec<Vec<u8>> = path.iter().map(|segment| segment.to_vec()).collect();
        Ok(self.written.touches(&owned) || self.read(self.backing.changed_since(path, since))?)
    }

    fn count_children(&self, path: &[&[u8]]) -> Result<usize, ReadError> {
        self.assert_not_lent(path, true);
        #[cfg(test)]
        self.read(self.read_fault(path))?;
        let ours = self.read(self.backing.count_children(path))?;
        #[cfg(debug_assertions)]
        if let Some(check) = &self.check {
            check.read("count", path, &ours, |view| {
                view.count_children(path).unwrap_or(usize::MAX)
            });
        }
        Ok(ours)
    }
}

#[cfg(debug_assertions)]
fn owned_children(children: &[Child<'_>]) -> Vec<(Vec<u8>, Head<'static>)> {
    children
        .iter()
        .map(|child| (child.segment.to_vec(), child.head.clone().into_owned()))
        .collect()
}

#[cfg(debug_assertions)]
fn owned_steps(steps: &[Step<'_>]) -> Vec<(usize, Vec<u8>, Head<'static>)> {
    steps
        .iter()
        .map(|step| {
            (
                step.depth,
                step.segment.to_vec(),
                step.head.clone().into_owned(),
            )
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    /// Makes `schema::store_indexes` panic on this thread
    /// (`engine::tests`).
    pub(super) static PANIC_STORING_INDEXES: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Makes a commit's record write (`engine::records`) panic on this
    /// thread once it wrote (`engine::tests`).
    pub(super) static PANIC_WRITING_RECORDS: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Makes [`Transaction::recover`] panic on this thread once it
    /// finished the work (`engine::tests`).
    pub(super) static PANIC_RECOVERING: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// The reads of the file transactions made on this thread, and the one
    /// of them that fails (counted from 1; 0, none fails and none is
    /// counted), as storage that cannot be read fails it (`engine::tests`).
    pub(super) static READ_FAULT: std::cell::Cell<(u64, u64)> =
        const { std::cell::Cell::new((0, 0)) };
    /// Whether the transaction whose read [`READ_FAULT`] failed was past its
    /// first write then: it had written the tree, or had a write refused
    /// ([`Transaction::past_first_write`]).
    pub(super) static READ_FAULT_WROTE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
    /// Whether the transaction whose read [`READ_FAULT`] failed had changed
    /// anything beside the tree then ([`Transaction::changed_beside_tree`]).
    pub(super) static READ_FAULT_BESIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
impl Transaction<'_> {
    /// A read at `path` of the file through the transaction, failed when it
    /// is the one [`READ_FAULT`] names: the file engine's reads never fail,
    /// so a test fails them here to see what an operation does with one
    /// that does. Whether the transaction was past its first write then
    /// goes into [`READ_FAULT_WROTE`].
    fn read_fault(&self, path: &[&[u8]]) -> Result<(), ReadError> {
        READ_FAULT.with(|fault| {
            let (reads, fails) = fault.get();
            if fails == 0 {
                return Ok(());
            }
            fault.set((reads + 1, fails));
            if reads + 1 != fails {
                return Ok(());
            }
            READ_FAULT_WROTE.with(|wrote| wrote.set(Some(self.past_first_write())));
            READ_FAULT_BESIDE.with(|beside| beside.set(Some(self.changed_beside_tree())));
            Err(ReadError::Unreadable {
                path: path.iter().map(|s| s.to_vec()).collect(),
                why: "a test fails this read".into(),
            })
        })
    }

    /// Whether the change so far changed anything beside the tree: the
    /// derived state (a mark, a kept count, the marks forgotten), a basis,
    /// what counts as changed, a log line to write once stored, a library
    /// released or emptied; in the journal in use or in those it nests in.
    fn changed_beside_tree(&self) -> bool {
        self.beside_before_savepoint
            || self.backing.kept_beside_tree()
            || !self.stored_lines.is_empty()
            || !self.released_libraries.is_empty()
            || !self.emptied_libraries.is_empty()
    }
}

/// A file's lock table as an operation uses it ([`super::run`]). It takes
/// the table's mutex when the operation first uses it, after the store the
/// engine took (the lock order of [`super`]), and holds it until the engine
/// keeps or takes back the operation's edits.
///
/// Locks taken ([`Self::lock`]) are released again when the operation's
/// other effects cannot be stored; releases of what a commit wrote
/// ([`Self::release_once_stored`]) wait until they are. The other edits
/// are made at once and kept: they are those of operations that store
/// nothing but lock-table edits, which are answered before they are
/// durable (docs/server-storage.md 5). An authoring edit's locks
/// ([`Self::lock_while_stored`]) are held while its changes are stored,
/// without the table's mutex, and released after, stored or not.
pub struct Locks<'a> {
    table: &'a Mutex<LockTable>,
    held: Option<MutexGuard<'a, LockTable>>,
    /// Locks taken, in order.
    taken: Vec<(KeyPath, LockUser, u16)>,
    /// Paths whose locks a user releases once the operation is stored.
    releases: Vec<(KeyPath, LockUser)>,
    /// Locks held while the operation's changes are stored, released
    /// after ([`Self::lock_while_stored`]).
    while_stored: Vec<(KeyPath, LockUser, u16)>,
    /// The calls the operation makes of the table, recorded or replayed
    /// for the shadow (`super::shadow`); none otherwise.
    #[cfg(debug_assertions)]
    calls: Option<Calls>,
}

impl<'a> Locks<'a> {
    pub(super) fn new(table: &'a Mutex<LockTable>) -> Self {
        Locks {
            table,
            held: None,
            taken: Vec::new(),
            releases: Vec::new(),
            while_stored: Vec::new(),
            #[cfg(debug_assertions)]
            calls: None,
        }
    }

    /// The table, taken now if it is not held yet; also after a request
    /// panicked holding it (`Hosted::lock_table`).
    fn table(&mut self) -> &mut LockTable {
        let table = self.table;
        self.held
            .get_or_insert_with(|| table.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// `LockTable::holds`.
    pub fn holds(&mut self, path: &[Vec<u8>], user: LockUser, lock_type: u16) -> bool {
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            let ask = LockAsk::Holds(path.to_vec(), user, lock_type);
            return self
                .asked(ask, |locks| {
                    LockAnswer::Bool(locks.table().holds(path, user, lock_type))
                })
                .bool();
        }
        self.table().holds(path, user, lock_type)
    }

    /// `LockTable::held_by_other`.
    pub fn held_by_other(&mut self, path: &[Vec<u8>], user: LockUser) -> bool {
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            let ask = LockAsk::HeldByOther(path.to_vec(), user);
            return self
                .asked(ask, |locks| {
                    LockAnswer::Bool(locks.table().held_by_other(path, user))
                })
                .bool();
        }
        self.table().held_by_other(path, user)
    }

    /// `LockTable::lock`; released again if the operation is not stored.
    pub fn lock(
        &mut self,
        path: &[Vec<u8>],
        user: LockUser,
        lock_type: u16,
        holder: &str,
    ) -> Result<(), Conflict> {
        #[cfg(debug_assertions)]
        let locked = if self.calls.is_some() {
            let ask = LockAsk::Lock(path.to_vec(), user, lock_type, holder.to_owned());
            self.asked(ask, |locks| {
                LockAnswer::Locked(locks.table().lock(path, user, lock_type, holder))
            })
            .locked()
        } else {
            self.table().lock(path, user, lock_type, holder)
        };
        #[cfg(not(debug_assertions))]
        let locked = self.table().lock(path, user, lock_type, holder);
        locked?;
        self.taken.push((path.to_vec(), user, lock_type));
        Ok(())
    }

    /// `LockTable::upgrade`, kept.
    pub fn upgrade(
        &mut self,
        path: &[Vec<u8>],
        user: LockUser,
        from: u16,
        to: u16,
        holder: &str,
    ) -> Result<(), Conflict> {
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            let ask = LockAsk::Upgrade(path.to_vec(), user, from, to, holder.to_owned());
            return self
                .asked(ask, |locks| {
                    LockAnswer::Locked(locks.table().upgrade(path, user, from, to, holder))
                })
                .locked();
        }
        self.table().upgrade(path, user, from, to, holder)
    }

    /// `LockTable::unlock`, kept.
    pub fn unlock(&mut self, path: &[Vec<u8>], user: LockUser, lock_type: u16) -> bool {
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            let ask = LockAsk::Unlock(path.to_vec(), user, lock_type);
            return self
                .asked(ask, |locks| {
                    LockAnswer::Bool(locks.table().unlock(path, user, lock_type))
                })
                .bool();
        }
        self.table().unlock(path, user, lock_type)
    }

    /// Take the table now, before the operation reads anything else: a
    /// server script's commit held it from its start before the engine
    /// interface, so no lock request ran between its checks and its store.
    pub fn hold(&mut self) {
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            self.asked(LockAsk::Hold, |locks| {
                locks.table();
                LockAnswer::Done
            });
            return;
        }
        self.table();
    }

    /// `LockTable::release_path`, kept.
    pub fn release_path(&mut self, path: &[Vec<u8>], user: LockUser) {
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            self.asked(LockAsk::ReleasePath(path.to_vec(), user), |locks| {
                locks.table().release_path(path, user);
                LockAnswer::Done
            });
            return;
        }
        self.table().release_path(path, user);
    }

    /// `LockTable::release_txn`, kept.
    pub fn release_txn(&mut self, user: LockUser) {
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            self.asked(LockAsk::ReleaseTxn(user), |locks| {
                locks.table().release_txn(user);
                LockAnswer::Done
            });
            return;
        }
        self.table().release_txn(user);
    }

    /// `LockTable::release_connection`, kept.
    pub fn release_connection(&mut self, connection: u32) {
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            self.asked(LockAsk::ReleaseConnection(connection), |locks| {
                locks.table().release_connection(connection);
                LockAnswer::Done
            });
            return;
        }
        self.table().release_connection(connection);
    }

    /// Take `locks` (path, type) in order for `user`, or none of them, and
    /// let go of the table again: the holders of the first that conflicts.
    /// They keep other users from what the operation changes while it is
    /// stored, and are released after the engine lets go of the store,
    /// whether it was stored or not ([`Self::after_stored`]): an authoring
    /// edit's locks, which op240 has always held this way, the table's
    /// mutex taken only while it takes and releases them. An operation that
    /// takes these uses the table for nothing else.
    pub fn lock_while_stored(
        &mut self,
        user: LockUser,
        holder: &str,
        locks: &[(KeyPath, u16)],
    ) -> Result<(), String> {
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            let ask = LockAsk::LockWhileStored(user, holder.to_owned(), locks.to_vec());
            let replaying = matches!(self.calls, Some(Calls::Replaying(..)));
            let stored = self
                .asked(ask, |this| {
                    LockAnswer::Stored(this.lock_while_stored_in_table(user, holder, locks))
                })
                .stored();
            if replaying && stored.is_ok() {
                let held = locks.iter().map(|(path, t)| (path.clone(), user, *t));
                self.while_stored.extend(held);
            }
            return stored;
        }
        self.lock_while_stored_in_table(user, holder, locks)
    }

    fn lock_while_stored_in_table(
        &mut self,
        user: LockUser,
        holder: &str,
        locks: &[(KeyPath, u16)],
    ) -> Result<(), String> {
        let table = self.table();
        let mut refused = None;
        for (n, (path, lock_type)) in locks.iter().enumerate() {
            if let Err(conflict) = table.lock(path, user, *lock_type, holder) {
                for (path, lock_type) in &locks[..n] {
                    table.unlock(path, user, *lock_type);
                }
                refused = Some(conflict.users);
                break;
            }
        }
        if refused.is_none() {
            let held = locks.iter().map(|(path, t)| (path.clone(), user, *t));
            self.while_stored.extend(held);
        }
        self.held = None;
        refused.map_or(Ok(()), Err)
    }

    /// Release the locks [`Self::lock_while_stored`] took, now: the
    /// operation was refused after it took them.
    pub fn release_while_stored(&mut self) {
        #[cfg(debug_assertions)]
        if matches!(self.calls, Some(Calls::Replaying(..))) {
            self.while_stored.clear();
            self.asked(LockAsk::ReleaseWhileStored, |_| LockAnswer::Done);
            return;
        }
        #[cfg(debug_assertions)]
        if self.calls.is_some() {
            self.asked(LockAsk::ReleaseWhileStored, |locks| {
                locks.release_while_stored_in_table();
                LockAnswer::Done
            });
            return;
        }
        self.release_while_stored_in_table();
    }

    fn release_while_stored_in_table(&mut self) {
        let held = std::mem::take(&mut self.while_stored);
        let table = self.table();
        for (path, user, lock_type) in &held {
            table.unlock(path, *user, *lock_type);
        }
        self.held = None;
    }

    /// The locks held while the operation was stored, which the engine
    /// releases once it lets go of the store ([`release`]).
    pub(super) fn after_stored(&mut self) -> Vec<(KeyPath, LockUser, u16)> {
        std::mem::take(&mut self.while_stored)
    }

    /// `LockTable::release_path` once the operation is stored: a commit
    /// releases the records it wrote, and keeps them locked when its save
    /// fails.
    pub fn release_once_stored(&mut self, path: KeyPath, user: LockUser) {
        self.releases.push((path, user));
    }

    /// Record each call the operation makes of the table, with its answer
    /// (the shadow's, of the file engine's run, `super::shadow`).
    #[cfg(debug_assertions)]
    pub(super) fn record_calls(&mut self) {
        self.calls = Some(Calls::Recording(Vec::new()));
    }

    /// Answer each call the operation makes from `calls`, the file engine's
    /// run's, in order, without a table (the shadow's twin's run): a call
    /// other than the one recorded there is a difference
    /// ([`Self::calls_and_lists`]).
    #[cfg(debug_assertions)]
    pub(super) fn replay_calls(&mut self, calls: Vec<(LockAsk, LockAnswer)>) {
        self.calls = Some(Calls::Replaying(calls.into(), None));
    }

    /// `ask` of the table, answered as [`Self::record_calls`] or
    /// [`Self::replay_calls`] says: on the file engine's run by `perform`,
    /// recorded; on the twin's by the file engine's answer.
    #[cfg(debug_assertions)]
    fn asked(&mut self, ask: LockAsk, perform: impl FnOnce(&mut Self) -> LockAnswer) -> LockAnswer {
        if let Some(Calls::Replaying(calls, differs)) = &mut self.calls {
            return match calls.pop_front() {
                Some((asked, answer)) if asked == ask => answer,
                other => {
                    differs.get_or_insert_with(|| {
                        format!(
                            "the store backing's run asked the lock table {} where the file \
                             engine's asked {}",
                            ask.described(),
                            other.map_or("nothing more".into(), |(asked, _)| asked.described())
                        )
                    });
                    LockAnswer::Done
                }
            };
        }
        let answer = perform(self);
        if let Some(Calls::Recording(calls)) = &mut self.calls {
            calls.push((ask, answer.clone()));
        }
        answer
    }

    /// The calls recorded, or the first difference of a replay with those
    /// left unasked, and what the operation keeps to do once stored or to
    /// take back (the shadow's comparison, `super::shadow`).
    #[cfg(debug_assertions)]
    pub(super) fn calls_and_lists(
        &mut self,
    ) -> (Result<Vec<(LockAsk, LockAnswer)>, String>, LocksState) {
        let calls = match self.calls.take() {
            Some(Calls::Recording(calls)) => Ok(calls),
            Some(Calls::Replaying(_, Some(differs))) => Err(differs),
            Some(Calls::Replaying(left, None)) if !left.is_empty() => Err(format!(
                "the store backing's run left {} calls of the lock table unasked, the first {}",
                left.len(),
                left.front()
                    .map_or(String::new(), |(asked, _)| asked.described())
            )),
            Some(Calls::Replaying(..)) | None => Ok(Vec::new()),
        };
        let lists = LocksState {
            taken: self.taken.clone(),
            releases: self.releases.clone(),
            while_stored: self.while_stored.clone(),
        };
        (calls, lists)
    }

    /// The operation was stored: make the releases that waited for it.
    pub(super) fn keep(mut self) {
        let releases = std::mem::take(&mut self.releases);
        if releases.is_empty() {
            return;
        }
        let table = self.table();
        for (path, user) in releases {
            table.release_path(&path, user);
        }
    }

    /// The operation was not stored: release the locks it took, newest
    /// first, which leaves the table as it was before them
    /// (`LockTable::unlock` undoes `LockTable::lock` exactly), and drop
    /// the releases that waited.
    pub(super) fn take_back(mut self) {
        let taken = std::mem::take(&mut self.taken);
        if taken.is_empty() {
            return;
        }
        let table = self.table();
        for (path, user, lock_type) in taken.into_iter().rev() {
            table.unlock(&path, user, lock_type);
        }
    }
}

/// What an operation keeps of its lock table to do once stored or to take
/// back ([`Locks::calls_and_lists`]).
#[cfg(debug_assertions)]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LocksState {
    taken: Vec<(KeyPath, LockUser, u16)>,
    releases: Vec<(KeyPath, LockUser)>,
    while_stored: Vec<(KeyPath, LockUser, u16)>,
}

/// A call an operation made of its lock table, without its answer
/// ([`Locks::record_calls`]).
#[cfg(debug_assertions)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LockAsk {
    Holds(KeyPath, LockUser, u16),
    HeldByOther(KeyPath, LockUser),
    Lock(KeyPath, LockUser, u16, String),
    Upgrade(KeyPath, LockUser, u16, u16, String),
    Unlock(KeyPath, LockUser, u16),
    Hold,
    ReleasePath(KeyPath, LockUser),
    ReleaseTxn(LockUser),
    ReleaseConnection(u32),
    LockWhileStored(LockUser, String, Vec<(KeyPath, u16)>),
    ReleaseWhileStored,
}

#[cfg(debug_assertions)]
impl LockAsk {
    /// The call's kind and the paths it names, as a message may print them
    /// (`backing::shown_path`), without the holder's name (a session's and
    /// an account's), for the shadow's message.
    fn described(&self) -> String {
        use super::backing::shown_path;
        match self {
            LockAsk::Holds(path, _, kind) => format!("holds {} type {kind}", shown_path(path)),
            LockAsk::HeldByOther(path, _) => format!("held by another {}", shown_path(path)),
            LockAsk::Lock(path, _, kind, _) => format!("lock {} type {kind}", shown_path(path)),
            LockAsk::Upgrade(path, _, from, to, _) => {
                format!("upgrade {} from {from} to {to}", shown_path(path))
            }
            LockAsk::Unlock(path, _, kind) => format!("unlock {} type {kind}", shown_path(path)),
            LockAsk::Hold => "hold".into(),
            LockAsk::ReleasePath(path, _) => format!("release {}", shown_path(path)),
            LockAsk::ReleaseTxn(_) => "release a transaction's".into(),
            LockAsk::ReleaseConnection(_) => "release a connection's".into(),
            LockAsk::LockWhileStored(_, _, locks) => {
                format!("lock while stored {} paths", locks.len())
            }
            LockAsk::ReleaseWhileStored => "release what was held while stored".into(),
        }
    }
}

#[cfg(debug_assertions)]
impl LocksState {
    /// Which of the lists differ from `theirs`, by their lengths, for the
    /// shadow's message.
    pub(super) fn difference(&self, theirs: &LocksState) -> String {
        let mut parts = Vec::new();
        if self.taken != theirs.taken {
            parts.push(format!(
                "locks taken ({} against {})",
                self.taken.len(),
                theirs.taken.len()
            ));
        }
        if self.releases != theirs.releases {
            parts.push(format!(
                "releases once stored ({} against {})",
                self.releases.len(),
                theirs.releases.len()
            ));
        }
        if self.while_stored != theirs.while_stored {
            parts.push(format!(
                "locks held while stored ({} against {})",
                self.while_stored.len(),
                theirs.while_stored.len()
            ));
        }
        format!(
            "{} (the store backing's, then the file engine's)",
            parts.join(", ")
        )
    }
}

/// The answer a call of the lock table got.
#[cfg(debug_assertions)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LockAnswer {
    Bool(bool),
    Locked(Result<(), Conflict>),
    Stored(Result<(), String>),
    Done,
}

#[cfg(debug_assertions)]
impl LockAnswer {
    fn bool(self) -> bool {
        matches!(self, LockAnswer::Bool(true))
    }

    fn locked(self) -> Result<(), Conflict> {
        match self {
            LockAnswer::Locked(locked) => locked,
            _ => Ok(()),
        }
    }

    fn stored(self) -> Result<(), String> {
        match self {
            LockAnswer::Stored(stored) => stored,
            _ => Ok(()),
        }
    }
}

/// How [`Locks`] keeps the calls an operation makes of its table, for the
/// shadow.
#[cfg(debug_assertions)]
enum Calls {
    /// The file engine's run: each call made of the table, with its answer.
    Recording(Vec<(LockAsk, LockAnswer)>),
    /// The twin's run: the file engine's calls, given again in order, and
    /// the first that differed.
    Replaying(
        std::collections::VecDeque<(LockAsk, LockAnswer)>,
        Option<String>,
    ),
}

/// Release `locks` of `table` ([`Locks::after_stored`]), taking the table's
/// mutex for it.
pub(super) fn release(table: &Mutex<LockTable>, locks: Vec<(KeyPath, LockUser, u16)>) {
    if locks.is_empty() {
        return;
    }
    let mut table = table.lock().unwrap_or_else(PoisonError::into_inner);
    for (path, user, lock_type) in &locks {
        table.unlock(path, *user, *lock_type);
    }
}
