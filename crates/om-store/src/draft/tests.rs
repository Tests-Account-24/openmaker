//! Tests of drafts (format section 6.7). Each of the four claims has a
//! seeded check against a model on the trees the page trees are tested
//! with (`tests/support/gen.rs`), run by its own test, and a defect
//! planted in the draft ([`Plant`]) that only its check finds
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
//!    it was (planted: a restore that applies the last batch again).
//!
//! `OM_STORE_SEEDS` raises the seeds, as for the trees.

use std::collections::{BTreeMap, BTreeSet};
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
use gen::{env, Gen, Model, Path};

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

/// The tree `seed` draws, in a store of its own: the same pages and hashes
/// for the same seed, numbered sequentially or scattered by the seed.
fn base(seed: u64) -> (Arc<MemStore>, Root, Model, Gen, u64) {
    let numbering = if seed % 2 == 0 {
        Numbering::Sequential
    } else {
        Numbering::Scattered(seed)
    };
    let store = Arc::new(MemStore::new(numbering));
    let mut gen = Gen::new(seed);
    let mut model = Model::default();
    let mut root = real(&*store, None, 1, &[]).expect("an empty tree");
    let mut entry = 1;
    for _ in 0..base_entries() {
        entry += 1;
        let edits = gen.entry(&model);
        root = real(&*store, Some(root), entry, &edits).expect("the base's entry");
        for edit in &edits {
            model.apply(entry, edit);
        }
    }
    (store, root, model, gen, entry)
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
/// [`Draft::edits`], which walks pages over the touched ranges alone.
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
fn check_reads(seed: u64, plant: Option<Plant>, batches: u64) -> Result<(), String> {
    let (store, root, mut model, mut gen, last) = base(seed);
    let (twin, twin_root, _, _, _) = base(seed);
    if twin_root != root {
        return Err("the base is not drawn the same twice".into());
    }
    let mut draft = Draft::over(store, root, last).map_err(fail)?;
    draft.plant(plant);
    let mut reference = twin_root;
    let mut entry = last;
    for _ in 0..batches {
        let batch = gen.entry(&model);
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
        let mut probes: Vec<Path> = (0..6).map(|_| gen.path(&model)).collect();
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
fn check_edits(seed: u64, plant: Option<Plant>, batches: u64) -> Result<(), String> {
    let (store, root, mut model, mut gen, last) = base(seed);
    let (twin, twin_root, _, _, _) = base(seed);
    let v = listing(&Tree::open(&*store, root).map_err(fail)?)?;
    let v_map = map(&v);
    let mut draft = Draft::over(Arc::clone(&store), root, last).map_err(fail)?;
    draft.plant(plant);
    let mut entry = last;
    let mut probe = 1_000_000;
    for b in 0..batches {
        let batch = gen.entry(&model);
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
struct Panicking {
    inner: Arc<MemStore>,
    reads: AtomicU64,
    at: AtomicU64,
}

impl PageStore for Panicking {
    type Entry<'a>
        = <MemStore as PageStore>::Entry<'a>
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

/// Claim 3: whatever a draft does (batches, reads, net edits, marks and
/// restores, frozen versions, a refused batch, a bound passed, a read that
/// fails, a panic in a read, and being dropped), the store beneath holds and
/// has done exactly what it did before the draft was made.
fn check_beneath(seed: u64, plant: Option<Plant>, batches: u64) -> Result<(), String> {
    let (store, root, mut model, mut gen, last) = base(seed);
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
            let batch = gen.entry(&model);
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
                draft.restore(&mark);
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
            let _ = draft.apply(&gen.entry(&model));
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
    let panicking = Arc::new(Panicking {
        inner: Arc::clone(&store),
        reads: AtomicU64::new(0),
        at: AtomicU64::new(0),
    });
    for at in 1..13 {
        let mut draft = Draft::over(Arc::clone(&panicking), root, last).map_err(fail)?;
        draft.plant(plant);
        panicking.reads.store(0, Ordering::Relaxed);
        panicking.at.store(at, Ordering::Relaxed);
        let batch = gen.entry(&model);
        let _ = catch_unwind(AssertUnwindSafe(|| draft.apply(&batch)));
        panicking.at.store(0, Ordering::Relaxed);
        drop(draft);
        same("a panic in a read")?;
    }
    Ok(())
}

/// Claim 4: marks taken along the batches, restored later in any order
/// and more than once, give back the draft exactly as it read at the mark
/// (and batches after a restore go on from it, as the model does); a frozen
/// version reads as it did when it was taken, whatever came after.
fn check_marks(seed: u64, plant: Option<Plant>, batches: u64) -> Result<(), String> {
    let (store, root, model, mut gen, last) = base(seed);
    let mut draft = Draft::over(store, root, last).map_err(fail)?;
    draft.plant(plant);
    let mut model = model;
    let mut marks: Vec<(Mark, Listing, Model)> = Vec::new();
    let mut frozen: Vec<(Frozen<MemStore>, Listing)> = Vec::new();
    let mut entry = last;
    for b in 0..batches * 2 {
        let batch = gen.entry(&model);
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
                draft.restore(mark);
                if listing(&draft.tree().map_err(fail)?)? != *want {
                    return Err(format!(
                        "seed {seed}: a restore is not the draft at its mark"
                    ));
                }
                model = at.clone();
            }
        }
        for (f, want) in &frozen {
            if listing(&f.tree().map_err(fail)?)? != *want {
                return Err(format!("seed {seed}: a frozen version changed"));
            }
        }
    }
    Ok(())
}

/// One claim's check of one seed, with a defect planted or none, over a
/// number of batches.
type Check = fn(u64, Option<Plant>, u64) -> Result<(), String>;

fn run(check: Check, plant: Option<Plant>) -> Result<(), String> {
    run_on(check, plant, &seeds(), batches())
}

fn run_on(check: Check, plant: Option<Plant>, seeds: &[u64], batches: u64) -> Result<(), String> {
    for &seed in seeds {
        caught(|| check(seed, plant, batches))?;
    }
    Ok(())
}

#[test]
fn a_drafts_reads_are_the_tree_units_of_work_make() {
    run(check_reads, None).unwrap();
}

#[test]
fn the_net_edits_are_the_two_versions_and_make_the_draft() {
    run(check_edits, None).unwrap();
}

#[test]
fn nothing_of_a_draft_reaches_the_store_beneath() {
    run(check_beneath, None).unwrap();
}

#[test]
fn marks_and_frozen_versions_stay_as_they_were() {
    run(check_marks, None).unwrap();
}

/// Each planted defect fails its own claim's check and no other's, on
/// fewer seeds and batches than the checks' own tests (a debug build runs
/// every check under every defect).
#[test]
fn each_planted_defect_is_found_by_its_own_check_alone() {
    let checks: [(&str, Check); 4] = [
        ("reads", check_reads),
        ("net edits", check_edits),
        ("beneath", check_beneath),
        ("marks", check_marks),
    ];
    let plants = [
        (Plant::ReordersBatch, "reads"),
        (Plant::OmitsDeletes, "net edits"),
        (Plant::PutsUnchanged, "net edits"),
        (Plant::WritesBeneath, "beneath"),
        (Plant::RestoreKeepsLater, "marks"),
    ];
    for (plant, own) in plants {
        let failed: Vec<&str> = checks
            .iter()
            .filter(|(_, check)| run_on(*check, Some(plant), &[1, 7], 12).is_err())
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
        let mut gen = Gen::new(seed);
        let mut model = Model::default();
        let base: Vec<Vec<Edit>> = (0..base_entries())
            .map(|i| {
                let edits = gen.entry(&model);
                for edit in &edits {
                    model.apply(i, edit);
                }
                edits
            })
            .collect();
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
        // The page cache may keep what the draft read: no change of what
        // the store holds.
        let unchanged = |s: crate::pagefile::Space| crate::pagefile::Space { cached: 0, ..s };
        assert_eq!(
            unchanged(store.space()),
            unchanged(space),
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
/// bound; within it the bytes are the change's own size.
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
        let (store, root, mut model, mut gen, last) = base(seed);
        let mut draft = Draft::over(Arc::clone(&store), root, last).unwrap();
        let mut entry = last;
        let mut refused = 0;
        for k in 0..batches() * 3 {
            let batch = gen.entry(&model);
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

/// The touched ranges past their bound are joined, and the net edits stay
/// the rule's: each of many records changed in a draft whose record of
/// ranges was coarsened.
#[test]
fn coarsened_ranges_give_the_same_net_edits() {
    let store = Arc::new(MemStore::new(Numbering::Sequential));
    let empty = real(&*store, None, 1, &[]).unwrap();
    let records: Vec<Edit> = (0u32..12_000)
        .map(|i| Edit::leaf(vec![b"r".to_vec(), i.to_be_bytes().to_vec()], vec![1]))
        .collect();
    let root = real(&*store, Some(empty), 2, &records).unwrap();
    let v = map(&listing(&Tree::open(&*store, root).unwrap()).unwrap());
    let mut draft = Draft::over(Arc::clone(&store), root, 2).unwrap();
    for i in (0u32..12_000).step_by(2) {
        draft
            .apply(&[Edit::leaf(
                vec![b"r".to_vec(), i.to_be_bytes().to_vec()],
                vec![2],
            )])
            .unwrap();
    }
    assert!(draft.touched.ranges.len() <= MAX_TOUCHED);
    let d = map(&listing(&draft.tree().unwrap()).unwrap());
    let net = draft.edits(&bounds()).unwrap();
    assert_eq!(net.edits.len(), 6_000);
    assert_eq!(net.edits, canon(&v, &d));
}
