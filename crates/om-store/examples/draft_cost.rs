//! What a draft costs (`docs/server-storage-format.md` section 6.7) on the
//! documented files of `docs/performance/store-engine-file.md` ("Hosting on
//! the store engine": one table, eight 64-byte text cells a record, Name's
//! and Creator's value indexes stored), each imported into a store on the
//! real file system: a change entry per batch of at most 4,096 nodes and
//! 4 MiB, as the server's import batches them, then a checkpoint.
//!
//! Then, each from a draft of the published version, with the writes of a
//! commit's shape (`engine::records`): the record put whole with its Name
//! cell changed; its posting moved in Name's value index (the entry deleted
//! and put again under another key); both counts leaves; the record list
//! put again as it is. They are not a commit's exact writes (the index key
//! is not computed from the text): a record's leaf, two places in an index,
//! the counts and the record list, which is what a commit's pages are.
//!
//! - **One record**, 1 warm-up and 5 timed, each on its own record, each
//!   appended and flushed before the next: the batches applied to the draft,
//!   the draft's pages, the net edits' walk, and the append and flush of
//!   the entry (which applies it again, then two flushes).
//! - **1,000 records** in one draft, the same per record, the counts and
//!   the record list once.
//! - **op73's shape** (`OM_DRAFT_OP73=1`): every record read from the view
//!   in pages of 512 and put whole with its eighth cell changed, a batch per
//!   page; the draft's pages and the process's memory; the net edits'
//!   walk against one entry's bounds (refused) and unbounded;
//!   `OM_DRAFT_OP73=cell` puts the changed cell alone;
//!   `OM_DRAFT_OP73=savepoint` puts each record's changed cell in a batch of
//!   its own, from a mark dropped after it (a savepoint per record).
//! - **Scattered changes** (`OM_DRAFT_SCATTERED=1000,2050`): for each k, k
//!   one-cell batches spread over the table, the cost of a batch, the pages
//!   held, and the net edits' walk.
//!
//! `cargo run --release -p om-store --example draft_cost -- <file.fmp12>
//! <store folder>`; the folder must not exist, and is left for the caller
//! to remove. Memory is the process's `VmRSS` and `VmHWM`.

use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, Instant};

use om_hbam::serial;
use om_hbam::slot::uint_segment;
use om_hbam::stream::NodeStream;
use om_store::draft::{Bounds, Draft};
use om_store::entry::{Change, FileEvent, Payload};
use om_store::log;
use om_store::os::{OsFs, OsRandom};
use om_store::page::PAGE_SIZE;
use om_store::store::{Config, Store, WriteError};
use om_store::sys::Fs;
use om_store::tree::{key, Direction, Edit, Node};

const TABLE: u64 = 0x8001;
const NAME: u64 = 1;
const BATCH_NODES: usize = 4_096;
const BATCH_BYTES: usize = 4 << 20;

type Path = Vec<Vec<u8>>;

fn memory() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| -> u64 {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
            / 1024
    };
    (field("VmRSS:"), field("VmHWM:"))
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// What storing one entry took: the append (which applies it, extending
/// its reservation as often as it runs short) and the flush.
struct Stored {
    append: Duration,
    flush: Duration,
    extended: u32,
}

/// Append `edits` to `file` and flush, a checkpoint first when the pages
/// waiting for one ask for it.
fn store_entry(store: &mut Store, file: u64, edits: Vec<Edit>) -> Stored {
    let payload = Payload::Change(Change {
        edits,
        ..Change::default()
    });
    let mut start = Instant::now();
    let appended = match store.append(file, &payload) {
        Ok(appended) => appended,
        Err(WriteError::CheckpointNeeded(_)) => {
            store.flush().expect("flush");
            store.checkpoint(None).expect("checkpoint");
            start = Instant::now();
            store
                .append(file, &payload)
                .expect("append after a checkpoint")
        }
        Err(e) => panic!("append: {e}"),
    };
    let append = start.elapsed();
    let start = Instant::now();
    store.flush().expect("flush");
    Stored {
        append,
        flush: start.elapsed(),
        extended: appended.extended,
    }
}

fn import(store: &mut Store, file: &str) -> u64 {
    let id = store.next_index();
    store
        .append(
            id,
            &Payload::File(FileEvent::Added {
                name: b"Tasks".to_vec(),
                flags: 0,
                page0: Vec::new(),
            }),
        )
        .expect("add the file");
    store.flush().expect("flush");
    let mut stream = NodeStream::open(file).expect("open the file");
    let mut edits = Vec::new();
    let mut bytes = 0;
    let mut nodes = 0u64;
    while let Some(node) = stream.next_node().expect("read the file") {
        let path = node.path.to_vec();
        let kind = match (node.push, node.value) {
            (false, Some(v)) => Node::Value(v.to_vec()),
            (true, None) => Node::List,
            (true, Some(v)) => Node::Both(v.to_vec()),
            (false, None) => panic!("a key with no kind"),
        };
        let size = key::encoded_len(&path) + kind.value().len();
        if !edits.is_empty() && (edits.len() >= BATCH_NODES || bytes + size > BATCH_BYTES) {
            store_entry(store, id, std::mem::take(&mut edits));
            bytes = 0;
        }
        edits.push(Edit::Put { path, node: kind });
        bytes += size;
        nodes += 1;
    }
    if !edits.is_empty() {
        store_entry(store, id, edits);
    }
    store.checkpoint(None).expect("checkpoint");
    println!("imported {nodes} nodes");
    id
}

fn record_path(id: u64) -> Path {
    vec![uint_segment(TABLE), vec![5], serial::encode(id)]
}

fn index_path() -> Path {
    vec![uint_segment(TABLE), vec![1], uint_segment(NAME), vec![0]]
}

/// The node at `path` and every node under it, as puts in key order.
fn puts_of<S: om_store::page::PageStore + ?Sized>(
    tree: &om_store::tree::Tree<'_, S>,
    path: &[Vec<u8>],
) -> Vec<Edit> {
    tree.walk(path)
        .map(|item| {
            let item = item.expect("read");
            Edit::Put {
                path: item.key.path(),
                node: item.node,
            }
        })
        .collect()
}

/// The writes of a commit of record `id` (the module doc), as batches.
fn commit_writes<S: om_store::page::PageStore + ?Sized>(
    tree: &om_store::tree::Tree<'_, S>,
    id: u64,
    entry: &[u8],
) -> Vec<Vec<Edit>> {
    let record = record_path(id);
    let mut put_record = puts_of(tree, &record);
    for edit in &mut put_record {
        if let Edit::Put { path, node } = edit {
            if path.len() == 4 && path[3] == uint_segment(NAME) {
                let mut v = node.value().to_vec();
                v.extend_from_slice(b" changed");
                *node = Node::Value(v);
            }
        }
    }
    let mut old = index_path();
    old.push(entry.to_vec());
    let moved: Vec<Edit> = puts_of(tree, &old)
        .into_iter()
        .map(|edit| match edit {
            Edit::Put { mut path, node } => {
                path[4].push(0x21);
                Edit::Put { path, node }
            }
            other => other,
        })
        .collect();
    let mut index = vec![Edit::delete(old)];
    index.extend(moved);
    vec![put_record, index]
}

fn bookkeeping<S: om_store::page::PageStore + ?Sized>(
    tree: &om_store::tree::Tree<'_, S>,
) -> Vec<Edit> {
    let mut counts: Vec<Edit> = [0x10u8, 0x11]
        .iter()
        .map(|kind| {
            let mut path = index_path();
            path[3] = vec![*kind];
            Edit::leaf(path, 7u64.to_be_bytes().to_vec())
        })
        .collect();
    counts.extend(puts_of(tree, &[uint_segment(TABLE), vec![0x0d]]));
    counts
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let file = args.get(1).expect("the .fmp12");
    let folder = args.get(2).expect("a store folder that does not exist");
    assert!(
        !std::path::Path::new(folder).exists(),
        "{folder} exists: give a new folder"
    );
    std::fs::create_dir(folder).expect("make the store folder");
    let fs: Arc<dyn Fs> = Arc::new(OsFs::new(folder));
    let config = Config::default();
    let (mut store, _) = Store::create(fs, &OsRandom::new(), config).expect("create");
    let start = Instant::now();
    let id = import(&mut store, file);
    println!(
        "import: {:.1} s; memory {:?} MB (resident, peak)",
        start.elapsed().as_secs_f64(),
        memory()
    );
    let bounds = Bounds::of(log::Config::DEFAULT);

    // Name's index entries at spaced places, the record list's size.
    let view = store.view().expect("view");
    let tree = view.file_tree(id).expect("open").expect("the file");
    let start = Instant::now();
    let entries: Vec<Vec<u8>> = tree
        .children(&index_path(), Bound::Unbounded, Direction::Forward)
        .step_by(997)
        .map(|c| c.expect("listing").0)
        .collect();
    let list = tree.walk(&[uint_segment(TABLE), vec![0x0d]]).count();
    let records = tree
        .children(&record_path(1)[..2], Bound::Unbounded, Direction::Forward)
        .count();
    println!(
        "{records} records; Name's index sampled at {} entries in {:.0} ms; the record list \
         holds {list} nodes",
        entries.len(),
        ms(start.elapsed())
    );
    drop(tree);
    drop(view);

    // One record, 1 warm-up and 5 timed.
    for i in 0..6u64 {
        let view = store.view().expect("view");
        let mut draft = Draft::of(&view, id).expect("draft");
        let start = Instant::now();
        let batches = {
            let tree = draft.tree().expect("read");
            let mut b = commit_writes(&tree, 1 + i * 97_001 % records as u64, &entries[i as usize]);
            b.push(bookkeeping(&tree));
            b
        };
        let read = start.elapsed();
        let start = Instant::now();
        for batch in &batches {
            draft.apply(batch).expect("apply");
        }
        let applied = start.elapsed();
        let start = Instant::now();
        let net = draft.edits(&bounds).expect("net edits");
        let walked = start.elapsed();
        let pages = draft.pages();
        let edits = net.edits.len();
        let bytes = net.bytes;
        drop(draft);
        drop(view);
        let stored = store_entry(&mut store, id, net.edits);
        println!(
            "one record{}: reads {:.2} ms, batches {:.2} ms, {pages} draft pages ({} KB), net \
             edits {:.2} ms ({edits} edits, {bytes} bytes), append {:.2} ms (reservation \
             extended {} times), flush {:.2} ms",
            if i == 0 { " (warm-up)" } else { "" },
            ms(read),
            ms(applied),
            pages * PAGE_SIZE / 1024,
            ms(walked),
            ms(stored.append),
            stored.extended,
            ms(stored.flush)
        );
    }

    // 1,000 records in one draft.
    {
        let view = store.view().expect("view");
        let mut draft = Draft::of(&view, id).expect("draft");
        let start = Instant::now();
        for r in 0..1_000u64 {
            let batches = {
                let tree = draft.tree().expect("read");
                let entry = &entries[(10 + r as usize) % entries.len()];
                commit_writes(&tree, 50_000 + r * 131 % records as u64, entry)
            };
            for batch in &batches {
                draft.apply(batch).expect("apply");
            }
        }
        let tail = bookkeeping(&draft.tree().expect("read"));
        draft.apply(&tail).expect("apply");
        let applied = start.elapsed();
        let start = Instant::now();
        let net = draft.edits(&bounds).expect("net edits");
        let walked = start.elapsed();
        let pages = draft.pages();
        let (edits, bytes) = (net.edits.len(), net.bytes);
        drop(draft);
        drop(view);
        let stored = store_entry(&mut store, id, net.edits);
        println!(
            "1,000 records: reads and batches {:.1} ms, {pages} draft pages ({} MB), net edits \
             {:.1} ms ({edits} edits, {bytes} bytes), append {:.1} ms (reservation extended {} \
             times), flush {:.1} ms; memory {:?} MB",
            ms(applied),
            pages * PAGE_SIZE / (1 << 20),
            ms(walked),
            ms(stored.append),
            stored.extended,
            ms(stored.flush),
            memory()
        );
    }

    let op73 = std::env::var("OM_DRAFT_OP73").unwrap_or_default();
    if op73 == "1" || op73 == "cell" {
        // `cell`: only the changed cell put, not the record whole.
        let whole = op73 == "1";
        let view = store.view().expect("view");
        let base = view.file_tree(id).expect("open").expect("the file");
        let mut draft = Draft::of(&view, id).expect("draft");
        let before = memory();
        let start = Instant::now();
        let records_path = &record_path(1)[..2];
        let mut from: Bound<Vec<u8>> = Bound::Unbounded;
        let mut done = 0u64;
        let mut slowest = Duration::ZERO;
        loop {
            let page: Vec<Vec<u8>> = base
                .children(
                    records_path,
                    from.as_ref().map(|v| v.as_slice()),
                    Direction::Forward,
                )
                .take(512)
                .map(|c| c.expect("listing").0)
                .collect();
            let Some(last) = page.last().cloned() else {
                break;
            };
            let batch_start = Instant::now();
            let mut batch = Vec::new();
            for segment in &page {
                let mut path = records_path.to_vec();
                path.push(segment.clone());
                let mut puts = puts_of(&base, &path);
                for edit in &mut puts {
                    if let Edit::Put { path, node } = edit {
                        if path.len() == 4 && path[3] == uint_segment(8) {
                            let mut v = node.value().to_vec();
                            v.push(b'!');
                            *node = Node::Value(v);
                        }
                    }
                }
                if !whole {
                    puts.retain(|edit| {
                        matches!(edit, Edit::Put { path, .. } if path.len() == 4 && path[3] == uint_segment(8))
                    });
                }
                batch.extend(puts);
            }
            draft.apply(&batch).expect("apply");
            slowest = slowest.max(batch_start.elapsed());
            done += page.len() as u64;
            from = Bound::Excluded(last);
        }
        let applied = start.elapsed();
        let after = memory();
        let pages = draft.pages();
        let start = Instant::now();
        let refused = draft.edits(&bounds);
        let refusal = start.elapsed();
        let start = Instant::now();
        let all = draft
            .edits(&Bounds {
                edits: usize::MAX,
                bytes: usize::MAX,
                pages: None,
            })
            .expect("net edits");
        let walked = start.elapsed();
        println!(
            "op73's shape ({}) over {done} records: batches of 512 {:.1} s (slowest {:.1} ms), {pages} \
             draft pages ({} MB); memory {before:?} -> {after:?} MB (resident, peak); one \
             entry's bounds: {} in {:.0} ms; unbounded: {} edits, {} bytes in {:.0} ms",
            if whole { "each record put whole" } else { "the changed cell alone" },
            applied.as_secs_f64(),
            ms(slowest),
            pages * PAGE_SIZE / (1 << 20),
            match &refused {
                Ok(net) => format!("fits, {} edits", net.edits.len()),
                Err(e) => format!("refused ({e})"),
            },
            ms(refusal),
            all.edits.len(),
            all.bytes,
            ms(walked)
        );
    }
    // k scattered one-cell changes, each a batch of its own: the net
    // edits' walk against what changed (review of #1612, P1-1), and the
    // cost of a batch of one edit.
    if let Ok(list) = std::env::var("OM_DRAFT_SCATTERED") {
        for k in list.split(',').filter_map(|k| k.trim().parse::<u64>().ok()) {
            let view = store.view().expect("view");
            let mut draft = Draft::of(&view, id).expect("draft");
            let stride = (records as u64 / k).max(1);
            let start = Instant::now();
            for i in 0..k {
                let mut path = record_path(1 + (i * stride) % records as u64);
                path.push(uint_segment(8));
                draft
                    .apply(&[Edit::leaf(path, vec![b'!'; 64])])
                    .expect("apply");
            }
            let applied = start.elapsed();
            let start = Instant::now();
            let net = draft
                .edits(&Bounds {
                    edits: usize::MAX,
                    bytes: usize::MAX,
                    pages: None,
                })
                .expect("net edits");
            let walked = start.elapsed();
            println!(
                "{k} scattered one-cell batches: {:.1} us a batch, {} draft pages held; net \
                 edits {:.1} ms ({} edits, {} items walked); memory {:?} MB",
                applied.as_secs_f64() * 1e6 / k as f64,
                draft.pages(),
                ms(walked),
                net.edits.len(),
                net.walked,
                memory()
            );
        }
    }

    // op73's shape with a savepoint per record: a mark, the record's batch
    // of one cell, the mark dropped (review of #1612, P1-2).
    if op73 == "savepoint" {
        let view = store.view().expect("view");
        let mut draft = Draft::of(&view, id).expect("draft");
        let before = memory();
        let start = Instant::now();
        let mut most = 0;
        for r in 1..=records as u64 {
            let mark = draft.mark();
            let mut path = record_path(r);
            path.push(uint_segment(8));
            draft
                .apply(&[Edit::leaf(path, vec![b'!'; 64])])
                .expect("apply");
            drop(mark);
            most = most.max(draft.pages());
        }
        let applied = start.elapsed();
        let after = memory();
        let start = Instant::now();
        let net = draft
            .edits(&Bounds {
                edits: usize::MAX,
                bytes: usize::MAX,
                pages: None,
            })
            .expect("net edits");
        println!(
            "op73's shape, a savepoint per record, over {records} records: {:.1} s ({:.1} us a \
             record), {} draft pages held at the end, {most} at most; memory {before:?} -> \
             {after:?} MB (resident, peak); net edits {:.0} ms ({} edits)",
            applied.as_secs_f64(),
            applied.as_secs_f64() * 1e6 / records as f64,
            draft.pages(),
            ms(start.elapsed()),
            net.edits.len()
        );
    }
    println!("memory at the end {:?} MB (resident, peak)", memory());
}
