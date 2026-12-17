//! Synthetic loopback request counts and cache-coherence checks for lazy
//! related sets. No native files or external services are involved.
#[path = "../../om-server/tests/fixtures/tasks.rs"]
mod fixture;
#[path = "common/related.rs"]
mod related;

use fixture::{BODY, NAME, NOTES, NOTES_LAYOUT, NOTES_OCCURRENCE, OCCURRENCE, SETTING, TABLE};
use om_data::host::{CalcCancel, CalcData, CalcNeed};
use om_data::{DataProvider, FieldChanges};
use om_hbam::{serial, slot::uint_segment, OwnedNode};
use related::Host;

const FILE: &str = "Lazy.fmp12";
const ALL: u64 = 0xd0_0040;
const REMOTE: u64 = 0xd0_0041;

fn put(root: &mut OwnedNode, table: u64, record: u64, field: u64, text: &str) {
    root.put(
        &[
            &uint_segment(table),
            &[5],
            &serial::encode(record),
            &uint_segment(field),
        ],
        om_scripts::text_node(&[], text),
    );
}

fn need(record: u64, to: u64) -> CalcNeed {
    CalcNeed::RelatedIds {
        from: OCCURRENCE,
        record,
        to,
    }
}

/// No related records, as an expected list of ids: typed, so that the
/// comparison does not depend on which `PartialEq` impls the build links.
const NO_IDS: [u64; 0] = [];

fn ids(data: &CalcData, record: u64, to: u64) -> Vec<u64> {
    data.related_ids[&(OCCURRENCE, record, to)].to_vec()
}

fn changes(field: &str, text: &str) -> FieldChanges {
    [(field.into(), Some(text.into()))].into()
}

/// Seed Notes::Body's value index `[T, 01, F, 00, key]`, one note per key,
/// and its counts, entries then distinct keys (query-program.md 7.1).
fn body_index(root: &mut OwnedNode, entries: &[(&[u8], u64)]) {
    let (table, field) = (uint_segment(NOTES), uint_segment(BODY));
    for (key, note) in entries {
        let ids: om_hbam::RidList = [*note].into_iter().collect();
        root.put(&[&table, &[1], &field, &[0], key], ids.to_node(Vec::new()));
    }
    let count = (entries.len() as u64).to_be_bytes();
    root.put(
        &[&table, &[1], &field, &[0x10]],
        OwnedNode::leaf(Vec::new(), [count, count].concat()),
    );
}

fn matching(field: u64) -> OwnedNode {
    let mut root = fixture::tree(&[], true);
    put(&mut root, NOTES, 1, BODY, "Write tests");
    fixture::set_field_options(&mut root, NOTES, BODY, 0x8000_0000);
    fixture::add_relationship(
        &mut root,
        9,
        (OCCURRENCE, field),
        0,
        (NOTES_OCCURRENCE, BODY),
    );
    root
}

#[test]
fn cartesian_ids_then_visible_batches_avoid_offscreen_bodies_and_reuse_rows() {
    let mut root = fixture::tree(&[], true);
    fixture::add_tasks(&mut root, 3..=1000);
    fixture::add_occurrence(&mut root, ALL, "All Tasks", TABLE);
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, NAME), 6, (ALL, NAME));
    let host = Host::new("s4-cartesian", vec![(FILE, root)]);
    let mut lazy = host.open(FILE);
    lazy.calc_schema().unwrap();
    let before = host.captures.row_downloads().len();
    let answer = lazy.calc_data(&[need(1, ALL)]).unwrap();
    assert_eq!(ids(&answer, 1, ALL), (1..=1000).collect::<Vec<_>>());
    assert!(answer.records.is_empty());
    assert!(answer.has(&need(1, ALL)));
    assert!(!answer.has(&CalcNeed::Related {
        from: OCCURRENCE,
        record: 1,
        to: ALL
    }));
    assert_eq!(host.captures.row_downloads().len(), before);
    let rows = |records: &[u64]| {
        records
            .iter()
            .map(|&record| CalcNeed::Record {
                table: TABLE,
                record,
            })
            .collect::<Vec<_>>()
    };
    lazy.calc_data(&rows(&[10, 11])).unwrap();
    assert_eq!(
        host.captures.row_downloads()[before..],
        [(FILE.into(), TABLE, 2)]
    );
    lazy.calc_data(&rows(&[11, 12])).unwrap();
    let after = host.captures.row_downloads().len();
    assert_eq!(
        host.captures.row_downloads()[before..],
        [(FILE.into(), TABLE, 1), (FILE.into(), TABLE, 2)]
    );
    lazy.calc_data(&[need(1, ALL)]).unwrap();
    lazy.calc_data(&rows(&[10, 11, 12])).unwrap();
    assert_eq!(
        host.captures.row_downloads().len(),
        after,
        "both IDs and rows survive later batches"
    );

    // Differential control: the old public need still brings every body.
    let mut eager = host.open(FILE);
    let legacy = CalcNeed::Related {
        from: OCCURRENCE,
        record: 1,
        to: ALL,
    };
    let answer = eager.calc_data(std::slice::from_ref(&legacy)).unwrap();
    assert!(answer.has(&legacy));
    assert_eq!(answer.records.len(), 1000);
    let downloads = host.captures.row_downloads();
    let eager_rows: usize = downloads.iter().map(|(_, _, n)| n).sum::<usize>() - 3;
    assert_eq!(eager_rows, 1000);
    println!("S4 Cartesian: IDs 0 bodies; lazy 2 visible batches / 3 bodies; eager {} batches / {eager_rows} bodies", downloads.len() - after);
    let generation = lazy.calc_data(&[need(1, ALL)]).unwrap().generation;
    lazy.use_window(2);
    assert_eq!(
        lazy.calc_data(&[need(1, ALL)]).unwrap().generation,
        generation,
        "switching found-set context must not invalidate another window's data generation"
    );
    lazy.use_window(1);
    assert_eq!(lazy.calc_data(&rows(&[12])).unwrap().generation, generation);
}

#[test]
fn indexed_then_cartesian_reuses_candidates_and_lookups_between_parents() {
    let mut root = fixture::tree(&[], true);
    fixture::add_tasks(&mut root, 3..=1000);
    put(&mut root, TABLE, 2, NAME, "Write tests");
    put(&mut root, NOTES, 1, BODY, "Write tests");
    fixture::set_field_options(&mut root, NOTES, BODY, 0x8000_0000);
    fixture::add_occurrence(&mut root, ALL, "All Tasks", TABLE);
    fixture::add_relationship(
        &mut root,
        9,
        (OCCURRENCE, NAME),
        0,
        (NOTES_OCCURRENCE, BODY),
    );
    fixture::add_relationship(&mut root, 10, (NOTES_OCCURRENCE, BODY), 6, (ALL, NAME));
    for warm in [false, true] {
        let host = Host::new(
            if warm {
                "s4-mixed-warm"
            } else {
                "s4-mixed-cold"
            },
            vec![(FILE, root.clone())],
        );
        let mut provider = host.open(FILE);
        if warm {
            let cold = provider
                .calc_data(&[CalcNeed::Lookup {
                    table: NOTES,
                    field: BODY,
                    text: "Write tests".into(),
                }])
                .unwrap();
            assert!(cold.lookups.values().all(Option::is_none));
        }
        let first = provider.calc_data(&[need(1, ALL)]).unwrap();
        assert_eq!(ids(&first, 1, ALL).len(), 1000);
        let finds = host
            .captures
            .transactions()
            .iter()
            .filter(|(_, t)| t[0] == 86)
            .count();
        assert!(finds > 0);
        provider
            .calc_data(&[CalcNeed::Record {
                table: TABLE,
                record: 100,
            }])
            .unwrap();
        let second = provider.calc_data(&[need(2, ALL)]).unwrap();
        assert_eq!(ids(&first, 1, ALL), ids(&second, 2, ALL));
        provider
            .calc_data(&[CalcNeed::Record {
                table: TABLE,
                record: 101,
            }])
            .unwrap();
        assert_eq!(
            host.captures
                .transactions()
                .iter()
                .filter(|(_, t)| t[0] == 86)
                .count(),
            if warm { finds } else { finds + 1 },
            "successful lookup data is reused; an unavailable cold index is retried"
        );
        assert_eq!(
            host.captures
                .row_downloads()
                .iter()
                .filter(|(_, table, _)| *table == NOTES)
                .map(|(_, _, n)| n)
                .sum::<usize>(),
            1,
            "the intermediate candidate must not download twice"
        );
        assert_eq!(
            host.captures
                .row_downloads()
                .iter()
                .filter(|(_, table, _)| *table == TABLE)
                .map(|(_, _, n)| n)
                .sum::<usize>(),
            4,
            "two parents and two visible rows, no offscreen final bodies"
        );
        if warm {
            println!("S4 mixed indexed/Cartesian after index warmup: 1 lookup, 1 intermediate body, 2 parent bodies, 2 visible bodies across 4 batches");
        }
    }
}

/// A text key holding characters a find reads as operators (a paper's
/// `50#` weight, a decimal width) is looked up on the value index by its
/// own key, not by scanning the related table (#1068): the order's notes
/// cost one find and their own rows, not all 500 notes. A note another
/// client changes to match, or away from it, shows at the next read.
#[test]
fn a_key_with_find_operators_reads_the_index_not_the_table() {
    // Notes validate Body to at most 10 characters.
    const KEY: &str = "50# 25.5in";
    let mut root = matching(NAME);
    for note in 2..=500 {
        put(&mut root, NOTES, note, BODY, &format!("Stock {note}.0"));
    }
    put(&mut root, NOTES, 7, BODY, KEY);
    // Text `=` ignores case, as the value index does.
    put(&mut root, NOTES, 300, BODY, "50# 25.5IN");
    put(&mut root, NOTES, 301, BODY, "50# 25.50");
    put(&mut root, TABLE, 1, NAME, KEY);
    let notes: om_hbam::RidList = (1..=500).collect();
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
    let host = Host::new("s4-operator-key", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    // The host builds a value index the first time a find needs it.
    provider
        .calc_data(&[CalcNeed::Lookup {
            table: NOTES,
            field: BODY,
            text: "Write tests".into(),
        }])
        .unwrap();
    let finds = || {
        host.captures
            .with_opcode(om_protocol::Opcode::QueryProgram)
            .len()
    };
    let note_rows = || -> usize {
        host.captures
            .row_downloads()
            .iter()
            .filter(|(_, table, _)| *table == NOTES)
            .map(|(_, _, n)| n)
            .sum()
    };
    let (finds_before, rows_before) = (finds(), note_rows());
    let related = ids(
        &provider.calc_data(&[need(1, NOTES_OCCURRENCE)]).unwrap(),
        1,
        NOTES_OCCURRENCE,
    );
    println!(
        "operator key: {} finds, {} note rows downloaded",
        finds() - finds_before,
        note_rows() - rows_before
    );
    assert_eq!(related, [7, 300]);
    assert_eq!(finds() - finds_before, 1);
    assert_eq!(note_rows() - rows_before, 2, "only the candidates' rows");

    let mut other = host.open(FILE);
    other
        .update_record(NOTES_LAYOUT as u32, 7, changes("Body", "Stock 7.0"))
        .unwrap();
    other
        .update_record(NOTES_LAYOUT as u32, 301, changes("Body", "50# 25.5In"))
        .unwrap();
    drop(other);
    assert_eq!(
        ids(
            &provider.calc_data(&[need(1, NOTES_OCCURRENCE)]).unwrap(),
            1,
            NOTES_OCCURRENCE
        ),
        [300, 301]
    );
}

/// The key FileMaker Server writes for `Øre` in a Swedish (41) value index
/// (index-key-vectors.tsv); English keys it as `Ore`.
const SWEDISH_ORE: [u8; 7] = [0x01, 0x14, 0xb0, 0x13, 0xda, 0x12, 0x6b];

/// A write's lookup through a match field indexed in a language whose keys
/// OpenMaker does not build (Swedish, 41) is refused with 3, on every
/// write that fires it, and the stored value is kept
/// ([#2100](https://github.com/OpenMaker-Dev/openmaker/issues/2100)).
/// The index holds note 1's `Øre` under the key FileMaker Server writes in
/// Swedish (index-key-vectors.tsv) and note 2's `Ore` under its own, which
/// English shares with `Øre`. Probed in English, `Øre` finds no note and
/// the no-match value `none` replaces `prior`; scanned in English, `Ore`
/// relates note 1 first and copies its empty Payload over `prior`, where
/// Swedish relates note 2. A key with no line relates nothing in either
/// language, so its write applies the no-match option
/// ([#2204](https://github.com/OpenMaker-Dev/openmaker/issues/2204)).
#[test]
fn a_lookup_through_a_tailored_index_does_not_clear_the_stored_value() {
    use om_data::field_options::{Lookup, NoMatch};
    use om_data::ScriptWrite;
    const COPIED: u64 = 21;
    const PAYLOAD: u64 = 3;
    let mut root = matching(NAME);
    fixture::set_field_language(&mut root, NOTES, BODY, 41);
    fixture::add_field(&mut root, NOTES, PAYLOAD, "Payload", 1, 1, 0, 0, 0);
    let notes: om_hbam::RidList = (1..=2).collect();
    put(&mut root, NOTES, 1, BODY, "Øre");
    put(&mut root, NOTES, 2, BODY, "Ore");
    put(&mut root, NOTES, 2, PAYLOAD, "correct");
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
    let ore = om_collate::text_key("Ore");
    assert_eq!(om_collate::text_key("Øre"), ore);
    body_index(&mut root, &[(&SWEDISH_ORE[..], 1), (&ore[..], 2)]);
    fixture::add_field(&mut root, TABLE, COPIED, "Copied", 1, 1, 0, 0x400, 0);
    let lookup = Lookup {
        from: OCCURRENCE,
        to: NOTES_OCCURRENCE,
        copied: PAYLOAD,
        copy_empty: true,
        no_match: NoMatch::Constant("none".into()),
    };
    let copied = uint_segment(COPIED);
    root.put(
        &[&uint_segment(TABLE), &[3], &[5], &copied, &[8]],
        OwnedNode::leaf([], lookup.encode().unwrap()),
    );
    root.put(
        &[&uint_segment(TABLE), &[3], &[5], &copied, &[0x0b]],
        om_scripts::text_node(&[], "none"),
    );
    put(&mut root, TABLE, 1, NAME, "Øre");
    put(&mut root, TABLE, 1, COPIED, "prior");
    let host = Host::new("s4-tailored-lookup", vec![(FILE, root)]);
    let refused = |path: &str, result: Result<(), om_data::DataError>| {
        let error = result.expect_err(path);
        assert_eq!(error.code, Some(3), "{path}: {}", error.message);
        assert!(
            error.message.contains("Notes::Body"),
            "{path}: {}",
            error.message
        );
    };
    let mut p = host.open(FILE);
    for name in ["Ore", "Øre"] {
        refused(
            "edit",
            p.update_record(1, 1, changes("Name", name)).map(drop),
        );
    }
    refused(
        "New Record",
        p.create_record(1, changes("Name", "Ore")).map(drop),
    );
    let cells: std::collections::BTreeMap<u64, Option<String>> =
        [(NAME, Some("Ore".to_owned()))].into();
    let write = ScriptWrite {
        layout: 1,
        table: None,
        record: Some(1),
        cells: cells.clone(),
        fields: Default::default(),
        typed: Default::default(),
        entered: Default::default(),
        skip_validation: false,
        privilege_set: None,
        record_number: None,
        prepared: None,
        single_field_step: false,
        assignments: None,
        assigned_history: None,
        styled: Default::default(),
    };
    refused("Set Field", p.write_record(&write).map(drop));
    refused(
        "import",
        p.import_record(1, Some(1), &cells, true).map(drop),
    );
    refused("Relookup", p.relookup(1, "Name", &[1], None));
    let page = host.open(FILE).records(1, 0, 10).unwrap();
    let at = |name: &str| page.fields.iter().position(|f| f.name == name).unwrap();
    let task = page.records.iter().find(|r| r.id == 1).unwrap();
    assert_eq!(task.values[at("Copied")].as_deref(), Some("prior"));
    assert_eq!(task.values[at("Name")].as_deref(), Some("Øre"));
    assert_eq!(page.records.len(), 2, "New Record created nothing");

    for name in ["", "\r\n"] {
        p.update_record(1, 1, changes("Copied", "prior")).unwrap();
        p.update_record(1, 1, changes("Name", name))
            .unwrap_or_else(|e| panic!("{name:?}: {}", e.message));
        let page = host.open(FILE).records(1, 0, 10).unwrap();
        let task = page.records.iter().find(|r| r.id == 1).unwrap();
        assert_eq!(
            task.values[at("Copied")].as_deref(),
            Some("none"),
            "{name:?}"
        );
    }
}

/// An indexed relationship's related set is put in creation order, the
/// record ids' order (file-metadata.md 4.3), by sorting what the index
/// gives: neither one record's read nor a batch of records' reads the
/// related table's whole record list (#1100). Each set equals its own
/// match, in ascending id order.
#[test]
fn indexed_related_sets_read_no_record_list() {
    let mut root = matching(NAME);
    for note in 2..=300 {
        put(&mut root, NOTES, note, BODY, &format!("Note {}", note % 7));
    }
    let notes: om_hbam::RidList = (1..=300).collect();
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
    fixture::add_tasks(&mut root, 3..=20);
    for task in 1..=20 {
        put(&mut root, TABLE, task, NAME, &format!("Note {}", task % 7));
    }
    let host = Host::new("s4-no-record-list", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    // The host builds a value index the first time a find needs it.
    provider
        .calc_data(&[CalcNeed::Lookup {
            table: NOTES,
            field: BODY,
            text: "Write tests".into(),
        }])
        .unwrap();
    let lists = || {
        host.captures
            .with_opcode(om_protocol::Opcode::DownloadWithLock)
            .iter()
            .filter(|(_, t)| {
                om_protocol::parse_download_request(t)
                    .is_ok_and(|d| d.key_path == [uint_segment(NOTES), vec![0x0d]])
            })
            .count()
    };
    let expected =
        |task: u64| -> Vec<u64> { (2..=300).filter(|note| note % 7 == task % 7).collect() };
    let before = lists();
    let one = provider.calc_data(&[need(1, NOTES_OCCURRENCE)]).unwrap();
    assert_eq!(ids(&one, 1, NOTES_OCCURRENCE), expected(1));
    let many: Vec<CalcNeed> = (2..=20).map(|task| need(task, NOTES_OCCURRENCE)).collect();
    let batch = provider.calc_data(&many).unwrap();
    for task in 2..=20 {
        assert_eq!(
            ids(&batch, task, NOTES_OCCURRENCE),
            expected(task),
            "task {task}"
        );
    }
    assert_eq!(lists() - before, 0, "Notes' record list was read");
}

/// A window drawn while a script runs on the provider's thread reads
/// without scans (#1245). A related set the index cannot narrow (a `≠`
/// relationship, or a key of two lines) is deferred, and neither a row
/// nor the record list of its table is read for it. So is a set past `×`,
/// whose next hop would read every record between, by the index or by the
/// scan: neither those rows nor the table beyond are read. A set the index
/// answers, and the batch's other needs, are read as before. A key changed
/// to one the index answers is read at once; asked in full, a set scans.
#[test]
fn a_read_without_scans_defers_only_the_sets_that_would_scan() {
    const OTHER: u64 = 0xd0_0042;
    const ALL_TASKS: u64 = 0xd0_0043;
    const FAR_OTHER: u64 = 0xd0_0044;
    const FAR_SAME: u64 = 0xd0_0045;
    let mut root = matching(NAME);
    for note in 2..=300 {
        put(&mut root, NOTES, note, BODY, &format!("Note {note}"));
    }
    let notes: om_hbam::RidList = (1..=300).collect();
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
    fixture::add_tasks(&mut root, 3..=300);
    put(&mut root, TABLE, 2, NAME, "Write tests\nlater");
    fixture::add_occurrence(&mut root, OTHER, "Other notes", NOTES);
    fixture::add_relationship(&mut root, 10, (OCCURRENCE, NAME), 1, (OTHER, BODY));
    fixture::add_occurrence(&mut root, ALL_TASKS, "All tasks", TABLE);
    fixture::add_relationship(&mut root, 11, (OCCURRENCE, NAME), 6, (ALL_TASKS, NAME));
    fixture::add_occurrence(&mut root, FAR_OTHER, "Far other notes", NOTES);
    fixture::add_relationship(&mut root, 12, (ALL_TASKS, NAME), 1, (FAR_OTHER, BODY));
    fixture::add_occurrence(&mut root, FAR_SAME, "Far notes", NOTES);
    fixture::add_relationship(&mut root, 13, (ALL_TASKS, NAME), 0, (FAR_SAME, BODY));
    let host = Host::new("s4-without-scans", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    // The host builds a value index the first time a find needs it.
    provider
        .calc_data(&[CalcNeed::Lookup {
            table: NOTES,
            field: BODY,
            text: "Write tests".into(),
        }])
        .unwrap();
    let rows = |of: u64| -> usize {
        host.captures
            .row_downloads()
            .iter()
            .filter(|(_, table, _)| *table == of)
            .map(|(_, _, n)| n)
            .sum()
    };
    let note_lists = || {
        host.captures
            .with_opcode(om_protocol::Opcode::DownloadWithLock)
            .iter()
            .filter(|(_, t)| {
                om_protocol::parse_download_request(t)
                    .is_ok_and(|d| d.key_path == [uint_segment(NOTES), vec![0x0d]])
            })
            .count()
    };
    let (tasks, notes, lists) = (rows(TABLE), rows(NOTES), note_lists());
    let indexed = need(1, NOTES_OCCURRENCE);
    let deferred = [
        need(1, OTHER),
        need(2, NOTES_OCCURRENCE),
        need(1, FAR_OTHER),
        need(1, FAR_SAME),
    ];
    let record = CalcNeed::Record {
        table: TABLE,
        record: 1,
    };
    let mut needs = vec![indexed.clone(), record.clone()];
    needs.extend(deferred.iter().cloned());
    let answer = provider
        .calc_data_without_scans(&needs, &CalcCancel::default())
        .unwrap();
    assert!(!answer.superseded);
    assert_eq!(ids(&answer, 1, NOTES_OCCURRENCE), [1]);
    assert!(answer.has(&record));
    assert_eq!(answer.deferred, deferred);
    assert!(deferred.iter().all(|need| !answer.has(need)));
    assert!(answer.failures.is_empty());
    assert_eq!(rows(NOTES) - notes, 1, "only the indexed candidate's note");
    assert_eq!(rows(TABLE) - tasks, 2, "only the two parents' tasks");
    assert_eq!(note_lists() - lists, 0, "Notes' record list was read");

    // The script commits a key of one line: the index answers it.
    provider
        .update_record(1, 2, changes("Name", "Write tests"))
        .unwrap();
    let changed = provider
        .calc_data_without_scans(&[need(2, NOTES_OCCURRENCE)], &CalcCancel::default())
        .unwrap();
    assert!(changed.deferred.is_empty());
    assert_eq!(ids(&changed, 2, NOTES_OCCURRENCE), [1]);
    assert_eq!(note_lists() - lists, 0, "Notes' record list was read");

    let scanned = &deferred[0];
    let full = provider.calc_data(std::slice::from_ref(scanned)).unwrap();
    assert!(full.deferred.is_empty());
    assert_eq!(ids(&full, 1, OTHER), (2..=300).collect::<Vec<_>>());
    assert!(rows(NOTES) - notes >= 300, "the scan read every note");
}

/// A record the open transaction deleted is not related, although the
/// host's index still lists it: the record list the page read keeps
/// without it still filters what the index gives (#1100).
#[test]
fn a_record_the_transaction_deleted_is_not_related() {
    let mut root = fixture::tree(&[], true);
    put(&mut root, TABLE, 1, NAME, "Same");
    put(&mut root, TABLE, 2, NAME, "Same");
    fixture::set_field_options(&mut root, TABLE, NAME, 0x8000_0000);
    fixture::add_occurrence(&mut root, ALL, "Same Name", TABLE);
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, NAME), 0, (ALL, NAME));
    let host = Host::new("s4-held-deletion", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    // The host builds a value index the first time a find needs it.
    provider
        .calc_data(&[CalcNeed::Lookup {
            table: TABLE,
            field: NAME,
            text: "Write tests".into(),
        }])
        .unwrap();
    let same =
        |p: &mut om_provider::NativeProvider| ids(&p.calc_data(&[need(1, ALL)]).unwrap(), 1, ALL);
    assert_eq!(same(&mut provider), [1, 2]);
    provider.begin_transaction(Default::default()).unwrap();
    provider.delete_record(fixture::LAYOUT as u32, 2).unwrap();
    provider
        .records_with_summary(fixture::LAYOUT as u32, 0, 25, &[])
        .unwrap();
    assert_eq!(same(&mut provider), [1]);
    provider.revert_transaction().unwrap();
}

/// A Text key relates the records whose match field shares a line with
/// it as that field's value index keys lines (#2044): the scan a key of
/// two lines is read with and the index's lookup of each line agree. Task
/// `A¶B` relates notes `b`, `A¶B` and `C¶a` in English (21); in Unicode raw
/// (2), whose keys are code units, `A¶B` alone.
#[test]
fn a_text_key_relates_the_lines_the_targets_index_language_keys_alike() {
    for (language, related) in [(21, &[2, 3, 4][..]), (2, &[3][..])] {
        let mut root = fixture::tree(&[], true);
        fixture::set_field_options(&mut root, NOTES, BODY, 0x8000_0000);
        fixture::set_field_language(&mut root, NOTES, BODY, language);
        put(&mut root, TABLE, 1, NAME, "A\rB");
        for (note, body) in [(2, "b"), (3, "A\rB"), (4, "C\ra")] {
            put(&mut root, NOTES, note, BODY, body);
        }
        let notes: om_hbam::RidList = (1..=4).collect();
        root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
        fixture::add_relationship(
            &mut root,
            9,
            (OCCURRENCE, NAME),
            0,
            (NOTES_OCCURRENCE, BODY),
        );
        let host = Host::new(&format!("s4-language-{language}"), vec![(FILE, root)]);
        let mut provider = host.open(FILE);
        let lookup = |text: &str| CalcNeed::Lookup {
            table: NOTES,
            field: BODY,
            text: text.into(),
        };
        // The host builds a value index the first time a find needs it.
        provider.calc_data(&[lookup("Z")]).unwrap();
        let answer = provider
            .calc_data(&[need(1, NOTES_OCCURRENCE), lookup("A"), lookup("B")])
            .unwrap();
        assert_eq!(ids(&answer, 1, NOTES_OCCURRENCE), related, "{language}");
        let indexed: std::collections::BTreeSet<u64> = ["A", "B"]
            .into_iter()
            .flat_map(|text| {
                answer.lookups[&(NOTES, BODY, text.into())]
                    .as_deref()
                    .expect("the index answers")
                    .to_vec()
            })
            .collect();
        assert_eq!(Vec::from_iter(indexed), related, "{language}");
    }
}

/// A Text key of separators only has no line, so it relates nothing and
/// the target is not read for it, also when OpenMaker does not build the
/// target index's form (Swedish, 41; #2044): a read without scans answers
/// the set, empty, rather than deferring it as a scan.
#[test]
fn a_key_of_separators_only_relates_nothing_without_reading_the_target() {
    let mut root = matching(NAME);
    fixture::set_field_language(&mut root, NOTES, BODY, 41);
    put(&mut root, TABLE, 1, NAME, "\r\n");
    let host = Host::new("s4-separators-only", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    let answer = provider
        .calc_data_without_scans(&[need(1, NOTES_OCCURRENCE)], &CalcCancel::default())
        .unwrap();
    assert!(answer.deferred.is_empty(), "{:?}", answer.deferred);
    assert!(answer.failures.is_empty(), "{:?}", answer.failures);
    assert_eq!(ids(&answer, 1, NOTES_OCCURRENCE), NO_IDS);
}

/// Records read together relate what each relates read alone when the
/// target's index form is unknown
/// ([#2175](https://github.com/OpenMaker-Dev/openmaker/issues/2175)):
/// Notes::Body is indexed in language 0 and the file's locale record does
/// not decode, so its language, and how its index keys text, are unknown.
/// One record's read scans; a batch must not probe the index in English.
/// The index holds note 1's `Øre` under its Swedish key and note 2's `Ore`
/// under the English key it shares with `Øre`: probed in English, task
/// `Øre` relates note 2 alone, where the scan relates both.
#[test]
fn records_read_together_scan_an_index_whose_language_is_unknown() {
    let mut root = matching(NAME);
    root.put(
        &[&[2], &[13]],
        OwnedNode::leaf(Vec::new(), vec![0, 0, 0, 21]),
    );
    fixture::set_field_language(&mut root, NOTES, BODY, 0);
    put(&mut root, NOTES, 1, BODY, "Øre");
    put(&mut root, NOTES, 2, BODY, "Ore");
    let notes: om_hbam::RidList = (1..=2).collect();
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
    body_index(
        &mut root,
        &[(&SWEDISH_ORE[..], 1), (&om_collate::text_key("Ore")[..], 2)],
    );
    put(&mut root, TABLE, 1, NAME, "Øre");
    put(&mut root, TABLE, 2, NAME, "Ore");
    let host = Host::new("s4-unknown-language", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    let alone: Vec<Vec<u64>> = [1, 2]
        .into_iter()
        .map(|task| {
            let data = provider.calc_data(&[need(task, NOTES_OCCURRENCE)]).unwrap();
            ids(&data, task, NOTES_OCCURRENCE)
        })
        .collect();
    assert_eq!(alone[0], [1, 2], "task Øre read alone");
    let together = host
        .open(FILE)
        .calc_data(&[need(1, NOTES_OCCURRENCE), need(2, NOTES_OCCURRENCE)])
        .unwrap();
    for (task, alone) in [1, 2].into_iter().zip(alone) {
        assert_eq!(ids(&together, task, NOTES_OCCURRENCE), alone, "task {task}");
    }
}

#[test]
fn globals_and_related_table_commit_create_delete_rebuild_membership() {
    let host = Host::new("s4-global-writes", vec![(FILE, matching(SETTING))]);
    let mut provider = host.open(FILE);
    let read = |p: &mut om_provider::NativeProvider| {
        ids(
            &p.calc_data(&[need(1, NOTES_OCCURRENCE)]).unwrap(),
            1,
            NOTES_OCCURRENCE,
        )
    };
    provider
        .set_global(TABLE, SETTING, 1, "Write tests")
        .unwrap();
    assert_eq!(read(&mut provider), [1]);
    provider.set_global(TABLE, SETTING, 1, "Changed").unwrap();
    assert_eq!(read(&mut provider), NO_IDS);
    provider
        .update_record(NOTES_LAYOUT as u32, 1, changes("Body", "Changed"))
        .unwrap();
    assert_eq!(read(&mut provider), [1]);
    let created = provider
        .create_record(NOTES_LAYOUT as u32, changes("Body", "Changed"))
        .unwrap();
    assert_eq!(read(&mut provider), [1, created.id as u64]);
    provider.delete_related_record(NOTES, 1).unwrap();
    assert_eq!(read(&mut provider), [created.id as u64]);
    provider.delete_related_record(NOTES, created.id).unwrap();
    assert_eq!(read(&mut provider), NO_IDS);
}

#[test]
fn parent_key_transaction_commit_and_page_context_refresh_read_new_data() {
    let host = Host::new("s4-context", vec![(FILE, matching(NAME))]);
    let mut provider = host.open(FILE);
    let read = |p: &mut om_provider::NativeProvider| {
        ids(
            &p.calc_data(&[need(1, NOTES_OCCURRENCE)]).unwrap(),
            1,
            NOTES_OCCURRENCE,
        )
    };
    assert_eq!(read(&mut provider), [1]);
    provider
        .update_record(1, 1, changes("Name", "Changed"))
        .unwrap();
    assert_eq!(read(&mut provider), NO_IDS);
    provider
        .begin_transaction(om_data::runtime::TransactionOptions::default())
        .unwrap();
    provider
        .update_record(NOTES_LAYOUT as u32, 1, changes("Body", "Changed"))
        .unwrap();
    assert_eq!(
        read(&mut provider),
        NO_IDS,
        "a held edit is not committed data"
    );
    provider.commit_transaction(false).unwrap();
    assert_eq!(read(&mut provider), [1]);
    let mut other = host.open(FILE);
    other
        .update_record(NOTES_LAYOUT as u32, 1, changes("Body", "Elsewhere"))
        .unwrap();
    provider.records_with_calculations(1, 0, 1, &[]).unwrap();
    assert_eq!(read(&mut provider), NO_IDS);
    other
        .update_record(NOTES_LAYOUT as u32, 1, changes("Body", "Changed"))
        .unwrap();
    provider.use_window(2);
    assert_eq!(read(&mut provider), [1]);
    other
        .update_record(NOTES_LAYOUT as u32, 1, changes("Body", "Elsewhere"))
        .unwrap();
    provider.database_schema().unwrap();
    assert_eq!(
        read(&mut provider),
        NO_IDS,
        "schema refresh drops reads under the previous graph"
    );
}

#[test]
fn related_owning_file_notifications_rebuild_cached_ids() {
    let mut root = fixture::tree(&[], true);
    let mut child = fixture::tree(&[], true);
    related::reference(&mut root, (REMOTE, "Remote Tasks"), 1, "Child");
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, NAME), 0, (REMOTE, NAME));
    fixture::set_field_options(&mut child, TABLE, NAME, 0x8000_0000);
    let host = Host::new("s4-notify", vec![(FILE, root), ("Child.fmp12", child)]);
    let mut reader = host.open(FILE);
    let schema = reader.calc_schema().unwrap().unwrap();
    let table = schema.table_of(REMOTE).unwrap().id;
    assert_eq!(
        ids(&reader.calc_data(&[need(1, REMOTE)]).unwrap(), 1, REMOTE),
        [1]
    );
    // Both windows have old IDs. Only one will read the change-bearing
    // batch; later replies must also invalidate the other window's cache.
    let old = reader.calc_data(&[need(1, REMOTE)]).unwrap();
    let mut window = old.clone();
    let mut second_window = old;
    let mut writer = host.open("Child.fmp12");
    writer
        .update_record(1, 1, changes("Name", "Changed"))
        .unwrap();
    // An ordinary op92 reply on the owning connection carries the real
    // change notification. Ask for both that row and the previously cached
    // set in the same batch: it must not mix old IDs with fresh bodies.
    let answer = reader
        .calc_data(&[need(1, REMOTE), CalcNeed::Record { table, record: 99 }])
        .unwrap();
    assert_eq!(ids(&answer, 1, REMOTE), NO_IDS);
    assert!(answer.records.contains_key(&(table, 99)));
    assert_ne!(window.generation, answer.generation);
    window.merge(answer);
    assert_eq!(&*window.related_ids[&(OCCURRENCE, 1, REMOTE)], &NO_IDS);
    let late = reader
        .calc_data(&[CalcNeed::Record { table, record: 99 }])
        .unwrap();
    second_window.merge(late);
    assert!(
        !second_window.has(&need(1, REMOTE)),
        "a later reply must evict the second window's old IDs too"
    );
}

#[test]
fn unavailable_ids_are_not_cached_as_empty_or_complete() {
    let mut root = fixture::tree(&[], true);
    related::reference(&mut root, (REMOTE, "Missing"), 1, "Not hosted");
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, NAME), 6, (REMOTE, NAME));
    let host = Host::new("s4-unavailable", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    for _ in 0..2 {
        let result = provider
            .calc_data(&[
                need(1, REMOTE),
                CalcNeed::Record {
                    table: TABLE,
                    record: 1,
                },
            ])
            .unwrap();
        assert!(result.records.contains_key(&(TABLE, 1)));
        assert!(!result.has(&need(1, REMOTE)));
        assert!(!result.related_ids.contains_key(&(OCCURRENCE, 1, REMOTE)));
    }
}

#[test]
fn a_lost_shared_connection_answers_nothing_from_the_cache() {
    // Root and Child share one connection (#740): losing it fails Root's
    // and Child's reads alike, and the IDs cached for Child's set are not
    // answered as if they were still there.
    let mut root = fixture::tree(&[], true);
    related::reference(&mut root, (REMOTE, "Remote Tasks"), 1, "Child");
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, NAME), 0, (REMOTE, NAME));
    let host = Host::new(
        "s4-lost-cache",
        vec![(FILE, root), ("Child.fmp12", fixture::tree(&[], true))],
    );
    let mut reader = host.open(FILE);
    let schema = reader.calc_schema().unwrap().unwrap();
    let table = schema.table_of(REMOTE).unwrap().id;
    assert_eq!(
        ids(&reader.calc_data(&[need(1, REMOTE)]).unwrap(), 1, REMOTE),
        [1]
    );
    let clients = host.handle.clients();
    assert_eq!(clients.len(), 1, "one connection for Root and Child");
    assert!(host.handle.disconnect_client(clients[0].id));
    let lost = |result: Result<CalcData, om_data::DataError>| match result {
        Ok(data) => panic!(
            "answered after the loss: {:?}",
            data.records.keys().collect::<Vec<_>>()
        ),
        Err(error) => assert!(
            error
                .message
                .contains("the connection to the host was lost"),
            "{error:?}"
        ),
    };
    lost(reader.calc_data(&[
        need(1, REMOTE),
        CalcNeed::Record {
            table: TABLE,
            record: 1,
        },
        CalcNeed::Record { table, record: 99 },
    ]));
    lost(reader.calc_data(&[need(1, REMOTE)]));
}

fn volatile_related_sort(page_seed: bool) {
    use fixture::{KEY, NOTE_COUNT, TASK};
    use om_data::specs::{SortEntry, SortSpec, SpecField};
    use om_hbam::RidList;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const SORT_NOTES: u64 = 0xd0_0042;
    let millis = || {
        62_135_596_800_000
            + SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
    };
    let mut root = fixture::tree(&[], true);
    fixture::add_calculated(&mut root);
    for (record, task, body) in [(1, "Write tests", "A"), (2, "Ship", "Z")] {
        put(&mut root, NOTES, record, TASK, task);
        put(&mut root, NOTES, record, BODY, body);
    }
    root.put(
        &[&uint_segment(NOTES), &[0x0d]],
        (1..=2).collect::<RidList>().to_node(Vec::new()),
    );
    fixture::add_occurrence(&mut root, ALL, "All Tasks", TABLE);
    fixture::add_occurrence(&mut root, SORT_NOTES, "Sort Notes", NOTES);
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, NAME), 6, (ALL, NAME));
    fixture::add_relationship(&mut root, 10, (ALL, KEY), 0, (SORT_NOTES, TASK));
    let mut names = fixture::calculated_names();
    names.add_occurrence(ALL, "All Tasks", TABLE);
    names.add_occurrence(SORT_NOTES, "Sort Notes", NOTES);
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, ALL),
        KEY,
        5,
        "If ( Get ( CurrentTimeUTCMilliseconds ) < GetAsNumber ( Setting ); Name; If ( Name = \"Write tests\"; \"Ship\"; \"Write tests\" ) )",
    );
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, OCCURRENCE),
        NOTE_COUNT,
        5,
        "Count ( All Tasks::Name )",
    );
    let mut definition = related::key(OCCURRENCE);
    definition.extend(related::key(ALL));
    definition.extend(
        SortSpec {
            keep_sorted: true,
            blanks_last: false,
            fields: vec![SortEntry {
                field: SpecField {
                    occurrence: Some(SORT_NOTES),
                    field: BODY,
                    repetition: 1,
                },
                summary: None,
                value_list: None,
                descending: false,
                locale: 0,
            }],
        }
        .encode(),
    );
    definition.extend(
        SortSpec {
            keep_sorted: false,
            blanks_last: false,
            fields: vec![],
        }
        .encode(),
    );
    definition.extend(om_data::meta::relation_option::SORT_LEFT_TO_RIGHT.to_be_bytes());
    root.put(
        &[&[3], &[0xfb], &[5], &[9], &[2]],
        OwnedNode::leaf(Vec::new(), definition),
    );
    let host = Host::new(
        if page_seed {
            "s4-related-sort-page"
        } else {
            "s4-related-sort-batch"
        },
        vec![(FILE, root)],
    );
    let mut provider = host.open(FILE);
    provider.calc_schema().unwrap();
    // Start the before/after interval after opening and schema hydration.
    // Only the clock changes once the ordered set has been warmed.
    let deadline = millis() + 3000;
    provider
        .set_global(TABLE, SETTING, 1, &deadline.to_string())
        .unwrap();
    if page_seed {
        let page = provider
            .records_with_calculations(1, 0, 1, &["Notes".into()])
            .unwrap();
        let field = page.fields.iter().position(|f| f.name == "Notes").unwrap();
        assert_eq!(page.records[0].values[field].as_deref(), Some("2"));
    }
    assert_eq!(
        ids(&provider.calc_data(&[need(1, ALL)]).unwrap(), 1, ALL),
        [1, 2]
    );
    let now = millis();
    assert!(now < deadline, "fixture failed to observe its before phase");
    std::thread::sleep(Duration::from_millis((deadline - now + 25) as u64));
    let direct = provider
        .calc_data(&[
            CalcNeed::RelatedIds {
                from: ALL,
                record: 1,
                to: SORT_NOTES,
            },
            CalcNeed::RelatedIds {
                from: ALL,
                record: 2,
                to: SORT_NOTES,
            },
        ])
        .unwrap();
    assert_eq!(direct.related_ids[&(ALL, 1, SORT_NOTES)].as_ref(), &[2]);
    assert_eq!(direct.related_ids[&(ALL, 2, SORT_NOTES)].as_ref(), &[1]);
    let mut fresh = host.open(FILE);
    fresh
        .set_global(TABLE, SETTING, 1, &deadline.to_string())
        .unwrap();
    assert_eq!(
        ids(&fresh.calc_data(&[need(1, ALL)]).unwrap(), 1, ALL),
        [2, 1]
    );
    let before = host.captures.row_downloads().len();
    assert_eq!(
        ids(&provider.calc_data(&[need(1, ALL)]).unwrap(), 1, ALL),
        [2, 1],
        "a stored sort field reached through a volatile relationship must be resolved again",
    );
    assert_eq!(
        host.captures.row_downloads().len(),
        before,
        "recomputing the order still reuses downloaded candidate and sort-field rows",
    );
}

#[test]
fn related_field_sort_after_batch_snapshot() {
    volatile_related_sort(false);
}

#[test]
fn related_field_sort_after_initial_page_snapshot() {
    volatile_related_sort(true);
}

#[test]
fn refresh_window_rereads_warm_owning_rows_without_reopening_files() {
    let mut root = fixture::tree(&[], true);
    related::reference(&mut root, (REMOTE, "Remote Tasks"), 1, "Child");
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, NAME), 6, (REMOTE, NAME));
    let host = Host::new(
        "refresh-rows",
        vec![(FILE, root), ("Child.fmp12", fixture::tree(&[], true))],
    );
    let mut reader = host.open(FILE);
    let schema = reader.calc_schema().unwrap().unwrap();
    let table = schema.table_of(REMOTE).unwrap().id;
    let row = CalcNeed::Record { table, record: 1 };
    let mut window = reader.calc_data(&[need(1, REMOTE), row.clone()]).unwrap();
    let generation = window.generation;
    let opened = host.captures.opens_and_logins();
    let mut writer = host.open("Child.fmp12");
    writer
        .update_record(1, 1, changes("Name", "Fresh remote"))
        .unwrap();
    // Reusing warm data first takes the host's notifications with one
    // HostTimeStamp (op82), so the change shows without a refresh (#1067).
    let warm = reader.calc_data(std::slice::from_ref(&row)).unwrap();
    assert_ne!(
        warm.generation, generation,
        "the warm read takes the change's notification"
    );
    assert!(
        matches!(warm.records[&(table, 1)].as_ref().unwrap().get(NAME, 1),
        Some(om_data::calc::Value::Text(text)) if text.as_str() == "Fresh remote")
    );
    let connections = host.captures.opens_and_logins();
    assert_ne!(
        opened, connections,
        "only the independent writer opened a connection"
    );
    // External flush is harmless without ODBC. Ordinary refresh still expires
    // hosted peer row bodies, including under imported client-only table IDs.
    let downloads = host.captures.row_downloads().len();
    reader.refresh_window(false, true).unwrap();
    let fresh = reader.calc_data(std::slice::from_ref(&row)).unwrap();
    assert!(
        host.captures.row_downloads().len() > downloads,
        "refresh reads the warm row again"
    );
    assert_ne!(fresh.generation, warm.generation);
    assert!(
        matches!(fresh.records[&(table, 1)].as_ref().unwrap().get(NAME, 1),
        Some(om_data::calc::Value::Text(text)) if text.as_str() == "Fresh remote")
    );
    window.merge(fresh);
    assert!(
        !window.has(&need(1, REMOTE)),
        "a new provider generation replaces older client answers"
    );
    assert!(std::sync::Arc::ptr_eq(
        &schema,
        &reader.calc_schema().unwrap().unwrap()
    ));
    assert_eq!(host.captures.opens_and_logins(), connections);
}

#[test]
fn refresh_window_flushes_join_candidates_but_keeps_found_order_and_held_edits() {
    let host = Host::new("refresh-joins", vec![(FILE, matching(NAME))]);
    let mut reader = host.open(FILE);
    let query = need(1, NOTES_OCCURRENCE);
    assert_eq!(
        ids(
            &reader.calc_data(std::slice::from_ref(&query)).unwrap(),
            1,
            NOTES_OCCURRENCE
        ),
        [1]
    );
    let downloads = host.captures.row_downloads().len();
    reader.refresh_window(false, true).unwrap();
    assert_eq!(
        ids(
            &reader.calc_data(std::slice::from_ref(&query)).unwrap(),
            1,
            NOTES_OCCURRENCE
        ),
        [1]
    );
    assert_eq!(
        host.captures.row_downloads().len(),
        downloads,
        "ordinary/external refresh can reuse native join IDs"
    );
    let mut writer = host.open(FILE);
    writer
        .update_record(NOTES_LAYOUT as u32, 1, changes("Body", "Off"))
        .unwrap();
    // The warm read matches against the scan it kept, so it first takes the
    // host's notifications with one HostTimeStamp (op82) and sees the
    // membership change without a refresh (#804).
    assert_eq!(
        ids(
            &reader.calc_data(std::slice::from_ref(&query)).unwrap(),
            1,
            NOTES_OCCURRENCE
        ),
        NO_IDS
    );
    reader.refresh_window(true, false).unwrap();
    assert_eq!(
        ids(&reader.calc_data(&[query]).unwrap(), 1, NOTES_OCCURRENCE),
        NO_IDS
    );

    use om_data::found::FoundSetChange;
    reader.use_window(7);
    reader
        .change_found_set(1, FoundSetChange::Records(vec![2, 1]))
        .unwrap();
    let sorted = reader
        .change_found_set(
            1,
            FoundSetChange::Sort(vec![om_data::found::SortField::new(
                "Count",
                om_data::found::SortOrder::Descending,
            )]),
        )
        .unwrap();
    assert!(sorted.sorted);
    reader
        .begin_transaction(om_data::runtime::TransactionOptions::default())
        .unwrap();
    reader
        .update_record(1, 2, changes("Name", "Held edit"))
        .unwrap();
    reader.refresh_window(true, true).unwrap();
    let page = reader.records_with_calculations(1, 0, 2, &[]).unwrap();
    assert_eq!(
        page.records.iter().map(|r| r.id).collect::<Vec<_>>(),
        [2, 1]
    );
    let found = reader
        .calc_data(&[CalcNeed::FoundSet {
            occurrence: OCCURRENCE,
            table: TABLE,
        }])
        .unwrap();
    assert_eq!(&*found.found[&OCCURRENCE], &[2, 1]);
    assert_eq!(
        found.sorts[&OCCURRENCE].as_deref(),
        Some(&[fixture::COUNT][..])
    );
    let name = page.fields.iter().position(|f| f.name == "Name").unwrap();
    assert_eq!(page.records[0].values[name].as_deref(), Some("Held edit"));
    assert_eq!(
        writer.records(1, 1, 1).unwrap().records[0].values[name].as_deref(),
        Some("Ship"),
        "refresh did not commit the held edit"
    );
    reader.revert_transaction().unwrap();
    reader.use_window(8);
    assert_eq!(
        reader
            .records_with_calculations(1, 0, 2, &[])
            .unwrap()
            .records
            .iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        [1, 2]
    );
}

#[test]
fn targeted_refresh_rebuilds_native_join_and_imported_bodies_without_reopening_or_writing() {
    let mut root = matching(NAME);
    related::reference(&mut root, (REMOTE, "Remote Tasks"), 1, "Child");
    fixture::add_relationship(&mut root, 10, (OCCURRENCE, NAME), 6, (REMOTE, NAME));
    let host = Host::new(
        "refresh-object",
        vec![(FILE, root), ("Child.fmp12", fixture::tree(&[], true))],
    );
    let mut reader = host.open(FILE);
    let schema = reader.calc_schema().unwrap().unwrap();
    let table = schema.table_of(REMOTE).unwrap().id;
    let row = CalcNeed::Record { table, record: 1 };
    let warm = reader
        .calc_data(&[need(1, NOTES_OCCURRENCE), need(1, REMOTE), row.clone()])
        .unwrap();
    assert_eq!(ids(&warm, 1, NOTES_OCCURRENCE), [1]);
    let mut writer = host.open("Child.fmp12");
    writer
        .update_record(1, 1, changes("Name", "Refreshed peer"))
        .unwrap();
    let mut root_writer = host.open(FILE);
    root_writer
        .update_record(NOTES_LAYOUT as u32, 1, changes("Body", "Off"))
        .unwrap();
    let connections = host.captures.opens_and_logins();
    let generation = reader
        .refresh_object(Some((OCCURRENCE, 1, NOTES_OCCURRENCE)))
        .unwrap();
    assert_ne!(generation, warm.generation);
    let fresh = reader.calc_data(&[need(1, NOTES_OCCURRENCE), row]).unwrap();
    assert_eq!(ids(&fresh, 1, NOTES_OCCURRENCE), NO_IDS);
    assert!(
        matches!(fresh.records[&(table, 1)].as_ref().unwrap().get(NAME, 1), Some(om_data::calc::Value::Text(text)) if text.as_str() == "Refreshed peer")
    );
    assert_eq!(host.captures.opens_and_logins(), connections);
    assert!(std::sync::Arc::ptr_eq(
        &schema,
        &reader.calc_schema().unwrap().unwrap()
    ));
}

/// A relationship of an indexed `=` and a date range (`<=`, `>=`), as a
/// layout's conditional formats follow to a large related table: Tasks to
/// itself through Group = Group, Start <= Due and End >= Due, over 2,000
/// records. The value index on Group narrows the candidates to one group;
/// every predicate then decides on those, as the scan would.
#[test]
fn an_equal_and_a_date_range_read_only_the_equal_candidates() {
    const GROUP: u64 = 40;
    const START: u64 = 41;
    const END: u64 = 42;
    const RECORDS: u64 = 2000;
    let mut root = fixture::tree(&[], true);
    fixture::add_tasks(&mut root, 3..=RECORDS);
    fixture::add_field(&mut root, TABLE, GROUP, "Group", 1, 1, 0, 0x8000_0000, 0);
    fixture::add_field(&mut root, TABLE, START, "Start", 1, 3, 0, 0, 0);
    fixture::add_field(&mut root, TABLE, END, "End", 1, 3, 0, 0, 0);
    let due = |id: u64| id % 28 + 1;
    for id in 1..=RECORDS {
        put(&mut root, TABLE, id, GROUP, &format!("G{}", id % 10));
        put(
            &mut root,
            TABLE,
            id,
            fixture::DUE,
            &format!("1/{}/2026", due(id)),
        );
    }
    put(&mut root, TABLE, 1, START, "1/5/2026");
    put(&mut root, TABLE, 1, END, "1/10/2026");
    fixture::add_occurrence(&mut root, REMOTE, "Same Group", TABLE);
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, GROUP), 0, (REMOTE, GROUP));
    for (n, op, left) in [(2u8, 3u8, START), (3, 5, END)] {
        let predicate = [vec![op], related::key(left), related::key(fixture::DUE)].concat();
        root.put(
            &[&[3], &[0xfb], &[5], &[9], &[3], &[n]],
            OwnedNode::leaf(Vec::new(), predicate),
        );
    }
    let expected: Vec<u64> = (1..=RECORDS)
        .filter(|id| id % 10 == 1 && (5..=10).contains(&due(*id)))
        .collect();
    let host = Host::new("range-index", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    // The host builds Group's value index on the first find (FileMaker
    // Server's are on disk already); the find then answers.
    provider
        .calc_data(&[CalcNeed::Lookup {
            table: TABLE,
            field: GROUP,
            text: "G1".into(),
        }])
        .unwrap();
    let started = std::time::Instant::now();
    let data = provider.calc_data(&[need(1, REMOTE)]).unwrap();
    let elapsed = started.elapsed();
    let bodies: usize = host
        .captures
        .row_downloads()
        .iter()
        .filter(|(_, table, _)| *table == TABLE)
        .map(|(_, _, n)| n)
        .sum();
    let finds = host
        .captures
        .transactions()
        .iter()
        .filter(|(_, t)| t[0] == 86)
        .count();
    println!(
        "RANGE related {} (expected {}), Tasks bodies downloaded {bodies}, finds {finds}, {:.1} ms",
        ids(&data, 1, REMOTE).len(),
        expected.len(),
        elapsed.as_secs_f64() * 1000.0
    );
    assert_eq!(ids(&data, 1, REMOTE), expected);
    // Group G1's 200 records, the parent among them; the scan read 2,000.
    assert!(bodies <= 200, "{bodies} Tasks bodies downloaded");
}

/// #982: a footer summary over the found set reads one related set per
/// record, all in one pass, and the window asks for them in one call
/// (`take_wanted`). Each was answered with its own find and its own
/// download, two requests per record; they are now read together. Tasks
/// related to Notes through Name = Body (value-indexed), 3,000 records
/// each, one need per Tasks record.
#[test]
fn a_found_sets_related_sets_are_read_in_few_requests() {
    const RECORDS: u64 = 3000;
    let mut root = fixture::tree(&[], true);
    fixture::add_tasks(&mut root, 3..=RECORDS);
    put(&mut root, TABLE, 1, NAME, "Task 1");
    put(&mut root, TABLE, 2, NAME, "Task 2");
    let mut notes = om_hbam::RidList::new();
    for id in 1..=RECORDS {
        put(&mut root, NOTES, id, BODY, &format!("Task {id}"));
        notes.insert(id);
    }
    // Both parents see the same candidate. The repeated line gives
    // Task 2 one copy, ahead of its own single-line record.
    put(&mut root, NOTES, 1, BODY, "Task 2\rTask 1\u{2028}Task 2");
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
    root.put(
        &[&uint_segment(NOTES), &[0]],
        OwnedNode::leaf(Vec::new(), {
            let last = serial::encode(RECORDS);
            [vec![last.len() as u8], last].concat()
        }),
    );
    fixture::set_field_options(&mut root, NOTES, BODY, 0x8000_0000);
    fixture::add_relationship(
        &mut root,
        9,
        (OCCURRENCE, NAME),
        0,
        (NOTES_OCCURRENCE, BODY),
    );
    let host = Host::new("found-related", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    // The host builds Body's value index on the first find; the window has
    // the found set's records already (the summary read them first).
    provider
        .calc_data(&[CalcNeed::Lookup {
            table: NOTES,
            field: BODY,
            text: "Task 1".into(),
        }])
        .unwrap();
    let records: Vec<CalcNeed> = (1..=RECORDS)
        .map(|record| CalcNeed::Record {
            table: TABLE,
            record,
        })
        .collect();
    provider.calc_data(&records).unwrap();
    let before = host.captures.transactions().len();
    let needs: Vec<CalcNeed> = (1..=RECORDS)
        .map(|record| need(record, NOTES_OCCURRENCE))
        .collect();
    let started = std::time::Instant::now();
    let data = provider.calc_data(&needs).unwrap();
    let elapsed = started.elapsed();
    let sent = host.captures.transactions();
    let sent = &sent[before..];
    let count = |op: u8| sent.iter().filter(|(_, t)| t[0] == op).count();
    println!(
        "FOUND-RELATED {RECORDS} needs: {} requests ({} op86, {} op92), {:.0} ms",
        sent.len(),
        count(86),
        count(92),
        elapsed.as_secs_f64() * 1000.0
    );
    let mut by: std::collections::BTreeMap<u8, usize> = Default::default();
    for (_, t) in sent {
        *by.entry(t[0]).or_default() += 1;
    }
    println!("FOUND-RELATED by op {by:?}");
    assert_eq!(ids(&data, 1, NOTES_OCCURRENCE), [1]);
    assert_eq!(ids(&data, 2, NOTES_OCCURRENCE), [1, 2]);
    for record in 3..=RECORDS {
        assert_eq!(ids(&data, record, NOTES_OCCURRENCE), [record]);
    }
    // A join and a download per 256 records, and the record list: each
    // record had its own find and download (6,001 requests).
    assert!(sent.len() <= 30, "{by:?}");
}

/// What one call reads for many records' related sets together (#982) is
/// what each record's own read gives: through a text `=` (keys in other
/// case, empty, with a find operator or longer than the index holds, which
/// the index path leaves to the scan) and a number `=` (fractions near the
/// neighborhood's bounds, zero, the largest whole number a find takes),
/// over 300 records, two batches.
#[test]
fn related_sets_read_together_equal_each_records_own() {
    const KEY: u64 = 41;
    const NUM: u64 = 40;
    let mut root = fixture::tree(&[], true);
    fixture::add_tasks(&mut root, 3..=300);
    fixture::add_field(&mut root, TABLE, KEY, "Key", 1, 1, 0, 0, 0);
    fixture::add_field(&mut root, NOTES, NUM, "Num", 1, 2, 0, 0x8000_0000, 0);
    let long = "A".repeat(110);
    let keys = ["Alpha", "alpha", "Beta", "", "A.B", "Gamma", long.as_str()];
    let largest = (i64::MAX - 1).to_string();
    for record in 1..=300u64 {
        put(&mut root, TABLE, record, KEY, keys[(record % 7) as usize]);
        let count = if record % 50 == 7 {
            largest.clone()
        } else {
            (record % 10).to_string()
        };
        put(&mut root, TABLE, record, fixture::COUNT, &count);
    }
    let bodies = ["Alpha", "ALPHA", "beta", "A.B", "Delta", long.as_str()];
    let numbers = [
        "1",
        "2",
        "2.00000000000000001",
        "1.99999999999999999",
        "3.5",
        "0",
        "9",
    ];
    let mut notes = om_hbam::RidList::new();
    for record in 1..=200u64 {
        put(
            &mut root,
            NOTES,
            record,
            BODY,
            bodies[(record % 6) as usize],
        );
        let number = if record % 50 == 7 {
            largest.as_str()
        } else {
            numbers[(record % 7) as usize]
        };
        put(&mut root, NOTES, record, NUM, number);
        notes.insert(record);
    }
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
    root.put(
        &[&uint_segment(NOTES), &[0]],
        OwnedNode::leaf(Vec::new(), {
            let last = serial::encode(200);
            [vec![last.len() as u8], last].concat()
        }),
    );
    fixture::set_field_options(&mut root, NOTES, BODY, 0x8000_0000);
    fixture::add_occurrence(&mut root, REMOTE, "Notes by Num", NOTES);
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, KEY), 0, (NOTES_OCCURRENCE, BODY));
    fixture::add_relationship(
        &mut root,
        10,
        (OCCURRENCE, fixture::COUNT),
        0,
        (REMOTE, NUM),
    );
    let warm = |provider: &mut om_provider::NativeProvider| {
        for (field, text) in [(BODY, "Alpha"), (NUM, "1")] {
            provider
                .calc_data(&[CalcNeed::Lookup {
                    table: NOTES,
                    field,
                    text: text.into(),
                }])
                .unwrap();
        }
    };
    let needs: Vec<CalcNeed> = (1..=300u64)
        .flat_map(|record| [need(record, NOTES_OCCURRENCE), need(record, REMOTE)])
        .collect();
    let together = Host::new("related-together", vec![(FILE, root.clone())]);
    let mut provider = together.open(FILE);
    warm(&mut provider);
    let before = together.captures.transactions().len();
    let data = provider.calc_data(&needs).unwrap();
    let requests = together.captures.transactions().len() - before;
    let alone = Host::new("related-alone", vec![(FILE, root)]);
    let mut each = alone.open(FILE);
    warm(&mut each);
    let mut related = 0;
    for need in &needs {
        let CalcNeed::RelatedIds { record, to, .. } = need else {
            unreachable!()
        };
        let own = each.calc_data(std::slice::from_ref(need)).unwrap();
        assert_eq!(
            ids(&data, *record, *to),
            ids(&own, *record, *to),
            "record {record} to {to:#x}"
        );
        related += ids(&own, *record, *to).len();
    }
    println!("TOGETHER 600 needs: {requests} requests, {related} related records in all");
    assert!(related > 0);
    assert!(requests < 600, "{requests} requests");
}

/// A batch of records whose keys do not fit one request is joined in
/// parts (#982): 256 records with 20 keys of about 100 characters each
/// would make a program larger than a request takes. Each record still
/// finds its own note.
#[test]
fn a_join_too_large_for_one_request_is_sent_in_parts() {
    const KEY: u64 = 41;
    const RECORDS: u64 = 256;
    let key =
        |record: u64, repetition: u64| format!("{}{record:03}{repetition:02}", "x".repeat(98));
    let mut root = fixture::tree(&[], true);
    fixture::add_tasks(&mut root, 3..=RECORDS);
    fixture::add_field(&mut root, TABLE, KEY, "Key", 1, 1, 0, 0, 0);
    fixture::set_field_repetitions(&mut root, TABLE, KEY, 20);
    let mut notes = om_hbam::RidList::new();
    for record in 1..=RECORDS {
        for repetition in 1..=20u64 {
            let cell = if repetition == 1 {
                KEY
            } else {
                KEY * 256 + repetition
            };
            root.put(
                &[
                    &uint_segment(TABLE),
                    &[5],
                    &serial::encode(record),
                    &uint_segment(cell),
                ],
                om_scripts::text_node(&[], &key(record, repetition)),
            );
        }
        put(&mut root, NOTES, record, BODY, &key(record, 20));
        notes.insert(record);
    }
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
    root.put(
        &[&uint_segment(NOTES), &[0]],
        OwnedNode::leaf(Vec::new(), {
            let last = serial::encode(RECORDS);
            [vec![last.len() as u8], last].concat()
        }),
    );
    fixture::set_field_options(&mut root, NOTES, BODY, 0x8000_0000);
    fixture::add_relationship(&mut root, 9, (OCCURRENCE, KEY), 0, (NOTES_OCCURRENCE, BODY));
    let host = Host::new("join-parts", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    provider
        .calc_data(&[CalcNeed::Lookup {
            table: NOTES,
            field: BODY,
            text: key(1, 20).into(),
        }])
        .unwrap();
    let needs: Vec<CalcNeed> = (1..=RECORDS)
        .map(|record| need(record, NOTES_OCCURRENCE))
        .collect();
    let before = host.captures.transactions().len();
    let data = provider.calc_data(&needs).unwrap();
    let joins = host.captures.transactions()[before..]
        .iter()
        .filter(|(_, t)| t[0] == 86)
        .count();
    for record in 1..=RECORDS {
        assert_eq!(ids(&data, record, NOTES_OCCURRENCE), [record]);
    }
    // Two or more joins, not one find per record.
    assert!((2..16).contains(&joins), "{joins} op86 requests");
}

/// A window's read stops when the window no longer needs it (#987): a
/// token cancelled before the read sends nothing; one cancelled while the
/// read goes on (once the host has seen 200 requests) stops it at the next
/// request boundary, and the answer is superseded as a whole. Nothing is
/// marked missing or failed by it: the next read gives every set. Dates
/// relate Tasks to Notes, which each record reads on its own, one op86
/// query that waits for its reply, 3,000 of them.
#[test]
fn a_cancelled_read_stops_between_requests_and_fails_nothing() {
    use om_data::host::CalcCancel;
    const RECORDS: u64 = 3000;
    const WHEN: u64 = 42;
    let date = |record: u64| {
        format!(
            "{}/{}/{}",
            (record / 28) % 12 + 1,
            record % 28 + 1,
            1900 + record / 336
        )
    };
    let mut root = fixture::tree(&[], true);
    fixture::add_tasks(&mut root, 3..=RECORDS);
    fixture::add_field(&mut root, NOTES, WHEN, "When", 1, 3, 0, 0x8000_0000, 0);
    let mut notes = om_hbam::RidList::new();
    for record in 1..=RECORDS {
        put(&mut root, TABLE, record, fixture::DUE, &date(record));
        put(&mut root, NOTES, record, WHEN, &date(record));
        notes.insert(record);
    }
    root.put(&[&uint_segment(NOTES), &[0x0d]], notes.to_node(Vec::new()));
    root.put(
        &[&uint_segment(NOTES), &[0]],
        OwnedNode::leaf(Vec::new(), {
            let last = serial::encode(RECORDS);
            [vec![last.len() as u8], last].concat()
        }),
    );
    fixture::add_relationship(
        &mut root,
        9,
        (OCCURRENCE, fixture::DUE),
        0,
        (NOTES_OCCURRENCE, WHEN),
    );
    let host = Host::new("cancelled-read", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    provider
        .calc_data(&[CalcNeed::Lookup {
            table: NOTES,
            field: WHEN,
            text: date(1).into(),
        }])
        .unwrap();
    let records: Vec<CalcNeed> = (1..=RECORDS)
        .map(|record| CalcNeed::Record {
            table: TABLE,
            record,
        })
        .collect();
    provider.calc_data(&records).unwrap();
    let needs: Vec<CalcNeed> = (1..=RECORDS)
        .map(|record| need(record, NOTES_OCCURRENCE))
        .collect();
    let sent = || host.captures.transactions().len();

    // Cancelled before it starts: nothing is sent.
    let cancel = CalcCancel::default();
    cancel.cancel();
    let before = sent();
    let data = provider.calc_data_for(&needs, &cancel).unwrap();
    assert!(data.superseded);
    assert_eq!(sent(), before);

    // Cancelled once the host has seen 200 of its requests: it stops at
    // the next request boundary, long before its 3,000.
    let cancel = CalcCancel::default();
    let stop = cancel.clone();
    let before = sent();
    // Captures removes its folder when dropped: the host's must stay.
    let watched = std::mem::ManuallyDrop::new(related::Captures(host.captures.0.clone()));
    let stopper = std::thread::spawn(move || {
        // A connection's recording may not exist yet while it is read.
        let count = || loop {
            if let Ok(seen) = std::panic::catch_unwind(|| watched.transactions().len()) {
                return seen;
            }
        };
        while count() < before + 200 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        stop.cancel();
        // Counted after the cancel, so that what the read sent while this
        // thread read the recordings, or waited to run again, counts as
        // before it: the bound below is then the provider's, not this
        // thread's scheduling
        // ([#558](https://github.com/OpenMaker-Dev/openmaker/issues/558)).
        count()
    });
    let data = provider.calc_data_for(&needs, &cancel).unwrap();
    let at_cancel = stopper.join().unwrap();
    let after_cancel = sent() - at_cancel;
    assert!(data.superseded);
    assert!(data.related_ids.is_empty() && data.failures.is_empty());
    // The read checks the cancel before each request, one per record here,
    // and waits for each reply, which the host sends after recording the
    // request: at most the one sent but not yet recorded when counted, or
    // the one whose check came just before the cancel.
    assert!(
        after_cancel <= 1,
        "{after_cancel} requests after the cancel"
    );
    let stopped_after = sent() - before;

    // Nothing was marked missing or failed: the full read answers all.
    let data = provider.calc_data(&needs).unwrap();
    assert!(!data.superseded);
    for record in 1..=RECORDS {
        assert_eq!(ids(&data, record, NOTES_OCCURRENCE), [record]);
    }
    println!("CANCELLED read stopped after {stopped_after} requests");
}

/// Write a multi-predicate relationship (and optional right sort spec) in
/// FileMaker's relationship catalog format (`file-metadata.md 4.3`).
fn add_rel_predicates(
    root: &mut OwnedNode,
    id: u8,
    left: u64,
    right: u64,
    predicates: &[(u8, u64, u64)],
    sort_right: Option<om_data::specs::SortSpec>,
) {
    let key_string = |k: u64| {
        let seg = uint_segment(k);
        let mut out = vec![seg.len() as u8 + 1, seg.len() as u8];
        out.extend(seg);
        out
    };
    let mut definition = key_string(left);
    definition.extend(key_string(right));
    let unsorted = om_data::specs::SortSpec {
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
    for (idx, &(op, lf, rf)) in predicates.iter().enumerate() {
        let mut pred = vec![op];
        pred.extend(key_string(lf));
        pred.extend(key_string(rf));
        root.put(
            &[&[3], &[0xfb], &[5], &[id], &[3], &[idx as u8 + 1]],
            OwnedNode::leaf(Vec::new(), pred),
        );
    }
}

/// Indexed range/inequality/mixed-Cartesian/hybrid hops and bounded
/// `RelatedFirst` scans pin download counts and match `related_by_scan`
/// across edge values (negatives, zero, fractions, guard digits, `"abc"`,
/// `"?"`, empty values, dates, times, timestamps, and date-only timestamps).
#[test]
fn indexed_range_inequality_mixed_cartesian_and_first_bound_downloads_and_match_scan() {
    use om_data::calc::{Ctx, Date};
    use om_data::host::{related_by_scan, MemorySource};

    const N_TARGET: u64 = 1_200;
    const IDX_ALL: u32 = 0x8000_0000;
    const UNSTORED: u32 = 0x0002_0000;
    const NO_IDX: u32 = 0x0000_0000;

    // Extra fields on Tasks (source) and Notes (target).
    const T_NUM: u64 = 0x20;
    const T_DATE: u64 = 0x21;
    const T_TIME: u64 = 0x22;
    const T_TS: u64 = 0x23;
    const T_CALC_SRC: u64 = 0x24;
    const T_CALC_GUARD: u64 = 0x25;
    const T_LONG_NUM: u64 = 0x26;
    const T_REP_NUM: u64 = 0x27;
    const T_MULTI_TEXT: u64 = 0x28;

    const N_NUM: u64 = 0x30;
    const N_DATE: u64 = 0x31;
    const N_TIME: u64 = 0x32;
    const N_TS: u64 = 0x33;
    const N_UNIDX_CALC: u64 = 0x34;
    const N_LONG_NUM: u64 = 0x35;
    const N_REP_NUM: u64 = 0x36;
    const N_MULTI_TEXT: u64 = 0x37;

    // Extra occurrences.
    const OCC_NE_NUM: u64 = 0xd0_0101;
    const OCC_LT_NUM: u64 = 0xd0_0102;
    const OCC_GE_NUM_GUARD: u64 = 0xd0_0103;
    const OCC_LT_DATE: u64 = 0xd0_0104;
    const OCC_GT_TIME: u64 = 0xd0_0105;
    const OCC_LE_TS: u64 = 0xd0_0106;
    const OCC_CALC_SRC_LT: u64 = 0xd0_0107;
    const OCC_MIXED_CART: u64 = 0xd0_0108;
    const OCC_TEXT_NE: u64 = 0xd0_0109;
    const OCC_UNIDX_TARGET: u64 = 0xd0_010a;
    const OCC_HOP1: u64 = 0xd0_010b;
    const OCC_HOP2_SCAN: u64 = 0xd0_010c;
    const OCC_LONG_EQ: u64 = 0xd0_010d;
    const OCC_LONG_NE: u64 = 0xd0_010e;
    const OCC_REP_NE: u64 = 0xd0_010f;
    const OCC_REP_LT: u64 = 0xd0_0110;
    const OCC_MULTI_TGT_EQ: u64 = 0xd0_0111;
    const OCC_MULTI_SRC_AND_RANGE: u64 = 0xd0_0112;
    const OCC_MULTI_SRC_ONLY: u64 = 0xd0_0113;

    let mut root = fixture::tree(&[], true);
    let names = fixture::names();
    fixture::add_field(&mut root, TABLE, T_NUM, "SrcNum", 1, 2, 0, IDX_ALL, 0);
    fixture::add_field(&mut root, TABLE, T_DATE, "SrcDate", 1, 3, 0, IDX_ALL, 0);
    fixture::add_field(&mut root, TABLE, T_TIME, "SrcTime", 1, 4, 0, IDX_ALL, 0);
    fixture::add_field(&mut root, TABLE, T_TS, "SrcTs", 1, 5, 0, IDX_ALL, 0);
    fixture::add_field(
        &mut root, TABLE, T_CALC_SRC, "SrcCalc", 2, 2, 0, UNSTORED, 0,
    );
    fixture::add_field(
        &mut root,
        TABLE,
        T_CALC_GUARD,
        "SrcGuard",
        2,
        2,
        0,
        UNSTORED,
        0,
    );
    fixture::add_field(
        &mut root,
        TABLE,
        T_LONG_NUM,
        "SrcLongNum",
        1,
        2,
        0,
        IDX_ALL,
        0,
    );
    fixture::add_field(
        &mut root,
        TABLE,
        T_REP_NUM,
        "SrcRepNum",
        1,
        2,
        0,
        IDX_ALL,
        0,
    );
    fixture::set_field_repetitions(&mut root, TABLE, T_REP_NUM, 2);
    fixture::add_field(
        &mut root,
        TABLE,
        T_MULTI_TEXT,
        "SrcMultiText",
        1,
        1,
        0,
        IDX_ALL,
        0,
    );
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, OCCURRENCE),
        T_CALC_SRC,
        5,
        "100 + 50",
    );
    // Computed value with guard digits beyond precision 16: equals 10 at display precision.
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, OCCURRENCE),
        T_CALC_GUARD,
        5,
        "10 + ( 1 / 100000000000000000 )",
    );

    fixture::add_field(&mut root, NOTES, N_NUM, "TgtNum", 1, 2, 0, IDX_ALL, 0);
    fixture::add_field(&mut root, NOTES, N_DATE, "TgtDate", 1, 3, 0, IDX_ALL, 0);
    fixture::add_field(&mut root, NOTES, N_TIME, "TgtTime", 1, 4, 0, IDX_ALL, 0);
    fixture::add_field(&mut root, NOTES, N_TS, "TgtTs", 1, 5, 0, IDX_ALL, 0);
    fixture::add_field(
        &mut root,
        NOTES,
        N_UNIDX_CALC,
        "TgtUnidx",
        2,
        2,
        0,
        NO_IDX,
        0,
    );
    fixture::add_field(
        &mut root,
        NOTES,
        N_LONG_NUM,
        "TgtLongNum",
        1,
        2,
        0,
        IDX_ALL,
        0,
    );
    fixture::add_field(
        &mut root,
        NOTES,
        N_REP_NUM,
        "TgtRepNum",
        1,
        2,
        0,
        IDX_ALL,
        0,
    );
    fixture::set_field_repetitions(&mut root, NOTES, N_REP_NUM, 2);
    fixture::add_field(
        &mut root,
        NOTES,
        N_MULTI_TEXT,
        "TgtMultiText",
        1,
        1,
        0,
        IDX_ALL,
        0,
    );
    fixture::add_formula(
        &mut root,
        &names,
        (NOTES, NOTES_OCCURRENCE),
        N_UNIDX_CALC,
        5,
        "1",
    );
    fixture::set_field_options(&mut root, NOTES, BODY, IDX_ALL);

    // Long (> 200-digit) Number keys that share the same 102-byte decimal_key.
    let long_x = format!("1.{}1", "0".repeat(210));
    let long_y = format!("1.{}2", "0".repeat(210));

    // Populate source record 1.
    put(&mut root, TABLE, 1, NAME, "MatchText");
    put(&mut root, TABLE, 1, T_NUM, "0");
    put(&mut root, TABLE, 1, T_DATE, "1/15/2026");
    put(&mut root, TABLE, 1, T_TIME, "12:00:00");
    put(&mut root, TABLE, 1, T_TS, "1/15/2026 12:00:00");
    put(&mut root, TABLE, 1, T_LONG_NUM, &long_x);
    put(&mut root, TABLE, 1, T_REP_NUM, "10");
    put(&mut root, TABLE, 1, T_REP_NUM * 256 + 2, "20");
    put(
        &mut root,
        TABLE,
        1,
        T_MULTI_TEXT,
        "Miss\rMatchText\u{2028}Also",
    );

    // Populate 1,200 target rows in Notes, including edge cases on rows 1..=12.
    let mut rids = om_hbam::RidList::new();
    for id in 1..=N_TARGET {
        rids.insert(id);
        put(
            &mut root,
            NOTES,
            id,
            BODY,
            if id == 1 { "MatchText" } else { "OtherText" },
        );
        let (num, date, time, ts, unidx) = match id {
            1 => ("-5.5", "1/1/2025", "-1:00:00", "1/1/2025 0:00:00", "99"),
            2 => ("0", "1/15/2026", "0:00:00", "1/15/2026 12:00:00", "99"),
            3 => (
                "10",
                "1/16/2026",
                "12:00:00",
                "1/15/2026 12:00:00.000001",
                "99",
            ),
            4 => (
                "10.000000000000000001",
                "1/20/2026",
                "12:00:00.0000005",
                "1/15/2026", // date-only timestamp (indexes midnight + fe ff)
                "0",
            ),
            5 => ("abc", "abc", "abc", "abc", "0"), // invalid (fe ff); Number "abc" compares as 0
            6 => ("?", "?", "?", "?", "99"),        // invalid (fe ff); Number "?" is Unordered
            7 => ("", "", "", "", "99"),            // empty (01)
            8 => ("150.5", "2/1/2026", "25:30:00.5", "2/1/2026 8:00:00", "99"),
            9 => (
                "10.00000000000001",
                "1/14/2026",
                "11:59:59.999999",
                "1/15/2026 11:59:59.999999",
                "99",
            ),
            _ => ("0", "1/15/2026", "12:00:00", "1/15/2026 12:00:00", "99"),
        };
        put(&mut root, NOTES, id, N_NUM, num);
        put(&mut root, NOTES, id, N_DATE, date);
        put(&mut root, NOTES, id, N_TIME, time);
        put(&mut root, NOTES, id, N_TS, ts);
        put(&mut root, NOTES, id, N_UNIDX_CALC, unidx);
        let long_val: &str = match id {
            1 => &long_y,
            2 => &long_x,
            3 => "1",
            _ => "2",
        };
        put(&mut root, NOTES, id, N_LONG_NUM, long_val);
        let (rep1, rep2) = match id {
            1 => ("10", ""),
            2 => ("20", ""),
            3 => ("10", "25"),
            4 => ("10", "abc"),
            5 => ("", "15"),
            _ => ("5", ""),
        };
        put(&mut root, NOTES, id, N_REP_NUM, rep1);
        if !rep2.is_empty() {
            put(&mut root, NOTES, id, N_REP_NUM * 256 + 2, rep2);
        }
        let multi = match id {
            3 | 5 => "Other\rMatchText\u{2028}Tail",
            8 => "OnlyTail\rAlso",
            _ => "Unrelated",
        };
        put(&mut root, NOTES, id, N_MULTI_TEXT, multi);
    }
    root.put(&[&uint_segment(NOTES), &[0x0d]], rids.to_node(vec![0x0d]));

    // Add all test occurrences and relationships.
    for (occ, name, table) in [
        (OCC_NE_NUM, "NeNum", NOTES),
        (OCC_LT_NUM, "LtNum", NOTES),
        (OCC_GE_NUM_GUARD, "GeGuard", NOTES),
        (OCC_LT_DATE, "LtDate", NOTES),
        (OCC_GT_TIME, "GtTime", NOTES),
        (OCC_LE_TS, "LeTs", NOTES),
        (OCC_CALC_SRC_LT, "CalcSrcLt", NOTES),
        (OCC_MIXED_CART, "MixedCart", NOTES),
        (OCC_TEXT_NE, "TextNe", NOTES),
        (OCC_UNIDX_TARGET, "UnidxTarget", NOTES),
        (OCC_HOP1, "Hop1", NOTES),
        (OCC_HOP2_SCAN, "Hop2Scan", TABLE),
        (OCC_LONG_EQ, "LongEq", NOTES),
        (OCC_LONG_NE, "LongNe", NOTES),
        (OCC_REP_NE, "RepNe", NOTES),
        (OCC_REP_LT, "RepLt", NOTES),
        (OCC_MULTI_TGT_EQ, "MultiTgtEq", NOTES),
        (OCC_MULTI_SRC_AND_RANGE, "MultiSrcRange", NOTES),
        (OCC_MULTI_SRC_ONLY, "MultiSrcOnly", NOTES),
    ] {
        fixture::add_occurrence(&mut root, occ, name, table);
    }
    // Relationship ops: 0 =, 1 !=, 2 <, 3 <=, 4 >, 5 >=, 6 x
    add_rel_predicates(
        &mut root,
        20,
        OCCURRENCE,
        OCC_NE_NUM,
        &[(1, T_NUM, N_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        21,
        OCCURRENCE,
        OCC_LT_NUM,
        &[(2, T_NUM, N_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        22,
        OCCURRENCE,
        OCC_GE_NUM_GUARD,
        &[(5, T_CALC_GUARD, N_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        23,
        OCCURRENCE,
        OCC_LT_DATE,
        &[(2, T_DATE, N_DATE)],
        None,
    );
    add_rel_predicates(
        &mut root,
        24,
        OCCURRENCE,
        OCC_GT_TIME,
        &[(4, T_TIME, N_TIME)],
        None,
    );
    add_rel_predicates(
        &mut root,
        25,
        OCCURRENCE,
        OCC_LE_TS,
        &[(3, T_TS, N_TS)],
        None,
    );
    add_rel_predicates(
        &mut root,
        26,
        OCCURRENCE,
        OCC_CALC_SRC_LT,
        &[(2, T_CALC_SRC, N_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        27,
        OCCURRENCE,
        OCC_MIXED_CART,
        &[(6, NAME, BODY), (0, T_NUM, N_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        28,
        OCCURRENCE,
        OCC_TEXT_NE,
        &[(1, NAME, BODY)],
        None,
    );
    add_rel_predicates(
        &mut root,
        29,
        OCCURRENCE,
        OCC_UNIDX_TARGET,
        &[(0, T_NUM, N_UNIDX_CALC)],
        None,
    );
    // 2-hop hybrid: Tasks -> Hop1 (indexed Number < 150 -> only row 8) -> Hop2Scan (Text != on Tasks, 2 rows).
    add_rel_predicates(
        &mut root,
        30,
        OCCURRENCE,
        OCC_HOP1,
        &[(2, T_CALC_SRC, N_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        31,
        OCC_HOP1,
        OCC_HOP2_SCAN,
        &[(1, BODY, NAME)],
        None,
    );
    add_rel_predicates(
        &mut root,
        32,
        OCCURRENCE,
        OCC_LONG_EQ,
        &[(0, T_LONG_NUM, N_LONG_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        33,
        OCCURRENCE,
        OCC_LONG_NE,
        &[(1, T_LONG_NUM, N_LONG_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        34,
        OCCURRENCE,
        OCC_REP_NE,
        &[(1, T_REP_NUM, N_REP_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        35,
        OCCURRENCE,
        OCC_REP_LT,
        &[(2, T_REP_NUM, N_REP_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        36,
        OCCURRENCE,
        OCC_MULTI_TGT_EQ,
        &[(0, NAME, N_MULTI_TEXT)],
        None,
    );
    add_rel_predicates(
        &mut root,
        37,
        OCCURRENCE,
        OCC_MULTI_SRC_AND_RANGE,
        &[(0, T_MULTI_TEXT, N_MULTI_TEXT), (2, T_NUM, N_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        38,
        OCCURRENCE,
        OCC_MULTI_SRC_ONLY,
        &[(0, T_MULTI_TEXT, N_MULTI_TEXT)],
        None,
    );

    let host = Host::new("range-bounds-parity", vec![(FILE, root)]);
    // Warm all target value indexes on Notes with one initial pass on a throwaway
    // provider, then measure bounded downloads on a fresh provider.
    {
        let mut warm = host.open(FILE);
        for occ in [
            OCC_NE_NUM,
            OCC_LT_DATE,
            OCC_GT_TIME,
            OCC_LE_TS,
            OCC_TEXT_NE,
            OCC_LONG_EQ,
            OCC_REP_NE,
            OCC_MULTI_TGT_EQ,
        ] {
            let _ = warm.calc_data(&[need(1, occ)]).unwrap();
        }
    }
    let mut provider = host.open(FILE);

    let note_rows = || -> usize {
        host.captures
            .row_downloads()
            .iter()
            .filter(|(_, table, _)| *table == NOTES)
            .map(|(_, _, n)| n)
            .sum()
    };

    // 1. Check bounded downloads for every indexed RelatedIds scenario (must NOT scan 1,200 rows).
    let indexed_occs = [
        ("num !=", OCC_NE_NUM),
        ("num <", OCC_LT_NUM),
        ("num >= (guard digits)", OCC_GE_NUM_GUARD),
        ("date <", OCC_LT_DATE),
        ("time >", OCC_GT_TIME),
        ("timestamp <=", OCC_LE_TS),
        ("calc src < num", OCC_CALC_SRC_LT),
        ("mixed x + =", OCC_MIXED_CART),
        ("long num (>200 digits) =", OCC_LONG_EQ),
        ("long num (>200 digits) !=", OCC_LONG_NE),
        ("repeating src/tgt num !=", OCC_REP_NE),
        ("repeating src/tgt num <", OCC_REP_LT),
        ("multiline target text =", OCC_MULTI_TGT_EQ),
        ("multiline src text = with num <", OCC_MULTI_SRC_AND_RANGE),
    ];
    let mut actual_ids = std::collections::BTreeMap::new();
    for (label, occ) in indexed_occs {
        let before = note_rows();
        let data = provider.calc_data(&[need(1, occ)]).unwrap();
        let downloaded = note_rows() - before;
        assert!(
            downloaded <= 10,
            "{label}: downloaded {downloaded} target rows (expected only borderline edge rows, not a full scan)"
        );
        actual_ids.insert(occ, ids(&data, 1, occ));
    }

    // 2. Check 2-hop hybrid: Hop 1 (indexed) downloads at most 10 rows (never 1,200),
    //    Hop 2 scans only Tasks (2 rows).
    let before = note_rows();
    let hop2 = provider.calc_data(&[need(1, OCC_HOP2_SCAN)]).unwrap();
    let hop2_note_rows = note_rows() - before;
    assert!(
        hop2_note_rows <= 10,
        "2-hop hybrid downloaded {hop2_note_rows} Notes rows instead of keeping Hop 1 indexed"
    );
    actual_ids.insert(OCC_HOP2_SCAN, ids(&hop2, 1, OCC_HOP2_SCAN));

    // 3. Check bounded RelatedFirst on ALL indexed occurrences, 2-hop hybrid,
    //    and scan-bound relationships on fresh providers.
    let mut actual_first = std::collections::BTreeMap::new();
    for (label, occ) in indexed_occs
        .iter()
        .copied()
        .chain([("2-hop hybrid", OCC_HOP2_SCAN)])
    {
        let mut fresh = host.open(FILE);
        let before = note_rows();
        let data = fresh
            .calc_data(&[CalcNeed::RelatedFirst {
                from: OCCURRENCE,
                record: 1,
                to: occ,
            }])
            .unwrap();
        let downloaded = note_rows() - before;
        assert!(
            downloaded <= 10,
            "{label} RelatedFirst downloaded {downloaded} Notes rows"
        );
        actual_first.insert(occ, data.related_first[&(OCCURRENCE, 1, occ)]);
    }
    for (label, occ) in [
        ("text !=", OCC_TEXT_NE),
        ("unindexed calc target", OCC_UNIDX_TARGET),
        ("multiline src text = alone", OCC_MULTI_SRC_ONLY),
    ] {
        // Fresh provider so earlier borderline row downloads do not mask a full scan.
        let mut fresh = host.open(FILE);
        let before = note_rows();
        let data = fresh
            .calc_data(&[CalcNeed::RelatedFirst {
                from: OCCURRENCE,
                record: 1,
                to: occ,
            }])
            .unwrap();
        let downloaded = note_rows() - before;
        assert!(
            downloaded <= 16,
            "{label} RelatedFirst downloaded {downloaded} rows (expected <= 16 in first progressive batch)"
        );
        actual_first.insert(occ, data.related_first[&(OCCURRENCE, 1, occ)]);
    }

    let multi_src_ids = provider.calc_data(&[need(1, OCC_MULTI_SRC_ONLY)]).unwrap();
    actual_ids.insert(
        OCC_MULTI_SRC_ONLY,
        ids(&multi_src_ids, 1, OCC_MULTI_SRC_ONLY),
    );

    // 4. Differential parity check: download the entire dataset into a MemorySource
    //    and verify EVERY indexed and bounded-first answer equals `related_by_scan`.
    let schema = provider.calc_schema().unwrap().unwrap();
    let mut mem = MemorySource::new();
    let all_tasks: Vec<u64> = provider
        .calc_data(&[CalcNeed::Records { table: TABLE }])
        .unwrap()
        .tables[&TABLE]
        .to_vec();
    let all_notes: Vec<u64> = provider
        .calc_data(&[CalcNeed::Records { table: NOTES }])
        .unwrap()
        .tables[&NOTES]
        .to_vec();
    let mut all_needs: Vec<CalcNeed> = all_tasks
        .iter()
        .map(|&r| CalcNeed::Record {
            table: TABLE,
            record: r,
        })
        .collect();
    all_needs.extend(all_notes.iter().map(|&r| CalcNeed::Record {
        table: NOTES,
        record: r,
    }));
    let dump = provider.calc_data(&all_needs).unwrap();
    for (table, ids_in_order) in [(TABLE, &all_tasks), (NOTES, &all_notes)] {
        for &id in ids_in_order {
            if let Some(Some(row)) = dump.records.get(&(table, id)) {
                mem.put_record(table, id, (**row).clone());
            }
        }
    }
    let cx = Ctx::new(&schema.locale, Date::from_ymd(2026, 1, 15).unwrap());

    for (label, occ) in indexed_occs.iter().copied().chain([
        ("2-hop hybrid", OCC_HOP2_SCAN),
        ("multiline src text = alone", OCC_MULTI_SRC_ONLY),
    ]) {
        let expected = related_by_scan(&mem, &schema, OCCURRENCE, 1, occ, &cx)
            .unwrap()
            .to_vec();
        assert_eq!(
            actual_ids[&occ], expected,
            "{label}: indexed/hybrid result differed from related_by_scan"
        );
    }
    for (label, occ) in indexed_occs.iter().copied().chain([
        ("2-hop hybrid", OCC_HOP2_SCAN),
        ("text !=", OCC_TEXT_NE),
        ("unindexed calc target", OCC_UNIDX_TARGET),
        ("multiline src text = alone", OCC_MULTI_SRC_ONLY),
    ]) {
        let expected = related_by_scan(&mem, &schema, OCCURRENCE, 1, occ, &cx)
            .unwrap()
            .first()
            .copied();
        assert_eq!(
            actual_first[&occ], expected,
            "{label}: RelatedFirst result differed from related_by_scan"
        );
    }
}

/// During a running script (`calc_data_without_scans`), bulk reads from a
/// sorted `x` relationship or an eager `CalcNeed::Related` over `x` defer
/// without downloading target rows, while a small multi-hop read (<= 8
/// uncached intermediate records) proceeds without deferring.
#[test]
fn without_scans_defers_sorted_and_eager_cartesian_and_allows_small_hops() {
    const SORTED_X: u64 = 0xd0_0120;
    const EAGER_X: u64 = 0xd0_0121;
    const SMALL_HOP1: u64 = 0xd0_0122;
    const SMALL_HOP2: u64 = 0xd0_0123;
    const N_NOTES: u64 = 200;

    let mut root = fixture::tree(&[], true);
    fixture::set_field_options(&mut root, NOTES, BODY, 0x8000_0000);
    fixture::set_field_options(&mut root, TABLE, NAME, 0x8000_0000);
    let mut rids = om_hbam::RidList::new();
    for id in 1..=N_NOTES {
        rids.insert(id);
        put(
            &mut root,
            NOTES,
            id,
            BODY,
            if id <= 5 { "Write tests" } else { "Other" },
        );
    }
    root.put(&[&uint_segment(NOTES), &[0x0d]], rids.to_node(vec![0x0d]));

    for (occ, name, table) in [
        (SORTED_X, "SortedX", NOTES),
        (EAGER_X, "EagerX", NOTES),
        (SMALL_HOP1, "SmallHop1", NOTES),
        (SMALL_HOP2, "SmallHop2", TABLE),
    ] {
        fixture::add_occurrence(&mut root, occ, name, table);
    }
    // Sort spec on Notes::Body ascending.
    let sort_spec = om_data::specs::SortSpec {
        keep_sorted: false,
        blanks_last: false,
        fields: vec![om_data::specs::SortEntry {
            field: om_data::specs::SpecField {
                occurrence: Some(SORTED_X),
                field: BODY,
                repetition: 1,
            },
            descending: false,
            value_list: None,
            locale: 0,
            summary: None,
        }],
    };
    add_rel_predicates(
        &mut root,
        40,
        OCCURRENCE,
        SORTED_X,
        &[(6, NAME, BODY)],
        Some(sort_spec),
    );
    add_rel_predicates(&mut root, 41, OCCURRENCE, EAGER_X, &[(6, NAME, BODY)], None);
    // 2-hop where hop 1 returns 5 uncached Notes rows (<= 32) and hop 2 is indexed on Tasks::Name.
    add_rel_predicates(
        &mut root,
        42,
        OCCURRENCE,
        SMALL_HOP1,
        &[(0, NAME, BODY)],
        None,
    );
    add_rel_predicates(
        &mut root,
        43,
        SMALL_HOP1,
        SMALL_HOP2,
        &[(0, BODY, NAME)],
        None,
    );

    let host = Host::new("without-scans-bulk-guards", vec![(FILE, root)]);
    let mut provider = host.open(FILE);
    // Warm both value indexes.
    for (table, field) in [(NOTES, BODY), (TABLE, NAME)] {
        let _ = provider
            .calc_data(&[CalcNeed::Lookup {
                table,
                field,
                text: "Write tests".into(),
            }])
            .unwrap();
    }

    let note_rows = || -> usize {
        host.captures
            .row_downloads()
            .iter()
            .filter(|(_, table, _)| *table == NOTES)
            .map(|(_, _, n)| n)
            .sum()
    };

    let sorted_need = need(1, SORTED_X);
    let eager_need = CalcNeed::Related {
        from: OCCURRENCE,
        record: 1,
        to: EAGER_X,
    };
    let small_hop_need = need(1, SMALL_HOP2);

    let before = note_rows();
    let answer = provider
        .calc_data_without_scans(
            &[
                sorted_need.clone(),
                eager_need.clone(),
                small_hop_need.clone(),
            ],
            &CalcCancel::default(),
        )
        .unwrap();
    let downloaded = note_rows() - before;

    assert_eq!(answer.deferred, [sorted_need, eager_need]);
    assert!(
        answer.has(&small_hop_need),
        "5-row intermediate hop should not defer"
    );
    assert_eq!(ids(&answer, 1, SMALL_HOP2), [1]);
    assert_eq!(
        downloaded, 5,
        "only the 5 intermediate rows, never the 200-row Cartesian tables"
    );
}

/// Regression test for #1493 blocking findings: sets narrowed by a
/// value-indexed `=` predicate (Number, Time, Timestamp; even with 40+
/// definite matches) must keep answering between script steps
/// (`calc_data_without_scans`), including when sorted, followed by a second
/// indexed `=` hop, or requested eagerly.
#[test]
fn indexed_number_sets_are_answered_between_script_steps() {
    const T_NUM: u64 = 0x20;
    const T_TIME: u64 = 0x21;
    const T_TS: u64 = 0x22;
    const N_NUM: u64 = 0x30;
    const N_TIME: u64 = 0x31;
    const N_TS: u64 = 0x32;
    const SORTED_EQ: u64 = 0xd0_0130;
    const HOP1: u64 = 0xd0_0131;
    const HOP2: u64 = 0xd0_0132;
    const EAGER_EQ: u64 = 0xd0_0133;
    const SORTED_TIME_EQ: u64 = 0xd0_0134;
    const SORTED_TS_EQ: u64 = 0xd0_0135;

    let mut root = fixture::tree(&[], true);
    fixture::add_field(&mut root, TABLE, T_NUM, "SrcNum", 1, 2, 0, 0x8000_0000, 0);
    fixture::add_field(&mut root, TABLE, T_TIME, "SrcTime", 1, 4, 0, 0x8000_0000, 0);
    fixture::add_field(&mut root, TABLE, T_TS, "SrcTs", 1, 5, 0, 0x8000_0000, 0);
    fixture::add_field(&mut root, NOTES, N_NUM, "TgtNum", 1, 2, 0, 0x8000_0000, 0);
    fixture::add_field(&mut root, NOTES, N_TIME, "TgtTime", 1, 4, 0, 0x8000_0000, 0);
    fixture::add_field(&mut root, NOTES, N_TS, "TgtTs", 1, 5, 0, 0x8000_0000, 0);
    put(&mut root, TABLE, 1, T_NUM, "7");
    put(&mut root, TABLE, 1, T_TIME, "12:00:00");
    put(&mut root, TABLE, 1, T_TS, "1/15/2026 12:00:00");
    put(&mut root, TABLE, 2, T_NUM, "9");
    let mut rids = om_hbam::RidList::new();
    for id in 1..=100u64 {
        rids.insert(id);
        put(&mut root, NOTES, id, BODY, &format!("n{:03}", 200 - id));
        put(
            &mut root,
            NOTES,
            id,
            N_NUM,
            if id <= 40 { "7" } else { "8" },
        );
        put(
            &mut root,
            NOTES,
            id,
            N_TIME,
            if id <= 40 { "12:00:00" } else { "13:00:00" },
        );
        put(
            &mut root,
            NOTES,
            id,
            N_TS,
            if id <= 40 {
                "1/15/2026 12:00:00"
            } else {
                "1/16/2026 12:00:00"
            },
        );
    }
    root.put(&[&uint_segment(NOTES), &[0x0d]], rids.to_node(vec![0x0d]));

    for (occ, name, table) in [
        (SORTED_EQ, "SortedEq", NOTES),
        (HOP1, "EqHop1", NOTES),
        (HOP2, "EqHop2", TABLE),
        (EAGER_EQ, "EagerEq", NOTES),
        (SORTED_TIME_EQ, "SortedTimeEq", NOTES),
        (SORTED_TS_EQ, "SortedTsEq", NOTES),
    ] {
        fixture::add_occurrence(&mut root, occ, name, table);
    }
    let sort_body = |occ| om_data::specs::SortSpec {
        keep_sorted: false,
        blanks_last: false,
        fields: vec![om_data::specs::SortEntry {
            field: om_data::specs::SpecField {
                occurrence: Some(occ),
                field: BODY,
                repetition: 1,
            },
            descending: false,
            value_list: None,
            locale: 0,
            summary: None,
        }],
    };
    add_rel_predicates(
        &mut root,
        50,
        OCCURRENCE,
        SORTED_EQ,
        &[(0, T_NUM, N_NUM)],
        Some(sort_body(SORTED_EQ)),
    );
    add_rel_predicates(&mut root, 51, OCCURRENCE, HOP1, &[(0, T_NUM, N_NUM)], None);
    add_rel_predicates(&mut root, 52, HOP1, HOP2, &[(0, N_NUM, T_NUM)], None);
    add_rel_predicates(
        &mut root,
        53,
        OCCURRENCE,
        EAGER_EQ,
        &[(0, T_NUM, N_NUM)],
        None,
    );
    add_rel_predicates(
        &mut root,
        54,
        OCCURRENCE,
        SORTED_TIME_EQ,
        &[(0, T_TIME, N_TIME)],
        Some(sort_body(SORTED_TIME_EQ)),
    );
    add_rel_predicates(
        &mut root,
        55,
        OCCURRENCE,
        SORTED_TS_EQ,
        &[(0, T_TS, N_TS)],
        Some(sort_body(SORTED_TS_EQ)),
    );

    let host = Host::new("indexed-between-script-steps", vec![(FILE, root)]);
    {
        let mut warm = host.open(FILE);
        for occ in [SORTED_EQ, HOP2, SORTED_TIME_EQ, SORTED_TS_EQ] {
            warm.calc_data(&[need(1, occ)]).unwrap();
        }
    }
    let expected_sorted: Vec<u64> = (1..=40).rev().collect();
    for (label, occ) in [
        ("Number =", SORTED_EQ),
        ("Time =", SORTED_TIME_EQ),
        ("Timestamp =", SORTED_TS_EQ),
    ] {
        let mut fresh = host.open(FILE);
        let sorted_need = need(1, occ);
        let answer = fresh
            .calc_data_without_scans(&[sorted_need], &CalcCancel::default())
            .unwrap();
        assert!(
            answer.deferred.is_empty(),
            "{label} sorted set deferred: {:?}",
            answer.deferred
        );
        assert_eq!(ids(&answer, 1, occ), expected_sorted);
    }

    let mut provider = host.open(FILE);
    let hop2_need = need(1, HOP2);
    let eager_need = CalcNeed::Related {
        from: OCCURRENCE,
        record: 1,
        to: EAGER_EQ,
    };
    let answer = provider
        .calc_data_without_scans(
            &[hop2_need.clone(), eager_need.clone()],
            &CalcCancel::default(),
        )
        .unwrap();
    assert!(
        answer.deferred.is_empty(),
        "deferred: {:?}",
        answer.deferred
    );
    assert_eq!(ids(&answer, 1, HOP2), [1]);
    assert!(answer.has(&eager_need));
    assert_eq!(
        answer.related[&(OCCURRENCE, 1, EAGER_EQ)].to_vec(),
        (1..=40).collect::<Vec<u64>>()
    );
}

/// Regression test for #1493 round-2 blocking finding 2: when an index hop has
/// no usable `=` clause and produces borderline candidates (a range beside an
/// unindexed/non-`=` predicate, or a multi-line Text source key beside a
/// range), `calc_data_without_scans` must defer past the uncached allowance
/// with zero target row downloads rather than downloading every candidate.
#[test]
fn borderline_only_range_hops_defer_between_script_steps() {
    const N_TARGET: u64 = 300;
    const T_NUM: u64 = 0x20;
    const T_MULTI: u64 = 0x21;
    const N_NUM: u64 = 0x30;
    const RANGE_AND_TEXT_NE: u64 = 0xd0_0140;
    const MULTI_TEXT_AND_RANGE: u64 = 0xd0_0141;

    let mut root = fixture::tree(&[], true);
    fixture::add_field(&mut root, TABLE, T_NUM, "SrcNum", 1, 2, 0, 0x8000_0000, 0);
    fixture::add_field(
        &mut root,
        TABLE,
        T_MULTI,
        "SrcMulti",
        1,
        1,
        0,
        0x8000_0000,
        0,
    );
    fixture::add_field(&mut root, NOTES, N_NUM, "TgtNum", 1, 2, 0, 0x8000_0000, 0);
    put(&mut root, TABLE, 1, NAME, "Target");
    put(&mut root, TABLE, 1, T_NUM, "100");
    put(&mut root, TABLE, 1, T_MULTI, "Miss\rMatch\u{2028}Also");

    let mut rids = om_hbam::RidList::new();
    for id in 1..=N_TARGET {
        rids.insert(id);
        put(
            &mut root,
            NOTES,
            id,
            BODY,
            if id == N_TARGET { "Match" } else { "Other" },
        );
        put(&mut root, NOTES, id, N_NUM, "1");
    }
    root.put(&[&uint_segment(NOTES), &[0x0d]], rids.to_node(vec![0x0d]));

    for (occ, name) in [
        (RANGE_AND_TEXT_NE, "RangeAndTextNe"),
        (MULTI_TEXT_AND_RANGE, "MultiTextAndRange"),
    ] {
        fixture::add_occurrence(&mut root, occ, name, NOTES);
    }
    // Op 4 = `>`, op 1 = `!=`, op 0 = `=`.
    add_rel_predicates(
        &mut root,
        60,
        OCCURRENCE,
        RANGE_AND_TEXT_NE,
        &[(4, T_NUM, N_NUM), (1, NAME, BODY)],
        None,
    );
    add_rel_predicates(
        &mut root,
        61,
        OCCURRENCE,
        MULTI_TEXT_AND_RANGE,
        &[(0, T_MULTI, BODY), (4, T_NUM, N_NUM)],
        None,
    );

    let host = Host::new("borderline-defer-between-script-steps", vec![(FILE, root)]);
    {
        let mut warm = host.open(FILE);
        for occ in [RANGE_AND_TEXT_NE, MULTI_TEXT_AND_RANGE] {
            warm.calc_data(&[need(1, occ)]).unwrap();
        }
    }

    let note_rows = || -> usize {
        host.captures
            .row_downloads()
            .iter()
            .filter(|(_, table, _)| *table == NOTES)
            .map(|(_, _, n)| n)
            .sum()
    };

    for (label, occ) in [
        ("range + text !=", RANGE_AND_TEXT_NE),
        ("multiline text = + range", MULTI_TEXT_AND_RANGE),
    ] {
        for req in [
            need(1, occ),
            CalcNeed::RelatedFirst {
                from: OCCURRENCE,
                record: 1,
                to: occ,
            },
        ] {
            let mut fresh = host.open(FILE);
            let before = note_rows();
            let answer = fresh
                .calc_data_without_scans(std::slice::from_ref(&req), &CalcCancel::default())
                .unwrap();
            let downloaded = note_rows() - before;
            assert_eq!(
                answer.deferred.as_slice(),
                std::slice::from_ref(&req),
                "{label} ({req:?}) should defer between script steps"
            );
            assert_eq!(
                downloaded, 0,
                "{label} ({req:?}) downloaded {downloaded} Notes rows while deferred"
            );
        }
    }

    // Outside a script (`calc_data`), both still answer accurately.
    let mut provider = host.open(FILE);
    let full = provider
        .calc_data(&[need(1, RANGE_AND_TEXT_NE), need(1, MULTI_TEXT_AND_RANGE)])
        .unwrap();
    assert_eq!(
        ids(&full, 1, RANGE_AND_TEXT_NE),
        (1..=N_TARGET).collect::<Vec<u64>>()
    );
    assert_eq!(ids(&full, 1, MULTI_TEXT_AND_RANGE), [N_TARGET]);
}

/// Issue #1714 regressions:
/// 1. `CalcNeed::RelatedFirst` returns the first matching record's body in the
///    same `calc_data` call and skips upfront `op82` when the batch already
///    contacts the connection on the wire.
/// 2. A concurrent edit to a warm parent row is still observed through the
///    piggybacked notification on the wire-contacted read without an upfront `op82`.
/// 3. A deferred sorted indexed read carries its `op86` answer to the follow-up
///    `calc_data` so only one `op86` runs across deferral and completion.
#[test]
fn related_first_fetches_body_skips_redundant_op82_and_reuses_deferred_op86() {
    use fixture::COUNT;
    use om_data::host::CalcCancel;
    use om_data::specs::{SortEntry, SortSpec, SpecField};
    use om_hbam::RidList;

    const OCC_NUM_NE: u64 = 0xd0_0140;
    const OCC_SORTED_LT: u64 = 0xd0_0141;
    const NOTE_NUM: u64 = 3;
    const N_NOTES: u64 = 20;

    let mut root = fixture::tree(&[], true);
    fixture::add_field(
        &mut root,
        NOTES,
        NOTE_NUM,
        "NoteNum",
        1,
        2,
        0,
        0x8000_0000,
        0,
    );
    for id in 1..=N_NOTES {
        put(&mut root, NOTES, id, BODY, &format!("Note {id}"));
        put(&mut root, NOTES, id, NOTE_NUM, &id.to_string());
    }
    let notes_ids: RidList = (1..=N_NOTES).collect();
    root.put(
        &[&uint_segment(NOTES), &[0x0d]],
        notes_ids.to_node(Vec::new()),
    );
    put(&mut root, TABLE, 1, COUNT, "1");

    fixture::add_occurrence(&mut root, OCC_NUM_NE, "NotesNumNe", NOTES);
    fixture::add_occurrence(&mut root, OCC_SORTED_LT, "NotesSortedLt", NOTES);
    fixture::add_relationship(
        &mut root,
        10,
        (OCCURRENCE, COUNT),
        1,
        (OCC_NUM_NE, NOTE_NUM),
    );
    let sort_desc = SortSpec {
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
    add_rel_predicates(
        &mut root,
        11,
        OCCURRENCE,
        OCC_SORTED_LT,
        &[(2, COUNT, NOTE_NUM)],
        Some(sort_desc),
    );

    let host = Host::new("related-first-1714", vec![(FILE, root)]);
    // Warm the number value index first.
    {
        let mut warm = host.open(FILE);
        warm.calc_data(&[need(1, OCC_NUM_NE)]).unwrap();
    }

    let mut reader = host.open(FILE);
    // Preload the source row so `self.calc.page` is warm.
    reader
        .calc_data(&[CalcNeed::Record {
            table: TABLE,
            record: 1,
        }])
        .unwrap();

    // 1. RelatedFirst returns the matching target row body in the same call
    //    with 0 op82 pings (op86 + op92 already contact the host).
    let before = host.captures.transactions().len();
    let first_need = CalcNeed::RelatedFirst {
        from: OCCURRENCE,
        record: 1,
        to: OCC_NUM_NE,
    };
    let ans = reader.calc_data(std::slice::from_ref(&first_need)).unwrap();
    let txns = host.captures.transactions();
    let op82 = txns[before..].iter().filter(|(_, t)| t[0] == 82).count();
    let op86 = txns[before..].iter().filter(|(_, t)| t[0] == 86).count();
    assert_eq!(ans.related_first[&(OCCURRENCE, 1, OCC_NUM_NE)], Some(2));
    assert!(
        matches!(
            ans.records.get(&(NOTES, 2)).and_then(Option::as_deref).and_then(|r| r.get(BODY, 1)),
            Some(om_data::calc::Value::Text(t)) if t.as_str() == "Note 2"
        ),
        "RelatedFirst must return the first matching record body in one calc_data call"
    );
    assert_eq!(op82, 0, "wire-contacted RelatedFirst should send 0 op82");
    assert_eq!(op86, 1, "RelatedFirst should send 1 op86");

    // 2. Concurrent edit to the warm parent row is caught via piggybacked
    //    notifications on the next wire-contacted read (Count 1 -> 2, so first
    //    `Count != NoteNum` match changes from row 2 to row 1).
    let mut writer = host.open(FILE);
    writer.update_record(1, 1, changes("Count", "2")).unwrap();
    let updated = reader
        .calc_data(&[CalcNeed::RelatedFirst {
            from: OCCURRENCE,
            record: 1,
            to: OCC_NUM_NE,
        }])
        .unwrap();
    assert_eq!(updated.related_first[&(OCCURRENCE, 1, OCC_NUM_NE)], Some(1));

    // 3. Deferred sorted indexed read carries its op86 answer to the follow-up
    //    calc_data so only 1 op86 runs across both calls.
    let mut reader2 = host.open(FILE);
    reader2
        .calc_data(&[CalcNeed::Record {
            table: TABLE,
            record: 1,
        }])
        .unwrap();
    let sorted_need = CalcNeed::RelatedIds {
        from: OCCURRENCE,
        record: 1,
        to: OCC_SORTED_LT,
    };
    let before = host.captures.transactions().len();
    let step1 = reader2
        .calc_data_without_scans(std::slice::from_ref(&sorted_need), &CalcCancel::default())
        .unwrap();
    assert_eq!(step1.deferred, std::slice::from_ref(&sorted_need));
    let step2 = reader2
        .calc_data(std::slice::from_ref(&sorted_need))
        .unwrap();
    let txns = host.captures.transactions();
    let defer_op86 = txns[before..].iter().filter(|(_, t)| t[0] == 86).count();
    let defer_op82 = txns[before..].iter().filter(|(_, t)| t[0] == 82).count();
    assert_eq!(
        ids(&step2, 1, OCC_SORTED_LT),
        (3..=N_NOTES).rev().collect::<Vec<u64>>()
    );
    assert_eq!(
        defer_op86, 1,
        "deferred sorted read + follow-up calc_data should run op86 once"
    );
    assert_eq!(defer_op82, 0, "neither call should need an extra op82");
}
