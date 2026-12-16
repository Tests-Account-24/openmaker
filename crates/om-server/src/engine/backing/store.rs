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
//! **Bounds.** A value over 65,535 bytes, more than a node of the store
//! holds, is held as the file writer saves it, a list of its length and its
//! pieces of 1,000 bytes ([`split_long`]), which the writer writes as it
//! writes the whole value: the file engine holds it whole until it loads
//! its save again (docs/server-storage.md 5, "A value over 65,535 bytes",
//! [#764](https://github.com/OpenMaker-Dev/openmaker/issues/764)), and
//! the change's reads answer as it holds it ([`AsFileEngine`]). A write
//! whose edits still pass what the store holds
//! (`om_store::tree::check_edits`: 64 segments, 65,535 bytes of path) is
//! refused, with nothing applied, and recorded ([`StoreBacking::beyond`]),
//! with what the file writer says of the node. A read that fails beneath
//! the draft (a page that does not read or check) fails the read, and met
//! by a write it refuses the write. One the backing made for itself (a
//! write's own read, the derived state's or the accounts' read again), or a
//! batch or a take-back that leaves the draft broken, is the change's, not
//! a savepoint's: no savepoint taken back or unwound forgets it, and the
//! change is refused from then on and never stored
//! ([`StoreBacking::failed`]). A refusal of what the file cannot hold stays
//! with its savepoint, as in the file engine's journal.
//!
//! **The refusal before logging** ([`StoreBacking::refusal`]): before a
//! change would be logged, the backing says whether the file engine's save
//! of it would fail on content, and with what error: a write the change
//! refused, then the first node of the change the file writer's walk
//! refuses (each node put, a value held in pieces checked whole; where a
//! list was given out of key order, the file engine's tree there, kept by
//! its own writes and take-backs, walked by the writer, [`Given`]; what the
//! store could not hold), then a new path's entry in an export's index past
//! 1,019 bytes, which the file engine's save refuses only when its whole
//! index passes 16 levels, a stated difference. What the change holds
//! otherwise than the file engine is kept by each savepoint level
//! ([`Held`]), so that a level taken back puts it back.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use log::debug;
use om_hbam::writer::{
    unwritable, unwritable_key, unwritable_key_len, written_entry_cost, Unwritable,
    MAX_INDEX_ENTRY, MAX_INLINE_VALUE,
};
use om_hbam::{serial, OwnedNode};
use om_store::draft::{Bounds, Draft, DraftError, DraftPages, Frozen, Mark, Net};
use om_store::page::{
    EntryPages, Fault, Hash, Page, PageNo, PageStore, Release, Root, StoreError, TreeName,
    MAX_VALUE,
};
use om_store::tree::{self, Edit, Node};

use super::super::paged::{apply_unit, PagedView};
use super::super::transaction::WriteError;
use super::super::view::{
    owned_path, Child, Direction, Head, ReadError, Step, Version, View, NO_LIMIT,
};
use crate::derived::{self, Counts, Derived, Marks};
use crate::recalc::TableBasis;
use crate::store::{
    describe, describe_value, feeds_derived, verified_at, Bases, IndexId, SaveError, VerifiedAt,
    Writing, Written,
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

    /// The pages of the store engine's store, read through its view
    /// `view`, which keeps its version's pages from reuse.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn view(view: om_store::store::View) -> Beneath {
        Beneath(Arc::new(ViewPages(view)))
    }
}

/// The pages of a store's view ([`Beneath::view`]).
struct ViewPages(om_store::store::View);

impl ReadPages for ViewPages {
    fn read_page(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault> {
        self.0.read_page(number, hash)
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
    /// What the change held otherwise than the file engine where the level
    /// began ([`Held`]), which taking the level back puts back.
    held: Held,
}

impl Record {
    fn begin(mark: Mark<Beneath>, held: Held) -> Record {
        Record {
            mark,
            wrote: false,
            refused: None,
            counted: false,
            schema: None,
            bases: None,
            held,
        }
    }
}

/// What the change holds otherwise than the file engine holds it, for the
/// refusal before logging ([`StoreBacking::refusal`]; the module doc's
/// "The refusal before logging"). Kept by each savepoint level as the
/// record is. A later write settles what is held at and beneath its path,
/// whose node in the file engine's tree is then the write's
/// ([`StoreBacking::write`]):
///
/// - a write at the path or above it, whether or not it changes the store
///   (the same list given in order after out of order changes nothing
///   there, nor does a removal of a node the store could not hold):
///   forgotten, and what the write's own node holds otherwise held;
/// - a removal at the path or above it: forgotten;
/// - a write at, above or beneath a list given out of order, a write that
///   gives one, and a savepoint taken back: made in the file engine's tree
///   there as the file engine makes it, its own way ([`Given`]);
/// - a write beneath a value held in pieces: a removal changes nothing on
///   either engine, and a put in the upkeep holds the writer's verdict on
///   the value's node, which the file engine makes a list holding it, its
///   key checked first;
/// - a write past the store's bounds: forgotten at and beneath it; the
///   ancestors the store can hold made as the file engine's put makes them
///   (lists, a value among them a list holding it), and the writer's
///   verdict held at the first of the path's prefixes the store cannot
///   hold, where the part past its bounds begins: a removal of the node
///   alone leaves the rest of that part and keeps it, and a removal at or
///   above that prefix forgets it;
/// - a checked put refused, or a write whose read failed: nothing changes
///   on either engine, nor here (beneath a list given out of order the
///   file engine's own check decides);
/// - a savepoint taken back: what its level held before it, and the file
///   engine's tree where a list was given out of order rolled back.
#[derive(Clone, Debug, Default)]
struct Held {
    /// The file engine's tree where an operation gave a list whole with
    /// children out of key order or a key repeated: the file engine holds
    /// it so, and its writer refuses it; the store holds it in key order.
    given: Given,
    /// Values over [`MAX_VALUE`] bytes, held as the writer saves them
    /// ([`split_long`]): their lengths. The file engine holds each whole.
    split: BTreeMap<Vec<Vec<u8>>, usize>,
    /// What the file engine's writer says of a node the store holds
    /// otherwise: a write past the store's bounds, not applied, and the
    /// parent of a write in the upkeep beneath a value held in pieces,
    /// which the file engine makes a list holding a value. Its refusal, or
    /// `None` where the writer would write it.
    /// Keyed by where the file engine's change begins, with the path where
    /// its writer meets the refusal, for the order of the walk.
    unheld: BTreeMap<Vec<Vec<u8>>, Verdict>,
}

/// The file writer's verdict on what the store does not hold, and the path
/// where its walk meets it: `None` where it would write it.
type Verdict = (Vec<Vec<u8>>, Option<String>);

impl Held {
    /// Forget what is held at or beneath `path`, which a write replaces
    /// ([`Given`] follows the file engine's writes itself).
    fn forget(&mut self, path: &[Vec<u8>]) {
        self.split.retain(|at, _| !at.starts_with(path));
        self.unheld.retain(|at, _| !at.starts_with(path));
    }
}

/// A node the file engine's journal keeps: a path, and the node there
/// before its first change in a level, `None` for none
/// (`store::Journal::undo`).
type Kept = (Vec<Vec<u8>>, Option<OwnedNode>);

/// The file engine's tree where a change gave a list out of key order or
/// with a key repeated ([`Held::given`]). The file engine finds a child in
/// such a list by a binary search of the order given (`OwnedNode::child`,
/// `put`, `remove`), which can find another node than the store's search
/// of key order, or none: a write beneath it can change another node, a
/// put's check (`om_hbam::writer::put_refusals`) can take a put the store
/// refuses, and a savepoint taken back puts each node back by the same
/// search (`Store::roll_back`), elsewhere than it was or with the list in
/// key order again. So every write at, above or beneath such a path is
/// made here as the file engine makes it (`Store::write_in`,
/// `store::Journal::replace` and `take`), kept in this level's journal as
/// its journal keeps it, and a level taken back is rolled back here as the
/// file engine rolls it back. The store is given what the file engine
/// holds there whenever that is in key order
/// ([`StoreBacking::settle_given`]); until then the refusal is its
/// writer's walk of it ([`StoreBacking::refusal`]).
#[derive(Clone, Debug, Default)]
struct Given {
    /// The file engine's nodes at the paths in `at`, beneath lists for
    /// their ancestors (and what writes above them put besides).
    root: OwnedNode,
    /// The paths where a write gave such a list, the outermost: kept for
    /// the change, and as they were when a level is taken back.
    at: BTreeSet<Vec<Vec<u8>>>,
    /// This level's journal of `root`, in the order kept.
    undo: Vec<Kept>,
    /// The paths kept in `undo`.
    saved: BTreeSet<Vec<Vec<u8>>>,
}

impl Given {
    /// Whether a write at `path` is at, above or beneath a path in `at`.
    fn touches(&self, path: &[Vec<u8>]) -> bool {
        self.at
            .iter()
            .any(|at| at.starts_with(path) || path.starts_with(at))
    }

    /// The path in `at` above `path`.
    fn above(&self, path: &[Vec<u8>]) -> Option<&Vec<Vec<u8>>> {
        self.at
            .iter()
            .find(|at| path.len() > at.len() && path.starts_with(at))
    }

    /// The file engine's node at `path`.
    fn node(&self, path: &[Vec<u8>]) -> Option<&OwnedNode> {
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        self.root.at(&segments)
    }

    /// Make the write of `node` at `path` (named by the path's last
    /// segment), or with `None` the removal there, as the file engine
    /// makes it and keeps it in its journal (`Store::write_in`): a node
    /// put where it is beneath lists, or a removal of nothing, is no
    /// change; a node that is there beneath lists is swapped where it
    /// stands; otherwise the parents the put makes are kept, and the node
    /// is taken out and put back by the search.
    fn write(&mut self, path: &[Vec<u8>], node: Option<OwnedNode>) {
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        let Some(mut node) = node else {
            if self.root.at(&segments).is_some() {
                let old = self.root.remove(&segments);
                self.keep(path, old);
            }
            return;
        };
        if let Some(slot) = in_place(&mut self.root, &segments) {
            if *slot == node {
                return;
            }
            node.segment = std::mem::take(&mut slot.segment);
            let old = std::mem::replace(slot, node);
            self.keep(path, Some(old));
            return;
        }
        self.keep_parents(path);
        let old = self.root.remove(&segments);
        self.root.put(&segments, node);
        self.keep(path, old);
    }

    /// Keep the node at `path` before its first change in this level
    /// (`store::Journal::keep_node`, `take`).
    fn keep(&mut self, path: &[Vec<u8>], old: Option<OwnedNode>) {
        if self.saved.insert(path.to_vec()) {
            self.undo.push((path.to_vec(), old));
        }
    }

    /// Keep the first parent of `path` a put makes or turns into a list
    /// (`store::Journal::save_parents`).
    fn keep_parents(&mut self, path: &[Vec<u8>]) {
        let Some((_, parents)) = path.split_last() else {
            return;
        };
        let mut node = &self.root;
        for depth in 1..=parents.len() {
            match node.child(&parents[depth - 1]) {
                Some(child) if child.push => node = child,
                _ => {
                    let at = parents[..depth].to_vec();
                    if !self.saved.contains(&at) {
                        let old = self.node(&at).cloned();
                        self.keep(&at, old);
                    }
                    return;
                }
            }
        }
    }

    /// `path`, where a write gave a list out of order, made here first.
    fn track(&mut self, path: &[Vec<u8>]) {
        if self.above(path).is_some() {
            return;
        }
        self.at.retain(|at| !at.starts_with(path));
        self.at.insert(path.to_vec());
    }

    /// Take back a level's journal, newest first, as `Store::roll_back`
    /// puts each node back.
    fn roll_back(&mut self, undo: Vec<Kept>) {
        for (path, old) in undo.into_iter().rev() {
            let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
            match old {
                Some(node) => self.root.put(&segments, node),
                None => {
                    self.root.remove(&segments);
                }
            }
        }
    }
}

/// The node at `path` of `root` when every parent is a list, to swap where
/// it stands, as `store::in_place` finds it.
fn in_place<'r>(root: &'r mut OwnedNode, path: &[&[u8]]) -> Option<&'r mut OwnedNode> {
    let (last, parents) = path.split_last()?;
    let mut node = root;
    if parents.is_empty() && !node.push {
        return None;
    }
    for segment in parents {
        node = node.child_mut(segment).filter(|child| child.push)?;
    }
    node.child_mut(last)
}

/// Why a change is not stored: what the file engine's save fails on
/// ([`StoreBacking::refusal`]).
#[derive(Debug)]
pub(crate) struct Unstorable {
    /// The error the file engine's save gives for it (`InvalidData`), whose
    /// text the reply carries.
    pub(crate) error: SaveError,
    /// Set for a refusal the file engine's save may not make, a stated
    /// difference: why.
    pub(crate) stated: Option<&'static str>,
}

impl Unstorable {
    fn content(message: String) -> Unstorable {
        Unstorable {
            error: content_failure(message),
            stated: None,
        }
    }
}

/// The error of a save that failed on content, as the file engine's gives
/// it: `rebuild`'s error, or a write of the commit that was refused
/// (`Store::write_new_copy`, `Store::save_journal`).
fn content_failure(message: String) -> SaveError {
    SaveError::NotWritten(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message,
    ))
}

/// Why the store engine refuses a path whose entry in an export's index
/// could pass [`MAX_INDEX_ENTRY`], which the file engine's save refuses only
/// when its whole index passes 16 levels: a stated difference.
pub(crate) const INDEX_BOUND: &str =
    "a path whose entry in an export's index could cost more than 1,019 bytes";

/// Why the store engine refuses a write it cannot hold that the file
/// engine's writer would write: a stated difference, which no operation is
/// known to make.
pub(crate) const UNHELD: &str = "a node past the store's bounds that the file writer writes";

/// `node`, placed at `path`, with every value over [`MAX_VALUE`] bytes
/// held as the file writer saves it: a list of its length (key `00`, four
/// bytes big-endian) and its pieces of [`MAX_INLINE_VALUE`] bytes keyed 1,
/// 2, ... (the module doc's "Bounds"); each path split, with the value's
/// length, onto `split`. A value past 4 GiB, which the writer refuses, is
/// left whole.
///
/// Under a key a list repeats the store holds the node given last: the
/// puts are made in the order given ([`diff`]), and a put replaces the node
/// there with everything beneath it. So a value at or beneath a node given
/// earlier under such a key is put in pieces, as every put of it must be,
/// but is not on `split`: the store holds no pieces of it once the change
/// is made, and a path noted there would be read as a value to join where
/// the store holds the later node (review of #1838, round 4).
fn split_long(
    path: &mut Vec<Vec<u8>>,
    node: &mut OwnedNode,
    split: &mut Vec<(Vec<Vec<u8>>, usize)>,
) {
    let long = !node.push
        && node.children.is_empty()
        && node
            .value
            .as_ref()
            .is_some_and(|value| value.len() > MAX_VALUE);
    if long {
        let value = node.value.take().unwrap_or_default();
        let Ok(length) = u32::try_from(value.len()) else {
            node.value = Some(value);
            return;
        };
        let mut pieces = vec![OwnedNode::leaf(vec![0], length.to_be_bytes().to_vec())];
        for (i, piece) in value.chunks(MAX_INLINE_VALUE).enumerate() {
            pieces.push(OwnedNode::leaf(
                serial::encode(i as u64 + 1),
                piece.to_vec(),
            ));
        }
        node.push = true;
        node.children = pieces;
        split.push((path.clone(), value.len()));
        return;
    }
    // The children a later one replaces: only a list out of key order can
    // repeat a key, and none in order pays for the search.
    let in_order = node
        .children
        .windows(2)
        .all(|pair| pair[0].segment < pair[1].segment);
    let replaced: Vec<bool> = match in_order {
        true => Vec::new(),
        false => {
            let mut later = BTreeSet::new();
            let mut replaced: Vec<bool> = node
                .children
                .iter()
                .rev()
                .map(|child| !later.insert(child.segment.as_slice()))
                .collect();
            replaced.reverse();
            replaced
        }
    };
    for (i, child) in node.children.iter_mut().enumerate() {
        path.push(child.segment.clone());
        match replaced.get(i) {
            Some(true) => split_long(path, child, &mut Vec::new()),
            _ => split_long(path, child, split),
        }
        path.pop();
    }
}

/// Whether `node` or a list beneath it has its children out of key order,
/// or a key twice: what the file writer refuses
/// ([#1244](https://github.com/OpenMaker-Dev/openmaker/issues/1244)).
fn unordered(node: &OwnedNode) -> bool {
    node.children
        .windows(2)
        .any(|pair| pair[0].segment >= pair[1].segment)
        || node.children.iter().any(unordered)
}

/// What the file writer's walk meets first in `node`, placed at `path` with
/// its ancestors as lists: its error's text, `None` when it writes it. The
/// writer itself, over the node alone, as the file engine's save would
/// write it among the file's other nodes, none of which fails.
fn writer_verdict(path: &[Vec<u8>], node: &OwnedNode) -> Option<String> {
    let mut at = node.clone();
    at.segment = path.last()?.clone();
    for segment in path[..path.len() - 1].iter().rev() {
        at = OwnedNode::list(segment.clone(), vec![at]);
    }
    let root = OwnedNode::list(Vec::new(), vec![at]);
    let mut page_zero = vec![0u8; 4096];
    page_zero[0x0f..0x14].copy_from_slice(om_hbam::container::MAGIC);
    page_zero[0x14..0x18].copy_from_slice(&4096u32.to_be_bytes());
    om_hbam::writer::rebuild(&root, &page_zero)
        .err()
        .map(|error| error.to_string())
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
    /// The refusal before logging refuses nothing.
    RefusesNothing,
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

/// The store's draft read as the file engine's tree holds it, where the
/// store holds a value over [`MAX_VALUE`] bytes in the writer's pieces
/// ([`Held::split`]): such a value is a leaf holding the whole value, its
/// pieces joined, and nothing is beneath it. What a reader asks of a node
/// (whether it is a leaf or a list, its value and that value's length, its
/// children) is then what the file engine's tree answers: a value in pieces
/// whose piece is itself over [`MAX_VALUE`] bytes is a value in pieces to
/// `derived::value_on_path` on both (review of #1838, round 3). Every
/// reader that answers as the file engine reads through it: the
/// transaction's reads, a checked put's check, the file engine's put check
/// where a list was given out of order, the catalog and the accounts read
/// again, a loan ([`made_whole`]). The backing's own edits read the draft
/// as the store holds it.
pub(crate) struct AsFileEngine<'a, V: ?Sized> {
    inner: &'a V,
    split: &'a BTreeMap<Vec<Vec<u8>>, usize>,
}

/// Whether `at` is `path` or above it.
fn at_or_above(at: &[Vec<u8>], path: &[&[u8]]) -> bool {
    at.len() <= path.len() && at.iter().zip(path).all(|(a, p)| a.as_slice() == *p)
}

/// Whether `at` is beneath `path`.
fn beneath(at: &[Vec<u8>], path: &[&[u8]]) -> bool {
    at.len() > path.len() && at.iter().zip(path).all(|(a, p)| a.as_slice() == *p)
}

/// `node`, the store's subtree at `path`, as the file engine holds it: each
/// value at or beneath `path` the store holds in pieces (`split`) a leaf of
/// the value its pieces join ([`AsFileEngine`]).
pub(crate) fn made_whole<'k>(
    path: &[&[u8]],
    mut node: OwnedNode,
    split: impl IntoIterator<Item = &'k Vec<Vec<u8>>>,
) -> Result<OwnedNode, ReadError> {
    for at in split {
        if !(at_or_above(at, path) && at.len() == path.len()) && !beneath(at, path) {
            continue;
        }
        let rest: Vec<&[u8]> = at[path.len()..].iter().map(Vec::as_slice).collect();
        let slot = match rest.is_empty() {
            true => Some(&mut node),
            false => node.at_mut(&rest),
        };
        let Some(slot) = slot else {
            continue;
        };
        let segments: Vec<&[u8]> = at.iter().map(Vec::as_slice).collect();
        let value = slot
            .assembled()
            .map(Cow::into_owned)
            .ok_or_else(|| unreadable(&segments, "a value held in pieces does not join"))?;
        let segment = std::mem::take(&mut slot.segment);
        *slot = OwnedNode::leaf(segment, value);
    }
    Ok(node)
}

impl<'a, V: View + ?Sized> AsFileEngine<'a, V> {
    pub(crate) fn new(inner: &'a V, split: &'a BTreeMap<Vec<Vec<u8>>, usize>) -> Self {
        AsFileEngine { inner, split }
    }

    /// The value held in pieces at or above `path`.
    fn split_at(&self, path: &[&[u8]]) -> Option<&Vec<Vec<u8>>> {
        self.split.keys().find(|at| at_or_above(at, path))
    }

    /// Whether a value held in pieces is beneath `path`.
    fn split_beneath(&self, path: &[&[u8]]) -> bool {
        self.split.keys().any(|at| beneath(at, path))
    }

    /// The head of the value held in pieces at `path`: a leaf, the whole
    /// value.
    fn whole(&self, path: &[&[u8]]) -> Result<Option<Head<'static>>, ReadError> {
        let Some(pieces) = self.inner.subtree(path, NO_LIMIT)? else {
            return Ok(None);
        };
        let node = made_whole(path, pieces.into_owned(), self.split.keys())?;
        Ok(Some(Head {
            list: false,
            value: node.value.map(Cow::Owned),
        }))
    }
}

impl<V: View + ?Sized> View for AsFileEngine<'_, V> {
    fn version(&self) -> Version {
        self.inner.version()
    }

    fn node(&self, path: &[&[u8]]) -> Result<Option<Head<'_>>, ReadError> {
        match self.split_at(path) {
            Some(at) if at.len() == path.len() => self.whole(path),
            Some(_) => Ok(None),
            None => self.inner.node(path),
        }
    }

    fn subtree(
        &self,
        path: &[&[u8]],
        limit: usize,
    ) -> Result<Option<Cow<'_, OwnedNode>>, ReadError> {
        match self.split_at(path) {
            Some(at) if at.len() < path.len() => return Ok(None),
            None if !self.split_beneath(path) => return self.inner.subtree(path, limit),
            _ => {}
        }
        let Some(node) = self.inner.subtree(path, limit)? else {
            return Ok(None);
        };
        made_whole(path, node.into_owned(), self.split.keys()).map(|node| Some(Cow::Owned(node)))
    }

    fn subtree_within(
        &self,
        path: &[&[u8]],
        work: om_query::program::Size,
    ) -> Result<Option<Cow<'_, OwnedNode>>, ReadError> {
        match self.split_at(path) {
            Some(at) if at.len() < path.len() => return Ok(None),
            None if !self.split_beneath(path) => return self.inner.subtree_within(path, work),
            _ => {}
        }
        let Some(node) = self.inner.subtree_within(path, work)? else {
            return Ok(None);
        };
        made_whole(path, node.into_owned(), self.split.keys()).map(|node| Some(Cow::Owned(node)))
    }

    fn children_page<'v>(
        &'v self,
        path: &[&[u8]],
        from: Bound<&[u8]>,
        direction: Direction,
        max: usize,
        out: &mut Vec<Child<'v>>,
    ) -> Result<bool, ReadError> {
        if self.split_at(path).is_some() {
            return Ok(false);
        }
        if !self.split_beneath(path) {
            return self.inner.children_page(path, from, direction, max, out);
        }
        let mut page = Vec::new();
        let more = self
            .inner
            .children_page(path, from, direction, max, &mut page)?;
        for child in page {
            let mut at = path.to_vec();
            at.push(&child.segment);
            let split = self
                .split
                .keys()
                .any(|key| at_or_above(key, &at) && key.len() == at.len());
            let head = match split {
                true => self
                    .whole(&at)?
                    .ok_or_else(|| unreadable(&at, "a value held in pieces is missing"))?,
                false => child.head.into_owned(),
            };
            out.push(Child {
                segment: Cow::Owned(child.segment.into_owned()),
                head,
            });
        }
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
        if self.split_at(path).is_some() {
            return Ok(false);
        }
        if !self.split_beneath(path) {
            return self
                .inner
                .subtrees_page(path, from, direction, max, limit, out);
        }
        let mut page = Vec::new();
        let more = self
            .inner
            .subtrees_page(path, from, direction, max, limit, &mut page)?;
        for node in page {
            let node = node.into_owned();
            let segment = node.segment.clone();
            let mut at = path.to_vec();
            at.push(&segment);
            out.push(Cow::Owned(made_whole(&at, node, self.split.keys())?));
        }
        Ok(more)
    }

    fn walk_page<'v>(
        &'v self,
        path: &[&[u8]],
        after: Option<&[Vec<u8>]>,
        max: usize,
        out: &mut Vec<Step<'v>>,
    ) -> Result<Option<Vec<Vec<u8>>>, ReadError> {
        match self.split_at(path) {
            // Beneath a value: nothing there.
            Some(at) if at.len() < path.len() => return Ok(None),
            // The value itself: one node.
            Some(_) => {
                if after.is_none() {
                    if let Some(head) = self.whole(path)? {
                        out.push(Step {
                            depth: 0,
                            segment: Cow::Owned(
                                path.last().map(|s| s.to_vec()).unwrap_or_default(),
                            ),
                            head,
                        });
                    }
                }
                return Ok(None);
            }
            None if !self.split_beneath(path) => {
                return self.inner.walk_page(path, after, max, out);
            }
            None => {}
        }
        // The values in pieces beneath `path`, relative to it: each given
        // whole, its pieces left out. The page reads on until it holds
        // `max` nodes or the walk is done, as the file engine's tree pages
        // the same walk.
        let below: Vec<Vec<Vec<u8>>> = self
            .split
            .keys()
            .filter(|at| beneath(at, path))
            .map(|at| at[path.len()..].to_vec())
            .collect();
        let mut after: Option<Vec<Vec<u8>>> = after.map(<[Vec<u8>]>::to_vec);
        let mut given: Option<Vec<Vec<u8>>> = None;
        let mut count = 0;
        loop {
            let mut page = Vec::new();
            let resume =
                self.inner
                    .walk_page(path, after.as_deref(), max.max(1) - count, &mut page)?;
            let mut stack: Vec<Vec<u8>> = after.clone().unwrap_or_default();
            for step in page {
                if step.depth == 0 {
                    stack.clear();
                } else {
                    stack.truncate(step.depth - 1);
                    stack.push(step.segment.to_vec());
                }
                if below
                    .iter()
                    .any(|at| stack.len() > at.len() && stack.starts_with(at))
                {
                    continue;
                }
                let head = match below.contains(&stack) {
                    true => {
                        let mut at = path.to_vec();
                        at.extend(stack.iter().map(Vec::as_slice));
                        self.whole(&at)?
                            .ok_or_else(|| unreadable(&at, "a value held in pieces is missing"))?
                    }
                    false => step.head.into_owned(),
                };
                out.push(Step {
                    depth: step.depth,
                    segment: Cow::Owned(step.segment.into_owned()),
                    head,
                });
                given = Some(stack.clone());
                count += 1;
            }
            match resume {
                None => return Ok(None),
                Some(_) if count >= max.max(1) => return Ok(given),
                Some(raw) => after = Some(raw),
            }
        }
    }

    fn changed_since(&self, path: &[&[u8]], since: Version) -> Result<bool, ReadError> {
        self.inner.changed_since(path, since)
    }

    fn count_children(&self, path: &[&[u8]]) -> Result<usize, ReadError> {
        match self.split_at(path) {
            Some(_) => Ok(0),
            None => self.inner.count_children(path),
        }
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
    /// What the change holds otherwise than the file engine ([`Held`]).
    held: Held,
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
        let record = Record::begin(draft.mark(), Held::default());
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
            held: Held::default(),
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

    /// Why the change is not stored, checked before it would be logged
    /// (the module doc's "The refusal before logging"): exactly where the
    /// file engine's save of the same change fails on content, with the
    /// error its save gives, whose text the reply carries; `None` when it
    /// is stored. In the order the file engine meets them: a write the
    /// change refused (`Store::save_journal` asks first); then the first
    /// node the file writer's walk refuses (`rebuild` walks the tree in key
    /// order), of the nodes the change put (check 1, `unwritable_key`, a
    /// value held in pieces checked whole, as the file engine holds it), the
    /// file engine's tree where it gave a list out of order (check 2, the
    /// writer's own walk of it, [`Given`]), and what the store could not
    /// hold (check 4); then a new
    /// path's entry in an export's index (check 5, a stated difference). A
    /// read that fails as the net edits are made is answered.
    pub(crate) fn refusal(&mut self) -> Result<Option<Unstorable>, ReadError> {
        #[cfg(test)]
        if self.work_mut().plant == Some(Plant::RefusesNothing) {
            return Ok(None);
        }
        if let Some(reason) = &self.record.refused {
            return Ok(Some(Unstorable::content(format!(
                "a write of the commit was refused: {reason}"
            ))));
        }
        let unbounded = Bounds {
            edits: usize::MAX,
            bytes: usize::MAX,
            pages: None,
        };
        let net = self
            .net(&unbounded)
            .map_err(|error| ReadError::Unreadable {
                path: Vec::new(),
                why: error.to_string(),
            })?;
        let held = &self.held;
        // The first refusal in the writer's walk: by path, a node before
        // the nodes beneath it.
        let mut first: Option<(Vec<Vec<u8>>, String)> = None;
        let mut meet = |path: &[Vec<u8>], why: String| {
            if first.as_ref().is_none_or(|(at, _)| path < at.as_slice()) {
                first = Some((path.to_vec(), why));
            }
        };
        // Where a list was given out of order, the writer's walk of the
        // file engine's own nodes, met first: the other verdicts there see
        // a node as the store holds it, or an ancestor as a list alone.
        let mut walked = Vec::new();
        for at in &held.given.at {
            if let Some(why) = held
                .given
                .node(at)
                .and_then(|node| writer_verdict(at, node))
            {
                meet(at, why);
                walked.push(at);
            }
        }
        let mut unheld = false;
        for (at, verdict) in held.unheld.values() {
            match verdict {
                Some(why) => meet(at, why.clone()),
                None => unheld = true,
            }
        }
        let mut index = false;
        // The values held in pieces that the net edits change: each is the
        // value, checked once, by its length, whether the net edits put its
        // node or only pieces of it. Where a list stood before the change
        // the node is the same list after it, and no net edit puts it
        // (review of #1838, round 4).
        let mut changed = BTreeSet::new();
        for edit in &net.edits {
            let Edit::Put { path, node } = edit else {
                continue;
            };
            // Where a list was given out of order the writer walked the
            // file engine's nodes.
            if walked.iter().any(|at| path.starts_with(at)) {
                continue;
            }
            if let Some(value) = held.split.keys().find(|at| path.starts_with(at)) {
                changed.insert(value);
                continue;
            }
            if let Some(refused) = unwritable_key(path, node.is_list(), node.value()) {
                meet(
                    &refused.path,
                    om_hbam::Error::Write(refused.reason).to_string(),
                );
            }
            // As the writer writes it: a value over 1,000 bytes as a list
            // of its pieces.
            let cost = written_entry_cost(path, node.is_list(), node.value().len());
            index |= cost > MAX_INDEX_ENTRY;
        }
        for path in changed {
            let length = held.split.get(path).copied().unwrap_or_default();
            if let Some(refused) = unwritable_key_len(path, false, length) {
                meet(
                    &refused.path,
                    om_hbam::Error::Write(refused.reason).to_string(),
                );
            }
            // As the writer writes it, by its length: a page can begin at
            // the last piece's key.
            index |= written_entry_cost(path, false, length) > MAX_INDEX_ENTRY;
        }
        if let Some((_, why)) = first {
            return Ok(Some(Unstorable::content(why)));
        }
        let stated = if unheld {
            Some(UNHELD)
        } else if index {
            Some(INDEX_BOUND)
        } else {
            None
        };
        Ok(stated.map(|why| Unstorable {
            error: content_failure(why.to_owned()),
            stated: Some(why),
        }))
    }

    /// Whether the change holds a value over 65,535 bytes in the writer's
    /// pieces, which the file engine holds whole: their trees then differ
    /// in memory, until the file engine loads its save again.
    #[cfg(debug_assertions)]
    pub(crate) fn holds_split(&self) -> bool {
        !self.held.split.is_empty()
    }

    /// Whether the change stores a list carrying an empty value, which the
    /// file engine holds so in memory and its save writes as a bare list
    /// ([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754)): its
    /// next load holds the bare list, the store engine the empty value, and
    /// a download of that node then differs. A net edit that cannot be made
    /// says no.
    #[cfg(debug_assertions)]
    pub(crate) fn stores_empty_list_value(&mut self) -> bool {
        let unbounded = Bounds {
            edits: usize::MAX,
            bytes: usize::MAX,
            pages: None,
        };
        self.net(&unbounded).is_ok_and(|net| {
            net.edits.iter().any(
                |edit| matches!(edit, Edit::Put { node: Node::Both(value), .. } if value.is_empty()),
            )
        })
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
        read: impl FnOnce(&AsFileEngine<'_, AtVersion<'_>>) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        let mut work = self.work();
        work.reach(path)?;
        let view = work.view(self.version)?;
        read(&AsFileEngine::new(&view, &self.held.split))
    }

    /// Whether a value the store holds in pieces is at, above or beneath
    /// `path`: its reads are then answered through [`AsFileEngine`], never
    /// above the waiting writes alone.
    fn split_near(&self, path: &[&[u8]]) -> bool {
        self.held
            .split
            .keys()
            .any(|at| at_or_above(at, path) || beneath(at, path))
    }

    /// The node at `path`: above waiting writes alone, answered without
    /// applying them ([`Work::head_above_waiting`]).
    pub(crate) fn head(&self, path: &[&[u8]]) -> Result<Option<Head<'static>>, ReadError> {
        let mut work = self.work();
        if !self.split_near(path) {
            if let Some(head) = work.head_above_waiting(path, self.version)? {
                return Ok(head);
            }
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
        let split = self.split_near(path);
        if direction == Direction::Forward && !split {
            if let Some((page, more)) = work.page_above_waiting(path, from, max, self.version)? {
                out.extend(page);
                return Ok(more);
            }
        }
        if split || !work.children_above_waiting(path, self.version)? {
            work.reach(path)?;
        }
        let view = work.view(self.version)?;
        let view = AsFileEngine::new(&view, &self.held.split);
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
        if self.split_near(path) || !work.children_above_waiting(path, self.version)? {
            work.reach(path)?;
        }
        let view = work.view(self.version)?;
        AsFileEngine::new(&view, &self.held.split).count_children(path)
    }

    // Writes.

    /// One write of the transaction, answered as the file engine's
    /// `Store::write_in` answers it (the module doc).
    pub(crate) fn write(
        &mut self,
        path: &[Vec<u8>],
        node: Option<OwnedNode>,
        how: Writing,
    ) -> Result<Option<Written>, WriteError> {
        let Some(last) = path.last() else {
            return Err(WriteError::Refused("a write at the root".into()));
        };
        // Beneath a value over `MAX_VALUE` bytes held in pieces, which the
        // file engine holds whole: a delete finds nothing there, a checked
        // put is refused as beneath a value (`put_refusal`), and a put in
        // the upkeep makes it a list holding a value on the file engine,
        // which its save refuses ([`Held::unheld`]).
        let split = self
            .held
            .split
            .keys()
            .find(|at| path.len() > at.len() && path.starts_with(at))
            .cloned();
        let node = node.map(|node| OwnedNode {
            segment: last.clone(),
            ..node
        });
        // Where a list was given out of order, the write as the file engine
        // makes it ([`Given`]): a checked put as its own check decides
        // ([`Self::file_takes_put`]), whatever the store's decides.
        let given = self.held.given.touches(path).then(|| node.clone());
        let file_takes = match (self.held.given.above(path).cloned(), &node) {
            (Some(at), Some(placed)) if !how.unchecked => {
                match self.file_takes_put(&at, path, placed) {
                    Ok(takes) => Some(takes),
                    Err(error) => {
                        self.fail("a read the write needed failed".into());
                        return Err(WriteError::Unread(error));
                    }
                }
            }
            _ => None,
        };
        if let Some(value) = split.filter(|_| node.is_none() || how.unchecked) {
            if let Some(node) = given {
                self.given_write(path, node, false)?;
            }
            if node.is_none() {
                return Ok(None);
            }
            // The writer's check of that node, a list holding the value:
            // its key first, as the writer's walk meets it.
            let length = self.held.split.get(&value).copied().unwrap_or(1);
            let (at, reason) = match unwritable_key_len(&value, true, length) {
                Some(refused) => (refused.path, refused.reason),
                None => (value.clone(), "a list key cannot carry a value"),
            };
            let refusal = om_hbam::Error::Write(reason).to_string();
            self.held.unheld.insert(value, (at, Some(refusal)));
            self.record.wrote = true;
            return Ok(Some(Written {
                feeds: feeds_derived(path),
                from: path.len(),
            }));
        }
        let started = Instant::now();
        let in_batches = self.work_mut().stats.batch_time;
        let found = self.edits_of(path, last, node, how);
        let work = self.work_mut();
        let in_batches = work.stats.batch_time - in_batches;
        work.stats.write_time += started.elapsed().saturating_sub(in_batches);
        // Whether the file engine makes the write: as the store decides it,
        // but beneath a list given out of order as its own check does.
        let file_makes = match &found {
            Err(Refused::Read(_)) => false,
            Err(Refused::Put(_)) => file_takes == Some(true),
            _ => file_takes != Some(false),
        };
        let given = given.filter(|_| file_makes);
        let (edits, put, written, shaped) = match found {
            Ok(Edited::Changed(found)) => found,
            // The file engine's tree holds the write's node at `path`, or
            // nothing for a removal, whatever the store held: what was held
            // otherwise at and beneath it goes, and the write's own is held
            // (a write that changes nothing here changes the file engine's
            // tree: a list given out of order then in order, a removal of
            // a node the store could not hold).
            Ok(Edited::Unchanged(shaped)) => {
                self.held.forget(path);
                self.held.split.extend(shaped.split);
                self.given_written(path, given, shaped.given)?;
                return Ok(None);
            }
            Err(Refused::Put(reason)) => {
                // The file engine may take it beneath a list given out of
                // order.
                if let Some(node) = given {
                    self.given_write(path, node, false)?;
                }
                return Err(WriteError::Refused(reason));
            }
            Err(Refused::Read(error)) => {
                self.fail("a read the write needed failed".into());
                return Err(WriteError::Unread(error));
            }
            Err(Refused::Beyond(Beyond {
                error,
                verdict,
                unheld,
                ancestors,
            })) => {
                let reason = format!(
                    "{} ({error})",
                    describe(&[Unwritable {
                        path: path.to_vec(),
                        reason: "the store engine holds no such node",
                    }])
                );
                self.beyond.get_or_insert(reason.clone());
                self.held.forget(path);
                // What the file engine holds past the store's bounds, from
                // the first of the path's prefixes the store cannot hold: a
                // removal of the node alone leaves the rest of that part,
                // and keeps the verdict; one at or above it forgets it.
                let part = path[..unheld].to_vec();
                let kept = self
                    .held
                    .unheld
                    .entry(part.clone())
                    .or_insert_with(|| (part.clone(), verdict.clone()));
                if kept.1.is_none() {
                    *kept = (part, verdict);
                }
                if !ancestors.is_empty() {
                    let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
                    work.waiting.add(&path[..unheld - 1], true, ancestors);
                    self.record.wrote = true;
                }
                // The file engine makes it, where a list was given out of
                // order too.
                if let Some(node) = given {
                    self.given_write(path, node, false)?;
                }
                return Err(WriteError::Refused(reason));
            }
        };
        self.held.forget(path);
        self.held.split.extend(shaped.split);
        let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
        // A counted put of the node there is a change with no edit: nothing
        // waits for it, and no read is held up by it.
        if !edits.is_empty() {
            work.waiting.add(path, put, edits);
        }
        self.given_written(path, given, shaped.given)?;
        let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
        if work.waiting.edits.len() >= WAITING_EDITS || work.waiting.bytes >= WAITING_BYTES {
            // A batch that fails leaves the draft broken, which refuses the
            // change ([`Self::failed`]).
            if let Err(why) = work.apply_waiting() {
                let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
                return Err(WriteError::Unread(unreadable(&segments, why)));
            }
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

    /// Whether the file engine's check of a put
    /// (`om_hbam::writer::put_refusals`) lets `placed` be put at `path`
    /// beneath `at`, where a list was given out of order ([`Given`]):
    /// there it finds each parent by a binary search of the order given,
    /// which can find another node than the store's search of key order,
    /// or none, so that it may take a put the store refuses as beneath a
    /// value, or refuse one the store takes. Above `at` the store's tree
    /// is the file engine's.
    fn file_takes_put(
        &mut self,
        at: &[Vec<u8>],
        path: &[Vec<u8>],
        placed: &OwnedNode,
    ) -> Result<bool, ReadError> {
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        let parents = &segments[..segments.len() - 1];
        let above = &parents[..at.len() - 1];
        let version = self.version;
        let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
        work.reach(above)?;
        let view = work.view(version)?;
        if crate::derived::value_on_path(&AsFileEngine::new(&view, &self.held.split), above)?
            .is_some()
        {
            return Ok(false);
        }
        if let Some(given) = self.held.given.node(at) {
            if om_hbam::writer::holds_value(given)
                || om_hbam::writer::value_on_path(given, &parents[at.len()..]).is_some()
            {
                return Ok(false);
            }
        }
        Ok(unwritable(parents, placed, 1).is_empty())
    }

    /// A write the store made, or answered, at `path`, as the file engine
    /// makes it where a list was given out of order ([`Given`]): `given`,
    /// the write there when it is at, above or beneath such a list and the
    /// file engine makes it, and `unordered`, the write's node when it
    /// gives such a list itself.
    fn given_written(
        &mut self,
        path: &[Vec<u8>],
        given: Option<Option<OwnedNode>>,
        unordered: Option<OwnedNode>,
    ) -> Result<(), WriteError> {
        match (given, unordered) {
            (_, Some(node)) => self.given_write(path, Some(node), true),
            (Some(node), None) => self.given_write(path, node, false),
            (None, None) => Ok(()),
        }
    }

    /// Make the write at `path` of `node` (`None`: a removal) in the file
    /// engine's tree where a list was given out of order ([`Given`]), and
    /// where `track`, note `path` as such a list's; then give the store
    /// what the file engine holds at each such path at or above `path`
    /// that is in key order ([`Self::settle_given`]). Beneath a write
    /// above such a path the store's own write is the file engine's.
    fn given_write(
        &mut self,
        path: &[Vec<u8>],
        node: Option<OwnedNode>,
        track: bool,
    ) -> Result<(), WriteError> {
        self.held.given.write(path, node);
        if track {
            self.held.given.track(path);
        }
        let reached: Vec<Vec<Vec<u8>>> = self
            .held
            .given
            .at
            .iter()
            .filter(|at| path.starts_with(at))
            .cloned()
            .collect();
        self.settle_given(reached).map_err(|error| {
            self.fail("a read the write needed failed".into());
            WriteError::Unread(error)
        })
    }

    /// Give the store, at each path of `at` where a list was given out of
    /// order ([`Given`]), what the file engine holds there once it is in
    /// key order: the store held the list in key order, a repeated key
    /// once, and the file engine's writes found other nodes in it, so
    /// their trees there can differ. Its values over [`MAX_VALUE`] bytes
    /// in pieces; the edits wait as a write's. What is still out of order,
    /// or past what the store holds (past the writer's bounds too), is
    /// left: the change is refused by the writer's walk of it. Beneath a
    /// value the store holds in pieces the file engine holds a value
    /// whole, and nothing beneath it: the store's pieces are left.
    fn settle_given(&mut self, at: Vec<Vec<Vec<u8>>>) -> Result<(), ReadError> {
        for at in at {
            let piece = |value: &Vec<Vec<u8>>| at.len() > value.len() && at.starts_with(value);
            if self.held.split.keys().any(piece) {
                continue;
            }
            let mut placed = match self.held.given.node(&at) {
                Some(node) if unordered(node) => continue,
                node => node.cloned(),
            };
            let mut split = Vec::new();
            if let Some(placed) = &mut placed {
                split_long(&mut at.clone(), placed, &mut split);
            }
            let segments: Vec<&[u8]> = at.iter().map(Vec::as_slice).collect();
            let version = self.version;
            let work = self.work_mut();
            work.reach(&segments)?;
            let held = work
                .view(version)?
                .subtree(&segments, NO_LIMIT)?
                .map(Cow::into_owned);
            let edits = match (&placed, &held) {
                (Some(placed), held) => diff(&at, held.as_ref(), placed),
                (None, Some(_)) => vec![Edit::Delete { path: at.clone() }],
                (None, None) => Vec::new(),
            };
            if tree::check_edits(&edits).is_err() {
                continue;
            }
            self.held.split.retain(|path, _| !path.starts_with(&at));
            self.held.split.extend(split);
            if !edits.is_empty() {
                let work = self.work_mut();
                work.waiting.add(&at, placed.is_some(), edits);
                self.record.wrote = true;
            }
        }
        Ok(())
    }

    /// The edits of a write at `path` (named `last`) of `node`, whether it
    /// is a put, and what it changed; `None` when it changes nothing.
    fn edits_of(
        &mut self,
        path: &[Vec<u8>],
        last: &[u8],
        node: Option<OwnedNode>,
        how: Writing,
    ) -> Result<Edited, Refused> {
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        let mut feeds = feeds_derived(path);
        let mut from = path.len();
        let version = self.version;
        let work = self.work.get_mut().unwrap_or_else(PoisonError::into_inner);
        let held_split = &self.held.split;
        work.reach(&segments)?;
        match node {
            Some(node) => {
                let mut placed = OwnedNode {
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
                    // As the file engine's tree answers: a value held in
                    // pieces a leaf of its whole value.
                    let view = work.view(version)?;
                    let view = AsFileEngine::new(&view, held_split);
                    if let Some(reason) = put_refusal(&view, parents, &placed)? {
                        return Err(Refused::Put(reason));
                    }
                }
                // A list out of key order is kept as given: the file engine
                // holds it so, and the store in key order. A value over
                // `MAX_VALUE` bytes is held as the writer saves it.
                let given = unordered(&placed).then(|| placed.clone());
                let mut split = Vec::new();
                split_long(&mut path.to_vec(), &mut placed, &mut split);
                let ancestor = changed_ancestor(work, version, path)?;
                let old = match ancestor {
                    // A parent is missing or not a list: nothing is there.
                    Some(_) => None,
                    None => work
                        .view(version)?
                        .subtree(&segments, NO_LIMIT)?
                        .map(Cow::into_owned),
                };
                // A list given out of order is a change on the file engine,
                // whose tree holds it as given, whatever the store holds.
                if ancestor.is_none()
                    && !how.counted
                    && given.is_none()
                    && old.as_ref() == Some(&placed)
                {
                    return Ok(Edited::Unchanged(Shaped { given, split }));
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
                if let Err(error) = tree::check_edits(&edits) {
                    // The file engine's put makes every ancestor a list, and
                    // one holding a value a list holding it
                    // (`OwnedNode::ensure`): the store does the same as far
                    // as it can hold them, so that only the part past its
                    // bounds differs, and the writer's verdict is of that
                    // part, which the file engine holds as the chain of lists
                    // down to the node.
                    let held_to = (1..path.len())
                        .take_while(|&depth| tree::check_put(&path[..depth], &Node::List).is_ok())
                        .last()
                        .unwrap_or(0);
                    let mut ancestors = Vec::new();
                    if held_to > 0 {
                        let view = work.view(version)?;
                        let at = path[..held_to].to_vec();
                        match view.node(&segments[..held_to])? {
                            None => ancestors.push(Edit::Put {
                                path: at,
                                node: Node::List,
                            }),
                            Some(head) if !head.list => ancestors.push(Edit::Put {
                                path: at,
                                node: Node::Both(
                                    head.value.map(Cow::into_owned).unwrap_or_default(),
                                ),
                            }),
                            Some(_) => {}
                        }
                    }
                    let verdict = writer_verdict(path, given.as_ref().unwrap_or(&placed));
                    return Err(Refused::Beyond(Beyond {
                        error: error.to_string(),
                        verdict,
                        unheld: held_to + 1,
                        ancestors,
                    }));
                }
                Ok(Edited::Changed((
                    edits,
                    true,
                    Written { feeds, from },
                    Shaped { given, split },
                )))
            }
            None => {
                if work.view(version)?.node(&segments)?.is_none() {
                    return Ok(Edited::Unchanged(Shaped::default()));
                }
                let edits = vec![Edit::Delete {
                    path: path.to_vec(),
                }];
                Ok(Edited::Changed((
                    edits,
                    false,
                    Written { feeds, from },
                    Shaped::default(),
                )))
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

    /// A read the backing made for itself that failed, or a batch or a
    /// take-back that broke the draft ([`Self::failed`]): the change's.
    pub(crate) fn read_failure(&self) -> Option<ReadError> {
        self.failed
            .clone()
            .or_else(|| self.work().broken.clone())
            .map(|why| ReadError::Unreadable {
                path: Vec::new(),
                why,
            })
    }

    /// A read beneath the draft failed for the change ([`Self::failed`]).
    fn fail(&mut self, why: String) {
        self.failed.get_or_insert(why);
    }

    /// Whether a read beneath the draft failed for the change: one the
    /// backing made for itself, or a batch or take-back that broke the
    /// draft ([`Self::failed`]).
    fn read_failed(&self) -> bool {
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
        let split = &self.held.split;
        // `Err((unreadable, why))`: a page of the draft that does not read
        // (the change's failed read: what it reads is not the tree), or a
        // catalog that does not decode or is past a limit (the schema last
        // read is kept, as the file engine keeps it).
        let read = work
            .apply_waiting()
            .map_err(|why| (true, why))
            .and_then(|()| work.view(version).map_err(|e| (true, e.to_string())))
            .and_then(|view| {
                let view = AsFileEngine::new(&view, split);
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
            Err((true, _)) => self.fail("a read the derived state needed failed".into()),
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
            Ok(view) => derived::read_accounts(&AsFileEngine::new(&view, &self.held.split)),
            Err(error) => Err(error),
        };
        // A page of the draft that does not read is no answer about the
        // accounts: it is the change's failed read, and the accounts stay to
        // be read again. Accounts past their limit are the file engine's
        // answer too.
        if let Err(ReadError::Unreadable { .. }) = &accounts {
            self.fail("a read of the accounts failed".into());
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
        let outer = std::mem::replace(&mut self.record, Record::begin(mark, self.held.clone()));
        // A journal of its own, as the file engine's savepoint begins one.
        self.held.given.undo.clear();
        self.held.given.saved.clear();
        StoreSavepoint { outer }
    }

    /// The savepoint `begun` ends: kept, its record goes into the one
    /// around it, as `Journal::absorb`; taken back (or unwound), the tree
    /// and the state beside it are put back as they were at it, as
    /// `Store::roll_back` puts them back.
    pub(crate) fn end_savepoint(&mut self, begun: StoreSavepoint, keep: bool) {
        let inner = std::mem::replace(&mut self.record, begun.outer);
        if keep {
            // Its journal goes into the one around it, after its own
            // (`Journal::absorb`).
            let given = &mut self.held.given;
            let mut undo = inner.held.given.undo;
            undo.append(&mut given.undo);
            given.undo = undo;
            given.saved.extend(inner.held.given.saved);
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
        // Where a list was given out of order, the file engine rolls its
        // level's journal back by its own search, which can leave a node
        // elsewhere than it was and the list in key order again: rolled
        // back so here, and given to the store where it is in key order.
        let mut given = std::mem::take(&mut self.held.given);
        let undo = std::mem::take(&mut given.undo);
        given.roll_back(undo);
        self.held = record.held;
        self.held.given.root = given.root;
        let at: Vec<Vec<Vec<u8>>> = self.held.given.at.iter().cloned().collect();
        if let Err(error) = self.settle_given(at) {
            self.fail(format!("a savepoint could not be taken back: {error}"));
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
        let held = self.record.held.clone();
        let taken = std::mem::replace(&mut self.record, Record::begin(mark, held));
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
        // The values held in pieces at or beneath it, which the loan's reads
        // give whole, as the file engine's tree holds them ([`made_whole`]);
        // nothing writes beneath a lent node while it is lent.
        let split = self
            .held
            .split
            .keys()
            .filter(|at| at_or_above(at, path) || beneath(at, path))
            .cloned()
            .collect();
        Ok(there.then(|| (work.draft.frozen(), owned_path(path), split)))
    }
}

/// A loan of the store backing: the tree as written, frozen, and the path
/// lent.
pub(crate) type StoreLoan = (Frozen<Beneath>, Vec<Vec<u8>>, Vec<Vec<Vec<u8>>>);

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

/// Why a write found no edits: a put the file cannot hold, a read it
/// needed failed, or edits past what the store holds ([`Beyond`]).
enum Refused {
    Put(String),
    Read(ReadError),
    Beyond(Beyond),
}

/// A write past what the store holds ([`Refused::Beyond`]).
struct Beyond {
    /// `tree::check_edits`'s refusal.
    error: String,
    /// What the file writer says of the node on its path
    /// ([`writer_verdict`]): `None` where it would write it.
    verdict: Option<String>,
    /// The length of the first of the path's prefixes the store cannot
    /// hold: the part of the write past its bounds begins there.
    unheld: usize,
    /// The edits that make the ancestors the store can hold as the file
    /// engine's put makes them: lists, a value among them a list holding it.
    ancestors: Vec<Edit>,
}

/// A write's edits, whether it is a put, what it changed, and what of its
/// node the store holds otherwise ([`StoreBacking::edits_of`]).
type Found = (Vec<Edit>, bool, Written, Shaped);

/// What a write does to the store's draft ([`StoreBacking::edits_of`]).
enum Edited {
    /// Nothing there changes in the store. The file engine's tree holds
    /// what the write gave at its path (or, for a removal, nothing), which
    /// the store holds otherwise as the write's node says.
    Unchanged(Shaped),
    Changed(Found),
}

/// What a write's node was that the store holds otherwise than the file
/// engine ([`Held`]): the node as given, when it holds a list out of key
/// order, and the values split.
#[derive(Default)]
struct Shaped {
    given: Option<OwnedNode>,
    split: Vec<(Vec<Vec<u8>>, usize)>,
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
/// existing parent that holds a value (`derived::value_on_path`, as
/// `om_hbam::writer::holds_value` finds it), then what `unwritable` reports
/// of the node beneath its parents.
fn put_refusal(
    view: &dyn View,
    parents: &[&[u8]],
    placed: &OwnedNode,
) -> Result<Option<String>, ReadError> {
    // A parent that holds a value, or a value in pieces, read from the
    // heads of its children and no further
    // ([#1848](https://github.com/OpenMaker-Dev/openmaker/issues/1848)): a
    // table's last issued record id `[T, 00]` looks like a piece header,
    // and the table is not read whole to tell.
    if let Some(path) = crate::derived::value_on_path(view, parents)? {
        return Ok(Some(describe_value(&path)));
    }
    let refused = unwritable(parents, placed, 3);
    Ok((!refused.is_empty()).then(|| describe(&refused)))
}

#[cfg(test)]
mod tests;
