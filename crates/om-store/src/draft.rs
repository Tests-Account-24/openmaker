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
//! **What it holds.** Exactly the pages its live versions reach: its
//! present version, each [`Mark`] and each [`Frozen`] handle still alive.
//! Each draft page counts the live versions and draft pages that refer to
//! it, and goes when the count falls to zero, with what only it reached.
//!
//! **Marks and loans.** [`Draft::mark`] keeps the draft's version while
//! the mark is held, and [`Draft::restore`] puts it back, exactly (a
//! savepoint); [`Draft::frozen`] hands it out, owned and read-only, to a
//! reader that holds it while the draft is written elsewhere (a loan).
//!
//! **The net edits.** [`Draft::edits`] gives the edits of one entry that
//! makes the view's version into the draft's: a function of the two
//! versions alone, in key order, each legal where it stands
//! ([`Draft::edits`] says the rule and why). They are found by a walk that
//! skips every subtree the two versions share, so their cost is what the
//! operation changed, not the file (`tree::diff`).
//!
//! **Pages that disagree.** A batch and the walk hold the pages they enter
//! to a read's rules (`tree`'s module doc; format section 2.6, "What a
//! write sees"): on a version whose pages disagree, [`Draft::apply`] or
//! [`Draft::edits`] fails as malformed, naming the page, wherever a read
//! of the keys the batches touch fails, and the net edits a draft gives
//! are the change it made, never edits of what it did not touch.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fmt;
use std::iter::Peekable;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::apply::TreeId;
use crate::entry::{edit_size, CHANGE_OVERHEAD, MAX_EDITS};
use crate::log;
use crate::page::{
    EntryPages, Fault, Hash, Page, PageFault, PageNo, PageStore, Release, Root, StoreError,
    TreeName,
};
use crate::pagefile::{entry_bound, PageFile};
use crate::store::View;
use crate::tree::diff::{self, Outside, PageId, Raw};
use crate::tree::{self, key, Direction, Edit, Node, Tree};

/// A defect planted for a test to find (each claim's test, `tests`).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plant {
    /// A batch is applied with its edits sorted by path, not in order.
    ReordersBatch,
    /// Each applied batch is also applied, and committed, in the store
    /// beneath.
    WritesBeneath,
    /// A restore puts the mark's version back, then applies again the last
    /// batch applied after it.
    RestoreKeepsLater,
    /// The net edits leave out every delete.
    OmitsDeletes,
    /// The net edits put every node of the leaves they read that the draft
    /// holds, whether it differs or not.
    PutsUnchanged,
    /// A page whose count falls to zero is released, but not the draft
    /// pages only it reached.
    ReleasesLate,
}

/// A draft page and how many live versions and draft pages refer to it.
struct Held {
    page: Arc<Page>,
    refs: u64,
}

/// The pages a draft reads: its own, in memory, then those of the store
/// beneath. A [`PageStore`] for reading only: it opens no unit of work
/// and holds no trees.
pub struct DraftPages<B: ?Sized> {
    beneath: Arc<B>,
    /// The view whose version the draft began on, kept so that its pin
    /// keeps the version's pages from reuse while the draft or a handle of
    /// one of its versions lives.
    _view: Option<View>,
    own: Mutex<HashMap<PageId, Held>>,
    /// The next number a draft page takes, counting down from the top of
    /// the range: never one the page file gives, and looked up with the
    /// page's hash besides, so a page beneath with the same number is not
    /// taken for it.
    next: AtomicU64,
    #[cfg(test)]
    late: std::sync::atomic::AtomicBool,
}

impl<B: ?Sized> fmt::Debug for DraftPages<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DraftPages({} pages)", self.len())
    }
}

impl<B: ?Sized> DraftPages<B> {
    fn own(&self) -> MutexGuard<'_, HashMap<PageId, Held>> {
        // A panic while the lock was held leaves the counts as they were
        // or one page further along a release: never a page released that
        // a live version reaches.
        self.own.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn len(&self) -> usize {
        self.own().len()
    }

    /// Take the pages a batch wrote, counting the draft pages each refers
    /// to; none of them is reached by a live version yet.
    fn keep(&self, pages: &[Arc<Page>]) {
        let mut own = self.own();
        for page in pages {
            own.insert(
                (page.number(), page.hash()),
                Held {
                    page: Arc::clone(page),
                    refs: 0,
                },
            );
        }
        for page in pages {
            for id in page.references() {
                if let Some(held) = own.get_mut(&id) {
                    held.refs += 1;
                }
            }
        }
    }

    /// A live version reaches `root`.
    fn hold(&self, root: Root) {
        if let Some(held) = self.own().get_mut(&(root.page, root.hash)) {
            held.refs += 1;
        }
    }

    /// A live version no longer reaches `root`: release what only it
    /// reached.
    fn let_go(&self, root: Root) {
        let mut own = self.own();
        let id = (root.page, root.hash);
        let Some(held) = own.get_mut(&id) else {
            return;
        };
        debug_assert!(held.refs > 0, "a draft page let go more than held");
        held.refs = held.refs.saturating_sub(1);
        if held.refs == 0 {
            self.release(&mut own, id);
        }
    }

    /// Release the pages among `ids` that nothing refers to.
    fn release_unreached(&self, ids: &[PageId]) {
        let mut own = self.own();
        for id in ids {
            if own.get(id).is_some_and(|held| held.refs == 0) {
                self.release(&mut own, *id);
            }
        }
    }

    /// Release `id`, whose count is zero, and each draft page whose count
    /// that takes to zero.
    fn release(&self, own: &mut HashMap<PageId, Held>, id: PageId) {
        let mut gone = vec![id];
        while let Some(id) = gone.pop() {
            let Some(held) = own.remove(&id) else {
                continue;
            };
            #[cfg(test)]
            if self.late.load(Ordering::Relaxed) {
                continue;
            }
            for child in held.page.references() {
                if let Some(c) = own.get_mut(&child) {
                    debug_assert!(c.refs > 0, "a draft page referred to more than counted");
                    c.refs = c.refs.saturating_sub(1);
                    if c.refs == 0 {
                        gone.push(child);
                    }
                }
            }
        }
    }

    fn own_page(&self, number: PageNo, hash: &Hash) -> Option<Arc<Page>> {
        self.own()
            .get(&(number, *hash))
            .map(|held| Arc::clone(&held.page))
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
/// nothing: what the new version no longer reaches is the view's, or the
/// draft's own, which the draft releases by counting (`DraftPages`).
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

/// A version of a draft kept alive: it holds its root until dropped.
struct Version<B: ?Sized + 'static> {
    pages: Arc<DraftPages<B>>,
    root: Root,
}

impl<B: ?Sized + 'static> Drop for Version<B> {
    fn drop(&mut self) {
        self.pages.let_go(self.root);
    }
}

/// A draft's version kept while the mark is held ([`Draft::mark`]): a
/// savepoint. Clones share one hold; the last dropped releases the pages
/// only it reached.
pub struct Mark<B: ?Sized + 'static = PageFile> {
    version: Arc<Version<B>>,
}

impl<B: ?Sized + 'static> Clone for Mark<B> {
    fn clone(&self) -> Self {
        Mark {
            version: Arc::clone(&self.version),
        }
    }
}

impl<B: ?Sized + 'static> fmt::Debug for Mark<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mark({:?})", self.version.root)
    }
}

impl<B: ?Sized + 'static> Mark<B> {
    pub fn root(&self) -> Root {
        self.version.root
    }
}

/// A draft's version, owned and read-only ([`Draft::frozen`]), also after
/// the draft is dropped.
pub struct Frozen<B: ?Sized + 'static = PageFile> {
    version: Arc<Version<B>>,
}

impl<B: ?Sized + 'static> Clone for Frozen<B> {
    fn clone(&self) -> Self {
        Frozen {
            version: Arc::clone(&self.version),
        }
    }
}

impl<B: ?Sized + 'static> fmt::Debug for Frozen<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Frozen({:?})", self.version.root)
    }
}

impl<B: PageStore + ?Sized + 'static> Frozen<B> {
    /// The version, for reading.
    pub fn tree(&self) -> Result<Tree<'_, DraftPages<B>>, tree::Error> {
        Tree::open(&*self.version.pages, self.version.root)
    }

    pub fn root(&self) -> Root {
        self.version.root
    }

    /// The pages the version is read from, for a reader of its own (one
    /// that opens [`Self::root`] in them itself, as a server's view does).
    pub fn reader(&self) -> &DraftPages<B> {
        &self.version.pages
    }
}

/// A draft of one file's tree (the module doc).
pub struct Draft<B: ?Sized + 'static = PageFile> {
    pages: Arc<DraftPages<B>>,
    /// The version the draft began on: the view's.
    start: Root,
    /// The draft's version now, which the draft holds.
    root: Root,
    /// The stamp of the last batch: above every entry the view's version
    /// holds, and one higher for each batch.
    stamp: u64,
    /// The entry the view's version is of, at least the tree's last: every
    /// page of the view's version is stamped at or below it, every page a
    /// batch writes above it.
    since: u64,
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

impl<B: ?Sized + 'static> Drop for Draft<B> {
    fn drop(&mut self) {
        self.pages.let_go(self.root);
    }
}

/// What one entry may hold ([`Draft::edits`]; format section 6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// The most edits.
    pub edits: usize,
    /// The largest payload, in bytes, of a change of the edits alone
    /// ([`CHANGE_OVERHEAD`] and each edit's [`edit_size`]): what else the
    /// entry carries is taken off it ([`Bounds::leaving`]).
    pub bytes: usize,
    /// The most pages to reserve for applying the edits, as
    /// [`entry_bound`] counts them at the tree's height, when the caller
    /// sets one: the store has none of its own.
    pub pages: Option<u64>,
}

impl Bounds {
    /// One entry of a log set up as `config`, of tree edits alone, as the
    /// store engine's entries are on one server.
    pub fn of(config: log::Config) -> Bounds {
        Bounds {
            edits: MAX_EDITS,
            bytes: usize::try_from(config.max_payload).unwrap_or(usize::MAX),
            pages: None,
        }
    }

    /// These bounds with `bytes` of the entry taken by what else it
    /// carries: an operation's id, its reply, notices and lock edits
    /// (format section 5.2), which the caller knows and the draft does not.
    pub fn leaving(self, bytes: usize) -> Bounds {
        Bounds {
            bytes: self.bytes.saturating_sub(bytes),
            ..self
        }
    }

    /// Whether `edits` edits of `bytes` bytes together (a change's payload,
    /// [`CHANGE_OVERHEAD`] included) fit: what the walk asks as it goes, and
    /// what a caller asks before the work of a lower bound it knows. Each
    /// node an operation will put that the view lacks, or holds with
    /// another kind or value, is one edit, of [`edit_size`] bytes at least,
    /// so op73, which knows how many records it will give a new value, can
    /// be refused before it begins. Nodes that go are no such bound: a node
    /// deleted with everything under it is one edit, however much it held.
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
    /// A mark of another draft: nothing was done.
    NotItsMark,
}

impl fmt::Display for DraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DraftError::NoFile(id) => write!(f, "the view holds no file {id}"),
            DraftError::Tree(e) => e.fmt(f),
            DraftError::TooLarge(t) => t.fmt(f),
            DraftError::NotItsMark => f.write_str("a mark of another draft"),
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
    /// The items the walk read, of both versions: what the operation
    /// changed, and the rest of the leaves it changed them in.
    pub walked: usize,
}

impl Draft<PageFile> {
    /// A draft of file `file`'s tree as `view` holds it. The draft keeps the
    /// view, and so its version's pages, while it or a handle of one of its
    /// versions lives.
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
    /// `changed_since` against entry `since` (taken as the tree's last
    /// when below it).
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
        let since = since.max(last);
        Ok(Draft {
            pages: Arc::new(DraftPages {
                beneath,
                _view: view,
                own: Mutex::new(HashMap::new()),
                next: AtomicU64::new(u64::MAX),
                #[cfg(test)]
                late: std::sync::atomic::AtomicBool::new(false),
            }),
            start: root,
            root,
            stamp: since,
            since,
            #[cfg(test)]
            plant: None,
            #[cfg(test)]
            last: Vec::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn plant(&mut self, plant: Option<Plant>) {
        self.plant = plant;
        self.pages
            .late
            .store(plant == Some(Plant::ReleasesLate), Ordering::Relaxed);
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
        let ids: Vec<PageId> = written.iter().map(|p| (p.number(), p.hash())).collect();
        self.pages.keep(&written);
        self.pages.hold(root);
        self.pages.let_go(self.root);
        self.pages.release_unreached(&ids);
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

    /// The pages the draft reads, its own and those beneath: the page
    /// store any of its versions is read from by a reader of its own (one
    /// that opens [`Self::root`] in them itself, as a server's view does).
    pub fn reader(&self) -> &DraftPages<B> {
        &self.pages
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

    /// The draft pages held: those its present version, its marks and its
    /// frozen handles reach (format 6.7, "Releasing pages").
    pub fn pages(&self) -> usize {
        self.pages.len()
    }

    /// The draft's version, kept while the mark is held, to put back
    /// ([`Self::restore`]).
    pub fn mark(&self) -> Mark<B> {
        Mark {
            version: self.version(),
        }
    }

    fn version(&self) -> Arc<Version<B>> {
        self.pages.hold(self.root);
        Arc::new(Version {
            pages: Arc::clone(&self.pages),
            root: self.root,
        })
    }

    /// The draft as it was at `mark`, exactly; refused for a mark of
    /// another draft.
    pub fn restore(&mut self, mark: &Mark<B>) -> Result<(), DraftError> {
        if !Arc::ptr_eq(&mark.version.pages, &self.pages) {
            return Err(DraftError::NotItsMark);
        }
        let root = mark.version.root;
        self.pages.hold(root);
        self.pages.let_go(self.root);
        self.root = root;
        #[cfg(test)]
        if self.plant == Some(Plant::RestoreKeepsLater) && !self.last.is_empty() {
            let last = std::mem::take(&mut self.last);
            let _ = self.apply(&last);
        }
        Ok(())
    }

    /// The draft's version now, owned and read-only: later batches leave
    /// it as it is.
    pub fn frozen(&self) -> Frozen<B> {
        Frozen {
            version: self.version(),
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
    /// `tree::apply` makes D from V node for node.
    ///
    /// The walk skips every subtree the two versions share (`tree::diff`):
    /// an item there is in both, alike, and can be no edit. Past a bound it
    /// stops, refused.
    pub fn edits(&self, bounds: &Bounds) -> Result<Net, DraftError> {
        let mut out = Net {
            edits: Vec::new(),
            bytes: CHANGE_OVERHEAD,
            pages: 0,
            walked: 0,
        };
        // A change of no edits is a payload too: what else the entry
        // carries can leave less than that, whether the draft never changed
        // or its walk finds nothing (a node put and deleted again).
        bounds
            .check(0, CHANGE_OVERHEAD)
            .map_err(DraftError::TooLarge)?;
        if self.root == self.start {
            return Ok(out);
        }
        let before = Tree::open(&*self.pages, self.start)?;
        let after = Tree::open(&*self.pages, self.root)?;
        let shared = diff::shared(&*self.pages, self.root, self.since)?;
        let old = diff::outside(&*self.pages, self.start, &shared, diff::Side::Before)?;
        let new = diff::outside(&*self.pages, self.root, &shared, diff::Side::After)?;
        let (old, new) = (old.peekable(), new.peekable());
        self.walk(&before, &after, old, new, bounds, &mut out)?;
        out.pages = entry_bound(&out.edits, before.height());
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

    /// The net edits: a merge of V's items (`old`) and D's (`new`) outside
    /// the subtrees they share, in key order ([`Self::edits`]). Items are
    /// compared where their pages hold them; a node is read whole only
    /// where the bytes differ or spill, and a path only for an edit.
    fn walk(
        &self,
        before: &Tree<'_, DraftPages<B>>,
        after: &Tree<'_, DraftPages<B>>,
        mut old: Peekable<Outside<'_, DraftPages<B>>>,
        mut new: Peekable<Outside<'_, DraftPages<B>>>,
        bounds: &Bounds,
        out: &mut Net,
    ) -> Result<(), DraftError> {
        let pages = &*self.pages;
        // The nodes of V above the current one that D lacks: what is under
        // them went with their delete.
        let mut gone: Vec<Vec<u8>> = Vec::new();
        loop {
            let order = match (peek(&mut old)?, peek(&mut new)?) {
                (None, None) => return Ok(()),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(a), Some(b)) => a.key().cmp(b.key()),
            };
            let was = match order {
                std::cmp::Ordering::Greater => None,
                _ => old.next().transpose()?,
            };
            let is = match order {
                std::cmp::Ordering::Less => None,
                _ => new.next().transpose()?,
            };
            out.walked += usize::from(was.is_some()) + usize::from(is.is_some());
            let Some(at) = is.as_ref().or(was.as_ref()) else {
                continue;
            };
            let key = at.key();
            while gone.last().is_some_and(|k| !is_under(key, k)) {
                gone.pop();
            }
            match (&was, &is) {
                (_, Some(now)) => {
                    if let Some(then) = &was {
                        let same = match then.same_inline(now) {
                            Some(same) => same,
                            None => diff::node_of(pages, then)? == diff::node_of(pages, now)?,
                        };
                        #[cfg(test)]
                        let same = same && self.plant != Some(Plant::PutsUnchanged);
                        if same {
                            continue;
                        }
                    }
                    let node = diff::node_of(pages, now)?;
                    let had_children = was.is_some() && has_under(before, key)?;
                    let path = diff::path_of(key, now.page())?;
                    emit(out, put(path.clone(), node), bounds)?;
                    if had_children {
                        // The put took V's children: every node of D under
                        // it is put again, shared pages or not, and the
                        // walk goes on past its subtree.
                        self.put_again(after, &path, out, bounds)?;
                        out.walked += skip_under(&mut old, key)?;
                        out.walked += skip_under(&mut new, key)?;
                    }
                }
                (Some(_), None) if !gone.is_empty() => {}
                (Some(then), None) => {
                    let path = diff::path_of(key, then.page())?;
                    gone.push(key.to_vec());
                    #[cfg(test)]
                    if self.plant == Some(Plant::OmitsDeletes) {
                        continue;
                    }
                    emit(out, Edit::delete(path), bounds)?;
                }
                (None, None) => {}
            }
        }
    }

    /// Put every node of D under `path` again, in key order.
    fn put_again(
        &self,
        after: &Tree<'_, DraftPages<B>>,
        path: &[Vec<u8>],
        out: &mut Net,
        bounds: &Bounds,
    ) -> Result<(), DraftError> {
        let malformed = |why| {
            tree::Error::Page(PageFault {
                page: self.root.page,
                hash: self.root.hash,
                fault: Fault::Malformed(why),
            })
        };
        let mut items = after.walk(path);
        // The node itself first, and its read's error with it: an adapter
        // that skips it (`Iterator::skip`) would drop an error there and end
        // the walk early, as if the subtree had nothing more.
        match items.next() {
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
            None => return Err(malformed("a node put again that the draft lacks").into()),
        }
        for item in items {
            let item = item?;
            let under = diff::path_of(item.key.as_bytes(), (self.root.page, self.root.hash))?;
            out.walked += 1;
            emit(out, put(under, item.node), bounds)?;
        }
        Ok(())
    }
}

/// Add `edit` to the net edits, refused once they pass a bound.
fn emit(out: &mut Net, edit: Edit, bounds: &Bounds) -> Result<(), DraftError> {
    out.bytes = out.bytes.saturating_add(edit_size(&edit));
    out.edits.push(edit);
    bounds
        .check(out.edits.len(), out.bytes)
        .map_err(DraftError::TooLarge)
}

/// Whether `key` is under `above`, a whole key.
fn is_under(key: &[u8], above: &[u8]) -> bool {
    key.len() > above.len() && key.starts_with(above)
}

/// The next item of `items`, left in place, or its error taken.
fn peek<'p, S: PageStore + ?Sized>(
    items: &'p mut Peekable<Outside<'_, S>>,
) -> Result<Option<&'p Raw>, tree::Error> {
    if matches!(items.peek(), Some(Err(_))) {
        if let Some(Err(e)) = items.next() {
            return Err(e);
        }
    }
    Ok(items.peek().and_then(|item| item.as_ref().ok()))
}

/// Take the items of `items` under `key`, counting them.
fn skip_under<S: PageStore + ?Sized>(
    items: &mut Peekable<Outside<'_, S>>,
    key: &[u8],
) -> Result<usize, tree::Error> {
    let mut n = 0;
    while peek(items)?.is_some_and(|next| is_under(next.key(), key)) {
        items.next().transpose()?;
        n += 1;
    }
    Ok(n)
}

/// Whether the version `tree` holds a node under `key`: one seek.
fn has_under<S: PageStore + ?Sized>(tree: &Tree<'_, S>, key: &[u8]) -> Result<bool, tree::Error> {
    let end = key::subtree_end(key);
    let hi = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    match tree
        .range(Bound::Excluded(key), hi, Direction::Forward)
        .next()
    {
        None => Ok(false),
        Some(Ok(_)) => Ok(true),
        Some(Err(e)) => Err(e),
    }
}

fn put(path: Vec<Vec<u8>>, node: Node) -> Edit {
    Edit::Put { path, node }
}

#[cfg(test)]
fn edit_path(edit: &Edit) -> &[Vec<u8>] {
    match edit {
        Edit::Put { path, .. } | Edit::Delete { path } => path,
    }
}
