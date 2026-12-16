//! What a transaction ([`super::Transaction`]) reads and writes through:
//! its backing (docs/server-storage.md 5, "The operations' transaction").
//!
//! The transaction keeps what is its own whatever holds the file: the log
//! lines waiting to be stored, the libraries released or emptied, the
//! paths it wrote ([`View::changed_since`]), the upkeep scope, the guard of
//! a loan, the checks of a debug build. Its backing holds the file and
//! what a change keeps to be stored or taken back: the reads of the tree as
//! written so far, the writes, the change's own record (a write refused,
//! whether the tree was written or counted as changed), the state beside
//! the tree (the derived state with its marks and kept counts, the bases),
//! savepoints, and the loan of a subtree.
//!
//! **The file engine's backing** ([`FileBacking`]) is the store and the
//! change's journal, each call what the transaction made of them before the
//! backing was drawn: a write is `Store::write_in` under the journal, a
//! savepoint a journal of its own taken back or absorbed, a loan the node
//! moved out of the tree and put back.
//!
//! **The store engine's backing** (`StoreBacking`, `store`) is a draft of
//! the file's tree over a version of a page store and the version's state
//! beside the tree, answering every call as the file engine's does: a
//! savepoint is a mark of the draft, a loan a frozen version of it. Until
//! the store engine takes writes it is built in tests and debug builds
//! only, where the shadow runs it (`super::shadow`): a release build holds
//! the file engine's backing alone.

#[cfg(any(test, debug_assertions))]
pub(crate) mod store;

use std::borrow::Cow;
use std::ops::Bound;
use std::sync::Arc;

use om_hbam::OwnedNode;

use super::transaction::{Lent, WriteError};
use super::view::{Child, Direction, Head, ReadError, Step, Version, View};
use crate::derived::Derived;
use crate::recalc::TableBasis;
use crate::store::{Bases, IndexId, Journal, Store, Writing, Written};
#[cfg(any(test, debug_assertions))]
pub(crate) use store::{StoreBacking, StoreSavepoint};

/// A path as a debug build's message prints it, without what the file
/// holds: a segment of one or two bytes in hex (the keys and ids that name
/// structure: a table, a section, a field, a kind, a low record id), a
/// longer one as its length alone, and every segment beneath a field's
/// index (`[T, 01, F, kind]` of a table) as its length whatever its size,
/// since an index's key is the text or the value indexed. A debug server
/// run on a real file writes such messages to its log (the shadow's
/// differences, `super::shadow`; the store backing's warnings): they name
/// where to look, never a record's content. Built in every build, as the
/// loan's guard names its path through it (a `debug_assert`'s message is
/// compiled in a release build too).
pub(crate) fn shown_path<S: AsRef<[u8]>>(path: &[S]) -> String {
    let beneath_index = path.len() > 4
        && om_hbam::slot::be_uint(path[0].as_ref()).is_some_and(|table| table >= 0x8000)
        && path[1].as_ref() == [crate::store::keys::INDEXES];
    let shown: Vec<String> = path
        .iter()
        .enumerate()
        .map(|(at, segment)| {
            let segment = segment.as_ref();
            match segment.len() {
                1 | 2 if !(beneath_index && at >= 4) => segment
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                0 => String::new(),
                1 => "<1 byte>".into(),
                n => format!("<{n} bytes>"),
            }
        })
        .collect();
    format!("[{}]", shown.join(", "))
}

/// A read error as such a message prints it: what failed and where
/// ([`shown_path`]), without the storage's own text, which can name a path
/// in full.
#[cfg(debug_assertions)]
pub(crate) fn shown_read_error(error: &ReadError) -> String {
    match error {
        ReadError::Unreadable { path, .. } => format!("{} could not be read", shown_path(path)),
        ReadError::TooLarge { path, limit } => format!(
            "{} holds more than {limit} bytes asked for",
            shown_path(path)
        ),
    }
}

/// What a transaction reads and writes through (the module doc).
pub(crate) enum Backing<'a> {
    /// The file engine's store and the change's journal.
    File(FileBacking<'a>),
    /// The store engine's draft and state beside the tree: built in tests
    /// and debug builds only until the store engine takes writes (the
    /// shadow's, `super::shadow`).
    #[cfg(any(test, debug_assertions))]
    Store(Box<StoreBacking>),
}

/// The file engine's backing: its store, and the journal that keeps what
/// the change replaced, to store or take back.
pub(crate) struct FileBacking<'a> {
    pub(crate) store: &'a mut Store,
    pub(crate) journal: Journal,
}

/// Where a savepoint began ([`Backing::begin_savepoint`]).
pub(crate) enum Savepoint {
    /// The journal of the change around the savepoint, which the
    /// savepoint's own journal goes back into or is taken back from.
    File(Journal),
    /// The record of the change around the savepoint; the savepoint's own
    /// holds its mark.
    #[cfg(any(test, debug_assertions))]
    Store(StoreSavepoint),
}

/// How a savepoint ends ([`Backing::end_savepoint`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SavepointEnd {
    /// Its changes stay part of the change.
    Kept,
    /// Its changes are taken back.
    TakenBack,
    /// Its work unwound: taken back, the store counted as changed.
    Unwound,
}

impl<'a> Backing<'a> {
    /// The file engine's store, a change begun on it.
    pub(crate) fn file(store: &'a mut Store) -> Self {
        let journal = store.begin_commit();
        Backing::File(FileBacking { store, journal })
    }

    /// The file engine's store, for what only it has (its checks).
    #[cfg(debug_assertions)]
    pub(crate) fn file_store(&self) -> Option<&Store> {
        match self {
            Backing::File(file) => Some(file.store),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(_) => None,
        }
    }

    /// The store engine's backing over `store`.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn store(store: StoreBacking) -> Self {
        Backing::Store(Box::new(store))
    }

    /// The change's journal, handed over at the end of the operation for
    /// the file engine to save or take back: the file engine begins its
    /// transactions over its store, so its backing is always the file's.
    pub(crate) fn into_journal(self) -> Journal {
        match self {
            Backing::File(file) => file.journal,
            #[cfg(any(test, debug_assertions))]
            Backing::Store(_) => unreachable!("the file engine's transaction is over its store"),
        }
    }

    /// The store engine's backing, at the end of the operation.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn into_store(self) -> Option<Box<StoreBacking>> {
        match self {
            Backing::File(_) => None,
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => Some(store),
        }
    }

    /// The change's journal, a new one begun in its place (tests).
    #[cfg(test)]
    pub(crate) fn take_journal(&mut self) -> Journal {
        match self {
            Backing::File(file) => {
                let fresh = file.store.begin_commit();
                std::mem::replace(&mut file.journal, fresh)
            }
            #[cfg(any(test, debug_assertions))]
            Backing::Store(_) => unreachable!("a test's journal of the file engine's transaction"),
        }
    }

    // Reads: the tree as written so far.

    pub(crate) fn version(&self) -> Version {
        match self {
            Backing::File(file) => file.store.version(),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.version(),
        }
    }

    pub(crate) fn head(&self, path: &[&[u8]]) -> Result<Option<Head<'_>>, ReadError> {
        match self {
            Backing::File(file) => Ok(file.store.tree_view().head(path)),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.head(path),
        }
    }

    pub(crate) fn subtree(
        &self,
        path: &[&[u8]],
        limit: usize,
    ) -> Result<Option<Cow<'_, OwnedNode>>, ReadError> {
        match self {
            Backing::File(file) => Ok(file.store.tree_view().lend(path, limit)?.map(Cow::Borrowed)),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => Ok(store.subtree(path, limit)?.map(Cow::Owned)),
        }
    }

    pub(crate) fn children_page<'v>(
        &'v self,
        path: &[&[u8]],
        from: Bound<&[u8]>,
        direction: Direction,
        max: usize,
        out: &mut Vec<Child<'v>>,
    ) -> Result<bool, ReadError> {
        match self {
            Backing::File(file) => file
                .store
                .tree_view()
                .children_into(path, from, direction, max, out),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.children_page(path, from, direction, max, out),
        }
    }

    pub(crate) fn subtrees_page<'v>(
        &'v self,
        path: &[&[u8]],
        from: Bound<&[u8]>,
        direction: Direction,
        max: usize,
        limit: usize,
        out: &mut Vec<Cow<'v, OwnedNode>>,
    ) -> Result<bool, ReadError> {
        match self {
            Backing::File(file) => file
                .store
                .tree_view()
                .subtrees_into(path, from, direction, max, limit, out),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.subtrees_page(path, from, direction, max, limit, out),
        }
    }

    pub(crate) fn walk_page<'v>(
        &'v self,
        path: &[&[u8]],
        after: Option<&[Vec<u8>]>,
        max: usize,
        out: &mut Vec<Step<'v>>,
    ) -> Result<Option<Vec<Vec<u8>>>, ReadError> {
        match self {
            Backing::File(file) => Ok(file.store.tree_view().walk_into(path, after, max, out)),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.walk_page(path, after, max, out),
        }
    }

    pub(crate) fn changed_since(&self, path: &[&[u8]], since: Version) -> Result<bool, ReadError> {
        match self {
            Backing::File(file) => file.store.tree_view().changed_since(path, since),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.changed_since(path, since),
        }
    }

    pub(crate) fn count_children(&self, path: &[&[u8]]) -> Result<usize, ReadError> {
        match self {
            Backing::File(file) => file.store.tree_view().count_children(path),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.count_children(path),
        }
    }

    // Writes.

    /// Put `node` (with its children) at `path`, or remove what is there
    /// (`None`), as `how` says; `None` when the tree is as it was.
    pub(crate) fn write(
        &mut self,
        path: &[Vec<u8>],
        node: Option<OwnedNode>,
        how: Writing,
    ) -> Result<Option<Written>, WriteError> {
        match self {
            Backing::File(file) => file
                .store
                .write_in(&mut file.journal, path, node, how)
                .map_err(WriteError::Refused),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.write(path, node, how),
        }
    }

    /// A read the backing made for itself that failed, or that broke the
    /// store engine's draft: the change's (`StoreBacking::failed`). The
    /// file engine's never fail.
    pub(crate) fn read_failure(&self) -> Option<ReadError> {
        match self {
            Backing::File(_) => None,
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.read_failure(),
        }
    }

    // The change's own record.

    pub(crate) fn refuse(&mut self, reason: String) {
        match self {
            Backing::File(file) => file.journal.refuse(reason),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.refuse(reason),
        }
    }

    pub(crate) fn is_refused(&self) -> bool {
        match self {
            Backing::File(file) => file.journal.is_refused(),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.is_refused(),
        }
    }

    pub(crate) fn wrote_tree(&self) -> bool {
        match self {
            Backing::File(file) => file.journal.wrote_tree(),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.wrote_tree(),
        }
    }

    /// Whether the change has anything to store or take back (a debug
    /// build's check).
    #[cfg(debug_assertions)]
    pub(crate) fn changed(&self) -> bool {
        match self {
            Backing::File(file) => file.journal.changed(),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.changed(),
        }
    }

    /// The derived state as it was before the change's first change of it,
    /// when the change changed it (a debug build's check).
    #[cfg(debug_assertions)]
    pub(crate) fn kept_schema(&self) -> Option<&Arc<Derived>> {
        match self {
            Backing::File(file) => file.journal.kept_schema(),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.kept_schema(),
        }
    }

    #[cfg(test)]
    pub(crate) fn kept_beside_tree(&self) -> bool {
        match self {
            Backing::File(file) => file.journal.kept_beside_tree(),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.kept_beside_tree(),
        }
    }

    pub(crate) fn count_as_changed(&mut self) {
        match self {
            Backing::File(file) => file.store.count_as_changed(&mut file.journal),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.count_as_changed(),
        }
    }

    // The state beside the tree.

    pub(crate) fn derived(&self) -> &Arc<Derived> {
        match self {
            Backing::File(file) => file.store.derived(),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.derived(),
        }
    }

    /// Read the derived state again after writes that reached it, the
    /// accounts with it, the state before them kept to take back.
    pub(crate) fn settle_schema(&mut self) {
        match self {
            Backing::File(file) => {
                file.store.schema_changed_in(&mut file.journal);
                file.store.follow_accounts(Some(&mut file.journal));
            }
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.settle_schema(),
        }
    }

    pub(crate) fn forget_every_mark(&mut self) {
        match self {
            Backing::File(file) => file.store.forget_every_mark(&mut file.journal),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.forget_every_mark(),
        }
    }

    pub(crate) fn keep_mark(&mut self, id: IndexId, agrees: bool) {
        match self {
            Backing::File(file) => file.store.keep_mark(&mut file.journal, id, agrees),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.keep_mark(id, agrees),
        }
    }

    pub(crate) fn keep_counts(&mut self, id: IndexId, counts: (u64, u64)) {
        match self {
            Backing::File(file) => file.store.keep_counts(&mut file.journal, id, counts),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.keep_counts(id, counts),
        }
    }

    pub(crate) fn bases(&self) -> &Arc<Bases> {
        match self {
            Backing::File(file) => file.store.bases(),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.bases(),
        }
    }

    /// Set `table`'s basis; whether that changed it.
    pub(crate) fn set_basis(&mut self, table: &[u8], basis: Option<TableBasis>) -> bool {
        match self {
            Backing::File(file) => file
                .store
                .set_basis_in(Some(&mut file.journal), table, basis),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.set_basis(table, basis),
        }
    }

    pub(crate) fn is_read_only(&self) -> bool {
        match self {
            Backing::File(file) => file.store.is_read_only(),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.is_read_only(),
        }
    }

    // Savepoints and unwinding.

    /// A savepoint begins: what follows can be taken back to here.
    pub(crate) fn begin_savepoint(&mut self) -> Savepoint {
        match self {
            Backing::File(file) => {
                let inner = file.store.begin_commit();
                Savepoint::File(std::mem::replace(&mut file.journal, inner))
            }
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => Savepoint::Store(store.begin_savepoint()),
        }
    }

    /// The savepoint `begun` ends as `end` says.
    pub(crate) fn end_savepoint(&mut self, begun: Savepoint, end: SavepointEnd) {
        match (self, begun) {
            (Backing::File(file), Savepoint::File(outer)) => {
                let inner = std::mem::replace(&mut file.journal, outer);
                match end {
                    SavepointEnd::Kept => file.journal.absorb(inner),
                    SavepointEnd::TakenBack => file.store.roll_back(inner),
                    SavepointEnd::Unwound => file.store.roll_back_unwound(inner),
                }
            }
            #[cfg(any(test, debug_assertions))]
            (Backing::Store(store), Savepoint::Store(outer)) => {
                store.end_savepoint(outer, end == SavepointEnd::Kept);
            }
            #[cfg(any(test, debug_assertions))]
            _ => unreachable!("a savepoint ends on the backing it began on"),
        }
    }

    /// The change was left by a panic: take back all of it, the store
    /// counted as changed, and begin again from the store as it is then.
    pub(crate) fn unwind(&mut self) {
        match self {
            Backing::File(file) => {
                let fresh = file.store.begin_commit();
                let journal = std::mem::replace(&mut file.journal, fresh);
                file.store.roll_back_unwound(journal);
                // Begun again from the store as it was put back, so that the
                // engine, rolling this one back, leaves it so.
                file.journal = file.store.begin_commit();
            }
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => store.unwind(),
        }
    }

    // The loan.

    /// Lend the subtree at `path`, whole and read-only: `None` when nothing
    /// is there; a read that fails while the store engine's looks is the
    /// loan's failure (the file engine's never fails).
    pub(crate) fn lend(&mut self, path: &[&[u8]]) -> Result<Option<Lent>, ReadError> {
        match self {
            Backing::File(file) => Ok(file.store.lend(path).map(Lent::file)),
            #[cfg(any(test, debug_assertions))]
            Backing::Store(store) => Ok(store
                .lend(path)?
                .map(|(frozen, path, split)| Lent::store(frozen, path, split))),
        }
    }

    /// Take back the loan of `path`.
    pub(crate) fn give_back(&mut self, path: &[&[u8]], lent: Lent) {
        match self {
            Backing::File(file) => {
                if let Some(node) = lent.into_node() {
                    file.store.give_back(path, node);
                }
            }
            // Nothing was taken out: the frozen version goes with the loan.
            #[cfg(any(test, debug_assertions))]
            Backing::Store(_) => drop(lent),
        }
    }
}
