//! A measurement, not a test: what the store engine's backing of a
//! transaction (`super::backing::store`) costs against the file engine's,
//! for the same operations on the same file (docs/performance/
//! transaction-backings.md).
//!
//! The file is one of `tests/view_timings.rs`'s `engines` step
//! (docs/performance/store-engine-file.md, "Hosting on the store engine"):
//! the Tasks fixture with one table of records, eight 64-byte text cells
//! each, the value indexes of Name and Creator stored. It is loaded as the
//! file engine loads it (`Store::load`), and imported into a store folder
//! on disk as the store engine hosts a file (`StoreFolder::hold`, a 256 MiB
//! page cache), which the store backing's draft reads beneath its own
//! pages. For a release build, one run at a time, under a memory cap:
//!
//! ```sh
//! OM_BACKING_FILE=$PWD/target/m/r/Tasks.fmp12 OM_BACKING_FOLDER=$PWD/target/m/store \
//!   OM_BACKING_BATCH=1000 OM_BACKING_DELETIONS=50000 \
//!   cargo test --release -p om-server --lib -- --ignored --exact \
//!   engine::backing_timings::backing_timings --nocapture
//! ```
//!
//! The folder must not exist; the caller removes it afterwards. Each
//! operation runs on the file backend, then on the store backend, each
//! timed from its transaction's start to the end of its run, the derived
//! state settled and the accounts followed, as `FileEngine::submit` runs
//! it, nothing saved; the store backend's net edits are then found and
//! timed apart (the entry the store engine will log). Every store backend
//! run starts from the imported version: nothing is stored there. The file
//! backend keeps each change in memory, on records the store backend's
//! runs change the same way. The operations:
//!
//! - one record's Name changed, a warm-up and five timed, each its own
//!   record;
//! - `OM_BACKING_BATCH` records' Names changed in one commit;
//! - `OM_BACKING_DELETIONS` records deleted in one commit;
//! - with `OM_BACKING_OP73`, and then alone: a stored calculation
//!   `Length ( Name )` added (op13, untimed) and op73 computing it on every
//!   record, which runs from a savepoint, stores each record's values from
//!   one, and lends the table's library to the calculation.
//!
//! Reported for each: the time; the peak resident memory above the
//! resident memory before (the peak reset by `/proc/self/clear_refs`); for
//! the store backend, the batches applied to its draft during the run,
//! those a read made, the time in them, the time its writes took finding
//! their edits (the reads of the nodes they replace), the rest of the run,
//! and the net edits' time, number and bytes, with the batch of the writes
//! still waiting at the run's end, which the net edits apply first and
//! which is counted with them alone.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use om_hbam::slot::uint_segment;
use om_hbam::{serial, HbamFile, OwnedNode};
use om_protocol::write::COMMIT_DELETED;
use om_scripts::text_node;
use om_store::draft::Bounds;

use super::backing::store::{Beneath, State, StoreBacking};
use super::backing::Backing;
use super::store::StoreFolder;
use super::*;
use crate::locks::{LockTable, LockUser};
use crate::modcount::{serial_leaf, MOD_COUNT};
use crate::scripts::fixture;
use crate::store::Store;
use crate::views::Withheld;

/// The added calculation's field id.
const ADDED: u64 = 50;

fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1e3
}

/// The field `name` of this process's status, in MB.
fn status_mb(name: &str) -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find_map(|l| l.strip_prefix(name))
        .and_then(|v| v.trim().trim_end_matches(" kB").trim().parse::<f64>().ok())
        .unwrap_or(f64::NAN)
        / 1024.0
}

fn load_average() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .map(|text| {
            text.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

/// A fixed clock and a counter for a random source, as the field work
/// harness draws.
struct Seeded(std::sync::atomic::AtomicU64);

impl Environment for Seeded {
    fn now(&self) -> jiff::Zoned {
        "2026-11-24T12:00:00[UTC]".parse().unwrap()
    }

    fn fill_random(&self, bytes: &mut [u8]) {
        for byte in bytes {
            *byte = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u8;
        }
    }

    fn stopwatch(&self) -> om_data::rules::Stopwatch {
        HostEnvironment.stopwatch()
    }
}

/// What a run on the store backend did.
struct OnStore {
    /// The backing's batches and writes during the run, up to its end.
    stats: super::backing::store::Stats,
    /// The net edits, timed apart, and the batch they applied first: the
    /// writes still waiting when the run ended.
    net: Duration,
    last: super::backing::store::Stats,
    edits: usize,
    bytes: usize,
}

/// What a backing did between its counts `start` and `end`.
fn since(
    start: super::backing::store::Stats,
    end: super::backing::store::Stats,
) -> super::backing::store::Stats {
    super::backing::store::Stats {
        batches: end.batches - start.batches,
        batch_edits: end.batch_edits - start.batch_edits,
        batch_time: end.batch_time - start.batch_time,
        forced_by_reads: end.forced_by_reads - start.forced_by_reads,
        write_time: end.write_time - start.write_time,
        limited_reads: end.limited_reads - start.limited_reads,
    }
}

/// What one run cost.
struct Cost {
    reply: Reply,
    time: Duration,
    /// The peak resident memory above the resident memory before, MB.
    above: f64,
    store: Option<OnStore>,
}

impl Cost {
    fn line(&self) -> String {
        let mut line = format!("{:.2} ms, peak {:.0} MB above", ms(self.time), self.above);
        if let Some(s) = &self.store {
            let batches = s.stats.batch_time;
            let writes = s.stats.write_time;
            let rest = self.time.saturating_sub(batches + writes);
            line.push_str(&format!(
                "; {} batches ({} by reads, {} edits) {:.2} ms, writes' edits {:.2} ms, rest \
                 {:.2} ms; net edits {:.2} ms, a last batch of {} edits {:.2} ms among them \
                 ({} edits, {} bytes)",
                s.stats.batches,
                s.stats.forced_by_reads,
                s.stats.batch_edits,
                ms(batches),
                ms(writes),
                ms(rest),
                ms(s.net),
                s.last.batch_edits,
                ms(s.last.batch_time),
                s.edits,
                s.bytes
            ));
        }
        line
    }
}

/// The store the store backend reads beneath its draft.
struct Base {
    view: om_store::store::View,
    root: om_store::page::Root,
    version: u64,
    state: State,
}

impl Base {
    fn backing(&self) -> StoreBacking {
        StoreBacking::over(
            Arc::new(Beneath::view(self.view.clone())),
            self.root,
            0,
            self.version,
            self.state.clone(),
            false,
        )
        .unwrap()
    }
}

/// Run `operation` on a transaction over `backing`, as `FileEngine::submit`
/// runs it to the point its save would write: the backing back, and the
/// cost.
fn ran<'a>(
    mut tx: Transaction<'a>,
    locks: &Mutex<LockTable>,
    operation: Operation,
) -> (Cost, Backing<'a>) {
    let mut lock_table = Locks::new(locks);
    let before = status_mb("VmRSS:");
    std::fs::write("/proc/self/clear_refs", "5").expect("the peak reset");
    let started = Instant::now();
    let outcome = run(
        operation,
        Credentials::None,
        "Tasks",
        Hold::Transaction(&mut tx),
        &mut lock_table,
        &Seeded(Default::default()),
    );
    tx.settle();
    let Transaction { backing, .. } = tx;
    let mut backing = backing;
    if let Backing::Store(store) = &mut backing {
        store.follow_accounts();
    }
    let time = started.elapsed();
    let above = status_mb("VmHWM:") - before;
    lock_table.keep();
    let cost = Cost {
        reply: outcome.reply,
        time,
        above,
        store: None,
    };
    (cost, backing)
}

/// [`ran`] on the file backend: the change kept in memory, the accounts
/// followed.
fn on_file(store: &mut Store, locks: &Mutex<LockTable>, operation: Operation) -> Cost {
    let (cost, backing) = ran(Transaction::new(store), locks, operation);
    let mut journal = backing.into_journal();
    store.follow_accounts(Some(&mut journal));
    cost
}

/// [`ran`] on the store backend `backing`, its net edits found: the cost,
/// and the backing for an operation after it.
fn on_store(
    backing: StoreBacking,
    locks: &Mutex<LockTable>,
    operation: Operation,
) -> (Cost, StoreBacking) {
    let start = backing.stats();
    let (mut cost, backing) = ran(Transaction::over(Backing::store(backing)), locks, operation);
    let mut backing = *backing.into_store().unwrap();
    // The run ended here: what came before is the run's, the net edits'
    // own batch of the writes still waiting is theirs
    // ([#1849](https://github.com/OpenMaker-Dev/openmaker/issues/1849)).
    let ended = backing.stats();
    let started = Instant::now();
    let unbounded = Bounds {
        edits: usize::MAX,
        bytes: usize::MAX,
        pages: None,
    };
    let net = backing.net(&unbounded).unwrap();
    let net_time = started.elapsed();
    cost.store = Some(OnStore {
        stats: since(start, ended),
        net: net_time,
        last: since(ended, backing.stats()),
        edits: net.edits.len(),
        bytes: net.bytes,
    });
    (cost, backing)
}

fn commit(
    entries: Vec<OwnedNode>,
    staged: Staged,
    access: &om_data::host::security::SetAccess,
) -> Operation {
    let table = uint_segment(fixture::TABLE);
    Operation::CommitRecords(CommitRecords {
        user: LockUser {
            connection: 1,
            txn: 7,
        },
        account: fixture::ACCOUNT.into(),
        access: access.clone(),
        list: OwnedNode::list(
            Vec::new(),
            vec![OwnedNode::list(
                table,
                vec![OwnedNode::list(vec![0x05], entries)],
            )],
        ),
        staged,
        lost: Default::default(),
        withheld: Withheld::default(),
    })
}

fn committed(cost: &Cost) {
    assert!(
        matches!(
            &cost.reply,
            Reply::CommitRecords(CommitReply { result: Ok(()), .. })
        ),
        "{:?}",
        cost.reply
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "a measurement for release builds; set OM_BACKING_FILE and OM_BACKING_FOLDER"]
fn backing_timings() {
    let path = std::env::var("OM_BACKING_FILE").expect("OM_BACKING_FILE is not set");
    let folder = std::env::var("OM_BACKING_FOLDER").expect("OM_BACKING_FOLDER is not set");
    assert!(
        !std::path::Path::new(&folder).exists(),
        "{folder} exists: give a new folder"
    );
    let count = |name: &str| std::env::var(name).ok().map(|n| n.parse::<u64>().unwrap());
    let started = Instant::now();
    let file = HbamFile::open(std::path::Path::new(&path)).unwrap();
    let mut store = Store::load(&file, fixture::FILE).unwrap();
    drop(file);
    let table = uint_segment(fixture::TABLE);
    let records = store
        .node(&[&table, &[0x05]])
        .map_or(0, |records| records.children.len()) as u64;
    println!(
        "loaded {records} records in {:.1} s; resident {:.0} MB",
        started.elapsed().as_secs_f64(),
        status_mb("VmRSS:")
    );
    let started = Instant::now();
    let opened = StoreFolder::open_dir(std::path::Path::new(&folder), &[], 256 << 20).unwrap();
    let held = opened
        .hold("Tasks", std::fs::File::open(&path).unwrap())
        .unwrap();
    let pages = folder_bytes(std::path::Path::new(&folder));
    println!(
        "imported into the store folder in {:.1} s: {:.0} MB on disk; resident {:.0} MB",
        started.elapsed().as_secs_f64(),
        pages as f64 / 1e6,
        status_mb("VmRSS:")
    );
    let root = held
        .view
        .root(om_store::apply::TreeId::File(held.id))
        .unwrap();
    let mut base = Base {
        root,
        view: held.view.clone(),
        version: store.version(),
        state: State {
            derived: store.derived().clone(),
            bases: store.bases().clone(),
            generation: 0,
            accounts_at: 0,
        },
    };
    let _held = (held, opened);
    let access = store
        .derived()
        .account(fixture::ACCOUNT)
        .unwrap()
        .unwrap()
        .access
        .clone()
        .unwrap();
    let (file_locks, store_locks) = (
        Mutex::new(LockTable::default()),
        Mutex::new(LockTable::default()),
    );
    let name = uint_segment(fixture::NAME);
    let spread = |n: u64| 1 + (n * 7_919 + records / 3) % records;
    // The record the base holds, changed as a commit's upload changes it.
    let renamed = |store: &Store, id: u64, text: &str| -> (OwnedNode, Staged) {
        let segment = serial::encode(id);
        let mut record = store.node(&[&table, &[0x05], &segment]).unwrap().clone();
        record.set_child(text_node(&name, text));
        record.set_child(serial_leaf(MOD_COUNT, 2));
        let staged = Staged::from([(vec![table.clone(), vec![0x05], segment.clone()], record)]);
        (OwnedNode::list(segment, Vec::new()), staged)
    };

    if std::env::var_os("OM_BACKING_OP73").is_some() {
        op73(&mut store, &base, &file_locks, &store_locks);
        return;
    }
    println!("load before: {}", load_average());
    for n in 0..6 {
        let id = spread(n);
        let text = format!("Changed name {n} of record {id}");
        // The store backend's first: the file backend's run changes the
        // record the base still holds.
        let (entry, staged) = renamed(&store, id, &text);
        let (on_store_cost, after) = on_store(
            base.backing(),
            &store_locks,
            commit(vec![entry.clone()], staged.clone(), &access),
        );
        base.state = after.state().clone();
        let on_file_cost = on_file(
            &mut store,
            &file_locks,
            commit(vec![entry], staged, &access),
        );
        committed(&on_file_cost);
        committed(&on_store_cost);
        let warm = if n == 0 { " (warm-up)" } else { "" };
        println!("one record{warm}: file {}", on_file_cost.line());
        println!("one record{warm}: store {}", on_store_cost.line());
    }

    let untouched = |n: u64| spread(1_000 + n);
    if let Some(batch) = count("OM_BACKING_BATCH") {
        let mut entries = Vec::new();
        let mut staged = Staged::new();
        for n in 0..batch {
            let id = untouched(n);
            let (entry, one) = renamed(&store, id, &format!("Batch name {n} of record {id}"));
            entries.push(entry);
            staged.extend(one);
        }
        entries.sort_by(|a, b| a.segment.cmp(&b.segment));
        println!("load before: {}", load_average());
        let (on_store_cost, after) = on_store(
            base.backing(),
            &store_locks,
            commit(entries.clone(), staged.clone(), &access),
        );
        base.state = after.state().clone();
        let on_file_cost = on_file(&mut store, &file_locks, commit(entries, staged, &access));
        committed(&on_file_cost);
        committed(&on_store_cost);
        println!("{batch} records' Names: file {}", on_file_cost.line());
        println!("{batch} records' Names: store {}", on_store_cost.line());
    }
    if let Some(deletions) = count("OM_BACKING_DELETIONS") {
        let skip = count("OM_BACKING_BATCH").unwrap_or(0);
        let mut entries: Vec<OwnedNode> = (0..deletions)
            .map(|n| OwnedNode::leaf(serial::encode(untouched(skip + n)), vec![COMMIT_DELETED]))
            .collect();
        entries.sort_by(|a, b| a.segment.cmp(&b.segment));
        println!("load before: {}", load_average());
        let (on_store_cost, after) = on_store(
            base.backing(),
            &store_locks,
            commit(entries.clone(), Staged::new(), &access),
        );
        base.state = after.state().clone();
        let on_file_cost = on_file(
            &mut store,
            &file_locks,
            commit(entries, Staged::new(), &access),
        );
        committed(&on_file_cost);
        committed(&on_store_cost);
        println!("{deletions} records deleted: file {}", on_file_cost.line());
        println!(
            "{deletions} records deleted: store {}",
            on_store_cost.line()
        );
    }
}

/// op73 computing a stored calculation `Length ( Name )` added by op13
/// (untimed), on each backend, in a run of its own: on the file backend
/// it changes the file, so nothing else is measured after it.
fn op73(
    store: &mut Store,
    base: &Base,
    file_locks: &Mutex<LockTable>,
    store_locks: &Mutex<LockTable>,
) {
    let table = uint_segment(fixture::TABLE);
    // The calculation added, as op13 of the field catalog adds it
    // (`field_work_timings`).
    let mut root = OwnedNode::default();
    root.put(
        &[&table, &[3]],
        store.node(&[&table, &[3]]).unwrap().clone(),
    );
    fixture::add_field(
        &mut root,
        fixture::TABLE,
        ADDED,
        "Name length",
        2,
        2,
        0,
        0,
        0,
    );
    let mut names = om_formula::NameTable::default();
    names.add_occurrence(fixture::OCCURRENCE, "Tasks", fixture::TABLE);
    for field in &store.catalog().table(fixture::TABLE).unwrap().fields {
        names.add_field(fixture::TABLE, field.id, &field.name);
    }
    fixture::add_formula(
        &mut root,
        &names,
        (fixture::TABLE, fixture::OCCURRENCE),
        ADDED,
        5,
        "Length ( Name )",
    );
    let upload = Operation::UploadToCatalog(UploadToCatalog {
        path: vec![table.clone(), vec![3]],
        node: root.at(&[&table, &[3]]).unwrap().clone(),
    });
    let update = || {
        Operation::UpdateTable(UpdateTable {
            table: table.clone(),
            account: fixture::ACCOUNT.into(),
        })
    };
    let (uploaded, backing) = on_store(base.backing(), store_locks, upload.clone());
    assert_eq!(uploaded.reply, Reply::UploadToCatalog(Ok(true)));
    println!("load before: {}", load_average());
    let (on_store_cost, backing) = on_store(backing, store_locks, update());
    drop(backing);
    assert_eq!(on_store_cost.reply, Reply::UpdateTable(Ok(true)));
    let uploaded = on_file(store, file_locks, upload);
    assert_eq!(uploaded.reply, Reply::UploadToCatalog(Ok(true)));
    let on_file_cost = on_file(store, file_locks, update());
    assert_eq!(on_file_cost.reply, Reply::UpdateTable(Ok(true)));
    println!("op73, Length ( Name ) added: file {}", on_file_cost.line());
    println!(
        "op73, Length ( Name ) added: store {}",
        on_store_cost.line()
    );
}

/// The bytes of the files in folder `dir` and the folders in it.
fn folder_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            match metadata.is_dir() {
                true => folder_bytes(&entry.path()),
                false => metadata.len(),
            }
        })
        .sum()
}
