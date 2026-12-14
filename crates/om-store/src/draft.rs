//! A draft of one file's tree (`docs/server-storage-format.md` section 6.7,
//! `docs/server-storage.md` section 6.5): the working copy an operation
//! reads while it runs, and from which the one entry that stores it is
//! computed. It changes nothing the store holds.
//!
//! **Built by `tree::apply` itself.** A batch of writes is applied with
//! the function an entry is applied with, into a unit of the draft's own
//! whose pages live in memory, so what the draft reads is what an entry of
//! the same edits makes. Its pages are looked up by number and hash before
//! the pages beneath it (the view's), numbered down from the top of the
//! range of page numbers, and never reach the store beneath: the draft
//! opens no unit of work there and writes, releases and names nothing.
//!
//! **The net edits.** [`Draft::edits`] gives the edits of one entry that
//! makes the view's version into the draft's: a function of the two
//! versions alone, in key order, each legal where it stands
//! ([`Draft::edits`] says the rule and why). They are found by a walk of
//! both versions over the key ranges the draft's batches touched, so their
//! cost is what the operation touched, not the file.
//!
//! **Marks and loans.** A version of the draft is a value: [`Draft::mark`]
//! takes it and [`Draft::restore`] puts it back, exactly (a savepoint);
//! [`Draft::frozen`] hands it out, owned and read-only, to a reader that
//! holds it while the draft is written elsewhere (a loan). Pages are never
//! removed while the draft or a frozen handle lives.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::iter::Peekable;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use crate::apply::TreeId;
use crate::entry::{edit_size, CHANGE_OVERHEAD, MAX_EDITS};
use crate::log;
use crate::page::{
    EntryPages, Fault, Hash, Page, PageNo, PageStore, Release, Root, StoreError, TreeName,
};
use crate::pagefile::{entry_bound, PageFile};
use crate::store::View;
use crate::tree::{self, key, Cursor, Direction, Edit, Node, Tree};

/// The most key ranges a draft records as touched ([`Touched`]). Past it,
/// neighbouring ranges are joined, which can only add keys the two
/// versions hold alike: the net edits stay the same, their walk reads more.
pub const MAX_TOUCHED: usize = 4_096;

/// A defect planted for a test to find (each claim's test, `tests`).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plant {
    /// A batch is applied with its edits sorted by path, not in order.
    ReordersBatch,
    /// Each applied batch is also applied, and committed, in the store
    /// beneath.
    WritesBeneath,
    /// A restore puts the mark's root back, then applies again the last
    /// batch applied after it.
    RestoreKeepsLater,
    /// The net edits leave out every delete.
    OmitsDeletes,
    /// The net edits put every node of the touched ranges that the draft
    /// holds, whether it differs or not.
    PutsUnchanged,
}

/// The pages a draft reads: its own, in memory, then those of the store
/// beneath. A [`PageStore`] for reading only: it opens no unit of work
/// and holds no trees.
pub struct DraftPages<B: ?Sized> {
    beneath: Arc<B>,
    /// The view whose version the draft began on, kept so that its pin
    /// keeps the version's pages from reuse while the draft or a frozen
    /// handle lives.
    _view: Option<View>,
    own: RwLock<HashMap<(PageNo, Hash), Arc<Page>>>,
    /// The next number a draft page takes, counting down from the top of
    /// the range: never one the page file gives, and looked up with the
    /// page's hash besides, so a page beneath with the same number is not
    /// taken for it.
    next: AtomicU64,
}

impl<B: ?Sized> fmt::Debug for DraftPages<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DraftPages({} pages)", self.len())
    }
}

impl<B: ?Sized> DraftPages<B> {
    fn len(&self) -> usize {
        self.own
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    fn keep(&self, pages: Vec<Arc<Page>>) {
        let mut own = self.own.write().unwrap_or_else(PoisonError::into_inner);
        for page in pages {
            own.insert((page.number(), page.hash()), page);
        }
    }

    fn own_page(&self, number: PageNo, hash: &Hash) -> Option<Arc<Page>> {
        self.own
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(number, *hash))
            .cloned()
    }
}

impl<B: PageStore + ?Sized> PageStore for DraftPages<B> {
    type Entry<'a>
        = Unit<'a>
    where
        Self: 'a;

    fn read(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault> {
        match self.own_page(number, hash) {
            Some(page) => Ok(page),
            None => self.beneath.read(number, hash),
        }
    }

    fn trees(&self) -> Vec<(TreeName, Root)> {
        Vec::new()
    }

    fn root(&self, _name: &TreeName) -> Option<Root> {
        None
    }

    /// A draft's pages take no unit of work from a caller: the draft makes
    /// its own ([`Draft::apply`]).
    fn begin(&self) -> Result<Self::Entry<'_>, StoreError> {
        Err(StoreError::Failed(
            "a draft's pages are written only by the draft".into(),
        ))
    }
}

/// The unit of work of one batch of a draft: the pages it writes, kept
/// only once the batch applied whole. It names no tree and releases
/// nothing: the pages it no longer reaches are the view's, or the draft's
/// own, which a mark may still need.
pub struct Unit<'a> {
    numbers: &'a AtomicU64,
    written: Vec<Arc<Page>>,
}

impl EntryPages for Unit<'_> {
    fn allocate(&mut self) -> Result<PageNo, StoreError> {
        let number = self.numbers.fetch_sub(1, Ordering::Relaxed);
        if number == 0 {
            return Err(StoreError::Full);
        }
        Ok(number)
    }

    fn write(&mut self, page: Arc<Page>) -> Result<(), StoreError> {
        self.written.push(page);
        Ok(())
    }

    fn release(&mut self, _number: PageNo, _hash: &Hash, _how: Release) -> Result<(), StoreError> {
        Ok(())
    }

    fn add_tree(&mut self, _name: &TreeName, _root: Root) {}

    fn drop_tree(&mut self, _name: &TreeName) {}

    fn rename_tree(&mut self, _from: &TreeName, _to: &TreeName) {}

    fn set_root(&mut self, _name: &TreeName, _root: Root) {}

    fn commit(self) -> Result<(), StoreError> {
        Ok(())
    }
}

/// The key ranges a draft's batches touched ([`Draft::edits`]): outside
/// them the view's version and the draft's are the same. Each range is
/// its first key and the key it ends before (`None`: the end of the
/// keys), none overlapping or touching another.
#[derive(Clone, Debug, Default)]
struct Touched {
    ranges: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

/// The key just after `key` and before everything under it: a range from
/// `key` to it holds `key` alone.
fn just_after(key: &[u8]) -> Vec<u8> {
    let mut after = Vec::with_capacity(key.len() + 1);
    after.extend_from_slice(key);
    after.push(0);
    after
}

/// Whether `hi` (an end, `None` the last) is at or past `lo`.
fn reaches(hi: &Option<Vec<u8>>, lo: &[u8]) -> bool {
    hi.as_deref().is_none_or(|hi| hi >= lo)
}

/// The further of two ends (`None`: the end of the keys).
fn furthest(a: Option<Vec<u8>>, b: Option<Vec<u8>>) -> Option<Vec<u8>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None,
    }
}

impl Touched {
    /// Record what `edit` can change: the subtree of its path, and for a
    /// put each ancestor it may make or turn into a list.
    fn record(&mut self, edit: &Edit) {
        match edit {
            Edit::Put { path, .. } => {
                for depth in 1..path.len() {
                    let key = key::encode(&path[..depth]);
                    let after = just_after(&key);
                    self.add(key, Some(after));
                }
                self.subtree(path);
            }
            Edit::Delete { path } => self.subtree(path),
        }
    }

    fn subtree(&mut self, path: &[Vec<u8>]) {
        if path.is_empty() {
            self.add(Vec::new(), None);
            return;
        }
        let key = key::encode(path);
        let end = key::subtree_end(&key);
        self.add(key, end);
    }

    /// Add `[lo, hi)`, joined with every range it overlaps or touches.
    fn add(&mut self, mut lo: Vec<u8>, mut hi: Option<Vec<u8>>) {
        // The range that starts before `lo`, when it reaches it.
        let before = self
            .ranges
            .range(..lo.clone())
            .next_back()
            .filter(|(_, end)| reaches(end, &lo))
            .map(|(start, end)| (start.clone(), end.clone()));
        if let Some((start, end)) = before {
            self.ranges.remove(&start);
            lo = start;
            hi = furthest(hi, end);
        }
        // The ranges that start within `[lo, hi]`.
        loop {
            let next = self
                .ranges
                .range(lo.clone()..)
                .next()
                .filter(|(start, _)| reaches(&hi, start))
                .map(|(start, end)| (start.clone(), end.clone()));
            let Some((start, end)) = next else { break };
            self.ranges.remove(&start);
            hi = furthest(hi, end);
        }
        self.ranges.insert(lo, hi);
        if self.ranges.len() > MAX_TOUCHED {
            self.coarsen();
        }
    }

    /// Join each pair of neighbouring ranges into one over the gap between
    /// them: half as many ranges, each a superset of two.
    fn coarsen(&mut self) {
        let old = std::mem::take(&mut self.ranges);
        let mut pairs = old.into_iter();
        while let Some((lo, hi)) = pairs.next() {
            match pairs.next() {
                Some((_, end)) => {
                    self.ranges.insert(lo, end);
                }
                None => {
                    self.ranges.insert(lo, hi);
                }
            }
        }
    }
}

/// A draft of one file's tree (the module doc).
pub struct Draft<B: ?Sized + 'static = PageFile> {
    pages: Arc<DraftPages<B>>,
    /// The version the draft began on: the view's.
    start: Root,
    /// The draft's version now.
    root: Root,
    /// The stamp of the last batch: above every entry the view's version
    /// holds, and one higher for each batch.
    stamp: u64,
    /// The entry a reader asks `changed_since` against: the view's.
    since: u64,
    touched: Touched,
    #[cfg(test)]
    plant: Option<Plant>,
    /// The last batch applied, which a planted restore applies again.
    #[cfg(test)]
    last: Vec<Edit>,
}

impl<B: ?Sized + 'static> fmt::Debug for Draft<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Draft")
            .field("start", &self.start)
            .field("root", &self.root)
            .field("stamp", &self.stamp)
            .finish_non_exhaustive()
    }
}

/// A version of a draft as a value ([`Draft::mark`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    root: Root,
}

/// A draft's version, owned and read-only ([`Draft::frozen`]).
pub struct Frozen<B: ?Sized + 'static = PageFile> {
    pages: Arc<DraftPages<B>>,
    root: Root,
}

impl<B: ?Sized + 'static> fmt::Debug for Frozen<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Frozen({:?})", self.root)
    }
}

impl<B: PageStore + ?Sized + 'static> Frozen<B> {
    /// The version, for reading.
    pub fn tree(&self) -> Result<Tree<'_, DraftPages<B>>, tree::Error> {
        Tree::open(&*self.pages, self.root)
    }

    pub fn root(&self) -> Root {
        self.root
    }
}

/// What one entry may hold ([`Draft::edits`]; format section 6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// The most edits.
    pub edits: usize,
    /// The largest payload, in bytes: a change of the edits alone
    /// ([`CHANGE_OVERHEAD`] and each edit's [`edit_size`]).
    pub bytes: usize,
    /// The most pages to reserve for applying the edits, as
    /// [`entry_bound`] counts them at the tree's height, when the caller
    /// sets one: the store has none of its own.
    pub pages: Option<u64>,
}

impl Bounds {
    /// Whether `edits` edits of `bytes` bytes together (a change's payload,
    /// [`CHANGE_OVERHEAD`] included) fit: what the walk asks as it goes, and
    /// what a caller asks before the work of a lower bound it knows. Each
    /// path whose node an operation will make differ from the view's is one
    /// edit at least, of [`edit_size`] bytes at least, so op73, which knows
    /// how many records it will change, can be refused before it begins.
    pub fn check(&self, edits: usize, bytes: usize) -> Result<(), TooLarge> {
        if edits > self.edits {
            return Err(TooLarge::Edits {
                at_least: edits,
                bound: self.edits,
            });
        }
        if bytes > self.bytes {
            return Err(TooLarge::Bytes {
                at_least: bytes,
                bound: self.bytes,
            });
        }
        Ok(())
    }

    /// One entry of a log set up as `config`.
    pub fn of(config: log::Config) -> Bounds {
        Bounds {
            edits: MAX_EDITS,
            bytes: usize::try_from(config.max_payload).unwrap_or(usize::MAX),
            pages: None,
        }
    }
}

/// What one entry cannot hold ([`Draft::edits`]): the bound passed, and
/// how far the edits found reached when it was passed (at least that
/// many; the walk stops there).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TooLarge {
    Edits { at_least: usize, bound: usize },
    Bytes { at_least: usize, bound: usize },
    Pages { needed: u64, bound: u64 },
}

impl fmt::Display for TooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TooLarge::Edits { at_least, bound } => {
                write!(f, "at least {at_least} edits, past one entry's {bound}")
            }
            TooLarge::Bytes { at_least, bound } => {
                write!(f, "at least {at_least} bytes, past one entry's {bound}")
            }
            TooLarge::Pages { needed, bound } => {
                write!(f, "{needed} pages to reserve, past the bound of {bound}")
            }
        }
    }
}

/// Why a draft could not be made, or its net edits found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DraftError {
    /// The view holds no file of that id.
    NoFile(u64),
    /// A read of the tree failed (a page beneath that does not read or
    /// check), or the tree refused: the draft is as it was.
    Tree(tree::Error),
    /// The net edits do not fit in one entry.
    TooLarge(TooLarge),
}

impl fmt::Display for DraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DraftError::NoFile(id) => write!(f, "the view holds no file {id}"),
            DraftError::Tree(e) => e.fmt(f),
            DraftError::TooLarge(t) => t.fmt(f),
        }
    }
}

impl std::error::Error for DraftError {}

impl From<tree::Error> for DraftError {
    fn from(e: tree::Error) -> DraftError {
        DraftError::Tree(e)
    }
}

/// The net edits of a draft ([`Draft::edits`]), with what they cost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Net {
    pub edits: Vec<Edit>,
    /// The payload of a change of these edits alone.
    pub bytes: usize,
    /// The pages [`entry_bound`] counts for applying them.
    pub pages: u64,
}

impl Draft<PageFile> {
    /// A draft of file `file`'s tree as `view` holds it. The draft keeps the
    /// view, and so its version's pages, while it or a frozen handle lives.
    pub fn of(view: &View, file: u64) -> Result<Draft<PageFile>, DraftError> {
        let root = view
            .root(TreeId::File(file))
            .ok_or(DraftError::NoFile(file))?;
        let pages = view.page_file().clone();
        Draft::with(pages, Some(view.clone()), root, view.position().index)
    }
}

impl<B: PageStore + ?Sized + 'static> Draft<B> {
    /// A draft of the tree `root` names in `beneath`, whose readers ask
    /// `changed_since` against entry `since` (at least the tree's last).
    pub fn over(beneath: Arc<B>, root: Root, since: u64) -> Result<Draft<B>, DraftError> {
        Draft::with(beneath, None, root, since)
    }

    fn with(
        beneath: Arc<B>,
        view: Option<View>,
        root: Root,
        since: u64,
    ) -> Result<Draft<B>, DraftError> {
        let last = Tree::open(&*beneath, root)?.last_entry();
        let stamp = since.max(last);
        Ok(Draft {
            pages: Arc::new(DraftPages {
                beneath,
                _view: view,
                own: RwLock::new(HashMap::new()),
                next: AtomicU64::new(u64::MAX),
            }),
            start: root,
            root,
            stamp,
            since,
            touched: Touched::default(),
            #[cfg(test)]
            plant: None,
            #[cfg(test)]
            last: Vec::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn plant(&mut self, plant: Option<Plant>) {
        self.plant = plant;
    }

    /// Apply `edits`, in order, as one batch (the module doc). On an error
    /// nothing of the batch is applied and the draft is as it was.
    pub fn apply(&mut self, edits: &[Edit]) -> Result<(), DraftError> {
        let stamp = self.stamp.checked_add(1).ok_or(tree::Error::EntryOrder {
            entry: self.stamp,
            last: self.stamp,
        })?;
        #[cfg(test)]
        let sorted;
        #[cfg(test)]
        let edits = if self.plant == Some(Plant::ReordersBatch) {
            let mut s = edits.to_vec();
            s.sort_by(|a, b| edit_path(a).cmp(edit_path(b)));
            sorted = s;
            &sorted[..]
        } else {
            edits
        };
        let mut unit = Unit {
            numbers: &self.pages.next,
            written: Vec::new(),
        };
        let root = tree::apply(&*self.pages, &mut unit, Some(self.root), stamp, edits)?;
        let written = unit.written;
        #[cfg(test)]
        if self.plant == Some(Plant::WritesBeneath) {
            if let Ok(mut beneath) = self.pages.beneath.begin() {
                if tree::apply(
                    &*self.pages.beneath,
                    &mut beneath,
                    Some(self.start),
                    stamp,
                    edits,
                )
                .is_ok()
                {
                    let _ = beneath.commit();
                }
            }
        }
        self.pages.keep(written);
        for edit in edits {
            self.touched.record(edit);
        }
        self.root = root;
        self.stamp = stamp;
        #[cfg(test)]
        {
            self.last = edits.to_vec();
        }
        Ok(())
    }

    /// The draft's version, for reading: every read a tree offers, its
    /// `changed_since` true for what the draft changed against
    /// [`Self::since`].
    pub fn tree(&self) -> Result<Tree<'_, DraftPages<B>>, DraftError> {
        Ok(Tree::open(&*self.pages, self.root)?)
    }

    /// The view's version.
    pub fn start(&self) -> Root {
        self.start
    }

    /// The draft's version.
    pub fn root(&self) -> Root {
        self.root
    }

    /// The entry the view's version is of: the one to ask
    /// `changed_since` against.
    pub fn since(&self) -> u64 {
        self.since
    }

    /// The pages the draft wrote and holds, every batch's (format 6.7,
    /// "Memory").
    pub fn pages(&self) -> usize {
        self.pages.len()
    }

    /// The draft's version as a value, to put back ([`Self::restore`]).
    pub fn mark(&self) -> Mark {
        Mark { root: self.root }
    }

    /// The draft as it was at `mark`, which this draft gave, exactly. The
    /// record of touched ranges keeps what was added since: it only grows,
    /// and a range touched only after the mark holds the same keys in both
    /// versions again.
    pub fn restore(&mut self, mark: &Mark) {
        self.root = mark.root;
        #[cfg(test)]
        if self.plant == Some(Plant::RestoreKeepsLater) && !self.last.is_empty() {
            let last = std::mem::take(&mut self.last);
            let _ = self.apply(&last);
        }
    }

    /// The draft's version now, owned and read-only: later batches leave
    /// it as it is.
    pub fn frozen(&self) -> Frozen<B> {
        Frozen {
            pages: Arc::clone(&self.pages),
            root: self.root,
        }
    }

    /// The edits of the one entry that makes the view's version into the
    /// draft's (format section 6.7, "The net edits"), within `bounds`, or
    /// why not.
    ///
    /// Writing V for the view's version and D for the draft's, in key order:
    /// a delete of each node of V that D lacks whose parent D has, under no
    /// node put again; a put of each node of D whose kind or value differs
    /// from V's (or that V lacks); and where V's node had children, a put
    /// of every node of D under it after it. Applied in that order no put
    /// makes or changes an ancestor (its parent is in both alike, or was
    /// put before it), no delete removes a parent of a later put, and
    /// `tree::apply` makes D from V node for node. The walk reads only the
    /// touched ranges; past a bound it stops, refused.
    pub fn edits(&self, bounds: &Bounds) -> Result<Net, DraftError> {
        let mut out = Net {
            edits: Vec::new(),
            bytes: CHANGE_OVERHEAD,
            pages: 0,
        };
        if self.root == self.start {
            return Ok(out);
        }
        let before = Tree::open(&*self.pages, self.start)?;
        let after = Tree::open(&*self.pages, self.root)?;
        for (lo, hi) in &self.touched.ranges {
            let lo = if lo.is_empty() {
                Bound::Unbounded
            } else {
                Bound::Included(lo.as_slice())
            };
            let hi = hi.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            let old = before.range(lo, hi, Direction::Forward).peekable();
            let new = after.range(lo, hi, Direction::Forward).peekable();
            self.walk(old, new, bounds, &mut out)?;
        }
        let height = before.height();
        out.pages = entry_bound(&out.edits, height);
        if let Some(bound) = bounds.pages {
            if out.pages > bound {
                return Err(DraftError::TooLarge(TooLarge::Pages {
                    needed: out.pages,
                    bound,
                }));
            }
        }
        Ok(out)
    }

    /// The net edits of one touched range: a merge of V's items (`old`)
    /// and D's (`new`) in key order ([`Self::edits`]).
    fn walk(
        &self,
        mut old: Peekable<Cursor<'_, '_, DraftPages<B>>>,
        mut new: Peekable<Cursor<'_, '_, DraftPages<B>>>,
        bounds: &Bounds,
        out: &mut Net,
    ) -> Result<(), DraftError> {
        // The nodes above the current one that decide for what is under
        // them: put again (V's children went with the put) or deleted.
        let mut above: Vec<(Vec<u8>, Above)> = Vec::new();
        loop {
            let old_key = peek_key(&mut old)?;
            let new_key = peek_key(&mut new)?;
            let key = match (&old_key, &new_key) {
                (None, None) => return Ok(()),
                (Some(k), None) | (None, Some(k)) => k.clone(),
                (Some(a), Some(b)) => a.min(b).clone(),
            };
            let was = if old_key.as_ref() == Some(&key) {
                old.next().transpose()?.map(|item| item.node)
            } else {
                None
            };
            let is = if new_key.as_ref() == Some(&key) {
                new.next().transpose()?.map(|item| item.node)
            } else {
                None
            };
            while above
                .last()
                .is_some_and(|(k, _)| !(key.starts_with(k) && key.len() > k.len()))
            {
                above.pop();
            }
            let put_again = above.iter().any(|(_, a)| *a == Above::PutAgain);
            let gone = above.iter().any(|(_, a)| *a == Above::Gone);
            let edit = match (was, is) {
                (_, Some(node)) if put_again => Some(put(&key, node)),
                (was, Some(node)) => {
                    let differs = was.as_ref() != Some(&node);
                    #[cfg(test)]
                    let differs = differs || self.plant == Some(Plant::PutsUnchanged);
                    if differs {
                        if was.is_some() && has_under(&mut old, &key)? {
                            above.push((key.clone(), Above::PutAgain));
                        }
                        Some(put(&key, node))
                    } else {
                        None
                    }
                }
                (Some(_), None) if put_again || gone => None,
                (Some(_), None) => {
                    above.push((key.clone(), Above::Gone));
                    #[cfg(test)]
                    if self.plant == Some(Plant::OmitsDeletes) {
                        continue;
                    }
                    Some(Edit::delete(path_of(&key)))
                }
                (None, None) => None,
            };
            if let Some(edit) = edit {
                let size = edit_size(&edit);
                out.bytes = out.bytes.saturating_add(size);
                out.edits.push(edit);
                bounds
                    .check(out.edits.len(), out.bytes)
                    .map_err(DraftError::TooLarge)?;
            }
        }
    }
}

/// What a node above decides for the nodes under it ([`Draft::edits`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Above {
    /// Put again, its children in V gone with the put: every node of D
    /// under it is put again.
    PutAgain,
    /// Deleted: nothing under it is in D, and its delete took V's.
    Gone,
}

fn peek_key<'t, S: PageStore + ?Sized>(
    items: &mut Peekable<Cursor<'t, '_, S>>,
) -> Result<Option<Vec<u8>>, tree::Error> {
    match items.peek() {
        None => Ok(None),
        Some(Ok(item)) => Ok(Some(item.key.as_bytes().to_vec())),
        Some(Err(_)) => match items.next() {
            Some(Err(e)) => Err(e),
            _ => Ok(None),
        },
    }
}

/// Whether the next item of `items` is under `key`.
fn has_under<S: PageStore + ?Sized>(
    items: &mut Peekable<Cursor<'_, '_, S>>,
    key: &[u8],
) -> Result<bool, tree::Error> {
    Ok(peek_key(items)?.is_some_and(|next| next.starts_with(key) && next.len() > key.len()))
}

fn path_of(key: &[u8]) -> Vec<Vec<u8>> {
    key::decode(key).unwrap_or_default()
}

fn put(key: &[u8], node: Node) -> Edit {
    Edit::Put {
        path: path_of(key),
        node,
    }
}

#[cfg(test)]
fn edit_path(edit: &Edit) -> &[Vec<u8>] {
    match edit {
        Edit::Put { path, .. } | Edit::Delete { path } => path,
    }
}
