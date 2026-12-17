//! Reading one version of a tree: lookups, cursors over key ranges, the
//! children of a node, walks of a subtree and "did anything under this path
//! change since entry N".

use std::cmp::Ordering;
use std::ops::Bound;
use std::sync::Arc;

use super::key::{self, Key};
use super::{fault, Direction, Error, Node, Root};
use crate::page::{
    Fault, Hash, ItemView, Page, PageKind, PageNo, PageStore, Refs, OVERFLOW_DATA, SPILL_INLINE,
};

pub(crate) type Result<T> = std::result::Result<T, Error>;

/// Reads pages for the tree. Every page is checked against what its parent
/// says it is before any of it is used: its hash (by the store, through
/// [`Page::verify`]), its kind and level, and the entry that wrote it.
pub(crate) struct Pages<'s, S: ?Sized> {
    pub(crate) store: &'s S,
}

fn malformed(page: &Page, why: &'static str) -> Error {
    fault(page.number(), page.hash(), Fault::Malformed(why))
}

/// What an item out of order with the one before it is
/// ([`Pages::follows`]).
pub(crate) const NOT_FOLLOWING: &str = "an item that does not follow the one before it";

/// What a page says each page it refers to must be, by the rules a read
/// checks (format section 2.7): a child of an index page, at `level` and
/// written by entry `stamp`, and never an empty leaf; or an overflow page
/// holding `len` bytes of its owner's stream, written no later than its
/// owner (`by`). A read checks each page against it before using it, and
/// so does a copy of another server's state, with these same functions,
/// before it takes or keeps a page (`crate::copy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Below {
    Child { level: u8, stamp: u64 },
    Overflow { len: usize, by: u64 },
}

impl Below {
    /// What `page` says of each page it refers to, in the order of
    /// [`Page::references`]: an index page's children, then its
    /// separators' overflow pages; a leaf's items' overflow pages.
    pub(crate) fn of(page: &Page) -> Vec<Below> {
        let mut out = Vec::new();
        let by = page.written();
        let spill = |out: &mut Vec<Below>, refs: usize, rest: usize| {
            for i in 0..refs {
                let len = rest.saturating_sub(i * OVERFLOW_DATA).min(OVERFLOW_DATA);
                out.push(Below::Overflow { len, by });
            }
        };
        match page.kind() {
            PageKind::Leaf => {
                for i in 0..page.count() {
                    let item = page.item(i);
                    let rest = (item.key_len + item.value_len).saturating_sub(SPILL_INLINE);
                    spill(&mut out, item.refs.len(), rest);
                }
            }
            PageKind::Index => {
                for i in 0..page.count() {
                    out.push(Below::Child {
                        level: page.level().saturating_sub(1),
                        stamp: page.child(i).stamp,
                    });
                }
                for i in 1..page.count() {
                    if let Some(s) = page.child(i).separator {
                        spill(&mut out, s.refs.len(), s.len.saturating_sub(SPILL_INLINE));
                    }
                }
            }
            PageKind::Overflow => {}
        }
        out
    }

    /// Why `page` is not what its parent says it is; `None` when it is.
    pub(crate) fn fault(&self, page: &Page) -> Option<&'static str> {
        match *self {
            Below::Child { level, stamp } => child_fault(page, level, stamp, true),
            Below::Overflow { len, by } => (page.kind() != PageKind::Overflow
                || page.data().len() != len
                || page.written() > by)
                .then_some("an overflow page that does not fit its item"),
        }
    }
}

/// Why `page` is not a page at `level` written by entry `stamp`, as its
/// parent (or, `below_root` false, a version) names it; a leaf below the
/// root is never empty (format section 2.7). `None` when it is.
fn child_fault(page: &Page, level: u8, stamp: u64, below_root: bool) -> Option<&'static str> {
    let kind = if level == 0 {
        PageKind::Leaf
    } else {
        PageKind::Index
    };
    if page.kind() != kind || page.level() != level {
        return Some("not at the level its parent puts it");
    }
    if page.written() != stamp {
        return Some("not written by the entry its parent names");
    }
    if below_root && page.count() == 0 {
        return Some("an empty leaf below the root");
    }
    None
}

/// Where a page of a stored version lies in it: child `c` of the index
/// page `parent`, itself where the parent says (a root lies nowhere). A
/// write keeps it with each page of the version it has not copied
/// (`tree::write`), so that a leaf it enters below that page is held to
/// the range the version's own pages give it ([`Way::from`]), whatever
/// the write's working copy has made of the pages above by then.
#[derive(Clone)]
pub(crate) struct Origin {
    pub(crate) parent: Arc<Parent>,
    pub(crate) c: usize,
}

/// An index page of a stored version, and where it lies ([`Origin`]).
pub(crate) struct Parent {
    pub(crate) page: Arc<Page>,
    pub(crate) origin: Option<Origin>,
}

/// The way from a version's root down to a page: each index page above
/// it with the child taken there, the nearest first, held on the stack
/// of a descent ([`Way::below`]) from a page that lies where `from` says
/// in its version ([`Way::from`]). What [`Pages::in_range`] holds a leaf
/// to.
#[derive(Clone, Copy)]
pub(crate) struct Way<'a> {
    up: Option<(&'a Page, usize, &'a Way<'a>)>,
    from: Option<&'a Origin>,
}

impl<'a> Way<'a> {
    /// The way to a page that lies at `origin` in its version (`None`: a
    /// root).
    pub(crate) fn from(origin: Option<&'a Origin>) -> Way<'a> {
        Way {
            up: None,
            from: origin,
        }
    }

    /// The way to child `c` of `page`, the page this is the way to.
    pub(crate) fn below(&'a self, page: &'a Page, c: usize) -> Way<'a> {
        Way {
            up: Some((page, c, self)),
            from: self.from,
        }
    }

    /// The index pages above, each with the child taken there, the
    /// nearest first.
    pub(crate) fn steps(self) -> impl Iterator<Item = (&'a Page, usize)> {
        let held = std::iter::successors(self.up, |(_, _, above)| above.up);
        let stored = std::iter::successors(self.from, |at| at.parent.origin.as_ref());
        held.map(|(page, c, _)| (page, c))
            .chain(stored.map(|at| (&*at.parent.page, at.c)))
    }
}

/// A key or separator as its page holds it: the bytes the page holds, its
/// whole length, and the overflow pages that hold the rest of its stream.
#[derive(Clone, Copy)]
struct Stored<'p> {
    part: &'p [u8],
    len: usize,
    refs: Refs<'p>,
    /// The bytes of the stream (key and value, or separator) in the
    /// overflow pages.
    rest: usize,
    page: &'p Page,
    /// What the page is when the stored bytes break the format.
    broken: &'static str,
}

/// A key found in a tree: its bytes, or the item that holds it, read only
/// as far as a comparison needs.
#[derive(Clone)]
pub(crate) enum KeyAt {
    Bytes(Vec<u8>),
    Item(Arc<Page>, usize),
}

/// Compares the next `chunk` of a stored key, from byte `pos` of `len`, with
/// `key`. `None` while they are equal as far as both go.
fn cmp_chunk(chunk: &[u8], key: &[u8], pos: &mut usize, len: usize) -> Option<Ordering> {
    let m = chunk.len().min(key.len().saturating_sub(*pos));
    match chunk[..m].cmp(&key[*pos..*pos + m]) {
        Ordering::Equal => {}
        order => return Some(order),
    }
    if m < chunk.len() {
        // `key` ended inside the stored key, which is longer.
        return Some(Ordering::Greater);
    }
    *pos += chunk.len();
    if *pos >= len {
        return Some(len.cmp(&key.len()));
    }
    // `key` ended where the bytes so far end, and the stored key goes on.
    (*pos >= key.len()).then_some(Ordering::Greater)
}

/// The segment ends of a stored key or separator, counted as its bytes are
/// walked across pages: at most [`super::MAX_DEPTH`], with no byte after the
/// last of them, and escapes well formed (format section 2.1).
#[derive(Default)]
struct Depth {
    ends: usize,
    after_zero: bool,
}

impl Depth {
    /// Takes the next bytes; false when they break the bound.
    fn feed(&mut self, bytes: &[u8]) -> bool {
        for &b in bytes {
            if self.after_zero {
                self.after_zero = false;
                match b {
                    0x01 => self.ends += 1,
                    0xff => {}
                    _ => return false,
                }
            } else if self.ends == super::MAX_DEPTH {
                return false;
            } else if b == 0 {
                self.after_zero = true;
            }
        }
        true
    }
}

impl<'s, S: PageStore + ?Sized> Pages<'s, S> {
    fn read(&self, number: PageNo, hash: Hash) -> Result<Arc<Page>> {
        let page = self
            .store
            .read(number, &hash)
            .map_err(|f| fault(number, hash, f))?;
        if page.number() != number || page.hash() != hash {
            return Err(fault(
                number,
                hash,
                Fault::Malformed("the store returned another page"),
            ));
        }
        Ok(page)
    }

    /// The root page of a version.
    pub(crate) fn root(&self, root: Root) -> Result<Arc<Page>> {
        let page = self.read(root.page, root.hash)?;
        if page.kind() == PageKind::Overflow {
            return Err(malformed(&page, "an overflow page as a root"));
        }
        Ok(page)
    }

    /// Child `i` of the index page `parent`.
    pub(crate) fn child(&self, parent: &Page, i: usize) -> Result<Arc<Page>> {
        let entry = parent.child(i);
        self.at(
            entry.number,
            entry.hash,
            entry.stamp,
            parent.level() - 1,
            true,
        )
    }

    /// The page a parent (or, `below_root` false, a version) names with
    /// `number`, `hash` and `stamp`, at `level`. A leaf below the root is
    /// never empty (format section 2.7).
    pub(crate) fn at(
        &self,
        number: PageNo,
        hash: Hash,
        stamp: u64,
        level: u8,
        below_root: bool,
    ) -> Result<Arc<Page>> {
        let page = self.read(number, hash)?;
        if let Some(why) = child_fault(&page, level, stamp, below_root) {
            return Err(malformed(&page, why));
        }
        Ok(page)
    }

    /// The node with key `key` in the subtree of `page`.
    pub(crate) fn lookup(&self, mut page: Arc<Page>, key: &[u8]) -> Result<Option<Node>> {
        while page.kind() == PageKind::Index {
            let c = self.separators_below(&page, key, true)?;
            page = self.child(&page, c)?;
        }
        let i = self.items_below(&page, key, false)?;
        if i < page.count() && self.cmp_item(&page, i, key)? == Ordering::Equal {
            return Ok(Some(self.item_node(&page, i)?));
        }
        Ok(None)
    }

    /// The first item at or above `lo` (`None`: the first item) in the
    /// subtree of `page`, which `way` reaches, as a cursor's seek of `lo`
    /// finds it ([`Cursor::position`], [`Cursor::next_leaf`]): in the leaf
    /// where the separators route `lo`, and where that leaf holds nothing
    /// at or above it, in the next leaf, reached by the first child at each
    /// level, as a cursor steps on. So it enters the leaves a cursor's seek
    /// enters, and holds each to the range the pages above it give it
    /// before it uses it ([`Pages::in_range`]). A write's searches of the
    /// pages it has not copied go through here (`tree::write`).
    pub(crate) fn first_from(
        &self,
        page: &Arc<Page>,
        way: Way<'_>,
        lo: Option<&[u8]>,
    ) -> Result<Option<(Arc<Page>, usize)>> {
        if page.kind() == PageKind::Leaf {
            if super::kept(super::Check::WriteRange) {
                self.in_range(way.steps(), page)?;
            }
            let i = match lo {
                Some(lo) => self.items_below(page, lo, false)?,
                None => 0,
            };
            return Ok((i < page.count()).then(|| (page.clone(), i)));
        }
        let c = match lo {
            Some(lo) => self.separators_below(page, lo, true)?,
            None => 0,
        };
        for k in c..page.count() {
            let child = self.child(page, k)?;
            let from = if k == c || !super::kept(super::Check::WriteSeek) {
                lo
            } else {
                None
            };
            if let Some(found) = self.first_from(&child, way.below(page, k), from)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The last item below `hi` (`None`: the last item) in the subtree of
    /// `page`, which `way` reaches, as a backward cursor's seek of `hi`
    /// excluded finds it: [`Pages::first_from`] the other way, the leaves
    /// before reached by the last child at each level.
    pub(crate) fn last_before(
        &self,
        page: &Arc<Page>,
        way: Way<'_>,
        hi: Option<&[u8]>,
    ) -> Result<Option<(Arc<Page>, usize)>> {
        if page.kind() == PageKind::Leaf {
            if super::kept(super::Check::WriteRange) {
                self.in_range(way.steps(), page)?;
            }
            let n = match hi {
                Some(hi) => self.items_below(page, hi, false)?,
                None => page.count(),
            };
            return Ok(n.checked_sub(1).map(|i| (page.clone(), i)));
        }
        let last = match hi {
            Some(hi) => self.separators_below(page, hi, false)?,
            None => page.count() - 1,
        };
        for k in (0..=last).rev() {
            let child = self.child(page, k)?;
            let to = if k == last || !super::kept(super::Check::WriteSeek) {
                hi
            } else {
                None
            };
            if let Some(found) = self.last_before(&child, way.below(page, k), to)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// A found key, whole.
    pub(crate) fn key_at(&self, at: &KeyAt) -> Result<Vec<u8>> {
        match at {
            KeyAt::Bytes(bytes) => Ok(bytes.clone()),
            KeyAt::Item(page, i) => self.item_key(page, *i),
        }
    }

    /// Overflow page `i` of a stored stream of `rest` bytes in `refs`,
    /// checked against what its owner `page` expects.
    fn overflow(&self, refs: Refs<'_>, i: usize, rest: usize, page: &Page) -> Result<Arc<Page>> {
        let (number, hash) = refs.get(i);
        let over = self.read(number, hash)?;
        let below = Below::Overflow {
            len: (rest - i * OVERFLOW_DATA).min(OVERFLOW_DATA),
            by: page.written(),
        };
        if let Some(why) = below.fault(&over) {
            return Err(malformed(&over, why));
        }
        Ok(over)
    }

    /// The first `want` bytes of the part of a spilled stream that is not in
    /// its page: `rest` bytes in the overflow pages `refs` of `page`. Reads
    /// only the pages it needs.
    fn spill(&self, refs: Refs<'_>, rest: usize, want: usize, page: &Page) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(want.min(rest));
        for i in 0..refs.len() {
            if out.len() >= want {
                break;
            }
            out.extend_from_slice(self.overflow(refs, i, rest, page)?.data());
        }
        out.truncate(want);
        Ok(out)
    }

    fn stored_item<'p>(&self, page: &'p Page, i: usize) -> Stored<'p> {
        let item = page.item(i);
        Stored {
            part: item.key_part().0,
            len: item.key_len,
            refs: item.refs,
            rest: (item.key_len + item.value_len).saturating_sub(SPILL_INLINE),
            page,
            broken: "a key that is not an encoded path",
        }
    }

    fn stored_separator<'p>(&self, page: &'p Page, i: usize) -> Result<Stored<'p>> {
        let Some(separator) = page.child(i).separator else {
            return Err(malformed(page, "a first child with a separator"));
        };
        Ok(Stored {
            part: separator.part().0,
            len: separator.len,
            refs: separator.refs,
            rest: separator.len.saturating_sub(SPILL_INLINE),
            page,
            broken: "a separator that begins no path",
        })
    }

    /// How a stored key or separator compares with `key`: the bytes its page
    /// holds first, then its overflow pages one at a time, only while it is
    /// equal to `key` as far as both go. Bytes read from overflow pages are
    /// held to the depth bound as they are read.
    fn cmp_stored(&self, s: Stored<'_>, key: &[u8]) -> Result<Ordering> {
        let mut pos = 0;
        if let Some(order) = cmp_chunk(s.part, key, &mut pos, s.len) {
            return Ok(order);
        }
        let mut depth = Depth::default();
        if !depth.feed(s.part) {
            return Err(malformed(s.page, s.broken));
        }
        for i in 0..s.refs.len() {
            let over = self.overflow(s.refs, i, s.rest, s.page)?;
            let chunk = &over.data()[..over.data().len().min(s.len - pos)];
            if !depth.feed(chunk) {
                return Err(malformed(s.page, s.broken));
            }
            if let Some(order) = cmp_chunk(chunk, key, &mut pos, s.len) {
                return Ok(order);
            }
        }
        Err(malformed(s.page, "a key longer than its overflow pages"))
    }

    /// The start of item `i`'s key through the end of the segment that
    /// starts at byte `from`, reading overflow pages only until that end;
    /// `None` if the key has no segment there.
    pub(crate) fn key_through_segment(
        &self,
        page: &Page,
        i: usize,
        from: usize,
    ) -> Result<Option<Vec<u8>>> {
        let s = self.stored_item(page, i);
        let mut bytes = s.part.to_vec();
        let mut next = 0;
        loop {
            if let Some(end) = key::segment_end(&bytes, from) {
                bytes.truncate(end);
                if !key::well_formed(&bytes, true) {
                    return Err(malformed(page, "a key that is not an encoded path"));
                }
                return Ok(Some(bytes));
            }
            if bytes.len() >= s.len || next >= s.refs.len() {
                return Ok(None);
            }
            let over = self.overflow(s.refs, next, s.rest, page)?;
            let take = over.data().len().min(s.len - bytes.len());
            bytes.extend_from_slice(&over.data()[..take]);
            next += 1;
        }
    }

    /// The whole key of item `i` of a leaf.
    pub(crate) fn item_key(&self, page: &Page, i: usize) -> Result<Vec<u8>> {
        self.key_of(page, &page.item(i))
    }

    /// The whole key of `item`, an item of the leaf `page`.
    fn key_of(&self, page: &Page, item: &ItemView<'_>) -> Result<Vec<u8>> {
        let (part, complete) = item.key_part();
        if complete {
            return Ok(part.to_vec());
        }
        let rest = item.key_len + item.value_len - SPILL_INLINE;
        let tail = self.spill(item.refs, rest, item.key_len - SPILL_INLINE, page)?;
        let mut key = part.to_vec();
        key.extend_from_slice(&tail);
        if !key::well_formed(&key, true) {
            return Err(malformed(page, "a key that is not an encoded path"));
        }
        Ok(key)
    }

    /// The node item `i` of a leaf holds.
    pub(crate) fn item_node(&self, page: &Page, i: usize) -> Result<Node> {
        self.node_of(page, &page.item(i))
    }

    /// The node `item`, an item of the leaf `page`, holds.
    fn node_of(&self, page: &Page, item: &ItemView<'_>) -> Result<Node> {
        let value = match item.value_inline() {
            Some(value) => value.to_vec(),
            None => {
                let rest = item.key_len + item.value_len - SPILL_INLINE;
                let tail = self.spill(item.refs, rest, rest, page)?;
                let mut stream = Vec::with_capacity(item.inline.len() + tail.len());
                stream.extend_from_slice(item.inline);
                stream.extend_from_slice(&tail);
                stream.split_off(item.key_len)
            }
        };
        Ok(Node::from_kind(item.kind, value))
    }

    /// The whole separator of child `i` (at least 1) of an index page.
    pub(crate) fn separator(&self, page: &Page, i: usize) -> Result<Vec<u8>> {
        let s = self.stored_separator(page, i)?;
        let mut out = s.part.to_vec();
        if out.len() < s.len {
            out.extend(self.spill(s.refs, s.rest, s.rest, page)?);
            if !key::separator_ok(&out) {
                return Err(malformed(page, "a separator that begins no path"));
            }
        }
        Ok(out)
    }

    /// How item `i`'s key compares with `key`.
    pub(crate) fn cmp_item(&self, page: &Page, i: usize, key: &[u8]) -> Result<Ordering> {
        self.cmp_stored(self.stored_item(page, i), key)
    }

    /// How item `i`'s key compares with `key` where the page's own bytes
    /// decide it, as [`Pages::cmp_item`] decides it before it reads an
    /// overflow page; `None` when that needs the key's overflow pages.
    /// Reads nothing, so fails nothing.
    pub(crate) fn cmp_known(&self, page: &Page, i: usize, key: &[u8]) -> Option<Ordering> {
        let s = self.stored_item(page, i);
        cmp_chunk(s.part, key, &mut 0, s.len)
    }

    /// How the separator of child `i` compares with `key`.
    pub(crate) fn cmp_separator(&self, page: &Page, i: usize, key: &[u8]) -> Result<Ordering> {
        self.cmp_stored(self.stored_separator(page, i)?, key)
    }

    /// How item `i` of the leaf `leaf` compares with the separator of child
    /// `c` of the index page `index`, by bytes as every comparison here.
    /// A separator its page holds whole is compared as any key is
    /// ([`Pages::cmp_item`]: the item's overflow pages read only while the
    /// two are equal). A spilled one (longer than 4,094 bytes, its first
    /// 1,024 in the page) is decided by the bytes the two pages hold where
    /// those differ, reading nothing; otherwise it is read whole
    /// ([`Pages::separator`]) and compared the same way.
    fn cmp_item_separator(
        &self,
        leaf: &Page,
        i: usize,
        index: &Page,
        c: usize,
    ) -> Result<Ordering> {
        let s = self.stored_separator(index, c)?;
        if s.part.len() == s.len {
            return self.cmp_item(leaf, i, s.part);
        }
        let item = self.stored_item(leaf, i);
        let n = item.part.len().min(s.part.len());
        match item.part[..n].cmp(&s.part[..n]) {
            Ordering::Equal => {}
            order => return Ok(order),
        }
        if n == item.len {
            // The item's whole key starts the longer separator.
            return Ok(Ordering::Less);
        }
        self.cmp_item(leaf, i, &self.separator(index, c)?)
    }

    /// Holds `leaf` to the range the pages on its way from the root give it
    /// (`way`: each index page above it with the child taken there, the
    /// nearest first), as the writer keeps every leaf
    /// (`docs/server-storage-format.md` sections 2.4 and 2.7): at every
    /// level, at or above the separator of the child taken where it has
    /// one, and below the separator of the next child where there is one.
    /// A leaf outside fails as malformed, named. The one check of a leaf's
    /// range: a cursor's entering a leaf ([`Cursor::enter`]), and a
    /// write's (`tree::write`, the way that of the version the write read
    /// the leaf from, [`Way`]; and `tree::diff`).
    ///
    /// Only the leaf's first key is compared with the separators below it
    /// and its last with those above: its other keys lie between the two
    /// when the leaf is in order, as the writer keeps it, and as a leaf
    /// whose bytes prove its keys in order is. Every level is compared,
    /// not only the nearest separator on each side: on a tree the writer
    /// made those are the tightest bounds, the separators of a page lying
    /// within its own range, but a tree read from its pages can hold a leaf
    /// inside its parent's range and outside its grandparent's. Nothing is
    /// compared with a bound a separator stale after deletions gives too
    /// strictly: the first key may lie above the separator below it and
    /// the last key well below the next one. At most two comparisons a
    /// level; none for a root leaf or an empty one (only a root is empty).
    pub(crate) fn in_range<'a>(
        &self,
        way: impl IntoIterator<Item = (&'a Page, usize)>,
        leaf: &Page,
    ) -> Result<()> {
        let Some(last) = leaf.count().checked_sub(1) else {
            return Ok(());
        };
        for (page, c) in way {
            if (c > 0 && self.cmp_item_separator(leaf, 0, page, c)? == Ordering::Less)
                || (c + 1 < page.count()
                    && self.cmp_item_separator(leaf, last, page, c + 1)? != Ordering::Less)
            {
                return Err(malformed(leaf, "a key outside its separators"));
            }
        }
        Ok(())
    }

    /// Whether item `j` of the leaf `leaf` follows item `i` of the leaf
    /// `before` in `direction`: its key above that one's going forward,
    /// below it going backward. The one comparison of two items' order: a
    /// cursor's, on each step its leaf's bytes do not prove
    /// ([`Cursor::advance`]), and the net edits' walk's (`tree::diff`).
    pub(crate) fn follows(
        &self,
        before: &Page,
        i: usize,
        leaf: &Page,
        j: usize,
        direction: Direction,
    ) -> Result<bool> {
        let key = self.key_of(before, &before.item(i))?;
        let onward = match direction {
            Direction::Forward => Ordering::Greater,
            Direction::Backward => Ordering::Less,
        };
        Ok(self.cmp_item(leaf, j, &key)? == onward)
    }

    /// Whether each item of `leaf` follows the one before it going
    /// forward: what [`Pages::follows`] answers for each pair of
    /// neighbours in turn, with every key read once. Each key is built
    /// whole, as a cursor that returns the item builds it, and compared by
    /// bytes with the one built before; `follows` on each pair builds the
    /// earlier key and then reads the later one's overflow pages to compare
    /// it, so every key twice. For a leaf a write copies whose bytes cannot
    /// prove its keys in order (`tree::write`).
    pub(crate) fn in_order(&self, leaf: &Page) -> Result<bool> {
        let mut before: Option<Vec<u8>> = None;
        for i in 0..leaf.count() {
            let key = self.item_key(leaf, i)?;
            if before.is_some_and(|before| key <= before) {
                return Ok(false);
            }
            before = Some(key);
        }
        Ok(true)
    }

    /// How many items of a leaf have a key below `key` (or equal to it).
    pub(crate) fn items_below(&self, page: &Page, key: &[u8], or_equal: bool) -> Result<usize> {
        partition(page.count(), |i| {
            let order = self.cmp_item(page, i, key)?;
            Ok(order == Ordering::Less || (or_equal && order == Ordering::Equal))
        })
    }

    /// How many separators of an index page are below `key` (or equal to
    /// it). With `or_equal`, that is the child whose range holds `key`.
    pub(crate) fn separators_below(
        &self,
        page: &Page,
        key: &[u8],
        or_equal: bool,
    ) -> Result<usize> {
        partition(page.count() - 1, |t| {
            let order = self.cmp_separator(page, t + 1, key)?;
            Ok(order == Ordering::Less || (or_equal && order == Ordering::Equal))
        })
    }
}

/// The first index in `0..n` for which `below` is false; `below` is true for
/// a prefix of the range and false after it.
pub(crate) fn partition(n: usize, mut below: impl FnMut(usize) -> Result<bool>) -> Result<usize> {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if below(mid)? {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

/// A node and its key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub key: Key,
    pub node: Node,
}

/// One version of a tree, for reading. Nothing it returns changes later.
pub struct Tree<'s, S: ?Sized> {
    pub(crate) pages: Pages<'s, S>,
    root: Root,
    top: Arc<Page>,
}

impl<'s, S: PageStore + ?Sized> Tree<'s, S> {
    /// Opens the version `root` names, reading and checking its root page.
    pub fn open(store: &'s S, root: Root) -> Result<Tree<'s, S>> {
        let pages = Pages { store };
        let top = pages.root(root)?;
        Ok(Tree { pages, root, top })
    }

    pub fn root(&self) -> Root {
        self.root
    }

    /// The root hash: it covers the whole tree, its content and its shape,
    /// but no page numbers.
    pub fn hash(&self) -> Hash {
        self.root.hash
    }

    /// The index of the last entry that changed the tree.
    pub fn last_entry(&self) -> u64 {
        self.top.written()
    }

    /// The number of levels of pages, leaves included.
    pub fn height(&self) -> usize {
        usize::from(self.top.level()) + 1
    }

    /// The node at `path`. The empty path is the root, always a list.
    pub fn get<P: AsRef<[u8]>>(&self, path: &[P]) -> Result<Option<Node>> {
        if path.is_empty() {
            return Ok(Some(Node::List));
        }
        self.get_key(&key::encode(path))
    }

    /// The node with the encoded key `key`.
    pub fn get_key(&self, key: &[u8]) -> Result<Option<Node>> {
        self.pages.lookup(self.top.clone(), key)
    }

    /// The nodes whose keys are within `lo` and `hi`, in key order or
    /// against it.
    pub fn range(
        &self,
        lo: Bound<&[u8]>,
        hi: Bound<&[u8]>,
        direction: Direction,
    ) -> Cursor<'_, 's, S> {
        Cursor {
            tree: self,
            lo: lo.map(<[u8]>::to_vec),
            hi: hi.map(<[u8]>::to_vec),
            direction,
            stack: Vec::new(),
            edge: Edge::First,
            state: State::Start,
            searched: false,
        }
    }

    /// The subtree of `path` in depth-first order: the node itself, then
    /// everything under it. For the empty path, every node.
    pub fn walk<P: AsRef<[u8]>>(&self, path: &[P]) -> Cursor<'_, 's, S> {
        let start = key::encode(path);
        let end = key::subtree_end(&start);
        let lo = if path.is_empty() {
            Bound::Unbounded
        } else {
            Bound::Included(start)
        };
        Cursor {
            tree: self,
            lo,
            hi: end.map_or(Bound::Unbounded, Bound::Excluded),
            direction: Direction::Forward,
            stack: Vec::new(),
            edge: Edge::First,
            state: State::Start,
            searched: false,
        }
    }

    /// The children of the node at `path`, from the child with segment
    /// `from` (or the first or last child when unbounded) in `direction`.
    /// Each child is found by a seek, so a child's own subtree is skipped
    /// without being read, and the only value read is the child's own.
    ///
    /// Backward, a child is found from the last key under it. When the
    /// child's own key is longer than the 1,024 bytes a spilled key keeps in
    /// its page, that last key's overflow pages are read as far as the
    /// child's key goes. That, the check of each leaf the listing enters
    /// ([`Cursor::enter`]: its first and last keys against the separators
    /// around it, reading their overflow pages where the bytes in the pages
    /// do not decide), and the comparisons of its seeks, are where a listing
    /// reads pages of keys it does not return (`docs/server-storage-format.md`
    /// section 2.6).
    pub fn children<P: AsRef<[u8]>>(
        &self,
        path: &[P],
        from: Bound<&[u8]>,
        direction: Direction,
    ) -> Children<'_, 's, S> {
        let prefix = key::encode(path);
        let child_key = |segment: &[u8]| {
            let mut k = prefix.clone();
            key::push_segment(&mut k, segment);
            k
        };
        let end = key::subtree_end(&prefix);
        let bound = match (direction, from) {
            (Direction::Forward, Bound::Unbounded) if prefix.is_empty() => Bound::Unbounded,
            (Direction::Forward, Bound::Unbounded) => Bound::Excluded(prefix.clone()),
            (Direction::Forward, Bound::Included(s)) => Bound::Included(child_key(s)),
            (Direction::Forward, Bound::Excluded(s)) => {
                Bound::Included(key::subtree_end(&child_key(s)).unwrap_or_default())
            }
            (Direction::Backward, Bound::Unbounded) => {
                end.clone().map_or(Bound::Unbounded, Bound::Excluded)
            }
            (Direction::Backward, Bound::Included(s)) => {
                Bound::Excluded(key::subtree_end(&child_key(s)).unwrap_or_default())
            }
            (Direction::Backward, Bound::Excluded(s)) => Bound::Excluded(child_key(s)),
        };
        Children {
            tree: self,
            prefix,
            end,
            bound,
            direction,
            done: false,
            cursor: None,
            place: None,
        }
    }

    /// Whether anything at or under `path` changed after entry `entry`
    /// (`docs/server-storage-format.md` section 2.8). Answered from the
    /// stamps index pages hold for their children, reading at most two pages
    /// per level and no leaf. Never false when something changed; it can be
    /// true when only another path in the same leaf changed.
    pub fn changed_since<P: AsRef<[u8]>>(&self, path: &[P], entry: u64) -> Result<bool> {
        if self.top.written() <= entry {
            return Ok(false);
        }
        if path.is_empty() {
            return Ok(true);
        }
        let lo = key::encode(path);
        let hi = key::subtree_end(&lo).unwrap_or_default();
        self.changed_in(&self.top, &lo, &hi, None, None, entry)
    }

    /// Whether a child of `page` that overlaps `[lo, hi)` was written after
    /// `entry`, where `page` was written after `entry` and its own range is
    /// `[start, end)`, each the separator of child `.1` of page `.0`, or
    /// unbounded. Separators are compared, never read whole.
    fn changed_in<'p>(
        &self,
        page: &'p Page,
        lo: &[u8],
        hi: &[u8],
        start: Option<(&'p Page, usize)>,
        end: Option<(&'p Page, usize)>,
        entry: u64,
    ) -> Result<bool> {
        if page.kind() == PageKind::Leaf {
            return Ok(true);
        }
        let first = self.pages.separators_below(page, lo, true)?;
        let last = self.pages.separators_below(page, hi, false)?;
        for c in first..=last {
            if page.child(c).stamp <= entry {
                continue;
            }
            if (c > first && c < last) || page.level() == 1 {
                // A child between two separators inside `[lo, hi)`, or a
                // leaf at one of its ends, written after `entry`: counted
                // as a change, unread (format section 2.8).
                return Ok(true);
            }
            let child_start = if c == 0 { start } else { Some((page, c)) };
            let child_end = if c + 1 < page.count() {
                Some((page, c + 1))
            } else {
                end
            };
            let starts_inside = match child_start {
                Some((p, s)) => self.pages.cmp_separator(p, s, lo)? != Ordering::Less,
                None => false,
            };
            let inside = starts_inside
                && match child_end {
                    Some((p, s)) => self.pages.cmp_separator(p, s, hi)? != Ordering::Greater,
                    None => false,
                };
            if inside {
                return Ok(true);
            }
            let child = self.pages.child(page, c)?;
            if self.changed_in(&child, lo, hi, child_start, child_end, entry)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    /// A new starting bound, sought from where the cursor is
    /// ([`Cursor::seek`]).
    Seek,
    Running,
    Done,
}

/// Nodes of a key range, in key order or against it.
pub struct Cursor<'t, 's, S: ?Sized> {
    tree: &'t Tree<'s, S>,
    lo: Bound<Vec<u8>>,
    hi: Bound<Vec<u8>>,
    direction: Direction,
    /// The pages from the root to the current leaf, with the child (or item)
    /// each is at.
    stack: Vec<(Arc<Page>, usize)>,
    /// What the cursor knows of the current leaf's far edge ([`Edge`]).
    edge: Edge,
    state: State,
    /// Whether the last seek's item was found by its leaf's own search
    /// ([`Cursor::land`]): then it lies past the bound sought, which `step`
    /// checks of an item reached through the next leaf.
    searched: bool,
}

/// Where a cursor stood in one version of a tree: the pages from the root
/// down to a leaf, with the child (or item) it took at each (#767). A
/// cursor of the same version started from it ([`Cursor::starting_at`],
/// [`Children::starting_at`]) seeks its starting bound from these pages, as
/// [`Cursor::seek`] does, rather than from the root, and reads none of
/// them again. Its choices are the ones a descent from the root makes, so
/// it finds what that would. The pages are the version's own, which no
/// later write changes; a place of another version is ignored.
#[derive(Clone)]
pub struct Place {
    root: Root,
    stack: Vec<(Arc<Page>, usize)>,
}

/// Whether every item of a cursor's leaf is within the far bound, as the
/// leaf's last item (first, going backward) is ([`Cursor::within`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    /// The cursor's first step in the leaf: its item is compared alone, so
    /// that a cursor that takes one step compares one item.
    First,
    /// Not compared yet: the leaf's second step compares it.
    Unknown,
    /// Every item of the leaf is within: none is compared alone.
    Within,
    /// Not shown within: each item is compared alone, as it was before
    /// the edge was looked at.
    Past,
}

impl<'t, 's, S: PageStore + ?Sized> Cursor<'t, 's, S> {
    /// Goes to the first item within the starting bound.
    fn position(&mut self) -> Result<bool> {
        let pages = &self.tree.pages;
        let forward = self.direction == Direction::Forward;
        let bound = if forward { &self.lo } else { &self.hi };
        let mut page = self.tree.top.clone();
        self.stack.clear();
        self.edge = Edge::First;
        while page.kind() == PageKind::Index {
            let c = match bound {
                Bound::Unbounded if forward => 0,
                Bound::Unbounded => page.count() - 1,
                Bound::Included(k) => pages.separators_below(&page, k, true)?,
                // Forward: the child that holds `k`. Backward: the last child
                // that starts below `k`.
                Bound::Excluded(k) => pages.separators_below(&page, k, forward)?,
            };
            let child = pages.child(&page, c)?;
            self.stack.push((page, c));
            page = child;
        }
        self.enter(&page)?;
        let n = match bound {
            Bound::Unbounded if forward => 0,
            Bound::Unbounded => page.count(),
            Bound::Included(k) => pages.items_below(&page, k, !forward)?,
            Bound::Excluded(k) => pages.items_below(&page, k, forward)?,
        };
        self.land(page, n)
    }

    /// Checks `leaf`, which the cursor is about to enter below the pages it
    /// holds, against the range they give it ([`Pages::leaf_in_range`]):
    /// a leaf outside it fails the read as malformed (#1180), before
    /// anything of it is given. Every leaf goes onto the cursor's stack
    /// through here, so a leaf it holds has passed; a seek that keeps the
    /// leaf it holds ([`Cursor::reposition`]), with the same pages above
    /// it, does not check it again, and a cursor that stays in its leaf
    /// pays nothing.
    ///
    /// It can read pages of keys the read never gives: the overflow pages
    /// of the leaf's first and last keys, and the whole of a spilled
    /// separator around it, where the bytes the pages hold do not decide a
    /// comparison ([`Pages::cmp_item_separator`]). A fault reading one fails
    /// the read here, before anything of the leaf is given, even when the
    /// read would give none of those keys (a range that ends at the leaf's
    /// first key). A paged read's look past a full page leaves such a page
    /// fault to its next call (`om_server`'s `met_again`), which enters the
    /// same leaf below the same pages and reads it again; the range check's
    /// own failure is malformed and is not left.
    ///
    /// Without it, an item placed in a leaf to the left of the range its
    /// separators give it (the leaves `a, d` and `b, c` under the
    /// separator `b`) is given where the leaf is walked, and a seek past
    /// it, routed by the separators beyond it, finds nothing after it: a
    /// listing, or a walk in pages whose page ends right after it, ends
    /// there without an error, the items after it left out. No step of a
    /// cursor goes back on such a tree, so #1166's checks do not see it.
    fn enter(&self, leaf: &Page) -> Result<()> {
        let way = self.stack.iter().rev().map(|(page, c)| (&**page, *c));
        self.tree.pages.in_range(way, leaf)
    }

    /// Starts the cursor again from `bound` (its low bound going forward,
    /// its high one backward), to be sought from where it is on its next
    /// step rather than from the root ([`Cursor::reposition`]).
    fn seek(&mut self, bound: Bound<Vec<u8>>) {
        match self.direction {
            Direction::Forward => self.lo = bound,
            Direction::Backward => self.hi = bound,
        }
        self.state = State::Seek;
    }

    /// Where the cursor stands, for another cursor of its version to start
    /// from ([`Place`]): `None` unless it holds the whole way from the root
    /// to a leaf, as it does after any step that found an item.
    pub fn place(&self) -> Option<Place> {
        self.holds_leaf().then(|| Place {
            root: self.tree.root,
            stack: self.stack.clone(),
        })
    }

    /// Whether the cursor holds the whole way from the root to a leaf: not
    /// before its first step, after it ran off the tree's end, or after a
    /// read on the way down or into a leaf failed.
    fn holds_leaf(&self) -> bool {
        self.stack.len() == self.tree.height()
            && self
                .stack
                .last()
                .is_some_and(|(page, _)| page.kind() == PageKind::Leaf)
    }

    /// The cursor, its starting bound to be sought from `place` rather than
    /// from the root ([`Place`]); from the root as before when `place` is
    /// `None` or of another version. Call it before the first step.
    pub fn starting_at(mut self, place: Option<Place>) -> Self {
        if self.state != State::Start {
            return self;
        }
        if let Some(place) = place.filter(|place| place.root == self.tree.root) {
            self.stack = place.stack;
            self.state = State::Seek;
        }
        self
    }

    /// Goes to the first item within the starting bound, as
    /// [`Cursor::position`] does, from the pages the cursor holds: from the
    /// root down, each held page is asked the choice `position` would make
    /// for the bound (no page is read), and the cursor descends anew only
    /// below the first whose choice is not the child it holds; when none
    /// is, its leaf is the one a descent reaches. So every choice is the
    /// one `position` makes and the item found is the same, on any tree,
    /// even one whose pages are out of order with their separators (review
    /// of #938: a leaf whose own items straddle the bound is no proof that
    /// the descent reaches it), and the pages kept are not read again.
    fn reposition(&mut self) -> Result<bool> {
        let forward = self.direction == Direction::Forward;
        let bound = if forward { &self.lo } else { &self.hi };
        if matches!(bound, Bound::Unbounded) {
            return self.position();
        }
        // Held pages that do not reach a leaf (a cursor that ran off the
        // end, or one whose read failed on the way, a leaf that failed its
        // range check among them) are no place to seek from.
        if !self.holds_leaf() {
            return self.position();
        }
        let pages = &self.tree.pages;
        // How many of the leaf's items lie before the bound, as `position`
        // counts them at its leaf.
        let below = |page: &Page| match bound {
            Bound::Included(k) => pages.items_below(page, k, !forward),
            Bound::Excluded(k) => pages.items_below(page, k, forward),
            Bound::Unbounded => Ok(0),
        };
        // The deepest page from the root whose choice of child is the one
        // the cursor holds.
        let (key, or_equal) = match bound {
            Bound::Included(k) => (k.as_slice(), true),
            Bound::Excluded(k) => (k.as_slice(), forward),
            Bound::Unbounded => return self.position(),
        };
        let choice = |page: &Page| pages.separators_below(page, key, or_equal);
        // Whether separator `i` is on the bound's near side, as
        // `separators_below` asks of each separator it compares.
        let near = |page: &Page, i: usize| -> Result<bool> {
            let order = pages.cmp_separator(page, i, key)?;
            Ok(order == Ordering::Less || (or_equal && order == Ordering::Equal))
        };
        let levels = self.stack.len() - 1;
        let mut depth = 0;
        let mut changed = None;
        while depth < levels {
            let (page, c) = &self.stack[depth];
            let (page, c) = (&**page, *c);
            // On a page whose separators its bytes prove in order, `near`
            // holds for a first run of them and not after it, and the
            // search's answer is that run's length: child `c` exactly when
            // separator `c` is near (or `c` is the first) and `c + 1` is not
            // (or `c` is the last). Asked only where every separator is in
            // the page, so that neither question can fail where the search
            // would not; any other page is searched.
            let keeps = page.separators_ordered()
                && page.separators_inline()
                && (c == 0 || near(page, c)?)
                && (c + 1 == page.count() || !near(page, c + 1)?);
            let want = if keeps { c } else { choice(page)? };
            if want != c {
                changed = Some(want);
                break;
            }
            depth += 1;
        }
        self.edge = Edge::First;
        let (page, n) = match changed {
            None => {
                // The same leaf as the descent from the root would reach.
                let (leaf, _) = self.stack.pop().expect("a stack with a leaf");
                let n = below(&leaf)?;
                (leaf, n)
            }
            Some(want) => {
                self.stack.truncate(depth + 1);
                let (parent, c) = self.stack.last_mut().expect("the page that chose anew");
                *c = want;
                let parent = parent.clone();
                let mut page = pages.child(&parent, want)?;
                while page.kind() == PageKind::Index {
                    let c = choice(&page)?;
                    let child = pages.child(&page, c)?;
                    self.stack.push((page, c));
                    page = child;
                }
                self.enter(&page)?;
                let n = below(&page)?;
                (page, n)
            }
        };
        self.land(page, n)
    }

    /// Ends a seek at `leaf`, `n` of whose items lie before the starting
    /// bound: at the first after them going forward, the last of them going
    /// backward, or on to the next leaf when there is none.
    fn land(&mut self, leaf: Arc<Page>, n: usize) -> Result<bool> {
        let forward = self.direction == Direction::Forward;
        let count = leaf.count();
        // Found by the leaf's own search, the item is on the bound's far
        // side in any leaf, proven in order or not: the search ends at `n`
        // only after it found item `n` not before the bound (forward), or
        // item `n - 1` before it (backward), by the same comparison.
        if forward {
            self.stack.push((leaf, n));
            if n < count {
                self.searched = true;
                return Ok(true);
            }
        } else if n > 0 {
            self.stack.push((leaf, n - 1));
            self.searched = true;
            return Ok(true);
        } else {
            self.stack.push((leaf, 0));
        }
        self.searched = false;
        self.next_leaf()
    }

    /// Whether the item the cursor is at lies on the far side of its
    /// starting bound (at or after an included bound going forward, after
    /// an excluded one; backward the mirror), compared as the leaf's search
    /// compares (`Pages::cmp_item`).
    fn past_start(&self) -> Result<bool> {
        let forward = self.direction == Direction::Forward;
        let (bound, included) = match if forward { &self.lo } else { &self.hi } {
            Bound::Unbounded => return Ok(true),
            Bound::Included(k) => (k, true),
            Bound::Excluded(k) => (k, false),
        };
        let Some((leaf, i)) = self.at() else {
            return Ok(true);
        };
        let order = self.tree.pages.cmp_item(leaf, i, bound)?;
        let far = if forward {
            Ordering::Greater
        } else {
            Ordering::Less
        };
        Ok(order == far || (included && order == Ordering::Equal))
    }

    /// Moves to the next item.
    ///
    /// The item moved to follows the one moved from, or the step fails as
    /// malformed (#1149): within a leaf whose bytes prove its keys in order
    /// it does by construction, and it is compared within any other leaf
    /// and into the next leaf. On a tree whose leaves are out of order with
    /// their separators the next leaf can begin before the last, and a walk
    /// in pages, each page sought past its last item, would give the same
    /// items again.
    fn advance(&mut self) -> Result<bool> {
        let forward = self.direction == Direction::Forward;
        let next_in_leaf = |leaf: &Page, i: usize| match forward {
            true => (i + 1 < leaf.count()).then_some(i + 1),
            false => i.checked_sub(1),
        };
        // Within a leaf whose bytes prove its keys in order: nothing to
        // compare, nothing kept.
        if let Some((leaf, i)) = self.stack.last_mut() {
            if let Some(next) = next_in_leaf(leaf, *i).filter(|_| leaf.keys_ordered()) {
                *i = next;
                return Ok(true);
            }
        }
        let from = self.stack.last().map(|(leaf, i)| (leaf.clone(), *i));
        let within = match self.stack.last_mut() {
            Some((leaf, i)) => next_in_leaf(leaf, *i).map(|next| *i = next).is_some(),
            None => false,
        };
        if !within && !self.next_leaf()? {
            return Ok(false);
        }
        let (Some((before, i)), Some((leaf, j))) = (from, self.at()) else {
            return Ok(true);
        };
        if !self
            .tree
            .pages
            .follows(&before, i, leaf, j, self.direction)?
        {
            let (page, hash) = self.leaf().unwrap_or_default();
            return Err(fault(page, hash, Fault::Malformed(NOT_FOLLOWING)));
        }
        Ok(true)
    }

    /// Leaves the current leaf for the next one that has items.
    fn next_leaf(&mut self) -> Result<bool> {
        let forward = self.direction == Direction::Forward;
        self.stack.pop();
        self.edge = Edge::First;
        loop {
            let Some((page, c)) = self.stack.last_mut() else {
                return Ok(false);
            };
            if forward && *c + 1 < page.count() {
                *c += 1;
            } else if !forward && *c > 0 {
                *c -= 1;
            } else {
                self.stack.pop();
                continue;
            }
            let (page, c) = (page.clone(), *c);
            let mut child = self.tree.pages.child(&page, c)?;
            loop {
                let count = child.count();
                if child.kind() == PageKind::Index {
                    let edge = if forward { 0 } else { count - 1 };
                    let next = self.tree.pages.child(&child, edge)?;
                    self.stack.push((child, edge));
                    child = next;
                } else {
                    if count > 0 {
                        self.enter(&child)?;
                        let edge = if forward { 0 } else { count - 1 };
                        self.stack.push((child, edge));
                        return Ok(true);
                    }
                    break;
                }
            }
        }
    }

    /// Whether the item the cursor is at is within the far bound. Reads no
    /// more of the item than the comparison with the bound needs.
    ///
    /// On the leaf's second step, if its bytes prove its keys in order
    /// ([`Page::keys_ordered`]), its far edge (last item, first going
    /// backward) is compared with the bound as far as the page's bytes
    /// decide it, reading nothing ([`Pages::cmp_known`]). When they show
    /// the edge within, every item of the leaf is, and each one's own
    /// comparison would have been decided by the page's bytes as well: an
    /// item whose comparison needs its overflow pages has known bytes that
    /// start the bound, and the next item, past it where the page's bytes
    /// show it, then lies past the bound, and so would the edge. So no
    /// item's comparison is left out that could read a page or fail, and
    /// the walk gives what comparing each item gives, its errors included.
    /// Otherwise each item is compared alone.
    fn within(&mut self) -> Result<bool> {
        let Some((leaf, i)) = self.stack.last() else {
            return Ok(false);
        };
        let far = match self.direction {
            Direction::Forward => &self.hi,
            Direction::Backward => &self.lo,
        };
        let (Bound::Included(key) | Bound::Excluded(key)) = far else {
            return Ok(true);
        };
        let inside = |order: Ordering| match (self.direction, far) {
            (Direction::Forward, Bound::Included(_)) => order != Ordering::Greater,
            (Direction::Forward, _) => order == Ordering::Less,
            (Direction::Backward, Bound::Included(_)) => order != Ordering::Less,
            (Direction::Backward, _) => order == Ordering::Greater,
        };
        let pages = &self.tree.pages;
        let edge = match self.edge {
            Edge::First => Edge::Unknown,
            Edge::Unknown if leaf.keys_ordered() => {
                let at = match self.direction {
                    Direction::Forward => leaf.count().saturating_sub(1),
                    Direction::Backward => 0,
                };
                match pages.cmp_known(leaf, at, key) {
                    Some(order) if inside(order) => Edge::Within,
                    _ => Edge::Past,
                }
            }
            Edge::Unknown => Edge::Past,
            known => known,
        };
        let within = edge == Edge::Within || inside(pages.cmp_item(leaf, *i, key)?);
        self.edge = edge;
        Ok(within)
    }

    /// Moves to the next item within the bounds, without reading its
    /// value: whether there is one, at the cursor's place ([`Cursor::at`]).
    ///
    /// The first item after a seek, from the root or from held pages, lies
    /// on the far side of the bound sought, or the step fails as malformed
    /// (#998, #1149): on a tree whose leaves are out of order with their
    /// separators the seek can come back before its bound. A listing seeks
    /// each child past the one before it, and a walk in pages each page past
    /// its last item, so their keys only move on, and they end.
    fn step(&mut self) -> Result<bool> {
        let sought = matches!(self.state, State::Start | State::Seek);
        let moved = match self.state {
            State::Done => return Ok(false),
            State::Start => self.position(),
            State::Seek => self.reposition(),
            State::Running => self.advance(),
        };
        self.state = State::Running;
        let at = match moved {
            Ok(true) if sought && !self.searched => match self.past_start() {
                Ok(true) => self.within(),
                Ok(false) => {
                    let (page, hash) = self.leaf().unwrap_or_default();
                    let why = Fault::Malformed("an item before the bound it was sought from");
                    Err(fault(page, hash, why))
                }
                Err(e) => Err(e),
            },
            Ok(true) => self.within(),
            Ok(false) => Ok(false),
            Err(e) => Err(e),
        };
        if !matches!(at, Ok(true)) {
            self.state = State::Done;
        }
        at
    }

    /// The leaf the cursor is in and its place there, lent: after a step
    /// that found an item, that item's.
    fn at(&self) -> Option<(&Page, usize)> {
        self.stack.last().map(|(leaf, i)| (&**leaf, *i))
    }

    /// The leaf the cursor is in, to name in an error.
    fn leaf(&self) -> Option<(PageNo, Hash)> {
        self.stack
            .last()
            .map(|(page, _)| (page.number(), page.hash()))
    }
}

impl<'t, 's, S: PageStore + ?Sized> Cursor<'t, 's, S> {
    /// The next item, as [`Iterator::next`] gives it, but with its key lent
    /// to `f` rather than given: from its page when the page holds the key
    /// whole (a key of up to the 1,024 bytes a spilled item keeps in its
    /// page), else read whole first. For a reader that needs only part of
    /// each key, or a copy into its own buffer.
    pub fn next_lent<T>(&mut self, f: impl FnOnce(&[u8], Node) -> T) -> Option<Result<T>> {
        let item = self.step().and_then(|found| {
            let Some((leaf, i)) = self.at().filter(|_| found) else {
                return Ok(None);
            };
            let pages = &self.tree.pages;
            let item = leaf.item(i);
            // The key before the value, as [`Iterator::next`] reads them: a
            // key that breaks the format is the error, before any page of
            // the value is read.
            let whole;
            let key = match item.key_part() {
                (key, true) => key,
                (_, false) => {
                    whole = pages.key_of(leaf, &item)?;
                    whole.as_slice()
                }
            };
            let node = pages.node_of(leaf, &item)?;
            Ok(Some(f(key, node)))
        });
        if item.is_err() {
            self.state = State::Done;
        }
        item.transpose()
    }
}

impl<'t, 's, S: PageStore + ?Sized> Iterator for Cursor<'t, 's, S> {
    type Item = Result<Item>;

    fn next(&mut self) -> Option<Result<Item>> {
        let item = self.step().and_then(|found| {
            let Some((leaf, i)) = self.at().filter(|_| found) else {
                return Ok(None);
            };
            let pages = &self.tree.pages;
            let item = leaf.item(i);
            Ok(Some(Item {
                key: Key(pages.key_of(leaf, &item)?),
                node: pages.node_of(leaf, &item)?,
            }))
        });
        if item.is_err() {
            self.state = State::Done;
        }
        item.transpose()
    }
}

/// The children of one node: each child's segment and node. Each child is
/// found by a seek past the one before it, from where the cursor that found
/// that one is ([`Cursor::seek`]): within the same leaf, or from the
/// deepest page that still holds the next child, never from the root again
/// (#767). The cursor holds pages of the one version its tree is, which no
/// later write changes.
pub struct Children<'t, 's, S: ?Sized> {
    tree: &'t Tree<'s, S>,
    prefix: Vec<u8>,
    end: Option<Vec<u8>>,
    bound: Bound<Vec<u8>>,
    direction: Direction,
    done: bool,
    cursor: Option<Cursor<'t, 's, S>>,
    /// Where the cursor is to start from ([`Children::starting_at`]).
    place: Option<Place>,
}

impl<'t, 's, S: PageStore + ?Sized> Children<'t, 's, S> {
    /// The listing, its first child to be sought from `place` rather than
    /// from the root ([`Cursor::starting_at`]).
    pub fn starting_at(mut self, place: Option<Place>) -> Self {
        self.place = place;
        self
    }

    /// Where the listing stands, for a later cursor of its version to start
    /// from ([`Cursor::place`]): after a child, at that child's own node, or
    /// past it where the listing went on to the next.
    pub fn place(&self) -> Option<Place> {
        self.cursor.as_ref().and_then(Cursor::place)
    }

    /// Whether another child follows the last one given, without reading
    /// it: a page's look past its last child, which asks no more than
    /// that. It makes the seek the next child's read starts with, from the
    /// same bound, held to the same checks of order ([`Cursor::step`]: an
    /// item that lies before the bound sought fails as malformed), and
    /// reads only the pages and key bytes that seek's comparisons need:
    /// not the child's key whole, not its value, and backward not its own
    /// node either. So a value that cannot be read, or a node without its
    /// parent, does not fail it; the read of that child meets them. The
    /// listing can go on after it, from the same bound.
    pub fn more(&mut self) -> Result<bool> {
        if self.done {
            return Ok(false);
        }
        let found = self.seek_next();
        if found.is_err() {
            self.done = true;
        }
        found
    }

    /// Seeks the first item past the listing's bound, from where its
    /// cursor is, or with a new cursor for the first child: whether there
    /// is one within the listing's range, at the cursor's place. Only keys
    /// are read on the way.
    fn seek_next(&mut self) -> Result<bool> {
        let forward = self.direction == Direction::Forward;
        let below = Bound::Excluded(self.prefix.as_slice());
        let lower = if self.prefix.is_empty() {
            Bound::Unbounded
        } else {
            below
        };
        let upper = self
            .end
            .as_deref()
            .map_or(Bound::Unbounded, Bound::Excluded);
        let tree = self.tree;
        let cursor = match &mut self.cursor {
            Some(cursor) => {
                cursor.seek(self.bound.clone());
                cursor
            }
            None => {
                let bound = self.bound.as_ref().map(Vec::as_slice);
                let cursor = if forward {
                    tree.range(bound, upper, Direction::Forward)
                } else {
                    tree.range(lower, bound, Direction::Backward)
                };
                self.cursor.insert(cursor.starting_at(self.place.take()))
            }
        };
        cursor.step()
    }

    fn step(&mut self) -> Result<Option<(Vec<u8>, Node)>> {
        let forward = self.direction == Direction::Forward;
        // Only keys are read on the way: the node read is the child's own.
        let found = self.seek_next()?;
        let Some(cursor) = self.cursor.as_mut() else {
            return Ok(None);
        };
        let Some((leaf, i)) = cursor.at().filter(|_| found) else {
            return Ok(None);
        };
        let orphan = |cursor: &Cursor<'t, 's, S>| {
            let (page, hash) = cursor.leaf().unwrap_or_default();
            fault(page, hash, Fault::Malformed("a node without its parent"))
        };
        let pages = &self.tree.pages;
        let item = leaf.item(i);
        // The child's key: the found key through the end of its first
        // segment after the parent's. The page holds that unless the
        // child's own key is longer than the 1,024 bytes a spilled key keeps
        // in its page; then the found key's overflow pages are read as far
        // as the child's key goes, and no further.
        let Some(child_key) = pages.key_through_segment(leaf, i, self.prefix.len())? else {
            return Err(orphan(cursor));
        };
        let own = child_key.len() == item.key_len;
        let node = if own {
            pages.item_node(leaf, i)?
        } else if forward {
            // The child sorts before everything under it.
            return Err(orphan(cursor));
        } else {
            // Backward the child is found from the last key under it, and
            // its own node, before them, is sought from there.
            cursor.seek(Bound::Included(child_key.clone()));
            let found = cursor.step()?;
            match cursor.at().filter(|_| found) {
                Some((leaf, i)) if pages.cmp_item(leaf, i, &child_key)? == Ordering::Equal => {
                    pages.item_node(leaf, i)?
                }
                _ => return Err(orphan(cursor)),
            }
        };
        let child_key = child_key.as_slice();
        let segment = key::decode_last(&child_key[self.prefix.len()..]).unwrap_or_default();
        self.bound = if forward {
            Bound::Included(key::subtree_end(child_key).unwrap_or_default())
        } else {
            Bound::Excluded(child_key.to_vec())
        };
        Ok(Some((segment, node)))
    }
}

impl<'t, 's, S: PageStore + ?Sized> Iterator for Children<'t, 's, S> {
    type Item = Result<(Vec<u8>, Node)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let step = self.step().transpose();
        if !matches!(step, Some(Ok(_))) {
            self.done = true;
        }
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::{Builder, EntryPages, MemStore, Numbering, PageFault, KIND_VALUE};
    use crate::tree::{check, Edit};

    /// Applies an entry in a unit of its own, committed.
    fn apply(store: &MemStore, root: Root, entry: u64, edits: &[Edit]) -> Result<Root> {
        let mut unit = store.begin()?;
        let new = crate::tree::apply(store, &mut unit, Some(root), entry, edits)?;
        unit.commit()?;
        Ok(new)
    }

    /// A page store that counts the pages read from it.
    struct Counting<'s> {
        inner: &'s MemStore,
        reads: std::cell::Cell<usize>,
    }

    impl PageStore for Counting<'_> {
        type Entry<'a>
            = crate::page::MemEntry<'a>
        where
            Self: 'a;

        fn read(&self, number: PageNo, hash: &Hash) -> std::result::Result<Arc<Page>, Fault> {
            self.reads.set(self.reads.get() + 1);
            self.inner.read(number, hash)
        }

        fn trees(&self) -> Vec<(crate::page::TreeName, Root)> {
            self.inner.trees()
        }

        fn root(&self, name: &crate::page::TreeName) -> Option<Root> {
            self.inner.root(name)
        }

        fn begin(&self) -> std::result::Result<Self::Entry<'_>, crate::page::StoreError> {
            self.inner.begin()
        }
    }

    /// A tree whose node `t` has `count` children, each with three leaves
    /// of 40 bytes below it, over many leaf pages; its root, and the
    /// children's segments in order.
    fn wide(store: &MemStore, count: u32) -> (Root, Vec<Vec<u8>>) {
        let mut unit = store.begin().unwrap();
        let mut root = crate::tree::apply(
            store,
            &mut unit,
            None,
            1,
            &[Edit::list(vec![b"t".to_vec()])],
        )
        .unwrap();
        unit.commit().unwrap();
        let segments: Vec<Vec<u8>> = (0..count).map(|n| n.to_be_bytes().to_vec()).collect();
        for (n, batch) in segments.chunks(250).enumerate() {
            let mut edits = Vec::new();
            for segment in batch {
                edits.push(Edit::list(vec![b"t".to_vec(), segment.clone()]));
                for leaf in [1u8, 2, 3] {
                    edits.push(Edit::leaf(
                        vec![b"t".to_vec(), segment.clone(), vec![leaf]],
                        vec![leaf; 40],
                    ));
                }
            }
            root = apply(store, root, 2 + n as u64, &edits).unwrap();
        }
        (root, segments)
    }

    /// A listing of a node's children finds each from where the cursor
    /// that found the one before it is (#767), never from the root again:
    /// over 2,000 children of four nodes each, on many leaves, a listing in
    /// either direction reads no more pages than a walk of the node's
    /// subtree does (and a page per level for each child, as a seek from
    /// the root, would be far more), and gives each child once, in order.
    #[test]
    fn a_listing_reads_no_more_pages_than_a_walk() {
        let store = MemStore::new(Numbering::Sequential);
        let (root, segments) = wide(&store, 2_000);
        let counting = Counting {
            inner: &store,
            reads: std::cell::Cell::new(0),
        };
        let tree = Tree::open(&counting, root).unwrap();
        assert!(tree.height() >= 2, "{}", tree.height());
        let t = [b"t".to_vec()];
        let read = |run: &mut dyn FnMut()| {
            counting.reads.set(0);
            run();
            counting.reads.get()
        };
        let walk = read(&mut || assert_eq!(tree.walk(&t).count(), 1 + 4 * segments.len()));
        assert!(walk > 20, "{walk} pages: the tree should span many leaves");
        for direction in [Direction::Forward, Direction::Backward] {
            let mut listed = Vec::new();
            let pages = read(&mut || {
                listed = tree
                    .children(&t, Bound::Unbounded, direction)
                    .map(|child| child.unwrap().0)
                    .collect();
            });
            let mut expected = segments.clone();
            if direction == Direction::Backward {
                expected.reverse();
            }
            assert_eq!(listed, expected, "{direction:?}");
            assert!(
                pages <= walk + tree.height(),
                "{direction:?}: {pages} pages, a walk {walk}"
            );
        }
    }

    /// The place a listing keeps is in the version its tree is, whose pages
    /// no write changes: writes that split and merge the leaves under the
    /// listed node (new versions) while a listing of the old one runs leave
    /// what it gives that version's children, as a listing started afresh
    /// gives them.
    #[test]
    fn a_listing_keeps_to_its_version_while_writes_split_and_merge_its_leaves() {
        let store = MemStore::new(Numbering::Sequential);
        let (old, segments) = wide(&store, 1_000);
        let tree = Tree::open(&store, old).unwrap();
        let t = [b"t".to_vec()];
        let mut listing = tree.children(&t, Bound::Unbounded, Direction::Forward);
        let mut listed: Vec<Vec<u8>> = (&mut listing).take(300).map(|c| c.unwrap().0).collect();
        // Splits: many children inserted among those still to come; merges:
        // many of them deleted.
        let mut edits = Vec::new();
        for n in 300..700u32 {
            let between = [&n.to_be_bytes()[..], &[0x80]].concat();
            edits.push(Edit::leaf(vec![b"t".to_vec(), between], vec![7; 200]));
        }
        let mut newer = apply(&store, old, 100, &edits).unwrap();
        let deletes: Vec<Edit> = (700..1_000u32)
            .map(|n| Edit::Delete {
                path: vec![b"t".to_vec(), n.to_be_bytes().to_vec()],
            })
            .collect();
        newer = apply(&store, newer, 101, &deletes).unwrap();
        assert_ne!(newer, old);
        listed.extend(listing.map(|c| c.unwrap().0));
        assert_eq!(listed, segments);
        let fresh: Vec<Vec<u8>> = Tree::open(&store, old)
            .unwrap()
            .children(&t, Bound::Unbounded, Direction::Forward)
            .map(|c| c.unwrap().0)
            .collect();
        assert_eq!(fresh, segments);
    }

    /// A cursor started from a place ([`Place`]) finds what one started
    /// from the root finds, whatever the place: in any leaf of the version,
    /// at a child's own node or inside its subtree, left by a cursor that
    /// ran past its far bound, none, or another version's (ignored); for
    /// bounds at, just past, before and beyond the keys, each kind, in both
    /// directions.
    #[test]
    fn a_cursor_from_any_place_finds_what_one_from_the_root_finds() {
        let store = MemStore::new(Numbering::Sequential);
        let (root, segments) = wide(&store, 600);
        let tree = Tree::open(&store, root).unwrap();
        assert!(tree.height() >= 2, "{}", tree.height());
        let t = b"t".to_vec();
        let child = |s: &Vec<u8>| key::encode(&[t.clone(), s.clone()]);
        let mut places = vec![None];
        for s in segments.iter().step_by(37) {
            let mut walk = tree.walk(&[t.clone(), s.clone()]);
            for _ in 0..3 {
                walk.next().unwrap().unwrap();
                places.push(walk.place());
            }
        }
        let mut past = tree.range(
            Bound::Unbounded,
            Bound::Excluded(&child(&segments[300])),
            Direction::Forward,
        );
        while past.next().is_some() {}
        places.push(past.place());
        let other = apply(
            &store,
            root,
            100,
            &[Edit::leaf(vec![t.clone(), b"\x00".to_vec()], vec![1; 10])],
        )
        .unwrap();
        let other = Tree::open(&store, other).unwrap();
        let mut walk = other.walk(std::slice::from_ref(&t));
        walk.nth(700).unwrap().unwrap();
        places.push(walk.place());
        assert!(places.iter().filter(|p| p.is_some()).count() > 40);
        let mut bounds = vec![
            Vec::new(),
            key::encode(std::slice::from_ref(&t)),
            vec![0xff; 3],
        ];
        for s in segments.iter().step_by(7) {
            let at = child(s);
            let mut past = at.clone();
            past.push(0);
            let mut before = at.clone();
            before.pop();
            bounds.extend([at, past, before]);
        }
        for place in &places {
            for k in &bounds {
                for bound in [Bound::Included(k.as_slice()), Bound::Excluded(k.as_slice())] {
                    for direction in [Direction::Forward, Direction::Backward] {
                        let (lo, hi) = match direction {
                            Direction::Forward => (bound, Bound::Unbounded),
                            Direction::Backward => (Bound::Unbounded, bound),
                        };
                        let first = |cursor: Cursor<'_, '_, MemStore>| -> Vec<Item> {
                            cursor.take(3).map(Result::unwrap).collect()
                        };
                        let from_root = first(tree.range(lo, hi, direction));
                        let from_place =
                            first(tree.range(lo, hi, direction).starting_at(place.clone()));
                        assert_eq!(from_place, from_root, "{bound:?} {direction:?}");
                    }
                }
            }
        }
    }

    /// Re-check of #697: an empty leaf below the root, which these rules
    /// never make, is refused by every read that reaches it. An edit that
    /// does not reach it keeps it; `check` finds it.
    #[test]
    fn an_empty_leaf_below_the_root_is_refused_when_reached() {
        let store = MemStore::new(Numbering::Sequential);
        let mut out = store.begin().unwrap();
        let mut write = |builder: Builder| {
            let number = out.allocate().unwrap();
            let page = builder.finish(number).unwrap();
            let r = (number, page.hash());
            out.write(Arc::new(page)).unwrap();
            r
        };
        let empty = write(Builder::new(PageKind::Leaf, 0, 1));
        let mut leaf = Builder::new(PageKind::Leaf, 0, 1);
        leaf.item(crate::page::KIND_LIST, 3, 0, b"b\x00\x01", &[]);
        let full = write(leaf);
        let mut index = Builder::new(PageKind::Index, 1, 1);
        index.child(empty.0, &empty.1, 1, None);
        index.child(full.0, &full.1, 1, Some((1, b"b", &[])));
        let top = write(index);
        out.commit().unwrap();
        let root = Root {
            page: top.0,
            hash: top.1,
        };
        let named = |e: Error| matches!(e, Error::Page(f) if f.page == empty.0);
        let tree = Tree::open(&store, root).unwrap();
        assert!(named(
            tree.walk::<Vec<u8>>(&[]).find_map(|i| i.err()).unwrap()
        ));
        assert_eq!(tree.get(&[b"b".to_vec()]).unwrap(), Some(Node::List));
        assert!(named(
            apply(&store, root, 2, &[Edit::list(vec![b"a".to_vec()])]).unwrap_err()
        ));
        let kept = apply(&store, root, 2, &[Edit::list(vec![b"c".to_vec()])]).unwrap();
        assert!(named(check(&store, kept).unwrap_err()));
    }

    /// Final re-check of #697: a spilled separator is held to the depth bound
    /// by a comparison that reads it, not only when it is read whole.
    #[test]
    fn a_separator_too_deep_is_found_while_compared() {
        let mut sep = vec![0x61u8; 4096];
        sep.extend(b"\x00\x01".repeat(65));
        let store = MemStore::new(Numbering::Sequential);
        let mut out = store.begin().unwrap();
        let number = out.allocate().unwrap();
        let mut over = Builder::new(PageKind::Overflow, 0, 1);
        over.data(&sep[crate::page::SPILL_INLINE..]);
        let over = over.finish(number).unwrap();
        let refs = [(number, over.hash())];
        out.write(Arc::new(over)).unwrap();
        out.commit().unwrap();
        let mut index = Builder::new(PageKind::Index, 1, 1);
        index.child(100, &Hash([1; 32]), 1, None);
        let inline = &sep[..crate::page::SPILL_INLINE];
        index.child(101, &Hash([2; 32]), 1, Some((sep.len(), inline, &refs)));
        let index = index.finish(99).unwrap();
        let pages = Pages { store: &store };
        let mut key = vec![0x61u8; 4096];
        key.extend(b"\x00\x01");
        let err = pages.cmp_separator(&index, 1, &key).unwrap_err();
        assert_eq!(
            err,
            fault(
                99,
                index.hash(),
                Fault::Malformed("a separator that begins no path")
            )
        );
        // Decided by the bytes its page holds, it is not read at all.
        assert_eq!(
            pages.cmp_separator(&index, 1, b"b").unwrap(),
            Ordering::Less
        );
    }

    /// What a walk gives: its items' keys and nodes, ending at an error.
    type Walked = Vec<Result<(Vec<u8>, Node)>>;

    /// What a walk of a one-leaf tree gives when each item is compared with
    /// the far bound before it is given, key before value, ending at the
    /// first item past the bound or the first error: the cursor's
    /// reference ([`Cursor::within`]).
    fn compared_each(
        store: &MemStore,
        root: Root,
        far: Bound<&[u8]>,
        direction: Direction,
    ) -> Walked {
        let pages = Pages { store };
        let leaf = pages.root(root).unwrap();
        let order: Vec<usize> = match direction {
            Direction::Forward => (0..leaf.count()).collect(),
            Direction::Backward => (0..leaf.count()).rev().collect(),
        };
        let mut out = Vec::new();
        for i in order {
            let inside = match far {
                Bound::Unbounded => Ok(true),
                Bound::Included(k) | Bound::Excluded(k) => {
                    pages.cmp_item(&leaf, i, k).map(|o| match (direction, far) {
                        (Direction::Forward, Bound::Included(_)) => o != Ordering::Greater,
                        (Direction::Forward, _) => o == Ordering::Less,
                        (Direction::Backward, Bound::Included(_)) => o != Ordering::Less,
                        (Direction::Backward, _) => o == Ordering::Greater,
                    })
                }
            };
            let item = inside.and_then(|inside| {
                inside
                    .then(|| Ok((pages.item_key(&leaf, i)?, pages.item_node(&leaf, i)?)))
                    .transpose()
            });
            match item {
                Ok(Some(item)) => out.push(Ok(item)),
                Ok(None) => break,
                Err(e) => {
                    out.push(Err(e));
                    break;
                }
            }
        }
        out
    }

    /// The same walk through the cursor, as items and lent.
    fn walked(
        store: &MemStore,
        root: Root,
        far: Bound<&[u8]>,
        direction: Direction,
    ) -> [Walked; 2] {
        let tree = Tree::open(store, root).unwrap();
        let (lo, hi) = match direction {
            Direction::Forward => (Bound::Unbounded, far),
            Direction::Backward => (far, Bound::Unbounded),
        };
        let items = tree
            .range(lo, hi, direction)
            .map(|item| item.map(|item| (item.key.0, item.node)))
            .collect();
        let mut cursor = tree.range(lo, hi, direction);
        let mut lent = Vec::new();
        while let Some(item) = cursor.next_lent(|key, node| (key.to_vec(), node)) {
            lent.push(item);
        }
        [items, lent]
    }

    /// The key of the one-segment path `segment`.
    fn key_of_segment(segment: &[u8]) -> Vec<u8> {
        key::encode(&[segment])
    }

    /// A segment that starts with 1,200 bytes `p`, so that its key's first
    /// 1,024 bytes, all that a spilled item keeps in its page, are the
    /// same for every such segment, then `tail`.
    fn long(tail: &[u8]) -> Vec<u8> {
        [&[b'p'; 1200][..], tail].concat()
    }

    /// Review of #769, rule 4: a leaf can hold, in an order its parse
    /// accepts, keys that its bytes cannot order (two spilled keys with the
    /// same first 1,024 bytes, or a spilled key before a longer whole key
    /// that starts with those bytes) and that are out of order. A cursor
    /// that took the leaf's far edge as a bound for every item gave items
    /// past the bound; it gives what comparing each item gives, in both
    /// directions.
    #[test]
    fn a_leaf_whose_bytes_do_not_order_it_is_compared_item_by_item() {
        let spilled = |tail: &[u8]| (KIND_VALUE, key_of_segment(&long(tail)), vec![7; 3000]);
        let whole = |tail: &[u8]| (KIND_VALUE, key_of_segment(&long(tail)), vec![7; 10]);
        let short = |s: &[u8]| (KIND_VALUE, key_of_segment(s), vec![7; 10]);
        let cases = [
            // Forward, bound between the tails: the second item is past it.
            (
                vec![short(b"a"), spilled(b"z"), whole(b"c")],
                b"m",
                Direction::Forward,
            ),
            (
                vec![short(b"a"), spilled(b"z"), spilled(b"c")],
                b"m",
                Direction::Forward,
            ),
            // Backward, the same mirrored.
            (
                vec![whole(b"m"), spilled(b"a"), short(b"q")],
                b"f",
                Direction::Backward,
            ),
            (
                vec![spilled(b"m"), spilled(b"a"), short(b"q")],
                b"f",
                Direction::Backward,
            ),
        ];
        for (n, (items, tail, direction)) in cases.into_iter().enumerate() {
            let store = MemStore::new(Numbering::Sequential);
            let root = crate::tree::built::tree(&store, &[items], &[]).root;
            assert!(!Pages { store: &store }.root(root).unwrap().keys_ordered());
            let bound = key_of_segment(&long(tail));
            for far in [Bound::Included(&bound[..]), Bound::Excluded(&bound[..])] {
                let expected = compared_each(&store, root, far, direction);
                assert_eq!(expected.len(), 1, "case {n}: one item before the bound");
                for got in walked(&store, root, far, direction) {
                    assert_eq!(got, expected, "case {n}, {far:?}");
                }
            }
        }
    }

    /// The key of the one-segment path `spilling(tail)`.
    fn spilled_key(tail: u8) -> Vec<u8> {
        key_of_segment(&spilling(tail))
    }

    /// The tree of the review of #938 as a read can still enter it since
    /// #1180, written page by page: a first leaf `a, z, a/c` and a second
    /// `n, o`, under the separator `a` followed by the byte `d` (the start
    /// of the path `a/d…`), each segment `a`, `z`, `n` and `o` a `spilling`
    /// one (4,200 bytes `p`, then the letter). Every key spills, so the
    /// first leaf's bytes cannot prove its order: its first key `a` and its
    /// last `a/c` lie below the separator, as the range check asks, and `z`,
    /// between them, does not. A seek past `a` or to `n`, from the root,
    /// goes to the second leaf; the first leaf's own items straddle either
    /// bound. (The reviewer's tree, leaves `a, z` and `n, o` under `m`, now
    /// fails every read that enters its first leaf, whose last key lies
    /// past `m`.)
    fn straddling(store: &MemStore) -> Root {
        use crate::tree::built::{shaped, Shape};
        let item = |key: Vec<u8>| (KIND_VALUE, key, vec![7; 10]);
        let a = spilled_key(b'a');
        let below_a = key::encode(&[spilling(b'a'), b"c".to_vec()]);
        let mut separator = a.clone();
        separator.push(b'd');
        let first = vec![item(a), item(spilled_key(b'z')), item(below_a)];
        let second = vec![item(spilled_key(b'n')), item(spilled_key(b'o'))];
        shaped(
            store,
            &Shape::Index(
                vec![Shape::Leaf(first), Shape::Leaf(second)],
                vec![separator],
            ),
        )
    }

    /// Review of #938 (#767): a tree whose pages each pass their own checks
    /// although its keys are out of order across them (`straddling`). A
    /// cursor that holds the first leaf and seeks `n`, as a listing seeks
    /// its next child, gives what a cursor from the root gives, in both
    /// directions, though the leaf's own items straddle the bound; and a
    /// listing gives the children that seeking each from the root gives,
    /// though the first leaf straddles the bound past `a` too. On such a
    /// tree a read can go back, where it fails (#998, #1149), so the first
    /// items are compared, errors included. With every held page trusted
    /// (#938's fault), the held cursor seeking `n` forward gave `z`, then
    /// failed stepping back to `a/c`, where the root gives `n, o`.
    #[test]
    fn a_seek_from_a_held_leaf_gives_what_the_root_gives_on_a_tree_out_of_order() {
        let store = MemStore::new(Numbering::Sequential);
        let tree = Tree::open(&store, straddling(&store)).unwrap();
        assert_eq!(tree.height(), 2);
        let first_leaf = Pages { store: &store }
            .child(&Pages { store: &store }.root(tree.root()).unwrap(), 0)
            .unwrap();
        assert!(!first_leaf.keys_ordered());
        let (a, n) = (spilled_key(b'a'), spilled_key(b'n'));
        for direction in [Direction::Forward, Direction::Backward] {
            for bound in [Bound::Included(n.clone()), Bound::Excluded(n.clone())] {
                // In the first leaf, at `a`: forward its first item, backward
                // sought from `a` itself, which the separator sends there.
                let mut held = match direction {
                    Direction::Forward => tree.range(Bound::Unbounded, Bound::Unbounded, direction),
                    Direction::Backward => {
                        tree.range(Bound::Unbounded, Bound::Included(&a), direction)
                    }
                };
                let last = held.next().unwrap().unwrap();
                assert_eq!(last.key.as_bytes(), a);
                held.seek(bound.clone());
                let from_held = firsts(&mut held);
                let start = bound.as_ref().map(Vec::as_slice);
                let (lo, hi) = match direction {
                    Direction::Forward => (start, Bound::Unbounded),
                    Direction::Backward => (Bound::Unbounded, start),
                };
                let from_root = firsts(&mut tree.range(lo, hi, direction));
                if matches!(bound, Bound::Included(_)) {
                    assert_eq!(from_root[0].as_deref(), Ok(&n[..]), "{direction:?}");
                }
                assert_eq!(from_held, from_root, "{direction:?} {bound:?}");
            }
        }
        // A listing: each child sought from where the one before was found,
        // against each sought from the root, as a listing did before #767.
        let root: [&[u8]; 0] = [];
        let segment =
            |child: Result<(Vec<u8>, Node)>| child.map(|c| c.0).map_err(|e| format!("{e:?}"));
        let listed: Firsts = tree
            .children(&root, Bound::Unbounded, Direction::Forward)
            .take(4)
            .map(segment)
            .collect();
        let mut sought: Firsts = Vec::new();
        let mut from = Bound::Unbounded;
        while sought.len() < 4 {
            let start = from.as_ref().map(Vec::as_slice);
            let Some(child) = tree.children(&root, start, Direction::Forward).next() else {
                break;
            };
            let child = segment(child);
            if let Ok(s) = &child {
                from = Bound::Excluded(s.clone());
            }
            let failed = child.is_err();
            sought.push(child);
            if failed {
                break;
            }
        }
        assert_eq!(listed[..2], [Ok(spilling(b'a')), Ok(spilling(b'n'))]);
        assert_eq!(listed, sought);
    }

    /// Review of #938, the reviewer's case through a place: on the
    /// `straddling` tree, a new cursor started from the place a cursor left
    /// after `a`, with the bound `n`, and a listing started there from the
    /// child `n`, give what the same reads from the root give, in both
    /// directions (their first items, errors included: going backward from
    /// `n` a read steps into the first leaf, whose items go back).
    #[test]
    fn a_place_gives_what_the_root_gives_on_a_tree_out_of_order() {
        let store = MemStore::new(Numbering::Sequential);
        let tree = Tree::open(&store, straddling(&store)).unwrap();
        let mut after_a = tree.range(Bound::Unbounded, Bound::Unbounded, Direction::Forward);
        let a = after_a.next().unwrap().unwrap();
        assert_eq!(a.key.as_bytes(), spilled_key(b'a'));
        let place = after_a.place();
        assert!(place.is_some());
        let n = spilled_key(b'n');
        let root_path: [&[u8]; 0] = [];
        for direction in [Direction::Forward, Direction::Backward] {
            for bound in [Bound::Included(&n[..]), Bound::Excluded(&n[..])] {
                let (lo, hi) = match direction {
                    Direction::Forward => (bound, Bound::Unbounded),
                    Direction::Backward => (Bound::Unbounded, bound),
                };
                let first = |mut cursor: Cursor<'_, '_, MemStore>| firsts(&mut cursor);
                let from_root = first(tree.range(lo, hi, direction));
                let from_place = first(tree.range(lo, hi, direction).starting_at(place.clone()));
                assert_eq!(from_place, from_root, "{direction:?} {bound:?}");
            }
            let first = |children: Children<'_, '_, MemStore>| -> Firsts {
                let segment = |child: Result<(Vec<u8>, Node)>| {
                    child.map(|c| c.0).map_err(|e| format!("{e:?}"))
                };
                children.take(6).map(segment).collect()
            };
            let from = spilling(b'n');
            let listing = || tree.children(&root_path, Bound::Included(&from[..]), direction);
            let from_root = first(listing());
            let from_place = first(listing().starting_at(place.clone()));
            assert_eq!(from_place, from_root, "the listing {direction:?}");
        }
    }

    /// A segment of 4,200 bytes `p`, then `tail`: its key is longer than an
    /// item or a separator may keep whole in its page, so it spills, its
    /// first 1,024 bytes, the same for every such segment, in the page,
    /// where a page's bytes cannot order two of them.
    fn spilling(tail: u8) -> Vec<u8> {
        let mut segment = vec![b'p'; 4200];
        segment.push(tail);
        segment
    }

    /// A segment for `generated`: one draw in five long (`spilling`), else
    /// one to three of the letters `a` to `h`.
    fn drawn_segment(rng: &mut crate::sim::Rng) -> Vec<u8> {
        if rng.one_in(5) {
            return spilling(b'a' + rng.below(8) as u8);
        }
        let n = 1 + rng.below(3);
        (0..n).map(|_| b'a' + rng.below(8) as u8).collect()
    }

    /// `n` segments drawn, distinct, as a page can hold them in an order
    /// its own check accepts: the short ones sorted, then the long ones in
    /// the order drawn (their bytes in the page are the same, so the page
    /// cannot tell their order, and the tails are in any order).
    fn arranged(rng: &mut crate::sim::Rng, n: usize) -> Vec<Vec<u8>> {
        let drawn: Vec<Vec<u8>> = (0..n).map(|_| drawn_segment(rng)).collect();
        let (mut out, long): (Vec<_>, Vec<_>) = drawn.into_iter().partition(|s| s.len() < 4200);
        out.sort();
        out.dedup();
        for segment in long {
            if !out.contains(&segment) {
                out.push(segment);
            }
        }
        out
    }

    /// A tree of two or three levels for
    /// `a_cursor_that_seeks_from_what_it_holds_finds_what_one_from_the_root_finds`:
    /// every page valid alone (its keys or separators in an order its own
    /// check accepts, its counts and level right), each leaf's keys drawn
    /// without regard to the separators above it, so that most trees are
    /// out of order across their pages. Long keys and separators, among
    /// themselves in any order, leave some leaves and index pages unproven
    /// (`Page::keys_ordered`, `Page::separators_ordered`). Also whether an
    /// index page holds two long separators, so is unproven.
    fn generated(rng: &mut crate::sim::Rng) -> (crate::tree::built::Shape, bool) {
        fn leaf(rng: &mut crate::sim::Rng) -> crate::tree::built::Shape {
            let n = 1 + rng.below(4) as usize;
            let segments = arranged(rng, n);
            let items = segments
                .iter()
                .map(|s| (KIND_VALUE, key_of_segment(s), vec![7; 10]));
            crate::tree::built::Shape::Leaf(items.collect())
        }
        fn index(
            rng: &mut crate::sim::Rng,
            unproven: &mut bool,
            child: &mut dyn FnMut(&mut crate::sim::Rng, &mut bool) -> crate::tree::built::Shape,
        ) -> crate::tree::built::Shape {
            let n = 1 + rng.below(3) as usize;
            let separators = arranged(rng, n);
            *unproven |= separators.iter().filter(|s| s.len() >= 4200).count() > 1;
            let children = (0..=separators.len())
                .map(|_| child(rng, unproven))
                .collect();
            let separators = separators.iter().map(|s| key_of_segment(s)).collect();
            crate::tree::built::Shape::Index(children, separators)
        }
        let mut unproven = false;
        let shape = if rng.one_in(2) {
            index(rng, &mut unproven, &mut |rng, _| leaf(rng))
        } else {
            index(rng, &mut unproven, &mut |rng, unproven| {
                index(rng, unproven, &mut |rng, _| leaf(rng))
            })
        };
        (shape, unproven)
    }

    /// A bound for a seek in a tree whose keys a walk gives as `keys`: one
    /// of them, one just past it or just before it, or a key drawn afresh.
    fn drawn_bound(rng: &mut crate::sim::Rng, keys: &[Vec<u8>]) -> Vec<u8> {
        let mut key = match keys.len() {
            0 => return key_of_segment(&drawn_segment(rng)),
            n => keys[rng.below(n as u64) as usize].clone(),
        };
        match rng.below(4) {
            0 => key,
            1 => {
                key.push(0);
                key
            }
            2 => {
                key.pop();
                key
            }
            _ => key_of_segment(&drawn_segment(rng)),
        }
    }

    /// Whether what a read gave after seeking `bound` moved on: each item,
    /// up to the first error, past the bound (at or after an included one)
    /// and past the item before it, in `direction`. Keys and the segments of
    /// a node's children (with no zero byte) sort alike.
    fn moves_on(given: &Firsts, bound: &Bound<Vec<u8>>, direction: Direction) -> bool {
        let onward = |a: &[u8], b: &[u8]| match direction {
            Direction::Forward => a > b,
            Direction::Backward => a < b,
        };
        let mut before: Option<&[u8]> = None;
        for item in given.iter().map_while(|i| i.as_deref().ok()) {
            let moved = match (before, bound) {
                (Some(last), _) => onward(item, last),
                (None, Bound::Unbounded) => true,
                (None, Bound::Included(k)) => item == k.as_slice() || onward(item, k),
                (None, Bound::Excluded(k)) => onward(item, k),
            };
            if !moved {
                return false;
            }
            before = Some(item);
        }
        true
    }

    /// The keys of a generated tree's leaves, in page order.
    fn shape_keys(shape: &crate::tree::built::Shape, out: &mut Vec<Vec<u8>>) {
        match shape {
            crate::tree::built::Shape::Leaf(items) => out.extend(items.iter().map(|i| i.1.clone())),
            crate::tree::built::Shape::Index(children, _) => {
                for child in children {
                    shape_keys(child, out);
                }
            }
            crate::tree::built::Shape::Again(_) => unreachable!("not generated here"),
        }
    }

    /// What a read gives first, errors included: no more than four items,
    /// enough to see where two reads part (on a tree out of order across its
    /// pages a read fails where a seek comes back before its bound,
    /// [#998](https://github.com/OpenMaker-Dev/openmaker/issues/998)).
    type Firsts = Vec<std::result::Result<Vec<u8>, String>>;

    fn firsts(items: &mut dyn Iterator<Item = Result<Item>>) -> Firsts {
        let key = |item: Result<Item>| {
            item.map(|i| i.key.into_bytes())
                .map_err(|e| format!("{e:?}"))
        };
        items.take(4).map(key).collect()
    }

    /// Edits for a tree the writer builds (`written`): `n` edits, each a
    /// delete one time in `deletes`, of a path put before (`paths`, a
    /// subtree, if it is still there) or of one drawn afresh, else a put:
    /// below a path put before one time in three, else at a new path of two or three segments
    /// whose first is a `spilling` one time in two (keys and separators
    /// that spill and share their first 1,024 bytes, so that leaves and
    /// index pages cannot prove their order), the others as
    /// `drawn_segment` draws them; a list one time in four, else a value of
    /// 10 bytes, of 3,000 (held whole, few to a leaf) or of 5,000 (spilled).
    fn drawn_edits(
        rng: &mut crate::sim::Rng,
        paths: &[Vec<Vec<u8>>],
        n: usize,
        deletes: u32,
    ) -> Vec<Edit> {
        let held = |rng: &mut crate::sim::Rng| match paths.len() {
            0 => None,
            n => Some(paths[rng.below(n as u64) as usize].clone()),
        };
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            if rng.one_in(deletes) {
                let path = match held(rng) {
                    Some(path) if !rng.one_in(4) => path,
                    _ => vec![drawn_segment(rng)],
                };
                out.push(Edit::delete(path));
                continue;
            }
            let path = match held(rng) {
                Some(mut path) if rng.one_in(3) && path.len() < 4 => {
                    path.push(drawn_segment(rng));
                    path
                }
                _ => {
                    let first = match rng.one_in(2) {
                        true => spilling(b'a' + rng.below(8) as u8),
                        false => drawn_segment(rng),
                    };
                    let mut path = vec![first, drawn_segment(rng)];
                    if rng.one_in(2) {
                        path.push(drawn_segment(rng));
                    }
                    path
                }
            };
            let node = match rng.below(8) {
                0 | 1 => Node::List,
                2 | 3 => Node::Value(vec![3; 3000]),
                4 => Node::Value(vec![5; 5000]),
                _ => Node::Value(vec![1; 10]),
            };
            out.push(Edit::Put { path, node });
        }
        out
    }

    /// Edits for a tall tree the writer builds (`written_from`): `n` edits,
    /// each a delete one time in `deletes`, of a path put before, else a
    /// put of a small value at a path of one segment: 3,970 bytes `q` and
    /// two letters. An item and a separator keep such a key whole, about
    /// four to a page, so a few hundred of them make a tree of five levels
    /// and more, whose leaves have index pages two and more levels above
    /// their parent, with separators that deletes and joins leave loose.
    fn tall_edits(
        rng: &mut crate::sim::Rng,
        paths: &[Vec<Vec<u8>>],
        n: usize,
        deletes: u32,
    ) -> Vec<Edit> {
        let drawn = |rng: &mut crate::sim::Rng| {
            let mut segment = vec![b'q'; 3970];
            segment.extend([b'a' + rng.below(26) as u8, b'a' + rng.below(26) as u8]);
            vec![segment]
        };
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            if rng.one_in(deletes) {
                let path = match paths.len() {
                    0 => drawn(rng),
                    held => paths[rng.below(held as u64) as usize].clone(),
                };
                out.push(Edit::delete(path));
                continue;
            }
            let (path, node) = (drawn(rng), Node::Value(vec![1; 10]));
            out.push(Edit::Put { path, node });
        }
        out
    }

    /// A tree built by the writer (`crate::tree::apply`) from `drawn_edits`:
    /// `written_from`, its first phase of 30, 150 or 800 edits.
    fn written(rng: &mut crate::sim::Rng) -> (MemStore, [Root; 2]) {
        let size = [30, 150, 800][rng.below(3) as usize];
        written_from(rng, size, drawn_edits)
    }

    /// What draws the edits of a tree the writer builds (`written_from`):
    /// `drawn_edits` or `tall_edits`, given the paths put so far, how many
    /// edits to draw and one delete in how many.
    type Drawn = fn(&mut crate::sim::Rng, &[Vec<Vec<u8>>], usize, u32) -> Vec<Edit>;

    /// A tree built by the writer (`crate::tree::apply`) from the edits
    /// `drawn` gives (`drawn_edits`, `tall_edits`), in entries of 1 to 60
    /// edits: a first phase of `size` edits, one delete in twelve, so that
    /// pages split; then half as many, one delete in two, so that they
    /// shrink and join. Its store, and its root after each phase (the store
    /// keeps every version's pages).
    fn written_from(rng: &mut crate::sim::Rng, size: usize, drawn: Drawn) -> (MemStore, [Root; 2]) {
        let store = MemStore::new(Numbering::Sequential);
        let (mut root, mut entry, mut paths) = (None, 1, Vec::new());
        let mut roots = Vec::new();
        for (deletes, mut left) in [(12, size), (2, size / 2)] {
            while left > 0 {
                let n = (1 + rng.below(60) as usize).min(left);
                left -= n;
                let edits = drawn(rng, &paths, n, deletes);
                let mut unit = store.begin().unwrap();
                let new = crate::tree::apply(&store, &mut unit, root, entry, &edits).unwrap();
                unit.commit().unwrap();
                (root, entry) = (Some(new), entry + 1);
                paths.extend(edits.into_iter().filter_map(|edit| match edit {
                    Edit::Put { path, .. } => Some(path),
                    Edit::Delete { .. } => None,
                }));
            }
            roots.push(root.expect("a tree after its first entry"));
        }
        (store, [roots[0], roots[1]])
    }

    /// The first four of `keys` (in key order) past `bound` in `direction`,
    /// as a read from the root gives them on a tree that holds those keys.
    fn past(keys: &[Vec<u8>], bound: &Bound<Vec<u8>>, direction: Direction) -> Firsts {
        past_n(keys, bound, direction, 4)
    }

    /// The first `n` of `keys` past `bound` in `direction` ([`past`]).
    fn past_n(keys: &[Vec<u8>], bound: &Bound<Vec<u8>>, direction: Direction, n: usize) -> Firsts {
        let past = |k: &&Vec<u8>| match (direction, bound) {
            (_, Bound::Unbounded) => true,
            (Direction::Forward, Bound::Included(b)) => *k >= b,
            (Direction::Forward, Bound::Excluded(b)) => *k > b,
            (Direction::Backward, Bound::Included(b)) => *k <= b,
            (Direction::Backward, Bound::Excluded(b)) => *k < b,
        };
        let take = |keys: &mut dyn Iterator<Item = &Vec<u8>>| -> Firsts {
            keys.filter(past).take(n).map(|k| Ok(k.clone())).collect()
        };
        match direction {
            Direction::Forward => take(&mut keys.iter()),
            Direction::Backward => take(&mut keys.iter().rev()),
        }
    }

    /// The segments of the children of `path` among `keys` (in key order),
    /// as the keys of one-segment paths, so that [`past`] takes them.
    fn children_of(keys: &[Vec<u8>], path: &[Vec<u8>]) -> Vec<Vec<u8>> {
        keys.iter()
            .filter_map(|k| key::decode(k))
            .filter(|p| p.len() == path.len() + 1 && p.starts_with(path))
            .map(|p| key_of_segment(&p[path.len()]))
            .collect()
    }

    /// The reads of
    /// `a_cursor_that_seeks_from_what_it_holds_finds_what_one_from_the_root_finds`
    /// on one tree, `keys` its keys as its leaves hold them, in page order:
    /// 24 seeks and 4 listings of the root's children, each against the
    /// same read from the root. On a `well_formed` tree, one the writer
    /// built, whose keys are in order, no read fails, and each gives what
    /// the keys say it gives: those seeks and listings, a listing of a node
    /// the tree holds, from a random bound, in either direction, from the
    /// root and from a place, and a walk in pages of 1 to 8 in either
    /// direction, each page sought past the last key the one before gave,
    /// from that page's place.
    fn seeks_and_listings(
        t: &str,
        tree: &Tree<'_, MemStore>,
        keys: &[Vec<u8>],
        rng: &mut crate::sim::Rng,
        well_formed: bool,
    ) {
        let all = Bound::Unbounded;
        let root_path: [&[u8]; 0] = [];
        let direction_of = |forward: bool| match forward {
            true => Direction::Forward,
            false => Direction::Backward,
        };
        let segment =
            |child: Result<(Vec<u8>, Node)>| child.map(|c| c.0).map_err(|e| format!("{e:?}"));
        // A cursor moved a random number of items in `direction`: from the
        // tree's end; on a tree the writer built, of up to thousands of
        // keys, from a key drawn and sought, a few items on.
        let moved = |rng: &mut crate::sim::Rng, direction: Direction| {
            if !well_formed {
                let mut cursor = tree.range(all, all, direction);
                for _ in 0..rng.below(keys.len() as u64 + 1) {
                    cursor.next();
                }
                return cursor;
            }
            let from = drawn_bound(rng, keys);
            let mut cursor = match direction {
                Direction::Forward => tree.range(Bound::Included(&from), all, direction),
                Direction::Backward => tree.range(all, Bound::Included(&from), direction),
            };
            for _ in 0..1 + rng.below(4) {
                cursor.next();
            }
            cursor
        };
        for _ in 0..24 {
            let direction = direction_of(rng.one_in(2));
            let key = drawn_bound(rng, keys);
            let bound = match rng.one_in(2) {
                true => Bound::Included(key),
                false => Bound::Excluded(key),
            };
            let mut held = moved(rng, direction);
            let place = held.place();
            held.seek(bound.clone());
            let start = bound.as_ref().map(Vec::as_slice);
            let (lo, hi) = match direction {
                Direction::Forward => (start, all),
                Direction::Backward => (all, start),
            };
            let from_root = firsts(&mut tree.range(lo, hi, direction));
            // Whatever the tree, a cursor after a seek gives nothing on the
            // near side of its bound, nor anything that does not move on,
            // without an error (#998, #1149).
            let moved_on = moves_on(&from_root, &bound, direction);
            assert!(moved_on, "{t}: {direction:?} {bound:?}: {from_root:?}");
            if well_formed {
                let expected = past(keys, &bound, direction);
                assert_eq!(from_root, expected, "{t}: {direction:?} {bound:?}");
            }
            assert_eq!(firsts(&mut held), from_root, "{t}: {direction:?} {bound:?}");
            // The same through a place (#938): a new cursor started from
            // where the held one stood.
            let started = &mut tree.range(lo, hi, direction).starting_at(place);
            assert_eq!(
                firsts(started),
                from_root,
                "{t}: a place, {direction:?} {bound:?}"
            );
        }
        for _ in 0..4 {
            let direction = direction_of(rng.one_in(2));
            let segment_drawn = key::decode_last(&drawn_bound(rng, keys)).unwrap_or_default();
            let from = match rng.below(3) {
                0 => Bound::Unbounded,
                1 => Bound::Included(segment_drawn),
                _ => Bound::Excluded(segment_drawn),
            };
            let start = from.as_ref().map(Vec::as_slice);
            let listed: Firsts = tree
                .children(&root_path, start, direction)
                .take(4)
                .map(segment)
                .collect();
            let mut sought: Firsts = Vec::new();
            let mut next = from.clone();
            while sought.len() < 4 {
                let start = next.as_ref().map(Vec::as_slice);
                let Some(child) = tree.children(&root_path, start, direction).next() else {
                    break;
                };
                let child = segment(child);
                let failed = child.is_err();
                if let Ok(segment) = &child {
                    next = Bound::Excluded(segment.clone());
                }
                sought.push(child);
                if failed {
                    break;
                }
            }
            assert_eq!(
                listed, sought,
                "{t}: the listing {direction:?} from {from:?}"
            );
            let moved_on = moves_on(&listed, &from, direction);
            assert!(
                moved_on,
                "{t}: the listing {direction:?} from {from:?}: {listed:?}"
            );
            if well_formed {
                let bound = from.as_ref().map(|s| key_of_segment(s));
                let expected = past(&children_of(keys, &[]), &bound, direction);
                let as_keys: Firsts = listed
                    .iter()
                    .map(|c| c.as_ref().map(|s| key_of_segment(s)).map_err(Clone::clone))
                    .collect();
                assert_eq!(
                    as_keys, expected,
                    "{t}: the listing {direction:?} from {from:?}"
                );
            }
            // The same listing started from the place a cursor moved a
            // random number of items in either direction left (#938).
            let moved_direction = direction_of(rng.one_in(2));
            let listing = tree.children(&root_path, start, direction);
            let from_place: Firsts = listing
                .starting_at(moved(rng, moved_direction).place())
                .take(4)
                .map(segment)
                .collect();
            assert_eq!(
                from_place, sought,
                "{t}: the listing from a place {direction:?}"
            );
        }
        if !well_formed {
            return;
        }
        // A listing of a node the tree holds, whole, from a random bound in
        // either direction, from the root and from a place.
        let path = match keys.len() {
            0 => Vec::new(),
            n => key::decode(&keys[rng.below(n as u64) as usize]).unwrap(),
        };
        let direction = direction_of(rng.one_in(2));
        let drawn = key::decode_last(&drawn_bound(rng, keys)).unwrap_or_default();
        let from = match rng.below(3) {
            0 => Bound::Unbounded,
            1 => Bound::Included(drawn),
            _ => Bound::Excluded(drawn),
        };
        let start = from.as_ref().map(Vec::as_slice);
        let bound = from.as_ref().map(|s| key_of_segment(s));
        let children = children_of(keys, &path);
        let expected = past_n(&children, &bound, direction, usize::MAX);
        let moved_direction = direction_of(rng.one_in(2));
        for place in [None, moved(rng, moved_direction).place()] {
            let listed: Firsts = tree
                .children(&path, start, direction)
                .starting_at(place)
                .map(|c| segment(c).map(|s| key_of_segment(&s)))
                .collect();
            assert_eq!(
                listed, expected,
                "{t}: the children of {path:02x?} {direction:?} from {from:?}"
            );
        }
        // A walk in pages of 1 to 8, each page sought past the last key the
        // one before gave, from that page's place.
        for direction in [Direction::Forward, Direction::Backward] {
            let size = 1 + rng.below(8) as usize;
            let (mut walked, mut place) = (Vec::new(), None);
            loop {
                let last = walked.last().map(Vec::as_slice);
                let after = last.map_or(all, Bound::Excluded);
                let (lo, hi) = match direction {
                    Direction::Forward => (after, all),
                    Direction::Backward => (all, after),
                };
                let mut page = tree.range(lo, hi, direction).starting_at(place);
                let mut given = 0;
                for item in page.by_ref().take(size) {
                    let item =
                        item.unwrap_or_else(|e| panic!("{t}: a walk in pages of {size}: {e}"));
                    walked.push(item.key.into_bytes());
                    given += 1;
                }
                place = page.place();
                if given < size {
                    break;
                }
                assert!(
                    walked.len() <= keys.len(),
                    "{t}: a walk in pages that does not end"
                );
            }
            if direction == Direction::Backward {
                walked.reverse();
            }
            assert_eq!(
                walked, keys,
                "{t}: a walk in pages of {size}, {direction:?}"
            );
        }
    }

    /// The contract of a cursor that seeks from the pages it holds
    /// (`Cursor::reposition`, review of #938): it finds what a cursor from
    /// the root finds, on any tree, well formed or not; and on a tree the
    /// writer built, no read fails (#1180: the check of a leaf's range
    /// never fires on a well-formed tree) and each gives what the tree
    /// holds. `seeks_and_listings` on 300 trees written page by page
    /// (`generated`), most of them out of order across their pages, and
    /// on 24 trees the writer built (`written`), after each of their two
    /// phases: inserts that split pages, then deletes that join them, with
    /// keys and separators that spill, and leaves and index pages that
    /// cannot prove their order; and on 6 tall ones the writer built
    /// (`tall_edits`), of five levels, where a leaf's range is compared
    /// with separators two and more levels above its parent. Each tree
    /// the writer built passes the whole-tree check (`tree::check`) first.
    #[test]
    fn a_cursor_that_seeks_from_what_it_holds_finds_what_one_from_the_root_finds() {
        let mut rng = crate::sim::Rng::new(767);
        let (mut unproven, mut out_of_order) = (0, 0);
        for t in 0..300 {
            let (shape, has_unproven) = generated(&mut rng);
            unproven += usize::from(has_unproven);
            let store = MemStore::new(Numbering::Sequential);
            let tree = Tree::open(&store, crate::tree::built::shaped(&store, &shape)).unwrap();
            // The keys as the leaves hold them, in page order (a walk fails
            // where a tree out of order crosses to a leaf that begins
            // before the one it leaves, #1149, or enters a leaf outside its
            // range, #1180).
            let mut keys = Vec::new();
            shape_keys(&shape, &mut keys);
            out_of_order += usize::from(keys.windows(2).any(|w| w[0] >= w[1]));
            seeks_and_listings(&format!("tree {t}"), &tree, &keys, &mut rng, false);
        }
        assert!(
            unproven > 10,
            "{unproven} trees with an unproven index page"
        );
        assert!(
            out_of_order > 100,
            "{out_of_order} trees out of order across pages"
        );
        // What the trees the writer built hold, over their versions read:
        // versions three levels high, leaves and index pages whose bytes
        // cannot prove their order, spilled separators, and trees whose
        // second phase left fewer leaves than its first.
        let (mut versions, mut items, mut leaves, mut tall) = (0, 0, 0, 0);
        let (mut unproven_leaves, mut unproven_indexes, mut spilled, mut joined) = (0, 0, 0, 0);
        let mut rng = crate::sim::Rng::new(1180);
        for t in 0..24 {
            let (store, roots) = written(&mut rng);
            let mut before = None;
            for (phase, root) in roots.into_iter().enumerate() {
                let report = check(&store, root).unwrap();
                for (number, hash) in &report.pages {
                    let page = store.read(*number, hash).unwrap();
                    unproven_leaves += usize::from(
                        page.kind() == PageKind::Leaf && page.count() > 1 && !page.keys_ordered(),
                    );
                    unproven_indexes += usize::from(
                        page.kind() == PageKind::Index
                            && page.count() > 2
                            && !page.separators_ordered(),
                    );
                }
                versions += 1;
                items += report.items;
                leaves += report.leaves;
                tall += usize::from(report.height >= 3);
                spilled += report.spilled_separators;
                joined += usize::from(before.is_some_and(|n| report.leaves < n));
                before = Some(report.leaves);
                let t = format!("written tree {t}, phase {phase}");
                let tree = Tree::open(&store, root).unwrap();
                let keys: Vec<Vec<u8>> = tree
                    .walk::<Vec<u8>>(&[])
                    .map(|item| item.unwrap_or_else(|e| panic!("{t}: a walk: {e}")))
                    .map(|item| item.key.into_bytes())
                    .collect();
                assert_eq!(keys.len(), report.items);
                seeks_and_listings(&t, &tree, &keys, &mut rng, true);
            }
        }
        println!(
            "{versions} versions written: {items} items, {leaves} leaves, {tall} of three levels \
             or more, {unproven_leaves} leaves and {unproven_indexes} index pages unproven, \
             {spilled} spilled separators, {joined} trees with fewer leaves after the deletes"
        );
        assert!(tall >= 5, "{tall} versions of three levels");
        assert!(unproven_leaves >= 50, "{unproven_leaves} unproven leaves");
        assert!(
            unproven_indexes >= 5,
            "{unproven_indexes} unproven index pages"
        );
        assert!(spilled >= 50, "{spilled} spilled separators");
        assert!(joined >= 5, "{joined} trees whose leaves joined");
        // Tall trees the writer built: the trees above stop at three
        // levels, where the root is the only page above a leaf's parent,
        // and a hosted file of a million records has four. Here a leaf's
        // range is compared with separators two and more levels above its
        // parent, loose after the second phase's deletes and joins.
        let (mut versions, mut items, mut tallest, mut five, mut joined) = (0, 0, 0, 0, 0);
        for t in 0..6 {
            let (store, roots) = written_from(&mut rng, 800, tall_edits);
            let mut before = None;
            for (phase, root) in roots.into_iter().enumerate() {
                let report = check(&store, root).unwrap();
                versions += 1;
                items += report.items;
                tallest = tallest.max(report.height);
                five += usize::from(report.height >= 5);
                joined += usize::from(before.is_some_and(|n| report.leaves < n));
                before = Some(report.leaves);
                let t = format!("tall tree {t}, phase {phase}");
                let tree = Tree::open(&store, root).unwrap();
                let keys: Vec<Vec<u8>> = tree
                    .walk::<Vec<u8>>(&[])
                    .map(|item| item.unwrap_or_else(|e| panic!("{t}: a walk: {e}")))
                    .map(|item| item.key.into_bytes())
                    .collect();
                assert_eq!(keys.len(), report.items);
                seeks_and_listings(&t, &tree, &keys, &mut rng, true);
            }
        }
        println!(
            "{versions} tall versions written: {items} items, {five} of five levels or more, the \
             tallest of {tallest}, {joined} trees with fewer leaves after the deletes"
        );
        assert!(five >= 10, "{five} versions of five levels or more");
        assert!(joined >= 5, "{joined} tall trees whose leaves joined");
    }

    /// The leaf pages of the tree at `root`, in key order.
    fn leaf_pages(store: &MemStore, root: Root) -> Vec<PageNo> {
        fn walk(pages: &Pages<'_, MemStore>, page: Arc<Page>, out: &mut Vec<PageNo>) {
            if page.kind() == PageKind::Leaf {
                out.push(page.number());
                return;
            }
            for c in 0..page.count() {
                walk(pages, pages.child(&page, c).unwrap(), out);
            }
        }
        let pages = Pages { store };
        let mut out = Vec::new();
        walk(&pages, pages.root(root).unwrap(), &mut out);
        out
    }

    /// The keys of each leaf of a tree `tree::built::shaped` writes, in
    /// key order.
    fn shape_leaves(shape: &crate::tree::built::Shape, out: &mut Vec<Vec<Vec<u8>>>) {
        match shape {
            crate::tree::built::Shape::Leaf(items) => {
                out.push(items.iter().map(|i| i.1.clone()).collect())
            }
            crate::tree::built::Shape::Index(children, _) => {
                for child in children {
                    shape_leaves(child, out);
                }
            }
            crate::tree::built::Shape::Again(_) => unreachable!("not built here"),
        }
    }

    /// What a read gave: each key, or the page a malformed error names and
    /// why, which ends it.
    type Given = Vec<std::result::Result<Vec<u8>, (PageNo, &'static str)>>;

    fn given<T>(items: impl Iterator<Item = Result<T>>, key: impl Fn(T) -> Vec<u8>) -> Given {
        let malformed = |e: Error| match e {
            Error::Page(PageFault {
                page,
                fault: Fault::Malformed(why),
                ..
            }) => (page, why),
            other => panic!("{other:?}"),
        };
        items
            .take(20)
            .map(|i| i.map(&key).map_err(malformed))
            .collect()
    }

    /// #1180: a leaf whose keys lie outside the range its ancestors give it
    /// fails every read that enters it, as malformed and naming it, before
    /// any of its items is given: a leaf whose first key lies below the
    /// separator before it, one whose last key is that of the separator
    /// after it (a key equal to a separator belongs to the child on its
    /// right) or lies past it, and, a level above the parent, one inside
    /// its parent's range but past or below its grandparent's. Walks and
    /// listings of the root's children, in both directions, give the items
    /// of the leaves on their side of it and fail entering it; a seek of
    /// its first key from the root fails before anything. And a tree that
    /// keeps every leaf in its range gives everything: a leaf's first key
    /// equal to the separator before it at its parent's level, and at its
    /// grandparent's, and separators that bound their leaves loosely, as
    /// they do after deletions.
    #[test]
    fn a_read_fails_entering_a_leaf_outside_the_range_its_ancestors_give_it() {
        use crate::tree::built::{shaped, Shape};
        let leaf = |keys: &[&[u8]]| {
            let items = keys
                .iter()
                .map(|k| (KIND_VALUE, key_of_segment(k), vec![7; 10]));
            Shape::Leaf(items.collect())
        };
        let index = |children: Vec<Shape>, separators: &[&[u8]]| {
            Shape::Index(
                children,
                separators.iter().map(|s| key_of_segment(s)).collect(),
            )
        };
        // A name, the tree, and the leaf outside its range (in key order).
        let cases: Vec<(&str, Shape, Option<usize>)> = vec![
            (
                "the first key below the separator before it",
                index(vec![leaf(&[b"a", b"b"]), leaf(&[b"k", b"n"])], &[b"m"]),
                Some(1),
            ),
            (
                "the last key at the separator after it",
                index(vec![leaf(&[b"a", b"m"]), leaf(&[b"n", b"p"])], &[b"m"]),
                Some(0),
            ),
            (
                "the last key past the separator after it",
                index(vec![leaf(&[b"a", b"n"]), leaf(&[b"p", b"q"])], &[b"m"]),
                Some(0),
            ),
            (
                "inside its parent's range, past its grandparent's",
                index(
                    vec![
                        index(vec![leaf(&[b"a"]), leaf(&[b"d", b"p"])], &[b"c"]),
                        index(vec![leaf(&[b"n", b"o"]), leaf(&[b"u"])], &[b"t"]),
                    ],
                    &[b"m"],
                ),
                Some(1),
            ),
            (
                "inside its parent's range, below its grandparent's",
                index(
                    vec![
                        index(vec![leaf(&[b"a"]), leaf(&[b"d", b"e"])], &[b"c"]),
                        index(vec![leaf(&[b"k", b"o"]), leaf(&[b"u"])], &[b"t"]),
                    ],
                    &[b"m"],
                ),
                Some(2),
            ),
            (
                "every leaf in its range, first keys at their separators",
                index(
                    vec![
                        index(vec![leaf(&[b"a", b"b"]), leaf(&[b"e", b"f"])], &[b"c"]),
                        index(vec![leaf(&[b"m", b"n"]), leaf(&[b"t", b"z"])], &[b"t"]),
                    ],
                    &[b"m"],
                ),
                None,
            ),
        ];
        let root_path: [&[u8]; 0] = [];
        let all = Bound::Unbounded;
        for (name, shape, outside) in cases {
            let store = MemStore::new(Numbering::Sequential);
            let root = shaped(&store, &shape);
            let tree = Tree::open(&store, root).unwrap();
            let pages = leaf_pages(&store, root);
            let mut keys = Vec::new();
            shape_leaves(&shape, &mut keys);
            let (before, after): (Given, Given) = match outside {
                None => (keys.concat().into_iter().map(Ok).collect(), Vec::new()),
                Some(bad) => {
                    let failed = Err((pages[bad], "a key outside its separators"));
                    let mut before: Given = keys[..bad].concat().into_iter().map(Ok).collect();
                    before.push(failed.clone());
                    let mut after: Given = keys[bad + 1..].concat().into_iter().map(Ok).collect();
                    after.reverse();
                    after.push(failed);
                    (before, after)
                }
            };
            let after = match outside {
                None => before.iter().rev().cloned().collect(),
                Some(_) => after,
            };
            let item_key = |item: Item| item.key.into_bytes();
            let child_key = |child: (Vec<u8>, Node)| key_of_segment(&child.0);
            let walked = given(tree.walk(&root_path), item_key);
            assert_eq!(walked, before, "{name}: a walk");
            let back = given(tree.range(all, all, Direction::Backward), item_key);
            assert_eq!(back, after, "{name}: a walk backward");
            let listed = given(
                tree.children(&root_path, all, Direction::Forward),
                child_key,
            );
            assert_eq!(listed, before, "{name}: a listing");
            let listed = given(
                tree.children(&root_path, all, Direction::Backward),
                child_key,
            );
            assert_eq!(listed, after, "{name}: a listing backward");
            if let Some(bad) = outside {
                let first = keys[bad][0].as_slice();
                let sought = tree.range(Bound::Included(first), all, Direction::Forward);
                let sought = given(sought, item_key);
                assert_eq!(
                    sought[0],
                    Err((pages[bad], "a key outside its separators")),
                    "{name}"
                );
            }
        }
    }

    /// #998: on a tree whose leaves are out of order with their separators
    /// a seek past one child can come back before its bound, and a listing
    /// that went on from there gave children it had given, without end: the
    /// issue's tree (leaves `a, d` and `b, c`, the separator `x`) listed
    /// forward gave `a, d, b, d, b, …`, and leaves `a, z` and `n, o` with
    /// the separator `b` listed backward `o, n, z, o, n, …`. Each fails as
    /// malformed where the listing would go back, and the other direction
    /// of each ends within the tree's four children. Since #1180 the
    /// failure is the range check of the leaf the listing enters there (its
    /// first key below the separator before it, or its last at or above the
    /// one after it), before #1166's check of the child that comes back.
    #[test]
    fn a_listing_fails_rather_than_repeat_children_on_a_tree_out_of_order() {
        let store = MemStore::new(Numbering::Sequential);
        let item = |s: &[u8]| (KIND_VALUE, key_of_segment(s), vec![7; 10]);
        let root_path: [&[u8]; 0] = [];
        // The leaves' keys, the separator, the direction, and the children
        // given before the one that comes back.
        type Case<'k> = ([&'k [u8]; 4], &'k [u8], Direction, [&'k [u8]; 2]);
        let cases: [Case<'_>; 2] = [
            (
                [b"a", b"d", b"b", b"c"],
                b"x",
                Direction::Forward,
                [b"a", b"d"],
            ),
            (
                [b"a", b"z", b"n", b"o"],
                b"b",
                Direction::Backward,
                [b"o", b"n"],
            ),
        ];
        for (keys, separator, direction, before) in cases {
            let leaves = [
                vec![item(keys[0]), item(keys[1])],
                vec![item(keys[2]), item(keys[3])],
            ];
            let separator = key_of_segment(separator);
            let root = crate::tree::built::tree(&store, &leaves, &[separator.as_slice()]).root;
            let tree = Tree::open(&store, root).unwrap();
            let listed: Vec<Result<Vec<u8>>> = tree
                .children(&root_path, Bound::Unbounded, direction)
                .take(10)
                .map(|child| child.map(|c| c.0))
                .collect();
            let given: Vec<&[u8]> = listed.iter().map_while(|c| c.as_deref().ok()).collect();
            assert_eq!(given, before, "{direction:?}");
            match &listed[before.len()..] {
                [Err(Error::Page(PageFault {
                    fault: Fault::Malformed(why),
                    ..
                }))] => assert_eq!(*why, "a key outside its separators"),
                other => panic!("{direction:?}: {other:?}"),
            }
            let back = match direction {
                Direction::Forward => Direction::Backward,
                Direction::Backward => Direction::Forward,
            };
            let listed_back = tree.children(&root_path, Bound::Unbounded, back).take(10);
            assert!(listed_back.count() <= 4, "{back:?}");
        }
    }

    /// #1149: a walk in pages, each page a new seek past the last item the
    /// page before gave (as the store engine's `walk_page` resumes a
    /// download), on #998's tree (leaves `a, d` and `b, c`, the separator
    /// `x`). Without a check, pages of two gave `a, d`, `b, c`, then `d, b`
    /// again and again, and pages of three `a, d, b`, then `d, b, c` again
    /// and again: each seek lands past the last item, on `d`, and the walk
    /// then steps on into the leaf that begins before it. Now the walk
    /// fails as malformed where it would go back, entering the leaf `b, c`,
    /// whose first key lies below its separator (#1180): pages of two at
    /// the second page's seek, which goes on from `d` into that leaf (with
    /// #1166's checks alone: comes back before `d`); pages of three where
    /// the first page crosses from `d` to `b` (with #1166's alone: an item
    /// that does not follow `d`).
    #[test]
    fn a_walk_in_pages_fails_rather_than_repeat_on_a_tree_out_of_order() {
        let store = MemStore::new(Numbering::Sequential);
        let item = |s: &[u8]| (KIND_VALUE, key_of_segment(s), vec![7; 10]);
        let leaves = [vec![item(b"a"), item(b"d")], vec![item(b"b"), item(b"c")]];
        let separator = key_of_segment(b"x");
        let root = crate::tree::built::tree(&store, &leaves, &[separator.as_slice()]).root;
        let tree = Tree::open(&store, root).unwrap();
        let cases: [(usize, &[&[u8]], &str); 2] = [
            (2, &[b"a", b"d"], "a key outside its separators"),
            (3, &[b"a", b"d"], "a key outside its separators"),
        ];
        for (size, before, failure) in cases {
            let (mut given, mut after, mut failed) = (Vec::new(), None::<Vec<u8>>, None);
            for _ in 0..6 {
                let lo = after.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
                let page = tree.range(lo, Bound::Unbounded, Direction::Forward);
                let mut taken = 0;
                for read in page.take(size) {
                    match read {
                        Ok(item) => given.push(key::decode_last(item.key.as_bytes()).unwrap()),
                        Err(Error::Page(PageFault {
                            fault: Fault::Malformed(why),
                            ..
                        })) => failed = Some(why),
                        Err(other) => panic!("pages of {size}: {other:?}"),
                    }
                    taken += 1;
                }
                if failed.is_some() || taken < size {
                    break;
                }
                after = given.last().map(|segment| key_of_segment(segment));
            }
            assert_eq!(given, before, "pages of {size}");
            assert_eq!(failed, Some(failure), "pages of {size}");
        }
    }

    /// Review of #1166 (P2): the item a leaf's own search lands on was
    /// compared with the bound by that search, so the seek does not compare
    /// it again: on a leaf of two long keys sharing their first 4,200 bytes,
    /// an inclusive forward seek from the first reads each key's overflow
    /// page once in the search, and not a third time to check what it found.
    #[test]
    fn a_seek_does_not_compare_again_the_item_its_leaf_search_found() {
        let store = MemStore::new(Numbering::Sequential);
        let item = |tail: u8| (KIND_VALUE, key_of_segment(&spilling(tail)), vec![7; 10]);
        let root = crate::tree::built::tree(&store, &[vec![item(b'a'), item(b'b')]], &[]).root;
        let counting = Counting {
            inner: &store,
            reads: std::cell::Cell::new(0),
        };
        let tree = Tree::open(&counting, root).unwrap();
        let first = key_of_segment(&spilling(b'a'));
        let all = Bound::Unbounded;
        let mut cursor = tree.range(Bound::Included(&first[..]), all, Direction::Forward);
        counting.reads.set(0);
        assert!(cursor.step().unwrap());
        assert_eq!(cursor.at().map(|(_, i)| i), Some(0));
        assert_eq!(
            counting.reads.get(),
            2,
            "an overflow page for each key compared"
        );
    }

    /// Review of #769, rule 3: the far edge's comparison reads nothing, so
    /// a read that fails fails the item whose comparison makes it, once,
    /// and the walk ends with that error as when each item is compared. A
    /// cursor that read the edge's overflow page to compare it, dropped the
    /// failure and read the page again for the same item gave the item.
    #[test]
    fn a_failed_read_of_a_compared_key_ends_the_walk() {
        let store = MemStore::new(Numbering::Sequential);
        let items = vec![
            (KIND_VALUE, key_of_segment(b"a"), vec![7; 10]),
            (KIND_VALUE, key_of_segment(&long(b"c")), vec![7; 3000]),
        ];
        let built = crate::tree::built::tree(&store, &[items], &[]);
        let page = built.overflow[1][0];
        let bound = key_of_segment(&long(b"z"));
        let far = Bound::Excluded(&bound[..]);
        store.fail_reads(page, 1);
        let expected = compared_each(&store, built.root, far, Direction::Forward);
        assert!(matches!(expected[..], [Ok(_), Err(_)]), "{expected:?}");
        let tree = Tree::open(&store, built.root).unwrap();
        for lent in [false, true] {
            store.fail_reads(page, 1);
            let mut cursor = tree.range(Bound::Unbounded, far, Direction::Forward);
            let mut got = Vec::new();
            loop {
                let item = if lent {
                    cursor.next_lent(|key, node| (key.to_vec(), node))
                } else {
                    cursor
                        .next()
                        .map(|item| item.map(|item| (item.key.0, item.node)))
                };
                let Some(item) = item else { break };
                got.push(item);
            }
            assert_eq!(got, expected, "lent: {lent}");
        }
    }

    /// Review of #769, rule 5: a walk reads an item's key before its value,
    /// so a spilled key that breaks the format is the error, as
    /// [`Iterator::next`] reports it, before a page holding only the value
    /// fails.
    #[test]
    fn a_broken_key_is_the_error_before_its_value_is_read() {
        let store = MemStore::new(Numbering::Sequential);
        let mut key = vec![b'p'; 1024];
        key.extend_from_slice(b"\x00\x07\x00\x01");
        let value = vec![7; OVERFLOW_DATA];
        let built = crate::tree::built::tree(&store, &[vec![(KIND_VALUE, key, value)]], &[]);
        // The first overflow page holds the key's end and the value's start,
        // the second only the value's end.
        assert_eq!(built.overflow[0].len(), 2);
        store.fail_reads(built.overflow[0][1], u32::MAX);
        let tree = Tree::open(&store, built.root).unwrap();
        let next = tree.walk::<Vec<u8>>(&[]).next().unwrap().unwrap_err();
        assert!(
            matches!(
                next,
                Error::Page(PageFault {
                    fault: Fault::Malformed(_),
                    ..
                })
            ),
            "{next}"
        );
        let lent = tree
            .walk::<Vec<u8>>(&[])
            .next_lent(|_, _| ())
            .unwrap()
            .unwrap_err();
        assert_eq!(lent, next);
    }
}
