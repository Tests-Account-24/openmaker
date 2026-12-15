//! The store engine's backing of a transaction ([`StoreBacking`];
//! docs/server-storage.md 5, "The operations' transaction"): a draft of the
//! file's tree over one version of it in a page store
//! (`om_store::draft`), and the version's state beside the tree.
//!
//! **Writes wait for a read.** A write becomes the edits that make the
//! tree as written ([`diff`]): a put of each node that differs from the one
//! there or is new, in key order, and a delete of each node that goes, so
//! that a subtree replaced by one that differs in a value puts that value
//! alone, and a write that leaves the tree as it was is no edit (and no
//! change, as on the file engine). The edits wait, in order, and are
//! applied to the draft as one batch (`Draft::apply`) only when:
//!
//! - a read reaches one: a node, a subtree, a listing, a walk or a count at
//!   a path at, above or beneath the path of a waiting write, through the
//!   transaction or by the write path itself (the node a write replaces or
//!   removes, read to find whether it changes anything);
//! - a checked put asks what the file can hold beneath its parents, and a
//!   waiting write is at, above or beneath the put's top-level node;
//! - the derived state is read again from the tree (its catalog, its
//!   accounts), a savepoint begins (its mark holds the tree as written), a
//!   loan begins (its frozen version too), or the net edits are asked for;
//! - or the waiting edits pass [`WAITING_EDITS`] edits or
//!   [`WAITING_BYTES`] bytes, which bounds what they hold in memory.
//!
//! Any other read reads the draft as it is, which is the tree as written
//! there. A read of a node's own kind and value (`View::node`) with waiting
//! writes beneath it alone, none at or above it, is answered from the draft
//! and the waiting writes without applying them: a waiting put beneath
//! makes the node a list (a put makes its ancestors lists, a leaf's empty
//! value gone, `om_store::tree::Edit::Put`), deletes beneath leave it as
//! it is (but at the root, whose list flag is its children's). A put asks
//! the same of each of its ancestors, whether it is there as a list. A
//! listing or a count of a node's children with waiting writes deeper than
//! its children alone, each child on their way a list in the draft
//! already, is read from the draft too: writes beneath a list leave it as
//! it is. So is a full forward page of children whose waiting writes among
//! the node's children all come after its last child, when a child after
//! it survives them (a commit's changed records, after the first page a
//! check of the records node reads). So a commit's records, each written beneath the
//! table's records node, wait together until something reads where one of
//! them is.
//!
//! **The savepoint** is a nested [`Mark`] of the draft, taken with the
//! state beside the tree; taking it back restores both. **The loan** is a
//! [`Frozen`] version taken once the waiting writes are applied, read
//! through by the lent subtree's path. A read that fails as the backing
//! looks for the lent node is the loan's failure, answered before any work
//! runs (never taken for the node there or not there); a read of the loan
//! that fails later is noted and answered as nothing there, and the
//! transaction then fails the loan as a read that failed
//! (`Transaction::lend`). A read the derived state or the accounts need
//! that fails refuses the change, never leaving a schema or accounts read
//! from part of the tree. **The state beside the tree** (the derived state
//! with its verified-index marks and kept counts, the bases of stored
//! calculations, and the generation that says when the accounts are decoded
//! again) is kept by version: each savepoint level records it as it was,
//! and what the change changed of it, exactly as the file engine's journal
//! does, so that both answer the same.
//!
//! **Reads with a limit.** A subtree or a page of subtrees read with a
//! limit other than `NO_LIMIT` is not answered as the file engine answers
//! it: the store backing counts the subtree it builds (`PagedView`), each
//! list as large as its children, where the file engine counts the memory
//! of the owned tree it holds, whose vectors' room depends on how it was
//! built; and its page of subtrees is whole or nothing on an error, where
//! the file engine's keeps the subtrees before the one refused. So near a
//! limit one may refuse what the other gives. No operation makes such a
//! read through its transaction (they pass `NO_LIMIT`); the backing counts
//! any it is given (`Stats::limited_reads`, which the shadow reports) and a
//! debug build warns of it, naming the path.
//!
//! **Bounds.** A write whose edits pass what the store holds
//! (`om_store::tree::check_edits`: 64 segments, 65,535 bytes of path or of
//! value) is refused, with nothing applied, and recorded
//! ([`StoreBacking::beyond`]). The file engine accepts such a value,
//! checked or not: it holds it whole and its save writes it in pieces of
//! 1,000 bytes, as every value over 1,000 bytes (`om_hbam::writer`, which
//! refuses only one past 4 GiB). The store engine is to split such a value
//! as the writer does or refuse the write before it is logged (#764); the
//! shadow counts each such write as a difference. A read that fails beneath
//! the draft (a page that does not read or check) fails the read, and met
//! by a write it refuses the write. One the backing made for itself (a
//! write's own read, the derived state's or the accounts' read again), or a
//! batch or a take-back that leaves the draft broken, is the change's, not
//! a savepoint's: no savepoint taken back or unwound forgets it, and the
//! change is refused from then on and never stored
//! ([`StoreBacking::failed`]). A refusal of what the file cannot hold stays
//! with its savepoint, as in the file engine's journal.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use log::debug;
use om_hbam::writer::{holds_value, unwritable, Unwritable};
use om_hbam::OwnedNode;
use om_store::draft::{Bounds, Draft, DraftError, DraftPages, Frozen, Mark, Net};
use om_store::page::{
    EntryPages, Fault, Hash, Page, PageNo, PageStore, Release, Root, StoreError, TreeName,
};
use om_store::tree::{self, Edit, Node};

use super::super::paged::{apply_unit, PagedView};
use super::super::store::StoreFolder;
use super::super::view::{
    owned_path, Child, Direction, Head, ReadError, Step, Version, View, NO_LIMIT,
};
use crate::derived::{self, Counts, Derived, Marks};
use crate::recalc::TableBasis;
use crate::store::{
    describe, describe_value, feeds_derived, verified_at, Bases, IndexId, VerifiedAt, Writing,
    Written,
};

/// How many waiting edits a backing holds before it applies them.
pub(crate) const WAITING_EDITS: usize = 16_384;

/// How many bytes of paths and values the waiting edits hold before they
/// are applied.
pub(crate) const WAITING_BYTES: usize = 8 << 20;

/// A page store read through, behind one type: what a backing's draft
/// reads beneath its own pages, whatever holds them (the page file, or a
/// store in memory). Read only: a draft opens no unit of work beneath it.
pub(crate) struct Beneath(Arc<dyn ReadPages + Send + Sync>);

trait ReadPages {
    fn read_page(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault>;
}

impl<S: PageStore + ?Sized> ReadPages for S {
    fn read_page(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault> {
        self.read(number, hash)
    }
}

impl Beneath {
    pub(crate) fn new<S: PageStore + Send + Sync + 'static>(store: Arc<S>) -> Beneath {
        Beneath(store)
    }

    /// The page file of the store engine's folder `folder`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn folder(folder: Arc<StoreFolder>) -> Beneath {
        Beneath(folder)
    }
}

impl ReadPages for StoreFolder {
    fn read_page(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault> {
        self.pages().read(number, hash)
    }
}

impl PageStore for Beneath {
    type Entry<'a> = NoUnit;

    fn read(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault> {
        self.0.read_page(number, hash)
    }

    fn trees(&self) -> Vec<(TreeName, Root)> {
        Vec::new()
    }

    fn root(&self, _name: &TreeName) -> Option<Root> {
        None
    }

    fn begin(&self) -> Result<NoUnit, StoreError> {
        Err(StoreError::Failed(
            "a backing's draft writes nothing beneath it".into(),
        ))
    }
}

/// No unit of work: [`Beneath`] opens none.
pub(crate) enum NoUnit {}

impl EntryPages for NoUnit {
    fn allocate(&mut self) -> Result<PageNo, StoreError> {
        match *self {}
    }

    fn write(&mut self, _page: Arc<Page>) -> Result<(), StoreError> {
        match *self {}
    }

    fn release(&mut self, _number: PageNo, _hash: &Hash, _how: Release) -> Result<(), StoreError> {
        match *self {}
    }

    fn add_tree(&mut self, _name: &TreeName, _root: Root) {
        match *self {}
    }

    fn drop_tree(&mut self, _name: &TreeName) {
        match *self {}
    }

    fn rename_tree(&mut self, _from: &TreeName, _to: &TreeName) {
        match *self {}
    }

    fn set_root(&mut self, _name: &TreeName, _root: Root) {
        match *self {}
    }

    fn commit(self) -> Result<(), StoreError> {
        match self {}
    }
}

/// What a version keeps beside its tree, as the file engine's store keeps
/// it (`crate::store::Store`): the derived state with its verified-index
/// marks and kept counts, the bases of stored calculations, and the count
/// of changes of what the derived state reads, against which the accounts
/// were last decoded (`Store::follow_accounts`).
#[derive(Clone)]
pub(crate) struct State {
    pub(crate) derived: Arc<Derived>,
    pub(crate) bases: Arc<Bases>,
    pub(crate) generation: u64,
    pub(crate) accounts_at: u64,
}

/// The change's own record at one level of savepoints, kept as the file
/// engine's journal keeps it (`crate::store::Journal`), so that both
/// backings answer the same.
pub(crate) struct Record {
    /// The draft's version where the level began, which taking it back
    /// puts back.
    mark: Mark<Beneath>,
    /// Whether a write of the level changed the tree, or was counted.
    wrote: bool,
    /// Why a write of the level was refused: what the file cannot hold
    /// (`Transaction::refuse`), which a take-back of the level forgets, as
    /// the file engine's journal does. A read that failed is not here
    /// ([`StoreBacking::failed`]).
    refused: Option<String>,
    /// Whether the change counts the tree as changed all the same.
    counted: bool,
    /// The derived state before the level's first change of it.
    schema: Option<Arc<Derived>>,
    /// The bases before the level's first change of them.
    bases: Option<Arc<Bases>>,
}

impl Record {
    fn begin(mark: Mark<Beneath>) -> Record {
        Record {
            mark,
            wrote: false,
            refused: None,
            counted: false,
            schema: None,
            bases: None,
        }
    }
}

/// A defect planted for a test to find (`tests`).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plant {
    /// A read reads the draft without applying the waiting writes it
    /// reaches.
    ReadsBeforeApplying,
    /// A write puts the new subtree whole, every node of it.
    PutsWhole,
    /// A savepoint taken back leaves the draft as it is.
    KeepsTakenBack,
    /// A write keeps the verified-index marks it should forget.
    MarksKept,
    /// A write keeps the kept counts it should forget.
    CountsKept,
}

/// What a backing did, for the measurements and the shadow's report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    /// Batches applied to the draft.
    pub(crate) batches: u64,
    /// Edits they held.
    pub(crate) batch_edits: u64,
    /// Time spent applying them.
    pub(crate) batch_time: Duration,
    /// Batches a read (or a write's own read) made.
    pub(crate) forced_by_reads: u64,
    /// Time spent finding the edits of writes ([`diff`]), the reads of the
    /// nodes they replace included, the batches those reads made apart.
    pub(crate) write_time: Duration,
    /// Reads made with a limit other than `NO_LIMIT` (the module doc's
    /// "Reads with a limit").
    pub(crate) limited_reads: u64,
}

/// The draft and the writes waiting for it.
struct Work {
    draft: Draft<Beneath>,
    waiting: Waiting,
    #[cfg(test)]
    plant: Option<Plant>,
    /// Why the draft can no longer be read: a batch failed to apply, and
    /// the writes it held are lost.
    broken: Option<String>,
    stats: Stats,
}

/// Writes not yet applied to the draft (the module doc).
#[derive(Default)]
struct Waiting {
    edits: Vec<Edit>,
    bytes: usize,
    /// The path of each waiting write (the top of its edits), and, for
    /// each proper prefix of the path of a waiting put, how many are
    /// beneath it.
    paths: BTreeSet<Vec<Vec<u8>>>,
    puts_beneath: HashMap<Vec<Vec<u8>>, usize>,
    /// For each node a waiting write is a child of, those children, each
    /// with whether a delete of it waits.
    children: HashMap<Vec<Vec<u8>>, BTreeMap<Vec<u8>, bool>>,
    /// For each node with waiting writes deeper than its children, the
    /// children on the way to them.
    ways: HashMap<Vec<Vec<u8>>, BTreeSet<Vec<u8>>>,
}

impl Waiting {
    fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    /// Whether a waiting write is at, above or beneath `path`.
    fn touches(&self, path: &[Vec<u8>]) -> bool {
        if self.paths.is_empty() {
            return false;
        }
        (0..=path.len()).any(|n| self.paths.contains(&path[..n]))
            || self
                .paths
                .range::<[Vec<u8>], _>((Bound::Excluded(path), Bound::Unbounded))
                .next()
                .is_some_and(|next| next.starts_with(path))
    }

    /// Whether a waiting put is beneath `path`.
    fn put_beneath(&self, path: &[Vec<u8>]) -> bool {
        self.puts_beneath.contains_key(path)
    }

    fn add(&mut self, path: &[Vec<u8>], put: bool, edits: Vec<Edit>) {
        for edit in &edits {
            self.bytes += edit_bytes(edit);
        }
        self.edits.extend(edits);
        if put {
            for n in 0..path.len() {
                *self.puts_beneath.entry(path[..n].to_vec()).or_default() += 1;
            }
        }
        if let Some((child, parent)) = path.split_last() {
            *self
                .children
                .entry(parent.to_vec())
                .or_default()
                .entry(child.clone())
                .or_default() |= !put;
        }
        for n in 0..path.len().saturating_sub(1) {
            self.ways
                .entry(path[..n].to_vec())
                .or_default()
                .insert(path[n].clone());
        }
        self.paths.insert(path.to_vec());
    }

    fn take(&mut self) -> Vec<Edit> {
        let edits = std::mem::take(&mut self.edits);
        *self = Waiting::default();
        edits
    }
}

fn edit_bytes(edit: &Edit) -> usize {
    match edit {
        Edit::Put { path, node } => path.iter().map(Vec::len).sum::<usize>() + node.value().len(),
        Edit::Delete { path } => path.iter().map(Vec::len).sum(),
    }
}

fn unreadable(path: &[&[u8]], why: impl std::fmt::Display) -> ReadError {
    ReadError::Unreadable {
        path: owned_path(path),
        why: why.to_string(),
    }
}

impl Work {
    /// Apply the waiting writes as one batch.
    fn apply_waiting(&mut self) -> Result<(), String> {
        if let Some(why) = &self.broken {
            return Err(why.clone());
        }
        if self.waiting.is_empty() {
            return Ok(());
        }
        let edits = self.waiting.take();
        let started = Instant::now();
        let applied = self.draft.apply(&edits);
        self.stats.batch_time += started.elapsed();
        match applied {
            Ok(()) => {
                self.stats.batches += 1;
                self.stats.batch_edits += edits.len() as u64;
                Ok(())
            }
            Err(error) => {
                let why = format!("a batch of the store backing's draft failed: {error}");
                self.broken = Some(why.clone());
                Err(why)
            }
        }
    }

    /// Make the draft hold every waiting write at, above or beneath `path`
    /// before it is read there.
    fn reach(&mut self, path: &[&[u8]]) -> Result<(), ReadError> {
        if let Some(why) = &self.broken {
            return Err(unreadable(path, why));
        }
        if self.waiting.is_empty() {
            return Ok(());
        }
        #[cfg(test)]
        if self.plant == Some(Plant::ReadsBeforeApplying) {
            return Ok(());
        }
        let owned = owned_path(path);
        if self.waiting.touches(&owned) {
            self.stats.forced_by_reads += 1;
            self.apply_waiting().map_err(|why| unreadable(path, why))?;
        }
        Ok(())
    }

    /// The node at `path`, without its children, when every waiting write
    /// that reaches it is beneath it: read from the draft, and made a list
    /// when a waiting put is beneath it (a put makes its ancestors lists, a
    /// leaf's empty value gone, `om_store::tree::Edit::Put`), as it is when
    /// only deletes are (a delete beneath a node leaves the node as it is);
    /// `None` when the read must apply the waiting writes first: one is at
    /// or above `path`, or `path` is the root with deletes alone beneath it
    /// (whether the root lists anything is its children's).
    fn head_above_waiting(
        &mut self,
        path: &[&[u8]],
        version: Version,
    ) -> Result<Option<Option<Head<'static>>>, ReadError> {
        if self.broken.is_some() || self.waiting.is_empty() {
            return Ok(None);
        }
        #[cfg(test)]
        if self.plant == Some(Plant::ReadsBeforeApplying) {
            return Ok(None);
        }
        let owned = owned_path(path);
        let at_or_above = (0..=owned.len()).any(|n| self.waiting.paths.contains(&owned[..n]));
        if at_or_above || !self.waiting.touches(&owned) {
            return Ok(None);
        }
        let put = self.waiting.put_beneath(&owned);
        if !put && path.is_empty() {
            return Ok(None);
        }
        let head = self.view(version)?.node(path)?.map(Head::into_owned);
        Ok(Some(if put { Some(ensured(head)) } else { head }))
    }

    /// Whether the children of the node at `path`, each with its own kind
    /// and value, are the draft's whatever the waiting writes: no waiting
    /// write is at or above `path` or at one of its children, and each child
    /// on the way to one deeper is in the draft as a list already, which
    /// writes beneath it leave as it is. Then a listing or a count of them
    /// is read without applying the waiting writes.
    fn children_above_waiting(&self, path: &[&[u8]], version: Version) -> Result<bool, ReadError> {
        if self.broken.is_some() || self.waiting.is_empty() {
            return Ok(false);
        }
        #[cfg(test)]
        if self.plant == Some(Plant::ReadsBeforeApplying) {
            return Ok(false);
        }
        let owned = owned_path(path);
        let at_or_above = (0..=owned.len()).any(|n| self.waiting.paths.contains(&owned[..n]));
        if at_or_above || self.waiting.children.contains_key(&owned) {
            return Ok(false);
        }
        let Some(ways) = self.waiting.ways.get(&owned) else {
            // Nothing waits beneath it.
            return Ok(false);
        };
        let view = self.view(version)?;
        for segment in ways {
            let mut child = path.to_vec();
            child.push(segment);
            if !view.node(&child)?.is_some_and(|head| head.list) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A forward page of the children of the node at `path` read from the
    /// draft, when the waiting writes cannot change it: none is at or above
    /// `path`; the draft has a child after the page; every waiting write
    /// among the node's children is after the page's last child, and a
    /// child after the page survives them (the draft's next, when no delete
    /// waits at it, or one a put waits at and no delete did), so that more
    /// follow as the draft says (deletes of every child after the page would
    /// leave none); and each child of the page with waiting writes deeper
    /// beneath it is a list, which they leave as it is. `None` when the page
    /// must be read with them applied (or nothing waits beneath `path`).
    fn page_above_waiting(
        &self,
        path: &[&[u8]],
        from: Bound<&[u8]>,
        max: usize,
        version: Version,
    ) -> Result<Option<(Vec<Child<'static>>, bool)>, ReadError> {
        if self.broken.is_some() || self.waiting.is_empty() || max == 0 {
            return Ok(None);
        }
        #[cfg(test)]
        if self.plant == Some(Plant::ReadsBeforeApplying) {
            return Ok(None);
        }
        let owned = owned_path(path);
        let at_or_above = (0..=owned.len()).any(|n| self.waiting.paths.contains(&owned[..n]));
        let (children, ways) = (
            self.waiting.children.get(&owned),
            self.waiting.ways.get(&owned),
        );
        if at_or_above || (children.is_none() && ways.is_none()) {
            return Ok(None);
        }
        let view = self.view(version)?;
        // The page and the draft's child after it.
        let Some(ahead) = max.checked_add(1) else {
            return Ok(None);
        };
        let mut page = Vec::new();
        view.children_page(path, from, Direction::Forward, ahead, &mut page)?;
        if page.len() != ahead {
            return Ok(None);
        }
        let Some(next) = page.pop() else {
            return Ok(None);
        };
        let Some(last) = page.last() else {
            return Ok(None);
        };
        let last = last.segment.as_ref();
        if children.is_some_and(|children| children.keys().any(|s| s.as_slice() <= last)) {
            return Ok(None);
        }
        // A child after the page survives the waiting writes: the draft's
        // next, when no delete waits at it, or one a put waits at and no
        // delete did. Then more follow, as the draft says.
        let deleted_waits = |segment: &[u8]| {
            children
                .and_then(|children| children.get(segment))
                .is_some_and(|deleted| *deleted)
        };
        let survives = !deleted_waits(next.segment.as_ref())
            || children.is_some_and(|children| children.values().any(|deleted| !deleted));
        if !survives {
            return Ok(None);
        }
        let ways_kept = ways.is_none_or(|ways| {
            ways.iter().filter(|s| s.as_slice() <= last).all(|way| {
                page.iter()
                    .any(|child| child.segment.as_ref() == way.as_slice() && child.head.list)
            })
        });
        if !ways_kept {
            return Ok(None);
        }
        let page = page
            .into_iter()
            .map(|child| Child {
                segment: Cow::Owned(child.segment.into_owned()),
                head: child.head.into_owned(),
            })
            .collect();
        Ok(Some((page, true)))
    }

    /// The draft as it is, read at `version`.
    fn view(&self, version: Version) -> Result<AtVersion<'_>, ReadError> {
        Ok(AtVersion {
            paged: PagedView::open(self.draft.reader(), self.draft.root())?,
            version,
        })
    }
}

/// The draft's version read as the transaction's version: a [`PagedView`]
/// that answers `version` and `changed_since` as the file engine's tree
/// does (`TreeView`), by the version alone (the transaction adds what its
/// own writes changed).
pub(crate) struct AtVersion<'s> {
    paged: PagedView<'s, DraftPages<Beneath>>,
    version: Version,
}

impl View for AtVersion<'_> {
    fn version(&self) -> Version {
        self.version
    }

    fn node(&self, path: &[&[u8]]) -> Result<Option<Head<'_>>, ReadError> {
        self.paged.node(path)
    }

    fn subtree(
        &self,
        path: &[&[u8]],
        limit: usize,
    ) -> Result<Option<Cow<'_, OwnedNode>>, ReadError> {
        self.paged.subtree(path, limit)
    }

    fn subtree_within(
        &self,
        path: &[&[u8]],
        work: om_query::program::Size,
    ) -> Result<Option<Cow<'_, OwnedNode>>, ReadError> {
        self.paged.subtree_within(path, work)
    }

    fn children_page<'v>(
        &'v self,
        path: &[&[u8]],
        from: Bound<&[u8]>,
        direction: Direction,
        max: usize,
        out: &mut Vec<Child<'v>>,
    ) -> Result<bool, ReadError> {
        self.paged.children_page(path, from, direction, max, out)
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
        self.paged
            .subtrees_page(path, from, direction, max, limit, out)
    }

    fn walk_page<'v>(
        &'v self,
        path: &[&[u8]],
        after: Option<&[Vec<u8>]>,
        max: usize,
        out: &mut Vec<Step<'v>>,
    ) -> Result<Option<Vec<Vec<u8>>>, ReadError> {
        self.paged.walk_page(path, after, max, out)
    }

    fn changed_since(&self, _path: &[&[u8]], since: Version) -> Result<bool, ReadError> {
        Ok(self.version > since)
    }

    fn count_children(&self, path: &[&[u8]]) -> Result<usize, ReadError> {
        self.paged.count_children(path)
    }
}

/// A transaction's backing on the store engine (the module doc).
pub(crate) struct StoreBacking {
    work: Mutex<Work>,
    state: State,
    record: Record,
    /// The version the transaction reads ([`View::version`]).
    version: Version,
    read_only: bool,
    /// Why a write was refused for passing what the store holds, which
    /// the file engine accepts (the module doc's "Bounds"): the first such
    /// write.
    beyond: Option<String>,
    /// The first read beneath the draft that failed where the backing made
    /// it for itself: a write's own read of what it replaces, the derived
    /// state's or the accounts' read again. With a draft a failed batch or
    /// take-back left broken (`Work::broken`), it is the change's, not a
    /// savepoint's: no savepoint taken back or unwound forgets it, and it
    /// refuses the change from then on ([`Self::is_refused`]), which is
    /// never stored, since what it read is not the tree.
    failed: Option<String>,
}

/// Where a savepoint began on the store engine: the change's record around
/// it (the savepoint's own record holds its mark).
pub(crate) struct StoreSavepoint {
    outer: Record,
}

/// The node of the store engine's edits `node` is, without its children:
/// a list when it opens one or has children, with its value if it has
/// one.
pub(crate) fn edit_node(node: &OwnedNode) -> Node {
    match (node.push || !node.children.is_empty(), &node.value) {
        (false, Some(value)) => Node::Value(value.clone()),
        (true, Some(value)) => Node::Both(value.clone()),
        (_, None) => Node::List,
    }
}

/// One step of [`diff`].
enum Diffing<'n> {
    /// Make the subtree at the path, `old`, into `new`.
    Diff(Vec<Vec<u8>>, &'n OwnedNode, &'n OwnedNode),
    /// Put `new` and every node under it.
    Put(Vec<Vec<u8>>, &'n OwnedNode),
    /// Delete the node at the path.
    Delete(Vec<Vec<u8>>),
}

/// The edits that make the subtree at `path`, `old` (none when missing),
/// into `new` (the module doc): where a node and the one replacing it are
/// the same node (the same kind and value), its children are matched by
/// segment, a child gone deleted, a new one put with everything under it,
/// one in both compared the same way; elsewhere the new node is put, which
/// replaces everything under the old one, and then every node under it.
/// In key order. Children out of key order (which no reader of the file
/// gives, and which the store would hold in key order) are put whole.
pub(crate) fn diff(path: &[Vec<u8>], old: Option<&OwnedNode>, new: &OwnedNode) -> Vec<Edit> {
    let mut out = Vec::new();
    let mut steps = vec![match old {
        Some(old) => Diffing::Diff(path.to_vec(), old, new),
        None => Diffing::Put(path.to_vec(), new),
    }];
    let below = |path: &[Vec<u8>], segment: &[u8]| {
        let mut below = path.to_vec();
        below.push(segment.to_vec());
        below
    };
    while let Some(step) = steps.pop() {
        match step {
            Diffing::Delete(path) => out.push(Edit::Delete { path }),
            Diffing::Put(path, new) => {
                for child in new.children.iter().rev() {
                    steps.push(Diffing::Put(below(&path, &child.segment), child));
                }
                out.push(Edit::Put {
                    path,
                    node: edit_node(new),
                });
            }
            Diffing::Diff(path, old, new) => {
                let in_order = new
                    .children
                    .windows(2)
                    .all(|pair| pair[0].segment < pair[1].segment);
                if edit_node(old) != edit_node(new) || !in_order {
                    steps.push(Diffing::Put(path, new));
                    continue;
                }
                // The children merged by segment, pushed last first so that
                // they come off in key order.
                let mut merged = Vec::new();
                let (mut a, mut b) = (
                    old.children.iter().peekable(),
                    new.children.iter().peekable(),
                );
                loop {
                    let step = match (a.peek(), b.peek()) {
                        (None, None) => break,
                        (Some(o), Some(n)) if o.segment == n.segment => {
                            let step = Diffing::Diff(below(&path, &n.segment), o, n);
                            a.next();
                            b.next();
                            step
                        }
                        (Some(o), Some(n)) if o.segment < n.segment => {
                            let step = Diffing::Delete(below(&path, &o.segment));
                            a.next();
                            step
                        }
                        (Some(o), None) => {
                            let step = Diffing::Delete(below(&path, &o.segment));
                            a.next();
                            step
                        }
                        (_, Some(n)) => {
                            let step = Diffing::Put(below(&path, &n.segment), n);
                            b.next();
                            step
                        }
                    };
                    merged.push(step);
                }
                steps.extend(merged.into_iter().rev());
            }
        }
    }
    out
}

/// A node `ensure` passed through on the way to a put beneath it
/// (`OwnedNode::ensure`, `om_store::tree::Edit::Put`): there, a list, and a
/// leaf's empty value gone.
fn ensured(head: Option<Head<'static>>) -> Head<'static> {
    match head {
        None => Head {
            list: true,
            value: None,
        },
        Some(head) => Head {
            value: match (head.list, head.value) {
                (false, Some(value)) if value.is_empty() => None,
                (_, value) => value,
            },
            list: true,
        },
    }
}

impl StoreBacking {
    /// A backing over the tree `root` names in `beneath`, read as version
    /// `version`, its draft's stamps above entry `since`, with the state
    /// beside the tree `state`, read-only or not as the file is.
    pub(crate) fn over(
        beneath: Arc<Beneath>,
        root: Root,
        since: u64,
        version: Version,
        state: State,
        read_only: bool,
    ) -> Result<StoreBacking, DraftError> {
        let draft = Draft::over(beneath, root, since)?;
        let record = Record::begin(draft.mark());
        Ok(StoreBacking {
            work: Mutex::new(Work {
                draft,
                waiting: Waiting::default(),
                #[cfg(test)]
                plant: None,
                broken: None,
                stats: Stats::default(),
            }),
            state,
            record,
            version,
            read_only,
            beyond: None,
            failed: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn plant(&mut self, plant: Option<Plant>) {
        self.work_mut().plant = plant;
    }

    fn work(&self) -> std::sync::MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work_mut(&mut self) -> &mut Work {
        self.work.get_mut().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the backing did so far.
    pub(crate) fn stats(&self) -> Stats {
        self.work().stats
    }

    /// The first write refused for passing what the store holds, which the
    /// file engine would hold in memory (the module doc's "Bounds").
    #[cfg(debug_assertions)]
    pub(crate) fn beyond(&self) -> Option<&str> {
        self.beyond.as_deref()
    }

    /// The state beside the tree as the change left it.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn state(&self) -> &State {
        &self.state
    }

    /// The edits of the one entry that makes the version the backing began
    /// on into the tree as written, within `bounds` (`Draft::edits`).
    pub(crate) fn net(&mut self, bounds: &Bounds) -> Result<Net, DraftError> {
        let work = self.work_mut();
        if let Err(why) = work.apply_waiting() {
            return Err(DraftError::Tree(tree::Error::Store(StoreError::Failed(
                why,
            ))));
        }
        work.draft.edits(bounds)
    }

    // Reads.

    pub(crate) fn version(&self) -> Version {
        self.version
    }

    /// `read` of the draft at `path`, every waiting write there applied
    /// first.
    fn read<T>(
        &self,
        path: &[&[u8]],
        read: impl FnOnce(&AtVersion<'_>) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        let mut work = self.work();
        work.reach(path)?;
        let view = work.view(self.version)?;
        read(&view)
    }

    /// The node at `path`: above waiting writes alone, answered without
    /// applying them ([`Work::head_above_waiting`]).
    pub(crate) fn head(&self, path: &[&[u8]]) -> Result<Option<Head<'static>>, ReadError> {
        let mut work = self.work();
        if let Some(head) = work.head_above_waiting(path, self.version)? {
            return Ok(head);
        }
        drop(work);
        self.read(path, |view| Ok(view.node(path)?.map(Head::into_owned)))
    }

    /// A read with a limit other than `NO_LIMIT` is not answered as the
    /// file engine answers it (the module doc's "Reads with a limit"):
    /// counted, and a debug build warns of it.
    fn limited(&self, path: &[&[u8]], limit: usize) {
        if limit == NO_LIMIT {
            return;
        }
        self.work().stats.limited_reads += 1;
        #[cfg(not(debug_assertions))]
        let _ = path;
        #[cfg(debug_assertions)]
        log::warn!(
            "a read of {} with a limit of {limit} bytes through the store engine's backing, \
             which may answer it otherwise than the file engine's",
            crate::engine::backing::shown_path(path)
        );
    }

    pub(crate) fn subtree(
        &self,
        path: &[&[u8]],
        limit: usize,
    ) -> Result<Option<OwnedNode>, ReadError> {
        self.limited(path, limit);
        self.read(path, |view| {
            Ok(view.subtree(path, limit)?.map(Cow::into_owned))
        })
    }

    pub(crate) fn children_page<'v>(
        &self,
        path: &[&[u8]],
        from: Bound<&[u8]>,
        direction: Direction,
        max: usize,
        out: &mut Vec<Child<'v>>,
    ) -> Result<bool, ReadError> {
        let mut work = self.work();
        if direction == Direction::Forward {
            if let Some((page, more)) = work.page_above_waiting(path, from, max, self.version)? {
                out.extend(page);
                return Ok(more);
            }
        }
        if !work.children_above_waiting(path, self.version)? {
            work.reach(path)?;
        }
        let view = work.view(self.version)?;
        {
            let mut page = Vec::new();
            let more = view.children_page(path, from, direction, max, &mut page)?;
            out.extend(page.into_iter().map(|child| Child {
                segment: Cow::Owned(child.segment.into_owned()),
                head: child.head.into_owned(),
            }));
            Ok(more)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn subtrees_page<'v>(
        &self,
        path: &[&[u8]],
        from: Bound<&[u8]>,
        direction: Direction,
        max: usize,
        limit: usize,
        out: &mut Vec<Cow<'v, OwnedNode>>,
    ) -> Result<bool, ReadError> {
        self.limited(path, limit);
        self.read(path, |view| {
            let mut page = Vec::new();
            let more = view.subtrees_page(path, from, direction, max, limit, &mut page)?;
            out.extend(page.into_iter().map(|node| Cow::Owned(node.into_owned())));
            Ok(more)
        })
    }

    pub(crate) fn walk_page<'v>(
        &self,
        path: &[&[u8]],
        after: Option<&[Vec<u8>]>,
        max: usize,
        out: &mut Vec<Step<'v>>,
    ) -> Result<Option<Vec<Vec<u8>>>, ReadError> {
        self.read(path, |view| {
            let mut page = Vec::new();
            let resume = view.walk_page(path, after, max, &mut page)?;
            out.extend(page.into_iter().map(|step| Step {
                depth: step.depth,
                segment: Cow::Owned(step.segment.into_owned()),
                head: step.head.into_owned(),
            }));
            Ok(resume)
        })
    }

    /// As the file engine's tree answers it: by the version alone.
    pub(crate) fn changed_since(&self, _path: &[&[u8]], since: Version) -> Result<bool, ReadError> {
        Ok(self.version > since)
    }

    pub(crate) fn count_children(&self, path: &[&[u8]]) -> Result<usize, ReadError> {
        let mut work = self.work();
        if !work.children_above_waiting(path, self.version)? {
            work.reach(path)?;
        }
        work.view(self.version)?.count_children(path)
    }

    // Writes.

    /// One write of the transaction, answered as the file engine's
    /// `Store::write_in` answers it (the module doc).
    pub(crate) fn write(
        &mut self,
        path: &[Vec<u8>],
        node: Option<OwnedNode>,
        how: Writing,
    ) -> Result<Option<Written>, String> {
        let Some(last) = path.last() else {
            return Err("a write at the root".into());
        };
        let started = Instant::now();
        let in_batches = self.work_mut().stats.batch_time;
        let found = self.edits_of(path, last, node, how);
        let work = self.work_mut();
        let in_batches = work.stats.batch_time - in_batches;
        work.stats.write_time += started.elapsed().saturating_sub(in_batches);
        let (edits, put, written) = match found {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(None),
            Err(Refused::Put(reason)) => return Err(reason),
            Err(Refused::Read(error)) => {
                let reason = format!("a read the write needed failed: {error}");
                self.fail(reason.clone());
                return Err(reason);
            }
        };
        if let Err(error) = tree::check_edits(&edits) {
            let reason = format!(
                "{} ({error})",
                describe(&[Unwritable {
                    path: path.to_vec(),
                    reason: "the store engine holds no such node",
                }])
            );
            self.beyond.get_or_insert(reason.clone());
            return Err(reason);
        }
        let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
        // A counted put of the node there is a change with no edit: nothing
        // waits for it, and no read is held up by it.
        if !edits.is_empty() {
            work.waiting.add(path, put, edits);
        }
        if work.waiting.edits.len() >= WAITING_EDITS || work.waiting.bytes >= WAITING_BYTES {
            // A batch that fails leaves the draft broken, which refuses the
            // change ([`Self::failed`]).
            work.apply_waiting()?;
        }
        self.record.wrote = true;
        if !how.upkeep {
            self.forget_verified(path);
        }
        if written.feeds {
            self.state.generation += 1;
            self.forget_marks();
        }
        Ok(Some(written))
    }

    /// The edits of a write at `path` (named `last`) of `node`, whether it
    /// is a put, and what it changed; `None` when it changes nothing.
    fn edits_of(
        &mut self,
        path: &[Vec<u8>],
        last: &[u8],
        node: Option<OwnedNode>,
        how: Writing,
    ) -> Result<Option<(Vec<Edit>, bool, Written)>, Refused> {
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        let mut feeds = feeds_derived(path);
        let mut from = path.len();
        let version = self.version;
        let work = self.work_mut();
        work.reach(&segments)?;
        match node {
            Some(node) => {
                let placed = OwnedNode {
                    segment: last.to_vec(),
                    ..node
                };
                let parents = &segments[..segments.len() - 1];
                if !how.unchecked {
                    // What the file can hold beneath the parents, asked of
                    // the tree as written: every ancestor current.
                    if work.waiting.touches(&path[..1]) {
                        work.stats.forced_by_reads += 1;
                        work.apply_waiting()
                            .map_err(|why| Refused::Read(unreadable(&segments, why)))?;
                    }
                    let view = work.view(version)?;
                    if let Some(reason) = put_refusal(&view, parents, &placed)? {
                        return Err(Refused::Put(reason));
                    }
                }
                let ancestor = changed_ancestor(work, version, path)?;
                let old = match ancestor {
                    // A parent is missing or not a list: nothing is there.
                    Some(_) => None,
                    None => work
                        .view(version)?
                        .subtree(&segments, NO_LIMIT)?
                        .map(Cow::into_owned),
                };
                if ancestor.is_none() && !how.counted && old.as_ref() == Some(&placed) {
                    return Ok(None);
                }
                if let Some(depth) = ancestor {
                    if !how.upkeep {
                        feeds |= feeds_derived(&path[..depth]);
                    }
                    from = depth;
                }
                #[cfg(test)]
                let old = if work.plant == Some(Plant::PutsWhole) {
                    None
                } else {
                    old
                };
                let edits = diff(path, old.as_ref(), &placed);
                Ok(Some((edits, true, Written { feeds, from })))
            }
            None => {
                if work.view(version)?.node(&segments)?.is_none() {
                    return Ok(None);
                }
                let edits = vec![Edit::Delete {
                    path: path.to_vec(),
                }];
                Ok(Some((edits, false, Written { feeds, from })))
            }
        }
    }

    // The change's own record.

    pub(crate) fn refuse(&mut self, reason: String) {
        self.record.refused.get_or_insert(reason);
    }

    pub(crate) fn is_refused(&self) -> bool {
        self.record.refused.is_some() || self.read_failed()
    }

    /// A read beneath the draft failed for the change ([`Self::failed`]).
    fn fail(&mut self, why: String) {
        self.failed.get_or_insert(why);
    }

    /// Whether a read beneath the draft failed for the change: one the
    /// backing made for itself, or a batch or take-back that broke the
    /// draft ([`Self::failed`]).
    pub(crate) fn read_failed(&self) -> bool {
        self.failed.is_some() || self.work().broken.is_some()
    }

    pub(crate) fn wrote_tree(&self) -> bool {
        self.record.wrote
    }

    /// As `Journal::changed`.
    #[cfg(debug_assertions)]
    pub(crate) fn changed(&self) -> bool {
        self.record.wrote || self.record.bases.is_some() || self.is_refused() || self.record.counted
    }

    /// The derived state before the level's first change of it.
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub(crate) fn kept_schema(&self) -> Option<&Arc<Derived>> {
        self.record.schema.as_ref()
    }

    /// As `Journal::kept_beside_tree`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn kept_beside_tree(&self) -> bool {
        self.record.schema.is_some() || self.record.bases.is_some() || self.record.counted
    }

    pub(crate) fn count_as_changed(&mut self) {
        self.record.counted = true;
    }

    // The state beside the tree.

    pub(crate) fn derived(&self) -> &Arc<Derived> {
        &self.state.derived
    }

    fn keep_schema(&mut self) {
        self.record
            .schema
            .get_or_insert_with(|| self.state.derived.clone());
    }

    /// As `Store::schema_changed_in` then `Store::follow_accounts`.
    pub(crate) fn settle_schema(&mut self) {
        self.keep_schema();
        self.reread_catalog();
        self.follow_accounts();
    }

    /// The catalog read again from the tree as written, as
    /// `Store::reread_catalog` reads it; the one before kept when it does
    /// not decode.
    fn reread_catalog(&mut self) {
        let version = self.version;
        let current = self.state.derived.clone();
        let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
        // `Err((unreadable, why))`: a page of the draft that does not read
        // (the change's failed read: what it reads is not the tree), or a
        // catalog that does not decode or is past a limit (the schema last
        // read is kept, as the file engine keeps it).
        let read = work
            .apply_waiting()
            .map_err(|why| (true, why))
            .and_then(|()| work.view(version).map_err(|e| (true, e.to_string())))
            .and_then(|view| {
                derived::read_catalog(&view)
                    .map_err(|e| (matches!(e, om_hbam::Error::Io(_)), e.to_string()))
                    .and_then(|catalog| {
                        current
                            .with_catalog(&view, catalog)
                            .map_err(|e| (matches!(e, ReadError::Unreadable { .. }), e.to_string()))
                    })
            });
        match read {
            Ok(derived) => self.state.derived = Arc::new(derived),
            Err((true, why)) => self.fail(format!("a read the derived state needed failed: {why}")),
            // The reason is not logged: it can name a path in full, and a
            // path can hold what a record holds (`backing::shown_path`).
            Err((false, _)) => debug!(
                "the store backing kept the schema it last read: its catalog does not decode or \
                 is past a limit"
            ),
        }
    }

    /// The accounts decoded again when what the derived state reads
    /// changed since they were, as `Store::follow_accounts` decodes them,
    /// the derived state before kept to take back.
    pub(crate) fn follow_accounts(&mut self) {
        if self.state.accounts_at == self.state.generation {
            return;
        }
        let version = self.version;
        let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
        let accounts = match work
            .apply_waiting()
            .map_err(|why| unreadable(&[], why))
            .and_then(|()| work.view(version))
        {
            Ok(view) => derived::read_accounts(&view),
            Err(error) => Err(error),
        };
        // A page of the draft that does not read is no answer about the
        // accounts: it is the change's failed read, and the accounts stay to
        // be read again. Accounts past their limit are the file engine's
        // answer too.
        if let Err(error @ ReadError::Unreadable { .. }) = &accounts {
            self.fail(format!("a read of the accounts failed: {error}"));
            return;
        }
        self.keep_schema();
        self.state.derived = Arc::new(self.state.derived.with_accounts(version, accounts));
        self.state.accounts_at = self.state.generation;
    }

    /// As `Store::forget_verified`, by the same rule ([`verified_at`]).
    fn forget_verified(&mut self, path: &[Vec<u8>]) {
        let affected = match verified_at(path) {
            VerifiedAt::All => {
                self.forget_marks();
                return;
            }
            VerifiedAt::None => return,
            VerifiedAt::Table(affected) => affected,
        };
        let derived = &self.state.derived;
        if derived.marks().is_empty() && derived.counts().is_empty() {
            return;
        }
        let affected = |id: &IndexId| affected.affects(id);
        if !derived.marks().keys().any(affected) && !derived.counts().keys().any(affected) {
            return;
        }
        let mut marks = derived.marks().clone();
        marks.retain(|id, _| !affected(id));
        let mut counts = derived.counts().clone();
        counts.retain(|id, _| !affected(id));
        #[cfg(test)]
        match self
            .work
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .plant
        {
            Some(Plant::MarksKept) => marks = derived.marks().clone(),
            Some(Plant::CountsKept) => counts = derived.counts().clone(),
            _ => {}
        }
        self.keep_schema();
        self.state.derived = Arc::new(self.state.derived.with_marks(marks).with_counts(counts));
    }

    fn forget_marks(&mut self) {
        let derived = &self.state.derived;
        if derived.marks().is_empty() && derived.counts().is_empty() {
            return;
        }
        self.keep_schema();
        self.state.derived = Arc::new(
            self.state
                .derived
                .with_marks(Marks::new())
                .with_counts(Counts::new()),
        );
    }

    /// As `Store::forget_every_mark`.
    pub(crate) fn forget_every_mark(&mut self) {
        self.state.generation += 1;
        self.forget_marks();
    }

    /// As `Store::keep_mark`.
    pub(crate) fn keep_mark(&mut self, id: IndexId, agrees: bool) {
        if self.state.derived.marks().get(&id) == Some(&agrees) {
            return;
        }
        let mut marks = self.state.derived.marks().clone();
        marks.insert(id, agrees);
        self.keep_schema();
        self.state.derived = Arc::new(self.state.derived.with_marks(marks));
    }

    /// As `Store::keep_counts`.
    pub(crate) fn keep_counts(&mut self, id: IndexId, counts: (u64, u64)) {
        if self.state.derived.counts().get(&id) == Some(&counts) {
            return;
        }
        let mut kept = self.state.derived.counts().clone();
        kept.insert(id, counts);
        self.keep_schema();
        self.state.derived = Arc::new(self.state.derived.with_counts(kept));
    }

    pub(crate) fn bases(&self) -> &Arc<Bases> {
        &self.state.bases
    }

    /// As `Store::set_basis_in`.
    pub(crate) fn set_basis(&mut self, table: &[u8], basis: Option<TableBasis>) -> bool {
        if self.state.bases.get(table) == basis.as_ref() {
            return false;
        }
        self.record
            .bases
            .get_or_insert_with(|| self.state.bases.clone());
        let bases = Arc::make_mut(&mut self.state.bases);
        match basis {
            Some(basis) => bases.insert(table.to_vec(), basis),
            None => bases.remove(table),
        };
        true
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only
    }

    // Savepoints and unwinding.

    /// A savepoint begins: the tree as written is marked, with the state
    /// beside it, and a record of its own begins.
    pub(crate) fn begin_savepoint(&mut self) -> StoreSavepoint {
        // A batch that fails leaves the draft broken: every later read
        // fails, and the change is refused ([`Self::failed`]).
        let _ = self.work_mut().apply_waiting();
        let mark = self.work_mut().draft.mark();
        StoreSavepoint {
            outer: std::mem::replace(&mut self.record, Record::begin(mark)),
        }
    }

    /// The savepoint `begun` ends: kept, its record goes into the one
    /// around it, as `Journal::absorb`; taken back (or unwound), the tree
    /// and the state beside it are put back as they were at it, as
    /// `Store::roll_back` puts them back.
    pub(crate) fn end_savepoint(&mut self, begun: StoreSavepoint, keep: bool) {
        let inner = std::mem::replace(&mut self.record, begun.outer);
        if keep {
            self.record.wrote |= inner.wrote;
            if self.record.schema.is_none() {
                self.record.schema = inner.schema;
            }
            if self.record.bases.is_none() {
                self.record.bases = inner.bases;
            }
            if let Some(reason) = inner.refused {
                self.record.refused.get_or_insert(reason);
            }
            self.record.counted |= inner.counted;
        } else {
            self.take_back(inner);
        }
    }

    /// Put back what `record`'s level changed: the tree at its mark, the
    /// derived state and the bases where it changed them, the accounts
    /// counted as decoded (`Store::roll_back`).
    fn take_back(&mut self, record: Record) {
        let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        if work.plant == Some(Plant::KeepsTakenBack) {
            return;
        }
        work.waiting.take();
        // A take-back that fails leaves the draft broken, which refuses the
        // change ([`Self::failed`]).
        if let Err(error) = work.draft.restore(&record.mark) {
            work.broken = Some(format!("a savepoint could not be taken back: {error}"));
        }
        if let Some(derived) = record.schema {
            self.state.derived = derived;
        }
        if let Some(bases) = record.bases {
            self.state.bases = bases;
        }
        self.state.generation += 1;
        self.state.accounts_at = self.state.generation;
    }

    /// The change was left by a panic: its level is taken back, and a
    /// record begins again from the tree as it was put back.
    pub(crate) fn unwind(&mut self) {
        let mark = self.record.mark.clone();
        let taken = std::mem::replace(&mut self.record, Record::begin(mark));
        self.take_back(taken);
    }

    // The loan.

    /// Lend the subtree at `path`: a frozen version of the tree as written,
    /// read at `path`; `None` when nothing is there.
    pub(crate) fn lend(&mut self, path: &[&[u8]]) -> Result<Option<StoreLoan>, ReadError> {
        let version = self.version;
        let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
        // A batch that fails leaves the draft broken, which refuses the
        // change ([`Self::failed`]).
        work.apply_waiting().map_err(|why| unreadable(path, why))?;
        // Whether the node is there decides whether there is a loan at all:
        // a read of it that fails is the loan's failure, answered before any
        // work runs, never taken for "there" or "not there" (a fault that
        // clears would then lend a node that is not there).
        let there = work.view(version)?.node(path)?.is_some();
        Ok(there.then(|| (work.draft.frozen(), owned_path(path))))
    }
}

/// A loan of the store backing: the tree as written, frozen, and the path
/// lent.
pub(crate) type StoreLoan = (Frozen<Beneath>, Vec<Vec<u8>>);

/// Put the tree under `root` (each node under it, in key order, as the
/// store engine's edits hold it, [`edit_node`]) into a new tree `name` of
/// `store`, in units of at most `batch` nodes, as entries 1, 2 and on: the
/// tree's root and its last entry. A shadow's twin is made so
/// (`engine::shadow`), and a measurement's page store.
pub(crate) fn put_tree<S: PageStore + ?Sized>(
    store: &S,
    name: &TreeName,
    root: &OwnedNode,
    batch: usize,
) -> Result<(Root, u64), tree::Error> {
    let mut stack: Vec<(Vec<Vec<u8>>, &OwnedNode)> = root
        .children
        .iter()
        .rev()
        .map(|child| (vec![child.segment.clone()], child))
        .collect();
    let (mut made, mut entry, mut edits) = (None, 0, Vec::new());
    loop {
        let next = stack.pop();
        if let Some((path, node)) = &next {
            for child in node.children.iter().rev() {
                let mut below = path.clone();
                below.push(child.segment.clone());
                stack.push((below, child));
            }
            edits.push(Edit::Put {
                path: path.clone(),
                node: edit_node(node),
            });
        }
        let last = next.is_none();
        if edits.len() >= batch.max(1) || (last && (made.is_none() || !edits.is_empty())) {
            entry += 1;
            made = Some(apply_unit(store, name, made, entry, &edits)?);
            edits.clear();
        }
        if last {
            break;
        }
    }
    let root = made.ok_or(tree::Error::Store(StoreError::Failed("no root".into())))?;
    Ok((root, entry))
}

/// Why a write found no edits: a put the file cannot hold, or a read it
/// needed failed.
enum Refused {
    Put(String),
    Read(ReadError),
}

impl From<ReadError> for Refused {
    fn from(error: ReadError) -> Self {
        Refused::Read(error)
    }
}

/// The length of the shortest proper prefix of `path` whose node a put at
/// `path` creates or turns into a list, as `Store::changed_ancestor` finds
/// it, from the tree as written: an ancestor with a waiting put beneath it
/// is there as a list (the module doc), any other is read from the draft.
/// No waiting write is at or above `path` (the caller applied them).
fn changed_ancestor(
    work: &mut Work,
    version: Version,
    path: &[Vec<u8>],
) -> Result<Option<usize>, ReadError> {
    for depth in 1..path.len() {
        let prefix = &path[..depth];
        if work.waiting.put_beneath(prefix) {
            continue;
        }
        let segments: Vec<&[u8]> = prefix.iter().map(Vec::as_slice).collect();
        match work.view(version)?.node(&segments)? {
            Some(head) if head.list => {}
            _ => return Ok(Some(depth)),
        }
    }
    Ok(None)
}

/// Why putting `placed` beneath `parents` would change a value it does not
/// name or leave what the file cannot hold, in the tree `view` reads, as
/// the file engine's `Store::put_refusal` asks it (`put_refusals`): an
/// existing parent that holds a value ([`holds_value`]), then what
/// `unwritable` reports of the node beneath its parents.
fn put_refusal(
    view: &dyn View,
    parents: &[&[u8]],
    placed: &OwnedNode,
) -> Result<Option<String>, ReadError> {
    for depth in 1..=parents.len() {
        let at = &parents[..depth];
        let Some(head) = view.node(at)? else {
            break;
        };
        let holds = match &head.value {
            Some(value) => !value.is_empty(),
            // A value held in pieces beneath it (child `0` a header, then
            // the pieces): read whole only when its first child is `0`.
            None if head.list => {
                let mut first = Vec::new();
                view.children_page(at, Bound::Unbounded, Direction::Forward, 1, &mut first)?;
                match first.first() {
                    Some(child) if child.segment.as_ref() == [0] => view
                        .subtree(at, NO_LIMIT)?
                        .is_some_and(|node| holds_value(&node)),
                    _ => false,
                }
            }
            None => false,
        };
        if holds {
            let path: Vec<Vec<u8>> = at.iter().map(|s| s.to_vec()).collect();
            return Ok(Some(describe_value(&path)));
        }
    }
    let refused = unwritable(parents, placed, 3);
    Ok((!refused.is_empty()).then(|| describe(&refused)))
}

#[cfg(test)]
mod tests;
