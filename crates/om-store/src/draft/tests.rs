//! Tests of drafts (format section 6.7). Each of five claims has a seeded
//! check against a model, run by its own test, and a defect planted in the
//! draft ([`Plant`]) that only its check finds
//! (`each_planted_defect_is_found_by_its_own_check_alone`):
//!
//! 1. reads of a draft are those of the tree `tree::apply` makes of the
//!    same batches in real units of work (planted: a batch reordered);
//! 2. the net edits are a function of the two versions alone, and applied
//!    in one unit they make the draft's version (planted: deletes left out;
//!    puts of nodes that did not change);
//! 3. nothing of a draft reaches the store beneath, whatever happens
//!    (planted: each batch also committed there);
//! 4. a mark restored is the draft as it was, and a frozen version stays as
//!    it was (planted: a restore that applies the last batch again);
//! 5. a draft holds exactly the pages its present version, its marks and
//!    its frozen handles reach (planted: a release that leaves what only
//!    the released page reached).
//!
//! Claims 1 and 2 run on two generators: the page trees' own
//! (`tests/support/gen.rs`: paths of every size class sharing prefixes,
//! spilled keys and values, empty lists, deep paths), and one of tall
//! trees (keys of about 4 KB that share their first 3,990 bytes, spilled
//! keys and values up to the largest), whose height each run asserts.
//! `OM_STORE_SEEDS` raises the seeds, as for the trees.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Bound;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use super::*;
use crate::entry::{Change, FileEvent, Payload};
use crate::page::{MemStore, Numbering, MAX_KEY, MAX_VALUE};
use crate::sim::Sim;
use crate::store::{self, Store, WriteError};
use crate::sys::Fs;
use crate::tree::MAX_DEPTH;

// Shared with `tests/trees.rs`, which uses all of it; these tests use part.
#[allow(dead_code)]
#[path = "../../tests/support/gen.rs"]
mod gen;
use gen::{env, Gen, Model, Path, Rng};

/// Entries of the tree a draft begins on, and batches of a draft.
fn base_entries() -> u64 {
    env("OM_DRAFT_BASE", 30)
}

fn batches() -> u64 {
    env("OM_DRAFT_BATCHES", 24)
}

fn seeds() -> Vec<u64> {
    gen::seeds().into_iter().chain([7, 11]).collect()
}

/// The two generators of claims 1 and 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// The page trees' own generator.
    Mixed,
    /// Tall trees: long keys sharing their first bytes.
    Tall,
}

/// The height a tall tree's base reaches at least, asserted.
const TALL_HEIGHT: usize = 5;

/// A generator of tall trees: every top-level key 3,990 shared bytes and
/// 4 of its own (or 222, which spills the key), so that separators are
/// about 4 KB and an index page holds a few; children of short segments
/// under them; values of every size up to the largest.
struct Tall {
    rng: Rng,
    shared: Vec<u8>,
}

impl Tall {
    fn new(seed: u64) -> Tall {
        let mut rng = Rng(seed ^ 0x7a11_7a11);
        let shared = rng.bytes(3_990);
        Tall { rng, shared }
    }

    fn top(&mut self) -> Vec<u8> {
        let mut key = self.shared.clone();
        let own = if self.rng.percent(10) { 222 } else { 4 };
        key.extend(self.rng.bytes(own));
        key
    }

    fn path(&mut self, model: &Model) -> Path {
        if !model.nodes.is_empty() && self.rng.percent(30) {
            let n = self.rng.below(model.nodes.len());
            let mut path = model.nodes.keys().nth(n).cloned().unwrap_or_default();
            if path.len() < 3 && self.rng.percent(40) {
                let n = self.rng.range(0, 3);
                path.push(self.rng.bytes(n));
            }
            return path;
        }
        vec![self.top()]
    }

    fn value(&mut self) -> Vec<u8> {
        let n = match self.rng.below(100) {
            0..=59 => self.rng.range(0, 64),
            60..=89 => self.rng.range(100, 2_000),
            90..=97 => self.rng.range(4_000, 20_000),
            _ => self.rng.range(60_000, MAX_VALUE),
        };
        self.rng.bytes(n)
    }

    fn entry(&mut self, model: &Model) -> Vec<Edit> {
        let n = self.rng.range(1, 12);
        let mut scratch = model.clone();
        (0..n)
            .map(|_| {
                let edit = if !scratch.nodes.is_empty() && self.rng.percent(20) {
                    let i = self.rng.below(scratch.nodes.len());
                    Edit::delete(scratch.nodes.keys().nth(i).cloned().unwrap_or_default())
                } else {
                    let path = self.path(&scratch);
                    let node = match self.rng.below(10) {
                        0..=6 => Node::Value(self.value()),
                        7..=8 => Node::List,
                        _ => Node::Both(self.value()),
                    };
                    Edit::Put { path, node }
                };
                scratch.apply(0, &edit);
                edit
            })
            .collect()
    }
}

/// One of the two generators.
enum Source {
    Mixed(Box<Gen>),
    Tall(Box<Tall>),
}

impl Source {
    fn entry(&mut self, model: &Model) -> Vec<Edit> {
        match self {
            Source::Mixed(g) => g.entry(model),
            Source::Tall(t) => t.entry(model),
        }
    }

    fn path(&mut self, model: &Model) -> Path {
        match self {
            Source::Mixed(g) => g.path(model),
            Source::Tall(t) => t.path(model),
        }
    }
}

/// Applies `edits` as entry `entry` in a unit of work of `store`'s own,
/// committed: what an entry does.
fn real<S: PageStore + ?Sized>(
    store: &S,
    root: Option<Root>,
    entry: u64,
    edits: &[Edit],
) -> Result<Root, tree::Error> {
    let mut unit = store.begin()?;
    let new = tree::apply(store, &mut unit, root, entry, edits)?;
    unit.commit()?;
    Ok(new)
}

/// The tree `seed` draws with `shape`, in a store of its own: the same
/// pages and hashes for the same seed, numbered sequentially or scattered
/// by the seed. A tall tree is held to [`TALL_HEIGHT`].
fn base(seed: u64, shape: Shape) -> (Arc<MemStore>, Root, Model, Source, u64) {
    let numbering = if seed % 2 == 0 {
        Numbering::Sequential
    } else {
        Numbering::Scattered(seed)
    };
    let store = Arc::new(MemStore::new(numbering));
    let (mut source, entries) = match shape {
        Shape::Mixed => (Source::Mixed(Box::new(Gen::new(seed))), base_entries()),
        Shape::Tall => (Source::Tall(Box::new(Tall::new(seed))), 320),
    };
    let mut model = Model::default();
    let mut root = real(&*store, None, 1, &[]).expect("an empty tree");
    let mut entry = 1;
    for _ in 0..entries {
        entry += 1;
        let edits = source.entry(&model);
        root = real(&*store, Some(root), entry, &edits).expect("the base's entry");
        for edit in &edits {
            model.apply(entry, edit);
        }
    }
    if shape == Shape::Tall {
        let height = Tree::open(&*store, root).expect("open").height();
        assert!(
            height >= TALL_HEIGHT,
            "seed {seed}: the tall generator made a tree of {height} levels"
        );
    }
    (store, root, model, source, entry)
}

type Listing = Vec<(Path, Node)>;

fn listing<S: PageStore + ?Sized>(tree: &Tree<'_, S>) -> Result<Listing, String> {
    tree.walk::<Vec<u8>>(&[])
        .map(|item| item.map(|item| (item.key.path(), item.node)))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("a walk failed: {e}"))
}

fn map(listing: &Listing) -> BTreeMap<Path, Node> {
    listing.iter().cloned().collect()
}

fn fail(what: impl std::fmt::Display) -> String {
    what.to_string()
}

/// The net edits from `v` to `d`, as format section 6.7 states them,
/// worked out over plain maps of every node: the second opinion on
/// [`Draft::edits`], which walks only what the two versions do not share.
fn canon(v: &BTreeMap<Path, Node>, d: &BTreeMap<Path, Node>) -> Vec<Edit> {
    let keys: BTreeSet<&Path> = v.keys().chain(d.keys()).collect();
    let mut out = Vec::new();
    let mut again: Vec<&Path> = Vec::new();
    let mut gone: Vec<&Path> = Vec::new();
    let under = |set: &[&Path], p: &Path| set.iter().any(|a| p.len() > a.len() && p.starts_with(a));
    for p in keys {
        let put_again = under(&again, p);
        let deleted = under(&gone, p);
        match (v.get(p), d.get(p)) {
            (_, Some(n)) if put_again => out.push(Edit::Put {
                path: p.clone(),
                node: n.clone(),
            }),
            (was, Some(n)) if was != Some(n) => {
                let had_children = v
                    .range(p.clone()..)
                    .nth(1)
                    .is_some_and(|(q, _)| q.starts_with(p));
                if was.is_some() && had_children {
                    again.push(p);
                }
                out.push(Edit::Put {
                    path: p.clone(),
                    node: n.clone(),
                });
            }
            (Some(_), None) if !put_again && !deleted => {
                gone.push(p);
                out.push(Edit::delete(p.clone()));
            }
            _ => {}
        }
    }
    out
}

fn bounds() -> Bounds {
    Bounds::of(log::Config::DEFAULT)
}

/// Runs `check`, a panic counted as its failure.
fn caught(check: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    catch_unwind(AssertUnwindSafe(check)).unwrap_or_else(|panic| {
        let why = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        Err(format!("panicked: {why}"))
    })
}

/// Claim 1: after each batch, the draft reads as the tree real units of
/// work make of the same batches with the same entries (the same root hash,
/// so the same pages), and as the model: every node, backward, by path,
/// children, subtrees, and `changed_since` true wherever the model changed.
fn check_reads(seed: u64, plant: Option<Plant>, batches: u64, shape: Shape) -> Result<(), String> {
    let (store, root, mut model, mut source, last) = base(seed, shape);
    let (twin, twin_root, _, _, _) = base(seed, shape);
    if twin_root != root {
        return Err("the base is not drawn the same twice".into());
    }
    let mut draft = Draft::over(store, root, last).map_err(fail)?;
    draft.plant(plant);
    let mut reference = twin_root;
    let mut entry = last;
    for _ in 0..batches {
        let batch = source.entry(&model);
        entry += 1;
        draft.apply(&batch).map_err(fail)?;
        reference = real(&*twin, Some(reference), entry, &batch).map_err(fail)?;
        for edit in &batch {
            model.apply(entry, edit);
        }
        let tree = draft.tree().map_err(fail)?;
        // Hashes leave page numbers out: the draft numbers its own pages.
        if tree.root().hash != reference.hash {
            return Err(format!("seed {seed}: the draft's root is not the unit's"));
        }
        let all = listing(&tree)?;
        if all != model.listing() {
            return Err(format!("seed {seed}: the draft's walk is not the model's"));
        }
        let backward: Listing = tree
            .range(Bound::Unbounded, Bound::Unbounded, Direction::Backward)
            .map(|item| item.map(|item| (item.key.path(), item.node)))
            .collect::<Result<_, _>>()
            .map_err(fail)?;
        if !backward.iter().rev().eq(all.iter()) {
            return Err(format!("seed {seed}: the backward walk differs"));
        }
        let mut probes: Vec<Path> = (0..6).map(|_| source.path(&model)).collect();
        probes.extend(model.nodes.keys().step_by(7).take(12).cloned());
        probes.push(Vec::new());
        for path in &probes {
            let want = if path.is_empty() {
                Some(Node::List)
            } else {
                model.nodes.get(path).cloned()
            };
            if tree.get(path).map_err(fail)? != want {
                return Err(format!("seed {seed}: get {path:02x?}"));
            }
            let subtree: Listing = tree
                .walk(path)
                .map(|item| item.map(|item| (item.key.path(), item.node)))
                .collect::<Result<_, _>>()
                .map_err(fail)?;
            let want: Listing = model
                .under(path)
                .map(|(p, n)| (p.clone(), n.clone()))
                .collect();
            if subtree != want {
                return Err(format!("seed {seed}: walk {path:02x?}"));
            }
            let children: Vec<Vec<u8>> = tree
                .children(path, Bound::Unbounded, Direction::Forward)
                .map(|child| child.map(|(segment, _)| segment))
                .collect::<Result<_, _>>()
                .map_err(fail)?;
            let want: Vec<Vec<u8>> = model
                .under(path)
                .filter(|(p, _)| p.len() == path.len() + 1)
                .map(|(p, _)| p[path.len()].clone())
                .collect();
            if children != want {
                return Err(format!("seed {seed}: children of {path:02x?}"));
            }
            if model.changed_since(path, last) && !tree.changed_since(path, last).map_err(fail)? {
                return Err(format!(
                    "seed {seed}: {path:02x?} changed, and the draft says not"
                ));
            }
        }
    }
    Ok(())
}

/// Claim 2: at points along the batches, the net edits are those the rule
/// gives for the view's version and the draft's as it reads (`canon`);
/// applied in one unit of work to the view's version they make the draft's
/// node for node; and a second draft that reaches the same version another
/// way (everything deleted, then every node put) gives the same edits.
fn check_edits(seed: u64, plant: Option<Plant>, batches: u64, shape: Shape) -> Result<(), String> {
    let (store, root, mut model, mut source, last) = base(seed, shape);
    let (twin, twin_root, _, _, _) = base(seed, shape);
    let v = listing(&Tree::open(&*store, root).map_err(fail)?)?;
    let v_map = map(&v);
    let mut draft = Draft::over(Arc::clone(&store), root, last).map_err(fail)?;
    draft.plant(plant);
    let mut entry = last;
    let mut probe = 1_000_000;
    for b in 0..batches {
        let batch = source.entry(&model);
        entry += 1;
        draft.apply(&batch).map_err(fail)?;
        for edit in &batch {
            model.apply(entry, edit);
        }
        if b % 4 != 3 && b + 1 != batches {
            continue;
        }
        let d = listing(&draft.tree().map_err(fail)?)?;
        let net = draft.edits(&bounds()).map_err(fail)?;
        if net.edits != canon(&v_map, &map(&d)) {
            return Err(format!("seed {seed}: the net edits are not the rule's"));
        }
        let size: usize = net.edits.iter().map(edit_size).sum();
        if net.bytes != CHANGE_OVERHEAD + size {
            return Err(format!("seed {seed}: the bytes counted"));
        }
        probe += 1;
        let made = real(&*twin, Some(twin_root), probe, &net.edits).map_err(fail)?;
        if listing(&Tree::open(&*twin, made).map_err(fail)?)? != d {
            return Err(format!(
                "seed {seed}: the net edits applied do not make the draft"
            ));
        }
        let mut other = Draft::over(Arc::clone(&store), root, last).map_err(fail)?;
        let mut all = vec![Edit::delete(Vec::new())];
        all.extend(d.iter().map(|(path, node)| Edit::Put {
            path: path.clone(),
            node: node.clone(),
        }));
        other.apply(&all).map_err(fail)?;
        if other.edits(&bounds()).map_err(fail)?.edits != net.edits {
            return Err(format!(
                "seed {seed}: another way to the same version gives other edits"
            ));
        }
    }
    Ok(())
}

/// What a [`MemStore`] holds and has done, all of it.
#[derive(Debug, PartialEq, Eq)]
struct Beneath {
    numbers: Vec<PageNo>,
    taken: Vec<PageNo>,
    trees: Vec<(TreeName, Root)>,
    written: Vec<PageNo>,
    released: Vec<(PageNo, Hash, Release)>,
}

fn beneath(store: &MemStore) -> Beneath {
    Beneath {
        numbers: store.numbers(),
        taken: store.taken(),
        trees: store.trees(),
        written: store.written(),
        released: store.released(),
    }
}

/// A store beneath that panics at its `at`-th read from now.
struct Panicking<B: ?Sized> {
    inner: Arc<B>,
    reads: AtomicU64,
    at: AtomicU64,
}

impl<B: ?Sized> Panicking<B> {
    fn over(inner: Arc<B>) -> Panicking<B> {
        Panicking {
            inner,
            reads: AtomicU64::new(0),
            at: AtomicU64::new(0),
        }
    }

    fn arm(&self, at: u64) {
        self.reads.store(0, Ordering::Relaxed);
        self.at.store(at, Ordering::Relaxed);
    }
}

impl<B: PageStore + ?Sized> PageStore for Panicking<B> {
    type Entry<'a>
        = B::Entry<'a>
    where
        Self: 'a;

    fn read(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault> {
        let n = self.reads.fetch_add(1, Ordering::Relaxed) + 1;
        if n == self.at.load(Ordering::Relaxed) {
            panic!("a test's panic in a read beneath");
        }
        self.inner.read(number, hash)
    }

    fn trees(&self) -> Vec<(TreeName, Root)> {
        self.inner.trees()
    }

    fn root(&self, name: &TreeName) -> Option<Root> {
        self.inner.root(name)
    }

    fn begin(&self) -> Result<Self::Entry<'_>, StoreError> {
        self.inner.begin()
    }
}

/// A store beneath that records the pages read through it.
struct Recording<B: ?Sized> {
    inner: Arc<B>,
    read: Mutex<Vec<PageNo>>,
}

impl<B: ?Sized> Recording<B> {
    /// The distinct pages read since the last call, in the order first read.
    fn take(&self) -> Vec<PageNo> {
        let read = std::mem::take(&mut *self.read.lock().unwrap_or_else(PoisonError::into_inner));
        let mut seen = HashSet::new();
        read.into_iter().filter(|n| seen.insert(*n)).collect()
    }
}

impl<B: PageStore + ?Sized> PageStore for Recording<B> {
    type Entry<'a>
        = B::Entry<'a>
    where
        Self: 'a;

    fn read(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault> {
        self.read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(number);
        self.inner.read(number, hash)
    }

    fn trees(&self) -> Vec<(TreeName, Root)> {
        self.inner.trees()
    }

    fn root(&self, name: &TreeName) -> Option<Root> {
        self.inner.root(name)
    }

    fn begin(&self) -> Result<Self::Entry<'_>, StoreError> {
        self.inner.begin()
    }
}

/// Claim 3: whatever a draft does (batches, reads, net edits, marks and
/// restores, frozen versions, a refused batch, a bound passed, a read that
/// fails, a panic in a read, and being dropped), the store beneath holds and
/// has done exactly what it did before the draft was made.
fn check_beneath(seed: u64, plant: Option<Plant>, batches: u64, _: Shape) -> Result<(), String> {
    let (store, root, mut model, mut source, last) = base(seed, Shape::Mixed);
    store.take_written();
    store.take_released();
    let before = beneath(&store);
    let same = |when: &str| -> Result<(), String> {
        if beneath(&store) != before {
            return Err(format!("seed {seed}: the store beneath changed: {when}"));
        }
        Ok(())
    };
    {
        let mut draft = Draft::over(Arc::clone(&store), root, last).map_err(fail)?;
        draft.plant(plant);
        let mut entry = last;
        let mut marks = Vec::new();
        let mut frozen = Vec::new();
        for b in 0..batches {
            let batch = source.entry(&model);
            entry += 1;
            draft.apply(&batch).map_err(fail)?;
            for edit in &batch {
                model.apply(entry, edit);
            }
            same("a batch")?;
            listing(&draft.tree().map_err(fail)?)?;
            if b % 3 == 0 {
                marks.push(draft.mark());
                frozen.push(draft.frozen());
            }
            if b % 5 == 4 {
                let mark = marks[b as usize % marks.len()].clone();
                draft.restore(&mark).map_err(fail)?;
                same("a restore")?;
            }
            let _ = draft.edits(&bounds()).map_err(fail)?;
            same("the net edits")?;
        }
        for f in &frozen {
            listing(&f.tree().map_err(fail)?)?;
        }
        same("frozen versions read")?;
        let deep = Edit::leaf(vec![vec![1]; MAX_DEPTH + 1], Vec::new());
        if draft.apply(&[deep]).is_ok() {
            return Err("a path past the bound applied".into());
        }
        same("a refused batch")?;
        let tight = Bounds {
            edits: 0,
            bytes: usize::MAX,
            pages: None,
        };
        if draft.root() != draft.start() && draft.edits(&tight).is_ok() {
            return Err("a bound of no edits passed".into());
        }
        same("a bound passed")?;
        // A read beneath that fails, at every page of the view's version.
        let pages: Vec<PageNo> = crate::tree::check(&*store, root)
            .map_err(fail)?
            .pages
            .iter()
            .map(|(n, _)| *n)
            .collect();
        for page in pages.iter().take(16) {
            store.fail_reads(*page, 1);
            let _ = draft.apply(&source.entry(&model));
            let _ = draft.edits(&bounds());
            store.fail_reads(*page, 0);
        }
        let failing = beneath(&store);
        if failing.numbers != before.numbers
            || failing.trees != before.trees
            || failing.written != before.written
            || failing.released != before.released
        {
            return Err(format!(
                "seed {seed}: a failed read changed the store beneath"
            ));
        }
    }
    same("the draft dropped")?;
    // A panic in a read beneath, part way through a batch.
    let panicking = Arc::new(Panicking::over(Arc::clone(&store)));
    for at in 1..13 {
        let mut draft = Draft::over(Arc::clone(&panicking), root, last).map_err(fail)?;
        draft.plant(plant);
        panicking.arm(at);
        let batch = source.entry(&model);
        let _ = catch_unwind(AssertUnwindSafe(|| draft.apply(&batch)));
        panicking.arm(0);
        drop(draft);
        same("a panic in a read")?;
    }
    Ok(())
}

/// Claim 4: marks taken along the batches, restored later in any order
/// and more than once, give back the draft exactly as it read at the mark
/// (and batches after a restore go on from it, as the model does); a frozen
/// version reads as it did when it was taken, whatever came after.
fn check_marks(seed: u64, plant: Option<Plant>, batches: u64, _: Shape) -> Result<(), String> {
    let (store, root, model, mut source, last) = base(seed, Shape::Mixed);
    let mut draft = Draft::over(store, root, last).map_err(fail)?;
    draft.plant(plant);
    let mut model = model;
    let mut marks: Vec<(Mark<MemStore>, Listing, Model)> = Vec::new();
    let mut frozen: Vec<(Frozen<MemStore>, Listing)> = Vec::new();
    let mut entry = last;
    for b in 0..batches * 2 {
        let batch = source.entry(&model);
        entry += 1;
        draft.apply(&batch).map_err(fail)?;
        for edit in &batch {
            model.apply(entry, edit);
        }
        let now = listing(&draft.tree().map_err(fail)?)?;
        if b % 3 == 0 {
            marks.push((draft.mark(), now.clone(), model.clone()));
            frozen.push((draft.frozen(), now.clone()));
        }
        if b % 4 == 3 && !marks.is_empty() {
            let pick = (seed as usize + b as usize) % marks.len();
            for _ in 0..2 {
                let (mark, want, at) = &marks[pick];
                draft.restore(mark).map_err(fail)?;
                if listing(&draft.tree().map_err(fail)?)? != *want {
                    return Err(format!(
                        "seed {seed}: a restore is not the draft at its mark"
                    ));
                }
                model = at.clone();
            }
        }
        if b % 7 == 6 && marks.len() > 2 {
            // A mark and a frozen version let go: what they kept may go.
            marks.remove(0);
            frozen.remove(0);
        }
        for (f, want) in &frozen {
            if listing(&f.tree().map_err(fail)?)? != *want {
                return Err(format!("seed {seed}: a frozen version changed"));
            }
        }
    }
    Ok(())
}

/// The draft pages the versions `roots` reach, counted independently of
/// the draft's own counts: a walk of the pages each refers to.
fn reachable<B: ?Sized>(pages: &DraftPages<B>, roots: &[Root]) -> usize {
    let own = pages.own();
    let mut seen = HashSet::new();
    let mut stack: Vec<PageId> = roots.iter().map(|r| (r.page, r.hash)).collect();
    while let Some(id) = stack.pop() {
        let Some(held) = own.get(&id) else { continue };
        if seen.insert(id) {
            stack.extend(held.page.references());
        }
    }
    seen.len()
}

/// Claim 5: through rounds of mark, batch and restore, long runs of
/// one-edit batches, and marks and frozen versions kept and dropped, the
/// draft holds exactly the pages its live versions reach.
fn check_pages(seed: u64, plant: Option<Plant>, batches: u64, _: Shape) -> Result<(), String> {
    let (store, root, model, mut source, last) = base(seed, Shape::Mixed);
    let mut draft = Draft::over(Arc::clone(&store), root, last).map_err(fail)?;
    draft.plant(plant);
    let exact = |draft: &Draft<MemStore>, roots: &[Root], when: &str| -> Result<(), String> {
        let want = reachable(&draft.pages, roots);
        if draft.pages() != want {
            return Err(format!(
                "seed {seed}: {when}: the draft holds {} pages, its versions reach {want}",
                draft.pages()
            ));
        }
        Ok(())
    };
    // Rounds of a mark, a batch and a restore: back where it began.
    for _ in 0..batches * 8 {
        let mark = draft.mark();
        draft.apply(&source.entry(&model)).map_err(fail)?;
        exact(&draft, &[draft.root(), mark.root()], "a mark and a batch")?;
        draft.restore(&mark).map_err(fail)?;
    }
    exact(&draft, &[draft.root()], "after the rounds")?;
    if draft.root() == draft.start() && draft.pages() != 0 {
        return Err(format!(
            "seed {seed}: back at its start, the draft holds pages"
        ));
    }
    // Long runs of batches: the present version alone.
    let mut model = model;
    for i in 0..batches * 8 {
        let batch = source.entry(&model);
        draft.apply(&batch).map_err(fail)?;
        for edit in &batch {
            model.apply(last + 1 + i, edit);
        }
    }
    exact(&draft, &[draft.root()], "after the batches")?;
    // Marks and frozen versions kept, then dropped.
    let mut kept = Vec::new();
    let mut frozen = Vec::new();
    for b in 0..batches {
        if b % 2 == 0 {
            kept.push(draft.mark());
        } else {
            frozen.push(draft.frozen());
        }
        draft.apply(&source.entry(&model)).map_err(fail)?;
        let mut roots = vec![draft.root()];
        roots.extend(kept.iter().map(Mark::root));
        roots.extend(frozen.iter().map(Frozen::root));
        exact(&draft, &roots, "marks and frozen versions kept")?;
    }
    let with_them = draft.pages();
    drop(kept);
    let mut roots = vec![draft.root()];
    roots.extend(frozen.iter().map(Frozen::root));
    exact(&draft, &roots, "the marks dropped")?;
    drop(frozen);
    exact(&draft, &[draft.root()], "the frozen versions dropped")?;
    if draft.pages() > with_them {
        return Err(format!("seed {seed}: dropping versions kept more pages"));
    }
    // A frozen version that outlives its draft keeps its pages, then lets
    // them go.
    let f = draft.frozen();
    let want = listing(&f.tree().map_err(fail)?)?;
    let pages = Arc::clone(&draft.pages);
    drop(draft);
    if reachable(&pages, &[f.root()]) != pages.len() {
        return Err(format!(
            "seed {seed}: a frozen version alone holds other pages"
        ));
    }
    if listing(&f.tree().map_err(fail)?)? != want {
        return Err(format!(
            "seed {seed}: a frozen version changed after its draft"
        ));
    }
    drop(f);
    if pages.len() != 0 {
        return Err(format!("seed {seed}: pages held after every version went"));
    }
    Ok(())
}

/// One claim's check of one seed, with a defect planted or none, over a
/// number of batches, on a generator.
type Check = fn(u64, Option<Plant>, u64, Shape) -> Result<(), String>;

fn run(check: Check, shape: Shape) -> Result<(), String> {
    run_on(check, None, &seeds(), batches(), shape)
}

fn run_on(
    check: Check,
    plant: Option<Plant>,
    seeds: &[u64],
    batches: u64,
    shape: Shape,
) -> Result<(), String> {
    for &seed in seeds {
        caught(|| check(seed, plant, batches, shape))?;
    }
    Ok(())
}

#[test]
fn a_drafts_reads_are_the_tree_units_of_work_make() {
    run(check_reads, Shape::Mixed).unwrap();
}

/// Tall trees take longer: two seeds and half the batches by default, as
/// many as the others with `OM_STORE_SEEDS` or `OM_DRAFT_BATCHES` set.
fn run_tall(check: Check) -> Result<(), String> {
    let wide = std::env::var("OM_STORE_SEEDS").is_ok() || std::env::var("OM_DRAFT_BATCHES").is_ok();
    if wide {
        return run(check, Shape::Tall);
    }
    run_on(check, None, &[1, 7], batches() / 2, Shape::Tall)
}

#[test]
fn a_drafts_reads_are_the_tree_units_of_work_make_on_tall_trees() {
    run_tall(check_reads).unwrap();
}

#[test]
fn the_net_edits_are_the_two_versions_and_make_the_draft() {
    run(check_edits, Shape::Mixed).unwrap();
}

#[test]
fn the_net_edits_are_the_two_versions_and_make_the_draft_on_tall_trees() {
    run_tall(check_edits).unwrap();
}

#[test]
fn nothing_of_a_draft_reaches_the_store_beneath() {
    run(check_beneath, Shape::Mixed).unwrap();
}

#[test]
fn marks_and_frozen_versions_stay_as_they_were() {
    run(check_marks, Shape::Mixed).unwrap();
}

#[test]
fn a_draft_holds_the_pages_its_live_versions_reach() {
    run(check_pages, Shape::Mixed).unwrap();
}

/// Each planted defect fails its own claim's check and no other's, on
/// fewer seeds and batches than the checks' own tests (a debug build runs
/// every check under every defect).
#[test]
fn each_planted_defect_is_found_by_its_own_check_alone() {
    let checks: [(&str, Check); 5] = [
        ("reads", check_reads),
        ("net edits", check_edits),
        ("beneath", check_beneath),
        ("marks", check_marks),
        ("pages", check_pages),
    ];
    let plants = [
        (Plant::ReordersBatch, "reads"),
        (Plant::OmitsDeletes, "net edits"),
        (Plant::PutsUnchanged, "net edits"),
        (Plant::WritesBeneath, "beneath"),
        (Plant::RestoreKeepsLater, "marks"),
        (Plant::ReleasesLate, "pages"),
    ];
    for (plant, own) in plants {
        let failed: Vec<&str> = checks
            .iter()
            .filter(|(_, check)| run_on(*check, Some(plant), &[1, 7], 12, Shape::Mixed).is_err())
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(failed, vec![own], "{plant:?} failed these checks");
    }
}

/// A file of `store` whose tree is `edits`, published: its id and view.
fn file_with(store: &mut Store, edits: &[Vec<Edit>]) -> (u64, store::View) {
    let id = store.next_index();
    store
        .append(
            id,
            &Payload::File(FileEvent::Added {
                name: b"f".to_vec(),
                flags: 0,
                page0: Vec::new(),
            }),
        )
        .unwrap();
    store.flush().unwrap();
    for batch in edits {
        append(store, id, batch.clone());
    }
    (id, store.view().unwrap())
}

fn append(store: &mut Store, file: u64, edits: Vec<Edit>) {
    let payload = Payload::Change(Change {
        edits,
        ..Change::default()
    });
    match store.append(file, &payload) {
        Ok(_) => {}
        Err(WriteError::CheckpointNeeded(_)) => {
            store.flush().unwrap();
            store.checkpoint(None).unwrap();
            store.append(file, &payload).unwrap();
        }
        Err(e) => panic!("{e}"),
    }
    store.flush().unwrap();
}

const STORE: store::Config = store::Config {
    log: log::Config {
        segment_size: 8 << 20,
        max_payload: 2 << 20,
    },
    pages: crate::pagefile::Config {
        cache_bytes: 4 << 20,
        dirty_budget: 4096,
        reserve: 32,
        growth: 32,
    },
};

/// The space accounting of a page file, but for its page cache, which
/// may keep what a draft read: no change of what the store holds.
fn accounted(space: crate::pagefile::Space) -> crate::pagefile::Space {
    crate::pagefile::Space { cached: 0, ..space }
}

/// The base edits a store's file is made of in the store tests.
fn store_base(seed: u64) -> (Vec<Vec<Edit>>, Gen, Model) {
    let mut gen = Gen::new(seed);
    let mut model = Model::default();
    let base = (0..base_entries())
        .map(|i| {
            let edits = gen.entry(&model);
            for edit in &edits {
                model.apply(i, edit);
            }
            edits
        })
        .collect();
    (base, gen, model)
}

/// Claim 2 through the store, and claim 3 for the page file: a draft of a
/// file a store holds, its net edits appended as the next entry, make the
/// version the draft read, node for node, and the very pages a draft of the
/// view that applied those edits as its one batch makes (the entry's index
/// is the draft's first stamp); before the append, nothing of the draft
/// changed the store.
#[test]
fn the_net_edits_appended_make_the_drafts_version_in_the_store() {
    for seed in seeds() {
        let sim = Sim::new(seed);
        let fs: Arc<dyn Fs> = Arc::new(sim.fs());
        let (mut store, _) = Store::create(fs, &sim.random(), STORE).unwrap();
        let (base, mut gen, mut model) = store_base(seed);
        let (id, view) = file_with(&mut store, &base);
        let space = store.space();
        let appended = store.appended();
        let mut draft = Draft::of(&view, id).unwrap();
        for i in 0..batches() {
            let batch = gen.entry(&model);
            draft.apply(&batch).unwrap();
            for edit in &batch {
                model.apply(i, edit);
            }
        }
        let d = listing(&draft.tree().unwrap()).unwrap();
        let net = draft.edits(&bounds()).unwrap();
        let mut once = Draft::of(&view, id).unwrap();
        once.apply(&net.edits).unwrap();
        drop(draft);
        assert_eq!(
            accounted(store.space()),
            accounted(space),
            "seed {seed}: the page file changed"
        );
        assert_eq!(
            store.appended(),
            appended,
            "seed {seed}: something was appended"
        );
        assert_eq!(
            model.listing(),
            d,
            "seed {seed}: the draft is not the model"
        );
        append(&mut store, id, net.edits.clone());
        let after = store.view().unwrap();
        let tree = after.file_tree(id).unwrap().unwrap();
        assert_eq!(
            listing(&tree).unwrap(),
            d,
            "seed {seed}: the entry's version"
        );
        assert_eq!(
            tree.root().hash,
            once.root().hash,
            "seed {seed}: the entry's pages are not the one-batch draft's"
        );
    }
}

/// Every file of the store folder `fs`, by path, with its bytes.
fn folder(fs: &dyn Fs) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut folders = vec![String::new()];
    while let Some(dir) = folders.pop() {
        for name in fs.list(&dir).unwrap() {
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            match fs.open(&path, crate::sys::FileOptions::PLAIN) {
                Ok(file) => {
                    let size = usize::try_from(file.size().unwrap()).unwrap();
                    let mut bytes = vec![0; size];
                    let mut at = 0;
                    while at < size {
                        let n = file.read_at(at as u64, &mut bytes[at..]).unwrap();
                        if n == 0 {
                            break;
                        }
                        at += n;
                    }
                    out.insert(path, bytes);
                }
                Err(_) => folders.push(path),
            }
        }
    }
    out
}

/// Claim 3 on a page file, against a control run: one store where drafts
/// do everything they can (batches, reads, marks and restores, frozen
/// versions kept past their draft, a refused batch, a bound passed, a panic
/// in a read beneath, drops), another where none is made. While only
/// drafts work, the first store's folder is the same, byte for byte, and
/// its space accounting too; after the same entry and a checkpoint and
/// reclaim on both, every file of the two folders is the same, byte for
/// byte, and so is the accounting (no pin or page left behind).
#[test]
fn nothing_of_a_draft_reaches_a_page_file() {
    for seed in [3, 8] {
        let made = |seed: u64| {
            let sim = Sim::new(seed);
            let fs: Arc<dyn Fs> = Arc::new(sim.fs());
            let (mut store, _) = Store::create(Arc::clone(&fs), &sim.random(), STORE).unwrap();
            let (base, gen, model) = store_base(seed);
            let (id, view) = file_with(&mut store, &base);
            (sim, fs, store, id, view, gen, model)
        };
        let (_sim, fs, mut store, id, view, mut gen, mut model) = made(seed);
        let (_twin, twin_fs, mut control, twin_id, twin_view, _, _) = made(seed);
        let files = folder(&*fs);
        let space = accounted(store.space());
        let kept = {
            let mut draft = Draft::of(&view, id).unwrap();
            let mut marks = Vec::new();
            let mut frozen = Vec::new();
            for b in 0..batches() {
                let batch = gen.entry(&model);
                draft.apply(&batch).unwrap();
                for edit in &batch {
                    model.apply(b, edit);
                }
                listing(&draft.tree().unwrap()).unwrap();
                if b % 3 == 0 {
                    marks.push(draft.mark());
                    frozen.push(draft.frozen());
                }
                if b % 5 == 4 {
                    draft.restore(&marks[b as usize % marks.len()]).unwrap();
                }
                draft.edits(&bounds()).unwrap();
            }
            let deep = Edit::leaf(vec![vec![1]; MAX_DEPTH + 1], Vec::new());
            assert!(draft.apply(&[deep]).is_err());
            let tight = Bounds {
                edits: 0,
                bytes: usize::MAX,
                pages: None,
            };
            assert!(draft.root() == draft.start() || draft.edits(&tight).is_err());
            frozen.pop()
        };
        let panicking = Arc::new(Panicking::over(Arc::clone(view.page_file())));
        let start = view.root(TreeId::File(id)).unwrap();
        for at in 1..10 {
            let mut draft =
                Draft::over(Arc::clone(&panicking), start, view.position().index).unwrap();
            panicking.arm(at);
            let batch = gen.entry(&model);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let _ = draft.apply(&batch);
                let _ = draft.tree().map(|t| listing(&t));
                let _ = draft.edits(&bounds());
            }));
            panicking.arm(0);
        }
        if let Some(f) = &kept {
            listing(&f.tree().unwrap()).unwrap();
        }
        assert_eq!(folder(&*fs), files, "seed {seed}: the folder changed");
        assert_eq!(
            accounted(store.space()),
            space,
            "seed {seed}: the accounting"
        );
        drop(kept);
        drop(view);
        drop(twin_view);
        let (base, ..) = store_base(seed ^ 0xff);
        for (store, file) in [(&mut store, id), (&mut control, twin_id)] {
            append(store, file, base[0].clone());
            store.checkpoint(None).unwrap();
            store.reclaim(1 << 20).unwrap();
        }
        assert_eq!(
            accounted(store.space()),
            accounted(control.space()),
            "seed {seed}: the accounting against the control run"
        );
        assert_eq!(
            folder(&*fs),
            folder(&*twin_fs),
            "seed {seed}: the folder against the control run"
        );
    }
}

/// The order of the net edits in the changes that need it, each applied in
/// one unit to the view's version: the draft's version, node for node.
#[test]
fn the_net_edits_of_unusual_changes_apply_in_their_order() {
    let p = |segments: &[&[u8]]| -> Path { segments.iter().map(|s| s.to_vec()).collect() };
    let leaf = |path: Path, value: &[u8]| Edit::leaf(path, value.to_vec());
    let both = |path: Path, value: &[u8]| Edit::Put {
        path,
        node: Node::Both(value.to_vec()),
    };
    let base_edits = vec![
        leaf(p(&[b"a", b"x"]), b"1"),
        leaf(p(&[b"a", b"y"]), b"2"),
        leaf(p(&[b"b"]), b"3"),
        leaf(p(&[b"c"]), b""),
        both(p(&[b"d"]), b"v1"),
        leaf(p(&[b"d", b"k"]), b"4"),
        leaf(p(&[b"e", b"f", b"g"]), b"5"),
    ];
    let cases: Vec<(&str, Vec<Edit>, Vec<Edit>)> = vec![
        (
            "a subtree deleted, then a node put inside it",
            vec![Edit::delete(p(&[b"a"])), leaf(p(&[b"a", b"z"]), b"9")],
            vec![
                Edit::delete(p(&[b"a", b"x"])),
                Edit::delete(p(&[b"a", b"y"])),
                leaf(p(&[b"a", b"z"]), b"9"),
            ],
        ),
        (
            "a put under a path then deleted",
            vec![leaf(p(&[b"q", b"r"]), b"7"), Edit::delete(p(&[b"q"]))],
            vec![],
        ),
        (
            "a list that became a value",
            vec![leaf(p(&[b"a"]), b"now a value")],
            vec![leaf(p(&[b"a"]), b"now a value")],
        ),
        (
            "a value that became a list by a put under it",
            vec![leaf(p(&[b"b", b"n"]), b"8")],
            vec![both(p(&[b"b"]), b"3"), leaf(p(&[b"b", b"n"]), b"8")],
        ),
        (
            "an empty value that became a list",
            vec![leaf(p(&[b"c", b"n"]), b"8")],
            vec![
                Edit::Put {
                    path: p(&[b"c"]),
                    node: Node::List,
                },
                leaf(p(&[b"c", b"n"]), b"8"),
            ],
        ),
        (
            "a value of a node with children changed",
            vec![both(p(&[b"d"]), b"v2"), leaf(p(&[b"d", b"k"]), b"4")],
            vec![both(p(&[b"d"]), b"v2"), leaf(p(&[b"d", b"k"]), b"4")],
        ),
        (
            "a subtree deleted and put back as it was",
            vec![Edit::delete(p(&[b"e"])), leaf(p(&[b"e", b"f", b"g"]), b"5")],
            vec![],
        ),
        (
            "everything deleted, then one node put",
            vec![Edit::delete(Vec::new()), leaf(p(&[b"b"]), b"3")],
            vec![
                Edit::delete(p(&[b"a"])),
                Edit::delete(p(&[b"c"])),
                Edit::delete(p(&[b"d"])),
                Edit::delete(p(&[b"e"])),
            ],
        ),
        (
            "a deep path made under a deleted one",
            vec![
                Edit::delete(p(&[b"e", b"f"])),
                leaf(p(&[b"e", b"f", b"h", b"i"]), b"6"),
            ],
            vec![
                Edit::delete(p(&[b"e", b"f", b"g"])),
                Edit::Put {
                    path: p(&[b"e", b"f", b"h"]),
                    node: Node::List,
                },
                leaf(p(&[b"e", b"f", b"h", b"i"]), b"6"),
            ],
        ),
    ];
    for (what, writes, want) in cases {
        let store = Arc::new(MemStore::new(Numbering::Sequential));
        let empty = real(&*store, None, 1, &[]).unwrap();
        let root = real(&*store, Some(empty), 2, &base_edits).unwrap();
        let mut draft = Draft::over(Arc::clone(&store), root, 2).unwrap();
        for write in &writes {
            draft.apply(std::slice::from_ref(write)).unwrap();
        }
        let net = draft.edits(&bounds()).unwrap();
        assert_eq!(net.edits, want, "{what}");
        let made = real(&*store, Some(root), 1_000, &net.edits).unwrap();
        assert_eq!(
            listing(&Tree::open(&*store, made).unwrap()).unwrap(),
            listing(&draft.tree().unwrap()).unwrap(),
            "{what}: applied in order"
        );
    }
}

/// The net edits past one entry are refused, typed, as the walk passes the
/// bound; within it the bytes are the change's own size; what else an
/// entry carries is taken off the bound.
#[test]
fn net_edits_past_one_entry_are_refused_as_the_walk_passes_the_bound() {
    let store = Arc::new(MemStore::new(Numbering::Sequential));
    let empty = real(&*store, None, 1, &[]).unwrap();
    let mut draft = Draft::over(Arc::clone(&store), empty, 1).unwrap();
    let edits: Vec<Edit> = (0u32..500)
        .map(|i| Edit::leaf(vec![b"t".to_vec(), i.to_be_bytes().to_vec()], vec![7; 100]))
        .collect();
    draft.apply(&edits).unwrap();
    let all = draft.edits(&bounds()).unwrap();
    assert_eq!(all.edits.len(), 501);
    let payload = Payload::Change(Change {
        edits: all.edits.clone(),
        ..Change::default()
    });
    assert_eq!(
        payload.size().unwrap(),
        all.bytes,
        "the bytes are the payload's"
    );
    let few = Bounds {
        edits: 100,
        ..bounds()
    };
    assert_eq!(
        draft.edits(&few),
        Err(DraftError::TooLarge(TooLarge::Edits {
            at_least: 101,
            bound: 100
        }))
    );
    let small = Bounds {
        bytes: 10_000,
        ..bounds()
    };
    assert!(matches!(
        draft.edits(&small),
        Err(DraftError::TooLarge(TooLarge::Bytes { at_least, bound: 10_000 })) if at_least > 10_000
    ));
    let pages = Bounds {
        pages: Some(all.pages - 1),
        ..bounds()
    };
    assert!(matches!(
        draft.edits(&pages),
        Err(DraftError::TooLarge(TooLarge::Pages { .. }))
    ));
    assert_eq!(Bounds::of(log::Config::DEFAULT).bytes, 16 << 20);
    // What else the entry carries, taken off: the edits that fit exactly
    // fail once the rest is counted.
    let exact = Bounds {
        bytes: all.bytes,
        ..bounds()
    };
    assert!(draft.edits(&exact).is_ok());
    assert!(draft.edits(&exact.leaving(40)).is_err());
    // A change of no edits is a payload too (the cross-provider review of
    // #1612): with less than that left of the entry it is refused, whether
    // the draft never changed or changed and came back, so that what else
    // an entry carries cannot pass the bound behind an empty change.
    let fresh = Draft::over(Arc::clone(&store), empty, 1).unwrap();
    let mut back = Draft::over(Arc::clone(&store), empty, 1).unwrap();
    back.apply(&[Edit::leaf(vec![b"k".to_vec()], vec![1])])
        .unwrap();
    back.apply(&[Edit::delete(vec![b"k".to_vec()])]).unwrap();
    let whole = Bounds::of(log::Config::DEFAULT).bytes;
    for (name, draft) in [("never changed", &fresh), ("put and deleted", &back)] {
        let fits = draft.edits(&bounds().leaving(whole - CHANGE_OVERHEAD));
        assert_eq!(
            fits.map(|net| (net.edits.len(), net.bytes)),
            Ok((0, CHANGE_OVERHEAD)),
            "{name}"
        );
        assert_eq!(
            draft.edits(&bounds().leaving(whole - CHANGE_OVERHEAD + 1)),
            Err(DraftError::TooLarge(TooLarge::Bytes {
                at_least: CHANGE_OVERHEAD,
                bound: CHANGE_OVERHEAD - 1
            })),
            "{name}"
        );
    }
    // A caller's lower bound, asked before the work.
    assert_eq!(
        bounds().check(MAX_EDITS + 1, 0),
        Err(TooLarge::Edits {
            at_least: MAX_EDITS + 1,
            bound: MAX_EDITS
        })
    );
}

/// A read beneath that fails, at each read of each batch in turn: the batch
/// is refused and the draft is as before it, or it applied whole; reads
/// after that give the draft's version, or fail; and once reads work the
/// draft is the model of the batches that applied.
#[test]
fn a_read_that_fails_leaves_the_draft_as_it_was() {
    for seed in seeds() {
        let (store, root, mut model, mut source, last) = base(seed, Shape::Mixed);
        let mut draft = Draft::over(Arc::clone(&store), root, last).unwrap();
        let mut entry = last;
        let mut refused = 0;
        for k in 0..batches() * 3 {
            let batch = source.entry(&model);
            let before = draft.root();
            store.fail_call(Some(k % 9 + 1));
            let applied = draft.apply(&batch);
            store.fail_call(None);
            match applied {
                Ok(()) => {
                    entry += 1;
                    for edit in &batch {
                        model.apply(entry, edit);
                    }
                }
                Err(DraftError::Tree(_)) => {
                    refused += 1;
                    assert_eq!(
                        draft.root(),
                        before,
                        "seed {seed}: a failed batch moved the draft"
                    );
                }
                Err(e) => panic!("{e}"),
            }
            store.fail_call(Some(k % 5 + 1));
            let read = draft.tree().map_err(fail).and_then(|t| listing(&t));
            store.fail_call(None);
            if let Ok(read) = read {
                assert_eq!(
                    read,
                    model.listing(),
                    "seed {seed}: a read gave another tree"
                );
            }
            store.fail_call(Some(k % 7 + 1));
            let net = draft.edits(&bounds());
            store.fail_call(None);
            if let Ok(net) = net {
                assert_eq!(
                    net,
                    draft.edits(&bounds()).unwrap(),
                    "seed {seed}: the net edits"
                );
            }
        }
        assert!(refused > 0, "seed {seed}: no read failed");
        assert_eq!(listing(&draft.tree().unwrap()).unwrap(), model.listing());
    }
}

/// The ways a page beneath can fail.
#[derive(Clone, Copy, Debug)]
enum PageFaultKind {
    Missing,
    Damaged,
    Stale,
    UnreadableOnce,
    UnreadableForGood,
}

const KINDS: [PageFaultKind; 5] = [
    PageFaultKind::Missing,
    PageFaultKind::Damaged,
    PageFaultKind::Stale,
    PageFaultKind::UnreadableOnce,
    PageFaultKind::UnreadableForGood,
];

/// Make page `n` of `store` fail as `kind` says; returns what puts it
/// back. `other` is another page, for a stale one.
fn break_page(store: &MemStore, n: PageNo, other: PageNo, kind: PageFaultKind) -> Vec<u8> {
    let bytes = store.bytes(n).unwrap_or_default();
    match kind {
        PageFaultKind::Missing => {
            store.remove(n);
        }
        PageFaultKind::Damaged => {
            store.damage(n, 100, 0x5a);
        }
        PageFaultKind::Stale => {
            store.swap(n, other);
        }
        PageFaultKind::UnreadableOnce => store.fail_reads(n, 1),
        PageFaultKind::UnreadableForGood => store.fail_reads(n, u32::MAX),
    }
    bytes
}

fn mend_page(store: &MemStore, n: PageNo, other: PageNo, kind: PageFaultKind, bytes: &[u8]) {
    match kind {
        PageFaultKind::Missing | PageFaultKind::Damaged => store.put_bytes(n, bytes),
        PageFaultKind::Stale => {
            store.swap(n, other);
        }
        PageFaultKind::UnreadableOnce | PageFaultKind::UnreadableForGood => store.fail_reads(n, 0),
    }
}

/// Each page beneath that a batch, a whole read and the net edits read,
/// failing in turn in each of five ways (missing, damaged, stale,
/// unreadable once and for good): the call fails or gives what a twin that
/// met no fault gives, never anything else; afterwards the draft is the
/// twin, and usable.
#[test]
fn each_page_beneath_failing_in_each_way_leaves_the_draft_as_its_twin() {
    for seed in [1u64, 2, 7] {
        let (store, root, mut model, mut source, last) = base(seed, Shape::Mixed);
        let (twin_store, _, _, _, _) = base(seed, Shape::Mixed);
        let recording = Arc::new(Recording {
            inner: twin_store,
            read: Mutex::new(Vec::new()),
        });
        let mut draft = Draft::over(Arc::clone(&store), root, last).unwrap();
        let mut twin = Draft::over(Arc::clone(&recording), root, last).unwrap();
        let other = *store.numbers().first().unwrap();
        let (mut faults, mut failed) = (0, 0);
        for b in 0..8u64 {
            let batch = source.entry(&model);
            // What each call reads beneath, learnt from the twin.
            let mark = twin.mark();
            recording.take();
            twin.apply(&batch).unwrap();
            let for_batch = recording.take();
            // What the batch makes, for a batch that goes through under a
            // fault; its reads are not the batch's.
            let after = listing(&twin.tree().unwrap()).unwrap();
            recording.take();
            twin.restore(&mark).unwrap();
            let want = listing(&twin.tree().unwrap()).unwrap();
            let for_read = recording.take();
            let net = twin.edits(&bounds()).unwrap();
            let for_net = recording.take();
            for (call, pages) in [(0, for_batch), (1, for_read), (2, for_net)] {
                for &n in pages.iter().filter(|&&n| n != other).take(10) {
                    for kind in KINDS {
                        faults += 1;
                        let saved = draft.mark();
                        let bytes = break_page(&store, n, other, kind);
                        // Ok(None): the call went through; Ok(Some): net edits.
                        let outcome: Result<Option<Net>, ()> = match call {
                            0 => draft.apply(&batch).map(|()| None).map_err(|_| ()),
                            1 => match draft.tree().map_err(fail).and_then(|t| listing(&t)) {
                                Ok(read) => {
                                    assert_eq!(read, want, "seed {seed}: a read under a fault");
                                    Ok(None)
                                }
                                Err(_) => Err(()),
                            },
                            _ => draft.edits(&bounds()).map(Some).map_err(|_| ()),
                        };
                        mend_page(&store, n, other, kind, &bytes);
                        let went_through = outcome.is_ok();
                        match outcome {
                            Err(()) => failed += 1,
                            Ok(Some(got)) => {
                                assert_eq!(got, net, "seed {seed}: net edits under a fault")
                            }
                            Ok(None) => {}
                        }
                        if call == 0 {
                            // Before anything is taken back: a batch that
                            // failed left the draft as it was, whole, and one
                            // that went through despite the fault made what
                            // the twin's made (the review of #1612: restored
                            // first, a part of a failed batch, or a wrong
                            // batch that answered `Ok`, would not show).
                            let made = listing(&draft.tree().unwrap()).unwrap();
                            let expected = if went_through { &after } else { &want };
                            assert_eq!(
                                &made, expected,
                                "seed {seed}: a batch under a fault, went through: {went_through}"
                            );
                            draft.restore(&saved).unwrap();
                        }
                        // Content, not hashes: the twin applied each batch
                        // once more (to learn its reads), so its pages carry
                        // other stamps.
                        assert_eq!(
                            listing(&draft.tree().unwrap()).unwrap(),
                            want,
                            "seed {seed}: after a fault"
                        );
                    }
                }
            }
            draft.apply(&batch).unwrap();
            twin.apply(&batch).unwrap();
            for edit in &batch {
                model.apply(last + 1 + b, edit);
            }
            assert_eq!(
                draft.edits(&bounds()).unwrap(),
                twin.edits(&bounds()).unwrap()
            );
        }
        assert!(
            failed > 0 && failed <= faults,
            "seed {seed}: {failed} of {faults}"
        );
    }
}

/// The net edits' walk reads what the batches changed: for k one-cell
/// batches scattered over a table of 10,000 records (eight cells each), the
/// items it reads stay within two leaves of each version for each change,
/// at every k, with no cliff where the old record of touched ranges was
/// coarsened (k = 2,048).
#[test]
fn the_net_edits_walk_reads_what_changed() {
    let records = 10_000u32;
    let store = Arc::new(MemStore::new(Numbering::Sequential));
    let empty = real(&*store, None, 1, &[]).unwrap();
    let cell = |r: u32, c: u8| vec![b"t".to_vec(), r.to_be_bytes().to_vec(), vec![c]];
    let mut table = Vec::new();
    for r in 0..records {
        table.push(Edit::list(vec![b"t".to_vec(), r.to_be_bytes().to_vec()]));
        for c in 1..=8 {
            table.push(Edit::leaf(cell(r, c), vec![c; 64]));
        }
    }
    let root = real(&*store, Some(empty), 2, &table).unwrap();
    let nodes = listing(&Tree::open(&*store, root).unwrap()).unwrap().len();
    // The most items a leaf holds: at most what one page fits.
    let per_leaf = crate::tree::check(&*store, root)
        .unwrap()
        .pages
        .iter()
        .filter_map(|(n, h)| store.read(*n, h).ok())
        .filter(|p| p.kind() == crate::page::PageKind::Leaf)
        .map(|p| p.count())
        .max()
        .unwrap();
    let mut draft = Draft::over(Arc::clone(&store), root, 2).unwrap();
    let mut done = 0u32;
    // Records in bit-reversed order: every prefix is spread over the table.
    let order: Vec<u32> = (0u32..16_384)
        .map(|i| i.reverse_bits() >> 18)
        .filter(|&r| r < records)
        .collect();
    for k in [1u32, 10, 100, 1_000, 2_047, 2_048, 4_000, 10_000] {
        while done < k {
            let r = order[done as usize];
            draft.apply(&[Edit::leaf(cell(r, 8), vec![9; 64])]).unwrap();
            done += 1;
        }
        let net = draft.edits(&bounds()).unwrap();
        assert_eq!(net.edits.len(), k as usize);
        let bound = 4 * k as usize * per_leaf;
        assert!(
            net.walked <= bound.min(2 * nodes),
            "{k} changes: the walk read {} items of {nodes} (bound {bound})",
            net.walked
        );
        println!(
            "{k} changes: walked {} of {nodes} items ({:.1}%)",
            net.walked,
            100.0 * net.walked as f64 / nodes as f64
        );
    }
}

/// A key a page holds that does not decode to a path is an error of the
/// walk, never an edit of the empty path, which as a delete would be the
/// whole file. Pages cannot hold such a key (their builder and their check
/// refuse it), so the guard is tested as it stands: the empty key and keys
/// that do not decode fail, as the malformed page that holds them.
#[test]
fn a_key_that_does_not_decode_fails_the_walk() {
    let page = (7, Hash::default());
    for bad in [
        &[][..],
        &[0x61][..],
        &[0x61, 0x00][..],
        &[0x61, 0x00, 0x03][..],
    ] {
        assert!(
            matches!(
                diff::path_of(bad, page),
                Err(tree::Error::Page(PageFault {
                    fault: Fault::Malformed(_),
                    ..
                }))
            ),
            "{bad:02x?} decoded"
        );
    }
    assert_eq!(
        diff::path_of(&key::encode(&[&b"a"[..], &b""[..]]), page).unwrap(),
        vec![b"a".to_vec(), Vec::new()]
    );
}

// #1656: writes on versions whose pages disagree. A page file can come
// from outside the process, so pages that each pass their own checks can
// disagree with each other; the write side holds the pages it enters to a
// read's checks (format section 2.6, "Writing", "What a write sees").

/// The write side's checks of #1656, all of them: left out, the write is
/// what it was before them.
const WRITE_CHECKS: [tree::Check; 9] = [
    tree::Check::WriteSeek,
    tree::Check::WriteRange,
    tree::Check::WriteEdge,
    tree::Check::WriteDrop,
    tree::Check::WriteOrder,
    tree::Check::WriteOnce,
    tree::Check::WalkRange,
    tree::Check::WalkOrder,
    tree::Check::WalkOnce,
];

/// The page and the reason of a malformed page's error.
fn malformed_page(e: &DraftError) -> Option<(PageNo, &'static str)> {
    match e {
        DraftError::Tree(tree::Error::Page(PageFault {
            page,
            fault: Fault::Malformed(why),
            ..
        })) => Some((*page, why)),
        _ => None,
    }
}

/// A draft over `root` of `store`, the view's entry 1, given `batch`: its
/// net edits.
fn draft_edits(store: &Arc<MemStore>, root: Root, batch: &[Edit]) -> Result<Vec<Edit>, DraftError> {
    let mut draft = Draft::over(Arc::clone(store), root, 1)?;
    draft.apply(batch)?;
    Ok(draft.edits(&bounds())?.edits)
}

/// Versions written page by page whose pages disagree, each refused by
/// `tree::check` and by a cursor's walk of the whole tree, and a batch on
/// each. With the write side's checks left out, as before them, the draft
/// took each batch and gave net edits; now the batch or the net edits fail
/// as malformed, naming the page that breaks a read's rule, where the
/// write enters it.
///
/// First the issue's three versions (#1656). Before, the delete of `b`
/// gave no edit, and the put of `c` or of `e` three. The third version's
/// put of `e` enters only the leaf `b c`, as a read of `e` does, and its
/// net edits are the one put it made, before and now; a put the leaf `a d`
/// takes fails. Then a version where a seek steps on into the next
/// subtree, whose first leaf lies outside its range (as before, the write
/// routed the key past it); and one for each of the walk's checks: a page
/// at two places, the write's leaf at one and the other passed as shared
/// (the net edits put all of the leaf's items); a leaf the walk reads
/// whose bytes cannot prove its keys in order, one of them out of order,
/// so that a delete's searches took a key outside the deleted path with
/// it (net edits that delete `z`, and `d` and `e`, which the draft keeps);
/// and a leaf a delete drops whole whose keys lie below its separator (the
/// net edits right, the leaf outside its range when read).
fn disagreeing_versions() -> Result<(), String> {
    use tree::built::Shape;
    let item = |path: &[&[u8]], kind: u8| {
        let value = if kind == crate::page::KIND_LIST {
            vec![]
        } else {
            vec![7]
        };
        (kind, key::encode(path), value)
    };
    let leaf = |keys: &[&[u8]]| {
        let items = keys.iter().map(|k| item(&[k], crate::page::KIND_VALUE));
        Shape::Leaf(items.collect())
    };
    let index = |children, separators: &[&[u8]]| {
        Shape::Index(
            children,
            separators.iter().map(|s| key::encode(&[s])).collect(),
        )
    };
    let put = |s: &[u8], v: u8| Edit::leaf(vec![s.to_vec()], vec![v]);
    let swapped = || index(vec![leaf(&[b"c", b"d"]), leaf(&[b"a", b"b"])], &[b"c"]);
    let twice = || index(vec![leaf(&[b"a", b"b"]), Shape::Again(vec![0])], &[b"b"]);
    let misplaced = || index(vec![leaf(&[b"a", b"d"]), leaf(&[b"b", b"c"])], &[b"b"]);
    // The second child's first leaf lies outside the range the root gives
    // it: a seek past the first leaf steps into it, where the separator
    // `ba` would route the key past it.
    let stepped = index(
        vec![
            index(vec![leaf(&[b"a", b"b"])], &[]),
            index(vec![leaf(&[b"n"]), leaf(&[b"o", b"p"])], &[b"ba"]),
        ],
        &[b"m"],
    );
    let far_twice = index(
        vec![
            leaf(&[b"a", b"b"]),
            leaf(&[b"n", b"o"]),
            Shape::Again(vec![0]),
        ],
        &[b"m", b"x"],
    );
    // Keys of 4,200 bytes `p` and a letter: the leaf holds their first
    // 1,024 bytes, which cannot prove their order.
    let long = |x: &[u8]| [&[b'p'; 4200][..], x].concat();
    let (lc, lz) = (long(b"c"), long(b"z"));
    let value = crate::page::KIND_VALUE;
    let unproven = Shape::Leaf(vec![
        item(&[&long(b"a")], value),
        item(&[&long(b"b")], value),
        item(&[&lc], crate::page::KIND_LIST),
        item(&[&lz], value),
        item(&[&lc, b"2"], value),
        item(&[&lc, b"3"], value),
        item(&[&long(b"d")], value),
        item(&[&long(b"e")], value),
    ]);
    let under = |keys: &[&[u8]]| {
        let items = keys.iter().map(|k| match *k {
            b"t" => item(&[b"t"], crate::page::KIND_LIST),
            b"s" | b"u" | b"v" => item(&[k], value),
            k => item(&[b"t", k], value),
        });
        Shape::Leaf(items.collect())
    };
    let t = |k: &[u8]| key::encode(&[b"t", k]);
    let dropped = Shape::Index(
        vec![
            under(&[b"s", b"t", b"a"]),
            under(&[b"b", b"c"]),
            under(&[b"c5", b"c6"]),
            under(&[b"f", b"g"]),
            under(&[b"u", b"v"]),
        ],
        vec![t(b"b"), t(b"d"), t(b"f"), key::encode(&[b"u"])],
    );
    let delete = |path: &[&[u8]]| Edit::delete(path.iter().map(|s| s.to_vec()).collect());
    // A name, the version, the batch, the net edits with the checks left
    // out, and the page the write now fails on (its place below the root)
    // and why.
    type Case = (
        &'static str,
        Shape,
        Edit,
        Vec<Edit>,
        Option<(Vec<usize>, &'static str)>,
    );
    let outside = "a key outside its separators";
    let cases: Vec<Case> = vec![
        (
            "c d and a b swapped, delete b",
            swapped(),
            delete(&[b"b"]),
            vec![],
            Some((vec![0], outside)),
        ),
        (
            "a b at two places, put c",
            twice(),
            put(b"c", 1),
            vec![put(b"a", 7), put(b"b", 7), put(b"c", 1)],
            Some((vec![1], outside)),
        ),
        (
            "a b at two places, put e",
            twice(),
            put(b"e", 1),
            vec![put(b"a", 7), put(b"b", 7), put(b"e", 1)],
            Some((vec![1], outside)),
        ),
        (
            "a d and b c, put e",
            misplaced(),
            put(b"e", 1),
            vec![put(b"e", 1)],
            None,
        ),
        (
            "a d and b c, put aa",
            misplaced(),
            put(b"aa", 1),
            vec![put(b"aa", 1)],
            Some((vec![0], outside)),
        ),
        (
            "n below m and above ba, put bb",
            stepped,
            put(b"bb", 1),
            vec![put(b"bb", 1)],
            Some((vec![1, 0], outside)),
        ),
        (
            "a b at the first and last of three places, put c",
            far_twice,
            put(b"c", 1),
            vec![put(b"a", 7), put(b"b", 7), put(b"c", 1)],
            Some((vec![0], "a page its tree reaches at two places")),
        ),
        (
            "long keys, z after c, delete c",
            unproven,
            delete(&[&lc]),
            vec![
                delete(&[&lc]),
                put(&long(b"d"), 7),
                put(&long(b"e"), 7),
                delete(&[&lz]),
                delete(&[&lc, b"2"]),
                delete(&[&lc, b"3"]),
                delete(&[&long(b"d")]),
                delete(&[&long(b"e")]),
            ],
            Some((vec![], NOT_FOLLOWING_TEXT)),
        ),
        (
            "t/c5 t/c6 below their separator t/d, delete t",
            dropped,
            delete(&[b"t"]),
            vec![delete(&[b"t"])],
            Some((vec![2], outside)),
        ),
    ];
    for (name, shape, edit, before, fails) in cases {
        let store = Arc::new(MemStore::new(Numbering::Sequential));
        let root = tree::built::shaped(&store, &shape);
        if tree::check(&*store, root).is_ok()
            || listing(&Tree::open(&*store, root).unwrap()).is_ok()
        {
            return Err(format!("{name}: the version reads"));
        }
        let batch = [edit];
        let old = tree::leaving_out(&WRITE_CHECKS, || draft_edits(&store, root, &batch));
        if old.as_ref() != Ok(&before) {
            let old = old.map(|edits| {
                edits
                    .iter()
                    .map(|e| shown(edit_path_of(e)))
                    .collect::<Vec<_>>()
            });
            return Err(format!("{name}: with the checks left out, {old:?}"));
        }
        let now = draft_edits(&store, root, &batch);
        let want = match fails {
            None => Ok(before),
            Some((place, why)) => {
                let mut page = store.read(root.page, &root.hash).unwrap();
                for c in place {
                    let child = page.child(c);
                    page = store.read(child.number, &child.hash).unwrap();
                }
                Err(DraftError::Tree(tree::Error::Page(PageFault {
                    page: page.number(),
                    hash: page.hash(),
                    fault: Fault::Malformed(why),
                })))
            }
        };
        if now != want {
            return Err(format!("{name}: {now:?}"));
        }
    }
    Ok(())
}

/// What an item out of order with the one before it is.
const NOT_FOLLOWING_TEXT: &str = "an item that does not follow the one before it";

#[test]
fn a_write_on_versions_whose_pages_disagree_fails_naming_the_page() {
    disagreeing_versions().unwrap();
}

/// A segment written `x`, or `~x` for 4,200 bytes `p` and `x`: a key that
/// spills, of which a page holds a start it shares with every other such
/// key, so that the page cannot prove their order.
fn segment_of(text: &str) -> Vec<u8> {
    match text.strip_prefix('~') {
        Some(rest) => [&[b'p'; 4200][..], rest.as_bytes()].concat(),
        None => text.as_bytes().to_vec(),
    }
}

/// The path written `a/b`.
fn path_of(text: &str) -> Path {
    text.split('/').map(segment_of).collect()
}

/// A leaf of the keys written `keys`, in that order, each holding a value.
fn leaf_of(keys: &[&str]) -> tree::built::Shape {
    let items = keys
        .iter()
        .map(|k| (crate::page::KIND_VALUE, key::encode(&path_of(k)), vec![7]));
    tree::built::Shape::Leaf(items.collect())
}

/// An index page over `children` with the separators written `seps`.
fn index_of(children: Vec<tree::built::Shape>, seps: &[&str]) -> tree::built::Shape {
    let seps = seps.iter().map(|s| key::encode(&path_of(s))).collect();
    tree::built::Shape::Index(children, seps)
}

/// An index page over `child` alone.
fn above(child: tree::built::Shape) -> tree::built::Shape {
    index_of(vec![child], &[])
}

/// An error as the versions below state it: a malformed page by its
/// number and reason.
fn stated(e: &tree::Error) -> String {
    match e {
        tree::Error::Page(PageFault {
            page,
            fault: Fault::Malformed(why),
            ..
        }) => format!("malformed page {page}: {why}"),
        e => e.to_string(),
    }
}

/// What `tree::apply` alone makes of an entry of `edits` on `root`,
/// applied and committed in one unit as the store applies an entry
/// (`Store::append`, and the replay at an open): the keys of the new
/// version, or the error.
fn applied_alone(store: &MemStore, root: Root, edits: &[Edit]) -> String {
    let new = match real(store, Some(root), 2, edits) {
        Ok(new) => new,
        Err(e) => return stated(&e),
    };
    match Tree::open(store, new)
        .map_err(fail)
        .and_then(|t| listing(&t))
    {
        Ok(items) => {
            let keys: Vec<String> = items.iter().map(|(p, _)| shown(p)).collect();
            format!("ok: {}", keys.join(" "))
        }
        Err(e) => format!("ok, and the new version does not read: {e}"),
    }
}

/// What a draft over `root` makes of one batch of `edits`: its net
/// edits, or where it failed and why.
fn drafted(store: &Arc<MemStore>, root: Root, edits: &[Edit]) -> String {
    let error = |e: &DraftError| match e {
        DraftError::Tree(e) => stated(e),
        e => e.to_string(),
    };
    let mut draft = match Draft::over(Arc::clone(store), root, 1) {
        Ok(draft) => draft,
        Err(e) => return format!("over: {}", error(&e)),
    };
    if let Err(e) = draft.apply(edits) {
        return format!("batch: {}", error(&e));
    }
    match draft.edits(&bounds()) {
        Ok(net) => {
            let edits: Vec<String> = net.edits.iter().map(|e| shown(edit_path_of(e))).collect();
            format!("net edits: {}", edits.join(" "))
        }
        Err(e) => format!("net edits: {}", error(&e)),
    }
}

/// The page at `place` (the child taken at each level) of the version
/// `root` names.
fn page_at(store: &MemStore, root: Root, place: &[usize]) -> PageNo {
    let mut page = store.read(root.page, &root.hash).unwrap();
    for &c in place {
        let child = page.child(c);
        page = store.read(child.number, &child.hash).unwrap();
    }
    page.number()
}

/// A version of [`review_versions`]: its name, its pages, an entry on it,
/// what `tree::apply` alone gave before, the place and reason it now
/// fails on, and whether only the net edits' walk sees it.
type ReviewVersion = (
    &'static str,
    tree::built::Shape,
    Vec<Edit>,
    &'static str,
    (Vec<usize>, &'static str),
    bool,
);

/// The versions of the review of #2282 by experiment, each written page
/// by page and refused by `tree::check`, with an entry on it; what
/// `tree::apply` alone made of it with the write side's checks left out;
/// and the page (its place below the root) and reason it now fails on,
/// with whether only a draft's net edits see it (the walk's checks).
fn review_versions() -> Vec<ReviewVersion> {
    use tree::built::Shape;
    let outside = "a key outside its separators";
    let beyond = "a separator outside its page's range";
    let del = |p: &str| Edit::delete(path_of(p));
    let put = |p: &str| Edit::leaf(path_of(p), vec![1]);
    // (a): the root [A | B] under `q`; A's second leaf, `q
    // q/m`, lies outside the range the root gives A; B holds the same
    // keys in its range, and `q/x`. The delete of `q` empties B, A takes
    // in B's range and the root gives way to A: the leaf the delete then
    // copies (`touch`) was held to that widened range, and the entry
    // kept `q` and `q/m`.
    let a = || {
        index_of(
            vec![
                index_of(vec![leaf_of(&["a"]), leaf_of(&["q", "q/m"])], &["q"]),
                index_of(vec![leaf_of(&["q", "q/m"]), leaf_of(&["q/x"])], &["q/x"]),
            ],
            &["q"],
        )
    };
    // (b): A's second leaf `q/m` lies beyond the root's `q`; B holds `q`.
    // The delete of `q` never enters `q/m`: the join alone brought it
    // into range.
    let b = || {
        index_of(
            vec![
                index_of(vec![leaf_of(&["a"]), leaf_of(&["q/m"])], &["q/m"]),
                above(leaf_of(&["q"])),
            ],
            &["q"],
        )
    };
    // The same under a root that keeps a second child, so that A takes
    // in B by a join and the root stays.
    let beside = |x: Shape| index_of(vec![x, above(above(leaf_of(&["z"])))], &["y"]);
    vec![
        (
            "1(a): delete q, the root gives way to A",
            a(),
            vec![del("q")],
            "ok: a q q/m",
            (vec![0, 1], outside),
            false,
        ),
        (
            "1(a) under a root that stays",
            beside(a()),
            vec![del("q")],
            "ok: a q q/m z",
            (vec![0, 0, 1], outside),
            false,
        ),
        (
            "1(a) one level up",
            index_of(
                vec![
                    index_of(
                        vec![above(leaf_of(&["a"])), above(leaf_of(&["q", "q/m"]))],
                        &["q"],
                    ),
                    index_of(
                        vec![above(leaf_of(&["q", "q/m"])), above(leaf_of(&["q/x"]))],
                        &["q/x"],
                    ),
                ],
                &["q"],
            ),
            vec![del("q")],
            "ok: a q q/m",
            (vec![0, 1, 0], outside),
            false,
        ),
        (
            "1(b): delete q, the root gives way to A",
            b(),
            vec![del("q")],
            "ok: a q/m",
            (vec![0], beyond),
            false,
        ),
        (
            "1(b) under a root that stays",
            beside(b()),
            vec![del("q")],
            "ok: a q/m z",
            (vec![0, 0], beyond),
            false,
        ),
        (
            "1(b) a level down the edge",
            index_of(
                vec![
                    index_of(
                        vec![
                            above(leaf_of(&["a"])),
                            index_of(vec![leaf_of(&["p"]), leaf_of(&["q/m"])], &["q/m"]),
                        ],
                        &["p"],
                    ),
                    above(above(leaf_of(&["q"]))),
                ],
                &["q"],
            ),
            vec![del("q")],
            "ok: a p q/m",
            (vec![0, 1], beyond),
            false,
        ),
        (
            "1(b) the other way: A takes in the range below it",
            index_of(
                vec![
                    above(leaf_of(&["c"])),
                    index_of(vec![leaf_of(&["a"]), leaf_of(&["n"])], &["b"]),
                ],
                &["m"],
            ),
            vec![del("c")],
            "ok: a n",
            (vec![1], beyond),
            false,
        ),
        // The root gives way twice: to the index page the join copied,
        // and then to the page below it, which the entry has not copied.
        // Neither has a separator for the edge check. The leaf left, `a
        // q`, lies past the root's `q`, and the delete of `q` copies it
        // next: it keeps the place the version gave it through both (the
        // cross-provider review of `99952304e`).
        (
            "1(a) through two pages of one child",
            index_of(
                vec![
                    above(above(leaf_of(&["a", "q"]))),
                    above(above(leaf_of(&["q"]))),
                ],
                &["q"],
            ),
            vec![del("q")],
            "ok: a q",
            (vec![0, 0, 0], outside),
            false,
        ),
        // An empty leaf below the root, which a read of it refuses, is
        // the tree's root by the time the delete copies it: it is read
        // as the page below the root that the version holds it as.
        (
            "an empty leaf below the root, the root when it is copied",
            index_of(vec![above(leaf_of(&[])), above(leaf_of(&["q"]))], &["q"]),
            vec![del("q")],
            "ok: ",
            (vec![0, 0], "an empty leaf below the root"),
            false,
        ),
        // A join takes in a leaf below its separator (S1).
        (
            "2, S1: a join takes in a leaf below its separator",
            index_of(vec![leaf_of(&["~a"]), leaf_of(&["~c", "~e"])], &["~d"]),
            vec![del("~a")],
            "ok: cx4201 ex4201",
            (vec![1], outside),
            false,
        ),
        // The backward search steps back into a leaf below its separator,
        // which the delete then drops whole unread (S3).
        (
            "2, S3: the backward search steps into a leaf below its separator",
            index_of(
                vec![leaf_of(&["a", "k"]), leaf_of(&["k/b"]), leaf_of(&["z"])],
                &["k/c", "k/d"],
            ),
            vec![del("k")],
            "ok: a z",
            (vec![1], outside),
            false,
        ),
        // Spilled separators out of order around a leaf the draft
        // shares: both leaves lie in their ranges, and the second begins
        // before the first ends (S5, S12).
        (
            "2, S5: spilled separators out of order around a shared leaf",
            index_of(
                vec![leaf_of(&["~c"]), leaf_of(&["~m"]), leaf_of(&["~ba"])],
                &["~y", "~b"],
            ),
            vec![put("a"), put("~bz")],
            "ok, and the new version does not read: ",
            (vec![2], NOT_FOLLOWING_TEXT),
            true,
        ),
        // A later edit's search steps from a leaf the entry copied into
        // one it has not, below the root it copied, which lies below its
        // separator: held to the range the version gave it there.
        (
            "2: a later edit's search below the copied root",
            index_of(vec![leaf_of(&["a", "l"]), leaf_of(&["c"])], &["m"]),
            vec![put("b"), put("lz")],
            "ok, and the new version does not read: ",
            (vec![1], outside),
            false,
        ),
        // A later edit's backward search steps back, below the root the
        // entry copied, into a leaf below its separator (S3's version).
        (
            "2: a later edit's backward search below the copied root",
            index_of(
                vec![leaf_of(&["a", "k"]), leaf_of(&["k/b"]), leaf_of(&["z"])],
                &["k/c", "k/d"],
            ),
            vec![put("b"), del("k")],
            "ok: a b z",
            (vec![1], outside),
            false,
        ),
        // The edge a join widens, through an index page an earlier put of
        // the entry copied.
        (
            "2: 1(b) a level down the edge, which a put copied",
            index_of(
                vec![
                    index_of(
                        vec![
                            above(leaf_of(&["a"])),
                            index_of(vec![leaf_of(&["p", "pz"]), leaf_of(&["q/m"])], &["q/m"]),
                        ],
                        &["p"],
                    ),
                    above(above(leaf_of(&["q"]))),
                ],
                &["q"],
            ),
            vec![put("pm"), del("q")],
            "ok: a p pm pz q/m",
            (vec![0, 1], beyond),
            false,
        ),
        // The edge two levels down, through pages the entry has not copied.
        (
            "2: 1(b) two levels down the edge",
            index_of(
                vec![
                    index_of(
                        vec![
                            above(above(leaf_of(&["a"]))),
                            index_of(
                                vec![
                                    above(leaf_of(&["p"])),
                                    index_of(vec![leaf_of(&["pp"]), leaf_of(&["q/m"])], &["q/m"]),
                                ],
                                &["pp"],
                            ),
                        ],
                        &["p"],
                    ),
                    above(above(above(leaf_of(&["q"])))),
                ],
                &["q"],
            ),
            vec![del("q")],
            "ok: a p pp q/m",
            (vec![0, 1, 1], beyond),
            false,
        ),
        // Every separator down the edge, not only the last: spilled
        // separators out of order, the first past the separator the join
        // removes, the last below it; the first leaf holds `~n`, which
        // the version held past the root's `~m`.
        (
            "2: 1(b) a separator past the fence before the last",
            index_of(
                vec![
                    index_of(
                        vec![leaf_of(&["a", "~n"]), leaf_of(&["~x"]), leaf_of(&["~c"])],
                        &["~y", "~b"],
                    ),
                    above(leaf_of(&["~q"])),
                ],
                &["~m"],
            ),
            vec![del("~q")],
            "ok, and the new version does not read: ",
            (vec![0], beyond),
            false,
        ),
        // The same a level down: every separator of an index page down
        // the edge that the entry has not copied.
        (
            "2: 1(b) a separator past the fence before the last, a level down",
            index_of(
                vec![
                    index_of(
                        vec![
                            above(leaf_of(&["a"])),
                            index_of(
                                vec![leaf_of(&["~n"]), leaf_of(&["~x"]), leaf_of(&["~c"])],
                                &["~y", "~b"],
                            ),
                        ],
                        &["b"],
                    ),
                    above(above(leaf_of(&["~q"]))),
                ],
                &["~m"],
            ),
            vec![del("~q")],
            "ok, and the new version does not read: ",
            (vec![0, 1], beyond),
            false,
        ),
        // The last separator of the page that stays, not only the first:
        // A's last leaf `n` lies past the root's `m`, under A's own `n`;
        // the delete of `m` empties B, and the join would bring `n` into
        // view (the narrow check of round 1, its plant D10).
        (
            "2: 1(b) the last separator of the page that stays past the fence",
            index_of(
                vec![
                    index_of(
                        vec![leaf_of(&["a"]), leaf_of(&["g"]), leaf_of(&["n"])],
                        &["f", "n"],
                    ),
                    above(leaf_of(&["m"])),
                ],
                &["m"],
            ),
            vec![del("m")],
            "ok: a g n",
            (vec![0], beyond),
            false,
        ),
        // Children dropped whole between spilled separators out of order:
        // the delete of `~r` drops the second and third leaves with `~r/m`
        // and `~r/t` and keeps `~q/d`, below both, above the first leaf,
        // whose keys `~q/e` and `~r` then lie past it. Each leaf it copies
        // lies in its range in the version, and the reads of what it
        // touches do not fail: the entry left `~q/e`, which it does not
        // name, out of a seek's reach (the narrow check of round 1).
        (
            "a drop keeps a separator below the first it removes",
            index_of(
                vec![
                    leaf_of(&["~a", "~b", "~c", "~q", "~q/e", "~r"]),
                    leaf_of(&["~r/m", "~r/n"]),
                    leaf_of(&["~r/u"]),
                    leaf_of(&["~r/x", "~s", "~t", "~u", "~v", "~w"]),
                ],
                &["~r/m", "~r/t", "~q/d"],
            ),
            vec![del("~r")],
            "ok, and the new version does not read: ",
            (vec![], "separators out of order"),
            false,
        ),
        // A put copies a leaf of long keys out of order.
        (
            "3: a put copies a leaf of long keys out of order",
            index_of(vec![leaf_of(&["a"]), leaf_of(&["~c", "~a", "~e"])], &["p"]),
            vec![put("~f")],
            "ok, and the new version does not read: ",
            (vec![1], NOT_FOLLOWING_TEXT),
            false,
        ),
        // One leaf at two places, copied at the first and dropped whole at
        // the second.
        (
            "4: a leaf at two places, copied at one and dropped at the other",
            index_of(
                vec![
                    leaf_of(&["k", "k/a"]),
                    Shape::Again(vec![0]),
                    leaf_of(&["k/u", "z"]),
                ],
                &["k/m", "k/t"],
            ),
            vec![del("k")],
            "the page store failed: ",
            (vec![0], "a page its tree reaches at two places"),
            false,
        ),
    ]
}

/// Each of [`review_versions`]: refused by `tree::check`; with the write
/// side's checks left out, `tree::apply` alone gave what it gave before
/// them; now `tree::apply` alone (the store's entry path) and a draft's
/// batch fail as malformed, naming the page; or, for the walk's checks,
/// `tree::apply` alone is as before and the draft's net edits fail so.
fn review_versions_fail() -> Result<(), String> {
    for (name, shape, edits, before, (place, why), walk) in review_versions() {
        let store = Arc::new(MemStore::new(Numbering::Sequential));
        let root = tree::built::shaped(&store, &shape);
        if tree::check(&*store, root).is_ok() {
            return Err(format!("{name}: tree::check accepts the version"));
        }
        let old = tree::leaving_out(&WRITE_CHECKS, || applied_alone(&store, root, &edits));
        if !old.starts_with(before) {
            return Err(format!("{name}: with the checks left out, {old}"));
        }
        let named = format!("malformed page {}: {why}", page_at(&store, root, &place));
        let (alone, draft) = match walk {
            false => (named.clone(), format!("batch: {named}")),
            true => (old, format!("net edits: {named}")),
        };
        let now = applied_alone(&store, root, &edits);
        if now != alone {
            return Err(format!("{name}: tree::apply alone, {now}"));
        }
        let now = drafted(&store, root, &edits);
        if now != draft {
            return Err(format!("{name}: a draft, {now}"));
        }
    }
    Ok(())
}

#[test]
fn a_write_on_the_versions_of_the_review_fails_naming_the_page() {
    review_versions_fail().unwrap();
}

/// A draft's page and a page beneath it can share a number: a draft
/// numbers its pages from the top of the range and reads each by number
/// and hash (`DraftPages`). An entry that releases both releases two
/// pages, not one page at two places. The store here numbers its first
/// page as a draft numbers its first (the page file never does): the
/// draft's first leaf takes the number of the overflow page beneath it,
/// and the delete of `a` copies that leaf and drops that overflow page.
#[test]
fn a_draft_page_and_one_beneath_with_its_number_are_two_pages() {
    let store = Arc::new(MemStore::new(Numbering::Scattered(0xcf9a_04af_fa6b_adc1)));
    let root = real(&*store, None, 1, &[Edit::leaf(path_of("a"), vec![7; 5000])]).unwrap();
    let mut draft = Draft::over(Arc::clone(&store), root, 1).unwrap();
    draft.apply(&[Edit::leaf(path_of("b"), vec![1])]).unwrap();
    let leaf = draft.root();
    let beneath = store.read(root.page, &root.hash).unwrap();
    let overflow = beneath.item(0).refs.get(0);
    assert_eq!((leaf.page, overflow.0), (u64::MAX, u64::MAX));
    assert_ne!(leaf.hash, overflow.1);
    draft.apply(&[Edit::delete(path_of("a"))]).unwrap();
    let net = draft.edits(&bounds()).unwrap().edits;
    let paths: Vec<String> = net.iter().map(|e| shown(edit_path_of(e))).collect();
    assert_eq!(paths, ["a", "b"]);
}

/// A version written page by page ([`tree::built::shaped`]) whose pages
/// may disagree, and what was done to them.
struct Disagreeing {
    store: Arc<MemStore>,
    root: Root,
    /// The paths the tree was drawn with, before anything was done to it.
    paths: Vec<Path>,
    done: Vec<&'static str>,
}

/// A segment: one or two of the letters `a` to `f`, or one time in six a
/// long one, 4,200 bytes `p` and a letter, whose keys spill and share
/// their first 1,024 bytes, so that leaves and index pages cannot prove
/// their order (`Page::keys_ordered`).
fn disagreeing_segment(rng: &mut Rng) -> Vec<u8> {
    if rng.below(6) == 0 {
        let mut long = vec![b'p'; 4200];
        long.push(b'a' + rng.below(6) as u8);
        return long;
    }
    (0..rng.range(1, 2))
        .map(|_| b'a' + rng.below(6) as u8)
        .collect()
}

fn disagreeing_value(rng: &mut Rng) -> Node {
    let len = if rng.percent(10) { 2000 } else { 3 };
    Node::Value(vec![rng.below(256) as u8; len])
}

/// The place (the child taken at each level from the root) of every node
/// of `shape`, in the tree's order, with its depth and whether it is a
/// leaf.
fn shape_places(shape: &tree::built::Shape) -> Vec<(Vec<usize>, bool)> {
    fn walk(shape: &tree::built::Shape, place: &mut Vec<usize>, out: &mut Vec<(Vec<usize>, bool)>) {
        match shape {
            tree::built::Shape::Leaf(_) => out.push((place.clone(), true)),
            tree::built::Shape::Index(children, _) => {
                out.push((place.clone(), false));
                for (i, child) in children.iter().enumerate() {
                    place.push(i);
                    walk(child, place, out);
                    place.pop();
                }
            }
            tree::built::Shape::Again(_) => out.push((place.clone(), false)),
        }
    }
    let mut out = Vec::new();
    walk(shape, &mut Vec::new(), &mut out);
    out
}

fn shape_at<'s>(shape: &'s mut tree::built::Shape, place: &[usize]) -> &'s mut tree::built::Shape {
    match place.split_first() {
        None => shape,
        Some((&i, rest)) => match shape {
            tree::built::Shape::Index(children, _) => shape_at(&mut children[i], rest),
            _ => unreachable!("a place below a leaf"),
        },
    }
}

/// A tree drawn by `rng`: two to four lists at the top, up to six children
/// under each, a third of them lists of one to three; in leaves of one to
/// four items, under index pages of two to four children (one where the
/// leaves run out), the separator of each child its first key. Then none,
/// one or two of these done to its pages, each valid alone: two leaves,
/// or two index pages, swapped; a key moved to another leaf; a separator
/// moved between its neighbours; two items of a leaf of long keys
/// swapped; and last, one page put at a second place.
fn disagreeing(rng: &mut Rng) -> Disagreeing {
    use tree::built::Shape;
    let mut nodes: BTreeMap<Path, Node> = BTreeMap::new();
    for _ in 0..rng.range(2, 4) {
        let top = vec![disagreeing_segment(rng)];
        nodes.insert(top.clone(), Node::List);
        for _ in 0..rng.range(0, 6) {
            let mut child = top.clone();
            child.push(disagreeing_segment(rng));
            if rng.percent(33) {
                nodes.entry(child.clone()).or_insert(Node::List);
                for _ in 0..rng.range(1, 3) {
                    let mut under = child.clone();
                    under.push(disagreeing_segment(rng));
                    let value = disagreeing_value(rng);
                    nodes.entry(under).or_insert(value);
                }
            } else {
                let value = disagreeing_value(rng);
                nodes.entry(child).or_insert(value);
            }
        }
    }
    let paths: Vec<Path> = nodes.keys().cloned().collect();
    let mut items: Vec<tree::built::Item> = nodes
        .iter()
        .map(|(path, node)| (node.kind(), key::encode(path), node.value().to_vec()))
        .collect();
    items.sort_by(|a, b| a.1.cmp(&b.1));
    let mut level: Vec<(Shape, Vec<u8>)> = Vec::new();
    while !items.is_empty() {
        let n = rng.range(1, 4).min(items.len());
        let leaf: Vec<_> = items.drain(..n).collect();
        let first = leaf[0].1.clone();
        level.push((Shape::Leaf(leaf), first));
    }
    while level.len() > 1 {
        let mut next = Vec::new();
        let mut rest = level.into_iter().peekable();
        while rest.peek().is_some() {
            let group: Vec<_> = rest.by_ref().take(rng.range(2, 4)).collect();
            let first = group[0].1.clone();
            let separators = group[1..].iter().map(|(_, k)| k.clone()).collect();
            let children = group.into_iter().map(|(s, _)| s).collect();
            next.push((Shape::Index(children, separators), first));
        }
        level = next;
    }
    let mut shape = level.pop().expect("a tree of one node at least").0;
    let mut done = Vec::new();
    let mutations = [0, 1, 1, 1, 2, 2][rng.below(6)];
    let mut twice = false;
    for _ in 0..mutations {
        let places = shape_places(&shape);
        let depth_of = |p: &Vec<usize>| p.len();
        match rng.below(6) {
            0 | 1 => {
                // Two leaves, or two index pages below the root, swapped.
                let leaves = rng.below(2) == 0;
                let pick: Vec<&Vec<usize>> = places
                    .iter()
                    .filter(|(p, leaf)| *leaf == leaves && !p.is_empty())
                    .map(|(p, _)| p)
                    .collect();
                let Some(&a) = pick.get(rng.below(pick.len().max(1))) else {
                    continue;
                };
                let same: Vec<&&Vec<usize>> = pick
                    .iter()
                    .filter(|p| depth_of(p) == depth_of(a) && **p != a)
                    .collect();
                let Some(&&b) = same.get(rng.below(same.len().max(1))) else {
                    continue;
                };
                let (a, b) = (a.clone(), b.clone());
                let first = std::mem::replace(shape_at(&mut shape, &a), Shape::Leaf(Vec::new()));
                let second = std::mem::replace(shape_at(&mut shape, &b), first);
                *shape_at(&mut shape, &a) = second;
                done.push(if leaves {
                    "leaves swapped"
                } else {
                    "index pages swapped"
                });
            }
            2 => {
                // A key moved from a leaf of two or more to another leaf.
                let leaves: Vec<Vec<usize>> = places
                    .iter()
                    .filter(|(_, l)| *l)
                    .map(|(p, _)| p.clone())
                    .collect();
                if leaves.len() < 2 {
                    continue;
                }
                let from = leaves[rng.below(leaves.len())].clone();
                let to = leaves[rng.below(leaves.len())].clone();
                let Shape::Leaf(items) = shape_at(&mut shape, &from) else {
                    unreachable!()
                };
                if from == to || items.len() < 2 {
                    continue;
                }
                let moved = items.remove(rng.below(items.len()));
                let Shape::Leaf(items) = shape_at(&mut shape, &to) else {
                    unreachable!()
                };
                match items.binary_search_by(|i| i.1.cmp(&moved.1)) {
                    Err(at) => items.insert(at, moved),
                    Ok(_) => {
                        let Shape::Leaf(back) = shape_at(&mut shape, &from) else {
                            unreachable!()
                        };
                        back.push(moved);
                        back.sort_by(|a, b| a.1.cmp(&b.1));
                        continue;
                    }
                }
                done.push("a key moved");
            }
            3 => {
                // A separator moved to another key between its neighbours.
                let mut keys = Vec::new();
                for (p, leaf) in &places {
                    if *leaf {
                        let Shape::Leaf(items) = shape_at(&mut shape, p) else {
                            unreachable!()
                        };
                        keys.extend(items.iter().map(|i| i.1.clone()));
                    }
                }
                let indexes: Vec<&Vec<usize>> =
                    places.iter().filter(|(_, l)| !*l).map(|(p, _)| p).collect();
                let Some(&at) = indexes.get(rng.below(indexes.len().max(1))) else {
                    continue;
                };
                let Shape::Index(_, separators) = shape_at(&mut shape, at) else {
                    continue;
                };
                if separators.is_empty() {
                    continue;
                }
                let s = rng.below(separators.len());
                let lo = s.checked_sub(1).map(|t| separators[t].clone());
                let hi = separators.get(s + 1).cloned();
                let between: Vec<&Vec<u8>> = keys
                    .iter()
                    .filter(|k| lo.as_ref().is_none_or(|lo| *k > lo))
                    .filter(|k| hi.as_ref().is_none_or(|hi| *k < hi))
                    .filter(|k| **k != separators[s])
                    .collect();
                let Some(&key) = between.get(rng.below(between.len().max(1))) else {
                    continue;
                };
                separators[s] = key.clone();
                done.push("a separator moved");
            }
            4 => {
                // Two neighbouring items of a leaf whose page cannot tell
                // their order swapped.
                let leaves: Vec<Vec<usize>> = places
                    .iter()
                    .filter(|(_, l)| *l)
                    .map(|(p, _)| p.clone())
                    .collect();
                let at = &leaves[rng.below(leaves.len())];
                let Shape::Leaf(items) = shape_at(&mut shape, at) else {
                    unreachable!()
                };
                let unproven = |a: &tree::built::Item, b: &tree::built::Item| {
                    a.1.len() > 4096 && b.1.len() > 4096 && a.1[..1024] == b.1[..1024]
                };
                let pairs: Vec<usize> = (1..items.len())
                    .filter(|&i| unproven(&items[i - 1], &items[i]))
                    .collect();
                let Some(&i) = pairs.get(rng.below(pairs.len().max(1))) else {
                    continue;
                };
                items.swap(i - 1, i);
                done.push("two items swapped");
            }
            _ => twice = true,
        }
    }
    if twice {
        // A page put again at a later place of the same depth.
        let places = shape_places(&shape);
        let below: Vec<&Vec<usize>> = places
            .iter()
            .map(|(p, _)| p)
            .filter(|p| !p.is_empty())
            .collect();
        if let Some(&a) = below.get(rng.below(below.len().max(1))) {
            let later: Vec<&&Vec<usize>> = below
                .iter()
                .filter(|p| p.len() == a.len() && **p > a)
                .collect();
            if let Some(&&b) = later.get(rng.below(later.len().max(1))) {
                *shape_at(&mut shape, b) = Shape::Again(a.clone());
                done.push("a page at two places");
            }
        }
    }
    let store = Arc::new(MemStore::new(Numbering::Sequential));
    let root = tree::built::shaped(&store, &shape);
    Disagreeing {
        store,
        root,
        paths,
        done,
    }
}

/// One or two batches of one to four edits on the paths of a drawn tree:
/// deletes of a path it holds (a subtree), of a fresh one, one time in
/// sixty of everything; puts at a path it holds, under one, or at a fresh
/// path of one to three segments.
fn disagreeing_batches(rng: &mut Rng, paths: &[Path]) -> Vec<Vec<Edit>> {
    let mut batches = Vec::new();
    for _ in 0..rng.range(1, 2) {
        let mut batch = Vec::new();
        for _ in 0..rng.range(1, 4) {
            let held = paths[rng.below(paths.len())].clone();
            let node = |rng: &mut Rng| match rng.below(4) {
                0 => Node::List,
                _ => disagreeing_value(rng),
            };
            let edit = match rng.below(10) {
                0..=2 => Edit::delete(held),
                3 if rng.percent(10) => Edit::delete(Vec::new()),
                3 => Edit::delete(vec![disagreeing_segment(rng)]),
                4 | 5 => Edit::Put {
                    path: held,
                    node: node(rng),
                },
                6 | 7 => {
                    let mut path = held;
                    path.push(disagreeing_segment(rng));
                    Edit::Put {
                        path,
                        node: node(rng),
                    }
                }
                _ => Edit::Put {
                    path: (0..rng.range(1, 3))
                        .map(|_| disagreeing_segment(rng))
                        .collect(),
                    node: node(rng),
                },
            };
            batch.push(edit);
        }
        batches.push(batch);
    }
    batches
}

/// Whether a cursor's read of what `edit` touches fails as malformed on
/// `tree`: the node at each ancestor of a put's path and at the path itself
/// (the first item a seek of it finds), and the first and last nodes of
/// the subtree a put replaces (under its path) or a delete removes (the
/// path's and under it), as a seek forward and one backward find them, the
/// last sought when there is a first.
fn touched_read_fails(tree: &Tree<'_, MemStore>, edit: &Edit) -> bool {
    let failed = |item: Option<Result<tree::Item, tree::Error>>| {
        matches!(
            item,
            Some(Err(tree::Error::Page(PageFault {
                fault: Fault::Malformed(_),
                ..
            })))
        )
    };
    let point = |k: &[u8]| {
        tree.range(Bound::Included(k), Bound::Included(k), Direction::Forward)
            .next()
    };
    let (path, put) = match edit {
        Edit::Put { path, .. } => (path, true),
        Edit::Delete { path } => (path, false),
    };
    let key = key::encode(path);
    if put {
        for depth in 1..=path.len() {
            if failed(point(&key::encode(&path[..depth]))) {
                return true;
            }
        }
    }
    let lo = if put {
        [&key[..], &[0]].concat()
    } else {
        key.clone()
    };
    let end = key::subtree_end(&key);
    let hi = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let first = tree
        .range(Bound::Included(&lo), hi, Direction::Forward)
        .next();
    match first {
        Some(Ok(_)) => failed(
            tree.range(Bound::Included(&lo), hi, Direction::Backward)
                .next(),
        ),
        other => failed(other),
    }
}

/// Whether a cursor's read of what `batches` touch fails as malformed: of
/// each edit in turn ([`touched_read_fails`]), on the version the edits
/// before it make, each applied alone as an entry of its own, so that it
/// reads the working copy the batch's own apply reads there. The reads
/// stop where an edit cannot be applied alone.
fn touched_reads_fail(store: &MemStore, root: Root, batches: &[Vec<Edit>]) -> bool {
    let mut version = root;
    for (entry, edit) in (1_000..).zip(batches.iter().flatten()) {
        let Ok(tree) = Tree::open(store, version) else {
            return false;
        };
        if touched_read_fails(&tree, edit) {
            return true;
        }
        match real(store, Some(version), entry, std::slice::from_ref(edit)) {
            Ok(next) => version = next,
            Err(_) => return false,
        }
    }
    false
}

/// What a draft over a version made of batches: its root hash after each
/// batch, then its net edits; or the batch (`batches.len()`: the net edits)
/// that failed, and why.
#[derive(Debug, PartialEq, Eq)]
struct Wrote {
    roots: Vec<Hash>,
    end: Result<Vec<Edit>, (usize, DraftError)>,
}

fn wrote(store: &Arc<MemStore>, root: Root, batches: &[Vec<Edit>]) -> (Wrote, Option<Listing>) {
    let mut roots = Vec::new();
    let mut draft = match Draft::over(Arc::clone(store), root, 1) {
        Ok(draft) => draft,
        Err(e) => {
            return (
                Wrote {
                    roots,
                    end: Err((0, e)),
                },
                None,
            )
        }
    };
    for (b, batch) in batches.iter().enumerate() {
        if let Err(e) = draft.apply(batch) {
            return (
                Wrote {
                    roots,
                    end: Err((b, e)),
                },
                None,
            );
        }
        roots.push(draft.root().hash);
    }
    let end = draft.edits(&bounds()).map(|net| net.edits);
    let end = end.map_err(|e| (batches.len(), e));
    let read = draft.tree().ok().and_then(|tree| listing(&tree).ok());
    (Wrote { roots, end }, read)
}

/// What [`write_on_disagreeing`] drew and saw, counted.
#[derive(Default)]
struct Tally {
    versions: u64,
    done: BTreeMap<&'static str, u64>,
    refused: BTreeMap<String, u64>,
    reads_failed: u64,
    wrote: BTreeMap<String, u64>,
    unchanged: u64,
}

impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{} versions; done to their pages:", self.versions)?;
        for (what, n) in &self.done {
            writeln!(f, "  {what}: {n}")?;
        }
        writeln!(f, "tree::check:")?;
        for (why, n) in &self.refused {
            writeln!(f, "  {why}: {n}")?;
        }
        writeln!(
            f,
            "a read of what the batches touch failed on {}",
            self.reads_failed
        )?;
        writeln!(f, "the write:")?;
        for (how, n) in &self.wrote {
            writeln!(f, "  {how}: {n}")?;
        }
        write!(
            f,
            "accepted by tree::check and written as with the checks left out: {}",
            self.unchanged
        )
    }
}

/// Runs `f`, a panic counted as its failure.
fn unpanicked<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|panic| {
        let why = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        format!("panicked: {why}")
    })
}

/// One seed of `a_write_fails_where_a_read_of_what_it_touches_fails`: a
/// version whose pages may disagree (`disagreeing`) and batches on it
/// (`disagreeing_batches`). Nothing panics; where a cursor's read of what
/// the batches touch fails as malformed, the write (a batch, or the net
/// edits) fails as malformed; where the write succeeds, its net edits are
/// the change it made: each at, above or under a path the batches name,
/// and where both versions read whole, the rule's edits for them
/// (`canon`); and on a version `tree::check` accepts, the write is what
/// it was with the checks left out.
fn write_on_disagreeing(seed: u64, tally: &mut Tally) -> Result<(), String> {
    let mut rng = Rng(seed);
    let drawn = unpanicked(|| disagreeing(&mut rng))?;
    let batches = disagreeing_batches(&mut rng, &drawn.paths);
    let (store, root) = (&drawn.store, drawn.root);
    let context = || {
        let edits: Vec<String> = batches
            .iter()
            .flatten()
            .map(|e| shown(edit_path_of(e)))
            .collect();
        format!("seed {seed} ({:?}), edits at {edits:?}", drawn.done)
    };
    let accepted = tree::check(&**store, root);
    let reads_fail = unpanicked(|| touched_reads_fail(store, root, &batches))?;
    let (now, read) =
        unpanicked(|| wrote(store, root, &batches)).map_err(|p| format!("{}: {p}", context()))?;
    tally.versions += 1;
    for what in &drawn.done {
        *tally.done.entry(what).or_default() += 1;
    }
    let refused = match &accepted {
        Ok(_) => "accepted".to_string(),
        Err(tree::Error::Page(PageFault {
            fault: Fault::Malformed(why),
            ..
        })) => format!("refused: {why}"),
        Err(e) => format!("refused: {e}"),
    };
    *tally.refused.entry(refused).or_default() += 1;
    tally.reads_failed += u64::from(reads_fail);
    let how = match &now.end {
        Ok(_) => "succeeded".to_string(),
        Err((b, e)) => {
            let at = if *b == batches.len() {
                "the net edits"
            } else {
                "a batch"
            };
            match malformed_page(e) {
                Some((_, why)) => format!("failed in {at}: {why}"),
                None => format!("failed in {at}: {e}"),
            }
        }
    };
    *tally.wrote.entry(how).or_default() += 1;
    match &now.end {
        Err((_, e)) if reads_fail && malformed_page(e).is_none() => {
            return Err(format!(
                "{}: a read failed as malformed, the write with {e}",
                context()
            ));
        }
        Ok(edits) => {
            if reads_fail {
                let paths: Vec<String> = edits.iter().map(|e| shown(edit_path_of(e))).collect();
                return Err(format!(
                    "{}: a read failed, the write gave {paths:?}",
                    context()
                ));
            }
            if let Some(edit) = foreign(edits, &batches) {
                let edit = shown(edit_path_of(edit));
                return Err(format!(
                    "{}: a net edit the batches did not make: {edit}",
                    context()
                ));
            }
            let before = Tree::open(&**store, root).map_err(fail)?;
            if let (Ok(v), Some(d)) = (listing(&before), &read) {
                if *edits != canon(&map(&v), &map(d)) {
                    return Err(format!("{}: the net edits are not the rule's", context()));
                }
            }
        }
        Err(_) => {}
    }
    if accepted.is_ok() {
        let old =
            unpanicked(|| tree::leaving_out(&WRITE_CHECKS, || wrote(store, root, &batches).0))?;
        if old != now {
            return Err(format!(
                "{}: {now:?}, with the checks left out {old:?}",
                context()
            ));
        }
        tally.unchanged += 1;
    }
    Ok(())
}

fn edit_path_of(edit: &Edit) -> &Path {
    match edit {
        Edit::Put { path, .. } | Edit::Delete { path } => path,
    }
}

/// A path for a message, a long segment shortened.
fn shown(path: &Path) -> String {
    let segment = |s: &Vec<u8>| match s.len() {
        0..=8 => String::from_utf8_lossy(s).into_owned(),
        n => format!("{}x{n}", s[n - 1] as char),
    };
    path.iter().map(segment).collect::<Vec<_>>().join("/")
}

/// A net edit that is not part of the change `batches` made, if there is
/// one: the change's edits are at, above or under a path the batches name,
/// or under a node the net edits put again with what is under it (format
/// section 6.7: a node whose kind or value changed while it had
/// children).
fn foreign<'e>(edits: &'e [Edit], batches: &[Vec<Edit>]) -> Option<&'e Edit> {
    let named: Vec<&Path> = batches.iter().flatten().map(edit_path_of).collect();
    let mut put: Vec<&Path> = Vec::new();
    edits.iter().find(|edit| {
        let path = edit_path_of(edit);
        let related = named
            .iter()
            .any(|n| path.starts_with(n) || n.starts_with(path))
            || put
                .iter()
                .any(|p| path.len() > p.len() && path.starts_with(p));
        if related && matches!(edit, Edit::Put { .. }) {
            put.push(path);
        }
        !related
    })
}

/// #1656: over versions written page by page whose pages disagree in
/// seeded ways (`disagreeing`), and seeded batches, a write fails as
/// malformed wherever a cursor's read of what it touches does, never
/// panics, never gives net edits that are not the change it made, and on a
/// version `tree::check` accepts is what it was before (all of the write
/// side's checks left out). `OM_WRITE_SEEDS` seeds (800 by default, from
/// 0); it prints what it drew with `--nocapture`.
#[test]
fn a_write_fails_where_a_read_of_what_it_touches_fails() {
    let seeds = env("OM_WRITE_SEEDS", 800);
    let mut tally = Tally::default();
    for seed in 0..seeds {
        write_on_disagreeing(seed, &mut tally).unwrap();
    }
    println!("{tally}");
    assert!(tally.unchanged > 0 && tally.reads_failed > 0, "{tally}");
}

/// Each of the write side's checks left out is found by the versions of
/// `a_write_on_versions_whose_pages_disagree_fails_naming_the_page` or of
/// `a_write_on_the_versions_of_the_review_fails_naming_the_page`; and
/// those the seeded comparison finds within `OM_WRITE_PLANT_SEEDS` seeds
/// (200 by default) by it too: the first seed that finds each is printed.
#[test]
fn each_write_check_left_out_is_found() {
    let seeds = env("OM_WRITE_PLANT_SEEDS", 200);
    let mut missed = Vec::new();
    for check in WRITE_CHECKS {
        let versions = tree::leaving_out(&[check], || {
            disagreeing_versions().and_then(|()| review_versions_fail())
        })
        .err();
        let seeded = tree::leaving_out(&[check], || {
            (0..seeds).find_map(|seed| {
                let found = write_on_disagreeing(seed, &mut Tally::default()).err()?;
                Some((seed, found))
            })
        });
        println!("{check:?} left out: the versions {versions:?}; seeded {seeded:?}");
        if versions.is_none() {
            missed.push(check);
        }
    }
    assert!(
        missed.is_empty(),
        "left out, and not found by the versions: {missed:?}"
    );
}

/// The names the shared generator uses, in scope for it.
const _: (usize, usize) = (MAX_KEY, MAX_VALUE);
