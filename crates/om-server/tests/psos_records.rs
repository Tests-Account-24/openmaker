//! End to end: server scripts over related records, sorts, stored finds,
//! repetitions and the file's locale (script-runtime.md "Implementation
//! notes (PSOS)"; script-steps.md 11.1, 11.2, 11.8; file-metadata.md 2, 4).
//!
//! The Tasks file of `fixtures/tasks.rs`, extended here: Tasks gets records
//! 3 "alpha" (Count 7) and 4 (no name, Count 1) and a value-indexed text
//! field Tags with three repetitions; Notes gets a text field Task and
//! records 2 "b-note" and 3 "a-note" (Task "Ship") and 4 "w" (Task "Write
//! tests"); relationship 1 joins Tasks::Name = Notes::Task and sorts the
//! notes seen from Tasks by Body; value list 1 holds "Ship", a divider and
//! "Write tests".

#[path = "fixtures/tasks.rs"]
mod fixture;
#[path = "fixtures/server.rs"]
mod server;
#[path = "fixtures/transfer.rs"]
mod transfer;

use fixture::{
    script, TempFile, COUNT, NAME, NOTES, NOTES_LAYOUT, NOTES_OCCURRENCE, OCCURRENCE, TABLE,
};
use om_formula::NameTable;
use om_hbam::slot::uint_segment;
use om_hbam::{serial, OwnedNode, RidList};
use om_scripts::specs::{self, SortEntry, SortSpec, SpecField, StoredRequest};
use om_scripts::{flag, text_node, Calculation, FieldSpec, Script, ScriptStep, StoredKey};
use om_session::Session;

/// Tasks::Tags: text, three repetitions, value index.
const TAGS: u64 = 8;
/// Notes::Task: the name of the task a note belongs to.
const TASK: u64 = 2;
const BODY: u64 = fixture::BODY;
/// Value list 1.
const PRIORITY_LIST: u64 = 1;
/// Tasks::Note, in `set_match_fields_perform_lookups`' tree only: looked
/// up from Notes::Body through relationship 1, made unsorted there.
const NOTE: u64 = 9;
/// Tasks::Stamp, auto-entered `Name & Setting` where a test adds it.
const STAMP: u64 = 40;
/// A field auto-entering `Get ( RecordNumber )` (#298).
const NUMBER: u64 = 41;
/// Tasks::Group and Seen, a self-join's key and an auto-entry reading it,
/// where a test adds them.
const GROUP_KEY: u64 = 42;
const SEEN: u64 = 43;
/// Tasks::At (time), and Notes::Spelled (text) and Digits (number), the
/// match fields of `a_stored_time_matches_text_and_numbers_by_its_value`,
/// with its occurrences of Notes.
const AT: u64 = 44;
const SPELLED: u64 = 3;
const DIGITS: u64 = 4;
const BY_TEXT: u64 = 0xd0_0044;
const BY_NUMBER: u64 = 0xd0_0045;
const NOT_TEXT: u64 = 0xd0_0046;
/// Tasks::Lines and Notes::Line (text), the match fields of
/// `multiline_text_keys_relate_the_same_records_during_an_edit`, and its
/// occurrence of Notes.
const LINES: u64 = 45;
const LINE: u64 = 5;
const BY_LINE: u64 = 0xd0_0047;
/// Tasks::Token (a stored Text calculation), Notes::Gate (a global Text
/// constant), Matched (indexed Text) and Amount (number), and the
/// occurrences of Notes of `a_global_second_key_relates_by_the_first_key`.
const TOKEN: u64 = 46;
const GATE: u64 = 6;
const MATCHED: u64 = 7;
const AMOUNT: u64 = 8;
const BY_GLOBAL: u64 = 0xd0_0048;
const BY_INDEXED: u64 = 0xd0_0049;
/// Notes::When (time) and Made (timestamp), and Tasks' lookups of them:
/// NoteAt (time), NoteAtText (text) and NoteMade (timestamp), of
/// `set_match_fields_look_up_times`.
const WHEN: u64 = 9;
const MADE: u64 = 10;
const NOTE_AT: u64 = 50;
const NOTE_AT_TEXT: u64 = 51;
const NOTE_MADE: u64 = 52;
/// Tasks::Log, the text field of
/// `a_calculation_over_a_cell_the_server_cannot_read_is_refused`.
const LOG: u64 = 47;
/// Tasks::Memo, plain text that no rule reads, where a test adds it.
const MEMO: u64 = 48;
/// The occurrence of Notes related by Tasks::Setting = Task, of
/// `a_stored_global_match_field_relates_until_the_session_sets_it` and
/// `an_unreadable_global_key_gives_3_and_repetitions_above_255_relate`.
const BY_SETTING: u64 = 0xd0_004a;
/// Tasks::SourceTime (a creation Timestamp), OriginalYear and LiveYear
/// (Numbers auto-entering `Year ( SourceTime )`, the first without
/// replacing an existing value), where a test adds them.
const SOURCE_TIME: u64 = 51;
const ORIGINAL_YEAR: u64 = 52;
const LIVE_YEAR: u64 = 53;

fn names() -> NameTable {
    let mut names = fixture::names();
    names.add_field(TABLE, TAGS, "Tags");
    names.add_field(NOTES, TASK, "Task");
    names.add_field(TABLE, NOTE, "Note");
    names.add_field(TABLE, STAMP, "Stamp");
    names.add_field(TABLE, NUMBER, "Number");
    names.add_field(TABLE, GROUP_KEY, "Group");
    names.add_field(TABLE, SEEN, "Seen");
    names.add_field(TABLE, AT, "At");
    names.add_field(NOTES, SPELLED, "Spelled");
    names.add_field(NOTES, DIGITS, "Digits");
    names.add_field(TABLE, LINES, "Lines");
    names.add_field(NOTES, LINE, "Line");
    names.add_field(TABLE, TOKEN, "Token");
    names.add_field(NOTES, GATE, "Gate");
    names.add_field(NOTES, MATCHED, "Matched");
    names.add_field(NOTES, AMOUNT, "Amount");
    names.add_field(NOTES, WHEN, "When");
    names.add_field(NOTES, MADE, "Made");
    names.add_field(TABLE, NOTE_AT, "NoteAt");
    names.add_field(TABLE, NOTE_AT_TEXT, "NoteAtText");
    names.add_field(TABLE, NOTE_MADE, "NoteMade");
    names.add_field(TABLE, LOG, "Log");
    names.add_field(TABLE, SOURCE_TIME, "SourceTime");
    names.add_field(TABLE, ORIGINAL_YEAR, "OriginalYear");
    names.add_field(TABLE, LIVE_YEAR, "LiveYear");
    names.add_field(TABLE, MEMO, "Memo");
    for (occurrence, name) in [
        (BY_TEXT, "ByText"),
        (BY_NUMBER, "ByNumber"),
        (NOT_TEXT, "NotText"),
        (BY_LINE, "ByLine"),
        (BY_GLOBAL, "ByGlobal"),
        (BY_INDEXED, "ByIndexed"),
        (BY_SETTING, "BySetting"),
    ] {
        names.add_occurrence(occurrence, name, NOTES);
    }
    names
}

/// `text` compiled in the Tasks context with this file's names.
fn calc(text: &str) -> Calculation {
    let names = names();
    let mut ctx = om_formula::Context::new(&names);
    ctx.occurrence = Some(OCCURRENCE);
    let compiled = om_formula::compile(text, &ctx).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    Calculation::new(
        Some(om_formula::formatted::encode(&compiled.tokens)),
        om_formula::polish::encode(&compiled.expr),
    )
}

fn exit_with(text: &str) -> ScriptStep {
    let mut step = ScriptStep::new(103);
    step.set_calculation(0, Some(&calc(text)));
    step
}

fn set_var(name: &str, text: &str) -> ScriptStep {
    let mut step = ScriptStep::new(141);
    step.set_text(0, Some(name));
    step.set_calculation(1, Some(&calc(text)));
    step
}

/// Set Field [Tasks::field[repetition]; text].
fn set_field(field: u64, repetition: i16, text: &str) -> ScriptStep {
    let mut step = ScriptStep::new(76);
    step.set_calculation(0, Some(&calc(text)));
    step.set_field_spec(
        0,
        Some(FieldSpec::new(
            StoredKey::from_id(OCCURRENCE).unwrap(),
            StoredKey::from_id(field).unwrap(),
            repetition,
        )),
    );
    step
}

/// Sort Records [Restore; No dialog] with `spec` (script-steps.md 11.1).
fn sort(spec: &SortSpec) -> ScriptStep {
    let mut step = ScriptStep::new(39);
    step.set_data_leaf(0x0a, Some(OwnedNode::leaf([0x0a], spec.encode())));
    step.set_flag(flag::RESTORE, true);
    step.flags |= flag::MENU_SELECTION;
    step
}

fn entry(occurrence: u64, field: u64, descending: bool, value_list: Option<u64>) -> SortEntry {
    SortEntry {
        field: SpecField {
            occurrence: Some(occurrence),
            field,
            repetition: 1,
        },
        summary: None,
        value_list,
        descending,
        locale: 0,
    }
}

fn spec(blanks_last: bool, fields: Vec<SortEntry>) -> SortSpec {
    SortSpec {
        keep_sorted: true,
        blanks_last,
        fields,
    }
}

/// A stored criterion: occurrence, field, text.
type Criterion<'a> = (u64, u64, &'a str);

/// A find step (Enter Find Mode 22, Perform Find 28, Constrain 126,
/// Extend 127) with stored requests, each an omit flag and its criteria
/// (script-steps.md 11.2).
fn find(id: u16, requests: &[(bool, &[Criterion])]) -> ScriptStep {
    let requests: Vec<StoredRequest> = requests
        .iter()
        .map(|(omit, criteria)| StoredRequest {
            omit: *omit,
            criteria: criteria
                .iter()
                .map(|(occurrence, field, text)| {
                    (
                        SpecField {
                            occurrence: Some(*occurrence),
                            field: *field,
                            repetition: 1,
                        },
                        text.to_string(),
                    )
                })
                .collect(),
        })
        .collect();
    let mut step = ScriptStep::new(id);
    step.set_data_leaf(0x06, Some(specs::encode_requests(&requests)));
    step.set_flag(flag::RESTORE, true);
    step
}

/// Go to Related Record [From table: occurrence; Using layout: layout;
/// Show only related records] (script-steps.md 11.8).
fn go_to_related(occurrence: u64, layout: u64) -> ScriptStep {
    let mut step = ScriptStep::new(74);
    step.value = 5;
    step.set_member_key(StoredKey::from_id(layout));
    step.set_slot_child(
        0,
        0x11,
        Some(OwnedNode::leaf(
            [0x11],
            StoredKey::from_id(occurrence).unwrap().0.to_vec(),
        )),
    );
    step.set_flag(flag::RESTORE, true);
    step
}

/// The counts of the found set, in order.
const COUNTS: &str = "GetNthRecord ( Tasks::Count ; 1 ) & \",\" & GetNthRecord ( Tasks::Count ; 2 ) \
                      & \",\" & GetNthRecord ( Tasks::Count ; 3 ) & \",\" & GetNthRecord ( Tasks::Count ; 4 )";

fn scripts() -> Vec<Script> {
    vec![
        script(
            1,
            "Related",
            vec![
                fixture::go_to_record(1),
                set_var(
                    "$r",
                    "Notes::Body & \"|\" & Count ( Notes::Body ) & \"|\" & List ( Notes::Body )",
                ),
                fixture::go_to_record(4),
                exit_with(
                    "$r & \"/\" & Notes::Body & \"|\" & Count ( Notes::Body ) & \"|\" & \
                     List ( Notes::Body )",
                ),
            ],
        ),
        script(
            2,
            "Related Records",
            vec![
                fixture::on(86, true),
                fixture::go_to_record(4),
                go_to_related(NOTES_OCCURRENCE, NOTES_LAYOUT),
                set_var(
                    "$r",
                    "Get ( LastError ) & \"|\" & Get ( FoundCount ) & \"|\" & \
                     Get ( LayoutTableName ) & \"|\" & GetNthRecord ( Notes::Body ; 1 ) & \
                     \",\" & GetNthRecord ( Notes::Body ; 2 )",
                ),
                fixture::go_to_layout(fixture::LAYOUT),
                ScriptStep::new(23),
                fixture::go_to_record(4),
                fixture::go_to_record(4),
                go_to_related(NOTES_OCCURRENCE, NOTES_LAYOUT),
                exit_with("$r & \"/\" & Get ( LastError ) & \"|\" & Get ( LayoutTableName )"),
            ],
        ),
        script(
            3,
            "Sorts",
            vec![
                sort(&spec(false, vec![entry(OCCURRENCE, NAME, false, None)])),
                set_var("$r", &format!("{COUNTS} & \"|\" & Get ( SortState )")),
                sort(&spec(true, vec![entry(OCCURRENCE, COUNT, true, None)])),
                set_var("$r", &format!("$r & \"/\" & {COUNTS}")),
                sort(&spec(
                    false,
                    vec![entry(OCCURRENCE, NAME, false, Some(PRIORITY_LIST))],
                )),
                set_var("$r", &format!("$r & \"/\" & {COUNTS}")),
                sort(&spec(
                    false,
                    vec![entry(NOTES_OCCURRENCE, BODY, false, None)],
                )),
                set_var("$r", &format!("$r & \"/\" & {COUNTS}")),
                ScriptStep::new(21),
                exit_with(&format!(
                    "$r & \"/\" & {COUNTS} & \"|\" & Get ( SortState )"
                )),
            ],
        ),
        script(
            4,
            "Finds",
            vec![
                fixture::on(86, true),
                find(28, &[(false, &[(OCCURRENCE, COUNT, ">4")])]),
                set_var("$r", "Get ( FoundCount )"),
                find(126, &[(true, &[(OCCURRENCE, NAME, "alpha")])]),
                set_var(
                    "$r",
                    "$r & \"|\" & Get ( FoundCount ) & \":\" & Tasks::Name",
                ),
                find(127, &[(false, &[(OCCURRENCE, NAME, "Write")])]),
                set_var("$r", "$r & \"|\" & Get ( FoundCount )"),
                find(22, &[(false, &[(OCCURRENCE, COUNT, "3")])]),
                ScriptStep::new(28),
                set_var(
                    "$r",
                    "$r & \"|\" & Get ( FoundCount ) & \":\" & Tasks::Name",
                ),
                find(
                    28,
                    &[
                        (true, &[(OCCURRENCE, NAME, "Ship")]),
                        (false, &[(OCCURRENCE, NAME, "Ship")]),
                    ],
                ),
                set_var("$r", "$r & \"|\" & Get ( FoundCount )"),
                find(28, &[(false, &[(NOTES_OCCURRENCE, BODY, "w")])]),
                exit_with("$r & \"|\" & Get ( LastError )"),
            ],
        ),
        script(
            5,
            "Repetitions",
            vec![
                fixture::on(86, true),
                fixture::go_to_record(1),
                set_field(TAGS, 2, "\"blue\""),
                set_field(TAGS, 1, "\"red\""),
                set_field(TAGS, 4, "\"none\""),
                set_var("$e", "Get ( LastError )"),
                ScriptStep::new(75),
                find(28, &[(false, &[(OCCURRENCE, TAGS, "blue")])]),
                exit_with(
                    "Tasks::Tags[2] & \"|\" & Tasks::Tags[1] & \"|\" & Tasks::Tags[3] & \"|\" & \
                     $e & \"|\" & Get ( FoundCount ) & \":\" & Tasks::Name",
                ),
            ],
        ),
        script(
            6,
            "Locale",
            vec![exit_with(
                "GetAsText ( 1.5 ) & \"|\" & DayName ( Date ( 2 ; 17 ; 2014 ) ) & \"|\" & \
                 JSONGetElement ( Get ( FileLocaleElements ) ; \"LocaleID.IDNum\" ) & \
                 JSONGetElement ( Get ( FileLocaleElements ) ; \"Num.Decimal\" )",
            )],
        ),
        script(7, "Operators", operator_finds()),
        // For `set_match_fields_perform_lookups`, whose tree has the
        // lookup field Note.
        script(
            8,
            "Relookup",
            vec![
                fixture::go_to_record(1),
                set_field(NOTE, 1, "\"typed\""),
                ScriptStep::new(75),
                set_var("$typed", "Tasks::Note"),
                set_field(fixture::NAME, 1, "Tasks::Name"),
                ScriptStep::new(75),
                exit_with("$typed & \"/\" & Get ( LastError ) & \"/\" & Tasks::Note"),
            ],
        ),
        // Open Transaction [Skip auto-enter options], Name set to its own
        // value, Commit Transaction.
        script(
            9,
            "Skip auto-enter",
            vec![
                fixture::go_to_record(1),
                {
                    let mut open = ScriptStep::new(205);
                    open.set_flag(om_scripts::flag::SELECT_ALL, true);
                    open
                },
                set_field(fixture::NAME, 1, "Tasks::Name"),
                ScriptStep::new(206),
                exit_with("Get ( LastError )"),
            ],
        ),
        // From the first record, omitted: records 2 to 4 are replaced.
        script(
            10,
            "Replace by calculation",
            replaced(omit_first(), COUNT, 3, "Count * 10", "Get ( RecordNumber )"),
        ),
        script(
            11,
            "Replace by serials",
            replaced(omit_first(), NAME, 2, "T-08", "Get ( RecordNumber )"),
        ),
        script(
            12,
            "Replace by contents",
            replaced(
                vec![fixture::go_to_record(2)],
                COUNT,
                1,
                "",
                "Get ( RecordNumber )",
            ),
        ),
        // Code takes at most three characters (validated Always).
        script(
            13,
            "Replace refused",
            replaced(
                vec![fixture::go_to_record(1)],
                fixture::CODE,
                3,
                "\"toolong\"",
                "Get ( RecordNumber ) & \"/\" & Get ( RecordOpenState )",
            ),
        ),
        script(
            14,
            "Replace a calculation",
            replaced(vec![], fixture::DOUBLED, 3, "1", "Get ( RecordNumber )"),
        ),
        script(15, "Read", vec![exit_with(&values_of("Count"))]),
        // An edit open before the step: the step is refused (3) with the
        // edit kept, which Revert Record then undoes or Commit Records keeps.
        script(
            17,
            "Replace, then revert",
            active_replace(ScriptStep::new(51)),
        ),
        script(
            18,
            "Replace, then commit",
            active_replace(ScriptStep::new(75)),
        ),
        script(16, "Replace by Entry Options", {
            let mut steps = replaced(vec![], NAME, 2, "1", "Get ( RecordNumber )");
            // `[00 5, 03]`: the field's own serial settings.
            steps[1].set_number(5, Some(1));
            steps
        }),
        script(19, "Replace by descending serials past zero", {
            let mut steps = replaced(omit_first(), NAME, 2, "3", "Get ( RecordNumber )");
            steps[3].set_number(2, Some(-2));
            steps
        }),
        script(20, "Related window", {
            let mut related = go_to_related(NOTES_OCCURRENCE, NOTES_LAYOUT);
            related.set_flag(flag::TURN_ON, true);
            vec![
                fixture::on(86, true),
                fixture::go_to_record(1),
                set_field(NAME, 1, "\"Unmatched\""),
                related.clone(),
                set_var(
                    "$refused",
                    "Get ( LastError ) & \"/\" & ValueCount ( WindowNames ( Get ( FileName ) ) )",
                ),
                ScriptStep::new(51),
                set_var("$reverted", "Tasks::Name"),
                related,
                exit_with(
                    "$refused & \"/\" & $reverted & \"/\" & Get ( LastError ) & \"/\" & \
                     ValueCount ( WindowNames ( Get ( FileName ) ) ) & \"/\" & Notes::Body",
                ),
            ]
        }),
    ]
}

/// Go to the first record and omit it: the found set is records 2 to 4,
/// record 2 current.
fn omit_first() -> Vec<ScriptStep> {
    vec![fixture::go_to_record(1), ScriptStep::new(25)]
}

/// On record 1, Set Field [Name; "Edited"], Replace Field Contents
/// [Count; Count + 1], then `end` (Revert Record or Commit Records), and
/// exit with the replace's error, the Name read before `end`, and the
/// Names and Counts read after it.
fn active_replace(end: ScriptStep) -> Vec<ScriptStep> {
    let mut steps = replaced(
        vec![fixture::go_to_record(1), set_field(NAME, 1, "\"Edited\"")],
        COUNT,
        3,
        "Count + 1",
        "Get ( RecordNumber )",
    );
    // In place of the exit `replaced` ends with.
    steps.pop();
    steps.push(set_var("$error", "Get ( LastError )"));
    steps.push(set_var("$held", "Tasks::Name"));
    steps.push(end);
    steps.push(exit_with(&format!(
        "$error & \"/\" & $held & \"/\" & {} & \"/\" & {}",
        values_of("Name"),
        values_of("Count")
    )));
    steps
}

/// Every record's `column` of Tasks, in record order, through ExecuteSQL.
fn values_of(column: &str) -> String {
    format!("ExecuteSQL ( \"SELECT \\\"{column}\\\" FROM Tasks\" ; \"\" ; \",\" )")
}

fn record_list(ids: &str, new_window: bool) -> ScriptStep {
    let mut step = fixture::on(228, new_window);
    step.set_calculation(7, Some(&calc(ids)));
    step
}

/// After `before`, Replace Field Contents [Tasks::`field`] with `choice` 1
/// the current contents, 2 serial numbers from `text` by 2 or 3 the
/// calculation `text`, then exit with the error, the calculation `after`
/// and the field's values in record order, separated by `/`.
fn replaced(
    before: Vec<ScriptStep>,
    field: u64,
    choice: i32,
    text: &str,
    after: &str,
) -> Vec<ScriptStep> {
    let mut step = ScriptStep::new(91);
    step.set_field_spec(
        0,
        Some(FieldSpec::new(
            StoredKey::from_id(OCCURRENCE).unwrap(),
            StoredKey::from_id(field).unwrap(),
            1,
        )),
    );
    step.set_number(1, Some(choice));
    match choice {
        2 => {
            step.set_number(2, Some(2));
            step.set_text(3, Some(text));
        }
        3 => step.set_calculation(0, Some(&calc(text))),
        _ => {}
    }
    let column = match field {
        NAME => "Name",
        COUNT => "Count",
        fixture::CODE => "Code",
        _ => "Doubled",
    };
    let mut steps = vec![fixture::on(86, true)];
    steps.extend(before);
    steps.push(step);
    steps.push(exit_with(&format!(
        "Get ( LastError ) & \"/\" & {after} & \"/\" & {}",
        values_of(column)
    )));
    steps
}

/// Finds with operators the finders select candidates for (a wildcard
/// character, any characters, a phrase, a date with a wildcard part) and
/// ones they express exactly (not empty, a prefix that finds nothing).
fn operator_finds() -> Vec<ScriptStep> {
    let found = "Get ( FoundCount ) & \":\" & Tasks::Name";
    let criteria: [(u64, &str); 5] = [
        (NAME, "Sh@p"),
        (NAME, "*ph*"),
        (NAME, "\"tests\""),
        (NAME, "*"),
        (fixture::DUE, "10/*/2026"),
    ];
    let mut steps = vec![fixture::on(86, true), set_var("$r", "\"\"")];
    for (field, text) in criteria {
        steps.push(find(28, &[(false, &[(OCCURRENCE, field, text)])]));
        steps.push(set_var("$r", &format!("$r & {found} & \"|\"")));
    }
    steps.push(find(28, &[(false, &[(OCCURRENCE, NAME, "Z*")])]));
    steps.push(exit_with("$r & Get ( LastError )"));
    steps
}

fn definition(kind: u8, data_type: u8, options: u32, repetitions: u16) -> Vec<u8> {
    let mut out = vec![0; 26];
    out[0] = kind;
    out[1] = data_type;
    out[4..8].copy_from_slice(&21u32.to_be_bytes());
    out[8..12].copy_from_slice(&options.to_be_bytes());
    out[24..26].copy_from_slice(&repetitions.to_be_bytes());
    out
}

/// A key string: `[u8 total][u8 len][segment]`.
fn key(id: u64) -> Vec<u8> {
    let segment = uint_segment(id);
    let mut out = vec![segment.len() as u8 + 1, segment.len() as u8];
    out.extend(segment);
    out
}

fn tree() -> OwnedNode {
    let mut root = fixture::tree(&scripts(), true);
    let (tasks, notes) = (uint_segment(TABLE), uint_segment(NOTES));
    let field = |root: &mut OwnedNode, table: &[u8], id: u64, name: &str, definition: Vec<u8>| {
        let f = uint_segment(id);
        root.put(&[table, &[3], &[5], &f, &[16]], text_node(&[], name));
        root.put(
            &[table, &[3], &[5], &f, &[2]],
            OwnedNode::leaf(Vec::new(), definition),
        );
    };
    field(
        &mut root,
        &tasks,
        TAGS,
        "Tags",
        definition(1, 1, 0x8000_0000, 3),
    );
    field(&mut root, &notes, TASK, "Task", definition(1, 1, 0, 1));
    type Row<'a> = (&'a [u8], u64, &'a [(u64, &'a str)]);
    let records: [Row; 5] = [
        (
            &tasks,
            3,
            &[(NAME, "alpha"), (COUNT, "7"), (fixture::DOUBLED, "14")],
        ),
        (&tasks, 4, &[(COUNT, "1"), (fixture::DOUBLED, "2")]),
        (&notes, 2, &[(BODY, "b-note"), (TASK, "Ship")]),
        (&notes, 3, &[(BODY, "a-note"), (TASK, "Ship")]),
        (&notes, 4, &[(BODY, "w"), (TASK, "Write tests")]),
    ];
    for (table, id, cells) in records {
        let record = serial::encode(id);
        for (field, text) in cells {
            root.put(
                &[table, &[5], &record, &uint_segment(*field)],
                text_node(&[], text),
            );
        }
    }
    for table in [&tasks, &notes] {
        let ids: RidList = (1..=4).collect();
        root.put(&[table, &[0x0d]], ids.to_node(Vec::new()));
        root.put(&[table, &[0]], OwnedNode::leaf(Vec::new(), vec![1, 4]));
    }
    // Relationship 1: Tasks::Name = Notes::Task, the notes seen from Tasks
    // sorted by Body (file-metadata.md 4.1, 4.2).
    let mut definition = key(OCCURRENCE);
    definition.extend(key(NOTES_OCCURRENCE));
    definition.extend(spec(false, vec![entry(NOTES_OCCURRENCE, BODY, false, None)]).encode());
    definition.extend(spec(false, Vec::new()).encode());
    definition.extend(0x40u32.to_be_bytes());
    let relationship: [&[u8]; 4] = [&[3], &[0xfb], &[5], &[1]];
    let at = |key: u8| {
        let mut path = relationship.to_vec();
        path.push(Box::leak(Box::new([key])));
        path
    };
    root.put(&at(2), OwnedNode::leaf(Vec::new(), definition));
    let mut predicate = vec![0];
    predicate.extend(key(NAME));
    predicate.extend(key(TASK));
    let mut path = at(3);
    path.push(&[1]);
    root.put(&path, OwnedNode::leaf(Vec::new(), predicate));
    // Value list 1: custom values with a divider (file-metadata.md 6.1).
    let list = uint_segment(PRIORITY_LIST);
    root.put(&[&[0x21], &[5], &list, &[0x10]], text_node(&[], "Priority"));
    root.put(
        &[&[0x21], &[5], &list, &[3]],
        text_node(&[], "Ship\r-\rWrite tests"),
    );
    root
}

fn run(session: &mut Session, script: u64) -> (u16, String) {
    let reply = session.perform_script_on_server(script, "", true).unwrap();
    (reply.error, reply.result)
}

#[test]
fn server_scripts_follow_relationships() {
    let file = TempFile::from_tree("psos-related", &tree());
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // "Write tests" has note w; "Ship" has b-note and a-note, sorted by
    // the relationship: a-note first.
    assert_eq!(
        run(&mut client, 1),
        (0, "w|1|w/a-note|2|a-note\rb-note".to_string())
    );
    // Go to Related Record shows the related notes in the relationship's
    // order; from a task without notes it is 101 and the layout stays.
    assert_eq!(
        run(&mut client, 2),
        (101, "0|2|Notes|a-note,b-note/101|Tasks".to_string())
    );
    // The pending change would remove the matching note if committed. After
    // refusal Revert restores the key, and the same step can open its window.
    assert_eq!(
        run(&mut client, 20),
        (0, "3/1/Write tests/0/2/w".to_string())
    );
    // The index the join read was built on demand and stored.
    let notes = uint_segment(NOTES);
    let index = client
        .download(&[&notes, &[1], &uint_segment(TASK), &[0]])
        .unwrap();
    assert_eq!(index.node_state, om_protocol::NodeState::NonTerminal);

    // Indexed in German, which this server does not key, the missing index
    // is not built in English for the join: Go to Related Record gives 3.
    // From a new task, whose key is blank, nothing is related whatever the
    // index: 101, the index not read.
    let mut german = tree();
    fixture::set_field_language(&mut german, NOTES, TASK, 25);
    german.put(
        &[&[17], &[5], &uint_segment(10)],
        script(
            10,
            "Blank key",
            vec![
                fixture::on(86, true),
                ScriptStep::new(7),
                go_to_related(NOTES_OCCURRENCE, NOTES_LAYOUT),
                exit_with("Get ( LastError )"),
            ],
        )
        .encode(),
    );
    let file = TempFile::from_tree("psos-related-german", &german);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let (error, result) = run(&mut client, 2);
    assert_eq!(
        (error, result.split('|').next()),
        (3, Some("3")),
        "{result}"
    );
    assert_eq!(run(&mut client, 10), (101, "101".to_string()));
}

/// A time stored as `13:30` relates through a text or number match field
/// by its formatted value, `13:30:00` (`133000`), as it did before stored
/// times kept their text. Task 1 (`13:30`) and task 2 (`13:30:00`) both
/// relate through `=` to a-note, whose keys are `13:30:00` and `133000`,
/// not to b-note, whose keys are `13:30` and `1330`; through `≠` on the
/// text both relate to b-note. `=` reads the value indexes, `≠` scans.
/// FileMaker's own matching across these types is unmeasured.
#[test]
fn a_stored_time_matches_text_and_numbers_by_its_value() {
    let mut root = tree();
    fixture::add_field(&mut root, TABLE, AT, "At", 1, 4, 0, 0, 0);
    fixture::add_field(&mut root, NOTES, SPELLED, "Spelled", 1, 1, 0, 0, 0);
    fixture::add_field(&mut root, NOTES, DIGITS, "Digits", 1, 2, 0, 0, 0);
    let (tasks, notes) = (uint_segment(TABLE), uint_segment(NOTES));
    let cells: [(&[u8], u64, u64, &str); 6] = [
        (&tasks, 1, AT, "13:30"),
        (&tasks, 2, AT, "13:30:00"),
        (&notes, 2, SPELLED, "13:30"),
        (&notes, 2, DIGITS, "1330"),
        (&notes, 3, SPELLED, "13:30:00"),
        (&notes, 3, DIGITS, "133000"),
    ];
    for (table, record, field, text) in cells {
        root.put(
            &[table, &[5], &serial::encode(record), &uint_segment(field)],
            text_node(&[], text),
        );
    }
    for (id, occurrence, name, op, field) in [
        (44, BY_TEXT, "ByText", 0, SPELLED),
        (45, BY_NUMBER, "ByNumber", 0, DIGITS),
        (46, NOT_TEXT, "NotText", 1, SPELLED),
    ] {
        fixture::add_occurrence(&mut root, occurrence, name, NOTES);
        fixture::add_relationship(&mut root, id, (OCCURRENCE, AT), op, (occurrence, field));
    }
    let related = "List ( ByText::Body ) & \",\" & List ( ByNumber::Body ) & \",\" & \
                   List ( NotText::Body )";
    root.put(
        &[&[17], &[5], &uint_segment(14)],
        script(
            14,
            "Times",
            vec![
                fixture::go_to_record(1),
                set_var("$r", related),
                fixture::go_to_record(4),
                exit_with(&format!("$r & \"/\" & {related}")),
            ],
        )
        .encode(),
    );
    let file = TempFile::from_tree("psos-related-times", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(
        run(&mut client, 14),
        (0, "a-note,a-note,b-note/a-note,a-note,b-note".to_string())
    );
}

/// A Text equality relates records sharing a line, the list on either side
/// (file-metadata.md 4.3), whether the value index answers or, once the
/// session's transaction holds an edit of a note, a scan of Notes (#1440).
/// Each row gives Notes::Line's index language, the keys of tasks 1 and 2
/// and of b-note, a-note and w, and what both tasks relate, before and
/// during the edit. The edit is of b-note's Task, not a field this
/// relationship matches.
///
/// - English: task 1 (`A¶B`) relates b-note (`B`), a-note (`A¶B`, both
///   lines, once) and w (`C¶A`); task 2 (`B`) relates b-note and a-note.
/// - Unicode raw (2): lines compare by their code units, so `b` and `a`
///   are not `B` and `A`.
/// - A key of a CR alone has no line: it relates nothing, not the records
///   whose key is empty (Hi) or also a CR (b-note).
///
/// The last three rows hold keys that are equal in the value index alone,
/// whose candidates the read checks again as the scan compares (#2045):
///
/// - English `ß` and `ss` have the same flattened weights: task 1
///   (`ß¶B`) relates a-note (`ß`) and w (`B`), task 2 (`ss`) b-note alone.
/// - 109 `X`s and `a`, and 109 `X`s and `b`, share the first 219 bytes
///   of their keys, all the index keeps (query-program.md 7.1): each task
///   relates the notes of its own key.
/// - A line of U+0000, which has no primary weight, keys as the empty
///   text: it relates nothing, not the records whose key is empty (Hi).
///
/// What FileMaker relates in these three rows is unmeasured.
#[test]
fn multiline_text_keys_relate_the_same_records_during_an_edit() {
    type Row<'a> = (u32, [&'a str; 2], [&'a str; 3], &'a str);
    let long = |last: char| format!("{}{last}", "X".repeat(109));
    let (long_a, long_b) = (long('a'), long('b'));
    let long_listed = format!("C\r{long_a}");
    let rows: [Row; 6] = [
        (
            21,
            ["A\rB", "B"],
            ["B", "A\rB", "C\rA"],
            "b-note,a-note,w|b-note,a-note/b-note,a-note,w|b-note,a-note",
        ),
        (
            2,
            ["A\rB", "B"],
            ["b", "A\rB", "C\ra"],
            "a-note|a-note/a-note|a-note",
        ),
        (21, ["\r", "B"], ["\r", "A\rB", "C\rA"], "|a-note/|a-note"),
        (
            21,
            ["ß\rB", "ss"],
            ["ss", "ß", "B"],
            "a-note,w|b-note/a-note,w|b-note",
        ),
        (
            21,
            [&long_a, &long_b],
            [&long_b, &long_a, &long_listed],
            "a-note,w|b-note/a-note,w|b-note",
        ),
        (
            21,
            ["\u{0}", "\u{0}\rB"],
            ["B", "A\rB", "C\rA"],
            "|b-note,a-note/|b-note,a-note",
        ),
    ];
    for (n, (language, tasks_keys, notes_keys, expected)) in rows.into_iter().enumerate() {
        let mut root = tree();
        fixture::add_field(&mut root, TABLE, LINES, "Lines", 1, 1, 0, 0, 0);
        fixture::add_field(&mut root, NOTES, LINE, "Line", 1, 1, 0, 0, 0);
        fixture::set_field_language(&mut root, NOTES, LINE, language);
        let (tasks, notes) = (uint_segment(TABLE), uint_segment(NOTES));
        let cells = [(&tasks, 1, LINES), (&tasks, 2, LINES)]
            .into_iter()
            .zip(tasks_keys)
            .chain(
                [(&notes, 2, LINE), (&notes, 3, LINE), (&notes, 4, LINE)]
                    .into_iter()
                    .zip(notes_keys),
            );
        for ((table, record, field), text) in cells {
            root.put(
                &[table, &[5], &serial::encode(record), &uint_segment(field)],
                text_node(&[], text),
            );
        }
        fixture::add_occurrence(&mut root, BY_LINE, "ByLine", NOTES);
        fixture::add_relationship(&mut root, 47, (OCCURRENCE, LINES), 0, (BY_LINE, LINE));
        let related = "Substitute ( List ( ByLine::Body ) ; ¶ ; \",\" )";
        let read = |prefix: &str| -> Vec<ScriptStep> {
            vec![
                fixture::go_to_record(1),
                set_var("$r", &format!("{prefix}{related}")),
                fixture::go_to_record(4),
                set_var("$r", &format!("$r & \"|\" & {related}")),
            ]
        };
        let mut steps = read("");
        steps.extend([
            // Open Transaction; an edit of b-note's Task, held by it.
            ScriptStep::new(205),
            fixture::go_to_layout(NOTES_LAYOUT),
            fixture::go_to_record(4),
            fixture::set_field_in(NOTES_OCCURRENCE, TASK, "\"Edited\""),
            fixture::go_to_layout(fixture::LAYOUT),
        ]);
        steps.extend(read("$r & \"/\" & "));
        // Revert Transaction, and Commit Transaction ending its block.
        steps.extend([ScriptStep::new(207), ScriptStep::new(206), exit_with("$r")]);
        root.put(
            &[&[17], &[5], &uint_segment(14)],
            script(14, "Lines", steps).encode(),
        );
        let file = TempFile::from_tree(&format!("psos-related-lines-{n}"), &root);
        let port = server::start(&file);
        let (mut client, _) = server::logged_in(port, "client");
        assert_eq!(
            run(&mut client, 14),
            (0, expected.to_string()),
            "row {n}: {language} {tasks_keys:?} {notes_keys:?}"
        );
    }
}

/// Two equalities, Tasks::Name = Task and Tasks::Token = a second key,
/// relate task Ship, whose stored Token calculation is empty, to its notes
/// b-note (Amount 316) and a-note (752) when the second key is a global
/// Text constant holding Match: only the first equality applies, as in
/// the client's read (#1438, #1445). The control, an indexed Text field
/// holding Match in both notes, relates nothing: the related Number is
/// empty and Go to Related Record gives 101.
///
/// FileMaker Pro 26.1.1's local trials (auto-entry.md, "Calculations over
/// related fields") measured the related Number with an empty calculation:
/// the global's relationship returned it and the control's did not. Each
/// first key there matched one related record, and Go to Related Record
/// was not run, so the two related notes, b-note first, and both steps'
/// results are inferred. FileMaker Server is unmeasured.
///
/// The global's relationship is read by scanning Notes, as it was with
/// both predicates. Each row changes one thing:
///
/// - Long keys: task Ship and a-note keyed by 109 `X`s and `a`, b-note by
///   109 `X`s and `b`. Only a-note relates, though b-note's key shares
///   the first 219 bytes a value index keeps (#2045).
/// - Notes::Task indexed in German, which this server cannot key, with no
///   stored index: both notes still relate, where a read through that
///   index gives 3 (`server_scripts_follow_relationships`).
///
/// What FileMaker relates in these two rows is unmeasured.
#[test]
fn a_global_second_key_relates_by_the_first_key() {
    let mut base = tree();
    fixture::add_field(&mut base, TABLE, TOKEN, "Token", 2, 1, 0, 0x8000_0000, 0);
    fixture::add_formula(&mut base, &names(), (TABLE, OCCURRENCE), TOKEN, 5, "Code");
    fixture::add_field(&mut base, NOTES, GATE, "Gate", 1, 1, 0, 0x0001_0004, 0);
    fixture::add_field(
        &mut base,
        NOTES,
        MATCHED,
        "Matched",
        1,
        1,
        0,
        0x8000_0000,
        0,
    );
    fixture::add_field(&mut base, NOTES, AMOUNT, "Amount", 1, 2, 0, 0, 0);
    let (tasks, notes) = (uint_segment(TABLE), uint_segment(NOTES));
    base.put(
        &[&notes, &[8], &uint_segment(GATE)],
        text_node(&[], "Match"),
    );
    for (record, amount) in [(2, "316"), (3, "752")] {
        for (field, text) in [(MATCHED, "Match"), (AMOUNT, amount)] {
            base.put(
                &[&notes, &[5], &serial::encode(record), &uint_segment(field)],
                text_node(&[], text),
            );
        }
    }
    for (id, occurrence, name, second) in [
        (48, BY_GLOBAL, "ByGlobal", GATE),
        (49, BY_INDEXED, "ByIndexed", MATCHED),
    ] {
        fixture::add_occurrence(&mut base, occurrence, name, NOTES);
        fixture::add_relationship(&mut base, id, (OCCURRENCE, NAME), 0, (occurrence, TASK));
        let mut predicate = vec![0];
        predicate.extend(key(TOKEN));
        predicate.extend(key(second));
        base.put(
            &[&[3], &[0xfb], &[5], &[id], &[3], &[2]],
            OwnedNode::leaf(Vec::new(), predicate),
        );
    }
    base.put(
        &[&[17], &[5], &uint_segment(14)],
        script(
            14,
            "Global key",
            vec![
                fixture::on(86, true),
                fixture::go_to_record(1),
                fixture::go_to_record(4),
                set_var("$r", "ByGlobal::Amount & \",\" & ByIndexed::Amount"),
                go_to_related(BY_INDEXED, NOTES_LAYOUT),
                set_var(
                    "$r",
                    "$r & \"|\" & Get ( LastError ) & \",\" & Get ( LayoutTableName )",
                ),
                go_to_related(BY_GLOBAL, NOTES_LAYOUT),
                exit_with(
                    "$r & \"|\" & Get ( LastError ) & \",\" & Get ( FoundCount ) & \",\" & \
                     Notes::Body",
                ),
            ],
        )
        .encode(),
    );
    // Notes::Task's index language; the keys of task Ship, b-note and
    // a-note; the script's result.
    let long = |last: char| format!("{}{last}", "X".repeat(109));
    let ship = || ["Ship".to_string(), "Ship".to_string(), "Ship".to_string()];
    let rows: [(u32, [String; 3], &str); 3] = [
        (21, ship(), "316,|101,Tasks|0,2,b-note"),
        (
            21,
            [long('a'), long('b'), long('a')],
            "752,|101,Tasks|0,1,a-note",
        ),
        (25, ship(), "316,|101,Tasks|0,2,b-note"),
    ];
    for (n, (language, keys, expected)) in rows.into_iter().enumerate() {
        let mut root = base.clone();
        fixture::set_field_language(&mut root, NOTES, TASK, language);
        let cells = [(&tasks, 2, NAME), (&notes, 2, TASK), (&notes, 3, TASK)];
        for ((table, record, field), text) in cells.into_iter().zip(&keys) {
            root.put(
                &[table, &[5], &serial::encode(record), &uint_segment(field)],
                text_node(&[], text),
            );
        }
        let file = TempFile::from_tree(&format!("psos-related-global-key-{n}"), &root);
        let port = server::start(&file);
        let (mut client, _) = server::logged_in(port, "client");
        assert_eq!(
            run(&mut client, 14),
            (0, expected.to_string()),
            "row {n}: {language} {}",
            keys[1]
        );
    }
}

/// A global match field relates by the session's value, which starts as
/// the file's stored one
/// (<https://github.com/OpenMaker-Dev/openmaker/issues/2103>).
/// Tasks::Setting, a global with two repetitions, stores `Ship` and
/// `Write tests`: Go to Related Record shows the notes whose Task is
/// either, b-note, a-note and w, with no Set Field first. A repetition the
/// session sets wins over its stored value, an empty one too: with
/// repetition 2 emptied only the two Ship notes relate. With repetition 1
/// stored as bytes this server cannot decode (a lone surrogate), the step
/// gives 3 rather than relate by repetition 2 alone; once the session sets
/// repetition 1, its stored bytes no longer count.
///
/// FileMaker's result is inferred from Claris's description of global
/// fields; a FileMaker Server script over a stored global match field is
/// unmeasured.
#[test]
fn a_stored_global_match_field_relates_until_the_session_sets_it() {
    let mut base = tree();
    let tasks = uint_segment(TABLE);
    base.put(
        &[&tasks, &[3], &[5], &uint_segment(fixture::SETTING), &[2]],
        OwnedNode::leaf(Vec::new(), definition(1, 1, 0x1_0000, 2)),
    );
    base.put(
        &[&tasks, &[8], &uint_segment(fixture::SETTING * 256 + 2)],
        text_node(&[], "Write tests"),
    );
    fixture::add_occurrence(&mut base, BY_SETTING, "BySetting", NOTES);
    fixture::add_relationship(
        &mut base,
        50,
        (OCCURRENCE, fixture::SETTING),
        0,
        (BY_SETTING, TASK),
    );
    let related = "Substitute ( List ( BySetting::Body ) ; ¶ ; \",\" )";
    base.put(
        &[&[17], &[5], &uint_segment(14)],
        script(
            14,
            "Global match",
            vec![
                fixture::on(86, true),
                fixture::go_to_record(1),
                go_to_related(BY_SETTING, NOTES_LAYOUT),
                set_var("$r", "Get ( LastError ) & \",\" & Get ( FoundCount )"),
                fixture::go_to_layout(fixture::LAYOUT),
                ScriptStep::new(23),
                fixture::go_to_record(1),
                set_field(fixture::SETTING, 1, "\"Ship\""),
                set_var("$r", &format!("$r & \"|\" & {related}")),
                set_field(fixture::SETTING, 2, "\"\""),
                exit_with(&format!("$r & \"|\" & {related}")),
            ],
        )
        .encode(),
    );
    // Repetition 1's stored cell, and the script's result.
    let rows: [(OwnedNode, &str); 2] = [
        (text_node(&[], "Ship"), "0,3|b-note,a-note,w|b-note,a-note"),
        (
            OwnedNode::leaf(Vec::new(), vec![0x54, 0x82, 0x5a]),
            "3,4|b-note,a-note,w|b-note,a-note",
        ),
    ];
    for (n, (cell, expected)) in rows.into_iter().enumerate() {
        let mut root = base.clone();
        root.put(&[&tasks, &[8], &uint_segment(fixture::SETTING)], cell);
        let file = TempFile::from_tree(&format!("psos-related-stored-global-{n}"), &root);
        let port = server::start(&file);
        let (mut client, _) = server::logged_in(port, "client");
        assert_eq!(run(&mut client, 14), (0, expected.to_string()), "row {n}");
    }
}

/// Tasks::Setting as in
/// `a_stored_global_match_field_relates_until_the_session_sets_it`, with
/// 256 repetitions and repetition 1 stored as bytes this server cannot
/// decode, joined to Notes with Tasks::Tags (empty on task 1) by four
/// two-key relationships: `Tags = Task` and `Setting = Body` in both
/// orders, read through the value index, and `Tags ≠ Task` with
/// `Setting = Body`, `Setting ≠ Body` with `Tags = Task`, read by a scan.
/// Go to Related Record from task 1 gives 3 for each, before any note is
/// compared, although the empty Tags would relate nothing. Once a step
/// sets Setting[1] empty, the same four give 101. Then with only
/// Setting[256] set to `Ship`, a repetition whose stored cell the server
/// does not know (#2260), Setting = Task relates b-note and a-note.
///
/// Refusing with 3 whatever the other keys hold is OpenMaker's choice;
/// what FileMaker Server does with these keys is unmeasured.
#[test]
fn an_unreadable_global_key_gives_3_and_repetitions_above_255_relate() {
    let mut root = tree();
    let tasks = uint_segment(TABLE);
    root.put(
        &[&tasks, &[3], &[5], &uint_segment(fixture::SETTING), &[2]],
        OwnedNode::leaf(Vec::new(), definition(1, 1, 0x1_0000, 256)),
    );
    root.put(
        &[&tasks, &[8], &uint_segment(fixture::SETTING)],
        OwnedNode::leaf(Vec::new(), vec![0x54, 0x82, 0x5a]),
    );
    fixture::add_occurrence(&mut root, BY_SETTING, "BySetting", NOTES);
    fixture::add_relationship(
        &mut root,
        50,
        (OCCURRENCE, fixture::SETTING),
        0,
        (BY_SETTING, TASK),
    );
    // Each relationship's id and occurrence of Notes, and its two
    // predicates (`op`, Tasks field, Notes field), `op` 0 `=`, 1 `≠`.
    type Relationship = (u8, u64, [(u8, u64, u64); 2]);
    let (tags, setting) = (TAGS, fixture::SETTING);
    let keys: [Relationship; 4] = [
        (51, 0xd0_004b, [(0, tags, TASK), (0, setting, BODY)]),
        (52, 0xd0_004c, [(0, setting, BODY), (0, tags, TASK)]),
        (53, 0xd0_004d, [(1, tags, TASK), (0, setting, BODY)]),
        (54, 0xd0_004e, [(1, setting, BODY), (0, tags, TASK)]),
    ];
    let mut steps = vec![fixture::on(86, true), fixture::go_to_record(1)];
    for readable in [false, true] {
        if readable {
            steps.push(set_field(fixture::SETTING, 1, "\"\""));
        }
        for (n, (_, occurrence, _)) in keys.iter().enumerate() {
            let separator = if n == 0 { "|" } else { "," };
            steps.push(go_to_related(*occurrence, NOTES_LAYOUT));
            steps.push(set_var(
                "$r",
                &format!("$r & \"{separator}\" & Get ( LastError )"),
            ));
        }
    }
    for (id, occurrence, [(op, left, right), second]) in keys {
        fixture::add_occurrence(&mut root, occurrence, &format!("Keys{id}"), NOTES);
        fixture::add_relationship(&mut root, id, (OCCURRENCE, left), op, (occurrence, right));
        let (op, left, right) = second;
        let mut predicate = vec![op];
        predicate.extend(key(left));
        predicate.extend(key(right));
        root.put(
            &[&[3], &[0xfb], &[5], &[id], &[3], &[2]],
            OwnedNode::leaf(Vec::new(), predicate),
        );
    }
    steps.extend([
        set_field(fixture::SETTING, 256, "\"Ship\""),
        set_var(
            "$r",
            "$r & \"|\" & Substitute ( List ( BySetting::Body ) ; ¶ ; \",\" )",
        ),
        go_to_related(BY_SETTING, NOTES_LAYOUT),
        exit_with("$r & \"|\" & Get ( LastError ) & \",\" & Get ( FoundCount )"),
    ]);
    root.put(
        &[&[17], &[5], &uint_segment(14)],
        script(14, "Global keys", steps).encode(),
    );
    let file = TempFile::from_tree("psos-related-global-keys", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(
        run(&mut client, 14),
        (0, "|3,3,3,3|101,101,101,101|b-note,a-note|0,2".to_string())
    );
}

#[test]
fn server_scripts_sort_with_stored_orders() {
    let file = TempFile::from_tree("psos-sort", &tree());
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let (error, result) = run(&mut client, 3);
    assert_eq!(error, 0, "{result}");
    let parts: Vec<&str> = result.split('/').collect();
    assert_eq!(
        parts,
        [
            // Name ascending: the empty name first.
            "1,7,5,3|1",
            // Count descending, blanks last.
            "7,5,3,1",
            // Name by the value list: Ship, Write tests, then alpha, then
            // the empty name.
            "5,3,7,1",
            // By the first related note's Body: tasks without notes first.
            "7,1,5,3",
            // Unsorted: creation order.
            "3,5,7,1|0",
        ]
    );

    // By a self join's field (`Tasks::Count ≠ Mates::Count`), which would
    // sort by each task's first related task: refused with 3, the found set
    // left as it was, rather than sorted by each task's own Name (#610). An
    // occurrence of Tasks that no relationship leads to, as a sort kept from
    // a layout of it names, sorts by the record's own Name. An occurrence
    // of Notes that no relationship leads to cannot be evaluated from
    // Tasks: its entry is left out and Name orders the tasks, with 0
    // (Claris; #628).
    const MATES: u64 = 0xd0_0030;
    const ALIAS: u64 = 0xd0_0031;
    const STRAY: u64 = 0xd0_0032;
    let mut joined = tree();
    fixture::add_occurrence(&mut joined, MATES, "Mates", TABLE);
    fixture::add_occurrence(&mut joined, ALIAS, "Alias", TABLE);
    fixture::add_occurrence(&mut joined, STRAY, "Stray", NOTES);
    fixture::add_relationship(&mut joined, 30, (OCCURRENCE, COUNT), 1, (MATES, COUNT));
    joined.put(
        &[&[17], &[5], &uint_segment(21)],
        script(
            21,
            "Stray",
            vec![
                sort(&spec(
                    false,
                    vec![
                        entry(STRAY, BODY, false, None),
                        entry(OCCURRENCE, NAME, false, None),
                    ],
                )),
                exit_with(&format!("Get ( LastError ) & \"|\" & {COUNTS}")),
            ],
        )
        .encode(),
    );
    joined.put(
        &[&[17], &[5], &uint_segment(13)],
        script(
            13,
            "Alias",
            vec![
                sort(&spec(false, vec![entry(ALIAS, NAME, false, None)])),
                exit_with(&format!("Get ( LastError ) & \"|\" & {COUNTS}")),
            ],
        )
        .encode(),
    );
    joined.put(
        &[&[17], &[5], &uint_segment(12)],
        script(
            12,
            "Mates",
            vec![
                sort(&spec(false, vec![entry(MATES, NAME, true, None)])),
                exit_with(&format!("Get ( LastError ) & \"|\" & {COUNTS}")),
            ],
        )
        .encode(),
    );
    let file = TempFile::from_tree("psos-sort-self-join", &joined);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(run(&mut client, 12), (3, "3|3,5,7,1".to_string()));
    assert_eq!(run(&mut client, 13), (0, "0|1,7,5,3".to_string()));
    assert_eq!(run(&mut client, 21), (0, "0|1,7,5,3".to_string()));
}

#[test]
fn server_scripts_find_with_stored_requests() {
    let file = TempFile::from_tree("psos-find", &tree());
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // Count > 4: Ship and alpha; constrained by omitting alpha: Ship;
    // extended by Write: two; Enter Find Mode [Restore] and Perform Find:
    // Write tests; an omit request first omits from all records and the
    // next request adds Ship back (11.2.4): all four; a related criterion:
    // 3.
    assert_eq!(
        run(&mut client, 4),
        (3, "2|1:Ship|2|1:Write tests|4|3".to_string())
    );
}

#[test]
fn server_scripts_find_with_find_operators() {
    let file = TempFile::from_tree("psos-operators", &tree());
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // Sh@p: Ship; *ph*: alpha; "tests": Write tests; *: the three named
    // tasks; 10/*/2026: Write tests (due 10/1/2026); Z*: nothing, 401.
    assert_eq!(
        run(&mut client, 7),
        (
            401,
            "1:Ship|1:alpha|1:Write tests|3:Write tests|1:Write tests|401".to_string()
        )
    );
}

#[test]
fn server_scripts_set_and_read_repetitions() {
    let file = TempFile::from_tree("psos-reps", &tree());
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // Repetition 4 of a three-repetition field is 111; a find matches a
    // value in any repetition.
    assert_eq!(
        run(&mut client, 5),
        (0, "blue|red||111|1:Write tests".to_string())
    );
    // Repetition 2 is stored under F * 256 + 2.
    let records = server::records_of(&mut client, TABLE);
    assert_eq!(server::cell(&records, 1, TAGS * 256 + 2), Some("blue"));
    assert_eq!(server::cell(&records, 1, TAGS), Some("red"));
}

/// Set Field into a repetition, Commit Records, then `$r` gets both errors
/// (`set/commit,`) and Revert Record drops what the commit refused.
fn commit_repetition(field: u64, repetition: i16, text: &str) -> Vec<ScriptStep> {
    vec![
        set_field(field, repetition, text),
        set_var("$r", "$r & Get ( LastError )"),
        ScriptStep::new(75),
        set_var("$r", "$r & \"/\" & Get ( LastError ) & \",\""),
        ScriptStep::new(51),
    ]
}

/// A server script's new record takes an auto-entered formula over a
/// global field from the script's session value (#187, schema-path.md
/// 5.17): the file stores Setting "s"; script 8 leaves it, so a record
/// named Ada gets Stamp "Adas"; script 9 sets it to "x" first, so a record
/// named Bea gets "Beax". Stamp replaces an existing value, so it follows
/// Name, set after New Record.
#[test]
fn server_scripts_auto_enter_over_a_global_reads_the_sessions_value() {
    let make = |setting: Option<&str>, name: &str| {
        let mut steps = Vec::new();
        if let Some(setting) = setting {
            steps.push(fixture::set_field(fixture::SETTING, setting));
        }
        steps.extend([
            ScriptStep::new(7),
            fixture::set_field(NAME, name),
            ScriptStep::new(75),
            exit_with("Get ( LastError ) & \"|\" & Tasks::Stamp"),
        ]);
        steps
    };
    let mut root = tree();
    fixture::add_field(&mut root, TABLE, STAMP, "Stamp", 1, 1, 0, 0x88, 0);
    fixture::add_formula(
        &mut root,
        &names(),
        (TABLE, OCCURRENCE),
        STAMP,
        5,
        "Name & Setting",
    );
    root.put(
        &[&uint_segment(TABLE), &[8], &uint_segment(fixture::SETTING)],
        text_node(&[], "s"),
    );
    root.put(
        &[&[17], &[5], &uint_segment(8)],
        script(8, "Stored", make(None, "\"Ada\"")).encode(),
    );
    root.put(
        &[&[17], &[5], &uint_segment(9)],
        script(9, "Set", make(Some("\"x\""), "\"Bea\"")).encode(),
    );
    let file = TempFile::from_tree("psos-auto-enter-global", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(run(&mut client, 8), (0, "0|Adas".to_string()));
    assert_eq!(run(&mut client, 9), (0, "0|Beax".to_string()));
}

/// A record a server script makes auto-enters Get ( RecordNumber ) as the
/// position it takes at the end of the found set, n + 1, wherever the
/// current record was: in every record, after records were omitted, and
/// for a duplicate, whose copied number the calculation replaces (s46,
/// FileMaker Server's engine, whose fields replaced; #298). A field set
/// before the commit keeps it, as in the oracle's probes. A record no
/// longer at that place when its rules run (an earlier record omitted in
/// a transaction), or one of two new records in one transaction, is not
/// answered: the write is refused, also when the field does not replace
/// an existing value (0x8) and New Record gave it its number. A duplicate
/// in a transaction that skips auto-entry keeps the copied number.
#[test]
fn server_scripts_new_records_auto_enter_their_found_set_position() {
    let made = |before: Vec<ScriptStep>| {
        let mut steps = vec![ScriptStep::new(23)];
        steps.extend(before);
        steps.extend([
            set_var("$preview", "Tasks::Number"),
            set_field(fixture::NAME, 1, "\"made\""),
            ScriptStep::new(75),
            exit_with("$preview & \"|\" & Tasks::Number & \"|\" & Get ( FoundCount ) & \"|\" & Get ( LastError )"),
        ]);
        steps
    };
    // Number auto-enters Get ( RecordNumber ) with `options`.
    let numbered = |options: u32| {
        let mut root = tree();
        fixture::add_field(&mut root, TABLE, NUMBER, "Number", 1, 1, 0, options, 0);
        fixture::add_formula(
            &mut root,
            &names(),
            (TABLE, OCCURRENCE),
            NUMBER,
            5,
            "Get ( RecordNumber )",
        );
        root
    };
    let moved = vec![
        fixture::on(86, true),
        ScriptStep::new(23),
        ScriptStep::new(205),
        ScriptStep::new(7),
        fixture::go_to_record(1),
        ScriptStep::new(25),
        ScriptStep::new(206),
        exit_with("Get ( LastError )"),
    ];
    let two = vec![
        fixture::on(86, true),
        ScriptStep::new(23),
        ScriptStep::new(205),
        ScriptStep::new(7),
        ScriptStep::new(7),
        ScriptStep::new(206),
        exit_with("Get ( LastError )"),
    ];
    let mut root = numbered(0x88);
    for (id, name, steps) in [
        (
            8,
            "All",
            made(vec![fixture::go_to_record(1), ScriptStep::new(7)]),
        ),
        (
            9,
            "Omitted",
            made(vec![
                fixture::go_to_record(1),
                ScriptStep::new(25),
                ScriptStep::new(7),
            ]),
        ),
        (
            10,
            "Duplicate",
            made(vec![
                fixture::go_to_record(1),
                set_field(NUMBER, 1, "\"1\""),
                ScriptStep::new(75),
                ScriptStep::new(8),
            ]),
        ),
        (11, "Moved", moved.clone()),
        (12, "Two", two.clone()),
        (
            13,
            "Kept",
            vec![
                ScriptStep::new(23),
                fixture::go_to_record(1),
                {
                    // Open Transaction [Skip auto-enter options].
                    let mut open = ScriptStep::new(205);
                    open.set_flag(om_scripts::flag::SELECT_ALL, true);
                    open
                },
                ScriptStep::new(8),
                ScriptStep::new(206),
                exit_with("Tasks::Number & \"|\" & Get ( LastError )"),
            ],
        ),
        (
            14,
            "Two tables",
            vec![
                fixture::on(86, true),
                ScriptStep::new(205),
                fixture::go_to_layout(NOTES_LAYOUT),
                ScriptStep::new(7),
                set_var("$notes", "Get ( LastError )"),
                fixture::go_to_layout(fixture::LAYOUT),
                ScriptStep::new(7),
                set_var("$position", "Tasks::Number = Get ( FoundCount )"),
                ScriptStep::new(206),
                exit_with("$notes & \"|\" & $position & \"|\" & Get ( LastError )"),
            ],
        ),
    ] {
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, name, steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-record-number", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let (error, all) = run(&mut client, 8);
    assert_eq!(error, 0);
    let found: u64 = all.split('|').nth(2).unwrap().parse().unwrap();
    assert_eq!(all, format!("{found}|{found}|{found}|0"));
    // One more record; one omitted of the rest.
    assert_eq!(run(&mut client, 9).1, format!("{found}|{found}|{found}|0"));
    let duplicate = found + 2;
    assert_eq!(
        run(&mut client, 10).1,
        format!("{duplicate}|{duplicate}|{duplicate}|0")
    );
    assert_eq!(run(&mut client, 11).1, "3");
    assert_eq!(run(&mut client, 12).1, "3");
    assert_eq!(run(&mut client, 13).1, "1|0");
    let tasks = server::records_of(&mut client, TABLE);
    let notes = server::records_of(&mut client, NOTES);
    assert_eq!(run(&mut client, 14).1, "0|1|3");
    assert_eq!(server::records_of(&mut client, TABLE), tasks);
    assert_eq!(server::records_of(&mut client, NOTES), notes);

    // Number does not replace an existing value, and record 4 holds one.
    // Stamp auto-enters `Number & "!" & Name` (0x28).
    let mut root = numbered(0x8);
    fixture::add_field(&mut root, TABLE, STAMP, "Stamp", 1, 1, 0, 0x28, 0);
    let stamp = "Number & \"!\" & Name";
    fixture::add_formula(&mut root, &names(), (TABLE, OCCURRENCE), STAMP, 5, stamp);
    root.put(
        &[
            &uint_segment(TABLE),
            &[5],
            &serial::encode(4),
            &uint_segment(NUMBER),
        ],
        text_node(&[], "saved"),
    );
    // Duplicate record 4, then record 3 (Last, Previous), in a
    // transaction that omits the first record before its commit.
    let duplicated = |to: &[u16]| {
        let mut steps = vec![fixture::on(86, true), ScriptStep::new(23)];
        steps.extend(to.iter().map(|choice| fixture::go_to_record(*choice)));
        steps.extend([
            ScriptStep::new(205),
            ScriptStep::new(8),
            fixture::set_field(NAME, "\"edited\""),
            fixture::go_to_record(1),
            ScriptStep::new(25),
            ScriptStep::new(206),
            exit_with("Get ( LastError )"),
        ]);
        steps
    };
    for (id, name, steps) in [
        (11, "Moved", moved),
        (12, "Two", two),
        (13, "Copied", duplicated(&[2])),
        (14, "Computed", duplicated(&[2, 3])),
    ] {
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, name, steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-record-number-kept", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let tasks = server::records_of(&mut client, TABLE);
    assert_eq!(run(&mut client, 11).1, "3");
    assert_eq!(run(&mut client, 12).1, "3");
    // Record 3's copy has no Number: its formula reads the place it lost.
    assert_eq!(run(&mut client, 14).1, "3");
    assert_eq!(server::records_of(&mut client, TABLE), tasks);
    // Record 4's copy keeps its Number, whose formula never read the
    // place, so Stamp keeps what it read of it.
    assert_eq!(run(&mut client, 13).1, "0");
    let after = server::records_of(&mut client, TABLE);
    let (copy, _) = after
        .iter()
        .find(|(id, _)| tasks.iter().all(|(old, _)| old != id))
        .expect("the copy committed");
    let cells = [NUMBER, NAME, STAMP].map(|field| server::cell(&after, *copy, field));
    assert_eq!(cells, [Some("saved"), Some("edited"), Some("saved!")]);
}

#[test]
fn a_duplicates_empty_replacement_clears_the_copied_value() {
    let mut root = tree();
    fixture::add_field(&mut root, TABLE, NUMBER, "Number", 1, 1, 0, 0x88, 0);
    fixture::add_formula(
        &mut root,
        &names(),
        (TABLE, OCCURRENCE),
        NUMBER,
        5,
        "If ( Get ( RecordNumber ) <= 4 ; \"source\" ; \"\" )",
    );
    root.put(
        &[
            &uint_segment(TABLE),
            &[5],
            &serial::encode(1),
            &uint_segment(NUMBER),
        ],
        text_node(&[], "source"),
    );
    for (id, name, enter_copy) in [
        (8, "Duplicate with an empty replacement", false),
        (9, "Set Field on the duplicate", true),
    ] {
        let mut steps = vec![
            fixture::on(86, true),
            ScriptStep::new(23),
            fixture::go_to_record(1),
            set_var("$source", "Tasks::Number"),
            ScriptStep::new(8),
        ];
        if enter_copy {
            steps.push(fixture::set_field(NUMBER, "$source"));
        }
        steps.extend([
            set_var("$preview", "Tasks::Number"),
            ScriptStep::new(75),
            exit_with(
                "$source & \"|\" & $preview & \"|\" & Tasks::Number & \"|\" & Get ( LastError )",
            ),
        ]);
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, name, steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-empty-replacement", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");

    let before = server::records_of(&mut client, TABLE);
    assert_eq!(before.len(), 4);
    assert_eq!(server::cell(&before, 1, NUMBER), Some("source"));
    assert_eq!(run(&mut client, 8), (0, "source|||0".into()));
    let after = server::records_of(&mut client, TABLE);
    assert_eq!(after.len(), 5);
    assert_eq!(server::cell(&after, 1, NUMBER), Some("source"));
    let (duplicate, _) = after
        .iter()
        .find(|(id, _)| before.iter().all(|(old, _)| old != id))
        .expect("duplicate committed");
    assert_eq!(server::cell(&after, *duplicate, NUMBER), None);
    // Set Field makes the value an explicit entry even when the text
    // matches the copy. The preview and commit both keep that entry.
    assert_eq!(run(&mut client, 9), (0, "source|source|source|0".into()));
}

/// A new record's auto-entered value read before its commit (#474) is not
/// one the script entered: Set Field of Stamp to the value it previews
/// (`A`, from Name) enters it, and Stamp, which does not replace an
/// existing value, keeps it when Name changes after.
#[test]
fn a_value_entered_over_a_new_records_preview_stays_entered() {
    let mut root = tree();
    fixture::add_field(&mut root, TABLE, STAMP, "Stamp", 1, 1, 0, 0x8, 0);
    fixture::add_formula(&mut root, &names(), (TABLE, OCCURRENCE), STAMP, 5, "Name");
    root.put(
        &[&[17], &[5], &uint_segment(8)],
        script(
            8,
            "Entered",
            vec![
                ScriptStep::new(7),
                fixture::set_field(NAME, "\"A\""),
                set_var("$previewed", "Tasks::Stamp"),
                fixture::set_field(STAMP, "\"A\""),
                fixture::set_field(NAME, "\"B\""),
                set_var("$before", "Tasks::Stamp"),
                ScriptStep::new(75),
                exit_with("$previewed & \"|\" & $before & \"|\" & Get ( LastError ) & \"|\" & Tasks::Stamp"),
            ],
        )
        .encode(),
    );
    let file = TempFile::from_tree("psos-entered-over-preview", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(run(&mut client, 8), (0, "A|A|0|A".to_string()));
}

/// A new record's auto-entry that does not replace an existing value
/// keeps the value New Record gave it when a Set Field changes its input
/// before the first commit, and a replacing one follows the input, as
/// FileMaker Pro 26.1.1 did in a local file with a creation Timestamp as
/// the input (auto-entry.md, "A changed input before the first commit";
/// FileMaker Server's engine is unmeasured,
/// [#2328](https://github.com/OpenMaker-Dev/openmaker/issues/2328)). A
/// Set Field of the field itself still sets it [I]. The file holds what
/// the script read after its commit. The input here auto-enters the
/// server's clock without replacing a value, since a creation Timestamp a
/// server script sets is entered again by the commit
/// ([#2411](https://github.com/OpenMaker-Dev/openmaker/issues/2411)).
#[test]
fn a_new_records_non_replacing_auto_entry_keeps_its_value_when_its_input_changes() {
    let mut root = tree();
    let names = names();
    for (field, name, data_type, options, formula) in [
        (
            SOURCE_TIME,
            "SourceTime",
            5,
            0x8,
            "Get ( CurrentTimestamp )",
        ),
        (ORIGINAL_YEAR, "OriginalYear", 2, 0x8, "Year ( SourceTime )"),
        (LIVE_YEAR, "LiveYear", 2, 0x88, "Year ( SourceTime )"),
    ] {
        fixture::add_field(&mut root, TABLE, field, name, 1, data_type, 0, options, 0);
        fixture::add_formula(&mut root, &names, (TABLE, OCCURRENCE), field, 5, formula);
    }
    let years = "Tasks::OriginalYear & \"/\" & Tasks::LiveYear";
    let changed = "Timestamp ( Date ( 1 ; 2 ; 2020 ) ; Time ( 15 ; 45 ; 0 ) )";
    for (id, name, edits) in [
        (8, "Changed", vec![fixture::set_field(SOURCE_TIME, changed)]),
        (
            9,
            "Set itself",
            vec![
                fixture::set_field(ORIGINAL_YEAR, "1999"),
                fixture::set_field(SOURCE_TIME, changed),
            ],
        ),
    ] {
        let mut steps = vec![ScriptStep::new(7), set_var("$created", years)];
        steps.extend(edits);
        steps.extend([
            set_var("$edited", years),
            ScriptStep::new(75),
            exit_with(&format!(
                "$created & \"|\" & $edited & \"|\" & {years} & \"|\" & Get ( LastError )"
            )),
        ]);
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, name, steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-kept-auto-entry", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let mut made = |script: u64| {
        let before = server::records_of(&mut client, TABLE);
        let (error, result) = run(&mut client, script);
        let after = server::records_of(&mut client, TABLE);
        let (id, _) = after
            .iter()
            .find(|(id, _)| before.iter().all(|(old, _)| old != id))
            .expect("the new record committed");
        let stored = [ORIGINAL_YEAR, LIVE_YEAR].map(|field| server::cell(&after, *id, field));
        (
            error,
            result,
            stored.map(Option::unwrap_or_default).join("/"),
        )
    };
    let (error, changed, stored) = made(8);
    assert_eq!(error, 0);
    // The server's clock gives the creation year.
    let year = changed.split('/').next().unwrap().to_owned();
    assert!(year.parse::<u32>().is_ok_and(|y| y >= 2026), "{changed}");
    assert_eq!(changed, format!("{year}/{year}|{year}/2020|{year}/2020|0"));
    assert_eq!(stored, format!("{year}/2020"));
    let (error, set, stored) = made(9);
    assert_eq!(error, 0);
    assert_eq!(set, format!("{year}/{year}|1999/2020|1999/2020|0"));
    assert_eq!(stored, "1999/2020");

    // Record 4 holds Tags[2] and record 3 the text of the container Photo.
    // Duplicate Record gives the rules neither (a field's first repetition
    // alone, and no container), so its creation reads them as empty, and
    // Stamp (0x28), formatted when either is not empty, gets plain text.
    // That value is not kept: the commit computes Stamp over the step's
    // new Tags[2] or Photo and refuses the formatted text (3).
    const PHOTO: u64 = 54;
    let mut names = names;
    names.add_field(TABLE, PHOTO, "Photo");
    let mut root = tree();
    fixture::add_field(&mut root, TABLE, PHOTO, "Photo", 1, 6, 0, 0, 0);
    fixture::add_field(&mut root, TABLE, STAMP, "Stamp", 1, 1, 0, 0x28, 0);
    let stamp = "If ( IsEmpty ( GetRepetition ( Tags ; 2 ) ) and IsEmpty ( Photo ) ; \"plain\" ; \
                 TextColor ( \"styled\" ; RGB ( 255 ; 0 ; 0 ) ) )";
    fixture::add_formula(&mut root, &names, (TABLE, OCCURRENCE), STAMP, 5, stamp);
    for (record, cell) in [(4, TAGS * 256 + 2), (3, PHOTO)] {
        let key = [uint_segment(TABLE), serial::encode(record)];
        root.put(
            &[&key[0], &[5], &key[1], &uint_segment(cell)],
            text_node(&[], "red"),
        );
    }
    for (id, name, to, field) in [(8, "Tags", &[2][..], TAGS), (9, "Photo", &[2, 3], PHOTO)] {
        let mut steps = vec![fixture::on(86, true)];
        steps.extend(to.iter().map(|choice| fixture::go_to_record(*choice)));
        let repetition = if field == TAGS { 2 } else { 1 };
        steps.extend([
            ScriptStep::new(8),
            set_field(field, repetition, "\"blue\""),
            ScriptStep::new(75),
            exit_with("Get ( LastError )"),
        ]);
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, name, steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-kept-auto-entry-unread-copy", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let tasks = server::records_of(&mut client, TABLE);
    assert_eq!(run(&mut client, 8).1, "3");
    assert_eq!(run(&mut client, 9).1, "3");
    assert_eq!(server::records_of(&mut client, TABLE), tasks);

    // Record 4's Name `red` has character formatting, whose text the rules
    // are not given (https://github.com/OpenMaker-Dev/openmaker/issues/1428),
    // so the creation reads it as empty too and Stamp gets plain text. Not
    // kept: Commit Records, and Commit Transaction, compute Stamp over the
    // step's new Name and refuse the formatted text (3).
    let mut root = tree();
    fixture::add_field(&mut root, TABLE, STAMP, "Stamp", 1, 1, 0, 0x28, 0);
    let stamp =
        "If ( IsEmpty ( Name ) ; \"plain\" ; TextColor ( \"styled\" ; RGB ( 255 ; 0 ; 0 ) ) )";
    fixture::add_formula(&mut root, &names, (TABLE, OCCURRENCE), STAMP, 5, stamp);
    let bytes = om_scsu::encode_scsu("red");
    let header = [bytes.len() as u32, 3].map(u32::to_be_bytes).concat();
    let style = [0, 0x17, 0, 22, 1, 0, 0, 9, 221, 0, 0, 255];
    let runs = [1u32, 0, 0, 1, 1, style.len() as u32]
        .map(u32::to_be_bytes)
        .concat();
    let styled = OwnedNode::list(
        Vec::new(),
        vec![
            OwnedNode::leaf([0], header),
            OwnedNode::leaf([1], bytes),
            OwnedNode::list(
                [0xff],
                vec![OwnedNode::leaf([1], [runs, style.to_vec()].concat())],
            ),
        ],
    );
    let key = [uint_segment(TABLE), serial::encode(4)];
    root.put(&[&key[0], &[5], &key[1], &uint_segment(NAME)], styled);
    for (id, name, open, commit) in [(8, "Commit", None, 75), (9, "Transaction", Some(205), 206)] {
        let mut steps = vec![fixture::on(86, true), fixture::go_to_record(2)];
        steps.extend(open.map(ScriptStep::new));
        steps.extend([
            ScriptStep::new(8),
            set_field(NAME, 1, "\"blue\""),
            ScriptStep::new(commit),
            exit_with("Get ( LastError )"),
        ]);
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, name, steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-kept-auto-entry-styled-copy", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let tasks = server::records_of(&mut client, TABLE);
    assert_eq!(run(&mut client, 8).1, "3");
    assert_eq!(run(&mut client, 9).1, "3");
    assert_eq!(server::records_of(&mut client, TABLE), tasks);
}

#[test]
fn server_scripts_validate_every_repetition() {
    // Code (validated Always by `Length ( Self ) <= 3`) gets three
    // repetitions; Name, two, at most 11 characters, validated Always;
    // Tags (three repetitions, value-indexed) unique values, Always; Due
    // (date), At (time) and Stamp (timestamp) at most 6, 5 and 14
    // characters, Always.
    let mut steps = vec![
        fixture::on(86, true),
        fixture::go_to_record(1),
        set_var("$r", "\"\""),
    ];
    let probes: [(u64, i16, &str); 13] = [
        (fixture::CODE, 2, "\"toolong\""),
        (fixture::CODE, 3, "\"abcd\""),
        (fixture::CODE, 2, "\"abc\""),
        (NAME, 2, "\"twelve chars\""),
        (NAME, 2, "\"eleven char\""),
        (TAGS, 3, "\"red\""),
        (fixture::DUE, 1, "\"1/2/26\""),
        (fixture::DUE, 1, "739618"),
        (AT, 1, "\"13:30\""),
        (AT, 1, "60"),
        (STAMP, 1, "\"1/2/2026 13:30\""),
        (STAMP, 1, "\"1/2/26 13:30\""),
        (STAMP, 1, "60"),
    ];
    for (field, repetition, text) in probes {
        steps.extend(commit_repetition(field, repetition, text));
    }
    // Record 2: "red" is in record 1's third repetition; one record may
    // hold a value twice.
    steps.push(fixture::go_to_record(4));
    for (field, repetition, text) in [
        (TAGS, 2, "\"red\""),
        (TAGS, 1, "\"green\""),
        (TAGS, 2, "\"green\""),
    ] {
        steps.extend(commit_repetition(field, repetition, text));
    }
    steps.push(set_var(
        "$r",
        "$r & Tasks::Tags[2] & \"|\" & GetNthRecord ( Tasks::Code[2] ; 1 ) & \"|\" & \
         GetNthRecord ( Tasks::Name[2] ; 1 ) & \"|\" & GetNthRecord ( Tasks::Name ; 1 ) & \
         \"|\" & GetNthRecord ( Tasks::Due ; 1 ) & \"|\" & GetNthRecord ( Tasks::At ; 1 ) & \
         \"|\" & GetNthRecord ( Tasks::Stamp ; 1 ) & \"|\" & \
         GetAsNumber ( GetNthRecord ( Tasks::At ; 1 ) ) & \"|\" & \
         GetAsNumber ( GetNthRecord ( Tasks::Stamp ; 1 ) )",
    ));
    // The kept spellings are found by value.
    for (field, criterion) in [(AT, "13:30:00"), (STAMP, "1/2/2026 1:30 PM")] {
        steps.push(find(28, &[(false, &[(OCCURRENCE, field, criterion)])]));
        steps.push(set_var(
            "$r",
            "$r & \"|\" & Get ( LastError ) & \"/\" & Get ( FoundCount )",
        ));
    }
    steps.push(exit_with("$r"));
    let mut root = tree();
    fixture::add_field(&mut root, TABLE, AT, "At", 1, 4, 0, 0, 0);
    fixture::add_field(&mut root, TABLE, STAMP, "Stamp", 1, 5, 0, 0, 0);
    for (field, limit) in [(fixture::DUE, 6), (AT, 5), (STAMP, 14)] {
        fixture::set_field_validation(&mut root, TABLE, field, 0x600);
        fixture::set_field_byte_limit(&mut root, TABLE, field, limit);
    }
    root.put(
        &[&[17], &[5], &uint_segment(8)],
        script(8, "Validation", steps).encode(),
    );
    fixture::set_field_repetitions(&mut root, TABLE, fixture::CODE, 3);
    fixture::set_field_repetitions(&mut root, TABLE, NAME, 2);
    fixture::set_field_validation(&mut root, TABLE, NAME, 0x600);
    fixture::set_field_byte_limit(&mut root, TABLE, NAME, 11);
    fixture::set_field_validation(&mut root, TABLE, TAGS, 0x410);
    let file = TempFile::from_tree("psos-validation", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // As FileMaker Server's engine (script oracle): a validation
    // calculation checks each repetition on its own value (507); Set Field
    // refuses a value over the maximum number of characters itself (511,
    // the commit has nothing to refuse); a unique value may be in no
    // repetition of another record (504). A date, time or timestamp
    // whose spelling in the file's format is over the limit keeps the
    // text given when it is the same value under the same index key
    // (`13:30`, `1/2/2026 13:30`), which the commit accepts too; else Set
    // Field refuses it (511) and the field keeps its value: `1/2/26` has
    // no date key, and a number is seconds or days where its text is
    // hours or no date (FileMaker is unmeasured,
    // [#2002](https://github.com/OpenMaker-Dev/openmaker/issues/2002)).
    assert_eq!(
        run(&mut client, 8),
        (
            0,
            "0/507,0/507,0/0,511/0,0/0,0/0,511/0,511/0,0/0,511/0,0/0,511/0,511/0,\
             0/504,0/0,0/0,green|abc|eleven char|Write tests|10/1/2026|13:30|\
             1/2/2026 13:30|48600|63902957400|0/1|0/1"
                .to_string()
        )
    );
}

/// A repeating field whose id is above `u64::MAX / 256` (FileMaker issues
/// small ids; a crafted file or catalog upload can hold one): only its
/// first repetition can have a cell, `F * 256 + n` would pass `u64::MAX`.
/// A server script's write to its table validates the field from the
/// cells it can have, never from another field's cell the key would wrap
/// around to: validated not empty and empty, the commit is refused with
/// 509 and record 1 keeps its values (#388).
#[test]
fn server_scripts_validate_a_repeating_field_past_the_largest_cell_key() {
    let big = u64::MAX / 256 + 1;
    let steps = vec![
        fixture::on(86, true),
        fixture::go_to_record(1),
        set_field(NAME, 1, "\"Changed\""),
        ScriptStep::new(75),
        exit_with("Get ( LastError )"),
    ];
    let mut root = tree();
    root.put(
        &[&[17], &[5], &uint_segment(8)],
        script(8, "Write", steps).encode(),
    );
    let (tasks, f) = (uint_segment(TABLE), uint_segment(big));
    root.put(&[&tasks, &[3], &[5], &f, &[16]], text_node(&[], "Big"));
    root.put(
        &[&tasks, &[3], &[5], &f, &[2]],
        OwnedNode::leaf(Vec::new(), definition(1, 1, 0, 3)),
    );
    // Not empty, Always.
    fixture::set_field_validation(&mut root, TABLE, big, 0x408);
    let file = TempFile::from_tree("psos-large-field-id", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // Record 1 holds Count and Due, cells 2 and 3: the cells repetitions 2
    // and 3 of the field would wrap around to.
    let records = server::records_of(&mut client, TABLE);
    assert!(server::cell(&records, 1, COUNT).is_some());
    assert_eq!(run(&mut client, 8), (509, "509".to_string()));
    let records = server::records_of(&mut client, TABLE);
    assert_eq!(server::cell(&records, 1, NAME), Some("Write tests"));
}

/// A locale record (file-metadata.md 2.1) with German formats.
fn german_locale() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(25u32.to_be_bytes());
    out.push(0);
    out.extend(0xf300_0000u32.to_be_bytes());
    for c in [';', '\u{201e}', '\u{201c}', '.', ',', '.', ':'] {
        out.extend((c as u16).to_be_bytes());
    }
    out.extend([2, 1, 3, 1, 6, 8]);
    let days = [
        "Sonntag",
        "Montag",
        "Dienstag",
        "Mittwoch",
        "Donnerstag",
        "Freitag",
        "Samstag",
    ];
    let months = [
        "Januar",
        "Februar",
        "März",
        "April",
        "Mai",
        "Juni",
        "Juli",
        "August",
        "September",
        "Oktober",
        "November",
        "Dezember",
    ];
    let mut strings: Vec<&str> = vec!["", "", "", "€", "+", "-"];
    strings.extend(days);
    strings.extend(days.map(|d| &d[..2]));
    strings.extend(months);
    strings.extend(months.map(|m| &m[..3]));
    strings.extend([
        "Q1", "Q2", "Q3", "Q4", "1", "2", "3", "4", "", ", ", ". ", " ", "",
    ]);
    for text in strings {
        out.push(text.encode_utf16().count() as u8);
        out.extend(om_scsu::encode_scsu(text));
    }
    out
}

#[test]
fn server_scripts_use_the_files_locale() {
    let mut root = tree();
    root.put(
        &[&[2], &[0x0d]],
        OwnedNode::leaf(Vec::new(), german_locale()),
    );
    let file = TempFile::from_tree("psos-locale", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // `Get ( FileLocaleElements )` is the file's record: German (25).
    assert_eq!(run(&mut client, 6), (0, "1,5|Montag|25,".to_string()));
}

/// A server script's Set Field of a lookup's match field performs the
/// lookup also when the value stays, as FileMaker Server's engine does
/// (auto-entry.md, Lookups, battery s41): Tasks::Note, looked up from
/// Notes::Body through Tasks::Name = Notes::Task, typed over, comes back
/// as task 1's note "w" when the script sets Name to its own value.
#[test]
fn set_match_fields_perform_lookups() {
    for calculated in [0, 1, 2] {
        let mut tree = lookup_tree();
        if calculated != 0 {
            const KEY: u64 = 31;
            fixture::add_field(&mut tree, TABLE, KEY, "Match", 2, 1, 0, 0xa000_0020, 0);
            fixture::add_formula(
                &mut tree,
                &names(),
                (TABLE, OCCURRENCE),
                KEY,
                5,
                if calculated == 2 {
                    "GetRepetition ( Name ; 2 )"
                } else {
                    "Name"
                },
            );
            if calculated == 2 {
                tree.put(
                    &[&uint_segment(TABLE), &[3], &[5], &uint_segment(NAME), &[2]],
                    OwnedNode::leaf([], definition(1, 1, 0, 2)),
                );
                let cell = om_data::rules::cell_of(NAME, 2).unwrap();
                tree.put(
                    &[
                        &uint_segment(TABLE),
                        &[5],
                        &serial::encode(1),
                        &uint_segment(cell),
                    ],
                    text_node(&[], "Write tests"),
                );
                tree.put(
                    &[&[17], &[5], &[8]],
                    script(
                        8,
                        "Relookup",
                        vec![
                            fixture::go_to_record(1),
                            set_field(NOTE, 1, "\"typed\""),
                            ScriptStep::new(75),
                            set_var("$typed", "Tasks::Note"),
                            set_field(NAME, 2, "GetRepetition ( Tasks::Name ; 2 )"),
                            ScriptStep::new(75),
                            exit_with("$typed & \"/\" & Get ( LastError ) & \"/\" & Tasks::Note"),
                        ],
                    )
                    .encode(),
                );
            }
            fixture::add_relationship(&mut tree, 1, (OCCURRENCE, KEY), 0, (NOTES_OCCURRENCE, TASK));
            tree.put(
                &[
                    &uint_segment(TABLE),
                    &[5],
                    &serial::encode(1),
                    &uint_segment(KEY),
                ],
                text_node(&[], "Write tests"),
            );
        }
        let file = TempFile::from_tree("psos-relookup", &tree);
        let port = server::start(&file);
        let (mut client, _) = server::logged_in(port, "client");
        assert_eq!(
            run(&mut client, 8),
            (0, "typed/0/w".to_string()),
            "calculated={calculated}"
        );
    }
}

/// Lookups of a time and a timestamp on OpenMaker Server, through the
/// record rules the desktop uses
/// ([#1975](https://github.com/OpenMaker-Dev/openmaker/issues/1975)): setting task 1's Name to its own
/// value copies note w's When, `13:45:30`, into a Time field (60 seconds
/// on, `13:46:30`) and a Text field, and its Made into a Timestamp field,
/// each as its stored text (auto-entry.md, Lookups, battery s43; the copy
/// into a Text field is inferred). A Made cell whose text cannot be read
/// (one byte of truncated SCSU) is not copied as empty over the task's
/// NoteMade, as "copy empty" would: Set Field returns 0, Commit fails with
/// 3 and the task keeps every value.
#[test]
fn set_match_fields_look_up_times() {
    use om_data::field_options::{Lookup, NoMatch};
    let unreadable = OwnedNode::leaf(Vec::new(), vec![0x54]);
    for (tag, made, held, (code, text), stored) in [
        (
            "psos-time-lookups",
            text_node(&[], "11/14/2026 14:45:53"),
            None,
            (0, "0/0/13:45:30/13:46:30/13:45:30/11/14/2026 14:45:53"),
            "13:45:30/11/14/2026 14:45:53",
        ),
        (
            "psos-time-unread",
            unreadable,
            Some("1/1/2020 12:00:00"),
            (3, "0/3//0:01:00//1/1/2020 12:00:00"),
            "/1/1/2020 12:00:00",
        ),
    ] {
        let mut root = lookup_tree();
        fixture::add_field(&mut root, NOTES, WHEN, "When", 1, 4, 0, 0, 0);
        fixture::add_field(&mut root, NOTES, MADE, "Made", 1, 5, 0, 0, 0);
        let (tasks, notes) = (uint_segment(TABLE), uint_segment(NOTES));
        for (field, name, data_type, copied) in [
            (NOTE_AT, "NoteAt", 4, WHEN),
            (NOTE_AT_TEXT, "NoteAtText", 1, WHEN),
            (NOTE_MADE, "NoteMade", 5, MADE),
        ] {
            fixture::add_field(&mut root, TABLE, field, name, 1, data_type, 0, 0x400, 0);
            let lookup = Lookup {
                from: OCCURRENCE,
                to: NOTES_OCCURRENCE,
                copied,
                copy_empty: held.is_some(),
                no_match: NoMatch::DoNotCopy,
            };
            root.put(
                &[&tasks, &[3], &[5], &uint_segment(field), &[8]],
                OwnedNode::leaf(Vec::new(), lookup.encode().unwrap()),
            );
        }
        let note = serial::encode(4);
        root.put(
            &[&notes, &[5], &note, &uint_segment(WHEN)],
            text_node(&[], "13:45:30"),
        );
        root.put(&[&notes, &[5], &note, &uint_segment(MADE)], made);
        if let Some(held) = held {
            root.put(
                &[&tasks, &[5], &serial::encode(1), &uint_segment(NOTE_MADE)],
                text_node(&[], held),
            );
        }
        root.put(
            &[&[17], &[5], &uint_segment(14)],
            script(
                14,
                "Times",
                vec![
                    fixture::go_to_record(1),
                    set_field(NAME, 1, "Tasks::Name"),
                    fixture::set_variable("$set", "Get ( LastError )"),
                    ScriptStep::new(75),
                    exit_with(
                        "$set & \"/\" & Get ( LastError ) & \"/\" & Tasks::NoteAt & \"/\" & \
                         ( Tasks::NoteAt + 60 ) & \"/\" & Tasks::NoteAtText & \"/\" & \
                         Tasks::NoteMade",
                    ),
                ],
            )
            .encode(),
        );
        root.put(
            &[&[17], &[5], &uint_segment(15)],
            script(
                15,
                "Stored",
                vec![
                    fixture::go_to_record(1),
                    exit_with("Tasks::NoteAtText & \"/\" & Tasks::NoteMade"),
                ],
            )
            .encode(),
        );
        let file = TempFile::from_tree(tag, &root);
        let port = server::start(&file);
        let (mut client, _) = server::logged_in(port, "client");
        assert_eq!(run(&mut client, 14), (code, text.to_string()), "{tag}");
        // What another session reads of the stored task.
        let (mut other, _) = server::logged_in(port, "other");
        assert_eq!(run(&mut other, 15), (0, stored.to_string()), "{tag}");
    }
}

/// Relookup Field Contents [Tasks::Name] copies each found task's lookup
/// again, Name itself unchanged (#87). Inside a transaction that skips
/// auto-entry it copies and writes nothing; inside an ordinary one the copy
/// waits for Commit Transaction, which writes it only when its rules
/// change a cell. Task 1's Note, typed over, comes
/// back as its note "w", and task 3, whose Name `東京` is stored in chunks,
/// takes its note "jp". Run again with nothing new to copy, it writes no
/// record: task 1's modification count stays. Through Count, which no
/// lookup matches through, or through a later repetition of Name, the
/// step is 3 and changes nothing.
#[test]
fn relookup_field_contents_copies_the_lookups_again() {
    let relookup = |field: u64, repetition: i16| {
        let mut step = ScriptStep::new(40);
        step.set_flag(flag::NO_INTERACT, true);
        step.set_field_spec(
            0,
            Some(FieldSpec::new(
                StoredKey::from_id(OCCURRENCE).unwrap(),
                StoredKey::from_id(field).unwrap(),
                repetition,
            )),
        );
        step
    };
    let mut tree = lookup_tree();
    let (tasks, notes) = (uint_segment(TABLE), uint_segment(NOTES));
    tree.put(
        &[&tasks, &[5], &serial::encode(3), &uint_segment(NAME)],
        text_node(&[], "東京"),
    );
    for (field, text) in [(BODY, "jp"), (TASK, "東京")] {
        tree.put(
            &[&notes, &[5], &serial::encode(5), &uint_segment(field)],
            text_node(&[], text),
        );
    }
    let ids: RidList = (1..=5).collect();
    tree.put(&[&notes, &[0x0d]], ids.to_node(Vec::new()));
    tree.put(&[&notes, &[0]], OwnedNode::leaf(Vec::new(), vec![1, 5]));
    let open_transaction = |skip_auto_enter: bool| {
        let mut open = ScriptStep::new(205);
        open.set_flag(om_scripts::flag::SELECT_ALL, skip_auto_enter);
        open
    };
    // In place of scripts 5 to 9, so the catalog's index lists them.
    for (id, name, steps) in [
        (
            5u64,
            "Relookup in a transaction",
            vec![
                fixture::go_to_record(1),
                set_field(NOTE, 1, "\"typed\""),
                ScriptStep::new(75),
                open_transaction(false),
                relookup(fixture::NAME, 0),
                set_var("$relookup", "Get ( LastError )"),
                ScriptStep::new(206),
                exit_with("Tasks::Note & \"/\" & $relookup & \"/\" & Get ( LastError )"),
            ],
        ),
        (
            6,
            "Relookup skipped",
            vec![
                fixture::go_to_record(1),
                open_transaction(true),
                relookup(fixture::NAME, 0),
                set_var("$relookup", "Get ( LastError )"),
                ScriptStep::new(206),
                exit_with("Tasks::Note & \"/\" & $relookup & \"/\" & Get ( LastError )"),
            ],
        ),
        (
            8,
            "Relookup through Name",
            vec![
                fixture::go_to_record(1),
                set_field(NOTE, 1, "\"typed\""),
                ScriptStep::new(75),
                relookup(fixture::NAME, 0),
                exit_with("Tasks::Note & \"/\" & Get ( LastError ) & \"/\" & Tasks::Name"),
            ],
        ),
        (
            7,
            "Relookup again",
            vec![
                fixture::go_to_record(1),
                relookup(fixture::NAME, 0),
                open_transaction(false),
                relookup(fixture::NAME, 0),
                ScriptStep::new(206),
            ],
        ),
        (
            9,
            "Relookup refused",
            vec![
                fixture::on(86, true),
                fixture::go_to_record(1),
                relookup(fixture::COUNT, 0),
                set_var("$count", "Get ( LastError )"),
                relookup(fixture::NAME, 2),
                exit_with("$count & \"/\" & Get ( LastError ) & \"/\" & Tasks::Note"),
            ],
        ),
    ] {
        tree.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, name, steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-relookup-step", &tree);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let count = |client: &mut Session| {
        let records = server::records_of(client, TABLE);
        server::cell(&records, 1, 0xfc).map(str::to_owned)
    };
    // A transaction that skips auto-entry copies nothing and writes
    // nothing.
    let before = count(&mut client);
    assert_eq!(run(&mut client, 6), (0, "/0/0".to_string()));
    assert_eq!(count(&mut client), before);
    // Inside an ordinary transaction the copied value is staged, and
    // Commit Transaction writes it.
    assert_eq!(run(&mut client, 5), (0, "w/0/0".to_string()));
    assert_eq!(run(&mut client, 8), (0, "w/0/Write tests".to_string()));
    let records = server::records_of(&mut client, TABLE);
    assert_eq!(server::cell(&records, 3, NOTE), Some("jp"));
    assert_eq!(server::cell(&records, 3, NAME), Some("東京"));
    // Nothing new to copy, outside a transaction or inside one: the
    // record is not written again.
    let before = count(&mut client);
    assert_eq!(run(&mut client, 7).0, 0);
    assert_eq!(count(&mut client), before);
    // The script's last error is the reply's too.
    assert_eq!(run(&mut client, 9), (3, "3/3/w".to_string()));
}

/// An import aborts with 3 when it reaches a record whose relookup the
/// transaction holds (#647). The transaction reverts the relookup and
/// the import leaves even the row it staged before the refusal unchanged.
#[test]
fn an_import_into_a_staged_relookup_is_refused() {
    let mut relookup = ScriptStep::new(40);
    relookup.set_flag(flag::NO_INTERACT, true);
    relookup.set_field_spec(
        0,
        Some(FieldSpec::new(
            StoredKey::from_id(OCCURRENCE).unwrap(),
            StoredKey::from_id(fixture::NAME).unwrap(),
            0,
        )),
    );
    let dir = std::env::temp_dir().join(format!(
        "om-psos-relookup-import-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("Documents")).unwrap();
    std::fs::write(dir.join("Documents").join("counts.tab"), "9\r10\r").unwrap();
    let mut tree = lookup_tree();
    let steps = vec![
        fixture::go_to_record(1),
        set_field(NOTE, 1, "\"typed\""),
        ScriptStep::new(75),
        find(28, &[(false, &[(OCCURRENCE, COUNT, "3")])]),
        ScriptStep::new(205),
        relookup,
        set_var("$relookup", "Get ( LastError )"),
        ScriptStep::new(23), // Show All Records
        // Import into task 4 (Count 1) first, then task 1 (Count 3).
        sort(&spec(false, vec![entry(OCCURRENCE, COUNT, false, None)])),
        set_var("$order", COUNTS),
        set_var("$p", "Get ( DocumentsPath ) & \"counts.tab\""),
        transfer::import_as(
            &["$p"],
            &[COUNT],
            false,
            om_transfer::spec::ImportAction::UpdateFoundSet,
        ),
        ScriptStep::new(206),
        exit_with("$order & \"/\" & $relookup & \"/\" & Get ( LastError )"),
    ];
    tree.put(
        &[&[17], &[5], &uint_segment(8)],
        script(8, "Relookup, then an import", steps).encode(),
    );
    let file = TempFile(dir.join(fixture::FILE));
    fixture::write_tree(&file.0, &tree);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let result = run(&mut client, 8);
    let records = server::records_of(&mut client, TABLE);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(result, (3, "1,3,5,7/0/3".to_string()));
    assert_eq!(server::cell(&records, 1, NOTE), Some("typed"));
    assert_eq!(server::cell(&records, 1, COUNT), Some("3"));
    assert_eq!(server::cell(&records, 4, COUNT), Some("1"));
}

/// A new record's entered value that its replacing auto-entered calculation
/// computes as empty reads as the commit stores it (#474): the commit writes
/// only a nonempty computed value over a new record, so it keeps `manual`,
/// and the script reads `manual` before the commit too.
#[test]
fn an_entered_value_a_replacing_calculation_empties_reads_as_stored() {
    let mut root = tree();
    // Auto-entered calculation (0x8) that replaces an existing value (0x80).
    fixture::add_field(&mut root, TABLE, STAMP, "Stamp", 1, 1, 0, 0x88, 0);
    fixture::add_formula(
        &mut root,
        &names(),
        (TABLE, OCCURRENCE),
        STAMP,
        5,
        "If ( Name = \"clear\" ; \"\" ; \"default\" )",
    );
    root.put(
        &[&[17], &[5], &uint_segment(8)],
        script(
            8,
            "Replaced",
            vec![
                ScriptStep::new(7),
                fixture::set_field(NAME, "\"clear\""),
                fixture::set_field(STAMP, "\"manual\""),
                set_var("$before", "Tasks::Stamp"),
                ScriptStep::new(75),
                exit_with("$before & \"|\" & Get ( LastError ) & \"|\" & Tasks::Stamp"),
            ],
        )
        .encode(),
    );
    let file = TempFile::from_tree("psos-replaced-empty", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(run(&mut client, 8), (0, "manual|0|manual".to_string()));
}

/// A stored cell whose text the server cannot read is not read as empty
/// (<https://github.com/OpenMaker-Dev/openmaker/issues/2041>): Log, whose replacing auto-entry is `Name & ¶ & Log`, holds on
/// record 3 an 8-byte header and one chunk, the header counting one byte
/// more than the chunk holds, and on record 4 a lone surrogate, which is
/// not masked SCSU. Set Field into Name fails at the commit with 3, and
/// Log keeps its bytes. So does Set Field into Log, whether its value
/// reads Log or is a literal: the rules do not read a step's value as the
/// cell's, since its expression may have read the cell as empty
/// (<https://github.com/OpenMaker-Dev/openmaker/issues/2235>). So does a
/// duplicate of record 4, which holds the copied bytes. Record 1, whose
/// Log is empty, takes the value. Record 2 holds the lone surrogate in
/// Raw, a field with no rules, and its duplicate fails too: Stamp, absent
/// there, auto-enters `Raw & "!"` without replacing an existing value
/// (0x28), and the value New Record computed reading the copied Raw as
/// empty is not kept for the commit.
///
/// A step's own calculation is not refused by the rules: Memo, which no
/// rule reads, holds the lone surrogate on record 1. Set Field of Memo to
/// `Memo & "suffix"`, Insert Calculated Result into Memo without Select,
/// which appends to what Memo holds, and Set Next Serial Value of Count to
/// `Memo & "1"` fail with 3, and Memo keeps its bytes
/// (<https://github.com/OpenMaker-Dev/openmaker/issues/2235>). So does
/// Set Field of Memo to `Mates::Memo & "suffix"`, where Mates, the tasks
/// of the same Group (records 1 and 2), is sorted by Memo descending: the
/// sort read record 1's Memo as empty to put record 2's `a` first. So does
/// Set Field of Memo to `Count ( Mates::Seen )`, where Seen, an unstored
/// calculation, is 1 only when the first of the names its evaluations
/// collect in `$seen` is record 1's: the order decides the count. So does
/// Count of Muddled, Seen's twin whose compiled formula does not decode:
/// still an unstored calculation, it is not taken for a stored field. In
/// Find mode the insert appends to the request's criterion and succeeds.
/// Setting Name there, which reads no such cell, still commits.
#[test]
fn a_calculation_over_a_cell_the_server_cannot_read_is_refused() {
    const MUDDLED: u64 = 49;
    const MATES: u64 = 0xd0_004f;
    const RAW: u64 = 50;
    let mut names = names();
    names.add_field(TABLE, MUDDLED, "Muddled");
    names.add_occurrence(MATES, "Mates", TABLE);
    names.add_field(TABLE, RAW, "Raw");
    let mut root = tree();
    // Auto-entered calculation (0x8) that replaces an existing value (0x80).
    fixture::add_field(&mut root, TABLE, LOG, "Log", 1, 1, 0, 0x88, 0);
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, OCCURRENCE),
        LOG,
        5,
        "Name & ¶ & Log",
    );
    fixture::add_field(&mut root, TABLE, RAW, "Raw", 1, 1, 0, 0, 0);
    // Always evaluated (0x20), not replacing an existing value.
    fixture::add_field(&mut root, TABLE, STAMP, "Stamp", 1, 1, 0, 0x28, 0);
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, OCCURRENCE),
        STAMP,
        5,
        "Raw & \"!\"",
    );
    let bytes = om_scsu::encode_scsu("Ada😀");
    let header = [bytes.len() as u32 + 1, 5].map(u32::to_be_bytes).concat();
    let chunked = OwnedNode::list(
        uint_segment(LOG),
        vec![
            OwnedNode::leaf([0], header),
            OwnedNode::leaf(serial::encode(1), bytes),
        ],
    );
    let surrogate = [0x0e, 0xd8, 0].map(|b| b ^ 0x5a).to_vec();
    assert!(om_scsu::decode_scsu(&surrogate).is_err());
    let undecodable = OwnedNode::leaf(uint_segment(LOG), surrogate.clone());
    fixture::add_field(&mut root, TABLE, MEMO, "Memo", 1, 1, 0, 0, 0);
    let memo = OwnedNode::leaf(uint_segment(MEMO), surrogate.clone());
    let unread_raw = OwnedNode::leaf(uint_segment(RAW), surrogate);
    for (record, cell) in [
        (3, &chunked),
        (4, &undecodable),
        (1, &memo),
        (2, &unread_raw),
    ] {
        let key = [uint_segment(TABLE), vec![5], serial::encode(record)];
        root.put(&[&key[0], &key[1], &key[2], &cell.segment], cell.clone());
    }
    // Tasks::Group = Mates::Group, sorted by Mates::Memo descending
    // (`SORT_LEFT_TO_RIGHT` 0x40).
    fixture::add_field(&mut root, TABLE, GROUP_KEY, "Group", 1, 1, 0, 0, 0);
    for (record, field, text) in [(1, GROUP_KEY, "g"), (2, GROUP_KEY, "g"), (2, MEMO, "a")] {
        let key = [uint_segment(TABLE), vec![5], serial::encode(record)];
        let field = uint_segment(field);
        root.put(&[&key[0], &key[1], &key[2], &field], text_node(&[], text));
    }
    // Seen, an unstored (0x2_0000) Number calculation, and Muddled, the
    // same with its compiled formula (child 6) damaged.
    for (field, name) in [(SEEN, "Seen"), (MUDDLED, "Muddled")] {
        fixture::add_field(&mut root, TABLE, field, name, 2, 2, 0, 0x2_0000, 0);
        fixture::add_formula(
            &mut root,
            &names,
            (TABLE, OCCURRENCE),
            field,
            5,
            "Let ( $seen = $seen & Name ; If ( Left ( $seen ; 1 ) = \"W\" ; 1 ; \"\" ) )",
        );
    }
    let muddled = [uint_segment(TABLE), uint_segment(MUDDLED)];
    root.put(
        &[&muddled[0], &[3], &[5], &muddled[1], &[5], &[6]],
        OwnedNode::leaf(Vec::new(), vec![0xff]),
    );
    fixture::add_occurrence(&mut root, MATES, "Mates", TABLE);
    fixture::add_relationship(
        &mut root,
        31,
        (OCCURRENCE, GROUP_KEY),
        0,
        (MATES, GROUP_KEY),
    );
    let mut definition = key(OCCURRENCE);
    definition.extend(key(MATES));
    definition.extend(spec(false, vec![entry(MATES, MEMO, true, None)]).encode());
    definition.extend(spec(false, Vec::new()).encode());
    definition.extend(0x40u32.to_be_bytes());
    root.put(
        &[&[3], &[0xfb], &[5], &[31], &[2]],
        OwnedNode::leaf(Vec::new(), definition),
    );
    // Set Field [Memo; `text`], over Mates.
    let set_memo = |text: &str| {
        let mut ctx = om_formula::Context::new(&names);
        ctx.occurrence = Some(OCCURRENCE);
        let compiled = om_formula::compile(text, &ctx).unwrap();
        let mut step = set_field(MEMO, 1, "\"\"");
        step.set_calculation(
            0,
            Some(&Calculation::new(
                Some(om_formula::formatted::encode(&compiled.tokens)),
                om_formula::polish::encode(&compiled.expr),
            )),
        );
        step
    };
    // Insert Calculated Result [Memo; "suffix"], Select off, and Set Next
    // Serial Value [Count; Memo & "1"].
    let mut insert = set_field(MEMO, 1, "\"suffix\"");
    insert.opcode = 77;
    let mut serial = set_field(COUNT, 1, "Memo & \"1\"");
    serial.opcode = 116;
    for (id, step) in [
        (12, set_field(MEMO, 1, "Memo & \"suffix\"")),
        (13, insert.clone()),
        (14, serial),
        (16, set_memo("Mates::Memo & \"suffix\"")),
        (17, set_memo("Count ( Mates::Seen )")),
        (18, set_memo("Count ( Mates::Muddled )")),
    ] {
        let steps = vec![
            fixture::on(86, true),
            fixture::go_to_record(1),
            step,
            set_var("$step", "Get ( LastError )"),
            ScriptStep::new(75),
            exit_with("$step & \"|\" & Get ( LastError )"),
        ];
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, "Read Memo", steps).encode(),
        );
    }
    // In Find mode the insert appends to the request's criterion, not to
    // record 1's Memo.
    let find = vec![
        fixture::on(86, true),
        fixture::go_to_record(1),
        ScriptStep::new(22),
        insert,
        exit_with("Get ( LastError ) & \"|\" & Memo"),
    ];
    root.put(
        &[&[17], &[5], &uint_segment(15)],
        script(15, "Find Memo", find).encode(),
    );
    // Go to Record First, Last, and Last then Previous, and set a field.
    let bob = (NAME, "\"Bob\"");
    for (id, to, (field, value)) in [
        (8, &[1][..], bob),
        (9, &[2, 3], bob),
        (10, &[2], bob),
        (19, &[2, 3], (LOG, "Log & \"suffix\"")),
        (20, &[2], (LOG, "\"Typed\"")),
    ] {
        let mut steps = vec![fixture::on(86, true)];
        steps.extend(to.iter().map(|choice| fixture::go_to_record(*choice)));
        steps.extend([
            set_field(field, 1, value),
            ScriptStep::new(75),
            exit_with("Get ( RecordID ) & \"|\" & Get ( LastError )"),
        ]);
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, "Set Name", steps).encode(),
        );
    }
    // Duplicate record 4, then record 2 (Last, Previous, Previous).
    for (id, to) in [(11, &[2][..]), (21, &[2, 3, 3])] {
        let mut steps = vec![fixture::on(86, true)];
        steps.extend(to.iter().map(|choice| fixture::go_to_record(*choice)));
        steps.extend([
            ScriptStep::new(8),
            ScriptStep::new(75),
            exit_with("Get ( LastError )"),
        ]);
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, "Duplicate", steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-unread-cell", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // Record `id`'s cell of `field` as the server stores it.
    let stored = |client: &mut Session, id: u64, field: u64| {
        let (table, record) = (uint_segment(TABLE), serial::encode(id));
        let path: [&[u8]; 3] = [&table, &[5], &record];
        let reply = client.download(&path).unwrap();
        let base = path.iter().map(|s| om_hbam::KeySegment(s)).collect();
        let reader = om_hbam::SlotReader::with_path(&reply.slots, base);
        let tree = om_hbam::KeyTree::from_slots(reader).unwrap();
        let cell = tree.node(&path).and_then(|n| n.child(&uint_segment(field)));
        cell.map(om_hbam::Cell::from_node)
    };
    // Set Field of Log to `Log & "suffix"` (19) is refused at the step,
    // whose own calculation reads Log, so its commit has nothing to save
    // (#2235). The literal (20) is refused at the commit.
    for (script, record, cell, error) in [
        (9, 3, &chunked, 3),
        (10, 4, &undecodable, 3),
        (19, 3, &chunked, 0),
        (20, 4, &undecodable, 3),
    ] {
        let kept = Some(om_hbam::Cell::from_owned(cell));
        assert_eq!(stored(&mut client, record, LOG), kept, "{record}");
        let ran = run(&mut client, script).1;
        assert_eq!(ran, format!("{record}|{error}"), "script {script}");
        assert_eq!(stored(&mut client, record, LOG), kept, "{record}");
    }
    let memo = Some(om_hbam::Cell::from_owned(&memo));
    for script in [12, 13, 14, 16, 17, 18] {
        assert_eq!(run(&mut client, script), (0, "3|0".into()), "{script}");
        assert_eq!(stored(&mut client, 1, MEMO), memo, "{script}");
    }
    assert_eq!(run(&mut client, 15), (0, "0|suffix".into()));
    assert_eq!(run(&mut client, 11).1, "3");
    assert_eq!(run(&mut client, 21).1, "3");
    let records = server::records_of(&mut client, TABLE);
    assert_eq!(records.len(), 4);
    assert_eq!(server::cell(&records, 3, NAME), Some("alpha"));
    assert_eq!(server::cell(&records, 4, NAME), None);
    assert_eq!(run(&mut client, 8), (0, "1|0".into()));
    let records = server::records_of(&mut client, TABLE);
    assert_eq!(server::cell(&records, 1, LOG), Some("Bob\r"));
    assert_eq!(stored(&mut client, 1, MEMO), memo);

    // Record 2 also holds Number, `Raw & "x"` not replacing an existing
    // value (0x28), and Stamp reads `Number & "!" & Name`. Its copy keeps
    // Number, whose formula never read Raw, so Stamp keeps what New
    // Record gave it when Name changes, and nothing reads Raw.
    fixture::add_field(&mut root, TABLE, NUMBER, "Number", 1, 1, 0, 0x28, 0);
    names.add_field(TABLE, NUMBER, "Number");
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, OCCURRENCE),
        NUMBER,
        5,
        "Raw & \"x\"",
    );
    let stamp = "Number & \"!\" & Name";
    fixture::add_formula(&mut root, &names, (TABLE, OCCURRENCE), STAMP, 5, stamp);
    root.put(
        &[
            &uint_segment(TABLE),
            &[5],
            &serial::encode(2),
            &uint_segment(NUMBER),
        ],
        text_node(&[], "saved"),
    );
    let mut steps = vec![fixture::on(86, true)];
    steps.extend([2, 3, 3].map(fixture::go_to_record));
    steps.extend([
        ScriptStep::new(8),
        fixture::set_field(NAME, "\"edited\""),
        ScriptStep::new(75),
        exit_with("Get ( LastError )"),
    ]);
    root.put(
        &[&[17], &[5], &uint_segment(22)],
        script(22, "Duplicate", steps).encode(),
    );
    let file = TempFile::from_tree("psos-unread-cell-copied", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let before = server::records_of(&mut client, TABLE);
    assert_eq!(run(&mut client, 22).1, "0");
    let after = server::records_of(&mut client, TABLE);
    let (copy, _) = after
        .iter()
        .find(|(id, _)| before.iter().all(|(old, _)| old != id))
        .expect("the copy committed");
    let cells = [NUMBER, NAME, STAMP].map(|field| server::cell(&after, *copy, field));
    assert_eq!(cells, [Some("saved"), Some("edited"), Some("saved!Ship")]);
}

/// Set Field of text with character styles into a record's field is 3,
/// the field keeping its value, since the server's writes store text
/// alone; a global keeps the styled value for the session
/// ([#1990](https://github.com/OpenMaker-Dev/openmaker/issues/1990)).
/// Insert Calculated Result appends it the same way, after a global's own
/// styled text, also with no current record
/// ([#2389](https://github.com/OpenMaker-Dev/openmaker/issues/2389)).
#[test]
fn a_styled_value_is_refused_in_a_record_and_kept_in_a_global() {
    let mut root = tree();
    let red = r#"TextColor ( "Red" ; RGB ( 255 ; 0 ; 0 ) )"#;
    let blue = r#"TextColor ( "blue" ; RGB ( 0 ; 0 ; 255 ) )"#;
    // Insert Calculated Result [Tasks::field; text], at the field's end.
    let insert = |field, text: &str| {
        let set = fixture::set_field(field, text);
        let mut step = ScriptStep::new(77);
        step.set_field_spec(0, set.field_spec());
        step.set_calculation(0, set.calculation(0).as_ref());
        step
    };
    let css = |color: &str| format!(r#"PatternCount ( GetAsCSS ( Tasks::Setting ) ; "{color}" )"#);
    let steps = vec![
        fixture::on(86, true),
        fixture::set_field(NAME, red),
        set_var("$name", "Get ( LastError )"),
        fixture::set_field(fixture::SETTING, red),
        set_var("$global", "Get ( LastError )"),
        insert(NAME, blue),
        set_var("$inserted", "Get ( LastError )"),
        insert(fixture::SETTING, blue),
        set_var(
            "$r",
            &format!(
                r#"$name & "|" & $global & "|" & $inserted & "|" & Get ( LastError ) & "|" & Tasks::Name & "|" & Tasks::Setting & "|" & {} & "|" & {}"#,
                css("FF0000"),
                css("0000FF"),
            ),
        ),
        // With no current record (Show All Records, Show Omitted Only).
        fixture::set_field(fixture::SETTING, red),
        ScriptStep::new(23),
        ScriptStep::new(27),
        insert(fixture::SETTING, blue),
        exit_with(&format!(
            r#"$r & "/" & Get ( LastError ) & "|" & Get ( FoundCount ) & "|" & Tasks::Setting & "|" & {} & "|" & {}"#,
            css("FF0000"),
            css("0000FF"),
        )),
    ];
    root.put(
        &[&[17], &[5], &uint_segment(8)],
        script(8, "Styled", steps).encode(),
    );
    let file = TempFile::from_tree("psos-styled-value", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(
        run(&mut client, 8).1,
        "3|0|3|0|Write tests|Redblue|1|1/0|0|Redblue|1|1"
    );
}

/// A new record's looked-up value read before its commit (#474) is not
/// entered: a Set Field that clears it clears it, and the commit, which
/// keeps a value a script set over a lookup, stores it empty.
#[test]
fn clearing_a_new_records_previewed_lookup_clears_it() {
    let mut tree = lookup_tree();
    tree.put(
        &[&[17], &[5], &uint_segment(40)],
        script(
            40,
            "Cleared",
            vec![
                ScriptStep::new(7),
                set_field(NAME, 1, "\"Write tests\""),
                set_var("$previewed", "Tasks::Note"),
                set_field(NOTE, 1, "\"\""),
                set_var("$cleared", "Tasks::Note"),
                ScriptStep::new(75),
                exit_with(
                    "$previewed & \"|\" & $cleared & \"|\" & Get ( LastError ) & \"|\" & Tasks::Note",
                ),
            ],
        )
        .encode(),
    );
    let file = TempFile::from_tree("psos-cleared-lookup", &tree);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(run(&mut client, 40), (0, "w||0|".to_string()));
}

/// Open Transaction's "Skip auto-enter options" performs no lookup: a
/// Set Field of Name to its own value then changes nothing, and the
/// commit leaves the record's modification count as it was.
#[test]
fn a_skipped_auto_entry_leaves_a_set_match_field_unwritten() {
    let file = TempFile::from_tree("psos-skip-auto-enter", &lookup_tree());
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    let count = |client: &mut Session| {
        let records = server::records_of(client, TABLE);
        server::cell(&records, 1, 0xfc).map(str::to_owned)
    };
    let before = count(&mut client);
    assert_eq!(run(&mut client, 9), (0, "0".to_string()));
    assert_eq!(count(&mut client), before);
}

/// [`tree`] with Tasks::Note, looked up from Notes::Body through
/// relationship 1, made unsorted.
fn lookup_tree() -> OwnedNode {
    use om_data::field_options::{Lookup, NoMatch};
    let mut root = tree();
    let tasks = uint_segment(TABLE);
    let f = uint_segment(NOTE);
    root.put(&[&tasks, &[3], &[5], &f, &[16]], text_node(&[], "Note"));
    root.put(
        &[&tasks, &[3], &[5], &f, &[2]],
        OwnedNode::leaf(Vec::new(), definition(1, 1, 0x400, 1)),
    );
    let lookup = Lookup {
        from: OCCURRENCE,
        to: NOTES_OCCURRENCE,
        copied: BODY,
        copy_empty: false,
        no_match: NoMatch::DoNotCopy,
    };
    root.put(
        &[&tasks, &[3], &[5], &f, &[8]],
        OwnedNode::leaf(Vec::new(), lookup.encode().unwrap()),
    );
    // Relationship 1 without its sort: the record rules follow unsorted
    // relationships only.
    let mut unsorted = key(OCCURRENCE);
    unsorted.extend(key(NOTES_OCCURRENCE));
    unsorted.extend(spec(false, Vec::new()).encode());
    unsorted.extend(spec(false, Vec::new()).encode());
    // No sort in either direction (`SORT_LEFT_TO_RIGHT` 0x40 off).
    unsorted.extend(0u32.to_be_bytes());
    root.put(
        &[&[3], &[0xfb], &[5], &[1], &[2]],
        OwnedNode::leaf(Vec::new(), unsorted),
    );
    root
}

/// Replace Field Contents on the server (script-runtime.md, "Steps"): every
/// record of the found set, and no other, takes the calculation evaluated
/// on it, a serial number counting up the initial value's last digits, or
/// the current record's value; each is committed (a later session reads
/// them), and the record current before stays current. A refused value
/// stops the step with no record left open; a calculation field is refused
/// before any change. It ran into error 3 before.
#[test]
fn server_replace_field_contents_writes_every_found_record() {
    let file = TempFile::from_tree("psos-replace", &tree());
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // Record 1, omitted, keeps its Count 3.
    assert_eq!(run(&mut client, 10), (0, "0/1/3,50,70,10".into()));
    assert_eq!(run(&mut client, 15), (0, "3,50,70,10".into()));
    assert_eq!(
        run(&mut client, 11),
        (0, "0/1/Write tests,T-08,T-10,T-12".into())
    );
    // The last record's Count, 10, into every record.
    assert_eq!(run(&mut client, 12), (0, "0/4/10,10,10,10".into()));
    assert_eq!(run(&mut client, 15), (0, "10,10,10,10".into()));
    // 507 on the first record: nothing written, no record left open.
    assert_eq!(run(&mut client, 13), (507, "507/1/0/,,,".into()));
    // A calculation field: 201 before any change (Doubled is Count * 2).
    assert_eq!(run(&mut client, 14), (201, "201/1/20,20,20,20".into()));
    // The refused replace leaves the edit visible to calculations. No
    // replacements are written, whether the original edit is reverted or committed.
    assert_eq!(
        run(&mut client, 17),
        (0, "3/Edited/Write tests,T-08,T-10,T-12/10,10,10,10".into())
    );
    assert_eq!(
        run(&mut client, 18),
        (0, "3/Edited/Edited,T-08,T-10,T-12/10,10,10,10".into())
    );
    // Serial numbers from the field's Entry Options: refused (3).
    assert_eq!(
        run(&mut client, 16),
        (3, "3/1/Edited,T-08,T-10,T-12".into())
    );
    // 3, 1, -1 is refused before any of the three found records is written.
    assert_eq!(
        run(&mut client, 19),
        (3, "3/1/Edited,T-08,T-10,T-12".into())
    );
}

#[test]
fn server_replace_field_contents_visits_duplicate_ids_once() {
    let mut root = tree();
    let before = || {
        vec![
            record_list("\"2\" & ¶ & \"2\" & ¶ & \"1\"", true),
            // Start on the second occurrence of record 2.
            fixture::go_to_record(4),
        ]
    };
    let after = "Get ( RecordNumber ) & \"/\" & Get ( FoundCount ) & \"/\" & \
                 ValueCount ( WindowNames ( Get ( FileName ) ) )";
    let calculation = replaced(before(), COUNT, 3, "Count + 1", after);
    let mut serial = replaced(before(), NAME, 2, "3", after);
    serial[3].set_number(2, Some(-2));
    for (id, name, steps) in [
        (21, "Replace duplicates by calculation", calculation),
        (22, "Replace duplicates by descending serials", serial),
    ] {
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, name, steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-replace-duplicates", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // The list and cursor keep both positions for ID 2, but the write
    // visits ID 2 once and assigns serials 3, 1 in first-seen order.
    assert_eq!(run(&mut client, 21), (0, "0/2/3/2/4,6,7,1".into()));
    assert_eq!(run(&mut client, 22), (0, "0/2/3/2/1,3,alpha,".into()));
}

#[test]
fn server_replace_field_contents_revalidates_the_portal_on_each_record() {
    let mut root = tree();
    let layout = uint_segment(fixture::LAYOUT);
    let occurrence = om_hbam::serial::id_of_raw(NOTES_OCCURRENCE).unwrap();
    let rect = om_layout::Rect {
        top: 100.0,
        left: 20.0,
        bottom: 190.0,
        right: 400.0,
        ..Default::default()
    };
    let portal = om_layout::encode::portal_object(50, &rect, &[], occurrence, 3);
    root.put(
        &[&[4], &[5], &layout, &[7]],
        OwnedNode::leaf(
            Vec::new(),
            om_layout::encode::append_to_store(&[], &[50], &[portal]),
        ),
    );
    fixture::set_field_validation(&mut root, TABLE, NAME, 0x405);
    fixture::add_formula(
        &mut root,
        &names(),
        (TABLE, OCCURRENCE),
        NAME,
        0x19,
        "Length ( Self ) <= 6",
    );
    let mut last_portal_row = ScriptStep::new(99);
    last_portal_row.value = 2;
    let steps = replaced(
        vec![
            record_list("\"2\" & ¶ & \"1\" & ¶ & \"3\"", false),
            last_portal_row,
            set_var("$selected", "Get ( ActivePortalRowNumber )"),
        ],
        NAME,
        3,
        "If ( Get ( RecordID ) = 3 ; \"too long\" ; Notes::Body )",
        "$selected & \"/\" & Get ( RecordID ) & \"/\" & Get ( ActivePortalRowNumber ) & \"/\" & \
         Get ( RecordOpenState )",
    );
    root.put(
        &[&[17], &[5], &uint_segment(21)],
        script(21, "Replace with portal row", steps).encode(),
    );
    let file = TempFile::from_tree("psos-replace-portal", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    // Ship has a second note, b-note. Write tests has only w. The last
    // write fails validation, and returning to the renamed Ship clears
    // the old selection because its join no longer finds any notes.
    assert_eq!(
        run(&mut client, 21),
        (507, "507/2/2/0/0/w,b-note,alpha,".into())
    );

    // Ship's note b-note now holds a Body the server cannot read, a lone
    // surrogate, by which the portal's rows are sorted on each visit to
    // Ship. A serial replacement reads no field, so that sort refuses
    // nothing; nor does Count of the notes' Task, the same in any order.
    // A calculation that reads the row's Body (b-note's, read as empty and
    // sorted first) is refused at Ship.
    let surrogate = [0x0e, 0xd8, 0].map(|b| b ^ 0x5a).to_vec();
    let note = [
        uint_segment(NOTES),
        vec![5],
        serial::encode(2),
        uint_segment(BODY),
    ];
    root.put(
        &[&note[0], &note[1], &note[2], &note[3]],
        OwnedNode::leaf(uint_segment(BODY), surrogate),
    );
    let mut first_portal_row = ScriptStep::new(99);
    first_portal_row.value = 1;
    let row = "Get ( ActivePortalRowNumber )";
    for (id, field, choice, text) in [(22, COUNT, 2, "20"), (23, NAME, 3, "Notes::Body")] {
        let steps = replaced(vec![first_portal_row.clone()], field, choice, text, row);
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, "Replace past an unreadable sort key", steps).encode(),
        );
    }
    let count = replaced(Vec::new(), COUNT, 3, "Count ( Notes::Task )", row);
    let only = replaced(Vec::new(), COUNT, 3, "Length ( Notes::Task )", row);
    for (id, steps) in [(24, count), (25, only)] {
        root.put(
            &[&[17], &[5], &uint_segment(id)],
            script(id, "Replace past an unused sort key", steps).encode(),
        );
    }
    let file = TempFile::from_tree("psos-replace-portal-unread", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(run(&mut client, 22), (0, "0/1/20,22,24,26".into()));
    assert_eq!(run(&mut client, 24), (0, "0/0/1,2,0,0".into()));
    assert_eq!(run(&mut client, 23), (3, "3/0/w,Ship,alpha,".into()));

    // With a-note moved to another task, b-note is Ship's only note: a
    // single record, which its unreadable sort key puts in no order.
    let task = [
        uint_segment(NOTES),
        vec![5],
        serial::encode(3),
        uint_segment(TASK),
    ];
    root.put(
        &[&task[0], &task[1], &task[2], &task[3]],
        text_node(&[], "other"),
    );
    let file = TempFile::from_tree("psos-replace-unread-single", &root);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(run(&mut client, 25), (0, "0/0/11,4,0,0".into()));
}

/// A related sort can loop: a sort field of another table's occurrence is
/// read from its first related record, whose relationship may be sorted by
/// a field leading back. Here both of `Tasks::Name ≠ Pages::Body`'s sort
/// orders name a field of each side, so sorting tasks by a page's Body
/// needs the pages sorted by a task's Name, and so on. The sorts nested
/// inside one another stop with 3 (`om_data::host::SortNesting`) instead of
/// overflowing the server's stack.
#[test]
fn a_related_sort_that_loops_stops_with_3() {
    const PAGES: u64 = 0xd0_0032;
    let mut looping = tree();
    fixture::add_occurrence(&mut looping, PAGES, "Pages", NOTES);
    fixture::add_relationship(&mut looping, 30, (OCCURRENCE, NAME), 1, (PAGES, BODY));
    // Each order names both sides, so it loops whichever direction it
    // applies to.
    let both = spec(
        false,
        vec![
            entry(PAGES, BODY, false, None),
            entry(OCCURRENCE, NAME, false, None),
        ],
    );
    let key = |id: u64| {
        let segment = uint_segment(id);
        [vec![segment.len() as u8 + 1, segment.len() as u8], segment].concat()
    };
    let mut definition = key(OCCURRENCE);
    definition.extend(key(PAGES));
    definition.extend(both.encode());
    definition.extend(both.encode());
    // Sorted in both directions (`SORT_LEFT_TO_RIGHT` 0x40,
    // `SORT_RIGHT_TO_LEFT` 0x80).
    definition.extend(0xc0u32.to_be_bytes());
    looping.put(
        &[&[3], &[0xfb], &[5], &[30], &[2]],
        OwnedNode::leaf(Vec::new(), definition),
    );
    looping.put(
        &[&[17], &[5], &uint_segment(12)],
        script(
            12,
            "Loop",
            vec![
                fixture::on(86, true),
                sort(&spec(false, vec![entry(PAGES, BODY, false, None)])),
                exit_with("Get ( LastError )"),
            ],
        )
        .encode(),
    );
    let file = TempFile::from_tree("psos-sort-loop", &looping);
    let port = server::start(&file);
    let (mut client, _) = server::logged_in(port, "client");
    assert_eq!(run(&mut client, 12), (3, "3".to_string()));
}

/// s47: a new record sees the older committed matches through its
/// self-join. With a held peer, the preview leaves its answer out and
/// the commit refuses the read with 3. Exercise both an aggregate and a
/// first-related read that could otherwise use the earlier peer.
#[test]
fn server_scripts_self_join_auto_entry_reads_committed_matches_only() {
    const GROUP: u64 = 0xd0_0019;
    let mut names = names();
    names.add_occurrence(GROUP, "G", TABLE);
    for (kind, read, first, second) in [
        ("count", "Count ( G::Group )", "0", "1"),
        ("first", "G::Name", "", "committed"),
    ] {
        let mut root = tree();
        fixture::add_field(&mut root, TABLE, GROUP_KEY, "Group", 1, 1, 0, 0, 0);
        fixture::add_occurrence(&mut root, GROUP, "G", TABLE);
        fixture::add_relationship(
            &mut root,
            20,
            (OCCURRENCE, GROUP_KEY),
            0,
            (GROUP, GROUP_KEY),
        );
        // The first transaction row takes the constant branch. Only the
        // second can fail by following the join.
        fixture::add_field(&mut root, TABLE, SEEN, "Seen", 1, 1, 0, 0x88, 0);
        fixture::add_formula(
            &mut root,
            &names,
            (TABLE, OCCURRENCE),
            SEEN,
            5,
            &format!("If ( Name = \"peer\" ; \"peer\" ; {read} )"),
        );
        let make = vec![
            ScriptStep::new(7),
            fixture::set_field(NAME, "\"committed\""),
            fixture::set_field(GROUP_KEY, "\"k\""),
            set_var("$preview", "Tasks::Seen"),
            ScriptStep::new(75),
            exit_with("Get ( LastError ) & \"|\" & $preview & \"|\" & Tasks::Seen"),
        ];
        let two = vec![
            fixture::on(86, true),
            ScriptStep::new(205),
            ScriptStep::new(7),
            fixture::set_field(NAME, "\"peer\""),
            fixture::set_field(GROUP_KEY, "\"t\""),
            set_var("$first", "Get ( LastError ) & \"|\" & Tasks::Seen"),
            ScriptStep::new(7),
            fixture::set_field(NAME, "\"reader\""),
            fixture::set_field(GROUP_KEY, "\"t\""),
            set_var("$second", "Get ( LastError ) & \"|\" & Tasks::Seen"),
            ScriptStep::new(206),
            exit_with("$first & \"|\" & $second & \"|\" & Get ( LastError )"),
        ];
        for (id, name, steps) in [(10, "Make", make), (11, "Two", two)] {
            root.put(
                &[&[17], &[5], &uint_segment(id)],
                script(id, name, steps).encode(),
            );
        }
        let file = TempFile::from_tree(&format!("psos-self-join-{kind}"), &root);
        let port = server::start(&file);
        let (mut client, _) = server::logged_in(port, "client");
        assert_eq!(
            run(&mut client, 10),
            (0, format!("0|{first}|{first}")),
            "{read}"
        );
        assert_eq!(
            run(&mut client, 10),
            (0, format!("0|{second}|{second}")),
            "{read}"
        );
        let before = server::records_of(&mut client, TABLE);
        assert_eq!(run(&mut client, 11).1, "0|peer|0||3", "{read}");
        assert_eq!(server::records_of(&mut client, TABLE), before, "{read}");
    }
}
