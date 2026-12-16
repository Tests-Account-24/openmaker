//! Where two versions of a tree can differ (`docs/server-storage-format.md`
//! section 6.7, "What the walk reads"), for a draft's net edits: the
//! subtrees a later version shares with an earlier one, and the items of
//! either version outside them.
//!
//! A version made from another by `tree::apply` writes new pages for what
//! it changed, each stamped with the entry (or draft batch) that wrote it,
//! and reaches the rest of the earlier version's pages unchanged. So when
//! every page written since entry `since` carries a stamp above it, a page
//! of the later version with a stamp at or below `since` is a page of the
//! earlier one, and its whole subtree is in both, alike. The items outside
//! such subtrees hold every difference: an item in a shared subtree is the
//! same item in both versions.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

use super::read::{Fences, Pages, NOT_FOLLOWING};
use super::{fault, kept, key, Check, Direction, Error, Node};
use crate::page::{Fault, Hash, Page, PageKind, PageNo, PageStore, Root};

type Result<T> = std::result::Result<T, Error>;

/// A page, by number and hash.
pub(crate) type PageId = (PageNo, Hash);

/// The subtrees two versions share ([`shared`]), by their top pages, each
/// with the walks ([`Outside`]) that have passed it: a mark of each
/// version's, kept in the one lookup a walk makes of each child anyway.
pub(crate) struct Shared {
    pages: HashMap<PageId, Cell<u8>>,
}

impl Shared {
    fn contains(&self, id: &PageId) -> bool {
        self.pages.contains_key(id)
    }
}

/// Which version a walk ([`outside`]) reads: the one a draft began on, or
/// the draft's.
#[derive(Clone, Copy)]
pub(crate) enum Side {
    Before = 1,
    After = 2,
}

/// The subtrees the version `after` shares with the version it was made
/// from, all of whose pages were written at or before entry `since`:
/// each child of a page written after `since` whose own stamp is at or
/// before it. Reads only the index pages written after `since`.
pub(crate) fn shared<S: PageStore + ?Sized>(store: &S, after: Root, since: u64) -> Result<Shared> {
    let pages = Pages { store };
    let top = pages.root(after)?;
    let mut out = Shared {
        pages: HashMap::new(),
    };
    if top.written() <= since {
        out.pages.insert((after.page, after.hash), Cell::new(0));
        return Ok(out);
    }
    let mut stack = vec![top];
    while let Some(page) = stack.pop() {
        if page.kind() != PageKind::Index {
            continue;
        }
        for i in 0..page.count() {
            let child = page.child(i);
            if child.stamp <= since {
                out.pages.insert((child.number, child.hash), Cell::new(0));
            } else if page.level() > 1 {
                stack.push(pages.child(&page, i)?);
            }
        }
    }
    Ok(out)
}

/// The path of `key`, which page `page` holds. A key that does not decode
/// (or decodes to the empty path, the root, which no item is) fails as the
/// malformed page it came from: as a net edit, the empty path would be a
/// delete of the whole file.
pub(crate) fn path_of(key: &[u8], page: PageId) -> Result<Vec<Vec<u8>>> {
    key::decode(key)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            fault(
                page.0,
                page.1,
                Fault::Malformed("a key that does not decode to a path"),
            )
        })
}

/// An item of a leaf, read in place: its page and its place there, and its
/// whole key when the key spills past the page. Equal items of two
/// versions are told apart from their bytes, without copying them
/// ([`Raw::same_inline`]).
pub(crate) struct Raw {
    page: Arc<Page>,
    i: usize,
    spilled: Option<Vec<u8>>,
}

impl Raw {
    /// The item's whole key.
    pub(crate) fn key(&self) -> &[u8] {
        match &self.spilled {
            Some(key) => key,
            None => self.page.item(self.i).key_part().0,
        }
    }

    /// The page that holds it.
    pub(crate) fn page(&self) -> PageId {
        (self.page.number(), self.page.hash())
    }

    /// Whether `self` and `other` are the same node at the same key, from
    /// the bytes their pages hold: `None` when either spills past its page,
    /// for the caller to read both whole.
    pub(crate) fn same_inline(&self, other: &Raw) -> Option<bool> {
        let (a, b) = (self.page.item(self.i), other.page.item(other.i));
        if a.refs.len() != 0 || b.refs.len() != 0 {
            return None;
        }
        Some(a.kind == b.kind && a.key_len == b.key_len && a.inline == b.inline)
    }
}

/// The node `raw` holds, read from `store`.
pub(crate) fn node_of<S: PageStore + ?Sized>(store: &S, raw: &Raw) -> Result<Node> {
    Pages { store }.item_node(&raw.page, raw.i)
}

/// The items of a version outside the subtrees `shared` names, in key
/// order, each read in place ([`Raw`]). Reads the index pages on the way to
/// them and their leaves (and the overflow pages of keys that spill),
/// nothing else.
///
/// It holds what it reads to a read's rules (format section 2.6), and
/// fails as malformed, naming the page, where the version's pages
/// disagree: each leaf it enters lies in the range the pages above it give
/// it ([`Pages::in_range`], as a cursor enters a leaf); each item follows
/// the one it gave before, across leaves and the subtrees it passes as
/// well ([`Pages::follows`], as a cursor steps; within a leaf whose bytes
/// prove its keys in order it does by construction); and it passes each
/// shared subtree at one place only. So the items it gives are in key
/// order, which the merge of the net edits relies on, and a subtree it
/// passes is not also reached elsewhere (one page at two places), which
/// would leave items of the version unseen.
pub(crate) struct Outside<'a, S: ?Sized> {
    pages: Pages<'a, S>,
    shared: &'a Shared,
    side: Side,
    /// Index pages on the way, each with its next child.
    stack: Vec<(Arc<Page>, usize)>,
    /// The leaf being read, and its next item.
    leaf: Option<(Arc<Page>, usize)>,
    /// The last item of the last leaf read, for the next leaf's first item
    /// to follow.
    last: Option<(Arc<Page>, usize)>,
    failed: bool,
}

/// The walk of the version `root` names, the `side` of the two that
/// share `shared`.
pub(crate) fn outside<'a, S: PageStore + ?Sized>(
    store: &'a S,
    root: Root,
    shared: &'a Shared,
    side: Side,
) -> Result<Outside<'a, S>> {
    let pages = Pages { store };
    let mut walk = Outside {
        pages,
        shared,
        side,
        stack: Vec::new(),
        leaf: None,
        last: None,
        failed: false,
    };
    if !shared.contains(&(root.page, root.hash)) {
        let top = walk.pages.root(root)?;
        match top.kind() {
            PageKind::Leaf => walk.leaf = Some((top, 0)),
            _ => walk.stack.push((top, 0)),
        }
    }
    Ok(walk)
}

impl<S: PageStore + ?Sized> Outside<'_, S> {
    fn item(&self, page: Arc<Page>, i: usize) -> Result<Raw> {
        let spilled = if page.item(i).key_part().1 {
            None
        } else {
            Some(self.pages.item_key(&page, i)?)
        };
        Ok(Raw { page, i, spilled })
    }

    /// Holds item `at` of `leaf` to the item given before it: the one
    /// before it in the leaf, or for the leaf's first the last item of the
    /// leaf read before. Asked only of a leaf's first item and of the items
    /// of a leaf whose bytes do not prove its keys in order, the others
    /// following by construction.
    fn follows(&self, leaf: &Page, at: usize) -> Result<()> {
        let follows = match (at, &self.last) {
            (0, None) => true,
            (0, Some((before, i))) => {
                self.pages
                    .follows(before, *i, leaf, 0, Direction::Forward)?
            }
            _ => self
                .pages
                .follows(leaf, at - 1, leaf, at, Direction::Forward)?,
        };
        if !follows {
            let why = Fault::Malformed(NOT_FOLLOWING);
            return Err(fault(leaf.number(), leaf.hash(), why));
        }
        Ok(())
    }

    fn step(&mut self) -> Result<Option<Raw>> {
        loop {
            if let Some((leaf, i)) = &mut self.leaf {
                if *i < leaf.count() {
                    let at = *i;
                    *i += 1;
                    let leaf = Arc::clone(leaf);
                    if (at == 0 || !leaf.keys_ordered()) && kept(Check::WalkOrder) {
                        self.follows(&leaf, at)?;
                    }
                    return self.item(leaf, at).map(Some);
                }
                // Its last item is the one the next leaf's first follows.
                if let Some((leaf, _)) = self.leaf.take() {
                    if let Some(last) = leaf.count().checked_sub(1) {
                        self.last = Some((leaf, last));
                    }
                }
            }
            let Some((page, i)) = self.stack.last_mut() else {
                return Ok(None);
            };
            if *i == page.count() {
                self.stack.pop();
                continue;
            }
            let at = *i;
            *i += 1;
            let entry = page.child(at);
            let id = (entry.number, entry.hash);
            if let Some(passed) = self.shared.pages.get(&id) {
                let side = self.side as u8;
                if passed.get() & side != 0 && kept(Check::WalkOnce) {
                    let why = Fault::Malformed("a page its tree reaches at two places");
                    return Err(fault(id.0, id.1, why));
                }
                passed.set(passed.get() | side);
                continue;
            }
            let page = Arc::clone(page);
            let child = self.pages.child(&page, at)?;
            match child.kind() {
                PageKind::Leaf => {
                    if kept(Check::WalkRange) {
                        let fences = self.stack.iter().rev();
                        let fences = fences.map(|(page, next)| Fences::of(page, next - 1));
                        self.pages.in_range(fences, &child)?;
                    }
                    self.leaf = Some((child, 0));
                }
                _ => self.stack.push((child, 0)),
            }
        }
    }
}

impl<S: PageStore + ?Sized> Iterator for Outside<'_, S> {
    type Item = Result<Raw>;

    /// The next item; after an error, nothing.
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        match self.step() {
            Ok(Some(raw)) => Some(Ok(raw)),
            Ok(None) => None,
            Err(e) => {
                self.failed = true;
                Some(Err(e))
            }
        }
    }
}
