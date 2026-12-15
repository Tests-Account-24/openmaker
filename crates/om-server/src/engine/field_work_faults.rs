//! A read that fails in op73's field work or in the deferred work at
//! opening takes the work back whole (docs/server-storage.md 5, "A read
//! that fails"): the field-work oracle's seeds (`super::field_work_oracle`)
//! run with each read of the work failed in turn.
//!
//! Each seed's file has a twin, which takes every step as the oracle does.
//! Before each op73 is submitted to the file, it is run once for each of
//! its reads, that read failing: after each, everything the file holds must
//! be as before the operation (`Untouched`: the tree, the catalog, the
//! bases, the accounts, what waits, the locks, the flags, the saves and
//! the disk; and the verified-index marks and kept counts), and the reply
//! must say that nothing was changed. Each run starts from that state, so
//! each starts as on a fresh copy, as far as the comparison sees. Then
//! op73 runs once more with no read failing, and its reply and everything
//! it leaves must be the twin's, which never saw a failure: whatever a
//! failure left that the comparison does not see would show there. The
//! environment is set back before each run, so that each draws what the
//! twin's draws. Before each opening (the file hosted again from its disk,
//! which finishes the deferred work it records), the deferred work is run
//! on fresh copies of the disk, opened as a local file is: once for each of
//! its reads, that read failing, the copy then as before but held read-only
//! and opened again to do the work as an uninterrupted opening does. In one
//! seed in four the check of the operations' writes is on for the file, so
//! that each change taken back is also checked against its writes, its
//! marks, kept counts and flags (`super::checking`).
//!
//! It prints, per kind of step (the changes uploaded before op73, an aimed
//! step, op73 alone, the opening), how many runs it made, how many reads it
//! failed, how many of those came before the work's first write, and how
//! many of those after a change beside the tree (a basis, a mark, a count,
//! what counts as changed, a log line), the case a predicate over the tree
//! writes alone missed.
//!
//! ```sh
//! cargo test -p om-server --lib -- engine::tests::field_work_faults --nocapture
//! ```
//!
//! The six tests run seeds 0 to 299 between them. `OM_FAULTS_FIRST` sets
//! the first seed and `OM_FAULTS_SEEDS` the number of seeds of each, for a
//! run of other seeds (one test, `--exact`), and `OM_FAULTS_NOCHECK` turns
//! the check of the writes off.

use std::cell::Cell;

use super::field_work_oracle::{big_table, fold_state, normalised, run_seed, Explore, Side};
use super::*;
use crate::engine::transaction::{READ_FAULT, READ_FAULT_BESIDE, READ_FAULT_WROTE};

/// What the test counts for a kind of step.
#[derive(Default, Clone, Copy, Debug)]
struct Counts {
    /// The operations whose reads were failed in turn.
    runs: u64,
    /// The reads failed.
    failed: u64,
    /// Of those, the reads that failed before the work's first write.
    before_a_write: u64,
    /// Of those, the reads that failed after a change beside the tree.
    beside: u64,
}

/// The test's [`Explore`]: each read of op73 and of each opening failed in
/// turn.
#[derive(Default)]
struct FailEachRead {
    seed: u64,
    /// The step under way, for the counts.
    kinds: Vec<&'static str>,
    /// Per kind of step; an op73 after two changes counts under each.
    counts: BTreeMap<String, Counts>,
    total: Counts,
    /// How many copies of a disk the seed made, for their names.
    copies: u64,
}

/// Everything a step can leave: [`untouched`]'s, and the verified-index
/// marks and kept counts.
type Whole = (Untouched, crate::derived::Marks, crate::derived::Counts);

fn whole(file: &Hosted, disk: &fixture::TempFile) -> Whole {
    let store = file.read_store();
    let kept = (
        store.derived().marks().clone(),
        store.derived().counts().clone(),
    );
    drop(store);
    (untouched(file, disk), kept.0, kept.1)
}

/// The next read of a transaction on this thread fails when it is the
/// `read`th since.
fn fail(read: u64) {
    READ_FAULT.with(|fault| fault.set((0, read)));
    READ_FAULT_WROTE.with(|wrote| wrote.set(None));
    READ_FAULT_BESIDE.with(|beside| beside.set(None));
}

/// How many reads came since [`fail`], and, when one failed, whether the
/// work was past its first write then and whether it had changed anything
/// beside the tree.
fn reads() -> (u64, Option<(bool, bool)>) {
    let (reads, _) = READ_FAULT.with(|fault| fault.replace((0, 0)));
    let wrote = READ_FAULT_WROTE.with(Cell::take);
    let beside = READ_FAULT_BESIDE.with(Cell::take);
    (reads, wrote.zip(beside))
}

/// The file at `disk` hosted as a local file, which finishes its deferred
/// work when submitted `FinishDeferredWork`; `None` for one that does not
/// open so.
fn local_file(disk: &fixture::TempFile) -> Option<Arc<Hosted>> {
    let hosted = HostedFile {
        name: fixture::FILE.into(),
        path: disk.0.clone(),
    };
    let hbam = om_hbam::HbamFile::open(&disk.0).ok()?;
    let hosting = Hosting::local(&hosted, &hbam, None, false).ok()?;
    hosting.by_name(fixture::FILE)
}

/// An outcome as the seed compares it: the reply, and a digest of what the
/// file holds after it and of how much the environment drew for it.
fn compared(outcome: &Outcome, file: &Hosted, disk: &fixture::TempFile, drew: u64) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    fold_state(&mut digest, file, disk);
    digest.update(&drew.to_be_bytes());
    format!(
        "{} {:02x?}",
        normalised(&format!("{outcome:?}"), disk),
        digest.finish().as_ref()
    )
}

impl FailEachRead {
    /// `count` applied to the counts of each of `keys`, and to the total.
    fn count(&mut self, keys: &[String], count: impl Fn(&mut Counts)) {
        for key in keys {
            count(self.counts.entry(key.clone()).or_default());
        }
        count(&mut self.total);
    }

    /// A read failed, past the work's first write or not, after a change
    /// beside the tree or not.
    fn failed(&mut self, keys: &[String], wrote: bool, beside: bool) {
        self.count(keys, |counts| {
            counts.failed += 1;
            if !wrote {
                counts.before_a_write += 1;
                counts.beside += u64::from(beside);
            }
        });
    }

    /// A copy of `disk` of the seed's own.
    fn copy(&mut self, disk: &fixture::TempFile) -> fixture::TempFile {
        self.copies += 1;
        let path = std::env::temp_dir().join(format!(
            "om-psos-field-work-faults-{}-{}-{}-{:?}.fmp12",
            self.seed,
            self.copies,
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::copy(&disk.0, &path).unwrap();
        fixture::TempFile(path)
    }

    /// The deferred work of a local file opened from a copy of `disk`, run
    /// with no read failing: what [`compared`] makes of it.
    fn opened_whole(&mut self, side: &Side, disk: &fixture::TempFile) -> Option<String> {
        let copy = self.copy(disk);
        let file = local_file(&copy)?;
        let start = side.drawn.load(Ordering::Relaxed);
        let outcome = side.engine.submit(&file, Operation::FinishDeferredWork);
        let drew = side.drawn.load(Ordering::Relaxed) - start;
        side.drawn.store(start, Ordering::Relaxed);
        Some(compared(&outcome, &file, &copy, drew))
    }
}

impl Explore for FailEachRead {
    fn step(&mut self, kinds: &[&'static str]) {
        self.kinds = kinds.to_vec();
    }

    fn opening(&mut self, side: &Side) {
        let start = side.drawn.load(Ordering::Relaxed);
        let Some(whole_run) = self.opened_whole(side, &side.disk) else {
            return;
        };
        let pending = whole_run.contains("FinishDeferredWork(Ok(true))");
        let key = if pending {
            "the deferred work at opening"
        } else {
            "an opening with no work to do"
        };
        let keys = [key.to_owned()];
        self.count(&keys, |counts| counts.runs += 1);
        for read in 1.. {
            let copy = self.copy(&side.disk);
            let file = local_file(&copy).expect("a copy opens as the file did");
            let before = whole(&file, &copy);
            fail(read);
            let outcome = side.engine.submit(&file, Operation::FinishDeferredWork);
            let (reads, at) = reads();
            let drew = side.drawn.load(Ordering::Relaxed) - start;
            side.drawn.store(start, Ordering::Relaxed);
            if reads < read {
                assert_eq!(
                    compared(&outcome, &file, &copy, drew),
                    whole_run,
                    "seed {}: an opening without a failure",
                    self.seed
                );
                break;
            }
            let (wrote, beside) = at.expect("the read that failed says what came before it");
            self.failed(&keys, wrote, beside);
            let mut expected = before;
            expected.0.read_only = Some(ReadOnlyCause::DeferredWork);
            assert_eq!(
                whole(&file, &copy),
                expected,
                "seed {}: the deferred work at opening, read {read} failed",
                self.seed
            );
            assert_eq!(
                outcome.holds_read_only,
                Some(ReadOnlyCause::DeferredWork),
                "seed {}: read {read}",
                self.seed
            );
            assert_eq!(
                outcome.reply,
                Reply::FinishDeferredWork(Ok(false)),
                "seed {}: the deferred work at opening, read {read} (wrote {wrote})",
                self.seed
            );
            drop(file);
            // Held read-only, the file is opened again: the work then is the
            // uninterrupted opening's.
            let again = self.opened_whole(side, &copy);
            assert_eq!(
                again.as_ref(),
                Some(&whole_run),
                "seed {}: the deferred work at opening again after read {read} failed",
                self.seed
            );
        }
    }

    fn operation(
        &mut self,
        side: &Side,
        operation: &Operation,
        fault: Option<SaveFault>,
    ) -> Option<Outcome> {
        let Operation::UpdateTable(update) = operation else {
            return None;
        };
        let list = [update.table.clone(), vec![3], vec![1], vec![0xfd]];
        let listed = if node_at(side.file(), &list).is_some() {
            "with"
        } else {
            "without"
        };
        let kinds = match self.kinds.as_slice() {
            [] => &["no change uploaded"][..],
            kinds => kinds,
        };
        let keys: Vec<String> = kinds
            .iter()
            .map(|kind| format!("{kind}: op73 {listed} a work list"))
            .collect();
        let key = keys.join("; ");
        self.count(&keys, |counts| counts.runs += 1);
        let start = side.drawn.load(Ordering::Relaxed);
        let before = whole(side.file(), &side.disk);
        for read in 1.. {
            side.drawn.store(start, Ordering::Relaxed);
            #[cfg(debug_assertions)]
            side.file().fail_saves(fault);
            #[cfg(not(debug_assertions))]
            let _ = fault;
            fail(read);
            let outcome = side.engine.submit(side.file(), operation.clone());
            let (reads, at) = reads();
            #[cfg(debug_assertions)]
            side.file().fail_saves(None);
            if reads < read {
                // No read failed: op73 run again, which must do what the
                // twin's uninterrupted op73 did (`run_seed`).
                return Some(outcome);
            }
            let (wrote, beside) = at.expect("the read that failed says what came before it");
            self.failed(&keys, wrote, beside);
            assert_eq!(
                whole(side.file(), &side.disk),
                before,
                "seed {}: {key}: read {read} failed",
                self.seed
            );
            assert_eq!(
                outcome.holds_read_only, None,
                "seed {}: read {read}",
                self.seed
            );
            match &outcome.reply {
                Reply::UpdateTable(Err(why))
                    if why.contains("a read of the file failed")
                        && why.contains("nothing was changed") => {}
                other => panic!(
                    "seed {}: {key}: read {read} (wrote {wrote}): {other:?}",
                    self.seed
                ),
            }
        }
        unreachable!("a run with no read failing ends the loop")
    }
}

/// The seeds the test runs: `OM_FAULTS_FIRST` and `OM_FAULTS_SEEDS`, or
/// `first` and `seeds`; a seed whose table is big is left out, as its
/// thousands of reads would each run the work again.
fn seeds(first: u64, seeds: u64) -> impl Iterator<Item = u64> {
    let first = std::env::var("OM_FAULTS_FIRST")
        .ok()
        .map_or(first, |first| first.parse().unwrap());
    let seeds = std::env::var("OM_FAULTS_SEEDS")
        .ok()
        .map_or(seeds, |seeds| seeds.parse().unwrap());
    (first..first + seeds).filter(|seed| !big_table(*seed))
}

/// The test over `seeds`, the check of the operations' writes on for one
/// seed in four (unless `OM_FAULTS_NOCHECK` is set): it triples a seed's
/// time.
fn fail_each_read(seeds: impl Iterator<Item = u64>) {
    let mut explore = FailEachRead::default();
    let check = std::env::var_os("OM_FAULTS_NOCHECK").is_none();
    for seed in seeds {
        explore.seed = seed;
        explore.copies = 0;
        run_seed(seed, check && seed % 4 == 0, None, Some(&mut explore));
    }
    for (kind, counts) in &explore.counts {
        println!(
            "{kind}: {} runs, {} reads failed, {} before the first write, {} of them after a \
             change beside the tree",
            counts.runs, counts.failed, counts.before_a_write, counts.beside
        );
    }
    let total = explore.total;
    println!(
        "in all: {} runs, {} reads failed, {} before the first write, {} of them after a change \
         beside the tree",
        total.runs, total.failed, total.before_a_write, total.beside
    );
    assert!(
        total.beside > 0,
        "a read failed after a change beside the tree"
    );
}

// Seeds 0 to 299 in six tests, which run side by side.

#[test]
fn a_read_that_fails_takes_field_work_back_whole_seeds_0_to_49() {
    fail_each_read(seeds(0, 50));
}

#[test]
fn a_read_that_fails_takes_field_work_back_whole_seeds_50_to_99() {
    fail_each_read(seeds(50, 50));
}

#[test]
fn a_read_that_fails_takes_field_work_back_whole_seeds_100_to_149() {
    fail_each_read(seeds(100, 50));
}

#[test]
fn a_read_that_fails_takes_field_work_back_whole_seeds_150_to_199() {
    fail_each_read(seeds(150, 50));
}

#[test]
fn a_read_that_fails_takes_field_work_back_whole_seeds_200_to_249() {
    fail_each_read(seeds(200, 50));
}

#[test]
fn a_read_that_fails_takes_field_work_back_whole_seeds_250_to_299() {
    fail_each_read(seeds(250, 50));
}
