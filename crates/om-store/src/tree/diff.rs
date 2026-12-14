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

use std::collections::HashSet;
use std::sync::Arc;

use super::read::Pages;
use super::{fault, key, Error, Node};
use crate::page::{Fault, Hash, Page, PageKind, PageNo, PageStore, Root};

type Result<T> = std::result::Result<T, Error>;

/// A page, by number and hash.
pub(crate) type PageId = (PageNo, Hash);

/// The subtrees the version `after` shares with the version it was made
/// from, all of whose pages were written at or before entry `since`:
/// each child of a page written after `since` whose own stamp is at or
/// before it. Reads only the index pages written after `since`.
pub(crate) fn shared<S: PageStore + ?Sized>(
    store: &S,
    after: Root,
    since: u64,
) -> Result<HashSet<PageId>> {
    let pages = Pages { store };
    let top = pages.root(after)?;
    let mut out = HashSet::new();
    if top.written() <= since {
        out.insert((after.page, after.hash));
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
                out.insert((child.number, child.hash));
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
pub(crate) struct Outside<'a, S: ?Sized> {
    pages: Pages<'a, S>,
    shared: &'a HashSet<PageId>,
    /// Index pages on the way, each with its next child.
    stack: Vec<(Arc<Page>, usize)>,
    /// The leaf being read, and its next item.
    leaf: Option<(Arc<Page>, usize)>,
    failed: bool,
}

pub(crate) fn outside<'a, S: PageStore + ?Sized>(
    store: &'a S,
    root: Root,
    shared: &'a HashSet<PageId>,
) -> Result<Outside<'a, S>> {
    let pages = Pages { store };
    let mut walk = Outside {
        pages,
        shared,
        stack: Vec::new(),
        leaf: None,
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

    fn step(&mut self) -> Result<Option<Raw>> {
        loop {
            if let Some((leaf, i)) = &mut self.leaf {
                if *i < leaf.count() {
                    let at = *i;
                    *i += 1;
                    let leaf = Arc::clone(leaf);
                    return self.item(leaf, at).map(Some);
                }
                self.leaf = None;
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
            if self.shared.contains(&(entry.number, entry.hash)) {
                continue;
            }
            let page = Arc::clone(page);
            let child = self.pages.child(&page, at)?;
            match child.kind() {
                PageKind::Leaf => self.leaf = Some((child, 0)),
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
