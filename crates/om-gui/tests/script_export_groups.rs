//! A grouped export in the desktop client end to end (the import review's
//! C5): a script on the provider worker sorts the hosted Tasks file of
//! `om-server/tests/fixtures/tasks.rs` by Status and Name and exports it
//! grouped by Status, with summaries by Status (each group's computed once
//! over the sorted found set) and a grand total on the first row only;
//! the native provider against an in-process `om-server`.
mod common;
#[path = "../../om-server/tests/fixtures/tasks.rs"]
mod fixture;
mod hosted;

use std::path::Path;

use fixture::{AVERAGE, NOTE_COUNT as RATED, OCCURRENCE, RUNNING, SHARE, STATUS, TABLE, TOTAL};
use om_hbam::slot::uint_segment;
use om_hbam::{serial, OwnedNode};
use om_scripts::specs::{SortEntry, SortSpec, SpecField};
use om_scripts::{flag, ScriptStep};
use om_transfer::spec::{ExportField, ExportOptions, FieldSpec};
use om_transfer::{ExportCharset, FileType, Profile};

fn sort(fields: &[u64]) -> ScriptStep {
    let entries: Vec<_> = fields.iter().map(|&field| (OCCURRENCE, field)).collect();
    sort_by(&entries)
}

/// Sort Records [Restore; No dialog] by (occurrence, field) entries,
/// ascending.
fn sort_by(entries: &[(u64, u64)]) -> ScriptStep {
    let spec = SortSpec {
        keep_sorted: true,
        blanks_last: false,
        fields: entries
            .iter()
            .map(|&(occurrence, field)| SortEntry {
                field: SpecField {
                    occurrence: Some(occurrence),
                    field,
                    repetition: 1,
                },
                summary: None,
                value_list: None,
                descending: false,
                locale: 0,
            })
            .collect(),
    };
    let mut step = ScriptStep::new(39);
    step.set_data_leaf(0x0a, Some(OwnedNode::leaf([0x0a], spec.encode())));
    step.set_flag(flag::RESTORE, true);
    step.flags |= flag::MENU_SELECTION | flag::NO_INTERACT;
    step
}

/// Sort Records [No dialog] without a stored order: the window's last
/// order again.
fn sort_again() -> ScriptStep {
    let mut step = ScriptStep::new(39);
    step.flags |= flag::MENU_SELECTION | flag::NO_INTERACT;
    step
}

/// Export Records [No dialog; tab-separated UTF-8; grouped by Status] to
/// `$p`.
fn export_grouped() -> ScriptStep {
    let at = |field| FieldSpec::new(OCCURRENCE, field);
    let column = |field, by: Option<u64>| ExportField {
        field: at(field),
        sum_by: by.map_or_else(FieldSpec::none, at),
    };
    let options = ExportOptions {
        fields: vec![
            column(STATUS, None),
            column(fixture::NAME, None),
            column(TOTAL, Some(STATUS)),
            column(RUNNING, Some(STATUS)),
            column(SHARE, Some(STATUS)),
            column(TOTAL, None),
            column(RATED, None),
            column(AVERAGE, Some(STATUS)),
            column(AVERAGE, None),
            column(RUNNING, None),
            column(SHARE, None),
        ],
        group_by: vec![(at(STATUS), 1)],
        formatting: false,
        charset: ExportCharset::Utf8,
        use_name_alias: Some(1),
        field_names: None,
    };
    let mut step = ScriptStep::new(36);
    step.set_data_leaf(0x85, Some(OwnedNode::leaf([0x85], options.encode())));
    step.set_data_leaf(
        0x86,
        Some(OwnedNode::leaf(
            [0x86],
            Profile::new(FileType::TabSeparated).encode(),
        )),
    );
    step.flags |= flag::NO_INTERACT | flag::RESTORE | flag::EXTENDED_DATA | flag::FILE_PATH;
    step.set_data_leaf(0x82, Some(om_scripts::text_node(&[0x82], "$p")));
    step
}

/// Show Custom Dialog [ "Export" ; message ] with an OK button.
fn show(message: &str) -> ScriptStep {
    let mut step = ScriptStep::new(87);
    step.set_calculation(0, Some(&fixture::calculated_calc("\"Export\"")));
    step.set_calculation(1, Some(&fixture::calculated_calc(message)));
    step.set_text(0, Some("OK"));
    step
}

fn set_variable(name: &str, text: &str) -> ScriptStep {
    let mut step = ScriptStep::new(141);
    step.set_text(0, Some(name));
    step.set_calculation(1, Some(&fixture::calculated_calc(text)));
    step
}

/// An occurrence of Notes that no relationship links to Tasks.
const STRAY: u64 = 0xd0_0032;

/// The hosted Tasks file with `scripts`, Status Open for odd ids and Done
/// for even ones, Hours and Part ([`fixture::add_part`]) and the
/// occurrence [`STRAY`], opened in the desktop client.
fn open_tasks(
    name: &str,
    scripts: &[om_scripts::Script],
) -> (common::App, hosted::Hosted, fixture::TempFile) {
    let mut root = fixture::tree(scripts, true);
    fixture::add_tasks(&mut root, 3..=6);
    fixture::add_calculated(&mut root);
    fixture::add_part(&mut root);
    fixture::add_occurrence(&mut root, STRAY, "Stray", fixture::NOTES);
    let t = uint_segment(TABLE);
    // Reuse the fixture's unstored Number and summarize it. Both the
    // exported field and the average need the script's two variables.
    let rated = uint_segment(RATED);
    root.put(
        &[&t, &[3], &[5], &rated, &[16]],
        om_scripts::text_node(&[], "Rated"),
    );
    fixture::add_formula(
        &mut root,
        &fixture::calculated_names(),
        (TABLE, OCCURRENCE),
        RATED,
        5,
        "If ( IsEmpty ( $$rate ) ; -1 ; Count * $$rate + $fee )",
    );
    root.put(
        &[&t, &[3], &[5], &uint_segment(AVERAGE), &[9]],
        OwnedNode::leaf(Vec::new(), fixture::summary_definition(2, 0, RATED, None)),
    );
    for id in 1..=6u64 {
        let status = if id % 2 == 1 { "Open" } else { "Done" };
        root.put(
            &[&t, &[5], &serial::encode(id), &uint_segment(STATUS)],
            om_scripts::text_node(&[], status),
        );
    }
    let file = fixture::TempFile::from_tree(name, &root);
    let hosted = hosted::host_file(
        name,
        Path::new(&file.0),
        fixture::FILE,
        (fixture::ACCOUNT, fixture::PASSWORD),
    );
    let mut app = common::harness(Box::new(hosted.provider()));
    hosted.fill_form(&mut app);
    common::click(&mut app, "Open");
    common::wait_until(&mut app, "hosted file", |app| {
        assert!(app.state().error().is_none(), "native connection failed");
        app.state().is_settled()
    });
    (app, hosted, file)
}

/// Run script `name` from the Scripts menu up to its dialog `label`.
fn run(app: &mut common::App, name: &str, label: &str) {
    common::open_menu(app, "Scripts");
    common::click(app, name);
    common::wait_for_label(app, label);
    common::click(app, "OK");
    common::wait_until(app, "the script to end", |app| {
        !app.state().script_running()
    });
}

/// The file an export wrote to the temporary folder as `name`, removed.
fn take_export(name: &str) -> String {
    let path = std::env::temp_dir()
        .join(format!("OpenMaker-S{}", std::process::id()))
        .join(name);
    let written = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    written
}

fn export_to(name: &str) -> ScriptStep {
    set_variable(
        "$p",
        &format!("\"file:\" & Get ( TemporaryPath ) & \"{name}\""),
    )
}

/// The desktop's query must see the variables of the running script
/// when it reads a calculated column and a summary of that column.
#[test]
fn a_query_reads_script_variables_in_both_a_field_and_its_summary() {
    let scripts = [fixture::script(
        1,
        "Query rates",
        vec![
            set_variable("$$rate", "3"),
            set_variable("$fee", "2"),
            show(
                r#"ExecuteSQLe ( "SELECT Rated, Average FROM Tasks WHERE Name = 'Ship'" ; "|" ; "" )"#,
            ),
        ],
    )];
    let (mut app, _hosted, _file) = open_tasks("query-rates", &scripts);
    // One matching record. Its Count is 5, so Rated and its average are 5 * 3 + 2.
    run(&mut app, "Query rates", "17|17");
}

/// Sorted by Status and Name, then by Stray::Body, Status and Name, whose
/// first entry the sort leaves out (#628). The window keeps the order
/// without that entry, so the second export groups by Status with the
/// same rows, and GetSummary by Status reads the first record's group,
/// Done (#2120). Before, the window kept the whole order: that export
/// failed with 1224 and GetSummary was empty.
///
/// Sorted by Stray::Body alone, the window is sorted by no field: Part,
/// a fraction of total of empty values, is 0 on the first record, as on
/// OpenMaker Server. After Unsort Records and Go to Record [Last], Sort
/// Records without a stored order sorts by that empty order again: the
/// records keep their order, sorted, the first one current. Before, Part
/// was empty and the second sort did nothing (SortState 0, record 6).
#[test]
fn a_grouped_export_summarizes_each_group() {
    let name = format!("om-gui-grouped-{}.tab", std::process::id());
    let unsorted = format!("om-gui-unsorted-{}.tab", std::process::id());
    let other = format!("om-gui-other-sort-{}.tab", std::process::id());
    let left_out = format!("om-gui-left-out-{}.tab", std::process::id());
    let scripts = vec![
        fixture::script(
            1,
            "Export groups",
            vec![
                fixture::on(86, true),
                set_variable("$$rate", "3"),
                set_variable("$fee", "2"),
                export_to(&unsorted),
                export_grouped(),
                sort(&[fixture::NAME]),
                export_to(&other),
                export_grouped(),
                sort(&[STATUS, fixture::NAME]),
                export_to(&name),
                export_grouped(),
                show("\"exported \" & Get ( LastError )"),
            ],
        ),
        fixture::script(
            2,
            "Export left out",
            vec![
                fixture::on(86, true),
                sort_by(&[
                    (STRAY, fixture::BODY),
                    (OCCURRENCE, STATUS),
                    (OCCURRENCE, fixture::NAME),
                ]),
                set_variable("$$rate", "3"),
                set_variable("$fee", "2"),
                export_to(&left_out),
                export_grouped(),
                show(
                    "\"left out \" & Get ( LastError ) & \" \" & \
                     GetSummary ( Tasks::Total ; Tasks::Status )",
                ),
            ],
        ),
        fixture::script(
            3,
            "Left out all",
            vec![
                fixture::on(86, true),
                sort_by(&[(STRAY, fixture::BODY)]),
                set_variable("$r", "Get ( SortState ) & \" [\" & Tasks::Part & \"]\""),
                ScriptStep::new(21),
                fixture::go_to_record(2),
                sort_again(),
                show(
                    "\"all \" & $r & \" / \" & Get ( LastError ) & \" \" & \
                     Get ( SortState ) & \" \" & Get ( RecordNumber ) & \" [\" & \
                     Tasks::Part & \"]\"",
                ),
            ],
        ),
    ];
    let (mut app, _hosted, _file) = open_tasks("grouped-export", &scripts);
    run(&mut app, "Export groups", "exported 0");
    let unsorted = take_export(&unsorted);
    let other = take_export(&other);
    let sorted = take_export(&name);
    // x05 gu and gk: no columns by Status unless sorted by Status.
    // Unsorted, only the first record has grand summaries. With a
    // different sort each row has its own running total and share.
    assert_eq!(
        unsorted,
        "Open\tWrite tests\t26\t11\t15\t26\t1\rDone\tShip\t\t17\t\t\t\r\
         Open\tTask 3\t\t11\t\t\t\rDone\tTask 4\t\t14\t\t\t\r\
         Open\tTask 5\t\t17\t\t\t\rDone\tTask 6\t\t20\t\t\t\r"
    );
    assert_eq!(
        other,
        "Done\tShip\t26\t17\t15\t5\t\rOpen\tTask 3\t26\t11\t15\t8\t\r\
         Done\tTask 4\t26\t14\t15\t12\t\rOpen\tTask 5\t26\t17\t15\t17\t\r\
         Done\tTask 6\t26\t20\t15\t23\t\rOpen\tWrite tests\t26\t11\t15\t26\t\r"
    );
    // Done: Ship 5, Task 4 4, Task 6 6; Open: Task 3 3, Task 5 5, Write
    // tests 3.
    let grouped =
        "Done\tShip\t15\t15\t1\t26\t17\t17\t15\t26\t1\rOpen\tTask 3\t11\t11\t1\t\t11\t13\t\t\t\r";
    assert_eq!(sorted, grouped);
    run(&mut app, "Export left out", "left out 0 15");
    assert_eq!(take_export(&left_out), grouped);
    run(&mut app, "Left out all", "all 1 [0] / 0 1 1 [0]");
}

/// A found set sorted by one script and saved as Excel by another (as
/// Records > Sort and then Share > Save as Excel run): Save Records as
/// Excel [Restore; Records being browsed] restarts the running total and
/// subtotals the fraction at each Status, as the window shows them. Once
/// reported as unsorted values
/// ([#264](https://github.com/OpenMaker-Dev/openmaker/issues/264),
/// [#265](https://github.com/OpenMaker-Dev/openmaker/issues/265)).
#[test]
fn save_records_as_excel_after_a_sort_keeps_the_sorts_groups() {
    let name = format!("om-gui-sorted-{}.xlsx", std::process::id());
    let at = |field| FieldSpec::new(OCCURRENCE, field);
    let column = |field| ExportField {
        field: at(field),
        sum_by: FieldSpec::none(),
    };
    let options = ExportOptions {
        fields: vec![
            column(STATUS),
            column(fixture::NAME),
            column(RUNNING),
            column(SHARE),
            column(RATED),
            column(AVERAGE),
        ],
        group_by: Vec::new(),
        formatting: false,
        charset: ExportCharset::Utf8,
        use_name_alias: Some(1),
        field_names: None,
    };
    let mut excel = ScriptStep::new(143);
    excel.set_data_leaf(0x85, Some(OwnedNode::leaf([0x85], options.encode())));
    // Slot 0 one byte and slot 1 two, the output path in slot 0's path
    // list, as FileMaker Pro stores them (script-steps.md 11.7).
    excel.set_number_bool(0, Some(false));
    excel.set_number_u16(1, Some(1));
    excel.flags |= flag::NO_INTERACT | flag::RESTORE;
    excel.set_path_list("file:$q").unwrap();
    let scripts = vec![
        fixture::script(
            1,
            "Sort tasks",
            vec![sort(&[STATUS, fixture::NAME]), show("\"sorted\"")],
        ),
        fixture::script(
            2,
            "Save rows",
            vec![
                fixture::on(86, true),
                set_variable("$$rate", "6"),
                set_variable("$fee", "1"),
                set_variable("$q", &format!("Get ( TemporaryPath ) & \"{name}\"")),
                excel,
                show("\"exported \" & Get ( LastError )"),
            ],
        ),
    ];
    let (mut app, _hosted, _file) = open_tasks("sorted-excel", &scripts);
    run(&mut app, "Sort tasks", "sorted");
    run(&mut app, "Save rows", "exported 0");
    let path = std::env::temp_dir()
        .join(format!("OpenMaker-S{}", std::process::id()))
        .join(&name);
    let bytes = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    let rows = om_transfer::import::read::workbook(&bytes, 0, "").unwrap();
    let cells: Vec<String> = rows
        .iter()
        .map(|row| row.iter().map(|c| c.concat()).collect::<Vec<_>>().join("|"))
        .collect();
    assert_eq!(
        cells,
        [
            "Status|Name|Running|Share|Rated|Average",
            "Done|Ship|5|.3333333333333333|31|27",
            "Done|Task 4|9|.2666666666666667|25|27",
            "Done|Task 6|15|.4|37|27",
            "Open|Task 3|3|.2727272727272727|19|27",
            "Open|Task 5|8|.4545454545454545|31|27",
            "Open|Write tests|11|.2727272727272727|19|27",
        ]
    );
}
