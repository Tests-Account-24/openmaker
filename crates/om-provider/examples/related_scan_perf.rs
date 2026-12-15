//! Synthetic loopback benchmark for issue #1299: relationships the value index
//! cannot answer (or previously could not answer) over 12,000 target rows.
//!
//! Runs an ephemeral in-process `om-server` on verified loopback TLS, with an
//! optional symmetric TCP latency proxy (`--one-way-ms <N>`), and measures:
//! - wall-clock time to the first related field value (via `FileHost` +
//!   `CachedSource` + `NativeProvider::calc_data`, the desktop evaluation loop),
//! - `DownloadList` (op92) batch count and target rows downloaded,
//! - `QueryProgram` (op86) request count.
//!
//! Usage:
//!   cargo run --release -p om-provider --example related_scan_perf --locked
//!   cargo run --release -p om-provider --example related_scan_perf --locked -- --one-way-ms 10

#[path = "../../om-server/tests/fixtures/tasks.rs"]
mod fixture;

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use om_calc::eval::Variables;
use om_calc::Date;
use om_data::host::{
    CachedSource, CalcCancel, CalcData, CalcNeed, FileCalc, FileHost, SessionInfo,
};
use om_data::{Connection, DataProvider};
use om_hbam::slot::uint_segment;
use om_hbam::{serial, OwnedNode, RidList};
use om_protocol::MachineInfo;
use om_provider::{NativeConfig, NativeProvider};
use om_scripts::specs::{SortEntry, SortSpec, SpecField};
use om_scripts::text_node;
use om_server::{HostedFile, Identity, Server, ServerConfig, ServerHandle, ServerIdentity};

use fixture::{ACCOUNT, BODY, COUNT, DUE, KEY, NAME, NOTES, OCCURRENCE, PASSWORD, TABLE};

const FILE: &str = "Perf1299.fmp12";
const TARGET_ROWS: u64 = 12_000;

// Extra fields on Notes (table 0x8002).
const NOTE_NUM: u64 = 3;
const NOTE_DATE: u64 = 4;
const NOTE_UNINDEXED_CALC: u64 = 5;

// Extra field on Tasks (table 0x8001).
const TASK_CALC_NUM: u64 = 20;

// Extra small table for multi-hop hybrid test.
const TAGS: u64 = 0x8003;
const TAGS_OCC: u64 = 0xd0_0050;
const TAG_LABEL: u64 = 1;

// Occurrences of Notes for each scenario.
const OCC_NE_ONE: u64 = 0xd0_0020;
const OCC_NE_MANY: u64 = 0xd0_0021;
const OCC_LT_NUM: u64 = 0xd0_0022;
const OCC_LT_DATE: u64 = 0xd0_0023;
const OCC_NE_TEXT: u64 = 0xd0_0024;
const OCC_CALC_SRC_LT: u64 = 0xd0_0025;
const OCC_UNINDEXED_TARGET: u64 = 0xd0_0026;
const OCC_MIXED_CART_EQ: u64 = 0xd0_0027;
const OCC_HOP1_EQ: u64 = 0xd0_0028;
const OCC_SORTED_CART: u64 = 0xd0_0029;
const OCC_PLAIN_CART: u64 = 0xd0_002a;
const OCC_SORTED_LT: u64 = 0xd0_002b;

// Field for S1 (11,999 rows = 1, 1 row = 2).
const NOTE_GROUP: u64 = 6;
// Field for S9 hop 1 (2 rows match, 11,998 don't).
const NOTE_BUCKET: u64 = 7;

fn put(root: &mut OwnedNode, table: u64, record: u64, field: u64, text: &str) {
    root.put(
        &[
            &uint_segment(table),
            &[5],
            &serial::encode(record),
            &uint_segment(field),
        ],
        text_node(&[], text),
    );
}

fn add_field(
    root: &mut OwnedNode,
    table: u64,
    field: u64,
    name: &str,
    kind: u8,
    data_type: u8,
    options: u32,
) {
    fixture::add_field(root, table, field, name, kind, data_type, 0, options, 0);
}

fn key_string(id: u64) -> Vec<u8> {
    let seg = uint_segment(id);
    let mut out = vec![seg.len() as u8 + 1, seg.len() as u8];
    out.extend(seg);
    out
}

fn add_multi_pred_relationship(
    root: &mut OwnedNode,
    id: u8,
    left: u64,
    right: u64,
    preds: &[(u8, u64, u64)],
    sort_right: Option<SortSpec>,
) {
    let mut definition = key_string(left);
    definition.extend(key_string(right));
    let unsorted = SortSpec {
        keep_sorted: false,
        blanks_last: false,
        fields: Vec::new(),
    };
    let (right_spec, opts) = match sort_right {
        Some(spec) => (spec, om_data::meta::relation_option::SORT_LEFT_TO_RIGHT),
        None => (unsorted.clone(), 0u32),
    };
    definition.extend(right_spec.encode());
    definition.extend(unsorted.encode());
    definition.extend(opts.to_be_bytes());
    root.put(
        &[&[3], &[0xfb], &[5], &[id], &[2]],
        OwnedNode::leaf(Vec::new(), definition),
    );
    for (idx, &(op, lf, rf)) in preds.iter().enumerate() {
        let mut pred = vec![op];
        pred.extend(key_string(lf));
        pred.extend(key_string(rf));
        root.put(
            &[&[3], &[0xfb], &[5], &[id], &[3], &[idx as u8 + 1]],
            OwnedNode::leaf(Vec::new(), pred),
        );
    }
}

fn add_table(root: &mut OwnedNode, table: u64, name: &str) {
    let t = uint_segment(table);
    root.put(&[&[3], &[16], &[5], &t, &[16]], text_node(&[], name));
    root.put(
        &[&[3], &[16], &[5], &t, &[2]],
        OwnedNode::leaf(Vec::new(), vec![0; 16]),
    );
}

fn build_tree() -> OwnedNode {
    const VALUE_INDEXED: u32 = 0x8000_0000;
    const UNSTORED: u32 = 0x2_0000;

    let mut root = fixture::tree(&[], true);
    fixture::add_calculated(&mut root);

    // Extra fields on Notes:
    // - NoteNum (Number, value-indexed): 1..=TARGET_ROWS
    // - NoteDate (Date, value-indexed): 1/1/2000 + (id - 1) days
    // - NoteUnindexedCalc (Text, stored calculation, NOT indexed): "Calc <id>"
    // - NoteGroup (Number, value-indexed): 1 for rows 1..TARGET_ROWS, 2 for TARGET_ROWS
    // - NoteBucket (Number, value-indexed): 1 for rows 1..=2, 99 for rows 3..=TARGET_ROWS
    add_field(&mut root, NOTES, NOTE_NUM, "NoteNum", 1, 2, VALUE_INDEXED);
    add_field(&mut root, NOTES, NOTE_DATE, "NoteDate", 1, 3, VALUE_INDEXED);
    add_field(
        &mut root,
        NOTES,
        NOTE_UNINDEXED_CALC,
        "NoteUnindexedCalc",
        2,
        1,
        0,
    );
    add_field(
        &mut root,
        NOTES,
        NOTE_GROUP,
        "NoteGroup",
        1,
        2,
        VALUE_INDEXED,
    );
    add_field(
        &mut root,
        NOTES,
        NOTE_BUCKET,
        "NoteBucket",
        1,
        2,
        VALUE_INDEXED,
    );
    fixture::set_field_options(&mut root, NOTES, BODY, VALUE_INDEXED);

    // Unstored calculation source key on Tasks: CalcNum = Count + 11996 (Count=3 -> 11999).
    add_field(&mut root, TABLE, TASK_CALC_NUM, "CalcNum", 2, 2, UNSTORED);
    let mut names = fixture::calculated_names();
    names.add_field(TABLE, TASK_CALC_NUM, "CalcNum");
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, OCCURRENCE),
        TASK_CALC_NUM,
        5,
        "Count + 11996",
    );

    // Parent record 1:
    // Name = "Write tests", Count = 3, Due = 11/10/2032 (day after row 11900).
    // Let's put explicit values on Tasks records 1, 2, 3 for clean scenarios:
    // Record 1: Name = "Write tests", Count = 1, Due = "8/3/2032" (1/1/2000 + 11900 days)
    // Record 2: Name = "Calc 5", Count = 11999
    // Record 3: Name = "Write tests", Count = 3 (so CalcNum = 11999)
    let base_day = Date::from_ymd(2000, 1, 1).unwrap().day_number();
    let cutoff_date = Date::from_day(base_day + (TARGET_ROWS as i64 - 101)).unwrap();
    let (cy, cm, cd) = cutoff_date.ymd();
    let cutoff_str = format!("{cm}/{cd}/{cy}");

    put(&mut root, TABLE, 1, NAME, "Write tests");
    put(&mut root, TABLE, 1, COUNT, "1");
    put(&mut root, TABLE, 1, DUE, &cutoff_str);

    put(&mut root, TABLE, 2, NAME, "Calc 5");
    put(&mut root, TABLE, 2, COUNT, &(TARGET_ROWS - 1).to_string());

    put(&mut root, TABLE, 3, NAME, "Write tests");
    put(&mut root, TABLE, 3, COUNT, "3");
    let tasks: RidList = (1..=3).collect();
    root.put(&[&uint_segment(TABLE), &[0x0d]], tasks.to_node(Vec::new()));

    // Populate TARGET_ROWS notes.
    for id in 1..=TARGET_ROWS {
        let body = if id == 1 {
            "Write tests".to_string()
        } else {
            format!("Note {id}")
        };
        put(&mut root, NOTES, id, BODY, &body);
        put(&mut root, NOTES, id, NOTE_NUM, &id.to_string());
        let d = Date::from_day(base_day + (id as i64 - 1)).unwrap();
        let (y, m, day) = d.ymd();
        put(&mut root, NOTES, id, NOTE_DATE, &format!("{m}/{day}/{y}"));
        put(
            &mut root,
            NOTES,
            id,
            NOTE_UNINDEXED_CALC,
            &format!("Calc {id}"),
        );
        let group = if id == TARGET_ROWS { "2" } else { "1" };
        put(&mut root, NOTES, id, NOTE_GROUP, group);
        let bucket = if id <= 2 { "1" } else { "99" };
        put(&mut root, NOTES, id, NOTE_BUCKET, bucket);
    }
    let notes: RidList = (1..=TARGET_ROWS).collect();
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));

    // Small Tags table (20 rows) for multi-hop hybrid test.
    add_table(&mut root, TAGS, "Tags");
    add_field(&mut root, TAGS, TAG_LABEL, "Label", 1, 1, 0);
    for id in 1..=20u64 {
        put(&mut root, TAGS, id, TAG_LABEL, &format!("Note {id}"));
    }
    let tags: RidList = (1..=20).collect();
    root.put(&[&uint_segment(TAGS), &[0x0d]], tags.to_node(Vec::new()));

    // Occurrences & relationships.
    for (occ, label, table) in [
        (OCC_NE_ONE, "NotesNeOne", NOTES),
        (OCC_NE_MANY, "NotesNeMany", NOTES),
        (OCC_LT_NUM, "NotesLtNum", NOTES),
        (OCC_LT_DATE, "NotesLtDate", NOTES),
        (OCC_NE_TEXT, "NotesNeText", NOTES),
        (OCC_CALC_SRC_LT, "NotesCalcSrcLt", NOTES),
        (OCC_UNINDEXED_TARGET, "NotesUnindexedTarget", NOTES),
        (OCC_MIXED_CART_EQ, "NotesMixedCartEq", NOTES),
        (OCC_HOP1_EQ, "NotesHop1Eq", NOTES),
        (TAGS_OCC, "TagsAfterHop1", TAGS),
        (OCC_SORTED_CART, "NotesSortedCart", NOTES),
        (OCC_PLAIN_CART, "NotesPlainCart", NOTES),
        (OCC_SORTED_LT, "NotesSortedLt", NOTES),
    ] {
        fixture::add_occurrence(&mut root, occ, label, table);
    }

    // 10: S1 — Count ≠ NoteGroup (1 match: row 12000)
    fixture::add_relationship(
        &mut root,
        10,
        (OCCURRENCE, COUNT),
        1,
        (OCC_NE_ONE, NOTE_GROUP),
    );
    // 11: S2 — Count ≠ NoteNum (11,999 matches: rows 2..=12000)
    fixture::add_relationship(
        &mut root,
        11,
        (OCCURRENCE, COUNT),
        1,
        (OCC_NE_MANY, NOTE_NUM),
    );
    // 12: S3 — Count < NoteNum (on record 2 where Count=11999: 1 match, row 12000)
    fixture::add_relationship(
        &mut root,
        12,
        (OCCURRENCE, COUNT),
        2,
        (OCC_LT_NUM, NOTE_NUM),
    );
    // 13: S4 — Due < NoteDate (100 matches: rows 11901..=12000)
    fixture::add_relationship(
        &mut root,
        13,
        (OCCURRENCE, DUE),
        2,
        (OCC_LT_DATE, NOTE_DATE),
    );
    // 14: S5 — Name ≠ Body (Text ≠, 11,999 matches, first match is row 2)
    fixture::add_relationship(&mut root, 14, (OCCURRENCE, NAME), 1, (OCC_NE_TEXT, BODY));
    // 15: S6 — CalcNum < NoteNum (unstored calc source key, on record 3 where CalcNum=11999: 1 match)
    fixture::add_relationship(
        &mut root,
        15,
        (OCCURRENCE, TASK_CALC_NUM),
        2,
        (OCC_CALC_SRC_LT, NOTE_NUM),
    );
    // 16: S7 — Name = NoteUnindexedCalc (unindexed stored calc target, on record 2 where Name="Calc 5": match at row 5)
    fixture::add_relationship(
        &mut root,
        16,
        (OCCURRENCE, NAME),
        0,
        (OCC_UNINDEXED_TARGET, NOTE_UNINDEXED_CALC),
    );
    // 17: S8 — Mixed × + = (Name × Body AND Count = NoteNum, 1 match)
    add_multi_pred_relationship(
        &mut root,
        17,
        OCCURRENCE,
        OCC_MIXED_CART_EQ,
        &[(6, NAME, BODY), (0, COUNT, NOTE_NUM)],
        None,
    );
    // 18 & 19: S9 — Multi-hop: Tasks::Count = Notes::NoteBucket (2 rows) -> Notes::Body ≠ Tags::Label (20 rows)
    fixture::add_relationship(
        &mut root,
        18,
        (OCCURRENCE, COUNT),
        0,
        (OCC_HOP1_EQ, NOTE_BUCKET),
    );
    fixture::add_relationship(&mut root, 19, (OCC_HOP1_EQ, BODY), 1, (TAGS_OCC, TAG_LABEL));
    // 20: S10a — Sorted × (Count × NoteNum, sorted descending by NoteNum)
    let sort_desc = SortSpec {
        keep_sorted: true,
        blanks_last: false,
        fields: vec![SortEntry {
            field: SpecField {
                occurrence: Some(OCC_SORTED_CART),
                field: NOTE_NUM,
                repetition: 1,
            },
            summary: None,
            value_list: None,
            descending: true,
            locale: 0,
        }],
    };
    add_multi_pred_relationship(
        &mut root,
        20,
        OCCURRENCE,
        OCC_SORTED_CART,
        &[(6, COUNT, NOTE_NUM)],
        Some(sort_desc),
    );
    // 21: S10b — Plain × (for eager CalcNeed::Related test during calc_data_without_scans)
    fixture::add_relationship(
        &mut root,
        21,
        (OCCURRENCE, COUNT),
        6,
        (OCC_PLAIN_CART, NOTE_NUM),
    );
    // 22: S11 — Sorted < (Due < NoteDate, 100 matches: rows 11901..=12000, sorted descending by NoteNum)
    let sort_lt_desc = SortSpec {
        keep_sorted: true,
        blanks_last: false,
        fields: vec![SortEntry {
            field: SpecField {
                occurrence: Some(OCC_SORTED_LT),
                field: NOTE_NUM,
                repetition: 1,
            },
            summary: None,
            value_list: None,
            descending: true,
            locale: 0,
        }],
    };
    add_multi_pred_relationship(
        &mut root,
        22,
        OCCURRENCE,
        OCC_SORTED_LT,
        &[(2, DUE, NOTE_DATE)],
        Some(sort_lt_desc),
    );

    let _ = KEY;
    root
}

struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> Self {
        let base = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("target"));
        let dir = base.join(format!("perf-1299-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create perf scratch dir");
        Self(dir)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Optional symmetric TCP latency proxy (adds `one_way_ms` on each read burst
/// in both directions, matching a 2 * one_way_ms RTT network).
struct DelayProxy {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl DelayProxy {
    fn start(target_port: u16, one_way_ms: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_accept = Arc::clone(&stop);
        let delay = Duration::from_millis(one_way_ms);
        std::thread::spawn(move || {
            while !stop_accept.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(server) = TcpStream::connect(("127.0.0.1", target_port)) else {
                            continue;
                        };
                        let _ = client.set_nodelay(true);
                        let _ = server.set_nodelay(true);
                        let (c_r, c_w) = (client.try_clone().unwrap(), client);
                        let (s_r, s_w) = (server.try_clone().unwrap(), server);
                        let pipe = move |mut from: TcpStream, mut to: TcpStream| {
                            let mut buf = [0u8; 65536];
                            loop {
                                match from.read(&mut buf) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        if !delay.is_zero() {
                                            std::thread::sleep(delay);
                                        }
                                        if to.write_all(&buf[..n]).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        };
                        std::thread::spawn(move || pipe(c_r, s_w));
                        std::thread::spawn(move || pipe(s_r, c_w));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, stop }
    }
}

impl Drop for DelayProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Default, Clone, Copy)]
struct WireStats {
    total_performs: usize,
    op82_pings: usize,
    op92_batches: usize,
    target_rows: usize,
    op86_queries: usize,
    op90_lists: usize,
}

fn giop_messages(mut rest: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let (_, length) = om_giop::parse_header(rest).ok()?;
        let (message, after) = rest.split_at_checked(length)?;
        rest = after;
        Some(message)
    })
}

fn read_wire_stats(record_dir: &std::path::Path, target_table: u64) -> WireStats {
    let mut stats = WireStats::default();
    let Ok(entries) = std::fs::read_dir(record_dir) else {
        return stats;
    };
    let target_seg = uint_segment(target_table);
    for entry in entries.flatten() {
        let Ok(bytes) = std::fs::read(entry.path().join("c2s.bin")) else {
            continue;
        };
        for message in giop_messages(&bytes) {
            let Ok(request) = om_giop::Request::parse(message) else {
                continue;
            };
            if request.operation != b"Perform" {
                continue;
            }
            let Some(perform) = om_protocol::parse_perform_request(request.body) else {
                continue;
            };
            let txn = perform.transaction;
            stats.total_performs += 1;
            match txn.first().copied() {
                Some(op) if op == om_protocol::Opcode::HostTimeStamp as u8 => {
                    stats.op82_pings += 1;
                }
                Some(op) if op == om_protocol::Opcode::DownloadList as u8 => {
                    if let Ok(dl) = om_protocol::parse_download_list_request(txn) {
                        if let [table, records] = dl.key_path.as_slice() {
                            if table == &target_seg && records == &[5] {
                                stats.op92_batches += 1;
                                if let Ok(keys) = om_protocol::key_list_keys(&dl.payload) {
                                    stats.target_rows += keys.len();
                                }
                            }
                        }
                    }
                }
                Some(op) if op == om_protocol::Opcode::QueryProgram as u8 => {
                    stats.op86_queries += 1;
                }
                Some(op) if op == om_protocol::Opcode::DownloadWithLock as u8 => {
                    if let Ok(dl) = om_protocol::parse_download_request(txn) {
                        if dl.key_path == [target_seg.clone(), vec![0x0d]] {
                            stats.op90_lists += 1;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    stats
}

fn diff(after: WireStats, before: WireStats) -> WireStats {
    WireStats {
        total_performs: after.total_performs - before.total_performs,
        op82_pings: after.op82_pings - before.op82_pings,
        op92_batches: after.op92_batches - before.op92_batches,
        target_rows: after.target_rows - before.target_rows,
        op86_queries: after.op86_queries - before.op86_queries,
        op90_lists: after.op90_lists - before.op90_lists,
    }
}

fn open_provider(port: u16, ca_pem: &[u8]) -> NativeProvider {
    let client = rcgen::generate_simple_self_signed(vec!["OpenMaker".into()]).unwrap();
    let mut provider = NativeProvider::new(NativeConfig {
        client_cert_pem: client.cert.pem().into_bytes(),
        client_key_pem: client.key_pair.serialize_pem().into_bytes(),
        additional_ca_pem: ca_pem.to_vec(),
        callback_host: "127.0.0.1".into(),
        machine: MachineInfo::default(),
    });
    provider
        .open(&Connection {
            host: "127.0.0.1".into(),
            port,
            file: FILE.into(),
            account: ACCOUNT.into(),
            password: PASSWORD.into(),
        })
        .unwrap();
    provider
}

/// Evaluate `target_occ::target_field` on `parent_record` through the exact
/// `CachedSource` + `FileHost` + `NativeProvider::calc_data` loop used by the
/// desktop window, returning the displayed value and elapsed duration.
fn eval_first_related_value(
    provider: &mut NativeProvider,
    parent_record: u64,
    target_occ: u64,
    target_field: u64,
) -> (String, Duration) {
    let schema = provider.calc_schema().unwrap().unwrap();
    let cache = RefCell::new(CalcData::default());
    let today = Date::from_ymd(2026, 10, 29).unwrap();
    let session = SessionInfo {
        file_name: "Perf1299".into(),
        ..SessionInfo::default()
    };
    let start = Instant::now();
    let mut value_text = String::new();
    for _pass in 0..8 {
        let source = CachedSource::new(&cache);
        let (mut locals, mut globals) = (Variables::new(), Variables::new());
        let mut host = FileHost::new(
            FileCalc::new(&schema, &source, today),
            &session,
            &mut locals,
            &mut globals,
        );
        // Read related field: target_occ::target_field from OCCURRENCE on parent_record.
        let expr = om_formula::Expr::Field(om_formula::Field::new(target_occ, target_field, true));
        let res = om_calc::eval::evaluate(
            &expr,
            &mut host,
            &om_calc::eval::Context::record(OCCURRENCE, parent_record),
        );
        let missing = source.missing();
        if missing.is_empty() {
            let cx = om_calc::Ctx::new(&schema.locale, today);
            value_text = res.value.to_text(&cx).into_string();
            break;
        }
        let data = provider.calc_data(&missing).unwrap();
        cache.borrow_mut().merge(data);
    }
    (value_text, start.elapsed())
}

fn warmup_indexes(provider: &mut NativeProvider) {
    let warm = [
        (NOTES, BODY, "Write tests"),
        (NOTES, NOTE_NUM, "1"),
        (NOTES, NOTE_DATE, "1/1/2000"),
        (NOTES, NOTE_GROUP, "1"),
        (NOTES, NOTE_BUCKET, "1"),
    ];
    let needs: Vec<CalcNeed> = warm
        .iter()
        .map(|&(table, field, text)| CalcNeed::Lookup {
            table,
            field,
            text: text.into(),
        })
        .collect();
    provider.calc_data(&needs).unwrap();
}

fn main() {
    let mut one_way_ms = 0u64;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--one-way-ms" {
            one_way_ms = args
                .next()
                .expect("value for --one-way-ms")
                .parse()
                .unwrap();
        }
    }

    let work = WorkDir::new();
    let fmp_path = work.0.join(FILE);
    let record_dir = work.0.join("captures");
    std::fs::create_dir_all(&record_dir).unwrap();

    let tree = build_tree();
    fixture::write_tree(&fmp_path, &tree);

    let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let ca_pem = generated.cert.pem().into_bytes();
    let identity =
        Identity::from_pem(&ca_pem, generated.key_pair.serialize_pem().as_bytes()).unwrap();
    let config = ServerConfig {
        identity: ServerIdentity {
            name: "perf-1299".into(),
            version_string: "OpenMaker perf".into(),
            server_id: "0123456789abcdef0123456789abcdef".into(),
            web_service_settings: String::new(),
        },
        files: vec![HostedFile {
            name: FILE.into(),
            path: fmp_path,
        }],
        insecure_files: false,
        record_dir: Some(record_dir.clone()),
    };
    let server = Server::bind("127.0.0.1:0", config, identity).unwrap();
    let server_port = server.local_addr().unwrap().port();
    let _handle: ServerHandle = server.handle().unwrap();
    std::thread::spawn(move || server.serve());

    // Warm value indexes on the server using a direct connection first.
    {
        let mut warm = open_provider(server_port, &ca_pem);
        warmup_indexes(&mut warm);
    }

    let _proxy = (one_way_ms > 0).then(|| DelayProxy::start(server_port, one_way_ms));
    let connect_port = _proxy.as_ref().map_or(server_port, |p| p.port);

    println!(
        "=== Issue #1299 / #1714 loopback probe ({TARGET_ROWS} target rows, one-way delay {one_way_ms} ms) ==="
    );
    println!(
        "{:<42} {:>9} {:>5} {:>5} {:>6} {:>7} {:>6} {:>6}  result",
        "Scenario", "ms", "reqs", "op82", "op92", "rows", "op86", "op90"
    );

    // 1..9: first-related-value scenarios (each on a fresh provider so caches are cold).
    let first_value_cases: Vec<(&str, u64, u64, u64, u64, &str)> = vec![
        (
            "S1: num ≠ (1/12k match) [first val]",
            1,
            OCC_NE_ONE,
            BODY,
            NOTES,
            "Note 12000",
        ),
        (
            "S2: num ≠ (11999/12k match) [first val]",
            1,
            OCC_NE_MANY,
            BODY,
            NOTES,
            "Note 2",
        ),
        (
            "S3: num < (1/12k match) [first val]",
            2,
            OCC_LT_NUM,
            BODY,
            NOTES,
            "Note 12000",
        ),
        (
            "S4: date < (100/12k match) [first val]",
            1,
            OCC_LT_DATE,
            BODY,
            NOTES,
            "Note 11901",
        ),
        (
            "S5: text ≠ (11999/12k match) [first val]",
            1,
            OCC_NE_TEXT,
            BODY,
            NOTES,
            "Note 2",
        ),
        (
            "S6: calc src < num (1/12k) [first val]",
            3,
            OCC_CALC_SRC_LT,
            BODY,
            NOTES,
            "Note 12000",
        ),
        (
            "S7: unindexed calc target [first val]",
            2,
            OCC_UNINDEXED_TARGET,
            BODY,
            NOTES,
            "Note 5",
        ),
        (
            "S8: mixed × + = (1/12k) [first val]",
            1,
            OCC_MIXED_CART_EQ,
            BODY,
            NOTES,
            "Write tests",
        ),
        (
            "S9: 2-hop (= 12k->2, then ≠ 20)",
            1,
            TAGS_OCC,
            TAG_LABEL,
            NOTES,
            "Note 1",
        ),
        (
            "S10b: plain × [first val]",
            1,
            OCC_PLAIN_CART,
            BODY,
            NOTES,
            "Write tests",
        ),
        (
            "S11: sorted < (100/12k) [first val]",
            1,
            OCC_SORTED_LT,
            BODY,
            NOTES,
            "Note 12000",
        ),
    ];

    for (name, parent, occ, field, counted_table, expected) in &first_value_cases {
        let mut provider = open_provider(connect_port, &ca_pem);
        provider.calc_schema().unwrap();
        // Preload the source row into provider.calc.page (matching desktop browsing
        // and #1714's hosted benchmark where schema and source row are already loaded).
        provider
            .calc_data(&[CalcNeed::Record {
                table: TABLE,
                record: *parent,
            }])
            .unwrap();
        let before = read_wire_stats(&record_dir, *counted_table);
        let (val, elapsed) = eval_first_related_value(&mut provider, *parent, *occ, *field);
        let after = read_wire_stats(&record_dir, *counted_table);
        let d = diff(after, before);
        assert_eq!(val, *expected, "{name}: got {val:?}, expected {expected:?}");
        println!(
            "{:<42} {:>9.2} {:>5} {:>5} {:>6} {:>7} {:>6} {:>6}  {val}",
            name,
            elapsed.as_secs_f64() * 1000.0,
            d.total_performs,
            d.op82_pings,
            d.op92_batches,
            d.target_rows,
            d.op86_queries,
            d.op90_lists,
        );
    }

    // RelatedIds (portal / Count) scenarios on indexed range & inequality & mixed ×.
    let ids_cases: Vec<(&str, u64, u64, usize)> = vec![
        ("S1-ids: num ≠ (1/12k) [RelatedIds]", 1, OCC_NE_ONE, 1),
        (
            "S2-ids: num ≠ (11999/12k) [RelatedIds]",
            1,
            OCC_NE_MANY,
            11_999,
        ),
        ("S3-ids: num < (1/12k) [RelatedIds]", 2, OCC_LT_NUM, 1),
        ("S4-ids: date < (100/12k) [RelatedIds]", 1, OCC_LT_DATE, 100),
        (
            "S6-ids: calc src < num (1/12k) [Ids]",
            3,
            OCC_CALC_SRC_LT,
            1,
        ),
        ("S8-ids: mixed × + = (1/12k) [Ids]", 1, OCC_MIXED_CART_EQ, 1),
        ("S9-ids: 2-hop (= 12k->2, ≠ 20) [Ids]", 1, TAGS_OCC, 20),
        ("S10b-ids: plain × [RelatedIds]", 1, OCC_PLAIN_CART, 12_000),
        ("S11-ids: sorted < (100/12k) [Ids]", 1, OCC_SORTED_LT, 100),
    ];

    for (name, parent, occ, expected_len) in &ids_cases {
        let mut provider = open_provider(connect_port, &ca_pem);
        provider.calc_schema().unwrap();
        provider
            .calc_data(&[CalcNeed::Record {
                table: TABLE,
                record: *parent,
            }])
            .unwrap();
        let before = read_wire_stats(&record_dir, NOTES);
        let start = Instant::now();
        let ans = provider
            .calc_data(&[CalcNeed::RelatedIds {
                from: OCCURRENCE,
                record: *parent,
                to: *occ,
            }])
            .unwrap();
        let elapsed = start.elapsed();
        let after = read_wire_stats(&record_dir, NOTES);
        let d = diff(after, before);
        let len = ans.related_ids[&(OCCURRENCE, *parent, *occ)].len();
        assert_eq!(len, *expected_len, "{name}: len {len} != {expected_len}");
        println!(
            "{:<42} {:>9.2} {:>5} {:>5} {:>6} {:>7} {:>6} {:>6}  {len} ids",
            name,
            elapsed.as_secs_f64() * 1000.0,
            d.total_performs,
            d.op82_pings,
            d.op92_batches,
            d.target_rows,
            d.op86_queries,
            d.op90_lists,
        );
    }

    // S11 deferral + follow-up calc_data (measuring op86 carry across deferral).
    {
        let mut provider = open_provider(connect_port, &ca_pem);
        provider.calc_schema().unwrap();
        provider
            .calc_data(&[CalcNeed::Record {
                table: TABLE,
                record: 1,
            }])
            .unwrap();
        let need = CalcNeed::RelatedIds {
            from: OCCURRENCE,
            record: 1,
            to: OCC_SORTED_LT,
        };
        let before = read_wire_stats(&record_dir, NOTES);
        let start = Instant::now();
        let step1 = provider
            .calc_data_without_scans(std::slice::from_ref(&need), &CalcCancel::default())
            .unwrap();
        assert!(!step1.deferred.is_empty(), "S11 should defer at 100 rows");
        let step2 = provider.calc_data(std::slice::from_ref(&need)).unwrap();
        let elapsed = start.elapsed();
        let after = read_wire_stats(&record_dir, NOTES);
        let d = diff(after, before);
        let len = step2.related_ids[&(OCCURRENCE, 1, OCC_SORTED_LT)].len();
        assert_eq!(len, 100);
        println!(
            "{:<42} {:>9.2} {:>5} {:>5} {:>6} {:>7} {:>6} {:>6}  {len} ids (defer+finish)",
            "S11-defer: sorted < (without_scans+calc)",
            elapsed.as_secs_f64() * 1000.0,
            d.total_performs,
            d.op82_pings,
            d.op92_batches,
            d.target_rows,
            d.op86_queries,
            d.op90_lists,
        );
    }

    // S10: Sorted × and eager Related over × during calc_data_without_scans.
    let without_scans_cases: Vec<(&str, CalcNeed)> = vec![
        (
            "S10a: sorted × [without_scans]",
            CalcNeed::RelatedIds {
                from: OCCURRENCE,
                record: 1,
                to: OCC_SORTED_CART,
            },
        ),
        (
            "S10b: eager Related × [without_scans]",
            CalcNeed::Related {
                from: OCCURRENCE,
                record: 1,
                to: OCC_PLAIN_CART,
            },
        ),
    ];

    for (name, need) in &without_scans_cases {
        let mut provider = open_provider(connect_port, &ca_pem);
        provider.calc_schema().unwrap();
        let before = read_wire_stats(&record_dir, NOTES);
        let start = Instant::now();
        let ans = provider
            .calc_data_without_scans(std::slice::from_ref(need), &CalcCancel::default())
            .unwrap();
        let elapsed = start.elapsed();
        let after = read_wire_stats(&record_dir, NOTES);
        let d = diff(after, before);
        let status = if !ans.deferred.is_empty() {
            "deferred"
        } else {
            "downloaded"
        };
        println!(
            "{:<42} {:>9.2} {:>5} {:>5} {:>6} {:>7} {:>6} {:>6}  {status}",
            name,
            elapsed.as_secs_f64() * 1000.0,
            d.total_performs,
            d.op82_pings,
            d.op92_batches,
            d.target_rows,
            d.op86_queries,
            d.op90_lists,
        );
    }
}
