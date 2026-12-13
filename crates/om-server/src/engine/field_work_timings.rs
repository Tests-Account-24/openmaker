//! A measurement, not a test: the time and memory op73's field work takes
//! inside the file engine, under the file's write lock, the save of the
//! file apart (docs/server-storage.md 5, "Moving the other readers", item
//! 5; #808).
//!
//! The file is one `tests/view_timings.rs`'s `engines` step generates and
//! indexes (docs/performance/store-engine-file.md, "Hosting on the store
//! engine"): the Tasks fixture with one table of `OM_TIMING_RECORDS`
//! records, eight 64-byte text cells each, Creator holding `Admin` in nine
//! records of ten, and the value indexes of Name and Creator stored. For a
//! release build, one run at a time, under a memory cap:
//!
//! ```sh
//! OM_FIELD_WORK_FILE=$PWD/target/m/a/Tasks.fmp12 \
//!   cargo test --release -p om-server --lib -- --ignored --exact \
//!   engine::field_work_timings::field_work_timings --nocapture
//! ```
//!
//! The file is loaded as the file engine loads it (`Store::load`). A stored
//! calculation, `Length ( Name )`, is added to Tasks as FileMaker Pro adds
//! one, an upload of the field catalog `[T, 03]` (op13, untimed); then op73
//! runs on it as `FileEngine::submit` runs it, timed from the transaction's
//! start until the save would write the file: the operation, the derived
//! state settled and the accounts followed. Nothing is saved. With
//! `OM_FIELD_WORK_INDEXED` set the calculation has a value index, which
//! op73 builds after it computed every record. `OM_FIELD_WORK_FORMULA`
//! gives another formula (`Name & "!"`, a text whose index has a key for
//! each record, needs `OM_FIELD_WORK_TEXT`, a text result).
//!
//! Reported: the time, the load average before it, the resident memory
//! before op73 and its peak during it (the peak reset just before op73 by
//! `/proc/self/clear_refs`), and a SHA-256 of the whole tree op73 left
//! (every node in key order with its depth, key, kind and value), its
//! verified-index marks, the bases of stored calculations and whether the
//! tree counts as changed, so that two builds can be shown to leave the
//! same.

use std::sync::Mutex;
use std::time::Instant;

use om_hbam::slot::uint_segment;
use om_hbam::{HbamFile, OwnedNode};

use super::*;
use crate::locks::LockTable;
use crate::scripts::fixture;
use crate::store::Store;

/// The added calculation's field id.
const ADDED: u64 = 50;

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

/// Run `operation` on `store` as `FileEngine::submit` runs it, to the point
/// its save would write the file: the reply, and the time it took.
fn ran(
    store: &mut Store,
    locks: &Mutex<LockTable>,
    operation: Operation,
) -> (Reply, std::time::Duration) {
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
    let Transaction { mut journal, .. } = tx;
    store.follow_accounts(Some(&mut journal));
    let elapsed = started.elapsed();
    lock_table.keep();
    drop(journal);
    (outcome.reply, elapsed)
}

#[test]
#[ignore = "a measurement for release builds; set OM_FIELD_WORK_FILE"]
fn field_work_timings() {
    let path = std::env::var("OM_FIELD_WORK_FILE").expect("OM_FIELD_WORK_FILE is not set");
    let indexed = std::env::var_os("OM_FIELD_WORK_INDEXED").is_some();
    let formula =
        std::env::var("OM_FIELD_WORK_FORMULA").unwrap_or_else(|_| "Length ( Name )".into());
    let data_type = if std::env::var_os("OM_FIELD_WORK_TEXT").is_some() {
        1
    } else {
        2
    };
    let started = Instant::now();
    let file = HbamFile::open(std::path::Path::new(&path)).unwrap();
    let mut store = Store::load(&file, fixture::FILE).unwrap();
    drop(file);
    let table = uint_segment(fixture::TABLE);
    let records = store
        .node(&[&table, &[0x05]])
        .map_or(0, |records| records.children.len());
    println!(
        "loaded {records} records in {:.1} s; resident {:.0} MB",
        started.elapsed().as_secs_f64(),
        status_mb("VmRSS:")
    );
    let locks = Mutex::new(LockTable::default());

    // The calculation added, as FileMaker Pro's op13 of the field catalog
    // adds it: no deferred work names a new field (op73 finds it new by
    // its basis), but its index when it has one (schema-path.md 7.2).
    let mut root = OwnedNode::default();
    root.put(
        &[&table, &[3]],
        store.node(&[&table, &[3]]).unwrap().clone(),
    );
    let options = if indexed { 0x8000_0000 } else { 0 };
    fixture::add_field(
        &mut root,
        fixture::TABLE,
        ADDED,
        "Name length",
        2,
        data_type,
        0,
        options,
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
        &formula,
    );
    if indexed {
        root.put(
            &[&table, &[3], &[1], &[0xfd], &uint_segment(ADDED)],
            OwnedNode::leaf(Vec::new(), 0x10u32.to_be_bytes().to_vec()),
        );
    }
    let catalog = root.at(&[&table, &[3]]).unwrap().clone();
    let upload = Operation::UploadToCatalog(UploadToCatalog {
        path: vec![table.clone(), vec![3]],
        node: catalog,
    });
    let (reply, _) = ran(&mut store, &locks, upload);
    assert_eq!(reply, Reply::UploadToCatalog(Ok(true)));

    let load = load_average();
    let before = status_mb("VmRSS:");
    std::fs::write("/proc/self/clear_refs", "5").expect("the peak reset");
    let update = Operation::UpdateTable(UpdateTable {
        table: table.clone(),
        account: fixture::ACCOUNT.into(),
    });
    let (reply, elapsed) = ran(&mut store, &locks, update);
    let peak = status_mb("VmHWM:");
    let after = status_mb("VmRSS:");
    assert_eq!(reply, Reply::UpdateTable(Ok(true)));
    println!(
        "op73, one stored calculation `{formula}` added{}: {:.1} ms (load before: {load}); \
         resident {before:.0} MB before, peak {peak:.0} MB during ({:.0} MB above), {after:.0} MB \
         after",
        if indexed { " with a value index" } else { "" },
        elapsed.as_secs_f64() * 1e3,
        peak - before
    );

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
    let bases = ring::digest::digest(
        &ring::digest::SHA256,
        format!("{:?}", store.bases()).as_bytes(),
    );
    println!(
        "tree sha256 {tree}; marks [{}]; bases sha256 {}; changed since its save: {} ({:.1} s)",
        marks.join(", "),
        bases
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
        store.has_unsaved_changes(),
        started.elapsed().as_secs_f64()
    );
}
