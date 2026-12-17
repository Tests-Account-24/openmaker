//! Copy-on-write B+trees of pages (`docs/server-storage.md` section 6.4).
//! The byte format and the shape rules are in
//! `docs/server-storage-format.md` section 2.
//!
//! A tree holds one key tree: nodes addressed by paths of byte strings, each
//! a list of children, a value, or both. Its [`Root`] names one fixed
//! version: [`apply`] builds the next version from an entry's edits in new
//! pages and leaves every page of the old one as it was. The shape of a tree,
//! and so its root hash, is a function of the edits applied and
//! [`crate::page::FORMAT_VERSION`] alone.
//!
//! **Pages that disagree.** A page file can come from outside the process
//! (a restored backup, a copied store), so pages that each pass their own
//! checks can disagree with each other: a leaf outside the range its
//! separators give it, one page at two places, keys out of order where a
//! page's bytes cannot prove their order. A read ([`Cursor`]) fails as
//! malformed where it meets that (format section 2.6), and so does a
//! write, with the same functions (`read::Pages::in_range`,
//! `read::Pages::follows`): [`apply`] seeks each key it looks up, sets or
//! deletes as a cursor seeks it, holds every leaf it enters, by a search
//! or to copy it, to the range the version it read gives it, and holds
//! the edge a join widens over an emptied sibling and the separator a
//! drop of whole children keeps; a draft's net-edit walk
//! (`crate::draft`, [`diff`]) holds every leaf it enters to its range and
//! every item to the one before it, and passes each subtree the two
//! versions share once. So a write fails as malformed, naming the page,
//! where a read of what it touches fails (the keys its edits name, and
//! the leaves it copies, in the version it read them from), and a draft
//! never gives net edits that are not the change it made. A write sees only the pages it
//! enters (format section 2.6, "What a write sees"): a disagreement
//! elsewhere is left for a read that enters it, or for [`check`].

mod check;
pub(crate) mod diff;
pub mod key;
mod read;
#[cfg(test)]
mod store_entry;
mod write;

use std::fmt;

pub use crate::page::Root;
pub use check::{check, Report};
pub use key::Key;
pub(crate) use read::Below;
pub use read::{Children, Cursor, Item, Place, Tree};
pub use write::apply;

use crate::page::{Fault, Hash, PageFault, PageNo, StoreError, MAX_KEY, MAX_VALUE};

/// The deepest path a node may have, in segments. Bounds the ancestors one
/// edit can create (each is a prefix of the edit's path), and so what an
/// entry can make the store write.
pub const MAX_DEPTH: usize = 64;

/// What a node is: a list of children (possibly empty), a value (possibly
/// empty), or both. No file FileMaker wrote has a node that is both, but the
/// store keeps one (`docs/server-storage.md` section 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    List,
    Value(Vec<u8>),
    Both(Vec<u8>),
}

impl Node {
    /// The node's value, empty for a list.
    pub fn value(&self) -> &[u8] {
        match self {
            Node::List => &[],
            Node::Value(v) | Node::Both(v) => v,
        }
    }

    /// Whether the node is a list (it may have children).
    pub fn is_list(&self) -> bool {
        !matches!(self, Node::Value(_))
    }

    pub(crate) fn kind(&self) -> u8 {
        match self {
            Node::List => crate::page::KIND_LIST,
            Node::Value(_) => crate::page::KIND_VALUE,
            Node::Both(_) => crate::page::KIND_BOTH,
        }
    }

    pub(crate) fn from_kind(kind: u8, value: Vec<u8>) -> Node {
        match kind {
            crate::page::KIND_LIST => Node::List,
            crate::page::KIND_VALUE => Node::Value(value),
            _ => Node::Both(value),
        }
    }
}

/// One edit of an entry (`docs/server-storage.md` section 6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    /// The node at `path` becomes `node`, with no children: whatever was
    /// there, and everything under it, is replaced. Missing ancestors are
    /// created as empty lists, and an ancestor that holds a value becomes
    /// one that holds both (an empty value goes, leaving an empty list), as
    /// `om_hbam::OwnedNode::put` does.
    Put { path: Vec<Vec<u8>>, node: Node },
    /// The node at `path` and everything under it are deleted. The empty
    /// path deletes every node; the root itself always exists.
    Delete { path: Vec<Vec<u8>> },
}

impl Edit {
    /// Put a leaf.
    pub fn leaf(path: Vec<Vec<u8>>, value: Vec<u8>) -> Edit {
        Edit::Put {
            path,
            node: Node::Value(value),
        }
    }

    /// Put an empty list.
    pub fn list(path: Vec<Vec<u8>>) -> Edit {
        Edit::Put {
            path,
            node: Node::List,
        }
    }

    /// Delete a subtree.
    pub fn delete(path: Vec<Vec<u8>>) -> Edit {
        Edit::Delete { path }
    }

    fn path(&self) -> &[Vec<u8>] {
        match self {
            Edit::Put { path, .. } | Edit::Delete { path } => path,
        }
    }
}

/// Why an edit is outside what the store holds (`docs/server-storage.md`
/// section 6.11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The encoded path is longer than [`MAX_KEY`] bytes.
    KeyTooLong(usize),
    /// The value is longer than [`MAX_VALUE`] bytes.
    ValueTooLong(usize),
    /// The path has more than [`MAX_DEPTH`] segments.
    TooDeep(usize),
    /// A put at the empty path: the root is always a list.
    RootPut,
}

/// Why a tree operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Edit number `edit` of the entry is outside the store's bounds.
    /// Nothing of the entry was applied.
    Refused { edit: usize, why: Refusal },
    /// The entry's index is not after the last entry that changed the tree.
    EntryOrder { entry: u64, last: u64 },
    /// A page cannot be used. It is named, with the hash its parent holds.
    Page(PageFault),
    /// The page store could not allocate or take a page.
    Store(StoreError),
    /// The tree would grow above [`crate::page::MAX_LEVEL`].
    TooTall,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Refused { edit, why } => write!(f, "edit {edit} refused: {why:?}"),
            Error::EntryOrder { entry, last } => {
                write!(
                    f,
                    "entry {entry} is not after entry {last}, the tree's last"
                )
            }
            Error::Page(fault) => fault.fmt(f),
            Error::Store(e) => e.fmt(f),
            Error::TooTall => f.write_str("the tree would be too tall"),
        }
    }
}

impl std::error::Error for Error {}

impl From<StoreError> for Error {
    fn from(e: StoreError) -> Error {
        Error::Store(e)
    }
}

pub(crate) fn fault(page: PageNo, hash: Hash, fault: Fault) -> Error {
    Error::Page(PageFault { page, hash, fault })
}

/// Checks an entry's edits against the store's bounds, as [`apply`] does
/// before it changes anything. A server checks this before it appends the
/// entry.
pub fn check_edits(edits: &[Edit]) -> Result<(), Error> {
    for (i, edit) in edits.iter().enumerate() {
        let put = match edit {
            Edit::Put { node, .. } => Some(node),
            Edit::Delete { .. } => None,
        };
        if let Some(why) = refusal(edit.path(), put) {
            return Err(Error::Refused { edit: i, why });
        }
    }
    Ok(())
}

/// Why [`check_edits`] refuses a put of `node` at `path`, if it does: the
/// same check on a put not yet made an [`Edit`].
pub fn check_put(path: &[Vec<u8>], node: &Node) -> Result<(), Refusal> {
    refusal(path, Some(node)).map_or(Ok(()), Err)
}

/// Why an edit at `path`, a put of `put` or a delete (`None`), is outside
/// the store's bounds.
fn refusal(path: &[Vec<u8>], put: Option<&Node>) -> Option<Refusal> {
    if path.len() > MAX_DEPTH {
        return Some(Refusal::TooDeep(path.len()));
    }
    let len = key::encoded_len(path);
    if len > MAX_KEY {
        return Some(Refusal::KeyTooLong(len));
    }
    let node = put?;
    if path.is_empty() {
        return Some(Refusal::RootPut);
    }
    if node.value().len() > MAX_VALUE {
        return Some(Refusal::ValueTooLong(node.value().len()));
    }
    None
}

/// Which way to iterate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
}

/// A check the write side makes of the pages it enters, as a read makes it
/// (#1656): named so that a test can leave one out and show which test
/// finds it missing ([`kept`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Check {
    /// [`apply`] seeks a key as a cursor does, so that it enters the
    /// leaves a read of the key enters: on into the next leaf where the
    /// key's own holds nothing at or after it, reached by its first child
    /// at each level. Left out, as before #1656: a lookup stops at the
    /// key's leaf, and a search of the next subtrees routes the key there.
    WriteSeek,
    /// [`apply`] holds each leaf of the version it read that it enters, by
    /// a search or to copy it, to the range that version's pages give it
    /// (`Pages::in_range`), whatever its working copy has made of the
    /// pages above by then, and reads a page that version holds below its
    /// root as one, also once it is the working copy's root
    /// (`write::as_root`).
    WriteRange,
    /// Where a join in [`apply`] takes in an emptied sibling's range, it
    /// holds the separators down the widened edge to the separator the
    /// join removes (`write::edge_within`).
    WriteEdge,
    /// Where a delete in [`apply`] drops children whole, it holds the
    /// separator that stays above the child left of them to the first it
    /// removes (`write::drop_widens`).
    WriteDrop,
    /// [`apply`] holds the items of each leaf it copies whose bytes cannot
    /// prove their order to each other (`Pages::in_order`).
    WriteOrder,
    /// [`apply`] fails where it releases one page twice: a page its tree
    /// reaches at two places, copied or dropped at both.
    WriteOnce,
    /// A draft's net-edit walk (`diff::Outside`) holds each leaf it enters
    /// to its range.
    WalkRange,
    /// The walk holds each item it reads to the one before it.
    WalkOrder,
    /// The walk passes each subtree the two versions share once.
    WalkOnce,
}

#[cfg(test)]
thread_local! {
    /// The checks a test on this thread left out, a bit each.
    static LEFT_OUT: std::cell::Cell<u16> = const { std::cell::Cell::new(0) };
}

/// Whether `check` is made: always, except on a test's thread that left
/// it out ([`leaving_out`]).
#[inline]
pub(crate) fn kept(check: Check) -> bool {
    #[cfg(test)]
    return LEFT_OUT.with(|out| out.get() & (1 << check as u16) == 0);
    #[cfg(not(test))]
    {
        let _ = check;
        true
    }
}

/// Runs `f` with `checks` left out on this thread, and puts them back,
/// also when `f` panics.
#[cfg(test)]
pub(crate) fn leaving_out<T>(checks: &[Check], f: impl FnOnce() -> T) -> T {
    struct Restore(u16);
    impl Drop for Restore {
        fn drop(&mut self) {
            LEFT_OUT.with(|out| out.set(self.0));
        }
    }
    let bits = checks.iter().fold(0, |bits, c| bits | 1 << *c as u16);
    let _restore = Restore(LEFT_OUT.with(|out| out.replace(bits)));
    f()
}

/// Trees written page by page, for tests of what the writer never makes:
/// a key without its parent, a leaf whose spilled keys are out of order, a
/// key outside its leaf's range.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod built {
    use std::sync::Arc;

    use crate::page::{
        item_inline, separator_inline, Builder, EntryPages, Hash, MemStore, PageKind, PageNo,
        PageStore, Root, OVERFLOW_DATA,
    };

    /// An item as it goes into a leaf: its kind, key and value.
    pub type Item = (u8, Vec<u8>, Vec<u8>);

    /// The kind of an item that holds a value and no list.
    pub const KIND_VALUE: u8 = crate::page::KIND_VALUE;

    /// What [`tree`] wrote: the root, and each item's overflow pages, in
    /// the order the items were given.
    pub struct Built {
        pub root: Root,
        pub overflow: Vec<Vec<PageNo>>,
    }

    /// Writes `leaves` with their items in the order given (an item too
    /// large for its page spilled to overflow pages, as the writer spills
    /// it) and, for more than one leaf, an index page over them with the
    /// separators `seps`, all as entry 1, and commits them.
    pub fn tree(store: &MemStore, leaves: &[Vec<Item>], seps: &[&[u8]]) -> Built {
        let mut out = store.begin().unwrap();
        let mut write = |builder: Builder| -> (PageNo, Hash) {
            let number = out.allocate().unwrap();
            let page = builder.finish(number).unwrap();
            let written = (number, page.hash());
            out.write(Arc::new(page)).unwrap();
            written
        };
        let mut overflow = Vec::new();
        let mut children = Vec::new();
        for items in leaves {
            let mut leaf = Builder::new(PageKind::Leaf, 0, 1);
            for (kind, key, value) in items {
                let stream = [key.as_slice(), value].concat();
                let inline = item_inline(key.len(), value.len()).unwrap_or(stream.len());
                let refs: Vec<(PageNo, Hash)> = stream[inline..]
                    .chunks(OVERFLOW_DATA)
                    .map(|chunk| {
                        let mut page = Builder::new(PageKind::Overflow, 0, 1);
                        page.data(chunk);
                        write(page)
                    })
                    .collect();
                overflow.push(refs.iter().map(|r| r.0).collect());
                leaf.item(*kind, key.len(), value.len(), &stream[..inline], &refs);
            }
            children.push(write(leaf));
        }
        let top = match children[..] {
            [only] => only,
            _ => {
                let mut index = Builder::new(PageKind::Index, 1, 1);
                for (i, (number, hash)) in children.iter().enumerate() {
                    let separator = i.checked_sub(1).map(|s| (seps[s].len(), seps[s], &[][..]));
                    index.child(*number, hash, 1, separator);
                }
                write(index)
            }
        };
        out.commit().unwrap();
        Built {
            root: Root {
                page: top.0,
                hash: top.1,
            },
            overflow,
        }
    }

    /// A page of a tree [`shaped`] writes: a leaf with its items in the
    /// order given, or an index page over its children (all of one level)
    /// with the separator of each child after the first; or the page
    /// written for the node at a place (the child taken at each level from
    /// the root) that comes before this one in the tree's order, referred
    /// to again: one page reached at two places.
    pub enum Shape {
        Leaf(Vec<Item>),
        Index(Vec<Shape>, Vec<Vec<u8>>),
        Again(Vec<usize>),
    }

    /// Writes `shape`, of any depth, as entry 1, an item or separator too
    /// large for its page spilled to overflow pages as the writer spills
    /// it, and commits it: [`tree`] for more than two levels and for long
    /// separators.
    pub fn shaped(store: &MemStore, shape: &Shape) -> Root {
        let mut out = store.begin().unwrap();
        let root = shaped_into(&mut out, 1, shape);
        out.commit().unwrap();
        root
    }

    /// Writes `shape` as [`shaped`] does, into `out`, the unit of entry
    /// `entry`, each page stamped with it, and returns its root; the
    /// caller names the root and commits.
    pub fn shaped_into(out: &mut impl EntryPages, entry: u64, shape: &Shape) -> Root {
        let mut written = std::collections::HashMap::new();
        let (page, hash, _) = write_shape(out, entry, shape, &mut Vec::new(), &mut written);
        Root { page, hash }
    }

    /// The pages written so far, by their places.
    type Written = std::collections::HashMap<Vec<usize>, (PageNo, Hash, u8)>;

    fn write_shape(
        out: &mut impl EntryPages,
        entry: u64,
        shape: &Shape,
        place: &mut Vec<usize>,
        written: &mut Written,
    ) -> (PageNo, Hash, u8) {
        fn write(out: &mut impl EntryPages, builder: Builder) -> (PageNo, Hash) {
            let number = out.allocate().unwrap();
            let page = builder.finish(number).unwrap();
            let written = (number, page.hash());
            out.write(Arc::new(page)).unwrap();
            written
        }
        fn spill(out: &mut impl EntryPages, entry: u64, rest: &[u8]) -> Vec<(PageNo, Hash)> {
            rest.chunks(OVERFLOW_DATA)
                .map(|chunk| {
                    let mut page = Builder::new(PageKind::Overflow, 0, entry);
                    page.data(chunk);
                    write(out, page)
                })
                .collect()
        }
        let done = match shape {
            Shape::Leaf(items) => {
                let mut leaf = Builder::new(PageKind::Leaf, 0, entry);
                for (kind, key, value) in items {
                    let stream = [key.as_slice(), value].concat();
                    let inline = item_inline(key.len(), value.len()).unwrap_or(stream.len());
                    let refs = spill(out, entry, &stream[inline..]);
                    leaf.item(*kind, key.len(), value.len(), &stream[..inline], &refs);
                }
                let (page, hash) = write(out, leaf);
                (page, hash, 0)
            }
            Shape::Again(at) => *written.get(at).expect("a place written before"),
            Shape::Index(children, separators) => {
                let mut pages = Vec::with_capacity(children.len());
                for (i, child) in children.iter().enumerate() {
                    place.push(i);
                    pages.push(write_shape(out, entry, child, place, written));
                    place.pop();
                }
                let level = pages[0].2 + 1;
                let mut index = Builder::new(PageKind::Index, level, entry);
                for (i, (number, hash, _)) in pages.iter().enumerate() {
                    let Some(separator) = i.checked_sub(1).map(|s| &separators[s]) else {
                        index.child(*number, hash, entry, None);
                        continue;
                    };
                    let len = separator.len();
                    let inline = separator_inline(len).unwrap_or(len);
                    let refs = spill(out, entry, &separator[inline..]);
                    let separator = Some((len, &separator[..inline], &refs[..]));
                    index.child(*number, hash, entry, separator);
                }
                let (page, hash) = write(out, index);
                (page, hash, level)
            }
        };
        written.insert(place.clone(), done);
        done
    }
}
