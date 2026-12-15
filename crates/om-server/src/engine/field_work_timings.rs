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
//! each record, needs `OM_FIELD_WORK_TEXT`, a text result). With
//! `OM_FIELD_WORK_PHOTOS` set to a number of records, the file is written
//! first at `OM_FIELD_WORK_FILE`: the Tasks fixture with that many records,
//! each with a photo of its own in Tasks' library (a member each, its data
//! a small PNG with the record's id after it), for a calculation that reads
//! container data, `Length ( Photo )` unless the formula is given.
//! `OM_FIELD_WORK_TYPE` gives the calculation's result type by its number
//! (1 text, 2 number, the default, 6 container: `Photo` copies each
//! record's photo, a reference counted once more). With
//! `OM_FIELD_WORK_DELETE` set, the calculation is then deleted as FileMaker
//! Pro deletes a field (op13 of the field catalog without it, its work
//! listed), and that op73, which drops its values (releasing its container
//! references), is timed too.
//!
//! Instead of a calculation added: `OM_FIELD_WORK_BUILD`, a list of field
//! ids separated by commas, gives each a value and a word index, listed as
//! FileMaker Pro lists an index to build; `OM_FIELD_WORK_TO_DATE` makes
//! Count a date field, its values rewritten as dates. With
//! `OM_FIELD_WORK_AT_OPENING` set, the work is finished as at opening
//! (`FinishDeferredWork`, which needs a work list: an index, a build or a
//! conversion) rather than by op73.
//!
//! `member_count_timings`, with `OM_FIELD_WORK_COUNTS` set to a number of
//! members, writes that many members' reference and modification counts,
//! two leaves beneath each member, in one transaction (the file written at
//! `OM_FIELD_WORK_FILE` with a photo per record, as above), and reports
//! the time the writes took.
//!
//! op73 draws from a seeded environment (a fixed clock, a counter for its
//! random source), so that two builds store new container data under the
//! same unique ids. Reported: the time, the load average before it, the
//! resident memory before op73 and its peak during it (the peak reset just
//! before op73 by `/proc/self/clear_refs`), and a SHA-256 of the whole tree
//! op73 left (every node in key order with its depth, key, kind and value),
//! its verified-index marks, the bases of stored calculations and whether
//! the tree counts as changed, so that two builds can be shown to leave the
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

/// The Tasks fixture with records 1 to `count`, each with a Name and a
/// photo of its own: member `id` of Tasks' library, a small PNG with the
/// record's id after it, counted once, the library's header listing every
/// member (containers.md 1.2 to 1.4).
fn with_photos(count: u64) -> OwnedNode {
    use om_hbam::serial;
    use om_scripts::text_node;
    let mut tree = fixture::tree(&[], true);
    fixture::add_photo(&mut tree);
    let t = uint_segment(fixture::TABLE);
    let mut records = Vec::new();
    let mut members = Vec::new();
    let mut listed = Vec::new();
    let mut by_md5 = Vec::new();
    let mut ids = om_hbam::RidList::new();
    for id in 1..=count {
        let key = serial::encode(id);
        let mut data = fixture::png();
        data.extend(id.to_be_bytes());
        let value = om_data::calc::Container {
            text: om_data::calc::Text::plain(format!("photo{id}.png")),
            streams: vec![(om_data::calc::StreamType(*b"PNGf"), data)],
            ..Default::default()
        };
        let (mut member, md5) = om_data::containers::tree(&value).unwrap();
        member.push(OwnedNode::leaf(vec![0x12], 1u32.to_be_bytes().to_vec()));
        member.sort_by(|a, b| a.segment.cmp(&b.segment));
        members.push(OwnedNode::list(key.clone(), member));
        listed.push(OwnedNode::leaf(key.clone(), Vec::new()));
        by_md5.push(OwnedNode::list(
            md5.to_vec(),
            vec![OwnedNode::leaf(key.clone(), Vec::new())],
        ));
        records.push(OwnedNode::list(
            key.clone(),
            vec![
                text_node(&uint_segment(fixture::NAME), &format!("Task {id}")),
                text_node(
                    &uint_segment(fixture::PHOTO),
                    &om_data::containers::reference_text(&key),
                ),
            ],
        ));
        ids.insert(id);
    }
    by_md5.sort_by(|a, b| a.segment.cmp(&b.segment));
    let mut last = serial::encode(count);
    last.insert(0, last.len() as u8);
    let header = vec![
        OwnedNode::leaf(vec![0x00], last.clone()),
        OwnedNode::leaf(vec![0x04], (count as u32).to_be_bytes().to_vec()),
        OwnedNode::list(vec![0x06], Vec::new()),
        OwnedNode::list(vec![0x07], listed),
        OwnedNode::list(vec![0x08], by_md5),
    ];
    tree.put(&[&t, &[0x1f], &[1]], OwnedNode::list(vec![1], header));
    tree.put(&[&t, &[0x1f], &[5]], OwnedNode::list(vec![5], members));
    tree.put(&[&t, &[5]], OwnedNode::list(vec![5], records));
    tree.put(&[&t, &[0x0d]], ids.to_node(Vec::new()));
    tree.put(&[&t, &[0]], OwnedNode::leaf(Vec::new(), last));
    tree
}

/// The environment op73 draws from in the harness: a fixed clock and a
/// counter for a random source, so that two builds draw the same unique ids
/// for new container data and leave the same tree; the host's stopwatch.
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
        &Seeded(Default::default()),
    );
    tx.settle();
    let mut journal = tx.backing.into_journal();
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
    let photos: Option<u64> = std::env::var("OM_FIELD_WORK_PHOTOS")
        .ok()
        .map(|n| n.parse().unwrap());
    let formula = std::env::var("OM_FIELD_WORK_FORMULA").unwrap_or_else(|_| {
        if photos.is_some() {
            "Length ( Photo )".into()
        } else {
            "Length ( Name )".into()
        }
    });
    if let Some(count) = photos {
        let started = Instant::now();
        fixture::write_tree(std::path::Path::new(&path), &with_photos(count));
        println!(
            "generated {count} records with a photo each in {:.1} s",
            started.elapsed().as_secs_f64()
        );
    }
    let data_type: u8 = match std::env::var("OM_FIELD_WORK_TYPE") {
        Ok(number) => number.parse().unwrap(),
        Err(_) if std::env::var_os("OM_FIELD_WORK_TEXT").is_some() => 1,
        Err(_) => 2,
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
    let build: Option<Vec<u64>> = std::env::var("OM_FIELD_WORK_BUILD").ok().map(|ids| {
        ids.split(',')
            .map(|id| id.trim().parse().unwrap())
            .collect()
    });
    let to_date = std::env::var_os("OM_FIELD_WORK_TO_DATE").is_some();
    // A byte string of a field's definition `[T, 03, 05, F, 02]` set.
    let set_definition = |root: &mut OwnedNode, field: u64, at: usize, bytes: &[u8]| {
        let path: [&[u8]; 5] = [&table, &[3], &[5], &uint_segment(field), &[2]];
        let Some(mut value) = root.at(&path).and_then(|node| node.value.clone()) else {
            panic!("Tasks has no field {field}");
        };
        value[at..at + bytes.len()].copy_from_slice(bytes);
        root.put(&path, OwnedNode::leaf(Vec::new(), value));
    };
    let list = |root: &mut OwnedNode, field: u64, bits: u32| {
        root.put(
            &[&table, &[3], &[1], &[0xfd], &uint_segment(field)],
            OwnedNode::leaf(Vec::new(), bits.to_be_bytes().to_vec()),
        );
    };
    let what = if let Some(fields) = &build {
        for &field in fields {
            set_definition(&mut root, field, 8, &0xa000_0000u32.to_be_bytes());
            list(&mut root, field, 0x10);
        }
        format!("value and word indexes built for fields {fields:?}")
    } else if to_date {
        set_definition(&mut root, fixture::COUNT, 1, &[3]);
        list(&mut root, fixture::COUNT, 0x4c0);
        "Count converted to a date".to_owned()
    } else {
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
            list(&mut root, ADDED, 0x10);
        }
        format!(
            "one stored calculation `{formula}` added{}",
            if indexed { " with a value index" } else { "" }
        )
    };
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
    let at_opening = std::env::var_os("OM_FIELD_WORK_AT_OPENING").is_some();
    let (operation, done, by) = if at_opening {
        (
            Operation::FinishDeferredWork,
            Reply::FinishDeferredWork(Ok(true)),
            "the deferred work at opening",
        )
    } else {
        let update = Operation::UpdateTable(UpdateTable {
            table: table.clone(),
            account: fixture::ACCOUNT.into(),
        });
        (update, Reply::UpdateTable(Ok(true)), "op73")
    };
    let (reply, elapsed) = ran(&mut store, &locks, operation);
    let peak = status_mb("VmHWM:");
    let after = status_mb("VmRSS:");
    assert_eq!(reply, done);
    println!(
        "{by}, {what}: {:.1} ms (load before: {load}); resident {before:.0} MB before, peak \
         {peak:.0} MB during ({:.0} MB above), {after:.0} MB after",
        elapsed.as_secs_f64() * 1e3,
        peak - before
    );

    if std::env::var_os("OM_FIELD_WORK_DELETE").is_some() {
        // The calculation deleted, as FileMaker Pro's op13 of the field
        // catalog deletes a field: its definition gone, its work listed
        // (schema-path.md 7.2).
        let mut root = OwnedNode::default();
        root.put(
            &[&table, &[3]],
            store.node(&[&table, &[3]]).unwrap().clone(),
        );
        root.remove(&[&table, &[3], &[5], &uint_segment(ADDED)]);
        let bits: u32 = if data_type == 6 { 0x1e9 } else { 0x1e1 };
        root.put(
            &[&table, &[3], &[1], &[0xfd], &uint_segment(ADDED)],
            OwnedNode::leaf(Vec::new(), bits.to_be_bytes().to_vec()),
        );
        let upload = Operation::UploadToCatalog(UploadToCatalog {
            path: vec![table.clone(), vec![3]],
            node: root.at(&[&table, &[3]]).unwrap().clone(),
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
            "op73, the calculation deleted: {:.1} ms (load before: {load}); resident {before:.0} \
             MB before, peak {peak:.0} MB during ({:.0} MB above), {after:.0} MB after",
            elapsed.as_secs_f64() * 1e3,
            peak - before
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

#[test]
#[ignore = "a measurement for release builds; set OM_FIELD_WORK_FILE and OM_FIELD_WORK_COUNTS"]
fn member_count_timings() {
    let path = std::env::var("OM_FIELD_WORK_FILE").expect("OM_FIELD_WORK_FILE is not set");
    let count: u64 = std::env::var("OM_FIELD_WORK_COUNTS")
        .expect("OM_FIELD_WORK_COUNTS is not set")
        .parse()
        .unwrap();
    fixture::write_tree(std::path::Path::new(&path), &with_photos(count));
    let file = HbamFile::open(std::path::Path::new(&path)).unwrap();
    let mut store = Store::load(&file, fixture::FILE).unwrap();
    drop(file);
    let table = uint_segment(fixture::TABLE);
    let members: Vec<Vec<u8>> = store
        .node(&[&table, &[0x1f], &[5]])
        .unwrap()
        .children
        .iter()
        .map(|member| member.segment.clone())
        .collect();
    let load = load_average();
    let mut tx = Transaction::new(&mut store);
    let started = Instant::now();
    for member in &members {
        let at = |key: u8| {
            vec![
                table.clone(),
                vec![0x1f],
                vec![5],
                member.clone(),
                vec![key],
            ]
        };
        tx.put(
            at(0x12),
            OwnedNode::leaf(vec![0x12], 2u32.to_be_bytes().to_vec()),
        )
        .unwrap();
        tx.put(
            at(crate::modcount::MOD_COUNT),
            crate::modcount::serial_leaf(crate::modcount::MOD_COUNT, 2),
        )
        .unwrap();
    }
    let elapsed = started.elapsed();
    drop(tx);
    println!(
        "{} members' counts written in one transaction, two leaves each: {:.1} ms (load \
         before: {load})",
        members.len(),
        elapsed.as_secs_f64() * 1e3
    );
}
