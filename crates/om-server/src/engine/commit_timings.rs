//! A measurement, not a test: the time a commit takes inside the file
//! engine, under the file's write lock, the save of the file apart
//! (docs/server-storage.md 5, "Moving the other readers", item 5).
//!
//! The file is one `tests/view_timings.rs`'s `engines` step generates and
//! indexes (docs/performance/store-engine-file.md, "Hosting on the store
//! engine"): the Tasks fixture with one table of `OM_TIMING_RECORDS`
//! records, eight 64-byte text cells each, Creator holding `Admin` in nine
//! records of ten, and the value indexes of Name and Creator stored. For a
//! release build, one run at a time:
//!
//! ```sh
//! OM_COMMIT_FILE=$PWD/target/m/a/Tasks.fmp12 \
//!   cargo test --release -p om-server --lib -- --ignored --exact \
//!   engine::commit_timings::commit_timings --nocapture
//! ```
//!
//! The file is loaded as the file engine loads it (`Store::load`), and op70
//! commits run on it as `FileEngine::submit` runs them, each timed from the
//! transaction's start until the save would write the file: the operation
//! (`run`, which ends with the commit's record list, sweeps and index
//! counts), the derived state settled and the accounts followed. Before the
//! commit's records went through the transaction, the record list, sweeps
//! and counts were written by the save before it wrote the file, and were
//! timed through a test hook (`Store::finish_commit`, at 267e5b7c5).
//! Nothing is saved; each commit is kept in memory, as a saved one is. The
//! commits: one
//! warm-up and `OM_COMMIT_RUNS` (5) timed of each kind, each on a record of
//! its own: one record's Name changed, one new record (its id reserved
//! first, untimed), one record deleted. The warm-up of the first kind is
//! the first commit after the load, which checks each index it moves the
//! record in against every record once (`Store::index_agrees`). Reported:
//! each time, the median of each kind, and the load average before each
//! kind; then a SHA-256 of the whole tree the commits left (every node in
//! key order with its depth, key, kind and value), the verified-index
//! marks and whether the tree counts as changed, so that two builds can be
//! shown to leave the same tree.
//!
//! With `OM_COMMIT_BATCH` set to a number of records, one commit then
//! changes that many records' Names, and with `OM_COMMIT_DELETIONS` set,
//! one commit deletes that many records (none of those the commits above
//! touched), each timed once.
//!
//! With `OM_COMMIT_DISAGREE` set, Name's value index is made to disagree
//! with the current rules before the commits (record 1 put under a key
//! another rule wrote, as an upload can), so that every commit that
//! changes or deletes a record sweeps it whole (`record-writes.md`, the
//! index another rule wrote).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use om_hbam::slot::uint_segment;
use om_hbam::{serial, HbamFile, OwnedNode};
use om_protocol::write::COMMIT_DELETED;
use om_protocol::write::COMMIT_NEW;
use om_scripts::text_node;

use super::*;
use crate::locks::{LockTable, LockUser};
use crate::modcount::{serial_leaf, MOD_COUNT};
use crate::scripts::fixture;
use crate::store::Store;
use crate::views::Withheld;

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

/// Feed `node` and everything under it, in key order, to `digest`.
fn digest_tree(digest: &mut ring::digest::Context, node: &OwnedNode, depth: u32) {
    digest.update(&depth.to_be_bytes());
    digest.update(&(node.segment.len() as u64).to_be_bytes());
    digest.update(&node.segment);
    digest.update(&[u8::from(node.push)]);
    match &node.value {
        None => digest.update(&[0]),
        Some(value) => {
            digest.update(&[1]);
            digest.update(&(value.len() as u64).to_be_bytes());
            digest.update(value);
        }
    }
    digest.update(&(node.children.len() as u64).to_be_bytes());
    for child in &node.children {
        digest_tree(digest, child, depth + 1);
    }
}

fn median(times: &[Duration]) -> Duration {
    let mut sorted = times.to_vec();
    sorted.sort();
    sorted[sorted.len() / 2]
}

/// One op70 committing `entries` of the table (each a record segment and
/// the commit list's value for it) with `staged`, timed.
fn commit(
    store: &mut Store,
    locks: &Mutex<LockTable>,
    access: &om_data::host::security::SetAccess,
    entries: Vec<OwnedNode>,
    staged: Staged,
) -> Duration {
    let table = uint_segment(fixture::TABLE);
    let operation = Operation::CommitRecords(CommitRecords {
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
    });
    let mut lock_table = Locks::new(locks);
    let mut tx = Transaction::new(store);
    let started = Instant::now();
    let outcome = run(
        operation,
        Credentials::None,
        "Tasks",
        Hold::Transaction(&mut tx),
        &mut lock_table,
        &HostEnvironment,
    );
    tx.settle();
    let mut journal = tx.backing.into_journal();
    store.follow_accounts(Some(&mut journal));
    let elapsed = started.elapsed();
    assert!(
        matches!(
            &outcome.reply,
            Reply::CommitRecords(CommitReply { result: Ok(()), .. })
        ),
        "{:?}",
        outcome.reply
    );
    lock_table.keep();
    drop(journal);
    elapsed
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "a measurement for release builds; set OM_COMMIT_FILE"]
fn commit_timings() {
    let path = std::env::var("OM_COMMIT_FILE").expect("OM_COMMIT_FILE is not set");
    let runs: usize = std::env::var("OM_COMMIT_RUNS")
        .ok()
        .map_or(5, |runs| runs.parse().unwrap());
    let started = Instant::now();
    let file = HbamFile::open(std::path::Path::new(&path)).unwrap();
    let mut store = Store::load(&file, fixture::FILE).unwrap();
    drop(file);
    let table = uint_segment(fixture::TABLE);
    let records = store
        .node(&[&table, &[0x05]])
        .map_or(0, |records| records.children.len()) as u64;
    let indexes: Vec<String> = store
        .node(&[&table, &[0x01]])
        .map_or(&[][..], |indexes| &indexes.children)
        .iter()
        .map(|field| {
            let keys = field.child(&[0]).map_or(0, |index| index.children.len());
            format!("field {:02x?}: {keys} keys", field.segment)
        })
        .collect();
    println!(
        "loaded {records} records in {:.1} s; value indexes: {}",
        started.elapsed().as_secs_f64(),
        indexes.join(", ")
    );
    let access = store
        .derived()
        .account(fixture::ACCOUNT)
        .unwrap()
        .unwrap()
        .access
        .clone()
        .unwrap();
    let locks = Mutex::new(LockTable::default());
    if std::env::var_os("OM_COMMIT_DISAGREE").is_some() {
        let name = uint_segment(fixture::NAME);
        let path = vec![
            table.clone(),
            vec![0x01],
            name,
            vec![0x00],
            b"zzz another rule".to_vec(),
        ];
        let entry = OwnedNode::list(
            Vec::new(),
            vec![OwnedNode::leaf(serial::encode(1), Vec::new())],
        );
        assert!(store.put_subtree(&path, entry));
        println!("Name's value index made to disagree: every edit and deletion sweeps it");
    }
    let name = uint_segment(fixture::NAME);
    let stored = |store: &Store, id: u64| -> OwnedNode {
        store
            .node(&[&table, &[0x05], &serial::encode(id)])
            .unwrap()
            .clone()
    };
    let report = |kind: &str, load: &str, times: &[Duration]| {
        let ms: Vec<String> = times
            .iter()
            .map(|t| format!("{:.3}", t.as_secs_f64() * 1e3))
            .collect();
        println!(
            "{kind}: warm-up {} ms; timed {} ms; median {:.3} ms (load before: {load})",
            ms[0],
            ms[1..].join(", "),
            median(&times[1..]).as_secs_f64() * 1e3
        );
    };
    // Records spread over the table, a different one for each commit.
    let spread = |n: u64| 1 + (n * 7_919 + records / 3) % records;

    let load = load_average();
    let mut times = Vec::new();
    for n in 0..=runs as u64 {
        let id = spread(n);
        let segment = serial::encode(id);
        let mut record = stored(&store, id);
        record.set_child(text_node(
            &name,
            &format!("Changed name {n} of record {id}"),
        ));
        record.set_child(serial_leaf(MOD_COUNT, 2));
        let staged = Staged::from([(vec![table.clone(), vec![0x05], segment.clone()], record)]);
        let entry = OwnedNode::list(segment, Vec::new());
        times.push(commit(&mut store, &locks, &access, vec![entry], staged));
    }
    report("one record's Name changed", &load, &times);

    let load = load_average();
    let mut times = Vec::new();
    for n in 0..=runs as u64 {
        let id = records + 1 + n;
        // The id reserved, as op71 reserves it, untimed.
        {
            let mut tx = Transaction::new(&mut store);
            let mut last = serial::encode(id);
            last.insert(0, last.len() as u8);
            tx.put(
                vec![table.clone(), vec![0]],
                OwnedNode::leaf(Vec::new(), last),
            )
            .unwrap();
            tx.settle();
        }
        let segment = serial::encode(id);
        let mut record = stored(&store, spread(100 + n));
        record.segment = segment.clone();
        record.set_child(text_node(&name, &format!("New record {id}")));
        record.set_child(serial_leaf(MOD_COUNT, 1));
        let staged = Staged::from([(vec![table.clone(), vec![0x05], segment.clone()], record)]);
        let entry = OwnedNode::leaf(segment, vec![COMMIT_NEW]);
        times.push(commit(&mut store, &locks, &access, vec![entry], staged));
    }
    report("one new record", &load, &times);

    let load = load_average();
    let mut times = Vec::new();
    for n in 0..=runs as u64 {
        let id = spread(200 + n);
        let entry = OwnedNode::leaf(serial::encode(id), vec![COMMIT_DELETED]);
        times.push(commit(
            &mut store,
            &locks,
            &access,
            vec![entry],
            Staged::new(),
        ));
    }
    report("one record deleted", &load, &times);

    // Records none of the commits above touched, spread over the table.
    let untouched = |n: u64| spread(1_000 + n);
    let env_count = |name: &str| std::env::var(name).ok().map(|n| n.parse::<u64>().unwrap());
    if let Some(batch) = env_count("OM_COMMIT_BATCH") {
        let mut entries = Vec::new();
        let mut staged = Staged::new();
        for n in 0..batch {
            let id = untouched(n);
            let segment = serial::encode(id);
            let mut record = stored(&store, id);
            record.set_child(text_node(&name, &format!("Batch name {n} of record {id}")));
            record.set_child(serial_leaf(MOD_COUNT, 2));
            staged.insert(vec![table.clone(), vec![0x05], segment.clone()], record);
            entries.push(OwnedNode::list(segment, Vec::new()));
        }
        entries.sort_by(|a, b| a.segment.cmp(&b.segment));
        let load = load_average();
        let time = commit(&mut store, &locks, &access, entries, staged);
        println!(
            "{batch} records' Names changed in one commit: {:.1} ms (load before: {load})",
            time.as_secs_f64() * 1e3
        );
    }
    if let Some(deletions) = env_count("OM_COMMIT_DELETIONS") {
        let skip = env_count("OM_COMMIT_BATCH").unwrap_or(0);
        let mut entries: Vec<OwnedNode> = (0..deletions)
            .map(|n| {
                let id = untouched(skip + n);
                OwnedNode::leaf(serial::encode(id), vec![COMMIT_DELETED])
            })
            .collect();
        entries.sort_by(|a, b| a.segment.cmp(&b.segment));
        let load = load_average();
        let time = commit(&mut store, &locks, &access, entries, Staged::new());
        println!(
            "{deletions} records deleted in one commit: {:.1} ms (load before: {load})",
            time.as_secs_f64() * 1e3
        );
    }

    let started = Instant::now();
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest_tree(&mut digest, store.node(&[]).unwrap(), 0);
    let tree: String = digest
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let marks: Vec<String> = store
        .derived()
        .marks()
        .iter()
        .map(|((t, f, kind), agrees)| format!("{t:02x?} {f:02x?} {kind}: {agrees}"))
        .collect();
    println!(
        "tree sha256 {tree}; marks [{}]; changed since its save: {} ({:.1} s)",
        marks.join(", "),
        store.has_unsaved_changes(),
        started.elapsed().as_secs_f64()
    );
}
