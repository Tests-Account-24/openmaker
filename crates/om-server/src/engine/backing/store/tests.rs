//! The store engine's backing against the file engine's: the same writes,
//! reads, savepoints, loans and verified-index marks and kept counts, drawn
//! from a seed, run on a transaction over each from the same tree, every
//! answer, and the marks and kept counts after every step, compared
//! ([`the_store_backing_answers_as_the_file_backing`]), with a defect
//! planted in the store backing for each thing it must get right that the
//! comparison finds ([`the_comparison_finds_each_planted_defect`]); and
//! what the comparison cannot see, which reads apply the waiting writes
//! and what a write puts, shown directly.

use std::ops::Bound;
use std::sync::Arc;

use om_hbam::OwnedNode;
use om_store::page::{MemStore, Numbering, TreeName};
use om_store::tree::{Edit, Node};

use super::{diff, put_tree, Beneath, Plant, State, StoreBacking, INDEX_BOUND};
use crate::engine::backing::Backing;
use crate::engine::transaction::Transaction;
use crate::engine::view::{Direction, Head, View, NO_LIMIT};
use crate::store::tests::store_of;
use crate::store::{IndexId, Store};

/// A small random source (splitmix64), so that a seed draws the same on
/// every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn percent(&mut self, p: u64) -> bool {
        self.below(100) < p
    }
}

/// A segment of a small alphabet, so that paths meet.
fn segment(rng: &mut Rng) -> Vec<u8> {
    vec![rng.below(4) as u8]
}

fn path(rng: &mut Rng, deepest: u64) -> Vec<Vec<u8>> {
    (0..1 + rng.below(deepest)).map(|_| segment(rng)).collect()
}

/// One of two tables, `80 01` and `80 02`.
fn table(rng: &mut Rng) -> Vec<u8> {
    vec![0x80, 1 + rng.below(2) as u8]
}

/// One of two fields of a table, `1` and `2`.
fn field(rng: &mut Rng) -> Vec<u8> {
    vec![1 + rng.below(2) as u8]
}

/// A path in a table that `crate::store::verified_at` tells apart from the
/// others: the table's own node, a record or the record list, its indexes,
/// a field's, one index's postings, a field's counts (`10`, `11`), a serial
/// value, or the rest of the table.
fn table_path(rng: &mut Rng) -> Vec<Vec<u8>> {
    let mut at = vec![table(rng)];
    match rng.below(9) {
        0 => {}
        1 => at.extend([vec![0x05], segment(rng)]),
        2 => at.extend([vec![0x0d], segment(rng)]),
        3 => at.push(vec![0x01]),
        4 => at.extend([vec![0x01], field(rng)]),
        5 => at.extend([
            vec![0x01],
            field(rng),
            vec![rng.below(2) as u8],
            segment(rng),
        ]),
        6 => at.extend([vec![0x01], field(rng), vec![0x10 + rng.below(2) as u8]]),
        7 => at.extend([vec![0x03], vec![0x05], field(rng), vec![0x0c]]),
        _ => at.extend([vec![0x07], segment(rng)]),
    }
    at
}

/// An index of one of the tables: its table, field and kind (value or
/// word).
fn index_id(rng: &mut Rng) -> IndexId {
    (table(rng), field(rng), rng.below(2) as u8)
}

fn value(rng: &mut Rng) -> Vec<u8> {
    (0..rng.below(5))
        .map(|_| [0, 1, 0x41][rng.below(3) as usize])
        .collect()
}

/// A node with up to three children, `depth` levels deep at most: a leaf,
/// a list, or a list with a value of its own.
fn node(rng: &mut Rng, depth: u64) -> OwnedNode {
    if depth == 0 || rng.percent(45) {
        return OwnedNode::leaf(Vec::new(), value(rng));
    }
    let mut node = OwnedNode::list(Vec::new(), Vec::new());
    if rng.percent(15) {
        node.value = Some(value(rng)).filter(|v| !v.is_empty());
    }
    for _ in 0..rng.below(4) {
        let mut child = self::node(rng, depth - 1);
        child.segment = segment(rng);
        node.put(&[&child.segment.clone()], child);
    }
    node
}

fn tree(rng: &mut Rng) -> OwnedNode {
    let mut root = OwnedNode::list(Vec::new(), Vec::new());
    for _ in 0..rng.below(14) {
        let at = path(rng, 3);
        let segments: Vec<&[u8]> = at.iter().map(Vec::as_slice).collect();
        root.put(&segments, node(rng, 2));
    }
    root
}

/// One step of a run.
#[derive(Clone, Debug)]
enum Step {
    /// `Transaction::put` (the node without its children), checked.
    Put(Vec<Vec<u8>>, OwnedNode),
    /// `Transaction::replace`, checked.
    Replace(Vec<Vec<u8>>, OwnedNode),
    /// A replace in the upkeep scope, unchecked.
    Upkeep(Vec<Vec<u8>>, OwnedNode),
    /// `Transaction::replace_counted`.
    Counted(Vec<Vec<u8>>, OwnedNode),
    Remove(Vec<Vec<u8>>),
    /// The children of the node at the path from the segment on removed,
    /// a write each, as a commit deletes a run of records.
    Prune(Vec<Vec<u8>>, u8),
    /// One read at the path.
    Read(Vec<Vec<u8>>, Read),
    /// A read of the page store beneath the store backing's draft fails:
    /// the read that many from now, once, or (with `true`) every read of a
    /// page drawn by that number, for good. Nothing on the file backing,
    /// whose reads never fail.
    Fault(u64, bool),
    /// `Transaction::mark_index`: the index's mark kept, agreeing or not.
    Mark(IndexId, bool),
    /// `Transaction::keep_counts`: the index's counts kept.
    Counts(IndexId, (u64, u64)),
    /// A savepoint around the steps, kept or taken back.
    Savepoint(Vec<Step>, bool),
    /// A loan of the path around the steps, which stay clear of it.
    Lend(Vec<Vec<u8>>, Vec<Step>),
}

/// One read of a node, with its bounds.
#[derive(Clone, Debug)]
enum Read {
    Node,
    Subtree,
    /// A page of children: where it starts, which way, and how many at
    /// most.
    Children(Start, Direction, usize),
    /// A page of children, each with its subtree.
    Subtrees(Start, Direction, usize),
    /// A walk of up to the second number of pages, each of up to the first
    /// number of nodes, each page after where the one before ended.
    Walk(usize, usize),
    Count,
    Changed,
}

/// Where a page of children starts.
#[derive(Clone, Debug)]
enum Start {
    Unbounded,
    Included(Vec<u8>),
    Excluded(Vec<u8>),
}

impl Start {
    fn bound(&self) -> Bound<&[u8]> {
        match self {
            Start::Unbounded => Bound::Unbounded,
            Start::Included(segment) => Bound::Included(segment),
            Start::Excluded(segment) => Bound::Excluded(segment),
        }
    }
}

/// A read drawn at random: its kind, and for a page its start (unbounded,
/// or at a child that may exist, or at one that never does), direction and
/// size (1 up to more than a node of this alphabet has).
fn read(rng: &mut Rng) -> Read {
    let start = |rng: &mut Rng| {
        let segment = if rng.percent(15) {
            vec![7]
        } else {
            segment(rng)
        };
        match rng.below(3) {
            0 => Start::Unbounded,
            1 => Start::Included(segment),
            _ => Start::Excluded(segment),
        }
    };
    let direction = |rng: &mut Rng| {
        if rng.percent(50) {
            Direction::Forward
        } else {
            Direction::Backward
        }
    };
    match rng.below(9) {
        0 => Read::Node,
        1 => Read::Subtree,
        2 | 3 => Read::Children(start(rng), direction(rng), 1 + rng.below(6) as usize),
        4 | 5 => Read::Subtrees(start(rng), direction(rng), 1 + rng.below(6) as usize),
        6 => Read::Walk(1 + rng.below(4) as usize, 1 + rng.below(3) as usize),
        7 => Read::Count,
        _ => Read::Changed,
    }
}

fn clear_of(path: &[Vec<u8>], lent: &[Vec<u8>]) -> bool {
    !path.starts_with(lent) && !lent.starts_with(path)
}

fn steps(rng: &mut Rng, count: u64, depth: u64, lent: Option<&[Vec<u8>]>) -> Vec<Step> {
    let mut out = Vec::new();
    // The path last written: half the reads are of it or one of its
    // ancestors, so that they meet the writes waiting there.
    let mut last: Option<Vec<Vec<u8>>> = None;
    while (out.len() as u64) < count {
        let at = if rng.percent(35) {
            table_path(rng)
        } else {
            path(rng, 4)
        };
        if lent.is_some_and(|lent| !clear_of(&at, lent)) {
            continue;
        }
        let step = match rng.below(22) {
            0..=1 => Step::Put(at, node(rng, 1)),
            2..=4 => Step::Replace(at, node(rng, 2)),
            5..=6 => Step::Upkeep(at, node(rng, 2)),
            7 => Step::Counted(at, node(rng, 2)),
            8..=9 => Step::Remove(at),
            10 => Step::Prune(at, rng.below(4) as u8),
            11..=16 => {
                let kind = read(rng);
                // The last write's path or one of its ancestors, but the root.
                let at = match &last {
                    Some(written) if rng.percent(50) => {
                        let near = written[..1 + rng.below(written.len() as u64) as usize].to_vec();
                        if lent.is_some_and(|lent| !clear_of(&near, lent)) {
                            at
                        } else {
                            near
                        }
                    }
                    _ => at,
                };
                // The root's own kind is no content: a listing or a count of
                // it is read, not the node, its subtree or a walk from it.
                // Not while a loan lasts: the root is above the lent path.
                let root = lent.is_none()
                    && rng.percent(10)
                    && matches!(kind, Read::Children(..) | Read::Subtrees(..) | Read::Count);
                match lent {
                    // While a loan lasts, now and then the head of a node
                    // above the lent path, but the root: the one read
                    // above it that answers the same on both backings.
                    Some(lent) if lent.len() > 1 && rng.percent(15) => {
                        let above = 1 + rng.below(lent.len() as u64 - 1) as usize;
                        Step::Read(lent[..above].to_vec(), Read::Node)
                    }
                    _ => Step::Read(if root { Vec::new() } else { at }, kind),
                }
            }
            17 if depth < 2 => {
                let count = 1 + rng.below(6);
                let inner = steps(rng, count, depth + 1, lent);
                Step::Savepoint(inner, rng.percent(50))
            }
            18 if depth < 2 && lent.is_none() => {
                let lent = path(rng, 2);
                let count = 1 + rng.below(5);
                let inner = steps(rng, count, depth + 1, Some(&lent));
                Step::Lend(lent, inner)
            }
            19 if rng.percent(40) => Step::Fault(rng.below(24), rng.percent(30)),
            20 => Step::Mark(index_id(rng), rng.percent(70)),
            21 => Step::Counts(index_id(rng), (rng.below(9), rng.below(9))),
            _ => Step::Read(at, read(rng)),
        };
        if let Step::Put(at, _)
        | Step::Replace(at, _)
        | Step::Upkeep(at, _)
        | Step::Counted(at, _)
        | Step::Remove(at) = &step
        {
            last = Some(at.clone());
        }
        // After a run of children removed, half the time the read a check
        // makes of that node: its first page, as many as the children
        // before the run may be.
        // Before a loan, a third of the time a read beneath the store
        // backing's draft that fails soon: one of those the loan makes as
        // it looks for its node, or one of the batch before.
        if matches!(step, Step::Lend(..)) && rng.percent(33) {
            out.push(Step::Fault(rng.below(8), false));
        }
        let aimed = match &step {
            Step::Prune(at, from) if rng.percent(50) => Some(Step::Read(
                at.clone(),
                Read::Children(
                    Start::Unbounded,
                    Direction::Forward,
                    usize::from(*from).max(1),
                ),
            )),
            _ => None,
        };
        if let Step::Prune(at, from) = &step {
            let mut child = at.clone();
            child.push(vec![*from]);
            last = Some(child);
        }
        out.push(step);
        out.extend(aimed);
    }
    out
}

/// The read `kind` at `path` through the transaction, its answer as text.
fn reads(tx: &Transaction<'_>, path: &[Vec<u8>], kind: &Read, out: &mut Vec<String>) {
    let p: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
    let view: &dyn View = tx;
    let answer = match kind {
        Read::Node => format!("{:?}", view.node(&p).map(|h| h.map(Head::into_owned))),
        Read::Subtree => format!(
            "{:?}",
            view.subtree(&p, NO_LIMIT)
                .map(|n| n.map(|n| n.into_owned()))
        ),
        Read::Children(start, direction, max) => {
            let mut page = Vec::new();
            let more = view.children_page(&p, start.bound(), *direction, *max, &mut page);
            let page: Vec<_> = page
                .into_iter()
                .map(|c| (c.segment.into_owned(), c.head.into_owned()))
                .collect();
            format!("{more:?} {page:?}")
        }
        Read::Subtrees(start, direction, max) => {
            let mut page = Vec::new();
            let more = view.subtrees_page(&p, start.bound(), *direction, *max, NO_LIMIT, &mut page);
            let page: Vec<_> = page.into_iter().map(|n| n.into_owned()).collect();
            format!("{more:?} {page:?}")
        }
        Read::Walk(max, pages) => {
            let mut after: Option<Vec<Vec<u8>>> = None;
            let mut walked = Vec::new();
            for _ in 0..*pages {
                let mut page = Vec::new();
                let resume = view.walk_page(&p, after.as_deref(), *max, &mut page);
                let page: Vec<_> = page
                    .into_iter()
                    .map(|s| (s.depth, s.segment.into_owned(), s.head.into_owned()))
                    .collect();
                walked.push(format!("{resume:?} {page:?}"));
                match resume {
                    Ok(Some(resume)) => after = Some(resume),
                    _ => break,
                }
            }
            walked.join("; ")
        }
        Read::Count => format!("{:?}", view.count_children(&p)),
        Read::Changed => format!("{:?}", view.changed_since(&p, tx.version())),
    };
    out.push(format!("{kind:?} {path:?}: {answer}"));
}

/// Run `steps` on `tx`, each answer as text into `out`; `pages`, the page
/// store beneath a store backing's draft, for the faults.
fn run(tx: &mut Transaction<'_>, steps: &[Step], out: &mut Vec<String>, pages: Option<&MemStore>) {
    for step in steps {
        match step {
            Step::Put(at, node) => out.push(format!(
                "put {at:?}: {:?}",
                tx.put(at.clone(), node.clone())
            )),
            Step::Replace(at, node) => out.push(format!(
                "replace {at:?}: {:?}",
                tx.replace(at.clone(), node.clone())
            )),
            Step::Upkeep(at, node) => out.push(format!(
                "upkeep {at:?}: {:?}",
                tx.upkeep(|tx| tx.replace(at.clone(), node.clone()))
            )),
            Step::Counted(at, node) => out.push(format!(
                "counted {at:?}: {:?}",
                tx.replace_counted(at.clone(), node.clone())
            )),
            Step::Remove(at) => out.push(format!("remove {at:?}: {:?}", tx.remove(at.clone()))),
            Step::Prune(at, from) => {
                for segment in *from..4 {
                    let mut child = at.clone();
                    child.push(vec![segment]);
                    out.push(format!("remove {child:?}: {:?}", tx.remove(child.clone())));
                }
            }
            Step::Read(at, kind) => reads(tx, at, kind, out),
            Step::Fault(n, for_good) => {
                if let Some(pages) = pages {
                    if *for_good {
                        let numbers = pages.numbers();
                        pages.fail_reads(numbers[*n as usize % numbers.len()], u32::MAX);
                    } else {
                        pages.fail_call(Some(*n));
                    }
                }
                out.push(format!("fault {n} {for_good}"));
            }
            Step::Mark(id, agrees) => tx.mark_index(id.clone(), *agrees),
            Step::Counts(id, counts) => tx.keep_counts(id.clone(), *counts),
            Step::Savepoint(inner, keep) => {
                let done: Result<(), ()> = tx.savepoint(|tx| {
                    run(tx, inner, out, pages);
                    if *keep {
                        Ok(())
                    } else {
                        Err(())
                    }
                });
                out.push(format!("savepoint: {done:?}"));
            }
            Step::Lend(at, inner) => {
                let lent = tx.lend(at, |tx, lent| {
                    run(tx, inner, out, pages);
                    Ok(lent.map(|lent| {
                        let whole = lent.at(&[]).map(|n| n.into_owned());
                        let child = lent.at(&[&[1]]).map(|n| n.into_owned());
                        (whole, child)
                    }))
                });
                out.push(format!("lent {at:?}: {lent:?}"));
            }
        }
        out.push(format!(
            "past first write {}, refused {}",
            tx.past_first_write(),
            tx.backing.is_refused()
        ));
        let derived = tx.backing.derived();
        out.push(format!(
            "marks {:?}, counts {:?}",
            derived.marks(),
            derived.counts()
        ));
    }
}

/// The whole tree, its root's children (the root's own flags are no
/// content), read once a run is over: a read above a lent path while the
/// loan lasts differs, as the file engine moves the lent node out of its
/// tree (`Transaction::lend`), and a debug build panics on one.
fn whole(tx: &Transaction<'_>, out: &mut Vec<String>) {
    let root = View::subtree(tx, &[], NO_LIMIT).map(|n| n.map(|n| n.into_owned().children));
    out.push(format!("tree: {root:?}"));
}

/// A store backing over `root` in a page store in memory, read as the
/// file engine's store `file` is (its version, derived state and bases).
fn store_backing(root: &OwnedNode, file: &Store, plant: Option<Plant>) -> StoreBacking {
    store_backing_over(root, file, plant).0
}

/// [`store_backing`], with the page store beneath its draft.
fn store_backing_over(
    root: &OwnedNode,
    file: &Store,
    plant: Option<Plant>,
) -> (StoreBacking, Arc<MemStore>) {
    let pages = Arc::new(MemStore::new(Numbering::Sequential));
    let name = TreeName::new(b"t".to_vec()).unwrap();
    // Small units, so that the tree spans several entries' pages.
    let (made, entry) = put_tree(&*pages, &name, root, 7).unwrap();
    let state = State {
        derived: file.derived().clone(),
        bases: file.bases().clone(),
        generation: 0,
        accounts_at: 0,
    };
    let mut backing = StoreBacking::over(
        Arc::new(Beneath::new(pages.clone())),
        made,
        entry,
        file.version(),
        state,
        false,
    )
    .unwrap();
    backing.plant(plant);
    (backing, pages)
}

/// An answer of the store backing that says a read beneath its draft
/// failed: a read's, a write's, a loan's, or the transaction's refusal.
fn failed(answer: &str) -> bool {
    answer.contains("Unreadable")
        || answer.contains("a read the write needed failed")
        || answer.contains("refused true")
}

/// Seed `seed`'s run on both backings: the first answer that differs.
/// After a read beneath the store backing's draft was made to fail, the
/// first answer that differs may say that a read failed, and nothing after
/// it is compared: the operation fails there, and its change is taken back.
/// Once the store backing refused the change for a failed read (or a write
/// said its read failed), it stays refused to the end of the run, through
/// savepoints kept and taken back.
fn compare(seed: u64, plant: Option<Plant>) -> Result<(), String> {
    let mut rng = Rng(seed);
    let start = tree(&mut rng);
    let count = 16 + rng.below(48);
    let steps = steps(&mut rng, count, 0, None);
    let mut file = store_of(start.clone());
    let (backing, pages) = store_backing_over(&start, &file, plant);
    let (mut theirs, mut ours) = (Vec::new(), Vec::new());
    {
        let mut tx = Transaction::new(&mut file);
        run(&mut tx, &steps, &mut theirs, None);
        whole(&tx, &mut theirs);
    }
    let mut tx = Transaction::over(Backing::store(backing));
    run(&mut tx, &steps, &mut ours, Some(&pages));
    whole(&tx, &mut ours);
    let failed_read =
        |a: &String| a.ends_with("refused true") || a.contains("a read the write needed failed");
    if let Some(first) = ours.iter().position(failed_read) {
        if let Some(after) = ours[first..]
            .iter()
            .position(|a| a.ends_with("refused false"))
        {
            return Err(format!(
                "seed {seed}, answer {}: refused for a failed read at answer {first}, then not: {}",
                first + after,
                ours[first + after]
            ));
        }
    }
    match theirs.iter().zip(&ours).position(|(a, b)| a != b) {
        Some(at) if failed(&ours[at]) && ours[..at].iter().any(|a| a.starts_with("fault ")) => {
            Ok(())
        }
        Some(at) => Err(format!(
            "seed {seed}, answer {at}:\n file:  {}\n store: {}",
            theirs[at], ours[at]
        )),
        None if theirs.len() != ours.len() => Err(format!("seed {seed}: answers differ in number")),
        None => Ok(()),
    }
}

/// Every write, read, savepoint and loan of a seeded run answers on the
/// store backing as on the file backing, leaves the same verified-index
/// marks and kept counts after each step (writes in the tables at each kind
/// of path the marks' rule tells apart), and leaves the same tree. Each
/// read is a step of its own, made against whatever waits then, so that the
/// reads the store backing answers without applying the waiting writes
/// meet them. A read of the page store beneath the store backing's draft
/// that fails, once or for good, is answered as a read that failed and
/// never as anything else. `OM_MODEL_SEEDS` runs that many seeds instead.
#[test]
fn the_store_backing_answers_as_the_file_backing() {
    let seeds = std::env::var("OM_MODEL_SEEDS").map_or(1_000, |n| n.parse().unwrap());
    for seed in 0..seeds {
        if let Err(difference) = compare(seed, None) {
            panic!("{difference}");
        }
    }
}

/// A defect planted for each thing the store backing must get right is
/// found by the comparison: a read that does not apply the waiting writes
/// it reaches, a savepoint taken back that leaves the draft as it is, a
/// write that keeps the verified-index marks or the kept counts it should
/// forget. A
/// write that puts a subtree whole answers the same (only its cost
/// differs): the next test finds that one.
#[test]
fn the_comparison_finds_each_planted_defect() {
    for plant in [
        Plant::ReadsBeforeApplying,
        Plant::KeepsTakenBack,
        Plant::MarksKept,
        Plant::CountsKept,
    ] {
        assert!(
            (0..1_000).any(|seed| compare(seed, Some(plant)).is_err()),
            "{plant:?} went unseen"
        );
    }
    assert!((0..1_000).all(|seed| compare(seed, Some(Plant::PutsWhole)).is_ok()));
}

fn leaf(value: &[u8]) -> OwnedNode {
    OwnedNode::leaf(Vec::new(), value.to_vec())
}

fn named(segment: u8, mut node: OwnedNode) -> OwnedNode {
    node.segment = vec![segment];
    node
}

fn at(segments: &[u8]) -> Vec<Vec<u8>> {
    segments.iter().map(|s| vec![*s]).collect()
}

fn batches(tx: &Transaction<'_>) -> u64 {
    match &tx.backing {
        Backing::Store(store) => store.stats().batches,
        Backing::File(_) => unreachable!(),
    }
}

/// The waiting writes are applied when a read reaches one (at, above or
/// beneath its path), and not before: a read elsewhere reads the draft as
/// it is, and puts beneath one node (a commit's records) wait together,
/// their ancestors known to be lists without a read, and that node's own
/// read without them. The read that must see a waiting write does.
#[test]
fn a_read_that_reaches_a_waiting_write_applies_it_and_no_other_does() {
    let mut start = OwnedNode::list(Vec::new(), Vec::new());
    start.put(&[&[1], &[1]], leaf(b"a"));
    start.put(&[&[2], &[1]], leaf(b"b"));
    start.put(&[&[3], &[1]], leaf(b"c"));
    let file = store_of(start.clone());
    let mut tx = Transaction::over(Backing::store(store_backing(&start, &file, None)));
    tx.replace(at(&[1, 1]), leaf(b"x")).unwrap();
    assert_eq!(batches(&tx), 0, "a write waits");
    let head = |tx: &Transaction<'_>, p: &[u8]| {
        let p: Vec<&[u8]> = p.iter().map(std::slice::from_ref).collect();
        View::node(tx, &p)
            .unwrap()
            .and_then(|h| h.value.map(|v| v.into_owned()))
    };
    assert_eq!(head(&tx, &[2, 1]).as_deref(), Some(&b"b"[..]));
    assert_eq!(batches(&tx), 0, "a read elsewhere does not apply it");
    // Above the waiting write: its listing gives the new value.
    let view: &dyn View = &tx;
    let children: Vec<_> = view
        .children(&[&[1]], Bound::Unbounded, Direction::Forward)
        .map(|c| c.unwrap().head.value.map(|v| v.into_owned()))
        .collect();
    assert_eq!(
        children,
        [Some(b"x".to_vec())],
        "the read sees the waiting write"
    );
    assert_eq!(batches(&tx), 1, "a read above it applies it");
    // Beneath a waiting write.
    tx.replace(
        at(&[2]),
        named(2, OwnedNode::list(Vec::new(), vec![named(5, leaf(b"y"))])),
    )
    .unwrap();
    assert_eq!(head(&tx, &[2, 5]).as_deref(), Some(&b"y"[..]));
    assert_eq!(batches(&tx), 2, "a read beneath it applies it");
    // Records written beneath one node, upkeep as a commit writes them.
    for record in 10..20 {
        tx.upkeep(|tx| tx.replace_counted(at(&[3, record]), leaf(b"r")))
            .unwrap();
    }
    assert_eq!(batches(&tx), 2, "puts beneath one node wait together");
    // The table's own node, above them alone, is read without them.
    let three = View::node(&tx, &[&[3][..]]).unwrap().unwrap();
    assert!(three.list && three.value.is_none());
    assert_eq!(
        batches(&tx),
        2,
        "a node above waiting writes alone applies none"
    );
    assert_eq!(head(&tx, &[3, 15]).as_deref(), Some(&b"r"[..]));
    assert_eq!(batches(&tx), 3);
    // A record a commit writes as it is, while another waits: a change,
    // with no edit to wait, so a read of it applies nothing.
    tx.upkeep(|tx| tx.replace_counted(at(&[3, 30]), leaf(b"new")))
        .unwrap();
    tx.upkeep(|tx| tx.replace_counted(at(&[3, 15]), leaf(b"r")))
        .unwrap();
    assert_eq!(head(&tx, &[3, 15]).as_deref(), Some(&b"r"[..]));
    let Backing::Store(store) = &tx.backing else {
        unreachable!()
    };
    assert_eq!(
        (store.stats().batches, store.stats().forced_by_reads),
        (3, 3),
        "a write with no edit holds no read up"
    );
}

/// A write puts only the nodes that differ and deletes those that go; a
/// write that leaves the tree as it was is no edit, and no change.
#[test]
fn a_write_puts_only_what_differs() {
    let old = OwnedNode::list(
        Vec::new(),
        vec![
            named(1, leaf(b"same")),
            named(2, leaf(b"old")),
            named(
                3,
                OwnedNode::list(Vec::new(), vec![named(1, leaf(b"deep"))]),
            ),
            named(4, leaf(b"gone")),
        ],
    );
    let mut new = old.clone();
    new.children[1] = named(2, leaf(b"new"));
    new.children.remove(3);
    new.children.push(named(5, leaf(b"added")));
    let edits = diff(&at(&[7]), Some(&old), &new);
    assert_eq!(
        edits,
        [
            Edit::Put {
                path: at(&[7, 2]),
                node: Node::Value(b"new".to_vec())
            },
            Edit::Delete { path: at(&[7, 4]) },
            Edit::Put {
                path: at(&[7, 5]),
                node: Node::Value(b"added".to_vec())
            },
        ]
    );
    assert!(diff(&at(&[7]), Some(&old), &old).is_empty());
    // A node whose own value changed is put again with all under it: the
    // put replaces what is beneath.
    let mut list_valued = old.clone();
    list_valued.value = Some(b"v".to_vec());
    let edits = diff(&at(&[7]), Some(&old), &list_valued);
    assert_eq!(edits.len(), 1 + 5, "the node and each node under it");
    // Through a transaction: the same subtree written again is no change.
    let mut start = OwnedNode::list(Vec::new(), Vec::new());
    start.put(&[&[7]], old.clone());
    let file = store_of(start.clone());
    let mut tx = Transaction::over(Backing::store(store_backing(&start, &file, None)));
    tx.replace(at(&[7]), old.clone()).unwrap();
    assert!(!tx.past_first_write(), "the same subtree is no change");
    tx.replace(at(&[7]), new).unwrap();
    assert!(tx.past_first_write());
    let Backing::Store(store) = &mut tx.backing else {
        unreachable!()
    };
    let unbounded = om_store::draft::Bounds {
        edits: usize::MAX,
        bytes: usize::MAX,
        pages: None,
    };
    assert_eq!(
        store.net(&unbounded).unwrap().edits.len(),
        3,
        "the net change is the three"
    );
}

/// A full page of a node's children read while deletes of every child after
/// it wait: the store backing must answer, as the file backing does, that
/// no more follow, though the draft beneath still holds the children the
/// deletes take out.
#[test]
fn a_full_page_with_deletes_waiting_after_it_says_no_more_follow() {
    let mut start = OwnedNode::list(Vec::new(), Vec::new());
    for child in [&[2u8][..], &[3], &[5], &[0x80, 0x01], &[0x90], &[0x91]] {
        start.put(&[&[9], child], leaf(b"v"));
    }
    let mut file = store_of(start.clone());
    let backing = store_backing(&start, &file, None);
    let page = |tx: &mut Transaction<'_>| {
        for gone in [0x90, 0x91] {
            tx.remove(vec![vec![9], vec![gone]]).unwrap();
        }
        let mut page = Vec::new();
        let more = View::children_page(
            &*tx,
            &[&[9]],
            Bound::Unbounded,
            Direction::Forward,
            4,
            &mut page,
        );
        let segments: Vec<Vec<u8>> = page.into_iter().map(|c| c.segment.into_owned()).collect();
        (more, segments)
    };
    let theirs = page(&mut Transaction::new(&mut file));
    let ours = page(&mut Transaction::over(Backing::store(backing)));
    assert_eq!(
        theirs,
        (
            Ok(false),
            at(&[2, 3, 5])
                .into_iter()
                .chain([vec![0x80, 0x01]])
                .collect()
        )
    );
    assert_eq!(ours, theirs);
}

/// A node with children and no list flag, which a file can hold (the file
/// engine's reader keeps a key that slots beneath it made a parent without
/// a push of its own as it found it, from the shapes the store engine's
/// import refuses, #792), answers otherwise on each backing today, and the
/// shadow makes no twin of such a file. Pinned as it is, for the store
/// engine's step that decides what it holds of such a file:
/// - a put beneath it of the node there is a change on the file engine
///   (its parent is not a list, so the put makes it one) and none on the
///   store backing, which holds the parent as a list already;
/// - the delete of its last child leaves the file engine's node neither a
///   list nor a value, and the store's a list.
#[test]
fn a_node_with_children_and_no_list_flag_answers_otherwise_on_each_backing() {
    let mut start = OwnedNode::list(Vec::new(), Vec::new());
    start.children.push(OwnedNode {
        segment: vec![1],
        value: None,
        push: false,
        children: vec![named(1, leaf(b"x"))],
    });
    let backings = || {
        let file = store_of(start.clone());
        let store = store_backing(&start, &file, None);
        (file, store)
    };
    let put = |tx: &mut Transaction<'_>| {
        tx.replace(at(&[1, 1]), leaf(b"x")).unwrap();
        tx.past_first_write()
    };
    let (mut file, store) = backings();
    let file_put = put(&mut Transaction::new(&mut file));
    let store_put = put(&mut Transaction::over(Backing::store(store)));
    assert_eq!((file_put, store_put), (true, false), "past the first write");
    let removed = |tx: &mut Transaction<'_>| {
        tx.remove(at(&[1, 1])).unwrap();
        View::node(&*tx, &[&[1][..]]).unwrap().map(Head::into_owned)
    };
    let (mut file, store) = backings();
    let file_head = removed(&mut Transaction::new(&mut file));
    let store_head = removed(&mut Transaction::over(Backing::store(store)));
    let head = |list| Some(Head { list, value: None });
    assert_eq!((file_head, store_head), (head(false), head(true)));
}

/// A read beneath the store backing's draft that fails as a loan begins
/// fails the loan. Whichever of the loan's reads fails, once, with the lent
/// node there or not, the loan answers as on the file backing or with the
/// read's error: never with a node the tree does not hold, or without one
/// it does. A read that fails before the loan's work would run keeps it
/// from running.
#[test]
fn a_read_that_fails_as_a_loan_begins_fails_the_loan() {
    let mut start = OwnedNode::list(Vec::new(), Vec::new());
    for top in (1..=12).filter(|top| *top != 8) {
        for child in 1..=3 {
            start.put(&[&[top], &[child]], leaf(&[top, child]));
        }
    }
    let file = store_of(start.clone());
    for path in [at(&[9]), at(&[8]), at(&[9, 2]), at(&[9, 7])] {
        // The loan's answer, whether it failed, and how many calls the page
        // store had taken when its work began.
        let loan = |tx: &mut Transaction<'_>, pages: Option<&MemStore>| {
            let mut began = None;
            let answer = tx.lend(&path, |_, lent| {
                began = pages.map(MemStore::calls);
                Ok(lent.map(|lent| {
                    let whole = lent.at(&[]).map(|n| n.into_owned());
                    let child = lent.at(&[&[1]]).map(|n| n.into_owned());
                    (whole, child)
                }))
            });
            (format!("{answer:?}"), answer.is_err(), began)
        };
        let theirs = loan(&mut Transaction::new(&mut store_of(start.clone())), None).0;
        for n in 0.. {
            let (backing, pages) = store_backing_over(&start, &file, None);
            let mut tx = Transaction::over(Backing::store(backing));
            let before = pages.calls();
            pages.fail_call(Some(n));
            let (ours, failed, began) = loan(&mut tx, Some(&pages));
            if pages.calls() - before <= n {
                // Every read the loan makes was made, and none failed.
                assert!(n > 0, "the loan of {path:?} read nothing");
                assert_eq!(ours, theirs, "the loan of {path:?}");
                break;
            }
            assert!(
                ours == theirs || failed,
                "the loan of {path:?}, its read {n} failing: {ours}; the file backing's {theirs}"
            );
            assert!(
                began.is_none_or(|began| began - before <= n),
                "the loan of {path:?} ran its work after its read {n} failed"
            );
        }
    }
}

/// A read beneath the store backing's draft that fails while the derived
/// state and the accounts are read again after a write that reaches them
/// refuses the change: whichever of those reads fails, once, the schema and
/// the accounts are never taken from part of the tree.
#[test]
fn a_read_that_fails_while_the_derived_state_is_read_again_refuses_the_change() {
    // The schema catalogs `[3]` and layouts `[4]`, and the accounts and
    // privilege sets of the security catalog `[23]`, each over pages of
    // their own (none of them decodes): large values, so that they span
    // pages the write's batch does not read.
    let mut start = OwnedNode::list(Vec::new(), Vec::new());
    for top in [&[3][..], &[4], &[23, 1, 5], &[23, 2, 5]] {
        for child in 1..=8 {
            for grandchild in 1..=3 {
                let mut path: Vec<Vec<u8>> = top.iter().map(|s| vec![*s]).collect();
                path.extend([vec![child], vec![grandchild]]);
                let path: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
                start.put(&path, leaf(&[child; 400]));
            }
        }
    }
    let file = store_of(start.clone());
    for n in 0.. {
        let (backing, pages) = store_backing_over(&start, &file, None);
        let mut tx = Transaction::over(Backing::store(backing));
        // A write in the schema catalogs: the derived state is read again.
        tx.replace(at(&[3, 1, 1]), leaf(b"x")).unwrap();
        let before = pages.calls();
        pages.fail_call(Some(n));
        tx.derived();
        if pages.calls() - before <= n {
            assert!(n > 0, "the derived state was not read again");
            assert!(!tx.backing.is_refused());
            break;
        }
        assert!(tx.backing.is_refused(), "read {n} failing");
    }
}

/// While a loan lasts, a listing, a count, a walk or a subtree at a proper
/// ancestor of the lent path, which would answer otherwise on each backing
/// (the file engine's tree lacks the lent node), and a replacement or a
/// removal of one, which would take the lent node with it on the store
/// backing alone, panic in a debug build on either; the head of an ancestor
/// answers the same on both.
#[test]
fn a_read_above_a_lent_path_panics_and_its_head_answers_alike() {
    let mut start = OwnedNode::list(Vec::new(), Vec::new());
    start.put(&[&[1], &[2], &[3]], leaf(b"x"));
    start.put(&[&[1], &[4]], leaf(b"y"));
    let file = store_of(start.clone());
    let lent = at(&[1, 2]);
    // A transaction over the store backing, or over the file backing of
    // a store of the tree put in `file_store`.
    fn over<'s>(
        store: bool,
        start: &OwnedNode,
        file: &Store,
        file_store: &'s mut Option<Store>,
    ) -> Transaction<'s> {
        match store {
            true => Transaction::over(Backing::store(store_backing(start, file, None))),
            false => Transaction::new(file_store.insert(store_of(start.clone()))),
        }
    }
    let pages = |start| [Read::Children(start, Direction::Forward, 6)];
    // The guard is a debug build's assertion: a release build of the tests
    // has none to trip.
    let aboves = if cfg!(debug_assertions) {
        vec![Vec::new(), at(&[1])]
    } else {
        Vec::new()
    };
    for above in aboves {
        for read in [
            Read::Subtree,
            Read::Subtrees(Start::Unbounded, Direction::Backward, 6),
            Read::Walk(4, 2),
            Read::Count,
        ]
        .into_iter()
        .chain(pages(Start::Unbounded))
        .chain(pages(Start::Excluded(vec![2])))
        {
            for store in [false, true] {
                let mut file_store = None;
                let mut tx = over(store, &start, &file, &mut file_store);
                let read_above = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    tx.lend(&lent, |tx, _| {
                        reads(tx, &above, &read, &mut Vec::new());
                        Ok(())
                    })
                }));
                let said = read_above.err().and_then(|panic| {
                    panic
                        .downcast_ref::<String>()
                        .map(|said| said.starts_with("a write or a whole read above"))
                });
                assert_eq!(said, Some(true), "{read:?} at {above:?}, store {store}");
            }
        }
        for (replaces, store) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut file_store = None;
            let mut tx = over(store, &start, &file, &mut file_store);
            let written_above = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tx.lend(&lent, |tx, _| {
                    let _ = match replaces {
                        true => tx.replace(above.clone(), leaf(b"z")),
                        false => tx.remove(above.clone()),
                    };
                    Ok(())
                })
            }));
            let said = written_above.err().and_then(|panic| {
                panic
                    .downcast_ref::<String>()
                    .map(|said| said.starts_with("a write or a whole read above"))
            });
            assert_eq!(
                said,
                Some(true),
                "replaces {replaces} at {above:?}, store {store}"
            );
        }
    }
    let heads: Vec<_> = [false, true]
        .map(|store| {
            let mut file_store = None;
            let mut tx = over(store, &start, &file, &mut file_store);
            tx.lend(&lent, |tx, _| {
                Ok(View::node(&*tx, &[&[1][..]])?.map(Head::into_owned))
            })
        })
        .into();
    assert_eq!(heads[0], heads[1]);
    assert_eq!(
        heads[0],
        Ok(Some(Head {
            list: true,
            value: None
        }))
    );
}

/// A read beneath the store backing's draft that fails while a savepoint
/// lasts is the change's, not the savepoint's. Whichever read fails, once,
/// the change is refused once the savepoint is taken back or unwound, and
/// stays refused after a later write: a read of the savepoint's two writes
/// (the first write's own read, the batch the second write's read applies,
/// the second write's own read), or one of the batch of a write before the
/// savepoint that the savepoint's beginning applies, which leaves the draft
/// broken.
#[test]
fn a_read_that_fails_in_a_savepoint_taken_back_still_refuses_the_change() {
    let mut start = OwnedNode::list(Vec::new(), Vec::new());
    for top in 1..=6 {
        for child in 1..=8 {
            start.put(&[&[top], &[child]], leaf(&[child; 400]));
        }
    }
    let file = store_of(start.clone());
    // A write that waits, then one above it, whose read applies it.
    let writes = |tx: &mut Transaction<'_>| -> Result<(), String> {
        tx.replace(at(&[5, 3]), leaf(b"x"))?;
        let mut five = named(5, OwnedNode::list(Vec::new(), Vec::new()));
        five.put(&[&[1]], leaf(b"y"));
        Ok(tx.replace(at(&[5]), five)?)
    };
    for case in ["taken back", "unwound", "begun over a batch"] {
        for n in 0.. {
            let (backing, pages) = store_backing_over(&start, &file, None);
            let mut tx = Transaction::over(Backing::store(backing));
            if case == "begun over a batch" {
                tx.replace(at(&[5, 3]), leaf(b"x")).unwrap();
            }
            let before = pages.calls();
            pages.fail_call(Some(n));
            let ended: Result<(), String> = match case {
                "taken back" => tx.savepoint(|tx| {
                    writes(tx)?;
                    Err("taken back".to_owned())
                }),
                "unwound" => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    tx.savepoint(|tx| -> Result<(), String> {
                        let _ = writes(tx);
                        panic!("the savepoint's work unwinds");
                    })
                }))
                .unwrap_or(Err("unwound".to_owned())),
                _ => tx.savepoint(|_| Err("taken back".to_owned())),
            };
            assert!(ended.is_err());
            if pages.calls() - before <= n {
                // Every read made, and none failed.
                assert!(n > 0, "{case}: nothing read");
                assert!(!tx.backing.is_refused());
                break;
            }
            assert!(
                tx.backing.is_refused() && tx.past_first_write(),
                "{case}, read {n} failing: the change is not refused"
            );
            let _ = tx.replace(at(&[2, 1]), leaf(b"z"));
            assert!(
                tx.backing.is_refused(),
                "{case}, read {n} failing: a later write"
            );
        }
    }
}

/// A key the file writer may refuse now and then: empty, or long.
fn hostile_segment(rng: &mut Rng) -> Vec<u8> {
    match rng.below(60) {
        0 => Vec::new(),
        1..=2 => vec![b'k'; 200 + rng.below(30) as usize],
        3..=6 => vec![b'm'; 150 + rng.below(70) as usize],
        _ => segment(rng),
    }
}

/// The sizes around a value's pieces: the most the writer writes inline
/// and one more, the most the store holds whole and one more, and one long.
pub(crate) const BOUNDARIES: [usize; 5] = [1_000, 1_001, 65_535, 65_536, 131_073];

/// A value: mostly short, now and then over 1,000 bytes, rarely over
/// 65,535 (which the store holds in pieces), at a boundary of either, or
/// empty.
fn hostile_value(rng: &mut Rng) -> Vec<u8> {
    match rng.below(80) {
        0 => vec![b'w'; 65_530 + rng.below(4_700) as usize],
        1..=4 => vec![b'v'; 1_001 + rng.below(3_000) as usize],
        5..=8 => Vec::new(),
        9..=10 => vec![b'b'; BOUNDARIES[rng.below(5) as usize]],
        _ => value(rng),
    }
}

/// A node the file writer may refuse: hostile keys and values, now and
/// then a list holding a value (empty or not), or a list whose children
/// are out of key order or repeat a key.
fn hostile_node(rng: &mut Rng, depth: u64) -> OwnedNode {
    if depth == 0 || rng.percent(45) {
        return OwnedNode::leaf(Vec::new(), hostile_value(rng));
    }
    let mut node = OwnedNode::list(Vec::new(), Vec::new());
    if rng.percent(10) {
        node.value = Some(if rng.percent(50) {
            Vec::new()
        } else {
            value(rng)
        });
    }
    for _ in 0..rng.below(4) {
        let mut child = hostile_node(rng, depth - 1);
        child.segment = hostile_segment(rng);
        node.put(&[&child.segment.clone()], child);
    }
    if node.children.len() > 1 && rng.percent(10) {
        node.children.reverse();
    } else if !node.children.is_empty() && rng.percent(5) {
        let twin = node.children[0].clone();
        node.children.push(twin);
    }
    node
}

/// A path: mostly short, now and then 15 to 18 deep, or of five or six
/// keys of up to 219 bytes (past what an export's index entry may cost),
/// rarely past the store's 64 segments.
fn hostile_path(rng: &mut Rng) -> Vec<Vec<u8>> {
    if rng.percent(3) {
        return (0..5 + rng.below(2))
            .map(|i| vec![b'a' + i as u8; 190 + rng.below(30) as usize])
            .collect();
    }
    let depth = match rng.below(100) {
        0 => 65 + rng.below(4),
        1..=4 => 15 + rng.below(4),
        _ => 1 + rng.below(4),
    };
    (0..depth).map(|_| hostile_segment(rng)).collect()
}

/// One step of a run of writes the file writer may refuse.
#[derive(Clone, Debug)]
enum Hostile {
    Replace(Vec<Vec<u8>>, OwnedNode),
    Upkeep(Vec<Vec<u8>>, OwnedNode),
    Put(Vec<Vec<u8>>, OwnedNode),
    Remove(Vec<Vec<u8>>),
    Refuse(String),
    Head(Vec<Vec<u8>>),
    Savepoint(Vec<Hostile>, bool),
}

/// `node` with every list's children in key order, each key once.
fn in_order(node: &OwnedNode) -> OwnedNode {
    let mut node = node.clone();
    node.children.sort_by(|a, b| a.segment.cmp(&b.segment));
    node.children.dedup_by(|a, b| a.segment == b.segment);
    node.children = node.children.iter().map(in_order).collect();
    node
}

/// A path beneath `node`, written at `at`, through its children: most
/// often through those the store holds otherwise than the file engine (a
/// key the list repeats, a list out of key order, a value the store holds
/// in pieces), ending at one of them or at a key beneath it.
fn beneath(rng: &mut Rng, at: &[Vec<u8>], node: &OwnedNode) -> Vec<Vec<u8>> {
    let mut path = at.to_vec();
    let mut node = node;
    while !node.children.is_empty() {
        let children = &node.children;
        let odd: Vec<&OwnedNode> = children
            .iter()
            .filter(|child| {
                children
                    .iter()
                    .filter(|other| other.segment == child.segment)
                    .count()
                    > 1
                    || super::unordered(child)
                    || child
                        .value
                        .as_ref()
                        .is_some_and(|value| value.len() > om_store::page::MAX_VALUE)
            })
            .collect();
        let child = match odd.is_empty() || rng.percent(30) {
            true => &children[rng.below(children.len() as u64) as usize],
            false => odd[rng.below(odd.len() as u64) as usize],
        };
        path.push(child.segment.clone());
        if rng.percent(50) {
            return path;
        }
        node = child;
    }
    path.push(hostile_segment(rng));
    path
}

/// A list holding a value in pieces (its header `00` and pieces `01`, ...)
/// whose first piece is itself over 65,535 bytes, which the store holds in
/// pieces of its own (review of #1838, round 3); then a checked put beside
/// the pieces, a write in the upkeep or a removal of the long piece.
fn pieced(rng: &mut Rng, at: Vec<Vec<u8>>) -> Hostile {
    let total = BOUNDARIES[3 + rng.below(2) as usize];
    let first = BOUNDARIES[3];
    let mut pieces = vec![
        OwnedNode::leaf(vec![0], (total as u32).to_be_bytes().to_vec()),
        OwnedNode::leaf(om_hbam::serial::encode(1), vec![b'r'; first]),
    ];
    if total > first {
        pieces.push(OwnedNode::leaf(
            om_hbam::serial::encode(2),
            vec![b's'; total - first],
        ));
    }
    let next = om_hbam::serial::encode(pieces.len() as u64);
    let mut beside = at.clone();
    beside.push(next);
    let mut piece = at.clone();
    piece.push(om_hbam::serial::encode(1));
    let then = match rng.below(3) {
        0 => Hostile::Put(beside, hostile_node(rng, 0)),
        1 => Hostile::Upkeep(beside, hostile_node(rng, 0)),
        _ => Hostile::Remove(piece.clone()),
    };
    let mut steps = vec![
        Hostile::Replace(at, OwnedNode::list(Vec::new(), pieces)),
        then,
    ];
    if rng.percent(50) {
        steps.push(Hostile::Remove(piece));
    }
    Hostile::Savepoint(steps, rng.percent(70))
}

/// A list that repeats a key, the node given first under it holding a
/// value over 65,535 bytes, itself or in a child, and the node given after
/// it another: the store holds the later node alone, and no pieces of the
/// value (review of #1838, round 4). Then writes beneath the list, most
/// often at what the store holds otherwise, and now and then the repeated
/// key removed twice, after which both engines hold the list in key order
/// and the change is stored or refused alike.
fn replaced_under_a_repeated_key(rng: &mut Rng) -> Vec<Hostile> {
    let at = match rng.percent(80) {
        true => vec![segment(rng)],
        false => hostile_path(rng),
    };
    let key = segment(rng);
    let long = OwnedNode::leaf(
        Vec::new(),
        vec![b'l'; BOUNDARIES[3 + rng.below(2) as usize]],
    );
    let mut first = match rng.percent(50) {
        true => long,
        false => OwnedNode::list(
            Vec::new(),
            vec![OwnedNode {
                segment: segment(rng),
                ..long
            }],
        ),
    };
    first.segment = key.clone();
    let mut second = hostile_node(rng, 1);
    second.segment = key.clone();
    let mut children = vec![first, second];
    if rng.percent(50) {
        let mut other = hostile_node(rng, 1);
        other.segment = segment(rng);
        children.insert(rng.below(3) as usize, other);
    }
    let list = OwnedNode::list(Vec::new(), children);
    let mut steps = vec![match rng.percent(50) {
        true => Hostile::Replace(at.clone(), list.clone()),
        false => Hostile::Upkeep(at.clone(), list.clone()),
    }];
    for _ in 0..1 + rng.below(4) {
        let beneath = match rng.percent(30) {
            true => {
                let mut beside = at.clone();
                beside.push(segment(rng));
                beside
            }
            false => beneath(rng, &at, &list),
        };
        steps.push(match rng.below(6) {
            0 => Hostile::Remove(beneath),
            1 => Hostile::Upkeep(beneath, hostile_node(rng, 1)),
            2 => Hostile::Head(beneath),
            _ => Hostile::Put(beneath, hostile_node(rng, 1)),
        });
    }
    if rng.percent(60) {
        let mut repeated = at;
        repeated.push(key);
        steps.push(Hostile::Remove(repeated.clone()));
        steps.push(Hostile::Remove(repeated));
    }
    match rng.below(4) {
        0 => vec![Hostile::Savepoint(steps, rng.percent(50))],
        _ => steps,
    }
}

fn hostile_steps(rng: &mut Rng, count: u64, depth: u64) -> Vec<Hostile> {
    steps_after(rng, count, depth, None)
}

/// [`hostile_steps`] after `given`, a list given out of order before them
/// (its path, and the list as given): a savepoint's steps write beneath
/// the list given before it, which a take-back puts back by the file
/// engine's search.
fn steps_after(
    rng: &mut Rng,
    count: u64,
    depth: u64,
    mut given: Option<(Vec<Vec<u8>>, OwnedNode)>,
) -> Vec<Hostile> {
    let mut out = Vec::new();
    let mut last: Option<Vec<Vec<u8>>> = None;
    let mut last_node: Option<OwnedNode> = None;
    for _ in 0..count {
        let at = hostile_path(rng);
        // After a list given out of order, writes beneath it, which the
        // file engine makes in the list as given and the store in the list
        // it holds in key order; among them a value the store holds in
        // pieces, then a write beneath that value; now and then a value in
        // pieces above the list, in its place. `given` is the list as the
        // file engine holds it, as far as these writes change it.
        if let Some((written, node)) = given.as_mut().filter(|_| rng.percent(40)) {
            if written.len() > 1 && rng.percent(5) {
                let long = BOUNDARIES[3 + rng.below(2) as usize];
                let above = written[..written.len() - 1].to_vec();
                out.push(Hostile::Upkeep(
                    above,
                    OwnedNode::leaf(Vec::new(), vec![b'q'; long]),
                ));
                given = None;
                continue;
            }
            let beneath = beneath(rng, written, node);
            let step = match rng.below(20) {
                0..=5 => Hostile::Remove(beneath),
                6..=11 => Hostile::Upkeep(beneath, hostile_node(rng, 1)),
                12..=14 => {
                    let long = BOUNDARIES[3 + rng.below(2) as usize];
                    Hostile::Upkeep(beneath, OwnedNode::leaf(Vec::new(), vec![b'p'; long]))
                }
                15..=16 => Hostile::Replace(beneath, hostile_node(rng, 1)),
                _ => Hostile::Put(beneath, hostile_node(rng, 1)),
            };
            let rest = |at: &[Vec<u8>]| at[written.len()..].to_vec();
            match &step {
                Hostile::Remove(at) => {
                    let rest = rest(at);
                    node.remove(&rest.iter().map(Vec::as_slice).collect::<Vec<_>>());
                }
                Hostile::Upkeep(at, put) | Hostile::Replace(at, put) => {
                    let rest = rest(at);
                    node.put(
                        &rest.iter().map(Vec::as_slice).collect::<Vec<_>>(),
                        put.clone(),
                    );
                }
                _ => {}
            }
            if !super::unordered(node) {
                given = None;
            }
            out.push(step);
            continue;
        }
        let step = match rng.below(20) {
            _ if rng.percent(1) => pieced(rng, at),
            // A value over 1,000 or over 65,535 bytes at the deepest level,
            // which the writer cannot write in pieces.
            _ if rng.percent(2) => {
                let deepest = (0..16).map(|_| segment(rng)).collect();
                let long = 1_001 + rng.below(2) as usize * 65_000;
                Hostile::Upkeep(deepest, OwnedNode::leaf(Vec::new(), vec![b'd'; long]))
            }
            0..=4 => Hostile::Replace(at, hostile_node(rng, 2)),
            5..=9 => Hostile::Upkeep(at, hostile_node(rng, 2)),
            10..=11 => Hostile::Put(at, hostile_node(rng, 1)),
            12..=13 => Hostile::Remove(at),
            14 if rng.percent(30) => Hostile::Refuse(format!("refusal {}", rng.below(9))),
            15..=17 => Hostile::Head(match &last {
                Some(written) if rng.percent(70) => {
                    written[..1 + rng.below(written.len() as u64) as usize].to_vec()
                }
                _ => at,
            }),
            18 if depth < 2 => {
                let count = 1 + rng.below(5);
                let steps = steps_after(rng, count, depth + 1, given.clone());
                Hostile::Savepoint(steps, rng.percent(50))
            }
            // The path just written, again: its node in key order (what the
            // store holds of a list given out of order), or removed (a node
            // the store could not hold among them).
            19 if last.is_some() && rng.percent(60) => {
                let at = last.clone().unwrap_or_default();
                match &last_node {
                    Some(node) if rng.percent(50) => Hostile::Replace(at, in_order(node)),
                    _ => Hostile::Remove(at),
                }
            }
            _ => Hostile::Upkeep(at, hostile_node(rng, 1)),
        };
        if let Hostile::Replace(at, node) | Hostile::Upkeep(at, node) | Hostile::Put(at, node) =
            &step
        {
            last = Some(at.clone());
            last_node = Some(node.clone());
            if super::unordered(node) {
                given = Some((at.clone(), node.clone()));
            }
        }
        out.push(step);
    }
    out
}

/// Said after the answer of the step that made, on the file engine, a list
/// holding a value over 65,535 bytes ([`run_hostile`]).
const HOLDING_A_LONG_VALUE: &str = " (then a list holding a long value)";

/// Whether `node` or a node beneath it is a list holding a value over
/// 65,535 bytes.
fn holds_a_long_value(node: &OwnedNode) -> bool {
    (node.push
        && node
            .value
            .as_ref()
            .is_some_and(|value| value.len() > 65_535))
        || node.children.iter().any(holds_a_long_value)
}

/// Run `steps`, each answer onto `out`. With `watch` (the file engine's
/// run), the answer of the write in the upkeep that first makes a list
/// holding a value over 65,535 bytes (beneath a value the store holds in
/// pieces, which the store does not make) ends with
/// [`HOLDING_A_LONG_VALUE`]: from there the file engine's tree holds nodes
/// the store does not, until the change is refused on both.
fn run_hostile(
    tx: &mut Transaction<'_>,
    steps: &[Hostile],
    out: &mut Vec<String>,
    mut watch: Option<&mut bool>,
) {
    for step in steps {
        match step {
            Hostile::Replace(at, node) => out.push(format!(
                "replace {:?}",
                tx.replace(at.clone(), node.clone())
                    .map_err(|e| e.to_string())
            )),
            Hostile::Upkeep(at, node) => {
                let mut answer = format!(
                    "upkeep {:?}",
                    tx.upkeep(|tx| tx.replace(at.clone(), node.clone()))
                        .map_err(|e| e.to_string())
                );
                if let Some(seen) = watch.as_deref_mut().filter(|seen| !**seen) {
                    let root = View::subtree(&*tx, &[], NO_LIMIT).ok().flatten();
                    if root.is_some_and(|root| holds_a_long_value(&root)) {
                        *seen = true;
                        answer.push_str(HOLDING_A_LONG_VALUE);
                    }
                }
                out.push(answer);
            }
            Hostile::Put(at, node) => out.push(format!(
                "put {:?}",
                tx.put(at.clone(), node.clone()).map_err(|e| e.to_string())
            )),
            Hostile::Remove(at) => out.push(format!(
                "remove {:?}",
                tx.remove(at.clone()).map_err(|e| e.to_string())
            )),
            Hostile::Refuse(reason) => tx.refuse(reason.clone()),
            Hostile::Head(at) => {
                // A value the store holds in pieces is read as the file
                // engine's tree holds it, whole (review of #1838, round 3);
                // a long value by its length and digest.
                let p: Vec<&[u8]> = at.iter().map(Vec::as_slice).collect();
                let head = View::node(&*tx, &p).map(|head| {
                    head.map(|head| {
                        let value = head.value.map(|value| match value.len() > 64 {
                            true => format!(
                                "{} bytes, {:02x?}",
                                value.len(),
                                &ring::digest::digest(&ring::digest::SHA256, &value).as_ref()[..8]
                            ),
                            false => format!("{value:?}"),
                        });
                        (head.list, value)
                    })
                });
                out.push(format!("head {head:?}"));
            }
            Hostile::Savepoint(inner, keep) => {
                let done: Result<(), ()> = tx.savepoint(|tx| {
                    run_hostile(tx, inner, out, watch.as_deref_mut());
                    if *keep {
                        Ok(())
                    } else {
                        Err(())
                    }
                });
                out.push(format!("savepoint {done:?}"));
            }
        }
    }
}

/// A page 0 the file writer writes after.
fn page_zero() -> Vec<u8> {
    let mut page = vec![0u8; 4096];
    page[0x0f..0x14].copy_from_slice(om_hbam::container::MAGIC);
    page[0x14..0x18].copy_from_slice(&4096u32.to_be_bytes());
    page
}

/// What seed `seed`'s run of writes the file writer may refuse gives on
/// each backing: an error when the answers differ, or the file engine's
/// save (its journal's refusal, then the writer's `rebuild` of its tree)
/// and the store backing's refusal before logging differ outside a stated
/// difference, or, both storing, the two trees write other bytes; the
/// stated difference met otherwise, if any. A head read of a value over
/// 65,535 bytes, which the store holds in pieces, and the answers after a
/// write the store could not hold are not compared.
fn compare_refusal(seed: u64) -> Result<Option<&'static str>, String> {
    let mut rng = Rng(seed ^ 0x5eed_f7e5);
    // A tree the store's import accepts, as every version it holds is:
    // no list holds a value.
    fn writable(node: &mut OwnedNode) {
        if node.push || !node.children.is_empty() {
            node.value = None;
        }
        node.children.iter_mut().for_each(writable);
    }
    let mut start = tree(&mut rng);
    writable(&mut start);
    let count = 4 + rng.below(20);
    let mut steps = hostile_steps(&mut rng, count, 0);
    // A seed's last draws, so that its steps before them stay as they were
    // drawn: now and then a value over 65,535 bytes under a key its list
    // repeats, which no step above draws (a list there repeats a key with
    // the same node twice).
    if rng.percent(10) {
        steps.extend(replaced_under_a_repeated_key(&mut rng));
    }
    compare_steps(&format!("seed {seed}"), start, &steps)
}

/// [`compare_refusal`] of `steps` from the tree `start`, the run named
/// `run` in what it says.
fn compare_steps(
    run: &str,
    start: OwnedNode,
    steps: &[Hostile],
) -> Result<Option<&'static str>, String> {
    let mut file = store_of(start.clone());
    let backing = store_backing(&start, &file, None);
    let (mut theirs, mut ours) = (Vec::new(), Vec::new());
    let refused = {
        let mut tx = Transaction::new(&mut file);
        run_hostile(&mut tx, steps, &mut theirs, Some(&mut false));
        let Transaction { backing, .. } = tx;
        backing.into_journal().refusal().map(str::to_owned)
    };
    let file_root = file.node(&[]).cloned().expect("a root");
    let saved = match refused {
        Some(reason) => Err(format!("a write of the commit was refused: {reason}")),
        None => om_hbam::writer::rebuild(&file_root, &page_zero()).map_err(|e| e.to_string()),
    };
    let mut tx = Transaction::over(Backing::store(backing));
    run_hostile(&mut tx, steps, &mut ours, None);
    let store_root = View::subtree(&tx, &[], NO_LIMIT)
        .map_err(|e| e.to_string())?
        .map(|node| node.into_owned())
        .expect("a root");
    let Transaction { backing, .. } = tx;
    let mut store = backing.into_store().expect("the store backing");
    // No fault is planted here, so no read fails: one that does is the
    // backing's own, of what it holds otherwise than it noted (review of
    // #1838, round 4), and would refuse a change the file engine stores.
    if let Some(error) = store.read_failure() {
        return Err(format!(
            "{run}: a read failed where no fault was planted: {error}"
        ));
    }
    let refusal = store.refusal().map_err(|e| e.to_string())?;
    // Reads and writes beneath a list given out of key order find its
    // children by a search of the order given on the file engine, and of
    // the key order on the store engine: they may answer otherwise until
    // the change is refused, and are not compared.
    fn writes_unordered(steps: &[Hostile]) -> bool {
        steps.iter().any(|step| match step {
            Hostile::Replace(_, node) | Hostile::Upkeep(_, node) => super::unordered(node),
            Hostile::Savepoint(inner, _) => writes_unordered(inner),
            _ => false,
        })
    }
    let unordered = writes_unordered(steps);
    for (a, b) in theirs.iter().zip(&ours).filter(|_| !unordered) {
        if b.contains("the store engine holds no such node") {
            break;
        }
        // From a list holding a long value on the file engine, which the
        // store does not hold, the answers are not compared: a stated
        // difference until the change is refused on both.
        let (a, holding) = match a.strip_suffix(HOLDING_A_LONG_VALUE) {
            Some(a) => (a, true),
            None => (a.as_str(), false),
        };
        if a != b {
            return Err(format!(
                "{run}: an answer differs:\n file:  {a}\n store: {b}"
            ));
        }
        if holding {
            break;
        }
    }
    match (saved, refusal) {
        (Ok(bytes), None) => {
            let ours = om_hbam::writer::rebuild(&store_root, &page_zero())
                .map_err(|e| format!("{run}: the store's tree does not write: {e}"))?;
            match bytes == ours {
                true => Ok(None),
                false => Err(format!("{run}: the trees write other bytes")),
            }
        }
        (Err(theirs), Some(ours)) if ours.stated.is_none() && theirs == ours.error.to_string() => {
            Ok(None)
        }
        (Ok(_), Some(ours)) if ours.stated.is_some() => Ok(ours.stated),
        (saved, refusal) => Err(format!(
            "{run}: the file engine's save {:?}, the store backing's refusal {refusal:?}",
            saved.map(|_| "stored")
        )),
    }
}

/// The store backing refuses before logging exactly what the file engine's
/// save fails on, with the error its save gives, whose text the reply
/// carries: over seeded runs of writes the file writer may refuse (keys
/// empty or long, paths deep, lists holding values, children out of key
/// order or repeated, values over 1,000 and over 65,535 bytes, writes in
/// the upkeep the file engine does not check, refused writes, savepoints
/// kept and taken back, and after a list given out of order writes beneath
/// it, inside savepoints too, most often at what the store holds
/// otherwise: a key it repeats, a list out of order, a value in pieces;
/// now and then a value in pieces above it; a value in pieces whose piece
/// is itself over 65,535 bytes, then a write beside or at that piece; a
/// value over 65,535 bytes under a key its list repeats with another node
/// after it, then writes beneath that list). No read fails in any run,
/// none having a fault planted.
/// Where both store, the two trees write the same bytes: a value over 65,535 bytes held in the writer's
/// pieces among them. The stated difference, a path whose entry in an
/// export's index could pass 1,019 bytes, is met and is the only one.
#[test]
fn the_store_backing_refuses_what_the_file_engines_save_fails_on() {
    let seeds = std::env::var("OM_MODEL_SEEDS").map_or(15_000, |n| n.parse().unwrap());
    let mut stated = std::collections::BTreeMap::new();
    for seed in 0..seeds {
        match compare_refusal(seed) {
            Ok(Some(why)) => *stated.entry(why).or_insert(0) += 1,
            Ok(None) => {}
            Err(difference) => panic!("{difference}"),
        }
    }
    // Every value the writer writes, the store holds (a long one in
    // pieces): the one stated difference is the index bound's.
    assert!(stated.contains_key(INDEX_BOUND), "{stated:?}");
    assert!(stated.keys().all(|why| *why == INDEX_BOUND), "{stated:?}");
}

/// A write that changes nothing in the store still changes the file
/// engine's tree there, and settles what the store held otherwise at its
/// path (review of #1838): a list given out of key order and then the same
/// list in order is stored by both engines; a list holding a value past
/// the store's bounds, in the upkeep, then removed, is stored by both.
/// Each is also run inside a savepoint kept and one taken back.
#[test]
fn a_write_that_changes_nothing_in_the_store_settles_what_it_held_there() {
    let start = OwnedNode::list(Vec::new(), vec![named(9, leaf(b"x"))]);
    let out_of_order =
        OwnedNode::list(Vec::new(), vec![named(3, leaf(b"c")), named(2, leaf(b"b"))]);
    let mut holding = OwnedNode::list(Vec::new(), vec![named(2, leaf(b"b"))]);
    holding.value = Some(vec![b'w'; 70_000]);
    let cases = [
        (
            "out of order, then in order",
            vec![
                Hostile::Replace(at(&[1]), out_of_order.clone()),
                Hostile::Replace(at(&[1]), in_order(&out_of_order)),
            ],
        ),
        (
            "past the store's bounds, then removed",
            vec![
                Hostile::Upkeep(at(&[1]), holding),
                Hostile::Remove(at(&[1])),
            ],
        ),
    ];
    for (what, steps) in cases {
        stored_alike(what, &start, &steps);
    }
}

/// Where the store holds a node otherwise than the file engine, a later
/// write there, and a savepoint taken back, leave the change stored alike
/// or refused alike, with the same error (review of #1838; in brackets the
/// seeds of the refusal comparison that found each, as it drew at
/// 544c786e7, or, marked "round 2", as that review's round 2 first widened
/// it, before its last two draws). Beneath a list given out of key order
/// the file engine finds a child by a binary search of the order given: a
/// removal at a key the list repeats takes the first it finds, which puts
/// the list in key order, and the store is then given the node left
/// (7513); a checked put beneath a value the search does not find is
/// taken, which the store's own check refuses (round 2: 2287, 2476); a
/// savepoint taken back puts a removed node back by the search, in key
/// order (101224, 190820). A write in the upkeep beneath a value held in
/// pieces, in a list whose later children are out of order, makes that
/// value's node a list holding a value, which the writer meets first
/// (25481); at a key the writer refuses, that key is what it refuses
/// (round 2: 592); and where such a list holds a value at the deepest level,
/// the writer's walk of it is met before a verdict that sees it as a list
/// alone (round 2: 237619). A value in pieces put above such a list leaves
/// nothing of it on the file engine, and the store's pieces stay (round 2:
/// 3944). A value over 65,535 bytes at or beneath a key the list repeats is
/// replaced in the store by the node given after it under that key, and is
/// not held in pieces there: a checked put beside it, or where it was,
/// reads no pieces, fails no read, and is kept by both engines once the
/// repeated key is removed (round 4; found by reading, no seed drew it).
#[test]
fn a_write_where_the_store_holds_otherwise_is_stored_or_refused_alike() {
    let start = OwnedNode::list(Vec::new(), vec![named(9, leaf(b"x"))]);
    let list = |children: Vec<OwnedNode>| OwnedNode::list(Vec::new(), children);
    let long = || leaf(&[b'v'; 65_536]);
    let cases = [
        (
            "a repeated key, then a removal of it",
            vec![
                Hostile::Replace(
                    at(&[1]),
                    list(vec![named(2, leaf(b"a")), named(2, leaf(b"b"))]),
                ),
                Hostile::Remove(at(&[1, 2])),
            ],
        ),
        (
            "a value in pieces before children out of order, then a write beneath it",
            vec![
                Hostile::Upkeep(
                    at(&[1]),
                    list(vec![
                        named(2, long()),
                        named(3, list(vec![named(2, leaf(b"c")), named(0, leaf(b"d"))])),
                    ]),
                ),
                Hostile::Upkeep(at(&[1, 2, 2]), leaf(b"e")),
            ],
        ),
        (
            "a value in pieces at a key the writer refuses, then a write beneath it",
            vec![
                Hostile::Upkeep(vec![vec![1], Vec::new()], long()),
                Hostile::Upkeep(vec![vec![1], Vec::new(), vec![1]], list(Vec::new())),
            ],
        ),
        (
            "a checked put beneath a value the search does not find",
            vec![
                Hostile::Upkeep(
                    at(&[1]),
                    list(vec![
                        named(3, leaf(b"")),
                        named(7, leaf(b"v")),
                        named(3, leaf(b"")),
                    ]),
                ),
                Hostile::Put(at(&[1, 7, 3]), leaf(b"f")),
                Hostile::Remove(at(&[1, 3])),
            ],
        ),
        (
            "a list holding a value at the deepest level, a key repeated, then a write beneath a value in pieces in it",
            vec![
                Hostile::Upkeep(at(&[1; 16]), {
                    let mut holding = list(vec![named(3, leaf(b"k")), named(3, leaf(b"k"))]);
                    holding.value = Some(b"l".to_vec());
                    holding
                }),
                Hostile::Upkeep(at(&[1; 17]), long()),
                Hostile::Upkeep(at(&[1; 18]), leaf(b"m")),
            ],
        ),
        (
            "a list out of order, then a value in pieces above it",
            vec![
                Hostile::Replace(
                    at(&[1, 0, 1]),
                    list(vec![named(2, leaf(b"h")), named(1, leaf(b"i"))]),
                ),
                Hostile::Upkeep(at(&[1, 0]), long()),
                Hostile::Savepoint(vec![Hostile::Replace(at(&[4]), leaf(b"j"))], false),
            ],
        ),
        (
            "a value in pieces whose piece is itself over 65,535 bytes, then a checked put beside the piece",
            vec![
                Hostile::Replace(
                    at(&[1]),
                    list(vec![
                        named(0, leaf(&65_536u32.to_be_bytes())),
                        named(1, leaf(&[b'w'; 65_536])),
                    ]),
                ),
                Hostile::Put(at(&[1, 2]), leaf(b"n")),
                Hostile::Remove(at(&[1, 1])),
            ],
        ),
        (
            "a removal taken back, put back in key order",
            vec![
                Hostile::Replace(
                    at(&[1]),
                    list(vec![named(3, list(Vec::new())), named(0, leaf(b"g"))]),
                ),
                Hostile::Savepoint(vec![Hostile::Remove(at(&[1, 0]))], false),
            ],
        ),
        (
            "a value in pieces at a key the list repeats, then a checked put beside it",
            vec![
                Hostile::Replace(
                    at(&[1]),
                    list(vec![named(1, long()), named(1, list(Vec::new()))]),
                ),
                Hostile::Put(at(&[1, 2]), leaf(b"p")),
                Hostile::Remove(at(&[1, 1])),
                Hostile::Remove(at(&[1, 1])),
            ],
        ),
        (
            "a value in pieces beneath a key the list repeats, then checked puts where it was",
            vec![
                Hostile::Replace(
                    at(&[1]),
                    list(vec![
                        named(1, list(vec![named(5, long())])),
                        named(1, list(Vec::new())),
                    ]),
                ),
                Hostile::Put(at(&[1, 1, 5, 7]), leaf(b"q")),
                Hostile::Put(at(&[1, 1, 5, 8]), leaf(b"r")),
                Hostile::Put(at(&[1, 2]), leaf(b"s")),
                Hostile::Remove(at(&[1, 1])),
                Hostile::Remove(at(&[1, 1])),
            ],
        ),
    ];
    for (what, steps) in &cases {
        stored_alike(what, &start, steps);
    }
    // Round 4's two are stored, not refused alike: the file engine's save
    // of each succeeds with the put beside the repeated key in its tree,
    // and the store's tree writes the same bytes (`stored_alike`), so both
    // engines keep the put.
    let kept = |steps: &[Hostile]| {
        let mut file = store_of(start.clone());
        let refused = {
            let mut tx = Transaction::new(&mut file);
            run_hostile(&mut tx, steps, &mut Vec::new(), None);
            let Transaction { backing, .. } = tx;
            backing.into_journal().refusal().map(str::to_owned)
        };
        assert_eq!(refused, None);
        let root = file.node(&[]).cloned().expect("a root");
        om_hbam::writer::rebuild(&root, &page_zero()).expect("the file engine's save");
        root.at(&[&[1u8][..], &[2u8][..]])
            .and_then(|node| node.value.clone())
    };
    let [.., (_, at_the_key), (_, beneath_the_key)] = &cases;
    assert_eq!(kept(at_the_key), Some(b"p".to_vec()));
    assert_eq!(kept(beneath_the_key), Some(b"s".to_vec()));
}

/// Check 5, the index bound, counts a node as the writer writes it (review
/// of #1838, round 3): a value over 1,000 bytes is written as a list of
/// its pieces, whose fences and keys under the node's path can begin a
/// page. For paths whose keys cost just below, at and past what that
/// leaves, and values of 1,000 to 131,073 bytes: the store backing states
/// the index bound for a change exactly where the store engine's import
/// refuses the file engine's save of it, and the file engine's save
/// succeeds in every case (the stated difference: the file engine stores
/// it, the store engine refuses it).
///
/// A value held in pieces is counted by its length also where a list stood
/// at its path before the change, which the net edits do not put again,
/// only its pieces (round 4): under keys of 1,012 bytes an empty list costs
/// 1,019, a value of 16,511 pieces as much, and one of 16,512 pieces, whose
/// last key takes three bytes, 1,020, which the import refuses.
#[test]
fn the_index_bound_is_where_the_store_engines_import_refuses_the_export() {
    let start = OwnedNode::list(Vec::new(), vec![named(9, leaf(b"x"))]);
    // What the store backing says of `node` put at `path` in the upkeep,
    // which must be the stated bound exactly where the store engine's
    // import refuses the file engine's save of it.
    let bound = |what: &str, start: &OwnedNode, path: &[Vec<u8>], node: OwnedNode| {
        let ours = compare_steps(
            what,
            start.clone(),
            &[Hostile::Upkeep(path.to_vec(), node.clone())],
        );
        let mut tree = start.clone();
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        tree.put(&segments, node);
        let saved = om_hbam::writer::rebuild(&tree, &page_zero())
            .unwrap_or_else(|e| panic!("{what}: the file engine's save: {e}"));
        let mut store = MemStore::new(Numbering::Sequential);
        let name = TreeName::new(b"imported".to_vec()).unwrap();
        let refused = crate::engine::paged::import(
            std::io::Cursor::new(saved),
            &mut store,
            &name,
            1,
            crate::engine::paged::Batch::default(),
        )
        .is_err();
        let expected = match refused {
            true => Ok(Some(INDEX_BOUND)),
            false => Ok(None),
        };
        assert_eq!(ours, expected, "{what}");
        refused
    };
    // The keys of four 201-byte segments and a last one of 196 to 201
    // bytes cost 1,012 to 1,015 (a slot of a code byte, a length and the
    // key each).
    for last in [198usize, 199, 200, 201] {
        let mut path: Vec<Vec<u8>> = (0..4).map(|i| vec![b'a' + i; 201]).collect();
        path.push(vec![b'e'; last]);
        for value in [1_000usize, 1_001, 65_535, 65_536, 131_073] {
            let what = format!("keys of {} bytes, a value of {value}", 4 * 203 + 2 + last);
            bound(&what, &start, &path, leaf(&vec![b'z'; value]));
        }
    }
    // Where an empty list stands under keys of 1,012 bytes.
    let mut path: Vec<Vec<u8>> = (0..4).map(|i| vec![b'a' + i; 201]).collect();
    path.push(vec![b'e'; 198]);
    let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
    let mut held = start.clone();
    held.put(&segments, OwnedNode::list(Vec::new(), Vec::new()));
    for (value, refused) in [(16_511_000usize, false), (16_512_000, true)] {
        let what = format!("a list under keys of 1,012 bytes, then a value of {value}");
        assert_eq!(
            bound(&what, &held, &path, leaf(&vec![b'z'; value])),
            refused,
            "{what}"
        );
    }
}

/// `steps` from `start` are stored alike by both backings, or refused
/// alike: alone, inside a savepoint kept, and inside one taken back.
fn stored_alike(what: &str, start: &OwnedNode, steps: &[Hostile]) {
    for wrapped in [
        steps.to_vec(),
        vec![Hostile::Savepoint(steps.to_vec(), true)],
        vec![
            Hostile::Replace(at(&[4]), leaf(b"kept")),
            Hostile::Savepoint(steps.to_vec(), false),
        ],
    ] {
        assert_eq!(
            compare_steps(what, start.clone(), &wrapped),
            Ok(None),
            "{what}: {wrapped:?}"
        );
    }
}

/// Values at the piece boundaries (review of #1838): of 1,000, 1,001 and
/// 65,535 bytes the store backing holds whole, as the file engine does; of
/// 65,536 and 131,073 bytes it holds them in the writer's pieces, and reads
/// them as the file engine's tree holds them, whole (round 3). Every kind
/// of read of them and around them answers alike. Each size is written by
/// a replace, a write in the upkeep and a checked put, and the store's
/// version writes the same bytes as the file engine's tree.
#[test]
fn values_at_the_piece_boundaries_are_held_as_the_file_engine_holds_them() {
    let start = OwnedNode::list(Vec::new(), vec![named(9, leaf(b"x"))]);
    let sizes = [1_000usize, 1_001, 65_535, 65_536, 131_073];
    let write = |tx: &mut Transaction<'_>, out: &mut Vec<String>| {
        for (n, size) in sizes.iter().enumerate() {
            let parent = if *size > 65_535 { 2 } else { 1 };
            let value = leaf(&vec![b'v' + n as u8; *size]);
            for kind in 0..3u8 {
                let path = vec![vec![parent], vec![n as u8 * 3 + kind]];
                let done = match kind {
                    0 => tx.replace(path, value.clone()),
                    1 => tx.upkeep(|tx| tx.replace(path, value.clone())),
                    _ => tx.put(path, value.clone()),
                };
                out.push(format!(
                    "{size} {kind}: {:?}",
                    done.map_err(|e| e.to_string())
                ));
            }
        }
    };
    let kinds = [
        Read::Node,
        Read::Subtree,
        Read::Children(Start::Unbounded, Direction::Forward, 4),
        Read::Subtrees(Start::Included(vec![4]), Direction::Backward, 3),
        Read::Walk(2, 6),
        Read::Count,
        Read::Changed,
    ];
    let read = |tx: &Transaction<'_>, out: &mut Vec<String>| {
        let mut whole: Vec<Vec<Vec<u8>>> = vec![vec![vec![1]], vec![vec![2]]];
        whole.extend((0..9u8).map(|n| vec![vec![1], vec![n]]));
        whole.extend((9..15u8).map(|n| vec![vec![2], vec![n]]));
        // Beneath a value in pieces: a piece's key on the store.
        whole.extend((9..15u8).map(|n| vec![vec![2], vec![n], vec![1]]));
        for path in &whole {
            for kind in &kinds {
                reads(tx, path, kind, out);
            }
        }
    };
    let mut file = store_of(start.clone());
    let backing = store_backing(&start, &file, None);
    let (mut theirs, mut ours) = (Vec::new(), Vec::new());
    {
        let mut tx = Transaction::new(&mut file);
        write(&mut tx, &mut theirs);
        read(&tx, &mut theirs);
    }
    let file_root = file.node(&[]).cloned().expect("a root");
    let mut tx = Transaction::over(Backing::store(backing));
    write(&mut tx, &mut ours);
    read(&tx, &mut ours);
    for (theirs, ours) in theirs.iter().zip(&ours) {
        assert_eq!(theirs, ours);
    }
    assert_eq!(theirs.len(), ours.len());
    let store_root = View::subtree(&tx, &[], NO_LIMIT)
        .unwrap()
        .map(|node| node.into_owned())
        .expect("a root");
    let Transaction { backing, .. } = tx;
    let mut store = backing.into_store().expect("the store backing");
    assert!(store.refusal().unwrap().is_none());
    assert_eq!(
        om_hbam::writer::rebuild(&file_root, &page_zero()).unwrap(),
        om_hbam::writer::rebuild(&store_root, &page_zero()).unwrap()
    );
}

/// A checked put beneath a table asks whether a parent holds a value in
/// pieces from the heads of its children, never by reading the parent
/// whole: a table whose last issued record id `[T, 00]` looks like a piece
/// header, at 2,000 records and at 20,000, takes the same reads of the page
/// store for a put at `[T, 03, 01]`, and answers as the file backing.
#[test]
fn a_checked_put_beneath_a_table_reads_no_more_of_a_larger_table() {
    let t = vec![0x80, 0x01];
    let reads = |records: u64| {
        let mut start = OwnedNode::list(Vec::new(), Vec::new());
        // A last issued id of three bytes, held as a header would be.
        start.put(&[&t, &[0x00]], leaf(&[3, 0x00, 0x4e, 0x20]));
        for id in 1..=records {
            let record = om_hbam::serial::encode(id);
            start.put(&[&t, &[0x05], &record, &[0x01]], leaf(b"a name"));
        }
        let file = store_of(start.clone());
        let (backing, pages) = store_backing_over(&start, &file, None);
        let mut tx = Transaction::over(Backing::store(backing));
        let before = pages.calls();
        let ours = tx.put(at_path(&t, &[0x03, 0x01]), leaf(b"x"));
        let read = pages.calls() - before;
        let mut file = store_of(start);
        let theirs = Transaction::new(&mut file).put(at_path(&t, &[0x03, 0x01]), leaf(b"x"));
        assert_eq!(ours, theirs);
        read
    };
    let (small, large) = (reads(2_000), reads(20_000));
    assert!(small > 0);
    assert_eq!(small, large, "reads at 2,000 records and at 20,000");
}

/// `table` followed by one-byte segments.
fn at_path(table: &[u8], rest: &[u8]) -> Vec<Vec<u8>> {
    std::iter::once(table.to_vec())
        .chain(rest.iter().map(|s| vec![*s]))
        .collect()
}
