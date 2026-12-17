//! Portal rows and a script's write rules through the GUI end to end:
//! scripts run on the provider worker against the native provider and an
//! in-process `om-server` hosting the in-memory Tasks file of
//! `om-server/tests/fixtures/tasks.rs`, given a layout "Portals" whose
//! portal shows Notes through relationship 1 (Tasks::Name = Notes::Task,
//! creation allowed), Notes records "first" and "second" of "Write
//! tests", and Status validated Always with at most 3 characters in 3
//! repetitions.
//!
//! - Go to Portal Row moves the active row; `Get ( ActivePortalRowNumber )`,
//!   `Get ( ActiveFieldName )`, `Get ( ActiveFieldTableName )` and a
//!   related field read that row; Next past the last row is 101.
//! - Set Field into a related field writes the active row's record, or
//!   creates one through the relationship (its match field set from the
//!   current record), committed with the current record; a related
//!   record's validation fails the commit (507), not the Set Field.
//! - Delete Portal Row deletes the active row's record with the commit.
//! - OnWindowTransaction (the file's trigger, script 9) runs after the
//!   script, once per commit, with FileMaker's JSON of the records.
//! - A script's writes follow a script's rules (script-runtime.md 13.20,
//!   13.21): a field whose auto-entered value prohibits modification takes
//!   a script's value, maximum characters is Set Field's own 511 (the field
//!   keeping its value), and repetitions past the first are written.
//! - Perform Quick Find searches the layout's own and related fields, each
//!   word in any of them, but not a global field; no match is 401 and
//!   keeps the found set, and a match keeps the current record when the
//!   new found set holds it (query-program.md 6.6).
mod common;
#[path = "../../om-server/tests/fixtures/tasks.rs"]
mod fixture;
mod hosted;
#[path = "../../om-server/tests/fixtures/transfer.rs"]
mod transfer;

use std::path::Path;

use egui_kittest::kittest::{By, NodeT as _, Queryable};
use fixture::{
    calculated_calc as calc, ACCOUNT, BODY, CODE, CREATOR, NAME, NOTES, NOTES_OCCURRENCE,
    OCCURRENCE, PASSWORD, SETTING, STATUS, TABLE, TASK,
};
use om_data::host::CalcNeed;
use om_data::runtime::TriggerEvent;
use om_data::DataProvider;
use om_hbam::slot::uint_segment;
use om_hbam::{serial, OwnedNode, RidList};
use om_scripts::specs::{SortEntry, SortSpec, SpecField};
use om_scripts::{flag, text_node, FieldSpec, Script, ScriptStep, StoredKey};

/// The layout with the portal.
const PORTALS: u64 = 3;
/// Its objects: the portal, the Notes::Body field in it, Tasks::Name,
/// Tasks::Code and the global Tasks::Setting.
const PORTAL: u64 = 1;
const PORTAL_BODY: u64 = 2;
const TASK_NAME: u64 = 3;
const TASK_CODE: u64 = 4;
const TASK_SETTING: u64 = 5;
/// Notes::Extra in the portal: a field FileMaker numbers 200 (its catalog
/// key reads [`EXTRA_RAW`]), two repetitions.
const PORTAL_EXTRA: u64 = 6;
const EXTRA: u64 = 200;
/// A Tasks occurrence related to Tasks by `Name ≠ Name` (relationship 4).
const OTHER_TASKS: u64 = 0xd0_0005;
/// Occurrences of Tasks two relationships away, through Notes
/// ([`add_note_tasks`]).
const NOTE_TASKS: u64 = 0xd0_0006;
const BARE_NOTE_TASKS: u64 = 0xd0_0007;
/// A Notes occurrence three relationships away, through Note tasks.
const FOLLOW_UP_NOTES: u64 = 0xd0_0008;
/// The script OnObjectExit of the portal's Body field runs.
const KEEP: u64 = 18;
/// A button in the portal's rows, labeled [`ROW_ACTION`]: Perform Script
/// [`ROW_BUTTON_SCRIPT`; Parameter: [`ROW_PARAMETER`]].
const ROW_BUTTON: u64 = 7;
const ROW_ACTION: &str = "RowAction";
const ROW_BUTTON_SCRIPT: u64 = 52;
/// The parameter reads the row's record, the active row and the parent's
/// name: Tasks record 2 ("Ship") has the id of the Notes record "first".
const ROW_PARAMETER: &str =
    "Notes::Body & \":\" & Get ( ActivePortalRowNumber ) & \":\" & Tasks::Name";
/// OnObjectExit of Tasks::Code in [`add_code_exit_trigger`]: by `$$mode`
/// it shows a dialog and refuses ("veto") or rewrites the first related
/// note, which then sorts first, and commits ("reorder").
const CODE_EXIT: u64 = 53;
/// The portal's option word: it scrolls (`0x1`), as the templates' 257.
const PORTAL_FLAGS: u64 = 0x101;

/// A minimal protobuf writer for the layout's object store
/// (layout-model.md 5; `docs/re/protobuf/LayoutObject.proto`).
fn varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn uint(number: u32, v: u64, out: &mut Vec<u8>) {
    varint(u64::from(number) << 3, out);
    varint(v, out);
}

fn double(number: u32, v: f64, out: &mut Vec<u8>) {
    varint(u64::from(number) << 3 | 1, out);
    out.extend_from_slice(&v.to_le_bytes());
}

fn bytes(number: u32, b: &[u8], out: &mut Vec<u8>) {
    varint(u64::from(number) << 3 | 2, out);
    varint(b.len() as u64, out);
    out.extend_from_slice(b);
}

fn rect(top: f64, left: f64, bottom: f64, right: f64) -> Vec<u8> {
    let mut out = Vec::new();
    double(1, top, &mut out);
    double(2, left, &mut out);
    double(3, bottom, &mut out);
    double(4, right, &mut out);
    out
}

/// An occurrence as layouts store it: the value of its serial key.
fn alias(occurrence: u64) -> u64 {
    serial::decode(&uint_segment(occurrence)).expect("a serial key")
}

/// A button running `step` (layout-model.md 5.3, `ButtonLayoutObject`).
fn button_object(id: u64, bounds: Vec<u8>, step: &ScriptStep) -> Vec<u8> {
    let mut native = Vec::new();
    uint(1, step.opcode as u64, &mut native);
    uint(2, u64::from(step.value), &mut native);
    uint(3, u64::from(step.flags), &mut native);
    bytes(4, &step.reserved, &mut native);
    let mut button = Vec::new();
    bytes(3, &native, &mut button);
    let mut obj = Vec::new();
    uint(1, 10, &mut obj);
    uint(2, id, &mut obj);
    bytes(4, &bounds, &mut obj);
    bytes(16, &button, &mut obj);
    obj
}

fn field_object(id: u64, occurrence: u64, field: u64, bounds: Vec<u8>) -> Vec<u8> {
    shown_field_object(id, occurrence, field, bounds, 0)
}

/// A field object showing `shown` repetitions (`numOfReps`, stacked
/// vertically) of `field` from `repetition` on.
fn repetition_object(
    id: u64,
    occurrence: u64,
    field: u64,
    (repetition, shown): (u64, u64),
    bounds: Vec<u8>,
) -> Vec<u8> {
    let mut spec = Vec::new();
    uint(1, alias(occurrence), &mut spec);
    uint(2, field, &mut spec);
    uint(3, repetition, &mut spec);
    let mut field_obj = Vec::new();
    bytes(2, &spec, &mut field_obj);
    uint(3, shown, &mut field_obj);
    let mut obj = Vec::new();
    uint(1, 1, &mut obj);
    uint(2, id, &mut obj);
    bytes(4, &bounds, &mut obj);
    bytes(8, &field_obj, &mut obj);
    obj
}

/// [`field_object`] shown as `display` (`displayType`, layout-model.md
/// 5.4): 0 an edit box, 2 a pop-up menu (of no value list here).
fn shown_field_object(
    id: u64,
    occurrence: u64,
    field: u64,
    bounds: Vec<u8>,
    display: u64,
) -> Vec<u8> {
    let mut spec = Vec::new();
    uint(1, alias(occurrence), &mut spec);
    uint(2, field, &mut spec);
    let mut field_obj = Vec::new();
    bytes(2, &spec, &mut field_obj);
    if display != 0 {
        uint(5, display, &mut field_obj);
    }
    let mut obj = Vec::new();
    uint(1, 1, &mut obj);
    uint(2, id, &mut obj);
    bytes(4, &bounds, &mut obj);
    bytes(8, &field_obj, &mut obj);
    obj
}

/// Layout "Portals" on Tasks: Tasks::Name, Tasks::Code, Tasks::Setting,
/// and a portal of Notes (three rows) showing Notes::Body and a button.
fn add_portal_layout(root: &mut OwnedNode) {
    let layout = uint_segment(PORTALS);
    root.put(&[&[4], &[5], &layout, &[16]], text_node(&[], "Portals"));
    let mut def = Vec::new();
    uint(2, alias(OCCURRENCE), &mut def);
    // 480 points wide (`baseWidth`) with a 200-point Body part: Browse
    // draws only the objects on the layout's design surface.
    double(8, 480.0, &mut def);
    root.put(
        &[&[4], &[5], &layout, &[2]],
        OwnedNode::leaf(Vec::new(), def),
    );
    let mut body = Vec::new();
    uint(1, 4, &mut body);
    double(4, 0.0, &mut body);
    double(5, 200.0, &mut body);
    root.put(
        &[&[4], &[5], &layout, &[3], &[1], &[2]],
        OwnedNode::leaf(Vec::new(), body),
    );
    root.put(
        &[&[4], &[5], &layout, &[7]],
        OwnedNode::leaf(Vec::new(), portal_store(PORTAL_FLAGS)),
    );
    for (object, name) in [
        (PORTAL, "Notes portal"),
        (PORTAL_BODY, "Note body"),
        (PORTAL_EXTRA, "Note extra"),
        (TASK_NAME, "Task name"),
        (TASK_CODE, "Task code"),
        (TASK_SETTING, "Task setting"),
    ] {
        root.put(
            &[&[4], &[5], &layout, &[5], &serial::encode(object), &[16]],
            text_node(&[], name),
        );
    }
    // The row button's text (key 2) and parameter calculation (its
    // `ITEMS` 17, item 0).
    root.put(
        &[
            &[4],
            &[5],
            &layout,
            &[5],
            &serial::encode(ROW_BUTTON),
            &[2],
            &[6],
        ],
        OwnedNode::leaf(
            Vec::new(),
            calc(&format!("\"{ROW_ACTION}\"")).polish.unwrap(),
        ),
    );
    root.put(
        &[
            &[4],
            &[5],
            &layout,
            &[5],
            &serial::encode(ROW_BUTTON),
            &[17],
            &[0],
            &[5],
            &[6],
        ],
        OwnedNode::leaf(Vec::new(), calc(ROW_PARAMETER).polish.unwrap()),
    );
}

/// The Notes portal (three rows of Notes::Body, Notes::Extra and the row
/// button), its option word `flags`, at `bounds` in its container.
fn portal_object(occurrence: u64, flags: u64, bounds: Vec<u8>) -> Vec<u8> {
    portal_object_rows(occurrence, flags, (3, 1), bounds)
}

/// The portal with the given number of visible rows and initial row.
fn portal_object_rows(occurrence: u64, flags: u64, rows: (u32, u64), bounds: Vec<u8>) -> Vec<u8> {
    portal_with_children(
        PORTAL,
        occurrence,
        flags,
        rows,
        bounds,
        &[PORTAL_BODY, PORTAL_EXTRA, ROW_BUTTON],
    )
}

fn portal_with_children(
    id: u64,
    occurrence: u64,
    flags: u64,
    (rows, initial): (u32, u64),
    bounds: Vec<u8>,
    children: &[u64],
) -> Vec<u8> {
    let mut portal_obj = Vec::new();
    uint(2, alias(occurrence), &mut portal_obj);
    uint(3, flags, &mut portal_obj);
    if initial > 1 {
        uint(5, initial, &mut portal_obj);
    }
    double(6, f64::from(rows), &mut portal_obj);
    let mut portal = Vec::new();
    uint(1, 9, &mut portal);
    uint(2, id, &mut portal);
    bytes(4, &bounds, &mut portal);
    for &child in children {
        uint(6, child, &mut portal);
    }
    bytes(15, &portal_obj, &mut portal);
    portal
}

/// The Portals layout's object store, the portal's option word `flags`.
fn portal_store(flags: u64) -> Vec<u8> {
    portal_store_shown(flags, 0)
}

/// [`portal_store`], the portal's Notes::Body shown as `body_display`
/// ([`shown_field_object`]).
fn portal_store_shown(flags: u64, body_display: u64) -> Vec<u8> {
    portal_store_columns(flags, body_display, EXTRA)
}

fn portal_store_columns(flags: u64, body_display: u64, second: u64) -> Vec<u8> {
    portal_store_with(
        flags,
        body_display,
        field_object(
            PORTAL_EXTRA,
            NOTES_OCCURRENCE,
            second,
            rect(0.0, 310.0, 20.0, 390.0),
        ),
        field_object(
            TASK_SETTING,
            OCCURRENCE,
            SETTING,
            rect(140.0, 120.0, 160.0, 320.0),
        ),
    )
}

/// [`portal_store_shown`] with the portal's [`PORTAL_EXTRA`] object and
/// the layout's [`TASK_SETTING`] object given.
fn portal_store_with(flags: u64, body_display: u64, extra: Vec<u8>, setting: Vec<u8>) -> Vec<u8> {
    let mut store = Vec::new();
    uint(1, PORTAL, &mut store);
    uint(1, TASK_NAME, &mut store);
    uint(1, TASK_CODE, &mut store);
    uint(1, TASK_SETTING, &mut store);
    bytes(
        2,
        &portal_object(NOTES_OCCURRENCE, flags, rect(60.0, 10.0, 130.0, 410.0)),
        &mut store,
    );
    bytes(
        2,
        &shown_field_object(
            PORTAL_BODY,
            NOTES_OCCURRENCE,
            BODY,
            rect(0.0, 0.0, 20.0, 300.0),
            body_display,
        ),
        &mut store,
    );
    bytes(2, &extra, &mut store);
    bytes(
        2,
        &button_object(
            ROW_BUTTON,
            // Relative to the portal, between Notes::Body and Notes::Extra
            // (its scroll bar is at the right).
            rect(2.0, 301.0, 18.0, 309.0),
            &fixture::perform_script(ROW_BUTTON_SCRIPT),
        ),
        &mut store,
    );
    bytes(
        2,
        &field_object(TASK_NAME, OCCURRENCE, NAME, rect(20.0, 10.0, 40.0, 210.0)),
        &mut store,
    );
    bytes(
        2,
        &field_object(TASK_CODE, OCCURRENCE, CODE, rect(140.0, 10.0, 160.0, 110.0)),
        &mut store,
    );
    bytes(2, &setting, &mut store);
    store
}

/// The Portals layout's objects with the portal alone: none of the
/// layout's own fields.
fn portal_only_store(occurrence: u64, field: u64) -> Vec<u8> {
    let mut store = Vec::new();
    uint(1, PORTAL, &mut store);
    bytes(
        2,
        &portal_object(occurrence, PORTAL_FLAGS, rect(60.0, 10.0, 130.0, 410.0)),
        &mut store,
    );
    bytes(
        2,
        &shown_field_object(
            PORTAL_BODY,
            occurrence,
            field,
            rect(0.0, 0.0, 20.0, 300.0),
            0,
        ),
        &mut store,
    );
    store
}

/// Notes 2 "first" and 3 "second" of "Write tests".
fn add_notes(root: &mut OwnedNode) {
    append_notes(root, &[(2, "first"), (3, "second")]);
}

fn append_notes(root: &mut OwnedNode, notes: &[(u64, &str)]) {
    let table = uint_segment(NOTES);
    let mut list = root
        .at(&[&table, &[0x0d]])
        .and_then(|n| RidList::from_owned(n).ok())
        .unwrap_or_default();
    for &(id, body) in notes {
        let record = serial::encode(id);
        for (field, text) in [(BODY, body), (TASK, "Write tests")] {
            root.put(
                &[&table, &[5], &record, &uint_segment(field)],
                text_node(&[], text),
            );
        }
        list.insert(id);
    }
    root.put(&[&table, &[0x0d]], list.to_node(Vec::new()));
    let last = serial::encode(notes.last().unwrap().0);
    let mut key = vec![last.len() as u8];
    key.extend(last);
    root.put(&[&table, &[0]], OwnedNode::leaf(Vec::new(), key));
}

/// Relationship 1 allows creating Notes from Tasks (option `0x10`,
/// file-metadata.md 4.1).
fn allow_creation(root: &mut OwnedNode) {
    allow_creation_through(root, 1);
}

/// Relationship `id` allows creating its right occurrence's records.
fn allow_creation_through(root: &mut OwnedNode, id: u8) {
    relationship_options(root, id, 0x10);
}

fn relationship_options(root: &mut OwnedNode, id: u8, options: u32) {
    let path: [&[u8]; 5] = [&[3], &[0xfb], &[5], &[id], &[2]];
    let mut definition = root.at(&path).and_then(|n| n.value.clone()).unwrap();
    let at = definition.len() - 4;
    definition[at..].copy_from_slice(&options.to_be_bytes());
    root.put(&path, OwnedNode::leaf(Vec::new(), definition));
}

/// The key Notes::Extra has in the catalog: its id's key segment read
/// big-endian (file-metadata.md 1), not 200.
fn extra_raw() -> u64 {
    serial::raw_of_id(EXTRA).unwrap()
}

/// Notes::Extra, text, two repetitions.
fn add_extra(root: &mut OwnedNode) {
    fixture::add_field(root, NOTES, extra_raw(), "Extra", 1, 1, 0, 0, 0);
    fixture::set_field_repetitions(root, NOTES, extra_raw(), 2);
}

/// Occurrences "Note tasks" and "Bare note tasks" of Tasks, related from
/// Notes by `Notes::Body = Name` (relationships 5 and 6), the first allowing
/// creation: fields two relationships away from Tasks.
fn add_note_tasks(root: &mut OwnedNode) {
    fixture::add_occurrence(root, NOTE_TASKS, "Note tasks", TABLE);
    fixture::add_relationship(root, 5, (NOTES_OCCURRENCE, BODY), 0, (NOTE_TASKS, NAME));
    allow_creation_through(root, 5);
    fixture::add_occurrence(root, BARE_NOTE_TASKS, "Bare note tasks", TABLE);
    fixture::add_relationship(
        root,
        6,
        (NOTES_OCCURRENCE, BODY),
        0,
        (BARE_NOTE_TASKS, NAME),
    );
}

/// A file whose scripts set fields two relationships away
/// ([`add_note_tasks`]): "Two hops" from task 1, whose notes are "first"
/// and "second", "Missing middle" from task 2, which has none.
/// Relationship 1 (Tasks to Notes) allows creation when `middle` is.
fn two_hops_host(middle: bool) -> hosted::Hosted {
    let two_hops = fixture::script(
        1,
        "Two hops",
        vec![
            fixture::on(86, true),
            fixture::go_to_record(1),
            set_field(NOTE_TASKS, CODE, 0, "\"zz\""),
            note("$made", "Get ( LastError )"),
            set_field(BARE_NOTE_TASKS, CODE, 0, "\"yy\""),
            note("$bare", "Get ( LastError )"),
            without_dialog(75),
            note("$commit", "Get ( LastError )"),
            show("\"hops \" & $made & \" \" & $bare & \" \" & $commit"),
        ],
    );
    let missing = fixture::script(
        2,
        "Missing middle",
        vec![
            fixture::on(86, true),
            fixture::go_to_record(2),
            set_field(NOTE_TASKS, CODE, 0, "\"xx\""),
            show("\"missing \" & Get ( LastError )"),
        ],
    );
    let tag = if middle {
        "two-hops"
    } else {
        "two-hops-closed"
    };
    host_note_tasks(tag, &[two_hops, missing], |root| {
        if middle {
            allow_creation(root);
        }
    })
}

fn host_note_tasks(
    tag: &str,
    scripts: &[Script],
    change: impl FnOnce(&mut OwnedNode),
) -> hosted::Hosted {
    let mut root = fixture::tree(scripts, true);
    fixture::add_calculated(&mut root);
    add_notes(&mut root);
    add_note_tasks(&mut root);
    change(&mut root);
    let file = fixture::TempFile::from_tree(&format!("gui-portals-{tag}"), &root);
    hosted::host_file_with(
        &format!("portals-{tag}"),
        Path::new(&file.0),
        fixture::FILE,
        (ACCOUNT, PASSWORD),
        |server| server,
    )
}

/// Occurrence "Other tasks" of Tasks, related by `Tasks::Name ≠ Other
/// tasks::Name` (relationship 4, no creation): record 1's is record 2.
fn add_other_tasks(root: &mut OwnedNode) {
    fixture::add_occurrence(root, OTHER_TASKS, "Other tasks", TABLE);
    fixture::add_relationship(root, 4, (OCCURRENCE, NAME), 1, (OTHER_TASKS, NAME));
}

/// The script the Portals layout's triggers of [`add_layout_trigger`]
/// run: it counts each event in `$$<event>` and returns `$$allow_<event>`
/// (empty: True).
const COUNT: u64 = 40;
/// OnWindowClose's script in the window-close test: it lets the first
/// window close and keeps the second.
const CLOSE_GATE: u64 = 48;

/// A trigger of the Portals layout itself (its `KScriptTriggers` cache,
/// file-metadata.md 7) running [`COUNT`] with the event's name as its
/// parameter.
fn add_layout_trigger(root: &mut OwnedNode, event: TriggerEvent, name: &str) {
    add_layout_trigger_script(root, event, COUNT, name);
}

/// [`add_layout_trigger`] running `script`.
fn add_layout_trigger_script(root: &mut OwnedNode, event: TriggerEvent, script: u64, name: &str) {
    let id = event.id();
    let mut trigger = om_layout::ScriptTrigger {
        event: id,
        script: Some(script),
        file_reference: None,
        external: false,
        modes: 7,
        option: 0,
        extra: Vec::new(),
        parameter: None,
    };
    let compiled = calc(&format!("\"{name}\""));
    trigger.parameter = Some(om_layout::triggers::StoredFormula {
        context: None,
        polish: compiled.polish.unwrap(),
    });
    let layout = uint_segment(PORTALS);
    let event = uint_segment(u64::from(id));
    let cache: [&[u8]; 4] = [&[4], &[5], &layout, &[0x30]];
    let count = root
        .at(&[cache[0], cache[1], cache[2], cache[3], &[4]])
        .and_then(|n| n.value.clone())
        .map_or(0, |v| u16::from_be_bytes([v[0], v[1]]));
    root.put(
        &[cache[0], cache[1], cache[2], cache[3], &[4]],
        OwnedNode::leaf(Vec::new(), (count + 1).to_be_bytes().to_vec()),
    );
    root.put(
        &[cache[0], cache[1], cache[2], cache[3], &[5], &event, &[1]],
        OwnedNode::leaf(Vec::new(), om_layout::triggers::encode_record(&trigger)),
    );
    if let Some(parameter) = &trigger.parameter {
        root.put(
            &[
                cache[0],
                cache[1],
                cache[2],
                cache[3],
                &[5],
                &event,
                &[0x31],
                &[6],
            ],
            OwnedNode::leaf(Vec::new(), parameter.polish.clone()),
        );
    }
}

/// OnObjectExit of the portal's Body field runs [`KEEP`], whose result
/// (`$$allow`) lets the focus leave or keeps it.
fn add_exit_trigger(root: &mut OwnedNode) {
    add_object_exit_trigger(root, PORTAL_BODY, KEEP);
}

/// OnObjectExit of Tasks::Code runs [`CODE_EXIT`].
fn add_code_exit_trigger(root: &mut OwnedNode) {
    add_object_exit_trigger(root, TASK_CODE, CODE_EXIT);
}

/// OnObjectExit of layout object `object` runs `script`.
fn add_object_exit_trigger(root: &mut OwnedNode, object: u64, script: u64) {
    add_object_triggers(root, object, &[(TriggerEvent::ObjectExit, script)]);
}

/// Layout object `object`'s triggers: each event runs its script.
fn add_object_triggers(root: &mut OwnedNode, object: u64, triggers: &[(TriggerEvent, u64)]) {
    common::add_object_triggers(root, PORTALS, object, triggers);
}

fn field_spec(occurrence: u64, field: u64, repetition: i16) -> FieldSpec {
    FieldSpec::new(
        StoredKey::from_id(occurrence).unwrap(),
        StoredKey::from_id(field).unwrap(),
        repetition,
    )
}

/// Set Field [occurrence::field[repetition]; text].
fn set_field(occurrence: u64, field: u64, repetition: i16, text: &str) -> ScriptStep {
    let mut step = ScriptStep::new(76);
    step.set_calculation(0, Some(&calc(text)));
    step.set_field_spec(0, Some(field_spec(occurrence, field, repetition)));
    step
}

/// Go to Portal Row [First 1 / Last 2 / Previous 3 / Next 4].
fn go_to_portal_row(choice: u16) -> ScriptStep {
    let mut step = ScriptStep::new(99);
    step.value = choice;
    step.flags |= flag::MENU_SELECTION | flag::NO_INTERACT;
    step
}

/// Go to Portal Row [By calculation: text].
fn go_to_portal_row_number(text: &str) -> ScriptStep {
    let mut step = go_to_portal_row(5);
    step.set_calculation(0, Some(&calc(text)));
    step
}

/// Go to Related Record [From table: Notes; Using layout: Notes], Show
/// only related records on or off (script-steps.md 11.8).
fn go_to_related_notes(only_related: bool) -> ScriptStep {
    go_to_related(NOTES_OCCURRENCE, fixture::NOTES_LAYOUT, only_related)
}

fn go_to_related(occurrence: u64, layout: u64, only_related: bool) -> ScriptStep {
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
    step.set_flag(flag::RESTORE, only_related);
    step
}

/// Go to Object [Object Name: text].
fn go_to_object(text: &str) -> ScriptStep {
    let mut step = ScriptStep::new(145);
    step.set_calculation(0, Some(&calc(text)));
    step
}

/// Go to Field [occurrence::field].
fn go_to_field(occurrence: u64, field: u64) -> ScriptStep {
    let mut step = ScriptStep::new(17);
    step.set_field_spec(0, Some(field_spec(occurrence, field, 0)));
    step
}

/// `repetition:field:object:row:error` of the focus.
const FOCUS: &str = "Get ( ActiveRepetitionNumber ) & \":\" & Get ( ActiveFieldName ) & \":\" & \
                     Get ( ActiveLayoutObjectName ) & \":\" & Get ( ActivePortalRowNumber ) & \
                     \":\" & Get ( LastError )";

/// Go to Object [Object Name: text; Repetition: repetition].
fn go_to_object_repetition(text: &str, repetition: &str) -> ScriptStep {
    let mut step = go_to_object(text);
    step.set_calculation(1, Some(&calc(repetition)));
    step
}

/// New Window [ Name: name ].
fn new_window(name: &str) -> ScriptStep {
    let mut step = ScriptStep::new(122);
    step.set_calculation(0, Some(&calc(&format!("\"{name}\""))));
    step
}

/// Select Window [ Name: name ].
fn select_window(name: &str) -> ScriptStep {
    let mut step = ScriptStep::new(123);
    step.value = 1;
    step.flags |= flag::MENU_SELECTION;
    step.set_calculation(0, Some(&calc(&format!("\"{name}\""))));
    step
}

fn without_dialog(id: u16) -> ScriptStep {
    let mut step = ScriptStep::new(id);
    step.flags |= flag::NO_INTERACT;
    step
}

/// Set Variable [$name; text], the text in the Tasks context.
fn note(name: &str, text: &str) -> ScriptStep {
    let mut step = ScriptStep::new(141);
    step.set_text(0, Some(name));
    step.set_calculation(1, Some(&calc(text)));
    step
}

/// Show Custom Dialog [ "Portals" ; message ] with an OK button.
fn show(message: &str) -> ScriptStep {
    let mut step = ScriptStep::new(87);
    step.set_calculation(0, Some(&calc("\"Portals\"")));
    step.set_calculation(1, Some(&calc(message)));
    step.set_text(0, Some("OK"));
    step
}

/// `error:row:field:table:body` after the last step.
const STATE: &str = "Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \":\" & \
                     Get ( ActiveFieldName ) & \":\" & Get ( ActiveFieldTableName ) & \":\" & \
                     Notes::Body";

/// The file's OnWindowTransaction script (script-runtime.md 13.26).
const WINDOW_TRANSACTION: u64 = 9;

/// The document preferences `[2, 18]` (file-metadata.md 3.1) with
/// OnWindowTransaction running script 9 and no field name.
fn add_window_transaction(root: &mut OwnedNode) {
    let empty = 0u8;
    let script = serial::encode(WINDOW_TRANSACTION);
    let mut key = vec![script.len() as u8 + 1, script.len() as u8];
    key.extend(script);
    let mut prefs = 0x403u32.to_be_bytes().to_vec();
    prefs.extend([0, 0, empty, empty, empty]);
    prefs.extend(1u16.to_be_bytes());
    prefs.extend(0u16.to_be_bytes());
    prefs.extend(1u16.to_be_bytes());
    prefs.extend(512u32.to_be_bytes());
    prefs.extend([empty, empty]);
    prefs.extend([0, 0, 0, 0]);
    prefs.push(empty);
    prefs.extend(100u16.to_be_bytes());
    prefs.extend(1u16.to_be_bytes());
    prefs.extend(key);
    prefs.push(0);
    root.put(&[&[2], &[0x18]], OwnedNode::leaf(Vec::new(), prefs));
}

/// `error:found:record:body` on the Notes layout.
const RELATED: &str = "Get ( LastError ) & \":\" & Get ( FoundCount ) & \":\" & \
                       Get ( RecordNumber ) & \":\" & Notes::Body";

fn scripts() -> Vec<Script> {
    vec![
        fixture::script(
            1,
            "Rows",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                note("$none", "Get ( ActivePortalRowNumber )"),
                go_to_portal_row(1),
                note("$first", STATE),
                note("$last", "Last ( Notes::Body )"),
                note("$rep", "Get ( ActiveRepetitionNumber )"),
                note(
                    "$object",
                    "Get ( ActiveLayoutObjectName ) & \"=\" & Get ( ActiveFieldContents )",
                ),
                go_to_portal_row(4),
                note("$next", STATE),
                go_to_portal_row(4),
                note("$creation", STATE),
                note("$last", r#"$last & "/" & Last ( Notes::Body )"#),
                go_to_portal_row(4),
                note("$past", STATE),
                go_to_portal_row_number("9"),
                note("$nine", STATE),
                without_dialog(51),
                note("$reverted", STATE),
                note("$last", r#"$last & "/" & Last ( Notes::Body )"#),
                go_to_field(NOTES_OCCURRENCE, BODY),
                go_to_portal_row_number("4"),
                note("$after", STATE),
                go_to_portal_row_number("1"),
                note("$one", STATE),
                go_to_object("\"no such\""),
                note("$missing", STATE),
                go_to_object("\"Notes portal\""),
                note("$portal", STATE),
                note("$rep", "$rep & \"/\" & Get ( ActiveRepetitionNumber )"),
                note(
                    "$object",
                    "$object & \"/\" & Get ( ActiveLayoutObjectName ) & \"=\" & \
                     Get ( ActiveFieldContents )",
                ),
                go_to_portal_row_number("2"),
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"changed\""),
                note("$set", "Get ( LastError ) & \":\" & Notes::Body"),
                without_dialog(75),
                note(
                    "$commit",
                    "Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \":\" & \
                     Substitute ( List ( Notes::Body ) ; ¶ ; \"/\" )",
                ),
                show(
                    "\"none \" & $none & \", first \" & $first & \", next \" & $next & \
                     \", creation \" & $creation & \", past \" & $past & \", nine \" & $nine & \
                     \", revert \" & $reverted & \", past again \" & $after & \
                     \", one \" & $one & \", missing \" & $missing & \", portal \" & $portal & \
                     \", set \" & $set & \", commit \" & $commit & \", rep \" & $rep & \
                     \", object \" & $object & \", last \" & $last",
                ),
            ],
        ),
        fixture::script(
            2,
            "Create",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(2),
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"new note\""),
                note("$set", "Get ( LastError ) & \":\" & Count ( Notes::Body )"),
                without_dialog(75),
                note(
                    "$commit",
                    "Get ( LastError ) & \":\" & List ( Notes::Body ) & \":\" & \
                     List ( Notes::Task )",
                ),
                show("\"set \" & $set & \", commit \" & $commit"),
            ],
        ),
        fixture::script(
            3,
            "Delete",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                without_dialog(104),
                note(
                    "$nothing",
                    "Get ( LastError ) & \":\" & Count ( Notes::Body )",
                ),
                go_to_object("\"Note body\""),
                note("$object", STATE),
                note("$before", "Get ( RecordOpenState )"),
                without_dialog(104),
                note(
                    "$deleted",
                    "Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \":\" & \
                     Substitute ( List ( Notes::Body ) ; ¶ ; \"/\" )",
                ),
                note("$open", "Get ( RecordOpenState )"),
                without_dialog(75),
                note(
                    "$commit",
                    "Get ( LastError ) & \":\" & Count ( Notes::Body )",
                ),
                show(
                    "\"nothing \" & $nothing & \", object \" & $object & \", deleted \" & \
                     $deleted & \", commit \" & $commit & \", open \" & $before & \"/\" & \
                     $open & \"/\" & Get ( RecordOpenState )",
                ),
            ],
        ),
        fixture::script(
            4,
            "Invalid note",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                go_to_portal_row(1),
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"far too long for it\""),
                note("$set", "Get ( LastError )"),
                without_dialog(75),
                note("$commit", "Get ( LastError )"),
                without_dialog(51),
                note("$after", "Substitute ( List ( Notes::Body ) ; ¶ ; \"/\" )"),
                show("\"set \" & $set & \", commit \" & $commit & \", after \" & $after"),
            ],
        ),
        fixture::script(
            6,
            "Commits",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                set_field(OCCURRENCE, NAME, 0, "\"Write tests\""),
                without_dialog(75),
                note("$$after", "\"seen \" & $$n"),
                go_to_portal_row(1),
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"edited\""),
                without_dialog(75),
                go_to_portal_row_number("2"),
                without_dialog(104),
                note("$$deleted", "Get ( LastError )"),
                without_dialog(75),
                note("$$committed", "Get ( LastError )"),
                without_dialog(75),
            ],
        ),
        fixture::script(
            8,
            "Related",
            vec![
                fixture::on(86, true),
                // The window's Notes found set: "Hi" and "first".
                fixture::go_to_layout(fixture::NOTES_LAYOUT),
                fixture::go_to_record(2),
                without_dialog(25),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                go_to_portal_row(1),
                go_to_related_notes(false),
                note("$off", RELATED),
                fixture::go_to_layout(PORTALS),
                go_to_portal_row_number("2"),
                go_to_related_notes(true),
                note("$on", RELATED),
                show("\"off \" & $off & \", on \" & $on"),
            ],
        ),
        fixture::script(
            WINDOW_TRANSACTION,
            "On transaction",
            vec![
                note("$$n", "$$n + 1"),
                note(
                    "$$tx",
                    "$$tx & Substitute ( Substitute ( Get ( ScriptParameter ) ; ¶ ; \"\" ) ; \
                     Char ( 9 ) ; \"\" ) & \"|\"",
                ),
            ],
        ),
        fixture::script(
            7,
            "Show transactions",
            vec![show(
                "$$after & \", \" & $$deleted & \":\" & $$committed & \", \" & $$n & \" \" & $$tx",
            )],
        ),
        fixture::script(
            10,
            "Leave",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                set_field(OCCURRENCE, CODE, 0, "\"a\""),
                set_field(OCCURRENCE, STATUS, 2, "\"ab\""),
                // The first related record (no active row).
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"pending\""),
                show("\"left \" & Get ( LastError )"),
            ],
        ),
        fixture::script(
            11,
            "Status",
            vec![
                fixture::on(86, true),
                set_field(OCCURRENCE, STATUS, 3, "\"x\""),
                without_dialog(75),
                show(
                    "\"status \" & Get ( LastError ) & \":\" & Tasks::Code & \":\" & \
                     Tasks::Status[2] & \":\" & Substitute ( List ( Notes::Body ) ; ¶ ; \"/\" ) & \
                     \" tx \" & $$n",
                ),
            ],
        ),
        fixture::script(
            13,
            "Sorted",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                go_to_portal_row(1),
                note(
                    "$row",
                    "Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \":\" & \
                     Notes::Body",
                ),
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"changed\""),
                note("$set", "Get ( LastError )"),
                without_dialog(104),
                note("$delete", "Get ( LastError )"),
                go_to_related_notes(true),
                note("$related", "Get ( LastError ) & \":\" & Get ( LayoutName )"),
                without_dialog(75),
                note(
                    "$commit",
                    "Get ( LastError ) & \":\" & Substitute ( List ( Notes::Body ) ; ¶ ; \"/\" )",
                ),
                show(
                    "\"sorted row \" & $row & \", set \" & $set & \", delete \" & $delete & \
                     \", related \" & $related & \", commit \" & $commit",
                ),
            ],
        ),
        fixture::script(
            14,
            "Field off",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                go_to_portal_row(1),
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"edited\""),
                // Go to Field [ ]: no field.
                ScriptStep::new(17),
                show(
                    "\"off \" & Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \
                     \":\" & Get ( ActiveFieldName ) & \":\" & Get ( RecordOpenState )",
                ),
            ],
        ),
        fixture::script(
            15,
            "Extra",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                go_to_object_repetition("\"Note extra\"", "2"),
                show(
                    "\"extra \" & Get ( LastError ) & \":\" & Get ( ActiveLayoutObjectName ) & \
                     \":\" & Get ( ActivePortalRowNumber )",
                ),
            ],
        ),
        fixture::script(
            25,
            "Repetition only",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                set_field(OCCURRENCE, STATUS, 2, "\"ab\""),
                show(
                    "\"reps \" & Get ( RecordOpenState ) & \":\" & Get ( RecordOpenCount ) & \
                     \":\" & Get ( ModifiedFields ) & \":\" & Tasks::Status[2]",
                ),
            ],
        ),
        fixture::script(
            26,
            "Extra two",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                // The first related note's two repetitions, committed
                // (the step names the field by its catalog key).
                set_field(NOTES_OCCURRENCE, extra_raw(), 1, "\"one\""),
                set_field(NOTES_OCCURRENCE, extra_raw(), 2, "\"two\""),
                without_dialog(75),
                go_to_object_repetition("\"Note extra\"", "2"),
                show(
                    "\"extra2 \" & Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \
                     \":\" & Get ( ActiveRepetitionNumber ) & \":\" & Get ( ActiveFieldContents )",
                ),
            ],
        ),
        fixture::script(
            27,
            "Leave extra",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                go_to_object_repetition("\"Note extra\"", "2"),
                note("$portal", FOCUS),
                // To Tasks::Name by Go to Object, then by Go to Field.
                go_to_object("\"Task name\""),
                note("$object", FOCUS),
                go_to_object_repetition("\"Note extra\"", "2"),
                go_to_field(OCCURRENCE, NAME),
                note("$field", FOCUS),
                show("\"leave \" & $portal & \" | \" & $object & \" | \" & $field"),
            ],
        ),
        fixture::script(
            16,
            "Other table",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                go_to_portal_row(1),
                without_dialog(104),
                set_field(OTHER_TASKS, CODE, 0, "\"zz\""),
                note("$set", "Get ( LastError )"),
                without_dialog(75),
                show("\"other set \" & $set & \", commit \" & Get ( LastError )"),
            ],
        ),
        fixture::script(
            17,
            "Veto",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                note("$$allow", "0"),
                go_to_portal_row(1),
                go_to_portal_row(4),
                note("$veto", "Get ( ActivePortalRowNumber )"),
                note("$$allow", "1"),
                go_to_portal_row(4),
                note("$allowed", "Get ( ActivePortalRowNumber )"),
                show("\"veto \" & $veto & \", allowed \" & $allowed"),
            ],
        ),
        fixture::script(KEEP, "Keep", vec![fixture::exit_with("$$allow")]),
        fixture::script(
            ROW_BUTTON_SCRIPT,
            "Row button",
            vec![
                note("$p", "Get ( ScriptParameter )"),
                note(
                    "$row",
                    "Get ( ActivePortalRowNumber ) & \":\" & Notes::Body & \":\" & Tasks::Name",
                ),
                // The clicked row's record, not the first related one
                // (Body takes at most 10 characters).
                set_field(NOTES_OCCURRENCE, BODY, 0, "Notes::Body & \"!\""),
                without_dialog(75),
                show(
                    "\"row \" & $p & \"|\" & $row & \"|\" & Get ( LastError ) & \":\" & \
                     Tasks::Code",
                ),
            ],
        ),
        fixture::script(
            CODE_EXIT,
            "Code exit",
            vec![
                fixture::with_calc(68, "$$mode = \"veto\""),
                // The clicked row is not active before the button runs.
                show("\"vetoed \" & Get ( ActivePortalRowNumber )"),
                fixture::exit_with("0"),
                ScriptStep::new(70),
                fixture::with_calc(68, "$$mode = \"reorder\""),
                // No active row: the first related note ("first").
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"zzz\""),
                without_dialog(75),
                ScriptStep::new(70),
                fixture::exit_with("1"),
            ],
        ),
        fixture::script(54, "Mode veto", vec![note("$$mode", "\"veto\"")]),
        fixture::script(55, "Mode reorder", vec![note("$$mode", "\"reorder\"")]),
        fixture::script(
            COUNT,
            "Count",
            vec![
                note(
                    "$event",
                    "Get ( ScriptParameter )",
                ),
                note(
                    "$$events",
                    "$$events & $event & \";\"",
                ),
                fixture::exit_with(
                    "Case ( $event = \"commit\" ; $$allow_commit ; $event = \"exit\" ; \
                     $$allow_exit ; $event = \"mode\" ; $$allow_mode ; \"\" ) ≠ \"0\"",
                ),
            ],
        ),
        dirty_windows(45, "Dirty windows", "w2"),
        // Exit Application.
        fixture::script(51, "Exit app", vec![ScriptStep::new(44)]),
        fixture::script(
            49,
            "Pause left",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                set_field(OCCURRENCE, CODE, 0, "\"p\""),
                // Pause/Resume Script [Indefinitely].
                ScriptStep::new(62),
                show("\"resumed \" & Get ( RecordNumber ) & \":\" & Tasks::Code"),
            ],
        ),
        fixture::script(
            50,
            "Pause here",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                ScriptStep::new(62),
                show("\"resumed \" & Get ( RecordNumber ) & \":\" & Tasks::Code"),
            ],
        ),
        fixture::script(
            CLOSE_GATE,
            "Close gate",
            vec![
                note("$$closes", "$$closes + 1"),
                note("$$events", "$$events & Get ( ScriptParameter ) & \";\""),
                fixture::exit_with("$$closes < 2"),
            ],
        ),
        dirty_windows(46, "Dirty refusal", "toolong"),
        fixture::script(
            47,
            "Restyle",
            vec![
                {
                    let mut title = ScriptStep::new(124);
                    title.set_calculation(1, Some(&calc("\"Renamed\"")));
                    title
                },
                {
                    let mut hide = ScriptStep::new(29);
                    hide.value = 2;
                    hide.flags |= flag::MENU_SELECTION;
                    hide
                },
            ],
        ),
        fixture::script(
            43,
            "Reset events",
            vec![note("$$events", "\"\""), note("$$n", "\"\"")],
        ),
        fixture::script(
            44,
            "Show events",
            vec![show("\"events \" & $$events & \" tx \" & $$n")],
        ),
        fixture::script(
            41,
            "Two portal windows",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                new_window("W2"),
                without_dialog(25),
                select_window("Tasks"),
                set_field(OCCURRENCE, CODE, 0, "\"w1\""),
                select_window("W2"),
            ],
        ),
        fixture::script(
            42,
            "Where",
            vec![
                fixture::on(86, true),
                select_window("Tasks"),
                note(
                    "$w1",
                    "Get ( RecordNumber ) & \"/\" & Get ( FoundCount ) & \"/\" & Tasks::Name",
                ),
                select_window("W2"),
                note(
                    "$w2",
                    "Get ( RecordNumber ) & \"/\" & Get ( FoundCount ) & \"/\" & Tasks::Name",
                ),
                show("\"where \" & $w1 & \" \" & $w2 & \" events \" & $$events"),
            ],
        ),
        fixture::script(31, "Mode gate", vec![note("$$exits", "$$exits + 1"), fixture::exit_with("$$allowExit")]),
        fixture::script(32, "Allow mode", vec![note("$$allow", "1"), note("$$allowExit", "1")]),
        fixture::script(33, "Refuse mode", vec![note("$$allow", "1"), note("$$allowExit", "0")]),
        fixture::script(34, "Show gates", vec![show("\"gates \" & $$commits & \":\" & $$exits")]),
        fixture::script(35, "Leave new", vec![
            fixture::go_to_layout(PORTALS), without_dialog(7),
            set_field(OCCURRENCE, NAME, 0, "\"New task\""),
            set_field(OCCURRENCE, STATUS, 2, "\"new\""),
        ]),
        // A record held in Tasks' window while W2 opens a transaction, and
        // the transaction committed from Tasks (#892).
        fixture::script(96, "Apart from a transaction", vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            new_window("W2"),
            select_window("Tasks"),
            without_dialog(7),
            set_field(OCCURRENCE, NAME, 0, "\"Apart\""),
            select_window("W2"),
            ScriptStep::new(205),
            select_window("Tasks"),
            ScriptStep::new(206),
            note("$e", "Get ( LastError )"),
            show("\"apart \" & $e & \":\" & Tasks::Name"),
        ]),
        // A stored calculation read before the commit, over the record's
        // unsaved change of its input (#1104).
        fixture::script(99, "Doubled before commit", vec![
            fixture::go_to_layout(PORTALS),
            without_dialog(7),
            set_field(OCCURRENCE, fixture::COUNT, 0, "4"),
            show("\"doubled \" & Tasks::Doubled"),
        ]),
        // A new record whose commit has only a related record to write
        // (#931).
        fixture::script(64, "New with a note", vec![
            fixture::go_to_layout(PORTALS), without_dialog(7),
            set_field(NOTES_OCCURRENCE, BODY, 0, "\"new note\""),
            without_dialog(75),
        ]),
        fixture::script(30, "Delete then edit first", vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
            go_to_portal_row(1),
            without_dialog(104),
            note("$first", "Notes::Body"),
            note("$list", "List ( Notes::Body )"),
            set_field(NOTES_OCCURRENCE, BODY, 0, "\"after\""),
            note("$written", "Get ( LastError ) & \":\" & Notes::Body"),
            without_dialog(75),
            show("\"first \" & $first & \", list \" & $list & \", written \" & $written & \", count \" & Count ( Notes::Body )"),
        ]),
        fixture::script(
            21,
            "Commit gate",
            vec![
                note("$$commits", "$$commits + 1"),
                fixture::exit_with("$$allow"),
            ],
        ),
        fixture::script(22, "Allow commit", vec![note("$$allow", "1")]),
        fixture::script(23, "Refuse commit", vec![note("$$allow", "0")]),
        fixture::script(24, "Show commits", vec![show("\"commits \" & $$commits")]),
        fixture::script(
            19,
            "Show portals",
            vec![
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                show("\"on \" & Get ( LayoutName )"),
            ],
        ),
        fixture::script(
            20,
            "Second window",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                new_window("W2"),
                set_field(OCCURRENCE, CODE, 0, "\"w2\""),
                without_dialog(75),
                select_window("Tasks"),
                show("\"back \" & Get ( LastError ) & \":\" & Get ( WindowName )"),
            ],
        ),
        fixture::script(
            60,
            "Quick find",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::with_calc(150, "\"tests second\""),
                note("$both", QUICK_FOUND),
                fixture::with_calc(150, "\"ship first\""),
                note("$none", QUICK_FOUND),
                set_field(OCCURRENCE, SETTING, 0, "\"zebra\""),
                fixture::with_calc(150, "\"zebra\""),
                note("$global", QUICK_FOUND),
                fixture::with_calc(150, "\"ship\""),
                note("$ship", QUICK_FOUND),
                fixture::with_calc(150, "\" \""),
                note("$empty", "Get ( LastError )"),
                // Both tasks hold "zz": on the second, a Quick Find for it
                // keeps the second current.
                ScriptStep::new(23),
                fixture::go_to_record(1),
                set_field(OCCURRENCE, CODE, 0, "\"zz\""),
                fixture::go_to_record(2),
                set_field(OCCURRENCE, CODE, 0, "\"zz\""),
                fixture::with_calc(150, "\"zz\""),
                note(
                    "$kept",
                    "Get ( FoundCount ) & \":\" & Get ( RecordNumber ) & \":\" & Tasks::Name",
                ),
                show(
                    "\"quick \" & $both & \", none \" & $none & \", global \" & $global & \
                     \", ship \" & $ship & \", empty \" & $empty & \", kept \" & $kept",
                ),
            ],
        ),
        fixture::script(
            12,
            "Read setting",
            vec![show("\"setting \" & Tasks::Setting & \":\" & Tasks::Code")],
        ),
        fixture::script(
            5,
            "Script rules",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                set_field(OCCURRENCE, CREATOR, 0, "\"Script\""),
                note("$creator", "Get ( LastError )"),
                set_field(OCCURRENCE, STATUS, 0, "\"toolong\""),
                note("$long", "Get ( LastError ) & \":\" & Tasks::Status"),
                set_field(OCCURRENCE, STATUS, 2, "\"ok\""),
                note("$second", "Get ( LastError ) & \":\" & Tasks::Status[2]"),
                note(
                    "$modified",
                    "Substitute ( Get ( ModifiedFields ) ; ¶ ; \"/\" )",
                ),
                without_dialog(75),
                note(
                    "$commit",
                    "Get ( LastError ) & \":\" & Tasks::Creator & \":\" & Tasks::Status[2]",
                ),
                show(
                    "\"creator \" & $creator & \", long \" & $long & \", second \" & $second & \
                     \", modified \" & $modified & \", commit \" & $commit",
                ),
            ],
        ),
        // The starter solutions' add-row buttons (Meetings' Add Topic).
        fixture::script(
            61,
            "Add note",
            vec![
                go_to_object("\"Notes portal\""),
                go_to_portal_row(2),
                go_to_field(NOTES_OCCURRENCE, BODY),
            ],
        ),
        // The portal Body field's object triggers (`add_object_triggers`),
        // run by the user's edit, not in the Scripts menu.
        hidden(fixture::script(
            BODY_ENTER,
            "Body entered",
            vec![note(
                "$$enter",
                &format!("$$enter & \"[\" & {OBJECT_STATE} & \"]\""),
            )],
        )),
        // A step that leaves a field: its triggers' scripts (#1030).
        hidden(fixture::script(
            BODY_COMMIT,
            "Commit the row",
            vec![without_dialog(75)],
        )),
        hidden(fixture::script(
            BODY_LOG,
            "Log the row",
            vec![set_field(OCCURRENCE, fixture::COUNT, 0, "77")],
        )),
        hidden(fixture::script(
            UPPER_STATUS,
            "Upper status",
            vec![set_field(OCCURRENCE, STATUS, 2, "Upper ( Tasks::Status[2] )")],
        )),
        hidden(fixture::script(
            NOTE_GLOBAL,
            "Note global",
            vec![set_field(NOTES_OCCURRENCE, STATUS, 2, "\"g\"")],
        )),
        hidden(fixture::script(
            LEAVE_AND_RETURN,
            "Leave and return",
            vec![
                go_to_field(OCCURRENCE, CODE),
                go_to_field(NOTES_OCCURRENCE, BODY),
                without_dialog(75),
            ],
        )),
        hidden(fixture::script(
            SAVE_NUMBER,
            "Body saved with its number",
            vec![note(
                "$$save",
                &format!(
                    "$$save & \"[\" & {OBJECT_STATE} & \":\" & GetField ( \"Notes::Number\" ) & \"]\""
                ),
            )],
        )),
        hidden(fixture::script(
            SAVE_NUMBER_REFUSED_ONCE,
            "Body saved with its number, refused once",
            vec![
                note(
                    "$$save",
                    &format!(
                        "$$save & \"[\" & {OBJECT_STATE} & \":\" & GetField ( \"Notes::Number\" ) & \"]\""
                    ),
                ),
                note("$$refused", "$$refused + 1"),
                fixture::exit_with("$$refused > 1"),
            ],
        )),
        hidden(fixture::script(
            SAVE_REFUSED_ONCE,
            "Body saved, refused once",
            vec![
                note(
                    "$$save",
                    &format!("$$save & \"[\" & {OBJECT_STATE} & \":\" & Notes::Body & \"]\""),
                ),
                note("$$refused", "$$refused + 1"),
                fixture::exit_with("$$refused > 1"),
            ],
        )),
        hidden(fixture::script(
            CODE_NORMALIZE,
            "Normalize the code",
            vec![set_field(OCCURRENCE, CODE, 0, "\"zz\"")],
        )),
        hidden(fixture::script(
            COMMIT_VETO,
            "Refuse the commit",
            vec![fixture::exit_with("False")],
        )),
        hidden(fixture::script(
            BODY_MODIFY,
            "Body modified",
            vec![note("$$modify", "$$modify + 1")],
        )),
        hidden(fixture::script(
            BODY_SAVE,
            "Body saved",
            // The row's related field, in its row's context: a stored
            // record's, and a begun one's (#1014).
            vec![note(
                "$$save",
                &format!("$$save & \"[\" & {OBJECT_STATE} & \":\" & Notes::Body & \"]\""),
            )],
        )),
        fixture::script(
            75,
            "Filtered",
            vec![
                fixture::on(86, true),
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                go_to_portal_row(1),
                note(
                    "$row",
                    "Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \":\" & \
                     Notes::Body",
                ),
                go_to_related_notes(true),
                note(
                    "$related",
                    "Get ( LastError ) & \":\" & Get ( LayoutName ) & \":\" & Get ( FoundCount ) & \
                     \":\" & Get ( RecordNumber ) & \":\" & Notes::Body",
                ),
                fixture::go_to_record(1),
                note("$first", "Notes::Body"),
                fixture::go_to_record(2),
                show(
                    "\"filtered row \" & $row & \", related \" & $related & \
                     \", first \" & $first & \", last \" & Notes::Body",
                ),
            ],
        ),
        fixture::script(
            74,
            "Object triggers",
            vec![show(
                "\"objects \" & $$enter & \"|\" & $$modify & \"|\" & $$save",
            )],
        ),
    ]
}

/// The scripts the portal's Body field object's triggers run.
const BODY_ENTER: u64 = 71;
const BODY_MODIFY: u64 = 72;
const BODY_SAVE: u64 = 73;
/// Commit Records [With dialog: Off], and Set Field [Tasks::Count; 77]:
/// a portal field's triggers when a step leaves it (#1030).
const BODY_COMMIT: u64 = 76;
const BODY_LOG: u64 = 77;
/// Set Field [Tasks::Code; "zz"], and Exit Script [False] (#1030).
const CODE_NORMALIZE: u64 = 78;
/// Go to Field [Tasks::Code], Go to Field [Notes::Body], Commit Records
/// [With dialog: Off] (#1040).
const LEAVE_AND_RETURN: u64 = 80;
/// [`BODY_SAVE`]'s record, then a refusal the first time it runs.
const SAVE_REFUSED_ONCE: u64 = 81;
/// [`BODY_SAVE`]'s record with the row's Notes::Number, read by name (the
/// field exists only in the files that add it).
const SAVE_NUMBER: u64 = 82;
/// [`SAVE_NUMBER`]'s record, then a refusal the first time it runs.
const SAVE_NUMBER_REFUSED_ONCE: u64 = 83;
const COMMIT_VETO: u64 = 79;
/// Set Field [Tasks::Status[2]; Upper ( Tasks::Status[2] )] (#185).
const UPPER_STATUS: u64 = 84;
/// Set Field [Notes::gStatus[2]; "g"]: a repeating global of Notes whose
/// field id is Tasks::Status's (#185).
const NOTE_GLOBAL: u64 = 85;
/// `field:row:contents` of the active field.
const OBJECT_STATE: &str =
    "Get ( ActiveFieldName ) & \":\" & Get ( ActivePortalRowNumber ) & \":\" & \
                            Get ( ActiveFieldContents )";

/// `script`, left out of the Scripts menu.
fn hidden(mut script: Script) -> Script {
    script.set_in_scripts_menu(false);
    script
}

/// What a Quick Find left: its error, the found count and the current
/// task.
const QUICK_FOUND: &str = "Get ( LastError ) & \":\" & Get ( FoundCount ) & \":\" & Tasks::Name";

/// The portal sorts its own rows by Notes::Body, descending (its
/// `KSortOrder`, key 10 of its attribute catalog, calc-encoding.md 8).
fn sort_portal(root: &mut OwnedNode) {
    sort_portal_by(root, NOTES_OCCURRENCE, BODY);
}

fn sort_portal_by(root: &mut OwnedNode, occurrence: u64, field: u64) {
    let spec = SortSpec {
        keep_sorted: true,
        blanks_last: false,
        fields: vec![SortEntry {
            field: SpecField {
                occurrence: Some(occurrence),
                field,
                repetition: 1,
            },
            summary: None,
            value_list: None,
            descending: true,
            locale: 0,
        }],
    };
    root.put(
        &[
            &[4],
            &[5],
            &uint_segment(PORTALS),
            &[5],
            &serial::encode(PORTAL),
            &[10],
        ],
        OwnedNode::leaf(Vec::new(), spec.encode()),
    );
}

/// The portal's filter `Notes::Body ≠ "first"` (object calculation 37,
/// layout-model.md 5.3): it shows note 3 ("second") only.
fn filter_portal(root: &mut OwnedNode) {
    portal_filter(root, "Notes::Body ≠ \"first\"");
}

/// A filter by row number, `Mod ( Get ( RecordNumber ) ; 2 ) = 1`: the
/// portal shows its odd rows, note 2 ("first") only of the two.
fn filter_portal_by_row(root: &mut OwnedNode) {
    portal_filter(root, "Mod ( Get ( RecordNumber ) ; 2 ) = 1");
}

/// The portal's filter calculation `formula`.
fn portal_filter(root: &mut OwnedNode, formula: &str) {
    root.put(
        &[
            &[4],
            &[5],
            &uint_segment(PORTALS),
            &[5],
            &serial::encode(PORTAL),
            &[37],
            &[6],
        ],
        OwnedNode::leaf(Vec::new(), calc(formula).polish.unwrap()),
    );
}

/// [`sort_portal`], the sort turned on for the window too (option `0x8`):
/// Browse shows "second" before "first".
fn display_sorted(root: &mut OwnedNode) {
    sort_portal(root);
    root.put(
        &[&[4], &[5], &uint_segment(PORTALS), &[7]],
        OwnedNode::leaf(Vec::new(), portal_store(PORTAL_FLAGS | 0x8)),
    );
}

/// The fixture's file with the portal layout, the notes and Status's
/// rule, hosted.
fn host(tag: &str) -> hosted::Hosted {
    host_with(tag, |_| {})
}

/// [`host`], the file changed by `change` first.
fn host_with(tag: &str, change: impl FnOnce(&mut OwnedNode)) -> hosted::Hosted {
    host_configured(tag, change, |server| server)
}

/// [`host_with`], the server changed by `configure` before it serves.
fn host_configured(
    tag: &str,
    change: impl FnOnce(&mut OwnedNode),
    configure: impl FnOnce(om_server::Server) -> om_server::Server,
) -> hosted::Hosted {
    let mut root = fixture::tree(&scripts(), true);
    fixture::add_calculated(&mut root);
    add_portal_layout(&mut root);
    add_notes(&mut root);
    add_extra(&mut root);
    allow_creation(&mut root);
    add_window_transaction(&mut root);
    // Status: at most 3 characters (0x200), validated Always (0x400), three
    // repetitions.
    fixture::set_field_validation(&mut root, TABLE, STATUS, 0x600);
    fixture::set_field_byte_limit(&mut root, TABLE, STATUS, 3);
    fixture::set_field_repetitions(&mut root, TABLE, STATUS, 3);
    change(&mut root);
    let file = fixture::TempFile::from_tree(&format!("gui-portals-{tag}"), &root);
    hosted::host_file_with(
        &format!("portals-{tag}"),
        Path::new(&file.0),
        fixture::FILE,
        (ACCOUNT, PASSWORD),
        configure,
    )
}

/// The window the tests open their file in: tall enough for the whole
/// Scripts menu of the file's scripts below the menu bar, as
/// [`run_script`] checks.
const WINDOW: egui::Vec2 = egui::vec2(1060.0, 1500.0);

/// Open the hosted file in the window.
fn open(hosted: &hosted::Hosted) -> common::App {
    let mut app = common::harness_sized(Box::new(hosted.provider()), WINDOW);
    hosted.fill_form(&mut app);
    common::click(&mut app, "Open");
    common::wait_until(&mut app, "hosted file", |app| {
        assert!(app.state().error().is_none(), "native connection failed");
        app.state().is_settled()
    });
    app
}

/// Choose `script` in the root window's Scripts menu (the first, with
/// several windows).
///
/// The menu lists the scripts once the worker has read them. In the frame
/// they arrive the menu still stands where its "Loading Scripts…" row
/// stood, and egui moves a menu taller than the room below the bar up the
/// frame after, to keep it on screen. A click aimed in that first frame
/// then chose the script one row further down
/// ([#550](https://github.com/OpenMaker-Dev/openmaker/issues/550)). So the
/// menu must fit below the bar, which is checked once the item has shown
/// for a few frames.
fn run_script(app: &mut common::App, script: &str) {
    open_root_menu(app, "Scripts");
    common::wait_for_label(app, script);
    let bar = app
        .query_all(
            By::new()
                .role(egui::accesskit::Role::Button)
                .label("Scripts"),
        )
        .next()
        .unwrap()
        .rect();
    let menu = app.get_by_label("Script Workspace...").rect();
    assert!(
        menu.top() >= bar.bottom(),
        "the Scripts menu is taller than the room below the menu bar: make WINDOW taller"
    );
    common::click(app, script);
}

/// Run `script`, wait for its dialog, check that it shows `expected`, and
/// close it.
fn expect(app: &mut common::App, script: &str, expected: &str) {
    run_script(app, script);
    expect_shown(app, expected);
}

/// Wait for the dialog a script shows, check that it shows `expected`,
/// and close it.
fn expect_shown(app: &mut common::App, expected: &str) {
    let start = expected.split(' ').next().unwrap_or_default().to_owned();
    let prefix = format!("{start} ");
    // As `common::wait_until`, saying on a timeout which dialog it was and
    // what the window shows instead: a script still running, or the
    // alert of one that failed (#1085). It names the scripts the window
    // started and what the running one waits on, which tells a slow
    // script from another one: a Scripts menu click that slipped a row
    // ran the script below it, which waited in its own dialog
    // ([#550](https://github.com/OpenMaker-Dev/openmaker/issues/550)).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        app.step();
        if app.query(By::new().label_contains(&prefix)).is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the dialog {expected:?}: a script running {}, waiting on {:?}, \
             the scripts started {:?}, the window's error {:?}",
            app.state().script_running(),
            app.state().script_prompt(),
            app.state().scripts_started(),
            app.state().error(),
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    app.run_steps(3);
    let shown = app
        .query(By::new().label_contains(&prefix))
        .map(|n| {
            let node = n.accesskit_node();
            node.label().or_else(|| node.value()).unwrap_or_default()
        })
        .unwrap_or_default();
    assert_eq!(shown, expected);
    common::click(app, "OK");
    common::wait_until(app, "the script to end", |app| {
        !app.state().script_running()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// The records of `table` as another client reads them: id and the text
/// of each `(field, repetition)`.
fn stored(hosted: &hosted::Hosted, table: u64, cells: &[(u64, u32)]) -> Vec<(u64, Vec<String>)> {
    let mut other = hosted.opened();
    let ids = other
        .calc_data(&[CalcNeed::Records { table }])
        .unwrap()
        .tables[&table]
        .to_vec();
    let needs: Vec<CalcNeed> = ids
        .iter()
        .map(|&record| CalcNeed::Record { table, record })
        .collect();
    let data = other.calc_data(&needs).unwrap();
    let locale = om_data::calc::Locale::en_us();
    let cx = om_data::calc::Ctx::new(
        &locale,
        om_data::calc::Date::from_ymd(2026, 10, 29).unwrap(),
    );
    let rows = ids
        .iter()
        .map(|id| {
            let values = data.records[&(table, *id)].as_deref().unwrap();
            let texts = cells
                .iter()
                .map(|(field, repetition)| {
                    values
                        .get(*field, *repetition)
                        .map(|v| v.to_text(&cx).into_string())
                        .unwrap_or_default()
                })
                .collect();
            (*id, texts)
        })
        .collect();
    other.close();
    rows
}

#[test]
fn portal_rows_move_and_write_their_records() {
    let hosted = host_with("rows", |root| {
        // The found-set portal is defined first but stacked after Notes.
        // With no active object, the first move must still enter Notes.
        const FOUND: u64 = 99;
        let bounds = om_layout::Rect {
            top: 165.0,
            left: 10.0,
            bottom: 190.0,
            right: 410.0,
            ..Default::default()
        };
        let object = om_layout::encode::portal_object(FOUND, &bounds, &[], alias(OCCURRENCE), 1);
        let mut store = Vec::new();
        bytes(2, &object, &mut store);
        store.extend(portal_store(PORTAL_FLAGS));
        uint(1, FOUND, &mut store);
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), store),
        );
    });
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Rows",
        "none 0, first 0:1:Body:Notes:first, next 0:2:Body:Notes:second, \
         creation 0:3:Body:Notes:, past 101:3:Body:Notes:, nine 101:3:Body:Notes:, \
         revert 0:0:::first, past again 101:1:Body:Notes:first, \
         one 0:1:Body:Notes:first, missing 116:0:::first, portal 0:0:::first, \
         set 0:changed, commit 0:0:first/changed, rep 1/0, \
         object Note body=first/Notes portal=, last first//second",
    );
    assert_eq!(
        stored(&hosted, NOTES, &[(BODY, 1)]),
        [
            (1, vec!["Hi".to_owned()]),
            (2, vec!["first".to_owned()]),
            (3, vec!["changed".to_owned()])
        ]
    );
}

/// The first move is refused by OnRecordCommit. Keep the record open
/// with both edits, then save them before moving on the second try.
#[test]
fn go_to_list_of_records_waits_for_the_edits_to_commit() {
    let hosted = host_with("list-commit", |root| {
        add_layout_trigger_script(root, TriggerEvent::RecordCommit, 92, "refuse once");
        add_script(
            root,
            &hidden(fixture::script(
                92,
                "Refuse once",
                vec![
                    note("$$calls", "$$calls + 1"),
                    fixture::exit_with("$$calls > 1"),
                ],
            )),
        );
        let mut list = ScriptStep::new(228);
        list.set_calculation(7, Some(&calc("2")));
        let state = r#"Get ( LastError ) & "/" & Get ( RecordID ) & "/" & Get ( FoundCount ) & "/" & $$calls"#;
        add_script(
            root,
            &fixture::script(
                91,
                "List after edit",
                vec![
                    fixture::on(86, true),
                    fixture::go_to_layout(PORTALS),
                    fixture::go_to_record(1),
                    note("$$calls", "0"),
                    set_field(OCCURRENCE, STATUS, 0, r#""xyz""#),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#""pending""#),
                    list.clone(),
                    note("$first", state),
                    note("$value", "Tasks::Status"),
                    list,
                    note("$second", state),
                    show(r#""moves " & $first & "/" & $value & " then " & $second"#),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(
        &mut app,
        "List after edit",
        "moves 20/1/2/1/xyz then 0/2/1/2",
    );
    let statuses = stored(&hosted, TABLE, &[(STATUS, 1)]);
    assert_eq!(
        statuses,
        [(1, vec!["xyz".to_owned()]), (2, vec![String::new()])]
    );
    assert_eq!(left_values(&hosted).1, "pending");
}

#[test]
fn a_found_set_portal_commits_only_when_moving_to_another_record() {
    let hosted = host_with("found-rows", |root| {
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), portal_only_store(OCCURRENCE, NAME)),
        );
        add_layout_trigger_script(root, TriggerEvent::RecordCommit, 92, "refuse once");
        add_script(
            root,
            &hidden(fixture::script(
                92,
                "Refuse once",
                vec![
                    note("$$calls", "$$calls + 1"),
                    fixture::exit_with("$$calls > 1"),
                ],
            )),
        );
        let select = |n| {
            let mut step = go_to_portal_row_number(n);
            step.set_flag(flag::SELECT_ALL, true);
            step
        };
        let state = r#"Get ( LastError ) & "/" & Get ( RecordNumber ) & "/" &
            Get ( ActivePortalRowNumber ) & "/" & Get ( RecordOpenState ) & "/" & $$calls"#;
        add_script(
            root,
            &fixture::script(
                91,
                "Found rows",
                vec![
                    fixture::on(86, true),
                    fixture::go_to_layout(PORTALS),
                    fixture::go_to_record(1),
                    note("$$calls", "0"),
                    set_field(OCCURRENCE, NAME, 1, r#""edit""#),
                    select("1"),
                    note("$same", state),
                    select("99"),
                    note("$past", state),
                    select("2"),
                    note("$veto", state),
                    without_dialog(51),
                    select("2"),
                    note("$second", state),
                    go_to_portal_row(3),
                    note("$previous", state),
                    note("$field", "Get ( ActiveFieldName )"),
                    fixture::go_to_record(2),
                    note(
                        "$last",
                        r#"Get ( ActivePortalRowNumber ) & "/" & Get ( ActiveFieldContents ) & "/" & Tasks::Name"#,
                    ),
                    go_to_portal_row_number("1"),
                    note("$back", state),
                    set_field(OCCURRENCE, NAME, 1, r#""saved""#),
                    select("2"),
                    note("$saved", state),
                    fixture::go_to_record(1),
                    note("$whole", state),
                    show(
                        r#""found " & $same & " " & $past & " " & $veto & " " & $second &
                            " " & $previous & " " & $field & " " & $last & " " & $back &
                            " " & $saved & " " & $whole"#,
                    ),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    let mut expected = stored(&hosted, TABLE, &[(NAME, 1)]);
    expected[0].1[0] = "saved".into();
    expect(
        &mut app,
        "Found rows",
        "found 0/1/1/2/0 101/1/1/2/0 20/1/0/2/1 0/2/2/0/1 0/1/1/0/1 Name 2/Ship/Ship 0/1/1/0/1 0/2/2/0/2 0/1/1/0/2",
    );
    assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), expected);
}

#[test]
fn a_paused_script_edits_the_current_record_in_a_found_set_portal() {
    let hosted = host_with("found-editor", |root| {
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), portal_only_store(OCCURRENCE, NAME)),
        );
        for (id, script, step) in [(91, "Discard entry", 51), (92, "Keep entry", 75)] {
            add_script(
                root,
                &fixture::script(
                    id,
                    script,
                    vec![
                        fixture::on(86, true),
                        fixture::go_to_layout(PORTALS),
                        fixture::go_to_record(1),
                        go_to_portal_row_number("2"),
                        ScriptStep::new(62),
                        note(
                            "$entered",
                            r#"Get ( RecordNumber ) & "/" & Get ( ActivePortalRowNumber ) &
                               "/" & Get ( ActiveFieldName ) & "/" & Get ( ActiveFieldContents ) &
                               "/" & Tasks::Name"#,
                        ),
                        without_dialog(step),
                        show(
                            r#""entered " & $entered & "/" & Get ( LastError ) & "/" & Tasks::Name"#,
                        ),
                    ],
                ),
            );
        }
    });
    let mut app = open(&hosted);
    let mut expected = stored(&hosted, TABLE, &[(NAME, 1)]);
    for (script, saved) in [("Discard entry", "Ship"), ("Keep entry", "edited")] {
        run_to_pause(&mut app, script);
        let name = || {
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Name")
        };
        common::wait_until(&mut app, "row 2's Name editor", |app| {
            app.query_all(name())
                .any(|node| node.is_focused() && node.value().as_deref() == Some("Ship"))
        });
        assert_eq!(app.query_all(name()).count(), 1);
        app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        app.event(egui::Event::Text("edited".into()));
        common::wait_until(&mut app, "the edited name", |app| {
            app.query_all(name())
                .any(|node| node.is_focused() && node.value().as_deref() == Some("edited"))
        });
        common::click(&mut app, "Continue");
        expect_shown(
            &mut app,
            &format!("entered 2/2/Name/edited/edited/0/{saved}"),
        );
        expected[1].1[0] = saved.into();
        assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), expected);
    }
}

#[test]
fn quick_find_needs_every_word_in_a_searched_field() {
    let hosted = host("quick");
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Quick find",
        "quick 0:1:Write tests, none 401:1:Write tests, global 401:1:Write tests, \
         ship 0:1:Ship, empty 400, kept 2:2:Ship",
    );
}

#[test]
fn set_field_creates_a_related_record_through_the_relationship() {
    let hosted = host("create");
    let mut app = open(&hosted);
    expect(&mut app, "Create", "set 0:0, commit 0:new note:Ship");
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec!["new note".to_owned(), "Ship".to_owned()])
    );
}

/// Set Field of a field two relationships away (s49): from a task with
/// notes the record is made from the first related note, its match field
/// set from the note's Body, and committed with the task; without creation
/// through the far relationship 101. From a task without notes, without
/// creation through Tasks to Notes, 415. FileMaker makes the note too when
/// that relationship allows creation; OpenMaker stops the script there
/// instead, before it changes anything (#41).
#[test]
fn set_field_creates_a_record_two_relationships_away() {
    for middle in [true, false] {
        let hosted = two_hops_host(middle);
        let mut app = open(&hosted);
        expect(&mut app, "Two hops", "hops 0 101 0");
        if middle {
            run_script(&mut app, "Missing middle");
            common::wait_until(&mut app, "the script to stop", |app| {
                !app.state().script_running()
                    && app
                        .state()
                        .error()
                        .is_some_and(|e| e.contains("not supported here yet"))
            });
        } else {
            expect(&mut app, "Missing middle", "missing 415");
        }
        let tasks = stored(&hosted, TABLE, &[(NAME, 1), (CODE, 1)]);
        let made: Vec<&Vec<String>> = tasks
            .iter()
            .map(|(_, values)| values)
            .filter(|values| values[1] == "zz")
            .collect();
        assert_eq!(
            made,
            [&vec!["first".to_owned(), "zz".to_owned()]],
            "middle={middle}"
        );
        assert!(
            tasks
                .iter()
                .all(|(_, values)| values[1] != "yy" && values[1] != "xx"),
            "middle={middle}: {tasks:?}"
        );
    }
}

#[test]
fn set_field_copies_a_calculated_middle_key_and_shows_the_pending_row() {
    let create = fixture::script(
        1,
        "Create from calculated key",
        vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
            set_field(NOTE_TASKS, CODE, 0, "\"key\""),
            note("$set", "Get ( LastError )"),
            go_to_portal_row(2),
            show(
                "\"draft \" & $set & \":\" & Get ( LastError ) & \":\" & \
                 Get ( ActivePortalRowNumber ) & \":\" & Get ( ActiveFieldContents )",
            ),
        ],
    );
    let read = fixture::script(
        2,
        "Read calculated relationship",
        vec![
            go_to_portal_row(1),
            show("\"linked \" & Get ( LastError ) & \":\" & Get ( ActiveFieldContents )"),
        ],
    );
    let hosted = host_note_tasks("calculated-middle-key", &[create, read], |root| {
        const JOIN_KEY: u64 = 3;
        let mut names = fixture::calculated_names();
        names.add_field(NOTES, JOIN_KEY, "Join key");
        fixture::add_field(root, NOTES, JOIN_KEY, "Join key", 2, 1, 0, 0x2_0000, 0);
        fixture::add_formula(
            root,
            &names,
            (NOTES, NOTES_OCCURRENCE),
            JOIN_KEY,
            5,
            "\"K-\" & Body",
        );
        fixture::add_field(root, TABLE, NAME, "Name", 1, 1, 0, 0x8000_0000, 0);
        fixture::add_relationship(root, 5, (NOTES_OCCURRENCE, JOIN_KEY), 0, (NOTE_TASKS, NAME));
        allow_creation_through(root, 5);
        add_portal_layout(root);
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), portal_only_store(NOTE_TASKS, CODE)),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Create from calculated key", "draft 0:0:1:key");
    common::wait_for_label(&mut app, "Portal Row 1");
    assert!(app.query(By::new().label("Portal Row 2")).is_none());
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(
        stored(&hosted, TABLE, &[(NAME, 1), (CODE, 1)]).last(),
        Some(&(3, vec!["K-first".to_owned(), "key".to_owned()]))
    );
    expect(&mut app, "Read calculated relationship", "linked 0:key");
}

#[test]
fn a_multi_hop_draft_cannot_commit_with_its_parent_deleted() {
    for delete_first in [true, false] {
        let mut steps = vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
        ];
        let create = [
            set_field(FOLLOW_UP_NOTES, BODY, 0, "\"orphan\""),
            note("$created", "Get ( LastError )"),
        ];
        let delete = [
            go_to_portal_row(1),
            without_dialog(104),
            note("$deleted", "Get ( LastError )"),
        ];
        if delete_first {
            steps.extend(delete);
            steps.extend(create);
        } else {
            steps.extend(create);
            steps.extend(delete);
        }
        steps.extend([
            without_dialog(75),
            show("\"parent \" & $deleted & \":\" & $created & \":\" & Get ( LastError )"),
        ]);
        let tag = if delete_first {
            "delete-first"
        } else {
            "create-first"
        };
        let hosted = host_note_tasks(
            tag,
            &[fixture::script(1, "Remove parent", steps)],
            add_follow_up_notes,
        );
        let mut app = open(&hosted);
        let expected = if delete_first {
            "parent 0:415:0"
        } else {
            "parent 0:0:415"
        };
        expect(&mut app, "Remove parent", expected);
        assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]).len(), 3, "{tag}");
        assert_eq!(
            stored(&hosted, TABLE, &[(NAME, 1)])
                .iter()
                .any(|(id, _)| *id == 2),
            !delete_first,
            "{tag}"
        );
        if !delete_first {
            common::wait_until(&mut app, "the refused ordinary drafts", common::unsaved);
        }
    }
}

fn add_follow_up_notes(root: &mut OwnedNode) {
    // The first note leads to Task 2 (Ship) in the portal, and
    // Ship's Code links to the otherwise empty Follow up notes.
    root.put(
        &[
            &uint_segment(NOTES),
            &[5],
            &serial::encode(2),
            &uint_segment(BODY),
        ],
        text_node(&[], "Ship"),
    );
    root.put(
        &[
            &uint_segment(TABLE),
            &[5],
            &serial::encode(2),
            &uint_segment(CODE),
        ],
        text_node(&[], "key"),
    );
    fixture::add_occurrence(root, FOLLOW_UP_NOTES, "Follow up notes", NOTES);
    fixture::add_relationship(root, 7, (NOTE_TASKS, CODE), 0, (FOLLOW_UP_NOTES, TASK));
    allow_creation_through(root, 7);
    add_portal_layout(root);
    root.put(
        &[&[4], &[5], &uint_segment(PORTALS), &[7]],
        OwnedNode::leaf(Vec::new(), portal_only_store(NOTE_TASKS, NAME)),
    );
}

/// A file whose Portals layout shows, outside portals and without the
/// portal, Tasks::Name and in Tasks::Code's place field `shown` of
/// occurrence `occurrence`. Tasks has task 3 ("Task 3") too, and the Codes
/// `codes`; task 1's notes are `notes` (by Body, which relates the Note
/// tasks of that Name, [`add_note_tasks`]). `change` is applied last.
fn host_related_field(
    tag: &str,
    notes: &[(u64, &str)],
    codes: &[(u64, &str)],
    (occurrence, shown): (u64, u64),
    change: impl FnOnce(&mut OwnedNode),
) -> hosted::Hosted {
    let mut root = fixture::tree(&[], true);
    fixture::add_calculated(&mut root);
    fixture::add_tasks(&mut root, 3..=3);
    append_notes(&mut root, notes);
    add_note_tasks(&mut root);
    add_portal_layout(&mut root);
    for &(task, code) in codes {
        root.put(
            &[
                &uint_segment(TABLE),
                &[5],
                &serial::encode(task),
                &uint_segment(CODE),
            ],
            text_node(&[], code),
        );
    }
    let mut store = Vec::new();
    uint(1, TASK_NAME, &mut store);
    uint(1, TASK_CODE, &mut store);
    for (object, occurrence, field, top) in [
        (TASK_NAME, OCCURRENCE, NAME, 20.0),
        (TASK_CODE, occurrence, shown, 60.0),
    ] {
        let bounds = rect(top, 10.0, top + 20.0, 210.0);
        bytes(
            2,
            &field_object(object, occurrence, field, bounds),
            &mut store,
        );
    }
    root.put(
        &[&[4], &[5], &uint_segment(PORTALS), &[7]],
        OwnedNode::leaf(Vec::new(), store),
    );
    change(&mut root);
    let file = fixture::TempFile::from_tree(&format!("gui-portals-{tag}"), &root);
    hosted::host_file_with(
        &format!("portals-{tag}"),
        Path::new(&file.0),
        fixture::FILE,
        (ACCOUNT, PASSWORD),
        |server| server,
    )
}

/// Relationship `id` sorts its right occurrence's records by `field`
/// (its left-to-right order and option `0x40`, file-metadata.md 4.1).
fn sort_relationship(root: &mut OwnedNode, id: u8, field: SpecField, descending: bool) {
    let path: [&[u8]; 5] = [&[3], &[0xfb], &[5], &[id], &[2]];
    let definition = root.at(&path).and_then(|n| n.value.clone()).unwrap();
    let unsorted = SortSpec {
        keep_sorted: false,
        blanks_last: false,
        fields: Vec::new(),
    }
    .encode();
    // Both orders are unsorted ([`fixture::add_relationship`]).
    let (rest, options) = definition.split_at(definition.len() - 4);
    let keys = &rest[..rest.len() - 2 * unsorted.len()];
    let options = u32::from_be_bytes(options.try_into().unwrap()) | 0x40;
    let sorted = SortSpec {
        keep_sorted: true,
        blanks_last: false,
        fields: vec![SortEntry {
            field,
            summary: None,
            value_list: None,
            descending,
            locale: 0,
        }],
    };
    let mut changed = keys.to_vec();
    changed.extend(sorted.encode());
    changed.extend(unsorted);
    changed.extend(options.to_be_bytes());
    root.put(&path, OwnedNode::leaf(Vec::new(), changed));
}

/// A field two relationships away placed outside portals
/// ([#2140](https://github.com/OpenMaker-Dev/openmaker/issues/2140)): Tasks
/// to Notes by relationship 1, then to Note tasks by relationship 5. Task 1
/// ("Write tests") has one note, "Ship", which relates task 2 ("Ship"). The
/// field shows task 2's Code, and Browse edits that record: the save writes
/// it and nothing else, and Revert Record leaves it as saved. Task 2 has no
/// note, so the middle hop relates nothing there and no editor is offered,
/// although relationship 5 allows creation.
#[test]
fn a_field_two_relationships_away_edits_the_record_it_shows() {
    const FAR_CODE: &str = "Note tasks::Code";
    let hosted = host_related_field(
        "two-hop-field",
        &[(2, "Ship")],
        &[(2, "old")],
        (NOTE_TASKS, CODE),
        |_| {},
    );
    let codes = |hosted: &hosted::Hosted| stored(hosted, TABLE, &[(CODE, 1)]);
    let saved = |code: &str| {
        vec![
            (1, vec![String::new()]),
            (2, vec![code.to_owned()]),
            (3, vec![String::new()]),
        ]
    };
    let shows = |app: &common::App, code: &str| {
        common::find_text_field(app, FAR_CODE).and_then(|f| f.value()) == Some(code.to_owned())
    };
    let mut app = open(&hosted);
    common::select_layout(&mut app, "Portals");
    common::wait_until(&mut app, "task 2's Code", |app| {
        app.state().is_settled() && shows(app, "old")
    });
    common::replace(&mut app, FAR_CODE, "new");
    common::save_edited_record(&mut app);
    assert_eq!(codes(&hosted), saved("new"));
    common::replace(&mut app, FAR_CODE, "temp");
    common::wait_until(&mut app, "the edit registered", common::unsaved);
    common::revert_record(&mut app);
    wait_saved(&mut app);
    common::wait_until(&mut app, "the saved Code", |app| shows(app, "new"));
    assert_eq!(codes(&hosted), saved("new"));
    common::click(&mut app, "Next");
    common::wait_until(&mut app, "task 2", |app| {
        app.state().is_settled()
            && common::find_text_field(app, "Name").and_then(|f| f.value())
                == Some("Ship".to_owned())
    });
    assert!(common::find_text_field(&app, FAR_CODE).is_none());
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// A related field outside portals keeps its editor on the record it
/// showed when entered until the user leaves it, while the edit changes
/// what the field would show: the draft makes the window read the related
/// set again over it (a sorted last relationship), its key edit relates no
/// record any more, or it moves another record first. The user types in
/// two parts, the reads between them; the editor keeps the focus and the
/// whole text, and the save writes it to that record.
#[test]
fn a_related_editor_keeps_its_record_while_the_edit_moves_it() {
    /// A file ([`host_related_field`]), the field and the relationship
    /// sort, the two parts typed, and the table's stored values after.
    struct Case {
        tag: &'static str,
        notes: &'static [(u64, &'static str)],
        codes: &'static [(u64, &'static str)],
        field: (u64, u64),
        label: &'static str,
        sort: Option<(u8, SpecField, bool)>,
        typed: (&'static str, &'static str),
        saved: (u64, &'static [(u64, &'static str)]),
    }
    let by = |occurrence, field, descending| {
        let field = SpecField {
            occurrence: Some(occurrence),
            field,
            repetition: 1,
        };
        (field, descending)
    };
    let sorted = |relationship, (field, descending)| Some((relationship, field, descending));
    let cases = [
        // Two relationships; the last sorts by Name: task 2 ("Ship")
        // first, its Code edited.
        Case {
            tag: "far-sorted",
            notes: &[(2, "Task 3"), (3, "Ship")],
            codes: &[(2, "old")],
            field: (NOTE_TASKS, CODE),
            label: "Note tasks::Code",
            sort: sorted(5, by(NOTE_TASKS, NAME, false)),
            typed: ("a", "bc"),
            saved: (TABLE, &[(1, ""), (2, "abc"), (3, "")]),
        },
        // The edit is of the last relationship's match field: once
        // changed, no record relates.
        Case {
            tag: "far-key",
            notes: &[(2, "Ship")],
            codes: &[(2, "old")],
            field: (NOTE_TASKS, NAME),
            label: "Note tasks::Name",
            sort: None,
            typed: ("X", "yz"),
            saved: (TABLE, &[(1, "Write tests"), (2, "Xyz"), (3, "Task 3")]),
        },
        // Sorted by Code descending, "old" before "alt": the edit puts
        // task 3 first.
        Case {
            tag: "far-reordered",
            notes: &[(2, "Ship"), (3, "Task 3")],
            codes: &[(2, "old"), (3, "alt")],
            field: (NOTE_TASKS, CODE),
            label: "Note tasks::Code",
            sort: sorted(5, by(NOTE_TASKS, CODE, true)),
            typed: ("a", "bc"),
            saved: (TABLE, &[(1, ""), (2, "abc"), (3, "alt")]),
        },
        // One relationship, sorted by Body descending: note 3
        // ("second") first, until the edit.
        Case {
            tag: "near-reordered",
            notes: &[(2, "first"), (3, "second")],
            codes: &[],
            field: (NOTES_OCCURRENCE, BODY),
            label: "Notes::Body",
            sort: sorted(1, by(NOTES_OCCURRENCE, BODY, true)),
            typed: ("a", "bc"),
            saved: (NOTES, &[(1, "Hi"), (2, "first"), (3, "abc")]),
        },
        // One relationship, its match field Notes::Task edited.
        Case {
            tag: "near-key",
            notes: &[(2, "first"), (3, "second")],
            codes: &[],
            field: (NOTES_OCCURRENCE, TASK),
            label: "Notes::Task",
            sort: None,
            typed: ("X", "yz"),
            saved: (NOTES, &[(1, ""), (2, "Xyz"), (3, "Write tests")]),
        },
    ];
    for case in cases {
        let Case { tag, label, .. } = case;
        let (first, rest) = case.typed;
        let hosted = host_related_field(tag, case.notes, case.codes, case.field, |root| {
            if let Some((relationship, by, descending)) = case.sort {
                sort_relationship(root, relationship, by, descending);
            }
        });
        let mut app = open(&hosted);
        common::select_layout(&mut app, "Portals");
        common::wait_until(&mut app, "the related field", |app| {
            app.state().is_settled() && common::find_text_field(app, label).is_some()
        });
        common::replace(&mut app, label, first);
        // The reads the draft makes the window do.
        app.run_steps(3);
        common::wait_until(&mut app, "the reads over the edit", |app| {
            app.state().is_settled()
        });
        let focused = |app: &common::App| {
            common::find_text_field(app, label).map(|f| (f.is_focused(), f.value()))
        };
        assert_eq!(
            focused(&app),
            Some((true, Some(first.to_owned()))),
            "{tag}: the editor after {first:?}"
        );
        app.event(egui::Event::Text(rest.into()));
        app.run_steps(2);
        assert_eq!(
            focused(&app),
            Some((true, Some(format!("{first}{rest}")))),
            "{tag}: the editor after {rest:?}"
        );
        common::save_edited_record(&mut app);
        let (table, saved) = case.saved;
        let saved: Vec<(u64, Vec<String>)> = saved
            .iter()
            .map(|&(id, text)| (id, vec![text.to_owned()]))
            .collect();
        assert_eq!(stored(&hosted, table, &[(case.field.1, 1)]), saved, "{tag}");
        assert!(
            app.state().error().is_none(),
            "{tag}: {:?}",
            app.state().error()
        );
    }
}

#[test]
fn rolling_back_a_multi_hop_creation_clears_its_related_drafts() {
    for (tag, stage_child, revert, expected) in [
        ("staged", true, false, "transaction 0:0:0:415"),
        ("pending", false, false, "transaction 0:-:0:415"),
        ("reverted", true, true, "transaction 0:0:0:0"),
    ] {
        let mut steps = vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
            ScriptStep::new(205),
            set_field(FOLLOW_UP_NOTES, BODY, 0, "\"orphan\""),
            note("$created", "Get ( LastError )"),
        ];
        if stage_child {
            steps.extend([without_dialog(75), note("$staged", "Get ( LastError )")]);
        } else {
            steps.push(note("$staged", "\"-\""));
        }
        steps.extend([
            go_to_portal_row(1),
            without_dialog(104),
            note("$deleted", "Get ( LastError )"),
        ]);
        if revert {
            steps.push(ScriptStep::new(207));
        }
        let commit_at = u16::try_from(steps.len()).unwrap();
        steps[3].value = commit_at;
        let mut commit = ScriptStep::new(206);
        commit.value = commit_at;
        steps.extend([
            commit,
            show(
                "\"transaction \" & $created & \":\" & $staged & \":\" & $deleted & \":\" & \
                 Get ( LastError )",
            ),
        ]);

        let mut open_transaction = ScriptStep::new(205);
        open_transaction.value = 4;
        let mut commit = ScriptStep::new(206);
        commit.value = 4;
        let retry = fixture::script(
            2,
            "Retry with parent",
            vec![
                fixture::on(86, true),
                open_transaction,
                set_field(FOLLOW_UP_NOTES, BODY, 0, "\"linked\""),
                note("$set", "Get ( LastError )"),
                commit,
                show("\"retry \" & $set & \":\" & Get ( LastError )"),
            ],
        );
        let hosted = host_note_tasks(
            tag,
            &[fixture::script(1, "Remove parent", steps), retry],
            add_follow_up_notes,
        );
        let tasks = stored(&hosted, TABLE, &[(NAME, 1)]);
        let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
        let mut app = open(&hosted);
        expect(&mut app, "Remove parent", expected);
        wait_saved(&mut app);
        common::wait_for_label(&mut app, "Portal Row 1");
        assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), tasks, "{tag}");
        assert_eq!(
            stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]),
            notes,
            "{tag}"
        );
        expect(&mut app, "Retry with parent", "retry 0:0");
        let saved = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
        assert_eq!(saved.len(), notes.len() + 1, "{tag}");
        assert_eq!(saved.last().unwrap().1, ["linked", "key"], "{tag}");
    }
}

#[test]
fn reverting_a_transaction_discards_a_child_draft_in_another_window() {
    let extra_field = extra_raw();
    for (tag, revert_record) in [("retain-ordinary", false), ("revert-ordinary", true)] {
        // The optional Revert Record moves the matching Commit Transaction.
        let commit_index = 12 + u16::from(revert_record);
        let mut open_transaction = ScriptStep::new(205);
        open_transaction.value = commit_index;
        let mut commit = ScriptStep::new(206);
        commit.value = commit_index;
        let mut steps = vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
            new_window("W2"),
            set_field(NOTES_OCCURRENCE, extra_field, 1, "\"ordinary\""),
            note(
                "$ordinary",
                "Get ( LastError ) & \":\" & Get ( WindowName )",
            ),
            select_window("Tasks"),
            open_transaction,
            select_window("W2"),
            set_field(FOLLOW_UP_NOTES, BODY, 0, "\"orphan\""),
            note("$created", "Get ( LastError )"),
        ];
        if revert_record {
            steps.push(without_dialog(51));
        }
        steps.extend([
            note("$beforeRevert", "Get ( LastError )"),
            ScriptStep::new(207),
            commit,
            show(
                "\"revert \" & $ordinary & \":\" & $created & \":\" & $beforeRevert & \
                 \":\" & Get ( LastError )",
            ),
        ]);
        let revert = fixture::script(1, "Revert from second window", steps);
        let save = fixture::script(
            2,
            "Save second window",
            vec![
                fixture::on(86, true),
                select_window("W2"),
                without_dialog(75),
                show("\"save \" & Get ( LastError ) & \":\" & Get ( WindowName )"),
            ],
        );
        let hosted = host_note_tasks(tag, &[revert, save], |root| {
            add_follow_up_notes(root);
            add_extra(root);
        });
        let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
        let extra_cells = [(extra_field, 1), (extra_field, 2)];
        let mut extra = stored(&hosted, NOTES, &extra_cells);
        let mut app = open(&hosted);
        expect(&mut app, "Revert from second window", "revert 0:W2:0:0:0");
        assert_eq!(
            stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]),
            notes,
            "{tag}"
        );
        assert_eq!(stored(&hosted, NOTES, &extra_cells), extra, "{tag}");

        expect(&mut app, "Save second window", "save 0:W2");
        assert_eq!(
            stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]),
            notes,
            "{tag}"
        );
        if !revert_record {
            // Task 1's first related note is record 2.
            let (_, fields) = extra.iter_mut().find(|(id, _)| *id == 2).unwrap();
            fields[0] = "ordinary".to_owned();
        }
        assert_eq!(stored(&hosted, NOTES, &extra_cells), extra, "{tag}");
    }
}

#[test]
fn set_field_refuses_an_uncommitted_middle_record_even_with_a_key() {
    let script = fixture::script(
        1,
        "Use draft as parent",
        vec![
            fixture::on(86, true),
            fixture::go_to_record(2),
            set_field(NOTES_OCCURRENCE, BODY, 0, "\"draft key\""),
            show("\"middle \" & Get ( LastError )"),
            set_field(NOTE_TASKS, CODE, 0, "\"bad\""),
            without_dialog(75),
        ],
    );
    let hosted = host_note_tasks("draft-middle", &[script], allow_creation);
    let mut app = open(&hosted);
    run_script(&mut app, "Use draft as parent");
    common::wait_for_label(&mut app, "middle 0");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the unsupported related write", |app| {
        !app.state().script_running()
            && app
                .state()
                .error()
                .is_some_and(|e| e.contains("not supported here yet"))
    });
    assert_eq!(stored(&hosted, TABLE, &[]).len(), 2);
    assert_eq!(stored(&hosted, NOTES, &[]).len(), 3);
}

#[test]
fn delete_portal_row_deletes_the_active_rows_record() {
    let hosted = host("delete");
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Delete",
        "nothing 3:2, object 0:1:Body:Notes:first, deleted 0:0:second, commit 0:1, open 0/2/0",
    );
    let ids: Vec<u64> = stored(&hosted, NOTES, &[])
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, [1, 3]);
}

/// Discarding the only draft still leaves a record event to fire, even
/// if the script pauses before it closes the parent.
#[test]
fn deleting_a_portal_draft_keeps_the_parent_open() {
    for (tag, event, step) in [
        ("discard-commit", TriggerEvent::RecordCommit, 75),
        ("discard-revert", TriggerEvent::RecordRevert, 51),
    ] {
        let hosted = host_with(tag, |root| {
            add_layout_trigger_script(root, event, 92, "Observe parent");
            add_script(
                root,
                &hidden(fixture::script(
                    92,
                    "Observe parent",
                    vec![
                        note("$$seen", "$$seen & Get ( RecordOpenState )"),
                        fixture::exit_with("1"),
                    ],
                )),
            );
            let mut blank = go_to_portal_row_number("3");
            blank.set_flag(flag::SELECT_ALL, true);
            add_script(
                root,
                &fixture::script(
                    91,
                    "Discard note",
                    vec![
                        fixture::on(86, true),
                        go_to_object(r#""Notes portal""#),
                        blank,
                        set_field(NOTES_OCCURRENCE, BODY, 0, r#""discard""#),
                        note("$assigned", "Get ( RecordOpenState )"),
                        without_dialog(104),
                        note("$deleted", "Get ( RecordOpenState )"),
                        ScriptStep::new(62),
                        without_dialog(step),
                        show(
                            r#""discard " & $assigned & "/" & $deleted & "/" & $$seen & "/" & Get ( RecordOpenState )"#,
                        ),
                    ],
                ),
            );
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        let before = stored(&hosted, NOTES, &[(BODY, 1)]);
        run_to_pause(&mut app, "Discard note");
        common::click(&mut app, "Continue");
        expect_shown(&mut app, "discard 0/2/2/0");
        assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), before);
    }
}

/// Repeating the row number keeps the field. Selecting the whole row
/// leaves it, and the exit can remove the destination (13.24).
#[test]
fn a_failed_portal_move_keeps_a_missing_target_after_an_exit() {
    for (tag, row, discard) in [
        ("exit-reverts-selected-draft", "3", 51),
        ("exit-deletes-saved-note", "2", 104),
    ] {
        let hosted = host_with(tag, |root| {
            add_object_exit_trigger(root, PORTAL_BODY, 92);
            add_script(
                root,
                &hidden(fixture::script(
                    92,
                    "Discard note",
                    vec![without_dialog(discard), fixture::exit_with("1")],
                )),
            );
            let mut steps = vec![
                fixture::on(86, true),
                go_to_object(r#""Notes portal""#),
                go_to_portal_row_number(row),
            ];
            if row == "3" {
                steps.push(set_field(NOTES_OCCURRENCE, BODY, 0, r#""draft""#));
            }
            let mut enter = go_to_portal_row_number(row);
            enter.set_flag(flag::SELECT_ALL, true);
            steps.extend([
                go_to_portal_row_number(row),
                note(
                    "$stay",
                    r#"Get ( LastError ) & "/" & Get ( ActiveFieldName ) & "/" & Notes::Body"#,
                ),
                enter,
                note(
                    "$move",
                    r#"Get ( LastError ) & "/" & Get ( ActivePortalRowNumber )"#,
                ),
                set_field(NOTES_OCCURRENCE, BODY, 0, r#""wrong""#),
                note("$write", "Get ( LastError )"),
                without_dialog(75),
                show(
                    r#""discard " & $stay & " " & $move & "/" & $write & "/" & Get ( LastError )"#,
                ),
            ]);
            add_script(root, &fixture::script(91, "Revisit note", steps));
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        let mut expected = stored(&hosted, NOTES, &[(BODY, 1)]);
        if discard == 104 {
            expected.retain(|(id, _)| *id != 3);
        }
        let body = if row == "3" { "draft" } else { "second" };
        expect(
            &mut app,
            "Revisit note",
            &format!("discard 0/Body/{body} 101/{row}/101/0"),
        );
        assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), expected, "{tag}");
    }
}

/// Returning to this row follows the draft an exit trigger starts, even
/// through Commit Records. Revert must not redirect a write to note one.
#[test]
fn a_return_follows_the_draft_started_by_its_exit_trigger() {
    for (tag, enter, settle, reverted) in [
        (
            "exit-starts-draft",
            go_to_object(r#""Notes portal""#),
            None,
            false,
        ),
        (
            "exit-saves-draft",
            go_to_field(NOTES_OCCURRENCE, extra_raw()),
            Some(without_dialog(75)),
            false,
        ),
        (
            "exit-reverts-draft",
            go_to_object(r#""Note extra""#),
            Some(without_dialog(51)),
            true,
        ),
    ] {
        let hosted = host_with(tag, |root| {
            add_object_exit_trigger(root, PORTAL_BODY, 92);
            let mut exit = vec![set_field(NOTES_OCCURRENCE, BODY, 0, r#""from exit""#)];
            exit.extend(settle);
            exit.push(fixture::exit_with("1"));
            add_script(root, &hidden(fixture::script(92, "Begin note", exit)));
            add_script(
                root,
                &fixture::script(
                    91,
                    "Return to notes",
                    vec![
                        fixture::on(86, true),
                        go_to_object(r#""Notes portal""#),
                        go_to_portal_row_number("3"),
                        enter,
                        note(
                            "$row",
                            r#"Get ( LastError ) & "/" & Get ( ActivePortalRowNumber ) & "/" & Notes::Body"#,
                        ),
                        set_field(NOTES_OCCURRENCE, BODY, 0, r#""updated""#),
                        note("$write", "Get ( LastError )"),
                        without_dialog(75),
                        show(r#""kept " & $row & "/" & $write & "/" & Get ( LastError )"#),
                    ],
                ),
            );
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        let mut before = stored(&hosted, NOTES, &[(BODY, 1)]);
        if reverted {
            // The row still names the reverted draft: neither the read
            // nor the write passes for the blank row's.
            expect(&mut app, "Return to notes", "kept 101/3/?/101/0");
        } else {
            expect(&mut app, "Return to notes", "kept 0/3/from exit/0/0");
            before.push((4, vec!["updated".into()]));
        }
        assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), before);
    }
}

/// A peer fills the position of a blank row or a draft. A direct
/// assignment must not edit the peer's note. Naming the portal or a field
/// should find the original row before the script deletes it.
#[test]
fn a_portal_keeps_its_unsaved_target_after_a_peer_insert() {
    for (tag, draft, enter) in [
        ("blank-shifts", false, go_to_object(r#""Notes portal""#)),
        ("draft-shifts", true, go_to_object(r#""Notes portal""#)),
        (
            "draft-field-shifts",
            true,
            go_to_field(NOTES_OCCURRENCE, extra_raw()),
        ),
    ] {
        let hosted = host_with(tag, |root| {
            let mut select = go_to_portal_row_number("3");
            select.set_flag(flag::SELECT_ALL, true);
            let mut steps = vec![
                fixture::on(86, true),
                go_to_object(r#""Notes portal""#),
                select,
            ];
            if draft {
                steps.push(set_field(NOTES_OCCURRENCE, BODY, 0, r#""mine""#));
            }
            let mut refresh = ScriptStep::new(80);
            refresh.set_flag(flag::OPTION, true);
            steps.extend([
                ScriptStep::new(62),
                refresh,
                set_field(NOTES_OCCURRENCE, BODY, 0, r#""wrong""#),
                note("$write", "Get ( LastError )"),
                enter,
                note("$row", "Get ( ActivePortalRowNumber ) & Notes::Body"),
                without_dialog(104),
                note("$delete", "Get ( LastError )"),
                without_dialog(75),
                show(
                    r#""shifted " & $write & "/" & $row & "/" & $delete & "/" & Get ( LastError )"#,
                ),
            ]);
            add_script(root, &fixture::script(90, "Pause on new row", steps));
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        common::wait_for_label(&mut app, "Portal Row 3");
        run_to_pause(&mut app, "Pause on new row");
        let mut other = hosted.opened();
        other
            .create_record(
                fixture::NOTES_LAYOUT as u32,
                [
                    ("Body".into(), Some("peer".into())),
                    ("Task".into(), Some("Write tests".into())),
                ]
                .into(),
            )
            .unwrap();
        other.close();
        let before = stored(&hosted, NOTES, &[(BODY, 1)]);
        assert_eq!(before.last().unwrap().1, ["peer"]);
        common::click(&mut app, "Continue");
        let row = if draft { "4mine" } else { "4" };
        expect_shown(&mut app, &format!("shifted 101/{row}/0/0"));
        assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), before, "{tag}");
    }
}

/// Count the records held by the window, including a draft and a
/// pending deletion. Assigning again to one record adds nothing.
#[test]
fn record_open_count_includes_each_changed_portal_row_once() {
    const SAMPLE: &str = r#"$log & Get ( RecordOpenState ) & "/" & Get ( RecordOpenCount ) & " ""#;
    let hosted = host_with("portal-open-count", |root| {
        let select = |row| {
            let mut step = go_to_portal_row_number(row);
            step.set_flag(flag::SELECT_ALL, true);
            step
        };
        add_script(
            root,
            &fixture::script(
                91,
                "Count notes",
                vec![
                    fixture::on(86, true),
                    go_to_object(r#""Notes portal""#),
                    select("2"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#""saved""#),
                    note("$log", SAMPLE),
                    select("3"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#""draft""#),
                    note("$log", SAMPLE),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#""again""#),
                    note("$log", SAMPLE),
                    without_dialog(104),
                    note("$log", SAMPLE),
                    without_dialog(51),
                    note("$log", SAMPLE),
                    go_to_object(r#""Notes portal""#),
                    select("2"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#""saved""#),
                    select("1"),
                    without_dialog(104),
                    note("$log", SAMPLE),
                    without_dialog(51),
                    show(r#""open " & $log & Get ( RecordOpenCount )"#),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    expect(&mut app, "Count notes", "open 0/1 0/2 0/2 2/2 0/0 2/3 0");
}

/// The first pause lets the editor take the keyboard before the script
/// selects a whole row. Continue must not send Delete back to that editor.
#[test]
fn a_pause_keeps_the_selected_row_after_leaving_a_portal_field() {
    let hosted = host_with("pause-after-field", |root| {
        let mut timed = ScriptStep::new(62);
        timed.set_calculation(0, Some(&calc("1")));
        let mut blank = go_to_portal_row_number("3");
        blank.set_flag(flag::SELECT_ALL, true);
        add_script(
            root,
            &fixture::script(
                90,
                "Select blank row",
                vec![
                    fixture::on(86, true),
                    go_to_field(NOTES_OCCURRENCE, BODY),
                    timed,
                    blank,
                    ScriptStep::new(62),
                    note("$row", "Get ( ActivePortalRowNumber )"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#""temporary""#),
                    without_dialog(104),
                    note("$deleted", "Get ( LastError )"),
                    without_dialog(75),
                    show(r#""selected " & $row & "/" & $deleted & "/" & Get ( LastError )"#),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let before = stored(&hosted, NOTES, &[(BODY, 1)]);
    run_to_pause(&mut app, "Select blank row");
    common::wait_until(&mut app, "the first note to take focus", |app| {
        app.query_all(
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Notes::Body"),
        )
        .next()
        .is_some_and(|n| n.is_focused())
    });
    common::wait_for_label(&mut app, "Script paused");
    common::click(&mut app, "Continue");
    expect_shown(&mut app, "selected 3/0/0");
    assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), before);
}

/// A script that selects a portal row from the record's own field leaves
/// that field ([#1527](https://github.com/OpenMaker-Dev/openmaker/issues/1527)):
/// its editor gives up the keyboard once the window draws, and Continue
/// reads the row with no active field.
#[test]
fn selecting_a_portal_row_leaves_the_records_own_field() {
    let hosted = host_with("select-from-name", |root| {
        let mut select = go_to_portal_row_number("1");
        select.set_flag(flag::SELECT_ALL, true);
        add_script(
            root,
            &fixture::script(
                90,
                "Select from name",
                vec![
                    fixture::on(86, true),
                    fixture::go_to_layout(PORTALS),
                    fixture::go_to_record(1),
                    go_to_field(OCCURRENCE, NAME),
                    ScriptStep::new(62),
                    select,
                    ScriptStep::new(62),
                    show(&format!("\"selected \" & {OBJECT_STATE}")),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    let name = By::new()
        .role(egui::accesskit::Role::TextInput)
        .label("Name");
    let focused = |app: &common::App| app.query_all(name.clone()).any(|n| n.is_focused());
    let resume = |app: &mut common::App| {
        app.query_all(
            By::new()
                .role(egui::accesskit::Role::Button)
                .label("Continue"),
        )
        .next()
        .unwrap()
        .click_accesskit();
    };
    run_to_pause(&mut app, "Select from name");
    common::wait_until(&mut app, "Name to take focus", focused);
    resume(&mut app);
    common::wait_until(&mut app, "the first pause to end", |app| {
        !app.state().script_paused()
    });
    common::wait_for_label(&mut app, "Script paused");
    common::wait_until(&mut app, "Name to give up focus", |app| !focused(app));
    resume(&mut app);
    expect_shown(&mut app, "selected :1:");
}

/// A script goes to the record's own Name field while Name's hide
/// condition holds, then pauses
/// ([#1527](https://github.com/OpenMaker-Dev/openmaker/issues/1527)). The
/// redraw cannot enter Name, so the request goes. Continue reads the first
/// portal row's Body the user put the keyboard in meanwhile, and an Insert
/// Text with no target replaces that row's text, not Name's. With no such
/// click Continue reads no field, and the insert has no field (102). So
/// on a form with no objects at all, loaded before the script starts.
#[test]
fn a_hidden_field_a_script_asked_for_leaves_the_focus_to_the_user() {
    for (blank, click, expected, body) in [
        (false, true, "asked Body:1:0:0", "zzz"),
        (false, false, "asked :0:102:0", "first"),
        (true, false, "asked :0:102:0", "first"),
    ] {
        let hosted = host_with("hidden-name-request", |root| {
            let (layout, name) = (uint_segment(PORTALS), serial::encode(TASK_NAME));
            if blank {
                // An empty object store.
                root.put(
                    &[&[4], &[5], &layout, &[7]],
                    OwnedNode::leaf(Vec::new(), Vec::new()),
                );
            } else {
                // Name's hide condition (attribute key 141): 1.
                root.put(
                    &[&[4], &[5], &layout, &[5], &name, &[141], &[6]],
                    OwnedNode::leaf(Vec::new(), calc("1").polish.unwrap()),
                );
            }
            let mut insert = ScriptStep::new(61);
            insert.set_text(0, Some("zzz"));
            insert.set_flag(flag::SELECT_ALL, true);
            let mut steps = vec![fixture::on(86, true)];
            if !blank {
                steps.extend([fixture::go_to_layout(PORTALS), fixture::go_to_record(1)]);
            }
            steps.extend([
                go_to_field(OCCURRENCE, NAME),
                ScriptStep::new(62),
                note(
                    "$field",
                    "Get ( ActiveFieldName ) & \":\" & Get ( ActivePortalRowNumber )",
                ),
                insert,
                note("$inserted", "Get ( LastError )"),
                without_dialog(75),
                show(r#""asked " & $field & ":" & $inserted & ":" & Get ( LastError )"#),
            ]);
            add_script(root, &fixture::script(90, "Ask for hidden Name", steps));
        });
        let mut app = open(&hosted);
        let names = stored(&hosted, TABLE, &[(NAME, 1)]);
        if blank {
            common::select_layout(&mut app, "Portals");
            common::wait_until(&mut app, "the blank form", |app| {
                app.state().is_settled() && common::find_text_field(app, "Name").is_none()
            });
        }
        run_to_pause(&mut app, "Ask for hidden Name");
        if !blank {
            common::wait_until(&mut app, "the first portal row", |app| {
                app.query_all(body_editor()).next().and_then(|n| n.value()) == Some("first".into())
            });
        }
        assert!(
            common::find_text_field(&app, "Name").is_none(),
            "Name shows"
        );
        if click {
            app.query_all(body_editor()).next().unwrap().focus();
            common::wait_until(&mut app, "focus in the first portal editor", |app| {
                app.query_all(body_editor())
                    .next()
                    .is_some_and(|editor| editor.is_focused())
            });
        }
        app.run_steps(2);
        common::click(&mut app, "Continue");
        expect_shown(&mut app, expected);
        assert_eq!(
            stored(&hosted, TABLE, &[(NAME, 1)]),
            names,
            "click {click}, blank {blank}"
        );
        let first = stored(&hosted, NOTES, &[(BODY, 1)])
            .into_iter()
            .find(|(id, _)| *id == 2)
            .unwrap()
            .1;
        assert_eq!(first, [body], "click {click}, blank {blank}");
    }
}

/// OnLayoutEnter goes to Code and types into it with Insert Text, and the
/// queued OnRecordLoad starts before Code's editor draws: it selects
/// portal row 1 and commits
/// ([#1527](https://github.com/OpenMaker-Dev/openmaker/issues/1527)).
/// Leaving Code runs its OnObjectValidate, OnObjectSave and OnObjectExit
/// once each, and the commit stores the typing. A validation that refuses
/// keeps the focus in Code and stores nothing. So when OnLayoutEnter made
/// the record first (New Record) and OnRecordLoad only commits: the next
/// script may start before the new record's page arrives.
#[test]
fn a_queued_script_leaving_a_field_typed_into_validates_and_saves_it() {
    for (tag, new, valid, expected, code) in [
        ("typed-code-saved", false, "True", "report vsx/0:0", "abc"),
        ("typed-code-refused", false, "False", "report vv/20:20", ""),
        ("typed-new-saved", true, "True", "report vsx/0:0", "abc"),
        ("typed-new-refused", true, "False", "report vv/20:20", ""),
    ] {
        let hosted = host_with(tag, |root| {
            add_layout_trigger_script(root, TriggerEvent::LayoutEnter, 90, "enter");
            add_layout_trigger_script(root, TriggerEvent::RecordLoad, 91, "load");
            add_object_triggers(
                root,
                TASK_CODE,
                &[
                    (TriggerEvent::ObjectValidate, 92),
                    (TriggerEvent::ObjectSave, 93),
                    (TriggerEvent::ObjectExit, 94),
                ],
            );
            let mut insert = ScriptStep::new(61);
            insert.set_text(0, Some("abc"));
            insert.set_flag(flag::SELECT_ALL, true);
            // New Record, which loads a record too: only an OnRecordLoad
            // that starts once OnLayoutEnter is done does anything.
            let made = new.then(|| ScriptStep::new(7));
            let typing = [go_to_field(OCCURRENCE, CODE), insert, note("$$ready", "1")];
            add_script(
                root,
                &hidden(fixture::script(
                    90,
                    "Type into Code",
                    made.into_iter().chain(typing).collect(),
                )),
            );
            let mut leave = go_to_portal_row_number("1");
            leave.set_flag(flag::SELECT_ALL, true);
            if new {
                leave = without_dialog(75);
            }
            add_script(
                root,
                &hidden(fixture::script(
                    91,
                    "Select a row",
                    vec![
                        fixture::with_calc(68, "IsEmpty ( $$ready )"),
                        fixture::exit_with("\"\""),
                        ScriptStep::new(70),
                        fixture::on(86, true),
                        leave,
                        note("$selected", "Get ( LastError )"),
                        without_dialog(75),
                        show(r#""report " & $$log & "/" & $selected & ":" & Get ( LastError )"#),
                    ],
                )),
            );
            for (id, stage) in [(92, "v"), (93, "s"), (94, "x")] {
                let mut steps = vec![note("$$log", &format!("$$log & \"{stage}\""))];
                if stage == "v" {
                    steps.push(fixture::exit_with(valid));
                }
                add_script(root, &hidden(fixture::script(id, stage, steps)));
            }
        });
        let mut app = open(&hosted);
        let records = stored(&hosted, TABLE, &[]).len();
        common::select_layout(&mut app, "Portals");
        expect_shown(&mut app, expected);
        // Record 1 holds the typing, or the record the script made, which
        // a refusal does not store.
        let codes = stored(&hosted, TABLE, &[(CODE, 1)]);
        let typed = if new { &codes[records..] } else { &codes[..1] };
        let typed: Vec<_> = typed.iter().map(|(_, code)| code[0].as_str()).collect();
        let kept = if new && code.is_empty() {
            vec![]
        } else {
            vec![code]
        };
        assert_eq!(typed, kept, "{tag}");
        assert_eq!(
            codes[0],
            (1, vec![if new { "" } else { code }.to_owned()]),
            "{tag}"
        );
    }
}

/// A script that leaves the portal altogether once the row's editor has
/// the keyboard: Continue must not hand that row back
/// ([#1789](https://github.com/OpenMaker-Dev/openmaker/issues/1789)). A
/// row the user enters during the pause is still the one Continue reports.
#[test]
fn a_pause_keeps_the_portal_left_after_leaving_a_portal_field() {
    let leaves = [
        ("Leave by field", ScriptStep::new(17)),
        ("Leave by object", go_to_object(r#""Missing""#)),
    ];
    let hosted = host_with("pause-left-portal", |root| {
        for (id, (name, leave)) in (90..).zip(leaves.iter().cloned()) {
            // Long enough that only Continue ends it: the editor keeps
            // the keyboard until the test has seen it, however slow the
            // frames are.
            let mut timed = ScriptStep::new(62);
            timed.set_calculation(0, Some(&calc("60")));
            add_script(
                root,
                &fixture::script(
                    id,
                    name,
                    vec![
                        fixture::on(86, true),
                        go_to_field(NOTES_OCCURRENCE, BODY),
                        timed,
                        leave,
                        note("$row", "Get ( ActivePortalRowNumber )"),
                        ScriptStep::new(62),
                        show(r#""left " & $row & "/" & Get ( ActivePortalRowNumber )"#),
                    ],
                ),
            );
        }
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let body = By::new()
        .role(egui::accesskit::Role::TextInput)
        .label("Notes::Body");
    for (name, entered, expected) in [
        ("Leave by field", None, "left 0/0"),
        ("Leave by object", None, "left 0/0"),
        ("Leave by field", Some(1), "left 0/2"),
    ] {
        run_to_pause(&mut app, name);
        common::wait_until(&mut app, "the first note to take focus", |app| {
            app.query_all(body.clone())
                .next()
                .is_some_and(|n| n.is_focused())
        });
        app.query_all(
            By::new()
                .role(egui::accesskit::Role::Button)
                .label("Continue"),
        )
        .next()
        .unwrap()
        .click_accesskit();
        common::wait_until(&mut app, "the first pause to end", |app| {
            !app.state().script_paused()
        });
        common::wait_for_label(&mut app, "Script paused");
        if let Some(row) = entered {
            app.query_all(body.clone()).nth(row).unwrap().click();
            common::wait_until(&mut app, "the clicked note to take focus", |app| {
                app.query_all(body.clone())
                    .nth(row)
                    .is_some_and(|n| n.is_focused())
            });
        }
        common::click(&mut app, "Continue");
        expect_shown(&mut app, expected);
    }
}

/// A different note, the creation row or nothing can take the place
/// of the saved note the script selected before it paused.
#[test]
fn delete_portal_row_refuses_a_stale_position() {
    for (tag, replacement) in [
        ("delete-replaced", Some("third")),
        ("delete-blank", Some("")),
        ("delete-missing", None),
    ] {
        let hosted = host_with(tag, |root| {
            match replacement {
                Some("") => {}
                Some(body) => append_notes(root, &[(4, body)]),
                None => relationship_options(root, 1, 0),
            }
            add_script(
                root,
                &fixture::script(
                    90,
                    "Pause before delete",
                    vec![
                        fixture::on(86, true),
                        go_to_object(r#""Notes portal""#),
                        go_to_portal_row_number("2"),
                        ScriptStep::new(62),
                        without_dialog(104),
                        note(
                            "$result",
                            r#"Get ( LastError ) & "/" & Get ( ActivePortalRowNumber )"#,
                        ),
                        without_dialog(75),
                        show(r#""delete result " & $result & "/" & Get ( LastError )"#),
                    ],
                ),
            );
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        common::wait_for_label(&mut app, "Portal Row 2");
        run_to_pause(&mut app, "Pause before delete");
        let mut other = hosted.opened();
        other.records(fixture::NOTES_LAYOUT as u32, 0, 10).unwrap();
        other
            .delete_record(fixture::NOTES_LAYOUT as u32, 3)
            .unwrap();
        other.close();
        let before = stored(&hosted, NOTES, &[(BODY, 1)]);
        common::open_menu(&mut app, "Records");
        common::click(&mut app, "Refresh Window");
        common::wait_until(&mut app, "the second note to disappear", |app| {
            let mut bodies = app
                .query_all(
                    By::new()
                        .role(egui::accesskit::Role::TextInput)
                        .label("Notes::Body"),
                )
                .map(|n| n.accesskit_node().value().unwrap_or_default());
            app.state().script_paused()
                && bodies.next().as_deref() == Some("first")
                && bodies.next().as_deref() == replacement
        });
        common::click(&mut app, "Continue");
        common::wait_until(&mut app, "the deletion result", |app| {
            app.query(By::new().label_contains("delete result "))
                .is_some()
        });
        assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), before, "{tag}");
        expect_shown(&mut app, "delete result 101/2/0");
    }
}

#[test]
fn a_related_records_validation_fails_the_commit() {
    let hosted = host("invalid");
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Invalid note",
        "set 0, commit 507, after first/second",
    );
    assert_eq!(
        stored(&hosted, NOTES, &[(BODY, 1)])[1],
        (2, vec!["first".to_owned()])
    );
}

#[test]
fn script_writes_follow_a_scripts_rules() {
    let hosted = host("rules");
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Script rules",
        "creator 0, long 511:, second 0:ok, modified Creator/Status, \
         commit 0:Script:ok",
    );
    assert_eq!(
        stored(&hosted, TABLE, &[(CREATOR, 1), (STATUS, 1), (STATUS, 2)])[0],
        (1, vec!["Script".to_owned(), String::new(), "ok".to_owned()])
    );
}

#[test]
fn window_transaction_runs_after_the_script_once_per_commit() {
    let hosted = host("transactions");
    let mut app = open(&hosted);
    run_script(&mut app, "Commits");
    common::wait_until(&mut app, "the scripts to end", |app| {
        !app.state().script_running()
    });
    // Commit Records with nothing changed (the last one) fires nothing;
    // the edit of the record, of its related record and the related
    // record's deletion fire once each, after the script ($$after: none
    // yet).
    expect(
        &mut app,
        "Show transactions",
        "seen , 0:0, 3 {\"Tasks\" : {\"Tasks\" : [[\"Modified\",1,\"\"]]}}|\
         {\"Tasks\" : {\"Notes\" : [[\"Modified\",2,\"\"]]}}|\
         {\"Tasks\" : {\"Notes\" : [[\"Deleted\",3,\"\"]]}}|",
    );
}

/// A new record whose commit writes only a related record is still in
/// the OnWindowTransaction it runs, as "New", with that record (#931).
#[test]
fn window_transaction_lists_a_new_record_that_wrote_only_a_related_record() {
    let hosted = host("transaction-new-related");
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "New with a note");
    common::wait_until(&mut app, "the script to end", |app| {
        !app.state().script_running()
    });
    // One transaction: the note the commit created and task 3 itself.
    expect(
        &mut app,
        "Show transactions",
        ", :, 1 {\"Tasks\" : {\"Notes\" : [[\"New\",4,\"\"]],\"Tasks\" : [[\"New\",3,\"\"]]}}|",
    );
}

#[test]
fn go_to_related_record_starts_from_the_active_row() {
    let hosted = host("related");
    let mut app = open(&hosted);
    // Without "show only related" the window's Notes found set stays and
    // the row's record is current; with it the found set is the related
    // records, the row's record current (script-runtime.md 13.24).
    expect(&mut app, "Related", "off 0:2:2:first, on 0:2:2:second");
}

/// A peer can take the blank row's position or remove the last saved
/// row. Reading and following the old position must not pick a new note,
/// nor read empty as if it were still the blank row: the read fails.
#[test]
fn a_stale_portal_position_cannot_redirect_go_to_related_record() {
    for (tag, insert, number) in [("peer-insert", true, "3"), ("peer-delete", false, "2")] {
        let hosted = host_with(tag, |root| {
            if !insert {
                relationship_options(root, 1, 0);
            }
            let mut refresh = ScriptStep::new(80);
            refresh.set_flag(flag::OPTION, true);
            add_script(
                root,
                &fixture::script(
                    90,
                    "Follow note",
                    vec![
                        fixture::on(86, true),
                        go_to_object(r#""Notes portal""#),
                        go_to_portal_row_number(number),
                        go_to_object(r#""Notes portal""#),
                        ScriptStep::new(62),
                        refresh,
                        note(
                            "$read",
                            r#"Get ( ActivePortalRowNumber ) & "/" & Notes::Body"#,
                        ),
                        go_to_related_notes(insert),
                        show(
                            r#""target " & $read & "/" & Get ( LastError ) & "/" & Get ( LayoutName ) & "/" & Get ( RecordID )"#,
                        ),
                    ],
                ),
            );
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        common::wait_for_label(&mut app, &format!("Portal Row {number}"));
        run_to_pause(&mut app, "Follow note");
        let mut other = hosted.opened();
        let layout = fixture::NOTES_LAYOUT as u32;
        if insert {
            other
                .create_record(
                    layout,
                    [
                        ("Body".into(), Some("peer".into())),
                        ("Task".into(), Some("Write tests".into())),
                    ]
                    .into(),
                )
                .unwrap();
        } else {
            other.records(layout, 0, 10).unwrap();
            other.delete_record(layout, 3).unwrap();
        }
        other.close();
        common::click(&mut app, "Continue");
        expect_shown(&mut app, &format!("target {number}/?/101/Portals/1"));
    }
}

/// The active note picks the task beyond it, but both tasks stay in the
/// found set. A blank third row must never lead a script to the first task.
#[test]
fn follow_the_active_portal_row_to_its_related_item() {
    let mut names = fixture::calculated_names();
    names.add_occurrence(BARE_NOTE_TASKS, "Bare note tasks", TABLE);
    let mut context = om_formula::Context::new(&names);
    context.occurrence = Some(OCCURRENCE);
    let item = om_formula::compile(
        r#"Bare note tasks::Name & "/" & Last ( Bare note tasks::Name ) & "/" &
           GetNthRecord ( Notes::Body ; 1 ) & "/" &
           GetNthRecord ( Bare note tasks::Name ; 1 ) & "/" &
           GetNthRecord ( Bare note tasks::Name ; 2 ) & "/" &
           Count ( Notes::Body ) & "/" & Count ( Bare note tasks::Name ) & "/" &
           List ( Bare note tasks::Name ) & "/" &
           EvaluationError ( Lookup ( Notes::Body ) ) & "/" &
           Lookup ( Notes::Body ; "none" ) & "/" &
           Lookup ( Bare note tasks::Name ; "none" ) & "/" &
           EvaluationError ( LookupNext ( Bare note tasks::Name ; Lower ) )"#,
        &context,
    )
    .unwrap();
    let mut read = note("$item", "1");
    read.set_calculation(
        1,
        Some(&om_data::Calculation::new(
            None,
            om_formula::polish::encode(&item.expr),
        )),
    );
    // With no saved lines the selected first draft supplies position 1.
    let mut steps = vec![
        fixture::on(86, true),
        fixture::go_to_layout(PORTALS),
        fixture::go_to_record(2),
        go_to_portal_row_number("1"),
        set_field(NOTES_OCCURRENCE, BODY, 0, r#""draft""#),
        note("$log", r#"GetNthRecord ( Notes::Body ; 1 ) & "|""#),
        without_dialog(51),
    ];
    for row in ["3", "2"] {
        steps.extend([
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
            go_to_portal_row_number(row),
            read.clone(),
            set_field(BARE_NOTE_TASKS, fixture::COUNT, 0, "202"),
            note("$write", "Get ( LastError )"),
            go_to_related(BARE_NOTE_TASKS, fixture::LAYOUT, true),
            note(
                "$log",
                r#"$log & $item & ":" & $write & ":" & Get ( LastError ) & ":" & Get ( LayoutName ) & ":" & Get ( RecordID ) & ":" & Get ( FoundCount ) & "|""#,
            ),
        ]);
    }
    steps.push(show(r#""items " & $log"#));
    let script = fixture::script(1, "Follow", steps);
    // With creation allowed at the far end, creating through a blank
    // portal line is unsupported. The script must stop before committing.
    let create = fixture::script(
        2,
        "Create item",
        vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
            go_to_portal_row_number("3"),
            set_field(NOTE_TASKS, fixture::COUNT, 0, "201"),
            without_dialog(75),
        ],
    );
    let hosted = host_note_tasks("follow", &[script, create], |root| {
        add_portal_layout(root);
        allow_creation(root);
        append_notes(root, &[(2, "Write tests"), (3, "Ship")]);
    });
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Follow",
        "items draft|//Write tests/?/?/2/0//103/none/none/401:101:101:Portals:1:2|\
         Ship/Ship/Write tests/Ship/?/2/1/Ship/103/none/Ship/0:0:0:Tasks:2:2|",
    );
    run_script(&mut app, "Create item");
    common::wait_until(&mut app, "the unsupported item creation", |app| {
        !app.state().script_running()
            && app
                .state()
                .error()
                .is_some_and(|e| e.contains("(Set Field) is not supported"))
    });
    assert_eq!(stored(&hosted, NOTES, &[]).len(), 3);
    assert_eq!(
        stored(&hosted, TABLE, &[(fixture::COUNT, 1)]),
        [(1, vec!["3".to_owned()]), (2, vec!["202".to_owned()])]
    );
}

/// The row button targets the second note. A sort that cannot be read
/// must not turn its related item into the first note's item on refresh.
/// Nor may a read through a row the window cannot identify pass for the
/// creation row's: its note and items fail (3), while the creation row,
/// clicked or chosen by Go to Portal Row [Last], reads empty with no
/// items, as the sort cannot move it. A write there is still refused,
/// also when the step runs from the OnObjectEnter of the user's focus in
/// that row's field.
#[test]
fn refreshing_a_portal_never_redirects_a_write_to_the_first_item() {
    let mut refresh = ScriptStep::new(180);
    refresh.set_calculation(0, Some(&calc(r#""Notes portal""#)));
    let mut names = fixture::calculated_names();
    names.add_occurrence(BARE_NOTE_TASKS, "Bare note tasks", TABLE);
    let mut context = om_formula::Context::new(&names);
    context.occurrence = Some(OCCURRENCE);
    let row = om_formula::compile(
        r#"Get ( ActivePortalRowNumber ) & "/" & Notes::Body & "/" &
           Count ( Bare note tasks::Name ) & "/" & EvaluationError ( Notes::Body )"#,
        &context,
    )
    .unwrap();
    let read = |name: &str| {
        let mut step = note(name, "1");
        step.set_calculation(
            1,
            Some(&om_data::Calculation::new(
                None,
                om_formula::polish::encode(&row.expr),
            )),
        );
        step
    };
    for (tag, readable, by_position) in [
        ("item-sort", true, false),
        ("item-broken-sort", false, false),
        ("item-broken-position", false, true),
    ] {
        let mut steps = vec![
            fixture::on(86, true),
            fixture::with_calc(68, "Get ( ActivePortalRowNumber ) = 3"),
            read("$blank"),
            show(r#""blank " & $blank"#),
            fixture::exit_with("0"),
            ScriptStep::new(70),
        ];
        if by_position {
            // Go to Object keeps the number but releases the clicked record.
            steps.push(go_to_object(r#""Notes portal""#));
        }
        steps.extend([
            read("$before"),
            refresh.clone(),
            note("$refresh", "Get ( LastError )"),
            read("$after"),
            set_field(BARE_NOTE_TASKS, fixture::COUNT, 0, "202"),
            note("$write", "Get ( LastError )"),
        ]);
        if !readable {
            steps.extend([
                set_field(NOTES_OCCURRENCE, BODY, 0, r#""changed""#),
                note("$write", r#"$write & "/" & Get ( LastError )"#),
                go_to_related(BARE_NOTE_TASKS, fixture::LAYOUT, true),
                note("$write", r#"$write & "/" & Get ( LastError )"#),
            ]);
        }
        steps.extend([
            without_dialog(75),
            show(r#""refreshed " & $before & " " & $refresh & " " & $after & " " & $write & " " & Get ( LastError )"#),
        ]);
        // The creation row is the only row of "Ship", then the third of
        // "Write tests", after its two notes.
        let blank = vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
            fixture::go_to_record(4),
            go_to_portal_row(2),
            note("$step", "Get ( LastError )"),
            read("$only"),
            fixture::go_to_record(3),
            go_to_portal_row(2),
            note("$step", r#"$step & "/" & Get ( LastError )"#),
            read("$third"),
            set_field(NOTES_OCCURRENCE, BODY, 0, r#""blank""#),
            note("$write", "Get ( LastError )"),
            without_dialog(75),
            // Arm the creation row field's OnObjectEnter for the user's focus.
            note("$$oops", "1"),
            show(r#""selected " & $step & " " & $only & " " & $third & " " & $write"#),
        ];
        // With the user's focus in the creation row's field, Go to Portal
        // Row [Last] without Select keeps the field there but takes the row
        // by its number, as with Select: a write is still refused.
        let enter = vec![
            fixture::on(86, true),
            fixture::with_calc(68, "$$oops"),
            note("$$oops", r#""""#),
            go_to_portal_row(2),
            note("$step", "Get ( LastError )"),
            read("$read"),
            set_field(NOTES_OCCURRENCE, BODY, 0, r#""oops""#),
            note("$write", "Get ( LastError )"),
            without_dialog(75),
            show(r#""entered " & $step & " " & $read & " " & $write & " " & Get ( LastError )"#),
            ScriptStep::new(70),
        ];
        let scripts = [
            fixture::script(
                1,
                "Show portals",
                vec![
                    fixture::go_to_layout(PORTALS),
                    fixture::go_to_record(1),
                    show(r#""on Portals""#),
                ],
            ),
            fixture::script(ROW_BUTTON_SCRIPT, "Refresh and write", steps),
            fixture::script(ROW_BUTTON_SCRIPT + 1, "Select blank rows", blank),
            fixture::script(ROW_BUTTON_SCRIPT + 2, "Enter blank row", enter),
        ];
        let hosted = host_note_tasks(tag, &scripts, |root| {
            add_portal_layout(root);
            add_object_triggers(
                root,
                PORTAL_BODY,
                &[(TriggerEvent::ObjectEnter, ROW_BUTTON_SCRIPT + 2)],
            );
            allow_creation(root);
            append_notes(root, &[(2, "Write tests"), (3, "Ship")]);
            display_sorted(root);
            if !readable {
                root.put(
                    &[
                        &[4],
                        &[5],
                        &uint_segment(PORTALS),
                        &[5],
                        &serial::encode(PORTAL),
                        &[10],
                    ],
                    OwnedNode::leaf(Vec::new(), vec![0]),
                );
            }
        });
        let fields = &[(fixture::COUNT, 1)];
        let mut expected = stored(&hosted, TABLE, fields);
        let notes = stored(&hosted, NOTES, &[(BODY, 1)]);
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        click_row_button(&mut app, 2);
        if readable {
            expected[1].1[0] = "202".into();
            expect_shown(&mut app, "refreshed 2/Ship/1/0 0 2/Ship/1/0 0 0");
        } else if by_position {
            expect_shown(&mut app, "refreshed 2/?/?/3 0 2/?/?/3 3/3/3 0");
        } else {
            // The clicked note is known until the refresh forgets it.
            expect_shown(&mut app, "refreshed 2/Ship/1/0 0 2/?/?/3 3/3/3 0");
        }
        if !readable {
            assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), notes, "{tag}");
        }
        assert_eq!(stored(&hosted, TABLE, fields), expected, "{tag}");
        click_row_button(&mut app, 3);
        expect_shown(&mut app, "blank 3//0/0");
        // Set Field creates a note there only where the sort reads.
        let write = if readable { "0" } else { "3" };
        expect(
            &mut app,
            "Select blank rows",
            &format!("selected 0/0 1//0/0 3//0/0 {write}"),
        );
        if !readable {
            // The user's focus in the creation row's Notes::Body, after
            // "Write tests"'s two notes.
            common::wait_until(&mut app, "the creation row's editor", |app| {
                app.state().is_settled() && app.query_all(body_editor()).count() == 3
            });
            app.query_all(body_editor()).nth(2).unwrap().focus();
            expect_shown(&mut app, "entered 0 3//0/0 3 0");
            assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), notes, "{tag}");
        }
    }
}

/// Wait until the window's record has nothing unsaved and no save runs.
/// This cannot tell a save not yet started from one that ended, so the
/// edit must already count as unsaved when the save is asked for (as
/// [`retype`] waits for).
fn wait_saved(app: &mut common::App) {
    common::wait_until(app, "the record saved", |app| {
        !common::unsaved(app) && !common::saving(app) && !app.state().script_running()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// "Leave" sets Code, Status[2] and the first related note and ends
/// without committing: the window shows the record unsaved.
fn leave(app: &mut common::App) {
    expect(app, "Leave", "left 0");
    common::wait_until(app, "unsaved record changes", common::unsaved);
    common::wait_until(app, "the script's Code", |app| {
        common::find_text_field(app, "Code")
            .and_then(|f| f.value())
            .as_deref()
            == Some("a")
    });
}

/// Tasks 1's Code, Status[2] and Status[3], and the first note's body, as
/// another client reads them.
fn left_values(hosted: &hosted::Hosted) -> (Vec<String>, String) {
    let task = stored(hosted, TABLE, &[(CODE, 1), (STATUS, 2), (STATUS, 3)])
        .swap_remove(0)
        .1;
    let note = stored(hosted, NOTES, &[(BODY, 1)])
        .into_iter()
        .find(|(id, _)| *id == 2)
        .map(|(_, v)| v[0].clone())
        .unwrap_or_default();
    (task, note)
}

/// What scripts leave on a record belongs to the record, not to the
/// script (script-runtime.md, desktop notes "Writes"): the user's revert
/// drops it, and a later script's commit writes only its own change.
#[test]
fn the_users_revert_drops_what_scripts_left_on_the_record() {
    let hosted = host("left-revert");
    let mut app = open(&hosted);
    leave(&mut app);
    common::revert_record(&mut app);
    wait_saved(&mut app);
    expect(&mut app, "Status", "status 0:::first/second tx ");
    assert_eq!(
        left_values(&hosted),
        (
            vec![String::new(), String::new(), "x".to_owned()],
            "first".to_owned()
        )
    );
}

/// The user's save commits what scripts left with the user's own typing
/// (which wins over the script's value of the same field), and its
/// OnWindowTransaction runs; a later script's commit does not bring the
/// script's earlier value back.
#[test]
fn the_users_save_commits_what_scripts_left_on_the_record() {
    let hosted = host("left-save");
    let mut app = open(&hosted);
    leave(&mut app);
    common::text_field(&app, "Code").focus();
    app.step();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    common::text_field(&app, "Code").type_text("b");
    app.run_steps(2);
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(
        left_values(&hosted),
        (
            vec!["b".to_owned(), "ab".to_owned(), String::new()],
            "pending".to_owned()
        )
    );
    expect(&mut app, "Status", "status 0:b:ab:pending/second tx 1");
    assert_eq!(
        left_values(&hosted),
        (
            vec!["b".to_owned(), "ab".to_owned(), "x".to_owned()],
            "pending".to_owned()
        )
    );
}

fn body_editor() -> By<'static> {
    By::new()
        .role(egui::accesskit::Role::TextInput)
        .label("Notes::Body")
}

// While the related records load, the creation row alone can supply an
// editor. Check which row is first before giving it focus or counting rows.
fn wait_for_first_body(app: &mut common::App, expected: &str) {
    wait_for_body(app, 0, expected);
}

/// Wait until the window has settled with the Notes::Body editor of
/// portal row `index` (from 0) showing `expected`. After the dialog of the
/// script that went to the layout closes, a loaded machine can still be
/// reading the portal's records: for some frames the portal shows no
/// rows, or its rows without their fields
/// ([#2051](https://github.com/OpenMaker-Dev/openmaker/issues/2051)).
fn wait_for_body(app: &mut common::App, index: usize, expected: &str) {
    common::wait_until(
        app,
        &format!("portal editor {index} showing {expected:?}"),
        |app| {
            app.state().is_settled()
                && app
                    .query_all(body_editor())
                    .nth(index)
                    .and_then(|node| node.value())
                    .as_deref()
                    == Some(expected)
        },
    );
}

fn select_first_body(app: &mut common::App, expected: &str) {
    wait_for_first_body(app, expected);
    app.query_all(body_editor()).next().unwrap().focus();
    common::wait_until(app, "focus in the first portal editor", |app| {
        app.state().is_settled()
            && app
                .query_all(body_editor())
                .next()
                .is_some_and(|editor| editor.is_focused())
    });
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
}

/// Type `text` over the first portal row's Notes::Body (#189).
fn retype_first_row(app: &mut common::App, expected: &str, text: &str) {
    select_first_body(app, expected);
    app.query_all(body_editor()).next().unwrap().type_text(text);
    app.run_steps(2);
}

/// The user edits a portal row's field and a field of the record in
/// Browse (#189): a related record's validation failing refuses the
/// save of both, nothing written and both edits kept; the next save
/// commits them together.
#[test]
fn the_users_portal_row_edit_is_committed_with_the_record() {
    let hosted = host("browse-row");
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    // Notes::Body is validated Always: at most 10 characters.
    retype_first_row(&mut app, "first", "far too long for it");
    retype(&mut app, "Code", "c1");
    common::save_record(&mut app);
    common::wait_until(&mut app, "the refusal", |app| {
        app.state().error().is_some() && !app.state().script_running()
    });
    common::click(&mut app, "OK");
    app.run_steps(2);
    let note = |hosted: &hosted::Hosted| {
        stored(hosted, NOTES, &[(BODY, 1)])
            .into_iter()
            .find(|(id, _)| *id == 2)
            .map(|(_, v)| v[0].clone())
    };
    assert_eq!(note(&hosted).as_deref(), Some("first"));
    assert_eq!(stored(&hosted, TABLE, &[(CODE, 1)])[0].1, [""]);
    assert!(common::unsaved(&app), "both edits are kept");
    retype_first_row(&mut app, "far too long for it", "edited");
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(note(&hosted).as_deref(), Some("edited"));
    assert_eq!(stored(&hosted, TABLE, &[(CODE, 1)])[0].1, ["c1"]);
}

/// A save keeps the record's portal rows on screen while their data is
/// read again: no frame between the save and the fresh rows draws them
/// empty. Each row shows its last value, the saved text among them,
/// read-only while its record is read again, then in its editor.
#[test]
fn a_save_keeps_the_portal_rows_while_they_are_read_again() {
    let hosted = host("save-keeps-rows");
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let editors = |app: &common::App| -> Vec<String> {
        app.query_all(
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Notes::Body"),
        )
        .filter_map(|row| row.value())
        .filter(|value| !value.is_empty())
        .collect()
    };
    // In an editor or as text.
    let shown = |app: &common::App, text: &str| {
        app.query_all(By::new())
            .any(|node| node.value().as_deref() == Some(text))
    };
    retype_first_row(&mut app, "first", "edited");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    common::save_record(&mut app);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        app.step();
        assert!(
            shown(&app, "edited") && shown(&app, "second"),
            "a frame after the save drew the rows empty"
        );
        if !common::unsaved(&app) && !common::saving(&app) && app.state().is_settled() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "timed out saving");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    common::wait_until(&mut app, "the rows' editors", |app| {
        editors(app) == ["edited", "second"]
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// A menu command other than the field's own (View > Find Mode) ends the
/// field's editing first: its OnObjectValidate refusing keeps the field
/// entered, the window in Browse and the record unsaved, as a click on a
/// button does. The menus' own commands act on the field without leaving it.
#[test]
fn a_menu_command_waits_for_the_fields_validation_trigger() {
    let hosted = host_with("menu-validate", |root| {
        add_object_triggers(
            root,
            TASK_NAME,
            &[(TriggerEvent::ObjectValidate, COMMIT_VETO)],
        );
    });
    let before = stored(&hosted, TABLE, &[(NAME, 1)]);
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::text_field(&app, "Name").focus();
    app.step();
    app.key_press(egui::Key::End);
    common::text_field(&app, "Name").type_text(" changed");
    app.run_steps(2);
    common::open_menu(&mut app, "View");
    common::click(&mut app, "Find Mode");
    let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();
    common::wait_until(&mut app, "the validation trigger", idle);
    app.run_steps(4);
    assert_eq!(app.state().mode(), om_gui::Mode::Browse);
    assert!(common::text_field(&app, "Name").is_focused());
    assert!(common::unsaved(&app));
    assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), before);
    // Revert keeps the field active for the discard triggers and can
    // remove the draft that validation would reject on a saving exit.
    common::revert_record(&mut app);
    common::wait_until(&mut app, "the draft reverted", |app| {
        idle(app) && !common::unsaved(app)
    });
    assert!(!common::text_field(&app, "Name").is_focused());
    assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), before);
}

#[test]
fn record_shortcuts_wait_for_the_field_save() {
    check_record_moves(
        "record-shortcut",
        |app| app.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::ArrowDown),
        |app| app.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::ArrowUp),
    );
}

#[test]
fn toolbar_arrows_wait_for_the_field_save() {
    check_record_moves(
        "record-toolbar",
        |app| common::click(app, "Next"),
        |app| common::click(app, "Previous"),
    );
}

/// A refusal keeps the edit on the original record. An approved move
/// commits it and enters the same field again.
fn check_record_moves(tag: &str, next: fn(&mut common::App), previous: fn(&mut common::App)) {
    let hosted = host_with(tag, |root| {
        add_object_triggers(
            root,
            TASK_NAME,
            &[(TriggerEvent::ObjectSave, SAVE_REFUSED_ONCE)],
        );
    });
    let mut expected = stored(&hosted, TABLE, &[(NAME, 1)]);
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::text_field(&app, "Name").focus();
    app.step();
    app.key_press(egui::Key::End);
    common::text_field(&app, "Name").type_text(" changed");
    common::wait_until(&mut app, "edit ready", |app| {
        app.state().is_settled() && common::unsaved(app)
    });
    let started = app.state().scripts_started().len();
    next(&mut app);
    common::wait_until(&mut app, "first move answered", |app| {
        app.state().is_settled() && app.state().scripts_started().len() > started
    });
    assert_eq!(&app.state().scripts_started()[started..], ["ObjectSave 81"]);
    assert_eq!(common::record_number(&app), "1");
    assert!(common::text_field(&app, "Name").is_focused());
    assert!(common::unsaved(&app));
    assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), expected);

    for (navigate, number) in [(next, "2"), (previous, "1")] {
        navigate(&mut app);
        common::wait_until(&mut app, "same field on the destination record", |app| {
            app.state().is_settled()
                && common::record_number(app) == number
                && common::text_field(app, "Name").is_focused()
        });
        assert!(!common::unsaved(&app));
    }
    expected[0].1[0].push_str(" changed");
    assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), expected);
}

/// The range belongs to the focused editor, even when the same field
/// appears in every row. A script moving to another row leaves it behind.
#[test]
fn a_script_reads_the_selection_in_the_active_portal_row() {
    let hosted = host_with("portal-range", |root| {
        add_object_triggers(root, PORTAL_BODY, &[(TriggerEvent::ObjectKeystroke, 90)]);
        let range = r#"Get ( ActivePortalRowNumber ) & "/" &
            Get ( ActiveSelectionStart ) & "/" & Get ( ActiveSelectionSize )"#;
        add_script(
            root,
            &hidden(fixture::script(
                90,
                "Read range",
                vec![
                    note("$before", range),
                    go_to_portal_row(1),
                    show(&format!(r#""range " & $before & " " & {range}"#)),
                    fixture::exit_with("0"),
                ],
            )),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    wait_for_body(&mut app, 1, "second");
    app.query_all(body_editor()).nth(1).unwrap().focus();
    app.run_steps(2);
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.run_steps(2);
    app.input_mut().events.push(egui::Event::Text("X".into()));
    expect_shown(&mut app, "range 2/1/6 1/6/0");
}

/// The user's focus and typing in a portal row's field run the field
/// object's triggers (#1005), with its row and field active: OnObjectEnter
/// as the field is entered, OnObjectModify as it is typed into, and
/// OnObjectSave as the user leaves it changed. Moving to the same field in
/// the next row leaves one row's and enters the other's; a record begun in
/// the creation row answers what was typed into it.
#[test]
fn a_portal_fields_object_triggers_run_for_the_users_edit() {
    let hosted = host_with("object-triggers", |root| {
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[
                (TriggerEvent::ObjectEnter, BODY_ENTER),
                (TriggerEvent::ObjectModify, BODY_MODIFY),
                (TriggerEvent::ObjectSave, BODY_SAVE),
            ],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    wait_for_first_body(&mut app, "first");
    let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();
    app.query_all(body_editor()).next().unwrap().focus();
    common::wait_until(&mut app, "OnObjectEnter", idle);
    // The trigger's script read the portal's rows again (it set a
    // variable): the row's editor keeps the focus through it.
    common::wait_until(&mut app, "the editor's focus back", |app| {
        app.query_all(body_editor())
            .next()
            .is_some_and(|editor| editor.accesskit_node().is_focused())
    });
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.query_all(body_editor()).next().unwrap().type_text("ab");
    common::wait_until(&mut app, "OnObjectModify", idle);
    let nth = |app: &common::App, n: usize| app.query_all(body_editor()).nth(n).unwrap().focus();
    nth(&app, 1);
    common::wait_until(
        &mut app,
        "row 1's OnObjectSave, row 2's OnObjectEnter",
        idle,
    );
    // The creation row's field.
    nth(&app, 2);
    common::wait_until(&mut app, "the creation row's OnObjectEnter", idle);
    app.query_all(body_editor()).nth(2).unwrap().type_text("cd");
    common::wait_until(&mut app, "the begun row's OnObjectModify", idle);
    common::text_field(&app, "Code").focus();
    common::wait_until(&mut app, "the begun row's OnObjectSave", idle);
    expect(
        &mut app,
        "Object triggers",
        "objects [Body:1:first][Body:2:second][Body:3:]|2|[Body:1:ab:ab][Body:3:cd:cd]",
    );
}

#[test]
fn close_popover_saves_only_the_portal_cell_the_user_edited() {
    let hosted = host_with("close-portal", |root| {
        let mut store = Vec::new();
        // Popover button 8 opens popover 9, which contains the Notes portal.
        for (id, kind, top, bottom, member, key, target) in
            [(8, 14, 5., 30., 17, 3, 9), (9, 15, 35., 175., 18, 4, 8)]
        {
            let mut detail = Vec::new();
            uint(key, target, &mut detail);
            let mut obj = Vec::new();
            uint(1, kind, &mut obj);
            uint(2, id, &mut obj);
            bytes(4, &rect(top, 10., bottom, 450.), &mut obj);
            if id == 9 {
                uint(6, PORTAL, &mut obj);
            }
            bytes(member, &detail, &mut obj);
            uint(1, id, &mut store);
            bytes(2, &obj, &mut store);
        }
        let portal = portal_with_children(
            PORTAL,
            NOTES_OCCURRENCE,
            PORTAL_FLAGS,
            (3, 1),
            rect(10., 10., 80., 410.),
            &[PORTAL_BODY],
        );
        bytes(2, &portal, &mut store);
        bytes(
            2,
            &field_object(PORTAL_BODY, NOTES_OCCURRENCE, BODY, rect(0., 0., 20., 300.)),
            &mut store,
        );
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), store),
        );
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[
                (TriggerEvent::ObjectValidate, 91),
                (TriggerEvent::ObjectSave, 92),
                (TriggerEvent::ObjectExit, 93),
                (TriggerEvent::ObjectModify, 95),
            ],
        );
        // Validate, save and field exit append their initials in firing order.
        for (id, mark) in [(91, "V"), (92, "S"), (93, "F")] {
            let log = note("$$trace", &format!(r#"$$trace & "{mark}""#));
            add_script(
                root,
                &fixture::script(id, mark, vec![log, fixture::exit_with("1")]),
            );
        }
        let change_first = vec![
            set_field(NOTES_OCCURRENCE, BODY, 0, r#""changed""#),
            go_to_field(NOTES_OCCURRENCE, BODY),
            go_to_portal_row_number("2"),
        ];
        for (id, name, mut steps) in [
            (94, "Close clean row", change_first),
            (95, "Close typed row", vec![]),
        ] {
            steps.extend([
                note("$$trace", r#""""#),
                note("$row", "Get ( ActivePortalRowNumber )"),
                ScriptStep::new(169),
                show(r#""closed " & $row & "/" & $$trace & "/" & Get ( LastError ) & "/" & Notes::Body"#),
            ]);
            add_script(root, &fixture::script(id, name, steps));
        }
    });
    let mut app = open(&hosted);
    run_script(&mut app, "Show portals");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "script end", |app| !app.state().script_running());
    common::click(&mut app, "Popover button 8");
    wait_for_first_body(&mut app, "first");
    expect(&mut app, "Close clean row", "closed 2/F/0/changed");
    common::click(&mut app, "Popover button 8");
    // Close from OnObjectModify, while the typed value still needs saving.
    retype_first_row(&mut app, "changed", "typed");
    expect_shown(&mut app, "closed 1/VSF/0/typed");
}

/// In a portal that sorts its rows (Browse shows "second" first), the row
/// the user is in is still its record for its field's triggers (#1027): a
/// stored row's and a begun row's contents and related field. Typed "ab"
/// sorts the edited record below "first" at once (#1308; a draft's
/// related read no longer waits on a scan), and scripts number the rows
/// as Browse shows them (script-runtime.md 13.24): row 2.
#[test]
fn a_sorted_portals_rows_answer_their_records_in_triggers() {
    let hosted = host_with("sorted-object-triggers", |root| {
        display_sorted(root);
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[
                (TriggerEvent::ObjectEnter, BODY_ENTER),
                (TriggerEvent::ObjectModify, BODY_MODIFY),
                (TriggerEvent::ObjectSave, BODY_SAVE),
            ],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    wait_for_first_body(&mut app, "second");
    let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();
    let focused = |app: &common::App, n: usize| {
        app.query_all(body_editor())
            .nth(n)
            .is_some_and(|editor| editor.accesskit_node().is_focused())
    };
    app.query_all(body_editor()).next().unwrap().focus();
    common::wait_until(&mut app, "row 1's OnObjectEnter", idle);
    common::wait_until(&mut app, "row 1's editor", |app| focused(app, 0));
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.query_all(body_editor()).next().unwrap().type_text("ab");
    common::wait_until(&mut app, "row 1's OnObjectModify", idle);
    common::text_field(&app, "Code").focus();
    common::wait_until(&mut app, "row 1's OnObjectSave", idle);
    // The creation row's field.
    app.query_all(body_editor()).nth(2).unwrap().focus();
    common::wait_until(&mut app, "the creation row's OnObjectEnter", idle);
    common::wait_until(&mut app, "the creation row's editor", |app| focused(app, 2));
    app.query_all(body_editor()).nth(2).unwrap().type_text("cd");
    common::wait_until(&mut app, "the begun row's OnObjectModify", idle);
    common::text_field(&app, "Code").focus();
    common::wait_until(&mut app, "the begun row's OnObjectSave", idle);
    expect(
        &mut app,
        "Object triggers",
        "objects [Body:1:second][Body:3:]|2|[Body:2:ab:ab][Body:3:cd:cd]",
    );
}

/// A step that leaves the field the user changed saves it first, as the
/// user's own exit does (#1030; Claris, "OnObjectSave"): Commit Records,
/// run by the portal field's OnObjectModify while the field is active,
/// runs its OnObjectSave, whose Set Field of the record joins the one
/// commit. A field the user did not change is not saved, even with
/// another field of the record changed.
#[test]
fn a_step_leaving_a_changed_field_runs_its_save_trigger() {
    use fixture::COUNT;
    let count_and_code = |hosted: &hosted::Hosted| {
        stored(hosted, TABLE, &[(COUNT, 1), (CODE, 1)])
            .into_iter()
            .find(|(id, _)| *id == 1)
            .map(|(_, values)| values)
    };
    let note = |hosted: &hosted::Hosted, id: u64| {
        stored(hosted, NOTES, &[(BODY, 1)])
            .into_iter()
            .find(|(record, _)| *record == id)
            .map(|(_, values)| values[0].clone())
    };
    let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();

    // The row's field, changed: OnObjectModify commits, and OnObjectSave
    // logs into the task in the same commit.
    let hosted = host_with("leaving-changed", |root| {
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[
                (TriggerEvent::ObjectModify, BODY_COMMIT),
                (TriggerEvent::ObjectSave, BODY_LOG),
            ],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    select_first_body(&mut app, "first");
    app.query_all(body_editor()).next().unwrap().type_text("x");
    common::wait_until(&mut app, "the commit", |app| {
        idle(app) && !common::unsaved(app)
    });
    assert_eq!(note(&hosted, 2).as_deref(), Some("x"));
    assert_eq!(
        count_and_code(&hosted),
        Some(vec!["77".to_owned(), String::new()])
    );

    // The row's field entered unchanged, Code changed: OnObjectEnter
    // commits, and OnObjectSave does not run.
    let hosted = host_with("leaving-unchanged", |root| {
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[
                (TriggerEvent::ObjectEnter, BODY_COMMIT),
                (TriggerEvent::ObjectSave, BODY_LOG),
            ],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    wait_for_first_body(&mut app, "first");
    retype(&mut app, "Code", "ab");
    app.query_all(body_editor()).next().unwrap().focus();
    common::wait_until(&mut app, "the commit", |app| {
        idle(app) && !common::unsaved(app)
    });
    assert_eq!(
        count_and_code(&hosted),
        Some(vec!["3".to_owned(), "ab".to_owned()])
    );
    assert_eq!(note(&hosted, 2).as_deref(), Some("first"));

    // Code changed: its OnObjectModify commits, and its OnObjectSave sets
    // Code itself, which ends its typing. The layout's OnRecordCommit, the
    // stage after them, still runs and refuses: nothing is saved.
    let hosted = host_with("leaving-vetoed", |root| {
        add_object_triggers(
            root,
            TASK_CODE,
            &[
                (TriggerEvent::ObjectModify, BODY_COMMIT),
                (TriggerEvent::ObjectSave, CODE_NORMALIZE),
            ],
        );
        add_layout_trigger_script(root, TriggerEvent::RecordCommit, COMMIT_VETO, "veto");
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::text_field(&app, "Code").focus();
    app.step();
    common::text_field(&app, "Code").type_text("a");
    common::wait_until(&mut app, "the refused commit", idle);
    app.run_steps(5);
    assert_eq!(
        count_and_code(&hosted),
        Some(vec!["3".to_owned(), String::new()]),
        "OnRecordCommit refused the commit"
    );
}

/// A popover button labeled "Notes popover", and the popover it opens,
/// which holds the Notes portal and, below it, a one-row portal of Other
/// tasks ([`add_other_tasks`]) named "Other portal", showing Other
/// tasks::Code.
const POPOVER_BUTTON: u64 = 30;
const POPOVER: u64 = 31;
const OTHER_PORTAL: u64 = 32;
const OTHER_CODE: u64 = 33;

/// The Notes and Other tasks portals in a popover. Bounds are relative to
/// the object's container.
fn popover_the_portal(root: &mut OwnedNode) {
    add_other_tasks(root);
    let layout = uint_segment(PORTALS);
    let store = om_layout::encode::without_objects(&portal_store(PORTAL_FLAGS), &[PORTAL])
        .expect("the portal at the top level");
    let mut opens = Vec::new();
    uint(3, POPOVER, &mut opens);
    let mut button = Vec::new();
    uint(1, 14, &mut button);
    uint(2, POPOVER_BUTTON, &mut button);
    bytes(4, &rect(60.0, 220.0, 80.0, 360.0), &mut button);
    bytes(17, &opens, &mut button);
    let mut opener = Vec::new();
    uint(4, POPOVER_BUTTON, &mut opener);
    let mut popover = Vec::new();
    uint(1, 15, &mut popover);
    uint(2, POPOVER, &mut popover);
    bytes(4, &rect(85.0, 5.0, 185.0, 425.0), &mut popover);
    uint(6, PORTAL, &mut popover);
    uint(6, OTHER_PORTAL, &mut popover);
    bytes(18, &opener, &mut popover);
    let objects = [
        button,
        popover,
        portal_object(NOTES_OCCURRENCE, PORTAL_FLAGS, rect(5.0, 5.0, 75.0, 405.0)),
        portal_with_children(
            OTHER_PORTAL,
            OTHER_TASKS,
            PORTAL_FLAGS,
            (1, 1),
            rect(78.0, 5.0, 98.0, 405.0),
            &[OTHER_CODE],
        ),
        field_object(OTHER_CODE, OTHER_TASKS, CODE, rect(0.0, 0.0, 20.0, 300.0)),
    ];
    let store = om_layout::encode::append_to_store(&store, &[POPOVER_BUTTON, POPOVER], &objects);
    root.put(
        &[&[4], &[5], &layout, &[7]],
        OwnedNode::leaf(Vec::new(), store),
    );
    root.put(
        &[
            &[4],
            &[5],
            &layout,
            &[5],
            &serial::encode(POPOVER_BUTTON),
            &[2],
            &[6],
        ],
        OwnedNode::leaf(Vec::new(), calc("\"Notes popover\"").polish.unwrap()),
    );
    root.put(
        &[
            &[4],
            &[5],
            &layout,
            &[5],
            &serial::encode(OTHER_PORTAL),
            &[16],
        ],
        text_node(&[], "Other portal"),
    );
}

/// Close Popover leaving a portal row's field runs its OnObjectValidate
/// and OnObjectSave only when the field has an unsaved editor change, as
/// a step leaving it does (#1030), and its OnObjectExit always
/// ([#1807](https://github.com/OpenMaker-Dev/openmaker/issues/1807)).
/// A draft Delete Portal Row discarded leaves the record changed but not
/// the field (another row's Set Field and the user's typing are
/// `close_popover_saves_only_the_portal_cell_the_user_edited`). Insert
/// Text replacing the contents of the field entered on a self-join
/// portal's row changes it, so its refusing OnObjectValidate keeps the
/// popover open (20). Insert Text into Notes::Body is not supported.
#[test]
fn close_popover_saves_a_portal_field_only_when_it_was_typed_into() {
    let close = |label: &str| {
        vec![
            note("$$trace", "\"\""),
            ScriptStep::new(169),
            show(&format!(
                "\"{label} \" & $$trace & \":\" & Get ( LastError )"
            )),
        ]
    };
    let first_row = || {
        vec![
            go_to_object("\"Notes portal\""),
            go_to_portal_row(1),
            go_to_field(NOTES_OCCURRENCE, BODY),
        ]
    };
    let hosted = host_with("popover-close-field", |root| {
        popover_the_portal(root);
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[
                (TriggerEvent::ObjectValidate, 120),
                (TriggerEvent::ObjectSave, 121),
                (TriggerEvent::ObjectExit, 122),
            ],
        );
        add_object_triggers(
            root,
            OTHER_CODE,
            &[
                (TriggerEvent::ObjectValidate, 120),
                (TriggerEvent::ObjectSave, 121),
                (TriggerEvent::ObjectExit, 122),
            ],
        );
        // OnObjectValidate refuses while `$$veto` is set.
        for (id, mark, result) in [
            (120, "V", "IsEmpty ( $$veto )"),
            (121, "S", "1"),
            (122, "F", "1"),
        ] {
            let log = vec![
                note("$$trace", &format!("$$trace & \"{mark}\"")),
                fixture::exit_with(result),
            ];
            add_script(root, &hidden(fixture::script(id, mark, log)));
        }
        let mut creation_row = go_to_portal_row_number("3");
        creation_row.set_flag(flag::SELECT_ALL, true);
        let discarded = vec![
            go_to_object("\"Notes portal\""),
            creation_row,
            set_field(NOTES_OCCURRENCE, BODY, 0, "\"discard\""),
            without_dialog(104),
        ];
        // Each case enters the first row, closes, and reverts.
        for (id, name, label, mut steps) in [
            (124, "Close untouched", "untouched", Vec::new()),
            (126, "Close after discard", "discarded", discarded),
        ] {
            steps.extend(first_row());
            steps.extend(close(label));
            steps.push(without_dialog(51));
            add_script(root, &fixture::script(id, name, steps));
        }
        // Insert Text replaces the entered field's text, as typing does.
        let mut insert = ScriptStep::new(61);
        insert.set_field_spec(0, Some(field_spec(OTHER_TASKS, CODE, 0)));
        insert.set_text(0, Some("zz"));
        insert.set_flag(flag::SELECT_ALL, true);
        let mut steps = vec![
            note("$$veto", "1"),
            go_to_object("\"Other portal\""),
            go_to_portal_row(1),
            go_to_field(OTHER_TASKS, CODE),
            insert,
        ];
        steps.extend(close("inserted"));
        steps.extend([
            note("$$veto", "\"\""),
            without_dialog(51),
            ScriptStep::new(169),
        ]);
        add_script(root, &fixture::script(127, "Close after insert", steps));
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let open_popover = |app: &mut common::App| {
        app.get_by_role_and_label(egui::accesskit::Role::Button, "Notes popover")
            .click();
        wait_for_first_body(app, "first");
    };
    for (script, expected) in [
        ("Close untouched", "untouched F:0"),
        ("Close after discard", "discarded F:0"),
        ("Close after insert", "inserted V:20"),
    ] {
        open_popover(&mut app);
        expect(&mut app, script, expected);
    }
}

/// An Insert Text left in the field entered on a self-join portal's row
/// is that field's editor entry: the window keeps it after the script,
/// a later script's insert replaces it, and the commit stores the last
/// one. Each insert shows once, so the window must not keep the first
/// one's editor text over the second
/// ([#1807](https://github.com/OpenMaker-Dev/openmaker/issues/1807)).
#[test]
fn a_later_insert_into_an_entered_portal_field_replaces_the_first() {
    let insert = |text: &str| {
        let mut step = ScriptStep::new(61);
        step.set_field_spec(0, Some(field_spec(OTHER_TASKS, CODE, 0)));
        step.set_text(0, Some(text));
        step.set_flag(flag::SELECT_ALL, true);
        step
    };
    let report = |label: &str| show(&format!("\"{label} \" & Get ( LastError )"));
    let hosted = host_with("insert-left-entered", |root| {
        popover_the_portal(root);
        let first = vec![
            go_to_object("\"Other portal\""),
            go_to_portal_row(1),
            go_to_field(OTHER_TASKS, CODE),
            insert("zz"),
            report("first"),
        ];
        add_script(root, &fixture::script(124, "Insert first", first));
        let again = vec![insert("yy"), report("again")];
        add_script(root, &fixture::script(125, "Insert again", again));
        let commit = vec![without_dialog(75), report("commit")];
        add_script(root, &fixture::script(126, "Commit", commit));
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    app.get_by_role_and_label(egui::accesskit::Role::Button, "Notes popover")
        .click();
    wait_for_first_body(&mut app, "first");
    let code = |app: &common::App| {
        app.query(
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Other tasks::Code"),
        )
        .and_then(|editor| editor.value())
    };
    expect(&mut app, "Insert first", "first 0");
    common::wait_until(&mut app, "the first insert in the editor", |app| {
        app.state().is_settled() && code(app).as_deref() == Some("zz")
    });
    expect(&mut app, "Insert again", "again 0");
    common::wait_until(&mut app, "the second insert in the editor", |app| {
        app.state().is_settled() && code(app).as_deref() == Some("yy")
    });
    expect(&mut app, "Commit", "commit 0");
    let codes = stored(&hosted, TABLE, &[(CODE, 1)]);
    assert_eq!(
        codes
            .iter()
            .find(|(id, _)| *id == 2)
            .map(|(_, c)| c.as_slice()),
        Some(&["yy".to_owned()][..]),
        "{codes:?}"
    );
}

/// What Insert Text left in the field entered on a self-join portal's row
/// is still a script's value: the commit applies a script's write rules
/// to it, so a rule checked only during data entry does not refuse it,
/// with Commit Records' "Skip data entry validation" or without. Once the
/// user types another value into the field's editor, the value is the
/// user's, and that rule refuses it (511). A Set Field into the cell ends
/// the insert: the user's paste of the inserted text afterwards is the
/// user's too (511)
/// ([#1807](https://github.com/OpenMaker-Dev/openmaker/issues/1807)).
#[test]
fn an_insert_into_an_entered_portal_field_commits_under_a_scripts_rules() {
    let insert = |text: &str| {
        let mut step = ScriptStep::new(61);
        step.set_field_spec(0, Some(field_spec(OTHER_TASKS, CODE, 0)));
        step.set_text(0, Some(text));
        step.set_flag(flag::SELECT_ALL, true);
        step
    };
    let commit = |skip: bool| {
        let mut step = without_dialog(75);
        step.set_flag(flag::OPTION, skip);
        step
    };
    let capture = || {
        let mut step = ScriptStep::new(86);
        step.flags |= flag::TURN_ON;
        step
    };
    let enter = || {
        vec![
            capture(),
            go_to_object("\"Other portal\""),
            go_to_portal_row(1),
            go_to_field(OTHER_TASKS, CODE),
        ]
    };
    let hosted = host_with("insert-script-rules", |root| {
        popover_the_portal(root);
        // Code: at most 3 characters (0x200), checked only during data
        // entry.
        fixture::set_field_validation(root, TABLE, CODE, 0x200);
        fixture::set_field_byte_limit(root, TABLE, CODE, 3);
        // Insert, then commit in the same script.
        for (id, name, label, text, skip) in [
            (124, "Insert and skip", "skip", "four", true),
            (125, "Insert and commit", "validated", "five", false),
        ] {
            let mut steps = enter();
            steps.extend([
                insert(text),
                note("$insert", "Get ( LastError )"),
                commit(skip),
                show(&format!(
                    "\"{label} \" & $insert & \":\" & Get ( LastError )"
                )),
            ]);
            add_script(root, &fixture::script(id, name, steps));
        }
        let mut left = enter();
        left.extend([insert("left"), show("\"left \" & Get ( LastError )")]);
        add_script(root, &fixture::script(126, "Insert only", left));
        let replace = vec![
            set_field(OTHER_TASKS, CODE, 0, "\"ok\""),
            show("\"replaced \" & Get ( LastError )"),
        ];
        add_script(root, &fixture::script(128, "Replace", replace));
        let commit = vec![
            capture(),
            commit(false),
            show("\"commit \" & Get ( LastError )"),
        ];
        add_script(root, &fixture::script(127, "Commit", commit));
    });
    let code = |hosted: &hosted::Hosted| {
        stored(hosted, TABLE, &[(CODE, 1)])
            .into_iter()
            .find(|(id, _)| *id == 2)
            .map(|(_, v)| v[0].clone())
    };
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    app.get_by_role_and_label(egui::accesskit::Role::Button, "Notes popover")
        .click();
    wait_for_first_body(&mut app, "first");
    expect(&mut app, "Insert and skip", "skip 0:0");
    assert_eq!(code(&hosted).as_deref(), Some("four"));
    expect(&mut app, "Insert and commit", "validated 0:0");
    assert_eq!(code(&hosted).as_deref(), Some("five"));
    // The user types over the insert left in the editor.
    let editor = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Other tasks::Code")
    };
    // Set Field replaces the insert; the user then pastes the inserted
    // text back over it.
    expect(&mut app, "Insert only", "left 0");
    expect(&mut app, "Replace", "replaced 0");
    common::wait_until(&mut app, "the replacement in the editor", |app| {
        app.state().is_settled()
            && app.query(editor()).and_then(|e| e.value()).as_deref() == Some("ok")
    });
    app.query(editor()).unwrap().focus();
    common::wait_until(&mut app, "focus in the editor", |app| {
        app.state().is_settled() && app.query(editor()).is_some_and(|e| e.is_focused())
    });
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.query(editor()).unwrap().type_text("left");
    app.run_steps(2);
    expect(&mut app, "Commit", "commit 511");
    assert_eq!(code(&hosted).as_deref(), Some("five"));
    // The user types over an insert still in the editor.
    expect(&mut app, "Insert only", "left 0");
    common::wait_until(&mut app, "the insert in the editor", |app| {
        app.state().is_settled()
            && app.query(editor()).and_then(|e| e.value()).as_deref() == Some("left")
    });
    app.query(editor()).unwrap().focus();
    common::wait_until(&mut app, "focus in the editor", |app| {
        app.state().is_settled() && app.query(editor()).is_some_and(|e| e.is_focused())
    });
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.query(editor()).unwrap().type_text("typed");
    app.run_steps(2);
    expect(&mut app, "Commit", "commit 511");
    assert_eq!(code(&hosted).as_deref(), Some("five"));
}

/// A trigger that refuses the user's exit from a portal row's field gives
/// that row's field the focus back, as one of the record's own fields gets
/// it back (#1050): the click into Code is cancelled, and the row keeps
/// what was typed. A keyboard commit refused by OnObjectExit does the
/// same, keeping the row uncommitted (#1070), as does a refused
/// activation of another row through AccessKit.
#[test]
fn a_refused_exit_gives_a_portal_rows_field_the_focus_back() {
    for (event, row_click) in [
        (TriggerEvent::ObjectSave, false),
        (TriggerEvent::ObjectExit, false),
        (TriggerEvent::ObjectExit, true),
    ] {
        let hosted = host_with("refused-exit-focus", |root| {
            add_object_triggers(root, PORTAL_BODY, &[(event, COMMIT_VETO)]);
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();
        select_first_body(&mut app, "first");
        app.query_all(body_editor()).next().unwrap().type_text("x");
        let started = app.state().scripts_started().len();
        if row_click {
            app.get_by_label("Portal Row 2").click_accesskit();
        } else if event == TriggerEvent::ObjectExit {
            common::save_record(&mut app);
        } else {
            common::text_field(&app, "Code").focus();
        }
        common::wait_until(&mut app, "row 1's editor focused again", |app| {
            app.state().scripts_started().len() > started
                && idle(app)
                && app
                    .query_all(body_editor())
                    .next()
                    .is_some_and(|editor| editor.accesskit_node().is_focused())
        });
        assert!(!common::text_field(&app, "Code").is_focused());
        let value = app
            .query_all(body_editor())
            .next()
            .unwrap()
            .accesskit_node()
            .value();
        assert_eq!(value.as_deref(), Some("x"));
        assert!(common::unsaved(&app));
        assert_eq!(
            stored(&hosted, NOTES, &[(BODY, 1)])
                .into_iter()
                .find(|(id, _)| *id == 2)
                .unwrap()
                .1,
            ["first"],
            "a refused exit must not commit the typed row"
        );
    }
}

/// Tab must not start another exit when a script asks for one of the
/// two fields. Only an approved move into the next column runs its enter.
#[test]
fn a_portal_tab_runs_only_the_triggers_for_the_move() {
    for (request, approve) in [
        (None, false),
        (Some(PORTAL_EXTRA), false),
        (Some(PORTAL_BODY), false),
        (Some(PORTAL_EXTRA), true),
        (Some(PORTAL_BODY), true),
    ] {
        let redirect = request == Some(PORTAL_EXTRA);
        let hosted = host_with("tab-refused", |root| {
            let mut steps = Vec::new();
            if redirect {
                steps.push(go_to_object("\"Note extra\""));
            } else if request == Some(PORTAL_BODY) {
                let mut select = go_to_field(NOTES_OCCURRENCE, BODY);
                select.set_flag(flag::SELECT_ALL, true);
                steps.push(select);
            }
            steps.push(fixture::exit_with(if approve { "1" } else { "0" }));
            add_script(root, &hidden(fixture::script(90, "Check Tab", steps)));
            add_object_triggers(root, PORTAL_BODY, &[(TriggerEvent::ObjectExit, 90)]);
            add_object_triggers(
                root,
                PORTAL_EXTRA,
                &[
                    (TriggerEvent::ObjectEnter, BODY_ENTER),
                    (TriggerEvent::ObjectExit, BODY_ENTER),
                ],
            );
            tab_places(root, &[(PORTAL_BODY, 1), (PORTAL_EXTRA, 2)]);
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        let column =
            |name: &'static str| By::new().role(egui::accesskit::Role::TextInput).label(name);
        let body = "Notes::Body";
        let extra = "Notes::Extra";
        // Before the related records arrive, the empty editor can take
        // focus and then lose it when the saved row replaces it.
        common::wait_until(&mut app, "the first saved portal row", |app| {
            app.state().is_settled()
                && app
                    .query_all(column(body))
                    .next()
                    .and_then(|n| n.value())
                    .as_deref()
                    == Some("first")
        });
        let focused = |app: &common::App, field| {
            app.query_all(column(field))
                .next()
                .is_some_and(|node| node.is_focused())
        };
        app.query_all(column(body)).next().unwrap().focus();
        common::wait_until(&mut app, "focus in the first Body editor", |app| {
            focused(app, body)
        });
        app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        app.run_steps(2);
        let started = app.state().scripts_started().len();
        app.input_mut().events.extend([
            egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("X".into()),
        ]);
        let target = if redirect { extra } else { body };
        let expected: &[&str] = if approve && redirect {
            &["ObjectExit 90", "ObjectEnter 71"]
        } else {
            &["ObjectExit 90"]
        };
        let movement = format!("Tab to {target} (request {request:?}, approve {approve})");
        common::wait_until(&mut app, &movement, |app| {
            let scripts = &app.state().scripts_started()[started..];
            assert!(
                scripts.len() <= expected.len(),
                "{request:?} {approve} {scripts:?}"
            );
            !scripts.is_empty()
                && !app.state().script_running()
                && app.state().is_settled()
                && focused(app, target)
        });
        app.run_steps(4);
        assert_eq!(
            &app.state().scripts_started()[started..],
            expected,
            "{request:?} {approve}"
        );
        let value = |name| {
            app.query_all(column(name))
                .next()
                .unwrap()
                .value()
                .unwrap_or_default()
        };
        if !approve {
            assert_eq!(value(body), if redirect { "first" } else { "X" });
            assert_eq!(value(extra), "");
        }
    }
}

/// A portal field's edit is saved once (#1040): after a step or the user
/// left the field and its OnObjectSave ran, returning to it and leaving it
/// again while it holds the saved value does not run OnObjectSave again; a
/// new value does. A save its OnObjectSave refused saved nothing: leaving
/// the field again runs it again.
#[test]
fn a_saved_portal_field_left_again_is_not_saved_again() {
    let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();
    let type_into_row_1 = |app: &mut common::App| {
        select_first_body(app, "first");
        app.query_all(body_editor()).next().unwrap().type_text("x");
    };

    // A step leaves the field, then returns to it and commits.
    let hosted = host_with("saved-once-by-steps", |root| {
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[
                (TriggerEvent::ObjectModify, LEAVE_AND_RETURN),
                (TriggerEvent::ObjectSave, BODY_SAVE),
            ],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    type_into_row_1(&mut app);
    common::wait_until(&mut app, "the commit", |app| {
        idle(app) && !common::unsaved(app)
    });
    expect(&mut app, "Object triggers", "objects ||[Body:1:x:x]");

    // The user leaves the field, comes back to it unchanged and leaves it
    // again.
    let hosted = host_with("saved-once-by-the-user", |root| {
        add_object_triggers(root, PORTAL_BODY, &[(TriggerEvent::ObjectSave, BODY_SAVE)]);
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    type_into_row_1(&mut app);
    common::text_field(&app, "Code").focus();
    common::wait_until(&mut app, "the first save", idle);
    app.query_all(body_editor()).next().unwrap().focus();
    common::wait_until(&mut app, "row 1's editor again", idle);
    common::text_field(&app, "Code").focus();
    common::wait_until(&mut app, "leaving it again", idle);
    // A new value, though, is saved again.
    app.query_all(body_editor()).next().unwrap().focus();
    common::wait_until(&mut app, "row 1's editor a third time", idle);
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.query_all(body_editor()).next().unwrap().type_text("y");
    common::text_field(&app, "Code").focus();
    common::wait_until(&mut app, "saving the new value", idle);
    expect(
        &mut app,
        "Object triggers",
        "objects ||[Body:1:x:x][Body:1:y:y]",
    );

    // OnObjectSave refuses the step's first save: the commit saves again.
    let hosted = host_with("save-refused-by-steps", |root| {
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[
                (TriggerEvent::ObjectModify, LEAVE_AND_RETURN),
                (TriggerEvent::ObjectSave, SAVE_REFUSED_ONCE),
            ],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    type_into_row_1(&mut app);
    common::wait_until(&mut app, "the commit", |app| {
        idle(app) && !common::unsaved(app)
    });
    expect(
        &mut app,
        "Object triggers",
        "objects ||[Body:1:x:x][Body:1:x:x]",
    );

    // OnObjectSave refuses the user's first exit: leaving again saves.
    let hosted = host_with("save-refused-for-the-user", |root| {
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[(TriggerEvent::ObjectSave, SAVE_REFUSED_ONCE)],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    type_into_row_1(&mut app);
    common::text_field(&app, "Code").focus();
    common::wait_until(&mut app, "the refused save", idle);
    // Back to the row's field, unchanged, and out of it again.
    app.query_all(body_editor()).next().unwrap().focus();
    common::wait_until(&mut app, "row 1's editor again", idle);
    common::text_field(&app, "Code").focus();
    common::wait_until(&mut app, "the second save", idle);
    expect(
        &mut app,
        "Object triggers",
        "objects ||[Body:1:x:x][Body:1:x:x]",
    );
}

/// Delete Record of a record a script made and left uncommitted takes what
/// the window held for it with it (#871): the record shown next keeps its
/// own portal edit and saves it, rather than leaving it to a save that
/// writes only the record's own fields.
#[test]
fn deleting_a_scripts_new_record_leaves_the_next_records_portal_edit_to_save() {
    let hosted = host("worker-new-delete");
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Leave new");
    // The edit counts as unsaved before the new record arrives. Delete
    // Record stays disabled until the window can ask about that record.
    common::wait_until(&mut app, "the script's new record", |app| {
        common::unsaved(app) && app.state().is_settled()
    });
    let new = common::record_number(&app);
    common::click(&mut app, "Delete Record");
    common::wait_for_label(&mut app, "Permanently delete this ENTIRE record?");
    common::click(&mut app, "Delete");
    common::wait_until(&mut app, "the new record deleted", |app| {
        !common::editing(app) && !app.state().script_running() && common::record_number(app) != new
    });
    // "Leave new" went to Portals. No script may run from here on: one
    // would hand the window its state afresh. Back to the first record,
    // whose first portal row is note 2.
    while common::record_number(&app) != "1" {
        common::click(&mut app, "Previous");
        common::wait_until(&mut app, "the previous record", |app| {
            app.state().is_settled()
        });
    }
    retype_first_row(&mut app, "first", "edited");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    common::save_record(&mut app);
    wait_saved(&mut app);
    let note = stored(&hosted, NOTES, &[(BODY, 1)])
        .into_iter()
        .find(|(id, _)| *id == 2)
        .map(|(_, v)| v[0].clone());
    assert_eq!(note.as_deref(), Some("edited"));
}

fn protect_extra_in_browse(root: &mut OwnedNode) {
    // Extra is writable in the table but View Only here in Browse.
    let mut extra = field_object(
        PORTAL_EXTRA,
        NOTES_OCCURRENCE,
        EXTRA,
        rect(0.0, 310.0, 20.0, 390.0),
    );
    let mut behavior = Vec::new();
    uint(1, 0x4, &mut behavior);
    bytes(8, &behavior, &mut extra);
    let setting = field_object(
        TASK_SETTING,
        OCCURRENCE,
        SETTING,
        rect(140.0, 120.0, 160.0, 320.0),
    );
    root.put(
        &[&[4], &[5], &uint_segment(PORTALS), &[7]],
        OwnedNode::leaf(
            Vec::new(),
            portal_store_with(PORTAL_FLAGS | 0x4, 0, extra, setting),
        ),
    );
}

/// Typing into the portal's creation row begins a related record, kept
/// with the record; the save creates it with its match field from the
/// record (#189). Its `Get ( RecordNumber )` auto-entered is its place
/// after the two notes related before (#1038).
#[test]
fn typing_into_the_creation_row_creates_a_related_record() {
    const NUMBER: u64 = 3;
    let hosted = host_with("browse-create", |root| {
        add_script(
            root,
            &fixture::script(
                68,
                "Clicked row",
                vec![show(
                    r#""row " & Get ( ActivePortalRowNumber ) & "|" & Get ( ActiveFieldName ) & "|" & Notes::Body"#,
                )],
            ),
        );
        protect_extra_in_browse(root);
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[(TriggerEvent::ObjectSave, SAVE_REFUSED_ONCE)],
        );
        fixture::add_field(root, NOTES, NUMBER, "Number", 1, 2, 0, 0x8, 0);
        let mut names = fixture::names();
        names.add_field(NOTES, NUMBER, "Number");
        let number = "Get ( RecordNumber )";
        fixture::add_formula(root, &names, (NOTES, NOTES_OCCURRENCE), NUMBER, 5, number);
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    wait_for_first_body(&mut app, "first");
    // "first", "second", then the creation row.
    assert_eq!(app.query_all(body_editor()).count(), 3);
    // Clicking the adjacent field must not let typing edit a saved row
    // or start a draft in the creation row.
    let try_extra = |app: &mut common::App, row| {
        app.query_all(By::new().label("Notes::Extra"))
            .nth(row)
            .unwrap()
            .click();
        app.run_steps(3);
        app.event(egui::Event::Text("x".into()));
        app.run_steps(3);
        assert!(app
            .query_all(By::new().label("Notes::Extra"))
            .all(|node| !node.is_focused()));
    };
    // Selecting a row background can target its record for deletion.
    // A later protected click must not leave that target in place.
    app.get_by_label("Portal Row 1").click_accesskit();
    app.run_steps(2);
    common::click(&mut app, "Delete Record");
    common::wait_for_label(&mut app, "Delete this related record?");
    common::click(&mut app, "Cancel");
    for (row, reading) in [(1, "row 2||second"), (2, "row 3||")] {
        try_extra(&mut app, row);
        assert!(!common::editing(&app));
        common::click(&mut app, "Delete Record");
        common::wait_for_label(&mut app, "Permanently delete this ENTIRE record?");
        common::click(&mut app, "Cancel");
        expect(&mut app, "Clicked row", reading);
    }
    app.query_all(body_editor()).nth(2).unwrap().click();
    app.run_steps(2);
    // One key a frame, as a person types: the row the first key begins
    // appears between them, and keeps every key (#536).
    for key in ["t", "h", "i", "r", "d"] {
        app.input_mut().events.push(egui::Event::Text(key.into()));
        app.run_steps(2);
    }
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    let typed: Vec<String> = app
        .query_all(body_editor())
        .filter_map(|n| n.accesskit_node().value())
        .collect();
    assert!(typed.iter().any(|v| v == "third"), "{typed:?}");
    // The first click tries to leave the new line for a different row.
    // A refused save keeps the editor. The second click is allowed.
    app.query_all(By::new().label("Notes::Extra"))
        .next()
        .unwrap()
        .click();
    common::wait_until(&mut app, "refused exit from the new line", |app| {
        !app.state().script_running()
            && app.state().is_settled()
            && app
                .query_all(body_editor())
                .nth(2)
                .is_some_and(|f| f.is_focused())
    });
    app.query_all(By::new().label("Notes::Extra"))
        .nth(2)
        .unwrap()
        .click();
    common::wait_until(&mut app, "allowed exit from the new line", |app| {
        !app.state().script_running()
            && app.state().is_settled()
            && app.query_all(body_editor()).all(|f| !f.is_focused())
    });
    app.run_steps(3);
    assert!(common::unsaved(&app));
    expect(&mut app, "Clicked row", "row 3||third");
    // The third row now has an unsaved record. Extra is still View Only.
    try_extra(&mut app, 2);
    common::save_record(&mut app);
    wait_saved(&mut app);
    let notes = stored(
        &hosted,
        NOTES,
        &[(BODY, 1), (TASK, 1), (NUMBER, 1), (extra_raw(), 1)],
    );
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec![
            "third".to_owned(),
            "Write tests".to_owned(),
            "3".to_owned(),
            String::new()
        ])
    );
    common::wait_until(&mut app, "the created row", |app| {
        app.query_all(body_editor())
            .filter_map(|n| n.accesskit_node().value())
            .any(|v| v == "third")
    });
}

/// The OnObjectSave script of an ordinary commit (a click on the layout's
/// background) reads a row begun in the portal's creation row with what
/// its rules enter, as FileMaker Pro 26.0.3's did (#1047): Notes::Number
/// auto-enters `"n-" & Notes::Body`, which the provider previews before the
/// script runs, and the commit stores the value the script read. A save
/// the script refused leaves the preview for the next commit, computed
/// again over the row's new text.
#[test]
fn an_ordinary_commits_save_trigger_reads_a_new_rows_auto_entry() {
    const NUMBER: u64 = 3;
    let numbered = |tag: &str, save: u64| {
        host_with(tag, |root| {
            fixture::add_field(root, NOTES, NUMBER, "Number", 1, 1, 0, 0x8, 0);
            let mut names = fixture::names();
            names.add_field(NOTES, NUMBER, "Number");
            let entered = "\"n-\" & Notes::Body";
            fixture::add_formula(root, &names, (NOTES, NOTES_OCCURRENCE), NUMBER, 5, entered);
            add_object_triggers(root, PORTAL_BODY, &[(TriggerEvent::ObjectSave, save)]);
        })
    };
    let hosted = numbered("begun-autoentry", SAVE_NUMBER);
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let body = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Body")
    };
    let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();
    // "first", "second", then the creation row.
    common::wait_until(&mut app, "the portal rows", |app| {
        app.query_all(body()).count() == 3
    });
    app.query_all(body()).nth(2).unwrap().focus();
    common::wait_until(&mut app, "the creation row's editor", idle);
    app.query_all(body()).nth(2).unwrap().type_text("third");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    common::click_portal_background(&mut app);
    common::wait_until(&mut app, "the commit", |app| {
        idle(app) && !common::unsaved(app)
    });
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1), (NUMBER, 1)]);
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec![
            "third".to_owned(),
            "Write tests".to_owned(),
            "n-third".to_owned()
        ])
    );
    expect(
        &mut app,
        "Object triggers",
        "objects ||[Body:3:third:n-third]",
    );

    // Refused, edited, committed again.
    let hosted = numbered("begun-autoentry-refused", SAVE_NUMBER_REFUSED_ONCE);
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::wait_until(&mut app, "the portal rows", |app| {
        app.query_all(body()).count() == 3
    });
    app.query_all(body()).nth(2).unwrap().focus();
    common::wait_until(&mut app, "the creation row's editor", idle);
    app.query_all(body()).nth(2).unwrap().type_text("third");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    common::click_portal_background(&mut app);
    common::wait_until(&mut app, "the refused save", |app| {
        idle(app)
            && app
                .query_all(body())
                .nth(2)
                .is_some_and(|editor| editor.accesskit_node().is_focused())
    });
    assert!(common::unsaved(&app));
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.query_all(body()).nth(2).unwrap().type_text("fourth");
    common::click_portal_background(&mut app);
    common::wait_until(&mut app, "the commit", |app| {
        idle(app) && !common::unsaved(app)
    });
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (NUMBER, 1)]);
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec!["fourth".to_owned(), "n-fourth".to_owned()])
    );
    expect(
        &mut app,
        "Object triggers",
        "objects ||[Body:3:third:n-third][Body:3:fourth:n-fourth]",
    );
}

/// A new row's preview reads the window's records as the window holds them
/// (#1063): Notes::Number auto-enters `"c-" & Tasks::Code`, read through the
/// relationship from the row to its parent, whose Code the user typed and
/// has not saved. The commit's OnObjectSave script reads it, and the commit
/// stores it.
#[test]
fn a_new_rows_preview_reads_its_parents_unsaved_value() {
    const NUMBER: u64 = 3;
    let hosted = host_with("begun-pending-parent", |root| {
        fixture::add_field(root, NOTES, NUMBER, "Number", 1, 1, 0, 0x8, 0);
        let mut names = fixture::names();
        names.add_field(NOTES, NUMBER, "Number");
        let entered = "\"c-\" & Tasks::Code";
        fixture::add_formula(root, &names, (NOTES, NOTES_OCCURRENCE), NUMBER, 5, entered);
        add_object_triggers(
            root,
            PORTAL_BODY,
            &[(TriggerEvent::ObjectSave, SAVE_NUMBER)],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let body = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Body")
    };
    let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();
    common::wait_until(&mut app, "the portal rows", |app| {
        app.query_all(body()).count() == 3
    });
    common::text_field(&app, "Code").focus();
    common::wait_until(&mut app, "Code's editor", idle);
    common::text_field(&app, "Code").type_text("ab");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    // "first", "second", then the creation row.
    app.query_all(body()).nth(2).unwrap().focus();
    common::wait_until(&mut app, "the creation row's editor", idle);
    app.query_all(body()).nth(2).unwrap().type_text("third");
    common::click_portal_background(&mut app);
    common::wait_until(&mut app, "the commit", |app| {
        idle(app) && !common::unsaved(app)
    });
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (NUMBER, 1)]);
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec!["third".to_owned(), "c-ab".to_owned()])
    );
    expect(&mut app, "Object triggers", "objects ||[Body:3:third:c-ab]");
}

/// A click on the layout's background after typing into a field commits
/// the record once the field's exit triggers let the click go on (#1066):
/// the portal row's OnObjectSave runs, then the new related record is
/// stored. Keyboard Commit does the same (#1070): Save/Exit/Commit is
/// visible before another interaction, with no field editor focused.
/// Global Setting is the trace; the marker scripts explicitly return True.
#[test]
fn a_background_click_commits_after_the_fields_exit_triggers() {
    let body = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Body")
    };
    let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();
    for keys in [false, true] {
        let tag = if keys {
            "keyboard-commit"
        } else {
            "background-commit"
        };
        let hosted = host_with(tag, |root| {
            // Keep the existing row-context checks, and append a visible
            // trace without clicking a diagnostic script after committing.
            for (id, marker) in [(BODY_SAVE, "S"), (BODY_ENTER, "E")] {
                let mut script = scripts().into_iter().find(|s| s.id == id).unwrap();
                script.steps.push(set_field(
                    OCCURRENCE,
                    SETTING,
                    0,
                    &format!("Setting & \"|{marker}\""),
                ));
                script.steps.push(fixture::exit_with("True"));
                add_script(
                    root,
                    &hidden(fixture::script(id, &script.name, script.steps)),
                );
            }
            add_script(
                root,
                &fixture::script(
                    COUNT,
                    "Trace commit",
                    vec![
                        set_field(
                            OCCURRENCE,
                            SETTING,
                            0,
                            "Setting & \"|C\" & Get ( ActivePortalRowNumber )",
                        ),
                        fixture::exit_with("True"),
                    ],
                ),
            );
            add_layout_trigger_script(root, TriggerEvent::RecordCommit, COUNT, "commit");
            add_object_triggers(
                root,
                PORTAL_BODY,
                &[
                    (TriggerEvent::ObjectSave, BODY_SAVE),
                    (TriggerEvent::ObjectExit, BODY_ENTER),
                ],
            );
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        // "first", "second", then the creation row.
        common::wait_until(&mut app, "the portal rows", |app| {
            app.query_all(body()).count() == 3
        });
        app.query_all(body()).nth(2).unwrap().focus();
        common::wait_until(&mut app, "the creation row's editor", idle);
        app.query_all(body()).nth(2).unwrap().type_text("third");
        common::wait_until(&mut app, "unsaved record changes", common::unsaved);
        let artifact = |app: &mut common::App, stage: &str| {
            if let Some(dir) = std::env::var_os("OM_COMMIT_ARTIFACT_DIR") {
                let dir = std::path::PathBuf::from(dir);
                std::fs::create_dir_all(&dir).unwrap();
                app.render()
                    .unwrap()
                    .save(dir.join(format!("{tag}-{stage}.png")))
                    .unwrap();
            }
        };
        artifact(&mut app, "before");
        if keys {
            common::save_record(&mut app);
        } else {
            common::click_portal_background(&mut app);
        }
        common::wait_until(&mut app, &format!("{tag} commit"), |app| {
            assert!(
                app.state().error().is_none(),
                "{tag}: {:?}",
                app.state().error()
            );
            idle(app) && !common::unsaved(app)
        });
        // Inspect the first settled result, before any subsequent click,
        // menu, navigation or dialog can supply a missing exit trigger.
        assert_eq!(
            common::text_field(&app, "Setting")
                .accesskit_node()
                .value()
                .as_deref(),
            Some("|S|E|C0"),
            "{tag}: first settled trace"
        );
        assert!(
            app.query_all(By::new().role(egui::accesskit::Role::TextInput))
                .all(|editor| !editor.accesskit_node().is_focused()),
            "{tag}: commit leaves the field"
        );
        artifact(&mut app, "after");
        let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
        assert_eq!(
            notes.last().map(|(_, v)| v.clone()),
            Some(vec!["third".to_owned(), "Write tests".to_owned()]),
            "{tag}"
        );
        expect(
            &mut app,
            "Object triggers",
            "objects [Body:3:third]||[Body:3:third:third]",
        );
    }
}

/// The save of a row begun in the portal, lost on its way (#152). The
/// host drops the connection at the request named.
/// - Lost at op71, before any record data went, the row is kept as typed
///   and the reconnect opens the file again with the row on screen, to
///   save, and no word of a save on its way. The host has no such record.
/// - Lost at op70, after the upload, whether the host has the row cannot be
///   told, and the reconnect is refused.
/// - A new parent the user made, with a row begun, lost at the save's op71:
///   the reconnect holds the parent again under a new id, its serial
///   number as New Record gave it, and one save stores both once (#152).
///   When the host refuses that op71, the window keeps the record as it
///   was, frozen, until Try Again makes it.
#[cfg(debug_assertions)]
#[test]
fn a_row_begun_and_lost_before_its_data_went_is_kept_for_the_reconnect() {
    use om_protocol::Opcode;
    let body = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Body")
    };
    let shown = |app: &common::App| {
        app.query_all(body())
            .filter_map(|n| n.accesskit_node().value())
            .any(|v| v == "third")
    };
    for (lost_at, kept) in [
        (Opcode::HostCreateRecord, true),
        (Opcode::HostCommit, false),
    ] {
        let tag = format!("lost-begun-{}", lost_at as u8);
        let hosted = host_configured(
            &tag,
            |_| {},
            |server| server.panicking_on(lost_at as u8, false),
        );
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        // The Portals layout's portal has read its records: its rows and
        // their editors are the ones the records show (#1113).
        common::wait_until(&mut app, "the portal's records", |app| {
            app.state().is_settled()
        });
        // "first", "second", then the creation row.
        app.query_all(body()).nth(2).unwrap().focus();
        app.run_steps(2);
        app.input_mut()
            .events
            .push(egui::Event::Text("third".into()));
        app.run_steps(2);
        common::wait_until(&mut app, "unsaved record changes", common::unsaved);
        common::save_record(&mut app);
        common::wait_until(&mut app, "the lost connection", |app| {
            app.state().connection_lost().is_some() && !app.state().script_running()
        });
        app.get_by_role_and_label(egui::accesskit::Role::Button, "Reconnect…")
            .click();
        common::wait_until(&mut app, "the reconnect dialog", |app| {
            common::find_text_field(app, "Password").is_some()
        });
        common::fill(&mut app, "Password", PASSWORD);
        app.get_by_role_and_label(egui::accesskit::Role::Button, "Reconnect")
            .click();
        if kept {
            common::wait_until(&mut app, "the file open again", |app| {
                app.state().connection_lost().is_none() && shown(app)
            });
            assert!(
                app.query_by_label_contains("on its way").is_none(),
                "nothing says the save may have reached the host"
            );
            assert!(common::unsaved(&app), "the begun row is still to save");
            let notes = stored(&hosted, NOTES, &[(BODY, 1)]);
            assert!(
                notes.iter().all(|(_, v)| v[0] != "third"),
                "the host has no such record: {notes:?}"
            );
        } else {
            common::wait_until(&mut app, "the refusal", |app| {
                app.query_by_label_contains("related records").is_some()
            });
            assert!(app.state().connection_lost().is_some());
            assert!(shown(&app), "the row stays on screen");
        }
    }

    // A new parent the user made and typed, with a row begun, lost at the
    // save's op71 (New Record's own went through): nothing reached the
    // host, so the reconnect holds the parent again under a new id, with
    // the serial number New Record gave it (Count, auto-entered), and one
    // save stores it and the row once. With `refused`, the host refuses
    // the reconnect's op71 once: the window keeps the record as it was,
    // frozen, the host has none of it, and Try Again makes it.
    /// Notes::Serial, auto-entered (the new-parent cases' hosts).
    const ROW_SERIAL: u64 = 9;
    for refused in [false, true] {
        let hosted = host_configured(
            if refused {
                "lost-new-parent-refused"
            } else {
                "lost-new-parent"
            },
            |root| {
                fixture::set_field_options(root, TABLE, fixture::COUNT, 0x2);
                fixture::set_field_serial_increment(root, TABLE, fixture::COUNT, 5);
                // The portal's records take a serial number too, which the
                // begun row's preview issues before the loss: the save's
                // OnObjectSave reads the row as previewed (#1047).
                fixture::add_field(root, NOTES, ROW_SERIAL, "Serial", 1, 2, 0, 0x2, 0);
                fixture::set_field_serial_increment(root, NOTES, ROW_SERIAL, 5);
                add_object_triggers(root, PORTAL_BODY, &[(TriggerEvent::ObjectSave, BODY_SAVE)]);
            },
            |server| {
                let server = server.panicking_on_after(Opcode::HostCreateRecord as u8, 1);
                if refused {
                    server.refusing_create_after(1)
                } else {
                    server
                }
            },
        );
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        let idle = |app: &common::App| !app.state().script_running() && app.state().is_settled();
        app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::N);
        common::wait_until(&mut app, "the new record", idle);
        common::wait_until(&mut app, "the new record's fields", |app| {
            common::find_text_field(app, "Name").is_some()
        });
        common::fill(&mut app, "Name", "Fresh");
        app.query_all(body()).last().unwrap().focus();
        app.run_steps(2);
        app.input_mut()
            .events
            .push(egui::Event::Text("third".into()));
        app.run_steps(2);
        common::wait_until(&mut app, "unsaved record changes", common::unsaved);
        // Saved by a click on the layout: the row's OnObjectSave previews
        // it, which issues its serial number, before the commit is lost.
        common::click_portal_background(&mut app);
        common::wait_until(&mut app, "the lost connection", |app| {
            app.state().connection_lost().is_some() && !app.state().script_running()
        });
        // Another client makes a record meanwhile: the parent's new id
        // comes after it, and the window finds the parent there.
        if !refused {
            let mut other = hosted.opened();
            let name = [("Name".to_owned(), Some("Elsewhere".to_owned()))]
                .into_iter()
                .collect();
            other.create_record(fixture::LAYOUT as u32, name).unwrap();
            other.close();
        }
        // A calculation's read on the lost connection is told in an alert.
        if app.state().error().is_some() {
            common::click(&mut app, "OK");
        }
        app.get_by_role_and_label(egui::accesskit::Role::Button, "Reconnect…")
            .click();
        common::wait_until(&mut app, "the reconnect dialog", |app| {
            common::find_text_field(app, "Password").is_some()
        });
        common::fill(&mut app, "Password", PASSWORD);
        app.get_by_role_and_label(egui::accesskit::Role::Button, "Reconnect")
            .click();
        let fresh_editable = |app: &common::App| {
            common::find_text_field(app, "Name")
                .and_then(|f| f.value())
                .as_deref()
                == Some("Fresh")
        };
        let host_has_fresh = || {
            stored(&hosted, TABLE, &[(NAME, 1)])
                .iter()
                .any(|(_, v)| v[0] == "Fresh")
        };
        if refused {
            common::wait_until(&mut app, "the failure kept", |app| {
                app.state().connection_lost().is_none()
                    && app
                        .query_by_label_contains("could not be made again on the new connection")
                        .is_some()
            });
            common::wait_until(&mut app, "the kept values", |app| {
                app.query_by_label("Fresh").is_some()
            });
            assert!(!fresh_editable(&app), "frozen");
            assert!(!host_has_fresh(), "the host has none of it");
            common::click(&mut app, "Try Again");
            common::wait_until(&mut app, "the record made again", |app| {
                idle(app)
                    && app
                        .query_by_label_contains("could not be made again")
                        .is_none()
                    && fresh_editable(app)
            });
        } else {
            // The reconnected bar says so; dismissed, the record is still
            // to save.
            common::wait_until(&mut app, "the file open again", |app| {
                app.state().connection_lost().is_none() && shown(app)
            });
            assert!(
                app.query_by_label_contains("made again on the new connection")
                    .is_some(),
                "the window says the record was made again"
            );
            common::wait_until(&mut app, "the typed parent", fresh_editable);
            app.get_by_role_and_label(egui::accesskit::Role::Button, "OK")
                .click();
            app.run_steps(2);
        }
        assert!(common::unsaved(&app), "the new record is still to save");
        assert!(!host_has_fresh(), "the host has none of it yet");
        common::save_record(&mut app);
        common::wait_until(&mut app, "the save", |app| {
            idle(app) && !common::unsaved(app)
        });
        assert!(app.state().error().is_none(), "{:?}", app.state().error());
        let tasks = stored(&hosted, TABLE, &[(NAME, 1), (fixture::COUNT, 1)]);
        let fresh: Vec<_> = tasks.iter().filter(|(_, v)| v[0] == "Fresh").collect();
        assert_eq!(fresh.len(), 1, "the parent once: {tasks:?}");
        assert_eq!(fresh[0].1[1], "1", "the serial number New Record gave it");
        if !refused {
            let elsewhere: Vec<_> = tasks.iter().filter(|(_, v)| v[0] == "Elsewhere").collect();
            assert_eq!(elsewhere.len(), 1, "the other client's record: {tasks:?}");
            assert_ne!(elsewhere[0].0, fresh[0].0, "a record of its own");
        }
        let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1), (ROW_SERIAL, 1)]);
        let rows: Vec<_> = notes.iter().filter(|(_, v)| v[0] == "third").collect();
        assert_eq!(rows.len(), 1, "the row once: {notes:?}");
        assert_eq!(rows[0].1[1], "Fresh", "the row is the parent's");
        // The serial number its preview issued before the loss, not a
        // second one (6).
        assert_eq!(rows[0].1[2], "1", "the row's serial number: {notes:?}");
    }
}

/// The Portals layout, its objects given places in the tab order: Task
/// name 1, the portal's Body 2, Code 3, Setting 4.
fn portals_with_tab_order(tag: &str, triggers: &[(TriggerEvent, u64)]) -> common::App {
    let hosted = host_with(tag, |root| {
        if !triggers.is_empty() {
            add_object_triggers(root, PORTAL_BODY, triggers);
        }
        set_portal_tab_order(root);
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    // The script has ended, but on a loaded machine the layout may still
    // be reading its record, and the portal its rows ("first", "second",
    // then the creation row), which the tests count and Tab through.
    common::wait_until(&mut app, "the portal's records", |app| {
        app.state().is_settled()
    });
    app
}

fn set_portal_tab_order(root: &mut OwnedNode) {
    tab_places(
        root,
        &[
            (TASK_NAME, 1),
            (PORTAL_BODY, 2),
            (TASK_CODE, 3),
            (TASK_SETTING, 4),
        ],
    );
}

fn tab_places(root: &mut OwnedNode, places: &[(u64, u16)]) {
    for &(object, place) in places {
        root.put(
            &[
                &[4],
                &[5],
                &uint_segment(PORTALS),
                &[5],
                &serial::encode(object),
                &[7],
            ],
            OwnedNode::leaf(Vec::new(), place.to_be_bytes().to_vec()),
        );
    }
}

/// Next and Previous follow the selected panel and visit the saved rows
/// and the creation row before leaving the portal (script-runtime.md 13.24).
#[test]
fn scripted_field_moves_skip_back_tabs_and_follow_the_portal_rows() {
    let hosted = host_with("script-tabs", |root| {
        tab_the_portal(root);
        set_portal_tab_order(root);
        let mut steps = vec![
            go_to_field(OCCURRENCE, NAME),
            ScriptStep::new(4),
            note("$path", "Get ( ActiveFieldName )"),
            go_to_field(OCCURRENCE, SETTING),
            ScriptStep::new(5),
            note("$path", r#"$path & "/" & Get ( ActiveFieldName )"#),
            go_to_field(NOTES_OCCURRENCE, BODY),
        ];
        for step in [5, 4, 4, 4, 4, 5] {
            steps.push(ScriptStep::new(step));
            steps.push(note(
                "$path",
                r#"$path & "/" & Get ( ActiveFieldName ) & Get ( ActivePortalRowNumber )"#,
            ));
        }
        steps.push(show(r#""path " & $path"#));
        add_script(root, &fixture::script(64, "Follow fields", steps));
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::wait_until(&mut app, "Code on the default tab", |app| {
        app.state().is_settled() && common::find_text_field(app, "Code").is_some()
    });
    expect(
        &mut app,
        "Follow fields",
        "path Code/Code/Name0/Body1/Body2/Body3/Setting0/Body3",
    );
    common::wait_until(&mut app, "the creation row editor", |app| {
        app.query_all(
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Notes::Body"),
        )
        .nth(2)
        .is_some_and(|node| node.is_focused())
    });
}

/// A Tab pressed in the very frame after a portal row's field took the
/// focus starts from that field: with a key typed after it, from the first
/// row the second Tab goes on to the creation row, which the key begins,
/// and no row in between gets it (#859).
#[test]
fn a_tab_right_after_entering_a_row_starts_from_that_row() {
    let mut app = portals_with_tab_order("tab-twice", &[]);
    let body = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Body")
    };
    let focused_top = |app: &common::App| {
        app.query_all(body())
            .find(|node| node.is_focused())
            .map(|node| node.rect().min.y)
    };
    let tops = |app: &common::App| -> Vec<f32> {
        app.query_all(body())
            .map(|node| node.rect().min.y)
            .collect()
    };
    app.query_all(body()).next().unwrap().focus();
    app.run_steps(2);
    let tab = egui::Event::Key {
        key: egui::Key::Tab,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    app.event(tab.clone());
    // One frame at a time, until the second row has the focus.
    let second = tops(&app)[1];
    for _ in 0..20 {
        app.step();
        if focused_top(&app) == Some(second) {
            break;
        }
    }
    assert_eq!(focused_top(&app), Some(second));
    app.event(tab);
    app.event(egui::Event::Text("X".into()));
    app.run_steps(10);
    common::wait_until(&mut app, "the row the key begins", |app| {
        app.state().is_settled()
    });
    let typed: Vec<String> = app
        .query_all(body())
        .filter_map(|node| node.accesskit_node().value())
        .collect();
    assert_eq!(typed[..2], ["first", "second"], "{typed:?}");
    assert!(typed[2..].iter().any(|v| v == "X"), "{typed:?}");
}

/// Put Body and Extra in separate one-row portals. Tab leaves the
/// second record of the first portal for the first record of the next.
fn separate_portals(root: &mut OwnedNode) {
    let mut store = Vec::new();
    for (id, child, field, top, initial) in [
        (PORTAL, PORTAL_BODY, BODY, 20., 2),
        (8, PORTAL_EXTRA, EXTRA, 90., 1),
    ] {
        let bounds = rect(top, 10., top + 30., 410.);
        let portal = portal_with_children(id, NOTES_OCCURRENCE, 0, (1, initial), bounds, &[child]);
        uint(1, id, &mut store);
        bytes(2, &portal, &mut store);
        let editor = field_object(child, NOTES_OCCURRENCE, field, rect(0., 0., 20., 300.));
        bytes(2, &editor, &mut store);
    }
    root.put(
        &[&[4], &[5], &uint_segment(PORTALS), &[7]],
        OwnedNode::leaf(Vec::new(), store),
    );
}

/// A key sent with Tab follows the exit decision, even when the next
/// editor has no enter script or the exit reads the portal again.
#[test]
fn typing_through_a_portal_exit_reaches_the_next_editor() {
    for (separate, approve, enter) in [
        (false, true, true),
        (true, true, true),
        (true, false, true),
        (true, false, false),
    ] {
        let hosted = host_with("tab-columns", |root| {
            if separate {
                separate_portals(root);
            }
            let exit = if approve { BODY_ENTER } else { COMMIT_VETO };
            add_object_triggers(root, PORTAL_BODY, &[(TriggerEvent::ObjectExit, exit)]);
            let mut triggers = vec![(TriggerEvent::ObjectExit, BODY_ENTER)];
            if enter {
                triggers.push((TriggerEvent::ObjectEnter, BODY_ENTER));
            }
            add_object_triggers(root, PORTAL_EXTRA, &triggers);
            tab_places(root, &[(PORTAL_BODY, 1), (PORTAL_EXTRA, 2)]);
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        let body = if separate { "second" } else { "first" };
        select_first_body(&mut app, body);
        app.run_steps(2);
        let started = app.state().scripts_started().len();
        let extra = By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Extra");
        app.input_mut().events.extend([
            egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("X".into()),
        ]);
        let target = if approve {
            extra.clone()
        } else {
            body_editor()
        };
        common::wait_until(&mut app, "typing after Tab", |app| {
            if !approve {
                if let Some(node) = app.query_all(extra.clone()).next() {
                    assert_eq!(node.value().as_deref(), Some(""));
                }
            }
            app.state().is_settled()
                && app
                    .query_all(target.clone())
                    .next()
                    .is_some_and(|node| node.is_focused() && node.value().as_deref() == Some("X"))
        });
        if !approve {
            // Extra never took focus. None of its triggers should run.
            assert_eq!(
                &app.state().scripts_started()[started..],
                [format!("ObjectExit {COMMIT_VETO}")]
            );
            continue;
        }
        assert_eq!(
            app.query_all(body_editor())
                .next()
                .unwrap()
                .value()
                .as_deref(),
            Some(body)
        );
        // Opening the Scripts menu leaves Extra with the typed value.
        let trace = if separate {
            "objects [Body:2:second][Extra:1:][Extra:1:X]||"
        } else {
            "objects [Body:1:first][Extra:1:][Extra:1:X]||"
        };
        expect(&mut app, "Object triggers", trace);
    }
}

/// Type through two more rows while the first one's OnObjectEnter runs.
/// Losing either Shift-Tab would put the edit on a different record.
#[test]
fn shift_tab_waits_for_the_portal_fields_enter_trigger() {
    let back = egui::Event::Key {
        key: egui::Key::Tab,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::SHIFT,
    };
    for together in [false, true] {
        let mut triggers = vec![(TriggerEvent::ObjectEnter, BODY_ENTER)];
        if together {
            // Each move between rows queues the enter behind an exit.
            triggers.push((TriggerEvent::ObjectExit, BODY_ENTER));
        }
        let mut app = portals_with_tab_order("tab-enter", &triggers);
        common::text_field(&app, "Code").focus();
        app.run_steps(2);
        if together {
            // All three key presses arrive before any trigger starts.
            app.input_mut().events.push(back.clone());
        } else {
            // Send the remaining keys in the pass right after entry.
            app.event(back.clone());
            for _ in 0..20 {
                app.step();
                if app.state().script_running() {
                    break;
                }
            }
            assert!(
                app.state().script_running(),
                "the creation row's OnObjectEnter"
            );
        }
        let edit = if together {
            egui::Event::Paste("X".into())
        } else {
            egui::Event::Text("X".into())
        };
        app.input_mut()
            .events
            .extend([back.clone(), back.clone(), edit]);
        common::wait_until(&mut app, "typing in the first row", |app| {
            let mut rows = app.query_all(
                By::new()
                    .role(egui::accesskit::Role::TextInput)
                    .label("Notes::Body"),
            );
            rows.next()
                .is_some_and(|row| row.value().as_deref() == Some("firstX"))
                && rows
                    .next()
                    .is_some_and(|row| row.value().as_deref() == Some("second"))
        });
    }
}

/// Tab goes through a portal row by row, at the portal's place in the
/// layout's tab order, the creation row included, then on to the next
/// field (#859), as FileMaker Pro 26.0.3 goes through the Tasks starter's
/// attachment portal (Pro also stops on the row's buttons, #856). The key
/// typed with a Tab goes to the field entered, after its text.
#[test]
fn tab_goes_through_a_portal_row_by_row() {
    let mut app = portals_with_tab_order("tab-rows", &[]);
    let field = |label: &'static str| {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label(label)
    };
    // The focused field: its label, and which of the fields of that label
    // it is from the top (the portal's rows: "first", "second", then the
    // creation row).
    let focused = |app: &common::App| {
        app.query_all(By::new().role(egui::accesskit::Role::TextInput))
            .find(|node| node.is_focused())
            .and_then(|node| {
                let label = node.accesskit_node().label()?;
                let top = node.rect().min.y;
                if label != "Notes::Body" {
                    return Some((label, 0));
                }
                let row = app
                    .query_all(field("Notes::Body"))
                    .filter(|other| other.rect().min.y < top)
                    .count();
                Some((label, row))
            })
    };
    // Tab (Shift-Tab with `modifiers`), and the field it moved the focus to.
    // A Tab into a portal row gives the row's field the focus only in a
    // frame that draws the row from a fresh read of the portal
    // (`DocumentState::tab_goal`): while the portal is read again, that
    // takes as many frames as the host takes to answer.
    let press = |app: &mut common::App, modifiers: egui::Modifiers, typed: &str| {
        let from = focused(app);
        app.event(egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        });
        if !typed.is_empty() {
            app.event(egui::Event::Text(typed.to_owned()));
        }
        common::wait_until(app, "the Tab to move the focus", |app| {
            let to = focused(app);
            to.is_some() && to != from
        });
        focused(app)
    };
    let tab = |app: &mut common::App, typed: &str| press(app, egui::Modifiers::NONE, typed);
    app.query_all(field("Notes::Body")).next().unwrap().focus();
    app.run_steps(2);
    let at = |label: &str, row: usize| Some((label.to_owned(), row));
    assert_eq!(focused(&app), at("Notes::Body", 0));
    assert_eq!(tab(&mut app, "Q"), at("Notes::Body", 1));
    let bodies = |app: &common::App| -> Vec<String> {
        app.query_all(field("Notes::Body"))
            .filter_map(|node| node.accesskit_node().value())
            .collect()
    };
    assert_eq!(bodies(&app)[1], "secondQ", "after the row's text");
    assert_eq!(tab(&mut app, ""), at("Notes::Body", 2), "the creation row");
    assert_eq!(tab(&mut app, ""), at("Code", 0));
    // Shift-Tab goes back the same way, as FileMaker Pro 26.0.3 does (#848).
    assert_eq!(
        press(&mut app, egui::Modifiers::SHIFT, ""),
        at("Notes::Body", 2)
    );
    // Typing into the creation row begins a record and the portal is read
    // again; the Tab and key typed at once wait for the field they go to,
    // and are not lost.
    app.event(egui::Event::Text("N".into()));
    app.run_steps(2);
    let entered = tab(&mut app, "Z");
    common::wait_until(&mut app, "the portal read again", |app| {
        app.state().is_settled()
    });
    let code = common::text_field(&app, "Code").value().unwrap_or_default();
    let typed = bodies(&app);
    assert!(typed.iter().any(|v| v == "N"), "{typed:?}");
    assert!(
        typed.iter().any(|v| v == "Z") || code == "Z",
        "Z went to {entered:?}: bodies {typed:?}, Code {code:?}"
    );
}

/// A script that goes into the field of a portal's last row, as the
/// starter solutions' add buttons do (Go to Object, Go to Portal Row
/// [Last], Go to Field), leaves the keyboard in the creation row's editor:
/// typing begins a related record, which the save creates (#536).
#[test]
fn a_script_into_the_creation_row_gives_its_field_the_keyboard() {
    let hosted = host("add-note");
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    run_without_dialog(&mut app, "Add note");
    app.run_steps(3);
    let body = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Body")
    };
    // "first", "second", then the creation row.
    assert!(app.query_all(body()).nth(2).unwrap().is_focused());
    // Body takes at most 10 characters.
    app.event(egui::Event::Text("via button".into()));
    app.run_steps(3);
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    common::save_record(&mut app);
    wait_saved(&mut app);
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec!["via button".to_owned(), "Write tests".to_owned()])
    );
}

/// A paused edit must reach the script's next commit, or the user's
/// own save if Cancel or Esc stops the script before it commits.
#[test]
fn a_pause_keeps_typing_in_a_new_portal_row() {
    enum End {
        Timer,
        CancelAndResume,
        Stop,
    }
    // The `Timer` cases' pause runs in real time from when the worker
    // begins it, and the edit must reach the editor before it runs out:
    // keys typed after it go in after the script's commit. On a loaded
    // machine the frames that type it took over 2 seconds
    // ([#2185](https://github.com/OpenMaker-Dev/openmaker/issues/2185));
    // 10 seconds leaves room, and the test's 30-second waits outlast it.
    for (tag, prefill, end) in [
        ("pause-stop", true, End::Stop),
        ("pause-escape", false, End::Stop),
        ("pause-cancel", true, End::CancelAndResume),
        ("pause-prefill", true, End::Timer),
        ("pause-create", false, End::Timer),
    ] {
        let hosted = host_with(tag, |root| {
            if matches!(end, End::Stop) {
                add_object_triggers(root, PORTAL_BODY, &[(TriggerEvent::ObjectSave, BODY_LOG)]);
            }
            let mut pause = ScriptStep::new(62);
            pause.set_calculation(0, Some(&calc("10")));
            let mut commit = ScriptStep::new(75);
            commit.flags |= flag::NO_INTERACT;
            let mut steps = vec![go_to_object(r#""Notes portal""#), go_to_portal_row(2)];
            if prefill {
                // Pause must first reveal what the script did while frozen.
                steps.push(ScriptStep::new(79));
                steps.push(set_field(NOTES_OCCURRENCE, BODY, 0, r#""draft""#));
                let mut zero = ScriptStep::new(62);
                zero.set_calculation(0, Some(&calc("0")));
                steps.push(zero);
            }
            steps.push(go_to_field(NOTES_OCCURRENCE, BODY));
            if matches!(end, End::CancelAndResume) {
                steps.push(ScriptStep::new(85)); // Allow User Abort Off.
            }
            steps.push(ScriptStep::new(62));
            if matches!(end, End::Timer) {
                steps.push(pause);
            }
            steps.push(commit);
            add_script(root, &fixture::script(63, "Pause in note", steps));
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        let before = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
        run_to_pause(&mut app, "Pause in note");
        // Let the portal load during the indefinite pause.
        common::wait_for_label(&mut app, "Script paused");
        let body = || {
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Notes::Body")
        };
        common::wait_until(&mut app, "the new note", |app| {
            app.query_all(body()).nth(2).is_some_and(|n| {
                if prefill {
                    n.accesskit_node().value().as_deref() == Some("draft")
                } else {
                    n.is_focused()
                }
            })
        });
        if matches!(end, End::Timer) {
            common::click(&mut app, "Continue");
            common::wait_for_label(&mut app, "Script paused for 10 seconds");
        }
        app.query_all(body()).nth(2).expect(tag).focus();
        app.run_steps(2);
        app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        app.event(egui::Event::Text("edited".into()));
        app.run_steps(3);
        assert_eq!(
            app.query_all(body())
                .nth(2)
                .expect(tag)
                .accesskit_node()
                .value()
                .as_deref(),
            Some("edited"),
            "{tag}"
        );
        assert!(app.state().script_paused(), "{tag}");
        match end {
            End::Timer => {}
            End::CancelAndResume => common::click(&mut app, "Cancel"),
            End::Stop => {
                if prefill {
                    common::click(&mut app, "Cancel");
                } else {
                    app.key_press(egui::Key::Escape);
                }
                common::wait_until(&mut app, "the script stopped", |app| {
                    !app.state().script_running()
                });
                common::wait_until(&mut app, "the edited note after stopping", |app| {
                    app.query_all(body()).nth(2).is_some_and(|n| {
                        n.is_focused() && n.accesskit_node().value().as_deref() == Some("edited")
                    })
                });
                assert_eq!(
                    stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]),
                    before,
                    "{tag}"
                );
                common::save_record(&mut app);
            }
        }
        wait_saved(&mut app);
        if matches!(end, End::Stop) {
            assert_eq!(
                stored(&hosted, TABLE, &[(fixture::COUNT, 1)])[0].1[0],
                "77",
                "{tag}"
            );
        }
        let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
        assert_eq!(notes.len(), before.len() + 1, "{tag}");
        assert_eq!(
            notes.last().map(|(_, v)| v.clone()),
            Some(vec!["edited".to_owned(), "Write tests".to_owned()]),
            "{tag}"
        );
    }
}

/// Add `script` to the file.
fn add_script(root: &mut OwnedNode, script: &Script) {
    let node = script.encode();
    let id = node.segment.clone();
    root.put(&[&[17], &[5], &id], node);
}

/// A step into a pop-up menu in a portal row gives the menu the keyboard
/// with its list closed, as FileMaker Pro 26 leaves Assets' Used By menu
/// (#866): Go to Object on the field's own name, then Select All (the
/// starter's Go to Entry Field), in the first row when no row is active;
/// the add button's steps (Go to Object, Go to Portal Row [Last], Go to
/// Field) in the creation row.
#[test]
fn a_script_into_a_portal_rows_pop_up_menu_gives_it_the_keyboard() {
    let hosted = host_with("pop-up-focus", |root| {
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), portal_store_shown(PORTAL_FLAGS | 0x4, 2)),
        );
        let steps = vec![go_to_object("\"Note body\""), ScriptStep::new(50)];
        add_script(root, &fixture::script(63, "Enter note body", steps));
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let focused = |app: &common::App| {
        app.query_all(
            By::new()
                .role(egui::accesskit::Role::ComboBox)
                .label("Notes::Body"),
        )
        .position(|menu| menu.is_focused())
    };
    assert_eq!(focused(&app), None);
    // No row is active: Go to Object enters the first row ("first").
    run_without_dialog(&mut app, "Enter note body");
    app.run_steps(3);
    assert_eq!(focused(&app), Some(0));
    assert!(!egui::Popup::is_any_open(&app.ctx));
    run_without_dialog(&mut app, "Add note");
    app.run_steps(3);
    // "first", "second", then the creation row.
    assert_eq!(focused(&app), Some(2));
    assert!(!egui::Popup::is_any_open(&app.ctx));

    // Focusing the first row's menu must not leave the second row
    // selected for deletion behind the first row's highlight.
    app.get_by_label("Portal Row 2").click_accesskit();
    app.run_steps(2);
    app.query_all(
        By::new()
            .role(egui::accesskit::Role::ComboBox)
            .label("Notes::Body"),
    )
    .next()
    .unwrap()
    .focus();
    app.run_steps(3);
    assert_eq!(focused(&app), Some(0));
    common::click(&mut app, "Delete Record");
    common::wait_for_label(&mut app, "Permanently delete this ENTIRE record?");
    common::click(&mut app, "Cancel");
}

/// The tabbed Portals layout's tab control, its first panel (in front at
/// first) and its second, which holds the Notes portal.
const TABS: u64 = 20;
const FIRST_TAB: u64 = 21;
const NOTES_TAB: u64 = 22;

/// Code on the first tab and the Notes portal on the second.
/// Bounds are relative to the object's container.
fn tab_the_portal(root: &mut OwnedNode) {
    let layout = uint_segment(PORTALS);
    let store =
        om_layout::encode::without_objects(&portal_store(PORTAL_FLAGS), &[PORTAL, TASK_CODE])
            .expect("the portal and Code at the top level");
    let mut tab = Vec::new();
    uint(3, 18, &mut tab);
    // Browse opens on Code even though the file was saved on Notes.
    uint(5, FIRST_TAB, &mut tab);
    uint(6, NOTES_TAB, &mut tab);
    let mut control = Vec::new();
    uint(1, 11, &mut control);
    uint(2, TABS, &mut control);
    bytes(4, &rect(42.0, 5.0, 140.0, 420.0), &mut control);
    uint(6, FIRST_TAB, &mut control);
    uint(6, NOTES_TAB, &mut control);
    bytes(13, &tab, &mut control);
    let panel = |id: u64, left: u64, children: &[u64]| {
        let mut tab_panel = Vec::new();
        uint(2, left, &mut tab_panel);
        uint(3, 100, &mut tab_panel);
        let mut panel = Vec::new();
        uint(1, 12, &mut panel);
        uint(2, id, &mut panel);
        bytes(4, &rect(18.0, 0.0, 98.0, 415.0), &mut panel);
        for child in children {
            uint(6, *child, &mut panel);
        }
        bytes(14, &tab_panel, &mut panel);
        panel
    };
    let objects = [
        control,
        panel(FIRST_TAB, 0, &[TASK_CODE]),
        field_object(TASK_CODE, OCCURRENCE, CODE, rect(1.0, 5.0, 21.0, 105.0)),
        panel(NOTES_TAB, 100, &[PORTAL]),
        portal_object(NOTES_OCCURRENCE, PORTAL_FLAGS, rect(1.0, 5.0, 71.0, 405.0)),
    ];
    let store = om_layout::encode::append_to_store(&store, &[TABS], &objects);
    root.put(
        &[&[4], &[5], &layout, &[7]],
        OwnedNode::leaf(Vec::new(), store),
    );
    for (object, name) in [(FIRST_TAB, "First tab"), (NOTES_TAB, "Notes tab")] {
        root.put(
            &[&[4], &[5], &layout, &[5], &serial::encode(object), &[16]],
            text_node(&[], name),
        );
    }
}

/// An exit can switch layouts before Go to Field gets to the portal.
/// The new layout can even reuse both object IDs on a back tab.
#[test]
fn a_portal_move_looks_up_the_field_again_after_a_layout_switch() {
    for (target, expected) in [
        (None, "after 102/Tasks/0/"),
        (Some(TASK), "after 102/Tasks/0/"),
        (Some(BODY), "after 0/Tasks/1/Body"),
    ] {
        let hosted = host_with("portal-layout", |root| {
            if target.is_some() {
                tab_the_portal(root);
                let copy = root
                    .at(&[&[4], &[5], &uint_segment(PORTALS)])
                    .unwrap()
                    .clone();
                root.put(&[&[4], &[5], &[1]], copy);
                root.put(&[&[4], &[5], &[1], &[16]], text_node(&[], "Tasks"));
            }
            // Only on the source layout, show Task in place of Extra.
            if target == Some(TASK) {
                let store = portal_store_columns(PORTAL_FLAGS, 0, TASK);
                root.put(
                    &[&[4], &[5], &uint_segment(PORTALS), &[7]],
                    OwnedNode::leaf(Vec::new(), store),
                );
            }
            let mut enter = go_to_field(NOTES_OCCURRENCE, target.unwrap_or(BODY));
            enter.set_flag(flag::SELECT_ALL, true);
            add_object_exit_trigger(root, TASK_NAME, 90);
            add_script(
                root,
                &hidden(fixture::script(
                    90,
                    "Change layout",
                    vec![fixture::go_to_layout(1), fixture::exit_with("1")],
                )),
            );
            add_script(
                root,
                &fixture::script(
                    91,
                    "Enter another layout",
                    vec![
                        fixture::on(86, true),
                        fixture::go_to_layout(PORTALS),
                        go_to_field(OCCURRENCE, NAME),
                        enter,
                        show(
                            r#""after " & Get ( LastError ) & "/" & Get ( LayoutName ) & "/" & Get ( ActivePortalRowNumber ) & "/" & Get ( ActiveFieldName )"#,
                        ),
                    ],
                ),
            );
        });
        let mut app = open(&hosted);
        expect(&mut app, "Enter another layout", expected);
        if target.is_some() {
            common::wait_until(&mut app, "the destination layout", |app| {
                app.state().is_settled()
            });
            assert_eq!(
                app.query_all(body_editor()).count(),
                if target == Some(BODY) { 3 } else { 0 }
            );
        }
    }
}

/// Go to Object brings the tab panel holding its object to the front, and
/// a tab panel it names, as FileMaker Pro 26 does for Meetings' Topics
/// portal and Inventory's Units on Hand panel (#866). Go to Field
/// reveals its editor both in a portal and on the layout itself.
/// Set Selection reveals the field and selects the requested text.
#[test]
fn go_to_object_brings_its_tab_panel_to_the_front() {
    let hosted = host_with("tab-panels", |root| {
        tab_the_portal(root);
        let notes = vec![go_to_object("\"Notes portal\"")];
        add_script(root, &fixture::script(64, "Front notes", notes));
        let first = vec![go_to_object("\"First tab\"")];
        add_script(root, &fixture::script(65, "Front first", first));
        let body = vec![go_to_field(NOTES_OCCURRENCE, BODY)];
        add_script(root, &fixture::script(66, "Enter note", body));
        let code = vec![go_to_field(OCCURRENCE, CODE)];
        add_script(root, &fixture::script(67, "Enter code", code));
        let mut select = ScriptStep::new(130);
        select.set_field_spec(0, Some(field_spec(OCCURRENCE, CODE, 0)));
        select.set_calculation(0, Some(&calc("1")));
        select.set_calculation(1, Some(&calc("2")));
        let steps = vec![set_field(OCCURRENCE, CODE, 0, "\"abc\""), select];
        add_script(root, &fixture::script(68, "Select code", steps));
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let body = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Body")
    };
    let bodies = |app: &common::App| app.query_all(body()).count();
    assert_eq!(bodies(&app), 0);
    run_without_dialog(&mut app, "Front notes");
    // "first", "second" and the creation row.
    common::wait_until(&mut app, "the notes panel", |app| bodies(app) == 3);
    run_without_dialog(&mut app, "Front first");
    common::wait_until(&mut app, "the first panel", |app| bodies(app) == 0);
    run_without_dialog(&mut app, "Enter note");
    common::wait_until(&mut app, "the first note's editor", |app| {
        app.query_all(body()).next().is_some_and(|n| n.is_focused())
    });
    run_without_dialog(&mut app, "Enter code");
    let code = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Code")
    };
    common::wait_until(&mut app, "the Code editor on the first panel", |app| {
        bodies(app) == 0 && app.query_all(code()).any(|n| n.is_focused())
    });
    run_without_dialog(&mut app, "Front notes");
    common::wait_until(&mut app, "the notes panel again", |app| bodies(app) == 3);
    run_without_dialog(&mut app, "Select code");
    common::wait_until(&mut app, "Code focus after selecting", |app| {
        bodies(app) == 0 && app.query_all(code()).any(|n| n.is_focused())
    });
    // Re-entering a previously focused editor used to collapse the
    // range to a caret after "ab", so typing produced "abxc".
    app.event(egui::Event::Text("x".into()));
    common::wait_until(&mut app, "the selected text replaced", |app| {
        app.query_all(code())
            .any(|n| n.is_focused() && n.accesskit_node().value().as_deref() == Some("xc"))
    });
}

/// A click in a portal row outside its fields selects the row; Delete
/// Record then deletes its record, when the portal allows deleting its
/// records (`0x4`), with the record's next save (#189).
#[test]
fn delete_record_deletes_the_selected_portal_rows_record() {
    let hosted = host_with("browse-delete", |root| {
        let layout = uint_segment(PORTALS);
        root.put(
            &[&[4], &[5], &layout, &[7]],
            OwnedNode::leaf(Vec::new(), portal_store(PORTAL_FLAGS | 0x4)),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let bodies = |app: &common::App| -> Vec<String> {
        app.query_all(
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Notes::Body"),
        )
        .filter_map(|n| n.accesskit_node().value())
        .collect()
    };
    // The rows paint once their related records are read.
    common::wait_until(&mut app, "the portal rows", |app| {
        bodies(app) == ["first", "second", ""]
    });
    // The row's own click (its center is on the Body field, which a
    // pointer click enters).
    app.get_by_label("Portal Row 2").click_accesskit();
    app.run_steps(2);
    common::click(&mut app, "Delete Record");
    common::wait_for_label(&mut app, "Delete this related record?");
    common::click(&mut app, "Delete");
    app.run_steps(3);
    assert_eq!(bodies(&app), ["first", ""], "the row leaves the portal");
    common::save_record(&mut app);
    wait_saved(&mut app);
    let ids: Vec<u64> = stored(&hosted, NOTES, &[])
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, [1, 2]);
}

/// In a portal that sorts its rows (Browse shows "second" first) and
/// allows deleting them, the user's edit of a row, a record begun in its
/// creation row and a deleted row are each saved to the record that row
/// shows, not to the one the relationship's order puts at that row number
/// (#1027): the relationship's order is notes 2, 3 where Browse shows 3, 2.
/// A draft whose row moves before the save is not covered here.
#[test]
fn a_sorted_portals_rows_are_edited_created_and_deleted_by_record() {
    let hosted = host_with("sorted-writes", |root| {
        sort_portal(root);
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), portal_store(PORTAL_FLAGS | 0x8 | 0x4)),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    let body = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Body")
    };
    let bodies = |app: &common::App| -> Vec<String> {
        app.query_all(body())
            .filter_map(|n| n.accesskit_node().value())
            .collect()
    };
    let note = |hosted: &hosted::Hosted, id: u64| {
        stored(hosted, NOTES, &[(BODY, 1)])
            .into_iter()
            .find(|(record, _)| *record == id)
            .map(|(_, values)| values[0].clone())
    };
    common::wait_until(&mut app, "the sorted rows", |app| {
        bodies(app) == ["second", "first", ""]
    });

    // Row 1 is note 3 ("second").
    retype_first_row(&mut app, "second", "zz edited");
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(note(&hosted, 3).as_deref(), Some("zz edited"));
    assert_eq!(note(&hosted, 2).as_deref(), Some("first"));

    // The creation row, one key a frame.
    common::wait_until(&mut app, "the rows after the save", |app| {
        bodies(app) == ["zz edited", "first", ""]
    });
    app.query_all(body()).nth(2).unwrap().focus();
    app.run_steps(2);
    for key in ["t", "h", "i", "r", "d"] {
        app.input_mut().events.push(egui::Event::Text(key.into()));
        app.run_steps(2);
    }
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    common::save_record(&mut app);
    wait_saved(&mut app);
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec!["third".to_owned(), "Write tests".to_owned()])
    );

    // Sorted again: "zz edited", "third", "first". Delete "first"'s row.
    common::wait_until(&mut app, "the created row in its place", |app| {
        bodies(app) == ["zz edited", "third", "first", ""]
    });
    app.get_by_label("Portal Row 3").click_accesskit();
    app.run_steps(2);
    common::click(&mut app, "Delete Record");
    common::wait_for_label(&mut app, "Delete this related record?");
    common::click(&mut app, "Delete");
    app.run_steps(3);
    assert_eq!(
        bodies(&app),
        ["zz edited", "third", ""],
        "the row leaves the portal"
    );
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(note(&hosted, 2), None, "note 2 (\"first\") is deleted");
    assert_eq!(note(&hosted, 3).as_deref(), Some("zz edited"));
}

/// The creation row shows the row's buttons and other objects, over no
/// record (#536: Tasks' attachment row): its button runs in that row, where
/// the related fields read empty and Set Field creates a related record
/// (script-runtime.md 13.24).
#[test]
fn a_button_in_the_creation_row_runs_in_that_row() {
    let hosted = host("creation-button");
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    // "first", "second", then the creation row's.
    click_row_button(&mut app, 3);
    expect_shown(&mut app, "row :3:Write tests|3::Write tests|0:");
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec!["!".to_owned(), "Write tests".to_owned()])
    );
}

/// Two Set Field steps of a creation-row button write one new related
/// record: the first creates it, and the row is then that record's.
#[test]
fn a_creation_row_buttons_writes_make_one_record() {
    let hosted = host_with("creation-two-writes", |root| {
        let script = fixture::script(
            ROW_BUTTON_SCRIPT,
            "Row button",
            vec![
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"one\""),
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"two\""),
                without_dialog(75),
                show("\"made \" & Get ( LastError )"),
            ],
        );
        add_script(root, &script);
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    click_row_button(&mut app, 3);
    expect_shown(&mut app, "made 0");
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
    assert_eq!(notes.len(), 4, "one note made: {notes:?}");
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec!["two".to_owned(), "Write tests".to_owned()])
    );
}

/// A record a script created through the creation row keeps the match
/// field the script then set: the window shows the record as a row of its
/// own until the user's save, which does not set its match fields again.
#[test]
fn a_scripts_match_field_on_a_record_it_created_stays_at_the_save() {
    let hosted = host_with("creation-own-match", |root| {
        let script = fixture::script(
            62,
            "Move note",
            vec![
                go_to_object("\"Notes portal\""),
                go_to_portal_row(2),
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"moved\""),
                set_field(NOTES_OCCURRENCE, TASK, 0, "\"Elsewhere\""),
            ],
        );
        add_script(root, &script);
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    run_without_dialog(&mut app, "Move note");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    common::save_record(&mut app);
    wait_saved(&mut app);
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
    assert_eq!(
        notes.last().map(|(_, v)| v.clone()),
        Some(vec!["moved".to_owned(), "Elsewhere".to_owned()]),
        "{notes:?}"
    );
}

/// Notes::Picture, a container field (#568).
const PICTURE: u64 = 5;

/// Insert File into a portal row's related container (#568): the file goes
/// into the related table's library and the row's record holds it, with
/// the window's record's commit; another session reads it back.
#[test]
fn insert_file_fills_a_portal_rows_container() {
    let temporary = std::env::temp_dir().join(format!("OpenMaker-S{}", std::process::id()));
    std::fs::create_dir_all(&temporary).unwrap();
    std::fs::write(temporary.join("row.png"), fixture::png()).unwrap();
    let hosted = host_with("row-container", |root| {
        let (t, f) = (uint_segment(NOTES), uint_segment(PICTURE));
        let mut definition = vec![0; 26];
        definition[0] = 1;
        definition[1] = 6;
        definition[24..26].copy_from_slice(&1u16.to_be_bytes());
        root.put(
            &[&t, &[3], &[5], &f, &[2]],
            OwnedNode::leaf(Vec::new(), definition),
        );
        root.put(&[&t, &[3], &[5], &f, &[16]], text_node(&[], "Picture"));
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), portal_store(PORTAL_FLAGS | 0x4)),
        );
        let mut insert = ScriptStep::new(131);
        insert.set_field_spec(0, Some(field_spec(NOTES_OCCURRENCE, PICTURE, 0)));
        insert.flags |= flag::NO_INTERACT;
        let script = fixture::script(
            ROW_BUTTON_SCRIPT,
            "Row button",
            vec![
                note("$p", "Get ( TemporaryPath ) & \"row.png\""),
                transfer::with_paths(insert.clone(), &["$p"]),
                note("$insert", "Get ( LastError )"),
                without_dialog(75),
                note("$commit", "Get ( LastError )"),
                // Reusing the member acquires another reference. Deleting
                // this row and reverting must leave just the stored one.
                go_to_object("\"Note body\""),
                transfer::with_paths(insert.clone(), &["$p"]),
                note("$again", "Get ( LastError )"),
                without_dialog(104),
                note("$delete", "Get ( LastError )"),
                without_dialog(51),
                note("$revert", "Get ( LastError )"),
                // Leave another acquisition open for Records > Delete Record.
                go_to_object("\"Note body\""),
                transfer::with_paths(insert, &["$p"]),
                show("\"inserted \" & $insert & \":\" & $commit & \":\" & $again & \":\" & $delete & \":\" & $revert & \":\" & Get ( LastError )"),
            ],
        );
        add_script(root, &script);
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    // Row 1, Notes record 2 ("first").
    click_row_button(&mut app, 1);
    expect_shown(&mut app, "inserted 0:0:0:0:0:0");
    common::wait_until(&mut app, "the edited row", |app| {
        app.state().is_settled()
            && common::unsaved(app)
            && app.query_all(body_editor()).count() == 3
    });
    app.get_by_label("Portal Row 1").click_accesskit();
    app.run_steps(2);
    common::open_menu(&mut app, "Records");
    common::click(&mut app, "Delete Record...");
    common::wait_for_label(&mut app, "Delete this related record?");
    common::click(&mut app, "Delete");
    common::wait_until(&mut app, "the pending deletion", |app| {
        app.state().is_settled() && app.query_all(body_editor()).count() == 2
    });
    common::revert_record(&mut app);
    common::wait_until(&mut app, "the restored row", |app| {
        app.state().is_settled() && app.query_all(body_editor()).count() == 3
    });
    let mut other = hosted.opened();
    let data = other
        .calc_data(&[CalcNeed::Record {
            table: NOTES,
            record: 2,
        }])
        .unwrap();
    let values = data.records[&(NOTES, 2)].as_deref().unwrap();
    // The record holds a reference to a member of Notes' library
    // (containers.md 1.4).
    let text = values
        .get(PICTURE, 1)
        .map(|v| {
            v.to_text(&om_data::calc::Ctx::new(
                &om_data::calc::Locale::en_us(),
                om_data::calc::Date::from_ymd(2026, 11, 13).unwrap(),
            ))
            .into_string()
        })
        .unwrap_or_default();
    let member = om_data::containers::reference(&text).expect("a library reference");
    let file = om_hbam::HbamFile::open(hosted.file()).unwrap();
    let root = file.key_tree().unwrap().root.to_owned_node();
    let count = root
        .at(&[&uint_segment(NOTES), &[0x1f], &[5], &member, &[0x12]])
        .unwrap();
    assert_eq!(count.value.as_deref(), Some(1u32.to_be_bytes().as_slice()));
    other.close();
    let _ = std::fs::remove_file(temporary.join("row.png"));
}

/// Normal portal Insert carries the accepted UI row version into preparation;
/// the worker's later record reads cannot supply that pre-upload baseline.
#[test]
fn root_and_portal_attachment_inserts_reconnect_before_the_first_save() {
    #[path = "../../om-provider/tests/common/related.rs"]
    mod related;
    use om_protocol::Opcode;
    const REMOTE_NOTES: u64 = 0xd0_0060;
    let temporary = std::env::temp_dir().join(format!("OpenMaker-S{}", std::process::id()));
    std::fs::create_dir_all(&temporary).unwrap();
    std::fs::write(temporary.join("two-owner-root.txt"), b"Root attachment").unwrap();
    std::fs::write(temporary.join("two-owner-row.txt"), b"Related attachment").unwrap();
    let insert = |occurrence, field, filename: &str| {
        let mut step = ScriptStep::new(131);
        step.set_field_spec(0, Some(field_spec(occurrence, field, 0)));
        step.flags |= flag::NO_INTERACT;
        vec![
            note("$p", &format!("Get ( TemporaryPath ) & \"{filename}\"")),
            transfer::with_paths(step, &["$p"]),
            show("\"attachment held \" & Get ( LastError )"),
        ]
    };
    let mut root = fixture::tree(
        &[fixture::script(
            19,
            "Show portals",
            vec![
                fixture::go_to_layout(PORTALS),
                fixture::go_to_record(1),
                show("\"on \" & Get ( LayoutName )"),
            ],
        )],
        true,
    );
    fixture::add_calculated(&mut root);
    add_portal_layout(&mut root);
    add_extra(&mut root);
    add_notes(&mut root);
    fixture::add_field(&mut root, TABLE, fixture::PHOTO, "Photo", 1, 6, 0, 0, 0);
    add_script(
        &mut root,
        &fixture::script(
            60,
            "Hold Root attachment",
            insert(OCCURRENCE, fixture::PHOTO, "two-owner-root.txt"),
        ),
    );
    let mut portal_insert = vec![go_to_object("\"Notes portal\""), go_to_portal_row(1)];
    portal_insert.extend(insert(REMOTE_NOTES, PICTURE, "two-owner-row.txt"));
    add_script(
        &mut root,
        &fixture::script(ROW_BUTTON_SCRIPT, "Hold portal attachment", portal_insert),
    );
    let mut owner = fixture::tree(&[], true);
    fixture::add_calculated(&mut owner);
    add_notes(&mut owner);
    add_extra(&mut owner);
    fixture::add_field(&mut owner, NOTES, PICTURE, "Picture", 1, 6, 0, 0, 0);
    related::reference(
        &mut root,
        (REMOTE_NOTES, "Remote Notes"),
        1,
        "Related Notes",
    );
    // The ordinary data-source definition names Notes in its owning file.
    let key = |id| {
        let s = uint_segment(id);
        [vec![s.len() as u8 + 1, s.len() as u8], s].concat()
    };
    root.put(
        &[&[3], &[17], &[5], &uint_segment(REMOTE_NOTES), &[2]],
        OwnedNode::leaf(Vec::new(), [key(1), key(NOTES)].concat()),
    );
    // A separate foreign occurrence keeps the local Notes validation's own
    // context valid. Use the product layout writer for the external portal.
    fixture::add_relationship(&mut root, 7, (OCCURRENCE, NAME), 0, (REMOTE_NOTES, TASK));
    let bounds = |top, left, bottom, right| om_layout::Rect {
        top,
        left,
        bottom,
        right,
        other: Vec::new(),
    };
    let objects = vec![
        om_layout::encode::portal_object(
            PORTAL,
            &bounds(60.0, 10.0, 130.0, 410.0),
            &[PORTAL_BODY],
            alias(REMOTE_NOTES),
            3,
        ),
        om_layout::encode::portal_field_object(
            PORTAL_BODY,
            &bounds(0.0, 0.0, 20.0, 300.0),
            alias(REMOTE_NOTES),
            BODY,
        ),
        om_layout::encode::field_object(
            TASK_NAME,
            &bounds(10.0, 10.0, 30.0, 200.0),
            alias(OCCURRENCE),
            NAME,
        ),
    ];
    root.put(
        &[&[4], &[5], &uint_segment(PORTALS), &[7]],
        OwnedNode::leaf(
            Vec::new(),
            om_layout::encode::append_to_store(&[], &[PORTAL, TASK_NAME], &objects),
        ),
    );
    fixture::index_scripts(&mut root);
    let host = related::Host::new(
        "portal-attachment-before-save",
        vec![(fixture::FILE, root), ("Related Notes.fmp12", owner)],
    );
    let mut app = common::harness_sized(Box::new(host.provider()), WINDOW);
    common::click(&mut app, "Use saved FileMaker license");
    common::fill(
        &mut app,
        "Path",
        &format!("fmnet:/127.0.0.1:{}/{}", host.port, fixture::FILE),
    );
    common::fill(&mut app, "Account Name", ACCOUNT);
    common::fill(&mut app, "Password", PASSWORD);
    common::click(&mut app, "Open");
    common::wait_until(&mut app, "the two-file portal", |a| {
        assert!(a.state().error().is_none(), "{:?}", a.state().error());
        a.state().is_open() && a.state().is_settled()
    });
    let setup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        expect(&mut app, "Show portals", "on Portals");
        common::wait_until(&mut app, "the accepted related rows", |a| {
            a.query_all(
                By::new()
                    .role(egui::Role::TextInput)
                    .label("Remote Notes::Body"),
            )
            .any(|row| row.value().as_deref() == Some("first"))
        });
    }));
    if let Err(panic) = setup {
        let labels: Vec<_> = app
            .query_all(By::new())
            .map(|n| {
                let node = n.accesskit_node();
                (node.role(), node.label(), node.value())
            })
            .collect();
        eprintln!(
            "setup error {:?}, script {}, labels {labels:?}",
            app.state().error(),
            app.state().script_running()
        );
        std::panic::resume_unwind(panic);
    }
    // A portal button intentionally saves before its script. Use the normal
    // Scripts commands, starting with Related before Root has any acquisition.
    expect(&mut app, "Hold portal attachment", "attachment held 0");
    expect(&mut app, "Hold Root attachment", "attachment held 0");
    // The calculation/display refresh can read the host clock. These are
    // record/container mutation counts; the provider vector also proves its
    // recovery operation itself makes no timestamp request.
    let wire = || {
        [
            Opcode::HostCreateRecord,
            Opcode::UploadListToHostTempLocation,
            Opcode::HostCommit,
            Opcode::HostGetSerial,
            Opcode::UploadBinaryData,
            Opcode::AdjustReferenceCount,
        ]
        .map(|op| host.captures.with_opcode(op).len())
    };
    assert_eq!(wire(), [0, 0, 0, 0, 2, 0]);
    let read = || {
        let mut root = host.open(fixture::FILE);
        let page = root.record_by_id(PORTALS as u32, 1).unwrap();
        let root_data = root
            .calc_data(&[CalcNeed::Record {
                table: TABLE,
                record: 1,
            }])
            .unwrap();
        assert_eq!(page.records[0].id, 1);
        let related_table = root
            .calc_schema()
            .unwrap()
            .unwrap()
            .table_of(REMOTE_NOTES)
            .unwrap()
            .id;
        let row_data = root
            .calc_data(&[CalcNeed::Record {
                table: related_table,
                record: 2,
            }])
            .unwrap();
        let values = (
            root_data.records[&(TABLE, 1)]
                .as_ref()
                .unwrap()
                .get(fixture::PHOTO, 1)
                .is_some(),
            row_data.records[&(related_table, 2)]
                .as_ref()
                .unwrap()
                .get(PICTURE, 1)
                .is_some(),
        );
        root.close();
        values
    };
    assert_eq!(read(), (false, false));
    let before = wire();
    host.handle.close_connections();
    common::open_menu(&mut app, "Records");
    common::click(&mut app, "Refresh Window");
    // Refresh Window saves the record first: what the scripts left goes to
    // the worker as a commit, which finds the connection gone. The lost
    // banner can show before that job ends, and its Reconnect… stays
    // disabled (a click on it does nothing) until it does.
    common::wait_until(&mut app, "the lost connection", |a| {
        a.query_by_role_and_label(egui::Role::Button, "Reconnect…")
            .is_some_and(|button| !button.accesskit_node().is_disabled())
    });
    common::click(&mut app, "Reconnect…");
    common::wait_until(&mut app, "reconnect password", |a| {
        common::find_text_field(a, "Password").is_some()
    });
    common::fill(&mut app, "Password", PASSWORD);
    app.get_by_role_and_label(egui::Role::Button, "Reconnect")
        .click();
    common::wait_until(&mut app, "both attachment drafts reconnected", |a| {
        assert!(a.state().error().is_none(), "{:?}", a.state().error());
        a.state().connection_lost().is_none() && a.state().is_settled()
    });
    assert_eq!(
        wire(),
        before,
        "recovery makes no record or container mutation"
    );
    assert_eq!(read(), (false, false));
    common::save_record(&mut app);
    common::wait_until(&mut app, "explicit two-file Save", |a| {
        assert!(a.state().error().is_none(), "{:?}", a.state().error());
        a.state().is_settled() && !common::editing(a)
    });
    assert_eq!(read(), (true, true));
    assert_eq!(wire()[4], 2, "each attachment uploads only once");
    let _ = std::fs::remove_file(temporary.join("two-owner-root.txt"));
    let _ = std::fs::remove_file(temporary.join("two-owner-row.txt"));
}

/// Going to another record commits what scripts left on the one the user
/// leaves, its related record too.
#[test]
fn leaving_the_record_commits_what_scripts_left_on_it() {
    let hosted = host("left-next");
    let mut app = open(&hosted);
    leave(&mut app);
    common::click(&mut app, "Next");
    wait_saved(&mut app);
    common::wait_until(&mut app, "the next record", |app| {
        common::record_number(app) == "2"
    });
    assert_eq!(
        left_values(&hosted),
        (
            vec!["a".to_owned(), "ab".to_owned(), String::new()],
            "pending".to_owned()
        )
    );
    expect(&mut app, "Status", "status 0::: tx 1");
}

/// The user types into a global on a record scripts left changes on: the
/// save commits the record with them and the typed value is the
/// session's global, as when the user saves a record alone (no 201); the
/// host never sees it.
#[test]
fn a_typed_global_stays_the_sessions_when_the_save_commits_what_scripts_left() {
    let hosted = host("left-global");
    let mut app = open(&hosted);
    leave(&mut app);
    common::text_field(&app, "Setting").focus();
    app.step();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    common::text_field(&app, "Setting").type_text("typed");
    app.run_steps(2);
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(
        left_values(&hosted),
        (
            vec!["a".to_owned(), "ab".to_owned(), String::new()],
            "pending".to_owned()
        )
    );
    expect(&mut app, "Read setting", "setting typed:a");
    let mut other = hosted.opened();
    let globals = other
        .calc_data(&[CalcNeed::Globals { table: TABLE }])
        .unwrap();
    assert!(globals.globals[&TABLE].get(SETTING, 1).is_none());
    other.close();
}

/// A portal that sorts its own rows (Browse shows "second" first) numbers
/// them for scripts as Browse shows them (#192; Claris, Go to Portal Row):
/// Go to Portal Row 1 is note 3 ("second"), which Set Field changes and
/// Delete Portal Row deletes; Go to Related Record then finds the related
/// note left, and the commit keeps note 2.
#[test]
fn a_sorted_portals_rows_are_numbered_as_browse_shows_them() {
    let hosted = host_with("sorted", display_sorted);
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Sorted",
        "sorted row 0:1:second, set 0, delete 0, related 0:Notes, commit 0:first",
    );
    assert_eq!(
        stored(&hosted, NOTES, &[(BODY, 1)]),
        [(1, vec!["Hi".to_owned()]), (2, vec!["first".to_owned()])]
    );
}

/// With no path to the sort key, Browse filters in relationship order.
/// Go to Portal Row must reach the first match and Go to Related Record
/// must keep both matches, skipping the record between them.
#[test]
fn a_filtered_portal_ignores_a_disconnected_sort_key_in_browse_and_scripts() {
    let hosted = host_with("filtered-disconnected", |root| {
        append_notes(root, &[(4, "third")]);
        fixture::add_occurrence(root, OTHER_TASKS, "Other tasks", TABLE);
        shaped_portal(root, PORTAL_FLAGS | 0x8, 3, 1);
        sort_portal_by(root, OTHER_TASKS, fixture::COUNT);
        portal_filter(root, "Notes::Body ≠ \"second\"");
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    wait_for_body(&mut app, 0, "first");
    wait_for_body(&mut app, 1, "third");
    expect(
        &mut app,
        "Filtered",
        "filtered row 0:1:first, related 0:Notes:2:1:first, first first, last third",
    );
}

/// First reaches the first displayed filter match. Go to Related Record
/// keeps that record current and includes matches before Initial Row.
/// The non-scrolling portal still limits the matches after Initial Row
/// to its visible slots.
#[test]
fn a_filtered_portal_keeps_the_active_record_and_pre_offset_matches() {
    for (tag, filter, expected) in [
        (
            "filtered",
            filter_portal as fn(&mut OwnedNode),
            "filtered row 0:1:second, related 0:Notes:1:1:second, first second, last second",
        ),
        (
            "filtered-rows",
            filter_portal_by_row,
            "filtered row 0:1:first, related 0:Notes:1:1:first, first first, last first",
        ),
        (
            "filtered-offset-scrolling",
            |root| filter_portal_with_offset(root, PORTAL_FLAGS),
            "filtered row 0:2:second, related 0:Notes:3:2:second, first first, last third",
        ),
        (
            "filtered-offset-fixed",
            |root| filter_portal_with_offset(root, PORTAL_FLAGS & !0x1),
            "filtered row 0:2:second, related 0:Notes:2:2:second, first first, last second",
        ),
    ] {
        let hosted = host_with(tag, filter);
        let mut app = open(&hosted);
        expect(&mut app, "Filtered", expected);
    }
}

/// Click the button of portal row `row` (from 1, as the window shows the
/// rows, top to bottom).
fn click_row_button(app: &mut common::App, row: usize) {
    let buttons = By::new()
        .role(egui::accesskit::Role::Button)
        .label(ROW_ACTION);
    common::wait_until(app, "the portal rows' buttons", |app| {
        app.query_all(buttons.clone()).count() >= row
    });
    let mut buttons: Vec<_> = app
        .query_all(buttons)
        .map(|n| (n.accesskit_node().bounding_box().map_or(0.0, |b| b.y0), n))
        .collect();
    buttons.sort_by(|a, b| a.0.total_cmp(&b.0));
    buttons.into_iter().nth(row - 1).unwrap().1.click();
    app.run_steps(2);
}

/// A button in a portal row runs its Perform Script in that row: the
/// parameter and `Get ( ActivePortalRowNumber )` see the clicked row, a
/// related Set Field writes its record, and the window's record stays the
/// script's. The user's typing is saved first. In a portal that sorts its
/// rows the row is the record Browse shows there, not the relationship's
/// row of that number; Tasks record 2 ("Ship"), whose id is the Notes
/// record "first"'s, is never read or written.
#[test]
fn a_portal_row_button_runs_in_its_row_after_the_users_save() {
    for (tag, sorted, expected, notes) in [
        (
            "row-button",
            false,
            "row second:2:Write tests|2:second:Write tests|0:ok",
            ["first", "second!"],
        ),
        (
            "row-button-sorted",
            true,
            "row first:2:Write tests|2:first:Write tests|0:ok",
            ["first!", "second"],
        ),
    ] {
        let hosted = host_with(tag, |root| {
            if sorted {
                display_sorted(root);
            }
        });
        let tasks = stored(&hosted, TABLE, &[(NAME, 1), (CODE, 1)]);
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        common::text_field(&app, "Code").focus();
        app.step();
        // Code takes at most 3 characters (its validation).
        common::text_field(&app, "Code").type_text("ok");
        app.run_steps(2);
        click_row_button(&mut app, 2);
        expect_shown(&mut app, expected);
        let after = stored(&hosted, NOTES, &[(BODY, 1)]);
        assert_eq!(
            after,
            [
                (1, vec!["Hi".to_owned()]),
                (2, vec![notes[0].to_owned()]),
                (3, vec![notes[1].to_owned()])
            ],
            "{tag}"
        );
        let after = stored(&hosted, TABLE, &[(NAME, 1), (CODE, 1)]);
        assert_eq!(after[0].1, ["Write tests", "ok"], "{tag}");
        assert_eq!(after[1..], tasks[1..], "{tag}");
    }
}

fn add_row_reader(root: &mut OwnedNode) {
    add_script(
        root,
        &fixture::script(
            91,
            "Read selected row",
            vec![show(
                r#""reading " & Get ( ActivePortalRowNumber ) & "/" & Notes::Body"#,
            )],
        ),
    );
}

/// An exit sees the field the user left. Only after approval may a
/// script use the clicked row, even if the exit committed the record.
#[test]
fn a_portal_background_click_waits_for_the_fields_exit() {
    for (object, expected) in [
        (TASK_CODE, "read 0first/0first/0first/2second"),
        (PORTAL_BODY, "read 1first/2second"),
    ] {
        let hosted = host_with("row-after-exit", |root| {
            let events = [
                (TriggerEvent::ObjectValidate, 90),
                (TriggerEvent::ObjectSave, 90),
                (TriggerEvent::ObjectExit, 90),
            ];
            add_object_triggers(root, object, &events);
            let mut steps = vec![note(
                "$$seen",
                r#"$$seen & Get ( ActivePortalRowNumber ) & Notes::Body & "/""#,
            )];
            if object == PORTAL_BODY {
                steps.push(without_dialog(75));
            }
            steps.push(fixture::exit_with("1"));
            add_script(root, &hidden(fixture::script(90, "Leaving", steps)));
            add_script(
                root,
                &fixture::script(
                    91,
                    "After exit",
                    vec![
                        note(
                            "$seen",
                            r#"$$seen & Get ( ActivePortalRowNumber ) & Notes::Body"#,
                        ),
                        set_field(NOTES_OCCURRENCE, BODY, 0, r#"Notes::Body & "!""#),
                        without_dialog(75),
                        show(r#""read " & $seen"#),
                    ],
                ),
            );
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        common::wait_until(&mut app, "saved rows", |app| {
            app.state().is_settled() && app.query_by_label("Portal Row 2").is_some()
        });
        if object == TASK_CODE {
            hosted::replace(&mut app, "Code", "ok");
            common::wait_until(&mut app, "edited parent", |app| {
                common::unsaved(app) && app.state().is_settled()
            });
        } else {
            select_first_body(&mut app, "first");
        }
        let started = app.state().scripts_started().len();
        app.get_by_label("Portal Row 2").click_accesskit();
        common::wait_until(&mut app, "approved exit", |app| {
            app.state().scripts_started().len() > started && app.state().is_settled()
        });
        expect(&mut app, "After exit", expected);
        let rows = stored(&hosted, NOTES, &[(BODY, 1)]);
        assert_eq!(rows[1].1, ["first"]);
        assert_eq!(rows[2].1, ["second!"]);
    }
}

/// Selecting the background before starting a script must target the
/// clicked record, even when the portal displays a different order
/// and the previous row's editor runs an exit script.
#[test]
fn a_script_writes_the_record_selected_on_the_portal_background() {
    let hosted = host_with("row-before-script", |root| {
        display_sorted(root);
        add_object_triggers(root, PORTAL_BODY, &[(TriggerEvent::ObjectExit, BODY_ENTER)]);
        add_script(
            root,
            &fixture::script(
                90,
                "Write selected row",
                vec![
                    note("$row", "Get ( ActivePortalRowNumber )"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#"Notes::Body & "!""#),
                    note("$error", "Get ( LastError )"),
                    without_dialog(75),
                    show(r#""wrote " & $row & "/" & $error"#),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::wait_for_label(&mut app, "Portal Row 2");
    for (row, source, first, second) in [
        (1, None, "first", "second!"),
        (2, Some("second!"), "first!", "second!"),
        (1, Some("first!"), "first!", "second!!"),
    ] {
        if let Some(value) = source {
            // The commit can finish before the sorted portal has reloaded.
            // Focus the editor showing the previous write.
            let editor = || By::new().label("Notes::Body").value(value);
            common::wait_until(&mut app, value, |app| {
                app.state().is_settled() && app.query(editor()).is_some()
            });
            app.get(editor()).focus();
            common::wait_until(&mut app, "the previous row's editor", |app| {
                app.query(editor()).is_some_and(|n| n.is_focused())
            });
        }
        let started = app.state().scripts_started().len();
        app.get_by_label(&format!("Portal Row {row}"))
            .click_accesskit();
        common::wait_until(&mut app, "row activation", |app| {
            !app.state().script_running() && app.state().is_settled()
        });
        assert_eq!(
            app.state().scripts_started().len() - started,
            usize::from(source.is_some())
        );
        expect(&mut app, "Write selected row", &format!("wrote {row}/0"));
        let rows = stored(&hosted, NOTES, &[(BODY, 1)]);
        assert_eq!(rows[1].1, [first]);
        assert_eq!(rows[2].1, [second]);
    }
}

/// Continue must not redirect a write to the first related record
/// when the user selects the second row during a pause.
#[test]
fn a_paused_script_uses_the_selected_portal_record() {
    let hosted = host_with("paused-protected-row", |root| {
        add_script(
            root,
            &fixture::script(
                90,
                "Pause on row",
                vec![
                    note("$before", "Get ( ActivePortalRowNumber )"),
                    ScriptStep::new(62),
                    note("$after", "Get ( ActivePortalRowNumber )"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#"Notes::Body & "!""#),
                    without_dialog(75),
                    show(r#""wrote " & $before & "/" & $after & "/" & Get ( LastError )"#),
                ],
            ),
        );
        add_row_reader(root);
        protect_extra_in_browse(root);
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    wait_for_body(&mut app, 1, "second");
    app.query_all(By::new().label("Notes::Extra"))
        .nth(1)
        .unwrap()
        .click();
    app.run_steps(3);
    run_to_pause(&mut app, "Pause on row");
    app.get_by_label("Portal Row 2").click_accesskit();
    app.run_steps(3);
    expect_paused(&mut app, "Read selected row", "reading 2/second");
    common::click(&mut app, "Continue");
    common::wait_until(&mut app, "related write", |app| {
        app.query(By::new().label_contains("wrote ")).is_some()
    });
    let rows = stored(&hosted, NOTES, &[(BODY, 1)]);
    assert_eq!(rows[1].1, ["first"]);
    assert_eq!(rows[2].1, ["second!"]);
    expect_shown(&mut app, "wrote 2/2/0");
}

#[test]
fn a_selection_after_a_pause_replaces_the_resumed_row() {
    let hosted = host_with("paused-row-replaced", |root| {
        add_row_reader(root);
        add_script(
            root,
            &fixture::script(92, "Pause without writing", vec![ScriptStep::new(62)]),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    run_to_pause(&mut app, "Pause without writing");
    app.get_by_label("Portal Row 2").click_accesskit();
    app.run_steps(3);
    common::click(&mut app, "Continue");
    common::wait_until(&mut app, "resume", |app| !app.state().script_running());
    app.get_by_label("Portal Row 1").click_accesskit();
    app.run_steps(3);
    expect(&mut app, "Read selected row", "reading 1/first");
}

/// Leaving a View Only box for the layout background commits nothing,
/// but a later Set Field must no longer target the highlighted row.
#[test]
fn a_click_outside_the_portal_ends_a_protected_row() {
    let hosted = host_with("leave-protected-row", |root| {
        protect_extra_in_browse(root);
        add_script(
            root,
            &fixture::script(
                90,
                "Write after click",
                vec![
                    note("$row", "Get ( ActivePortalRowNumber )"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#"Notes::Body & "!""#),
                    without_dialog(75),
                    show(r#""wrote " & $row"#),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    wait_for_first_body(&mut app, "first");
    app.query_all(By::new().label("Notes::Extra"))
        .nth(1)
        .unwrap()
        .click();
    app.run_steps(3);
    common::click_portal_background(&mut app);
    expect(&mut app, "Write after click", "wrote 0");
    let rows = stored(&hosted, NOTES, &[(BODY, 1)]);
    assert_eq!(rows[1].1, ["first!"]);
    assert_eq!(rows[2].1, ["second"]);
}

/// A protected field click keeps its record when a peer removes the
/// preceding row. Next must start from the record's new position.
#[test]
fn a_protected_click_follows_the_record_before_next() {
    let hosted = host_with("protected-next", |root| {
        append_notes(root, &[(4, "third")]);
        protect_extra_in_browse(root);
        add_script(
            root,
            &fixture::script(
                90,
                "Pause before Next",
                vec![
                    fixture::on(86, true),
                    note("$before", "Get ( ActivePortalRowNumber )"),
                    ScriptStep::new(62),
                    note(
                        "$after",
                        r#"Get ( ActivePortalRowNumber ) & "/" & Notes::Body"#,
                    ),
                    go_to_portal_row(4),
                    note(
                        "$next",
                        r#"Get ( ActivePortalRowNumber ) & "/" & Notes::Body"#,
                    ),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#"Notes::Body & "!""#),
                    without_dialog(75),
                    show(r#""rows " & $before & "/" & $after & "/" & $next"#),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    wait_for_body(&mut app, 1, "second");
    app.query_all(By::new().label("Notes::Extra"))
        .nth(1)
        .unwrap()
        .click();
    app.run_steps(3);
    run_to_pause(&mut app, "Pause before Next");
    let mut other = hosted.opened();
    other.records(fixture::NOTES_LAYOUT as u32, 0, 10).unwrap();
    other
        .delete_record(fixture::NOTES_LAYOUT as u32, 2)
        .unwrap();
    other.close();
    common::open_menu(&mut app, "Records");
    common::click(&mut app, "Refresh Window");
    common::wait_until(&mut app, "second record in row 1", |app| {
        app.query_all(By::new().label("Notes::Body"))
            .next()
            .is_some_and(|node| node.value().as_deref() == Some("second"))
    });
    common::click(&mut app, "Continue");
    expect_shown(&mut app, "rows 2/1/second/2/third");
    let rows = stored(&hosted, NOTES, &[(BODY, 1)]);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1], (3, vec!["second".to_owned()]));
    assert_eq!(rows[2], (4, vec!["third!".to_owned()]));
}

/// If another client deletes a selected record during a pause, the
/// script must not update the first remaining record when it resumes.
#[test]
fn a_missing_paused_row_does_not_redirect_a_write() {
    // Records 2 and 3 are the first and second related rows.
    for (tag, removed, refresh, reselect) in [
        ("pause-missing-row", 3, false, false),
        ("pause-refresh-missing", 3, true, false),
        ("pause-reselect", 3, true, true),
        ("pause-refresh-moved", 2, true, false),
        ("pause-window-moved", 2, false, false),
    ] {
        let hosted = host_with(tag, |root| {
            let mut capture = ScriptStep::new(86);
            capture.flags |= flag::TURN_ON;
            let mut steps = vec![capture, ScriptStep::new(62)];
            if refresh {
                let mut portal = ScriptStep::new(180);
                portal.set_calculation(0, Some(&calc(r#""Notes portal""#)));
                steps.push(portal);
            }
            steps.extend([
                note("$refresh", "Get ( LastError )"),
                note("$row", "Get ( ActivePortalRowNumber )"),
                set_field(NOTES_OCCURRENCE, BODY, 0, r#"Notes::Body & "!""#),
                note("$error", "Get ( LastError )"),
                without_dialog(75),
                show(r#""result " & $row & "/" & $error & "/" & $refresh"#),
            ]);
            add_script(root, &fixture::script(90, "Pause before write", steps));
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        common::wait_for_label(&mut app, "Portal Row 3");
        run_to_pause(&mut app, "Pause before write");
        app.get_by_label("Portal Row 2").click_accesskit();
        app.run_steps(3);
        let mut other = hosted.opened();
        other.records(fixture::NOTES_LAYOUT as u32, 0, 10).unwrap();
        other
            .delete_record(fixture::NOTES_LAYOUT as u32, removed)
            .unwrap();
        other.close();
        assert_eq!(stored(&hosted, NOTES, &[]).len(), 2);
        common::open_menu(&mut app, "Records");
        common::click(&mut app, "Refresh Window");
        let remaining = if removed == 2 { "second" } else { "first" };
        common::wait_until(&mut app, "deleted row to disappear", |app| {
            app.state().script_paused()
                && app
                    .query_all(
                        By::new()
                            .role(egui::accesskit::Role::TextInput)
                            .label("Notes::Body"),
                    )
                    .filter_map(|n| n.accesskit_node().value())
                    .collect::<Vec<_>>()
                    == [remaining, ""]
        });
        app.run_steps(3);
        if reselect {
            app.get_by_label("Portal Row 1").click_accesskit();
            app.run_steps(3);
        }
        common::click(&mut app, "Continue");
        common::wait_until(&mut app, "result of the write", |app| {
            app.query(By::new().label_contains("result ")).is_some()
        });
        let rows = stored(&hosted, NOTES, &[(BODY, 1)]);
        assert_eq!(rows.len(), 2);
        if reselect || removed == 2 {
            assert_eq!(rows[1].1, [format!("{remaining}!")]);
            expect_shown(&mut app, "result 1/0/0");
        } else {
            assert_eq!(rows[1].1, ["first"]);
            expect_shown(&mut app, "result 2/101/0");
        }
    }
}

/// Continue sends the window's row back to the worker. An earlier row
/// selection for Delete Record must not reset the button's write target.
#[test]
fn a_paused_row_button_keeps_its_record_after_another_row_was_selected() {
    let hosted = host_with("paused-row-button", |root| {
        add_script(
            root,
            &fixture::script(
                ROW_BUTTON_SCRIPT,
                "Paused row button",
                vec![
                    ScriptStep::new(62),
                    note("$row", "Get ( ActivePortalRowNumber )"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, r#"Notes::Body & "!""#),
                    without_dialog(75),
                    show(r#""wrote " & $row & "|" & Get ( LastError )"#),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::wait_for_label(&mut app, "Portal Row 1");
    app.get_by_label("Portal Row 1").click_accesskit();
    app.run_steps(2);
    click_row_button(&mut app, 2);
    common::wait_until(&mut app, "paused row button", |app| {
        app.state().script_paused()
    });
    common::click(&mut app, "Continue");
    common::wait_until(&mut app, "button commit", |app| {
        app.query(By::new().label_contains("wrote ")).is_some()
    });
    let rows = stored(&hosted, NOTES, &[(BODY, 1)]);
    assert_eq!(rows[1].1, ["first"]);
    assert_eq!(rows[2].1, ["second!"]);
    expect_shown(&mut app, "wrote 2|0");
}

/// A pause can leave the script on a number whose record is gone.
/// Returning to a portal or one of its fields follows the original
/// note. A missing note must not redirect a write to another row.
#[test]
fn a_missing_portal_position_refuses_a_related_write() {
    let portal = || go_to_object(r#""Notes portal""#);
    let field = || go_to_field(NOTES_OCCURRENCE, BODY);
    // Deleting id 2 moves the chosen note up. Deleting id 3 removes it.
    for (tag, replacement, deleted, enter) in [
        ("missing-position", None, 3, Some(portal())),
        ("blank-position", Some(""), 3, None),
        ("replaced-position", Some("third"), 3, Some(portal())),
        ("missing-field", None, 3, Some(field())),
        (
            "replaced-object",
            Some("third"),
            3,
            Some(go_to_object(r#""Note body""#)),
        ),
        ("moved-field", Some("third"), 2, Some(field())),
    ] {
        let entering = enter.is_some();
        let hosted = host_with(tag, |root| {
            match replacement {
                None => relationship_options(root, 1, 0),
                Some("") => {}
                Some(body) => append_notes(root, &[(4, body)]),
            }
            let mut steps = vec![
                fixture::on(86, true),
                go_to_object(r#""Notes portal""#),
                go_to_portal_row_number("2"),
                note("$before", "Get ( ActivePortalRowNumber )"),
                ScriptStep::new(62),
            ];
            steps.extend(enter);
            steps.extend([
                note(
                    "$row",
                    r#"Get ( LastError ) & "/" & Get ( ActivePortalRowNumber )"#,
                ),
                set_field(NOTES_OCCURRENCE, BODY, 0, r#"Notes::Body & "!""#),
                note("$error", "Get ( LastError )"),
                without_dialog(75),
                show(r#""position " & $before & "/" & $row & "/" & $error"#),
            ]);
            add_script(root, &fixture::script(90, "Pause on second", steps));
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        common::wait_for_label(&mut app, "Portal Row 2");
        run_to_pause(&mut app, "Pause on second");
        let mut other = hosted.opened();
        other.records(fixture::NOTES_LAYOUT as u32, 0, 10).unwrap();
        other
            .delete_record(fixture::NOTES_LAYOUT as u32, deleted)
            .unwrap();
        other.close();
        let mut before = stored(&hosted, NOTES, &[(BODY, 1)]);
        let first = if deleted == 2 { "second" } else { "first" };
        assert_eq!(before[1].1, [first]);
        common::open_menu(&mut app, "Records");
        common::click(&mut app, "Refresh Window");
        common::wait_until(&mut app, "deleted row to disappear", |app| {
            let mut bodies = app
                .query_all(
                    By::new()
                        .role(egui::accesskit::Role::TextInput)
                        .label("Notes::Body"),
                )
                .map(|n| n.accesskit_node().value().unwrap_or_default());
            app.state().script_paused()
                && bodies.next().as_deref() == Some(first)
                && bodies.next().as_deref() == replacement
        });
        common::click(&mut app, "Continue");
        if deleted == 2 {
            before[1].1[0].push('!');
            expect_shown(&mut app, "position 2/0/1/0");
        } else if entering {
            expect_shown(&mut app, "position 2/101/2/101");
        } else {
            expect_shown(&mut app, "position 2/0/2/101");
        }
        assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), before, "{tag}");
    }
}

/// A row button's click that the focused field's OnObjectExit holds goes
/// on only when the trigger lets it, in the row of the record it was
/// clicked on even when the trigger moved that record to another row,
/// and never when the trigger refuses.
#[test]
fn a_held_portal_row_click_follows_its_record_or_goes() {
    let hosted = host_with("row-button-held", |root| {
        display_sorted(root);
        add_code_exit_trigger(root);
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    // The trigger renames "first" to "zzz", which then sorts before the
    // clicked "second": that record is row 2 when the button runs.
    run_without_dialog(&mut app, "Mode reorder");
    common::text_field(&app, "Code").focus();
    app.step();
    click_row_button(&mut app, 1);
    expect_shown(&mut app, "row second:2:Write tests|2:second:Write tests|0:");
    let reordered = [
        (1, vec!["Hi".to_owned()]),
        (2, vec!["zzz".to_owned()]),
        (3, vec!["second!".to_owned()]),
    ];
    assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), reordered);
    // The trigger refuses: the field keeps the focus and the click goes.
    run_without_dialog(&mut app, "Mode veto");
    common::text_field(&app, "Code").focus();
    app.step();
    click_row_button(&mut app, 1);
    expect_shown(&mut app, "vetoed 0");
    common::wait_until(&mut app, "the refusing trigger", |app| {
        !app.state().script_running() && common::text_field(app, "Code").is_focused()
    });
    app.run_steps(10);
    assert!(app.query(By::new().label_contains("row ")).is_none());
    assert!(!app.state().script_running());
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), reordered);
}

/// Go to Field [ ] leaves the field the focus is in, a portal row's too:
/// the record is committed (s33) and no row is active (13.24).
#[test]
fn go_to_field_without_a_field_leaves_a_portal_field_and_commits() {
    let hosted = host("field-off");
    let mut app = open(&hosted);
    expect(&mut app, "Field off", "off 0:0::0");
    assert_eq!(
        stored(&hosted, NOTES, &[(BODY, 1)])[1],
        (2, vec!["edited".to_owned()])
    );
}

/// Go to Object checks a repetition against the field's own definition,
/// found by its catalog key (a field numbered 128 or more has a key that
/// reads otherwise).
#[test]
fn go_to_object_finds_a_portal_fields_repetitions_by_its_catalog_key() {
    let hosted = host("extra");
    let mut app = open(&hosted);
    expect(&mut app, "Extra", "extra 0:Note extra:1");
}

/// Go to Object's repetition is the repetition of the portal field that
/// has the focus: `Get ( ActiveRepetitionNumber )` and `Get (
/// ActiveFieldContents )` answer it in the row.
#[test]
fn go_to_object_focuses_the_portal_fields_repetition_it_names() {
    let hosted = host("extra-two");
    let mut app = open(&hosted);
    expect(&mut app, "Extra two", "extra2 0:1:2:two");
    // The first related note is record 2; its data has the field's
    // catalog key.
    assert_eq!(
        stored(&hosted, NOTES, &[(extra_raw(), 1), (extra_raw(), 2)])[1],
        (2, vec!["one".to_owned(), "two".to_owned()])
    );
}

/// A field of the layout's table that takes the focus from a portal
/// field's repetition, by Go to Object or Go to Field, answers the focus
/// selectors itself: repetition 1, its own name and object, no portal row
/// (no portal is active).
#[test]
fn a_field_outside_the_portal_takes_the_focus_from_a_portal_repetition() {
    let hosted = host("leave-extra");
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Leave extra",
        "leave 2:Extra:Note extra:1:0 | 1:Name:Task name:0:0 | 1:Name:Task name:0:0",
    );
}

/// A script's change to a later repetition only is an uncommitted
/// modification of the record (`Get ( RecordOpenState )` 2), as its
/// `Get ( ModifiedFields )` says.
#[test]
fn a_change_to_a_later_repetition_only_leaves_the_record_modified() {
    let hosted = host("repetition-only");
    let mut app = open(&hosted);
    expect(&mut app, "Repetition only", "reps 2:1:Status:ab");
}

/// A record Delete Portal Row deleted is one of its table: another
/// table's related record with the same id is still written.
#[test]
fn a_deleted_portal_row_is_its_tables_record_only() {
    let hosted = host_with("other-table", add_other_tasks);
    let mut app = open(&hosted);
    expect(&mut app, "Other table", "other set 0, commit 0");
    assert_eq!(
        stored(&hosted, TABLE, &[(CODE, 1)]),
        [(1, vec![String::new()]), (2, vec!["zz".to_owned()])]
    );
    let notes: Vec<u64> = stored(&hosted, NOTES, &[])
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(notes, [1, 3]);
}

/// The Portals layout with a portal that does not scroll and places the
/// new record's row at the top (`0x400`), `rows` rows from row `initial`.
fn new_row_top_portal(root: &mut OwnedNode, rows: u32, initial: u64) {
    shaped_portal(root, 0x500, rows, initial);
}

/// The Portals layout with its portal's option word `flags`, and `rows`
/// rows from row `initial`.
fn shaped_portal(root: &mut OwnedNode, flags: u64, rows: u32, initial: u64) {
    let store = om_layout::encode::without_objects(&portal_store(flags), &[PORTAL]).unwrap();
    let portal = portal_object_rows(
        NOTES_OCCURRENCE,
        flags,
        (rows, initial),
        rect(60.0, 10.0, 130.0, 410.0),
    );
    root.put(
        &[&[4], &[5], &uint_segment(PORTALS), &[7]],
        OwnedNode::leaf(
            Vec::new(),
            om_layout::encode::append_to_store(&store, &[PORTAL], &[portal]),
        ),
    );
}

fn filter_portal_with_offset(root: &mut OwnedNode, flags: u64) {
    append_notes(root, &[(4, "third"), (5, "closed")]);
    shaped_portal(root, flags, 1, 2);
    portal_filter(root, "Notes::Body ≠ \"closed\"");
}

/// Steps reach a portal's rows from its initial row, numbered where Browse
/// draws them from that row on, whether or not records fill the rows
/// before it:
/// - a portal that does not scroll, the creation row at the top, Initial
///   Row 2 and one row: "first" is not drawn, the creation row is row 2;
/// - a portal that scrolls, Initial Row 2: "first" is not drawn, "second"
///   is row 2, for Go to Field as for Go to Portal Row;
/// - Initial Row 3 on Ship, which has no notes: the creation row at the
///   top is row 3.
#[test]
fn steps_reach_a_portals_rows_from_its_initial_row() {
    for (tag, (flags, rows, initial), record, expected) in [
        (
            "initial-row",
            (0x500, 1, 2),
            1,
            "field 0:2:, first 0:2:, one 101:2:",
        ),
        (
            "initial-row-scrolling",
            (PORTAL_FLAGS, 3, 2),
            1,
            "field 0:2:second, first 0:2:second, one 101:2:second",
        ),
        (
            "initial-row-sparse",
            (0x500, 1, 3),
            2,
            "field 0:3:, first 0:3:, one 101:3:",
        ),
    ] {
        let hosted = host_with(tag, |root| {
            shaped_portal(root, flags, rows, initial);
            add_script(
                root,
                &fixture::script(
                    90,
                    "Initial row",
                    vec![
                        fixture::on(86, true),
                        fixture::go_to_layout(PORTALS),
                        fixture::go_to_record(record),
                        go_to_field(NOTES_OCCURRENCE, BODY),
                        note("$field", ERROR_ROW),
                        go_to_portal_row(1),
                        note("$first", ERROR_ROW),
                        go_to_portal_row_number(&format!("{}", initial - 1)),
                        note("$one", ERROR_ROW),
                        show("\"field \" & $field & \", first \" & $first & \", one \" & $one"),
                    ],
                ),
            );
        });
        let mut app = open(&hosted);
        expect(&mut app, "Initial row", expected);
    }
}

/// `error:row:contents` after the last step.
const ERROR_ROW: &str = "Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \":\" & \
                         Get ( ActiveFieldContents )";

/// A move's destination row, a record being created, stays that record
/// when the field's OnObjectExit deletes a row before it goes: here the
/// saved row whose edit was staged before the records being created.
#[test]
fn a_move_to_a_row_being_created_survives_its_exit_deleting_a_row() {
    let hosted = host_with("draft-identity", |root| {
        new_row_top_portal(root, 5, 1);
        add_object_exit_trigger(root, PORTAL_BODY, 92);
        add_script(
            root,
            &hidden(fixture::script(
                92,
                "Drop exited",
                vec![
                    fixture::with_calc(68, "$$drop"),
                    note("$$drop", "\"\""),
                    without_dialog(104),
                    ScriptStep::new(70),
                    fixture::exit_with("1"),
                ],
            )),
        );
        add_script(
            root,
            &fixture::script(
                91,
                "Draft identity",
                vec![
                    fixture::on(86, true),
                    fixture::go_to_layout(PORTALS),
                    fixture::go_to_record(1),
                    // [creation, first, second]: an edit of "first", then
                    // two records to create, above it.
                    go_to_portal_row_number("2"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, "\"S\""),
                    go_to_portal_row(1),
                    set_field(NOTES_OCCURRENCE, BODY, 0, "\"D\""),
                    go_to_portal_row_number("2"),
                    set_field(NOTES_OCCURRENCE, BODY, 0, "\"E\""),
                    // [D, E, creation, first, second]: from "first" to D,
                    // whose exit deletes "first".
                    go_to_portal_row_number("4"),
                    note("$$drop", "1"),
                    go_to_portal_row(1),
                    note(
                        "$moved",
                        "Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \":\" & \
                         Get ( ActiveFieldContents )",
                    ),
                    show("\"moved \" & $moved"),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Draft identity", "moved 0:1:D");
}

/// Go to Portal Row leaves the field the focus is in first: its
/// OnObjectExit returning False keeps the row.
#[test]
fn an_object_exit_trigger_keeps_the_portal_row() {
    let hosted = host_with("veto", add_exit_trigger);
    let mut app = open(&hosted);
    expect(&mut app, "Veto", "veto 1, allowed 2");
}

/// A portal move may request Select/perform, but an Insert after a
/// refused exit still acts on the original field's selection.
#[test]
fn a_refused_move_into_a_portal_preserves_the_original_selection() {
    let hosted = host_with("portal-selection", |root| {
        add_object_exit_trigger(root, TASK_NAME, KEEP);
        let mut name = go_to_field(OCCURRENCE, NAME);
        name.set_flag(flag::SELECT_ALL, true);
        let mut enter = go_to_field(NOTES_OCCURRENCE, BODY);
        enter.set_flag(flag::SELECT_ALL, true);
        let mut insert = ScriptStep::new(61);
        insert.set_text(0, Some("!"));
        let reading = r#"Get ( LastError ) & "/" & Get ( ActiveSelectionSize )"#;
        add_script(
            root,
            &fixture::script(
                90,
                "Portal selection",
                vec![
                    fixture::on(86, true),
                    fixture::go_to_layout(PORTALS),
                    fixture::go_to_record(1),
                    name,
                    note("$$allow", "0"),
                    go_to_field(NOTES_OCCURRENCE, BODY),
                    note("$kept", reading),
                    note("$$allow", "1"),
                    enter.clone(),
                    note("$allowed", reading),
                    go_to_field(OCCURRENCE, NAME),
                    note("$$allow", "0"),
                    enter,
                    note("$refused", reading),
                    insert,
                    show(
                        r#""selection " & $kept & " " & $allowed & " " & $refused & " " & Tasks::Name"#,
                    ),
                ],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Portal selection",
        "selection 20/11 0/5 20/0 Write tests!",
    );
}

/// A single save can clear the first repetition and fill another.
#[test]
fn a_browse_save_validates_the_proposed_repetitions_of_a_required_global() {
    let hosted = host_with("required-global-repetitions", |root| {
        fixture::add_field(root, TABLE, SETTING, "Setting", 1, 2, 0, 0x1_0000, 0x8);
        fixture::set_field_repetitions(root, TABLE, SETTING, 2);
        let store = portal_store_with(
            PORTAL_FLAGS,
            0,
            field_object(
                PORTAL_EXTRA,
                NOTES_OCCURRENCE,
                EXTRA,
                rect(0.0, 310.0, 20.0, 390.0),
            ),
            repetition_object(
                TASK_SETTING,
                OCCURRENCE,
                SETTING,
                (1, 2),
                rect(140.0, 120.0, 180.0, 320.0),
            ),
        );
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), store),
        );
        add_script(
            root,
            &fixture::script(
                12,
                "Read setting",
                vec![show(
                    r#""setting " & Tasks::Setting & ":" & Tasks::Setting[2]"#,
                )],
            ),
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::wait_until(&mut app, "the global field on Portals", |app| {
        app.state().is_settled() && common::find_text_field(app, "Setting").is_some()
    });
    common::text_field(&app, "Setting").focus();
    app.step();
    app.event(egui::Event::Text("7".into()));
    // The session reload can lag behind either save. Once the edit is
    // accepted, both cells of the same object must show the new values.
    let save = |app: &mut common::App, first: &str, second: &str| {
        common::wait_until(app, "the edit registered", common::unsaved);
        common::save_record(app);
        common::wait_until(app, "the saved global", |app| {
            assert!(app.state().error().is_none(), "{:?}", app.state().error());
            if common::editing(app) {
                return false;
            }
            assert_eq!(
                common::text_field(app, "Setting").value().as_deref(),
                Some(first)
            );
            // Until the related editor returns, the second repetition
            // is painted as text. Its value is unique on this layout.
            if !second.is_empty() {
                assert!(
                    app.output().shapes.iter().any(|s| {
                        matches!(&s.shape, egui::Shape::Text(t) if t.galley.job.text == second)
                    }),
                    "missing second repetition {second}"
                );
            }
            app.state().is_settled()
        });
    };
    save(&mut app, "7", "");

    common::text_field(&app, "Setting").focus();
    app.step();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.key_press(egui::Key::Backspace);
    common::wait_until(
        &mut app,
        "the cleared first repetition and second editor",
        |app| {
            common::unsaved(app)
                && common::find_text_field(app, "Setting")
                    .is_some_and(|f| f.value().unwrap_or_default().is_empty())
                && common::find_text_field(app, "Tasks::Setting").is_some()
        },
    );
    common::text_field(&app, "Tasks::Setting").focus();
    app.step();
    app.event(egui::Event::Text("37".into()));
    save(&mut app, "", "37");
    expect(&mut app, "Read setting", "setting :37");
}

/// Typing only into a text, number or date global and saving writes no record
/// (the value is the session's): OnWindowTransaction does not run for it.
#[test]
fn saving_only_a_typed_global_runs_no_window_transaction() {
    let shot = |app: &mut common::App, name: &str| {
        if let Some(dir) = std::env::var_os("OM_SCREENSHOTS") {
            app.set_render_cursor(false);
            app.render()
                .expect("offscreen render")
                .save(Path::new(&dir).join(format!("{name}.png")))
                .expect("write png");
        }
    };
    for repetition in [1, 2] {
        for (data_type, typed, displayed) in [
            (1, "typed", "typed"),
            (2, "1234.5", "1234.5"),
            (3, "01/02/2003", "01/02/2003"),
            // Times and timestamps keep their text too (calc-values.md,
            // "Stored time and timestamp text").
            (4, "13:30", "13:30"),
            (5, "1/2/2003 13:30", "1/2/2003 13:30"),
        ] {
            let hosted = host_with(&format!("global-only-{data_type}"), |root| {
                fixture::add_field(
                    root, TABLE, SETTING, "Setting", 1, data_type, 0, 0x1_0000, 0,
                );
                fixture::set_field_repetitions(root, TABLE, SETTING, 2);
                if repetition == 2 {
                    let store = om_layout::encode::without_objects(
                        &portal_store(PORTAL_FLAGS),
                        &[TASK_SETTING],
                    )
                    .unwrap();
                    let object = repetition_object(
                        TASK_SETTING,
                        OCCURRENCE,
                        SETTING,
                        (2, 1),
                        rect(140.0, 120.0, 160.0, 320.0),
                    );
                    let store =
                        om_layout::encode::append_to_store(&store, &[TASK_SETTING], &[object]);
                    root.put(
                        &[&[4], &[5], &uint_segment(PORTALS), &[7]],
                        OwnedNode::leaf(Vec::new(), store),
                    );
                    add_script(
                        root,
                        &fixture::script(
                            12,
                            "Read setting",
                            vec![show(
                                "\"setting \" & Tasks::Setting[2] & \":\" & Tasks::Setting",
                            )],
                        ),
                    );
                }
            });
            let before = stored(&hosted, TABLE, &[(NAME, 1), (CODE, 1)]);
            let mut app = open(&hosted);
            expect(&mut app, "Show portals", "on Portals");
            let kind = match data_type {
                3 => "date",
                4 => "time",
                5 => "timestamp",
                _ => "number",
            };
            if data_type != 1 {
                shot(&mut app, &format!("{kind}-global-before-entry"));
            }
            let label = if repetition == 1 {
                "Setting"
            } else {
                "Tasks::Setting"
            };
            common::text_field(&app, label).focus();
            app.step();
            app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
            common::text_field(&app, label).type_text(typed);
            app.run_steps(2);
            common::save_record(&mut app);
            wait_saved(&mut app);
            if data_type != 1 {
                shot(&mut app, &format!("{kind}-global-after-save"));
            }
            expect(&mut app, "Status", "status 0:::first/second tx ");
            expect(&mut app, "Read setting", &format!("setting {displayed}:"));
            assert_eq!(stored(&hosted, TABLE, &[(NAME, 1), (CODE, 1)]), before);
            let mut other = hosted.opened();
            let data = other
                .calc_data(&[CalcNeed::Globals { table: TABLE }])
                .unwrap();
            assert!(data.globals[&TABLE]
                .get(SETTING, 1)
                .is_none_or(|value| value.is_empty()));
            assert!(data.globals[&TABLE]
                .get(SETTING, 2)
                .is_none_or(|value| value.is_empty()));
            other.close();
            if data_type >= 3 {
                common::text_field(&app, label).focus();
                app.step();
                app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
                common::text_field(&app, label).type_text("not a date");
                app.run_steps(2);
                common::save_record(&mut app);
                common::wait_until(&mut app, "invalid global date refused", |app| {
                    app.state().error().is_some() && !app.state().script_running()
                });
                assert_eq!(
                    app.state().error(),
                    Some(match data_type {
                        4 => "Field Setting requires a valid time.",
                        5 => "Field Setting requires a valid date and time.",
                        _ => "Field Setting requires a valid date.",
                    })
                );
                assert_eq!(
                    common::text_field(&app, label).accesskit_node().value(),
                    Some("not a date".into())
                );
                shot(&mut app, "date-global-refused");
                assert_eq!(stored(&hosted, TABLE, &[(NAME, 1), (CODE, 1)]), before);
            }
        }
    }
    // A number or date global validated by its entry rules is offered, its
    // typing checked as it is applied; one validated by calculation, or
    // prohibiting user modification, is not.
    for (tag, data_type, options, validation, offered) in [
        ("validated", 2, 0x1_0000, 0x1000, true),
        ("calculated", 2, 0x1_0000, 0x1, false),
        ("prohibited", 2, 0x1_0100, 0, false),
        ("date-validated", 3, 0x1_0000, 0x2000, true),
        ("date-calculated", 3, 0x1_0000, 0x1, false),
        ("date-prohibited", 3, 0x1_0100, 0, false),
    ] {
        let hosted = host_with(tag, |root| {
            fixture::add_field(
                root, TABLE, SETTING, "Setting", 1, data_type, 0, options, validation,
            );
            // Its formula, so the table's other fields are planned and only
            // the global is left out.
            if validation & 0x1 != 0 {
                let mut names = fixture::names();
                names.add_field(TABLE, SETTING, "Setting");
                let formula = "not IsEmpty ( Setting )";
                fixture::add_formula(root, &names, (TABLE, OCCURRENCE), SETTING, 0x19, formula);
            }
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        assert_eq!(
            common::find_text_field(&app, "Setting").is_some(),
            offered,
            "{tag}"
        );
        assert!(common::find_text_field(&app, "Name").is_some(), "{tag}");
        // Numeric only: the ordinary save refuses other typing, and the
        // field keeps it.
        if tag == "validated" {
            common::text_field(&app, "Setting").focus();
            app.step();
            common::text_field(&app, "Setting").type_text("12abc");
            app.run_steps(2);
            common::save_record(&mut app);
            common::wait_until(&mut app, "non-numeric global refused", |app| {
                app.state().error().is_some() && !app.state().script_running()
            });
            assert!(
                app.state().error().is_some_and(|e| e.contains("Setting")),
                "{:?}",
                app.state().error()
            );
            assert_eq!(
                common::text_field(&app, "Setting").accesskit_node().value(),
                Some("12abc".into())
            );
        }
    }
}

/// Browse types into later repetitions, each into its own cell: a field
/// object showing Tasks::Status's repetitions 2 and 3 gives each its own
/// editor, the first takes "ab", and a portal row's Notes::Extra[2]
/// "later". The record and its related record are saved in one commit,
/// with the other repetitions unchanged, and a later repetition keeps its
/// field's validation (#185).
#[test]
fn browse_repetitions_keep_their_cell_and_share_one_record_commit() {
    // Tasks::Status, repetitions 2 and 3, in Tasks::Setting's place, and
    // the portal's Notes::Extra showing its second repetition.
    let repetitions = |root: &mut OwnedNode| {
        let store = portal_store_with(
            PORTAL_FLAGS,
            0,
            repetition_object(
                PORTAL_EXTRA,
                NOTES_OCCURRENCE,
                EXTRA,
                (2, 1),
                rect(0.0, 310.0, 20.0, 390.0),
            ),
            repetition_object(
                TASK_SETTING,
                OCCURRENCE,
                STATUS,
                (2, 2),
                rect(140.0, 120.0, 180.0, 220.0),
            ),
        );
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), store),
        );
    };
    let hosted = host_with("browse-repetitions", repetitions);
    let extra = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Notes::Extra")
    };
    // Tasks::Status[2] and [3].
    let later = || {
        By::new()
            .role(egui::accesskit::Role::TextInput)
            .label("Tasks::Status")
    };
    let shown = |app: &common::App| {
        app.query_all(later())
            .next()
            .and_then(|n| n.accesskit_node().value())
    };
    // The record may still be redrawing after a save or a script.
    let wait_for_status = |app: &mut common::App, value: &str| {
        common::wait_until(app, "the saved repetition in its editor", |app| {
            app.state().is_settled() && shown(app).as_deref() == Some(value)
        });
    };
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::wait_until(&mut app, "later repetition editors", |app| {
        app.query_all(later()).count() == 2 && app.query_all(extra()).count() == 3
    });
    // Each half of the object, stacked.
    let rects: Vec<egui::Rect> = app.query_all(later()).map(|n| n.rect()).collect();
    assert!(
        rects[1].top() - rects[0].top() > 15.0 && rects[0].height() < 25.0,
        "{rects:?}"
    );
    retype(&mut app, "Code", "b");
    app.query_all(later()).next().unwrap().focus();
    app.step();
    app.query_all(later()).next().unwrap().type_text("ab");
    app.run_steps(2);
    // The first portal row's Notes::Extra[2]: note 2, "first".
    app.query_all(extra()).next().unwrap().focus();
    app.step();
    app.query_all(extra()).next().unwrap().type_text("later");
    app.run_steps(2);
    common::save_record(&mut app);
    wait_saved(&mut app);
    let own = stored(
        &hosted,
        TABLE,
        &[(CODE, 1), (STATUS, 1), (STATUS, 2), (STATUS, 3)],
    );
    assert_eq!(own[0].1, ["b", "", "ab", ""]);
    let notes = stored(&hosted, NOTES, &[(extra_raw(), 1), (extra_raw(), 2)]);
    assert_eq!(
        notes
            .iter()
            .find(|(id, _)| *id == 2)
            .map(|(_, v)| v.clone()),
        Some(vec![String::new(), "later".to_owned()])
    );
    assert_eq!(
        notes
            .iter()
            .find(|(id, _)| *id == 3)
            .map(|(_, v)| v.clone()),
        Some(vec![String::new(), String::new()])
    );
    expect(&mut app, "Status", "status 0:b:ab:first/second tx 1");
    wait_for_status(&mut app, "ab");
    // A later repetition keeps its field's validation (3 characters).
    app.query_all(later()).next().unwrap().focus();
    app.step();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.query_all(later()).next().unwrap().type_text("long");
    app.run_steps(2);
    common::save_record(&mut app);
    common::wait_until(&mut app, "later repetition validation", |app| {
        app.state().error().is_some()
    });
    assert!(app.state().error().unwrap().contains("3"));
    assert_eq!(stored(&hosted, TABLE, &[(STATUS, 2)])[0].1, ["ab"]);
    // Its editor keeps the refused typing once the record is drawn again.
    common::wait_until(&mut app, "the refused repetition's typing", |app| {
        app.query_all(later())
            .next()
            .and_then(|n| n.accesskit_node().value())
            .as_deref()
            == Some("long")
    });

    // Only Status[2] typed, and its OnObjectSave setting it again: the
    // commit stores the script's value, not the typing it replaced, and
    // the editor shows it.
    let hosted = host_with("browse-repetitions-script", |root| {
        repetitions(root);
        add_object_triggers(
            root,
            TASK_SETTING,
            &[(TriggerEvent::ObjectSave, UPPER_STATUS)],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::wait_until(&mut app, "later repetition editors", |app| {
        app.query_all(later()).count() == 2
    });
    app.query_all(later()).next().unwrap().focus();
    app.step();
    app.query_all(later()).next().unwrap().type_text("ab");
    app.run_steps(2);
    // Leaving the box runs its OnObjectSave: the script's value shows at
    // once, before the record is committed.
    app.key_press(egui::Key::Tab);
    common::wait_until(&mut app, "the script's value", |app| {
        app.state().is_settled() && shown(app).as_deref() == Some("AB")
    });
    assert_eq!(stored(&hosted, TABLE, &[(STATUS, 2)])[0].1, [""]);
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(
        stored(&hosted, TABLE, &[(STATUS, 1), (STATUS, 2), (STATUS, 3)])[0].1,
        ["", "AB", ""]
    );
    wait_for_status(&mut app, "AB");
    // Typing after it and leaving: the script sets "ABC", uncommitted.
    // Entered again, the box opens with the script's value, not the stored
    // one, and typing goes on from it.
    app.query_all(later()).next().unwrap().focus();
    app.step();
    app.key_press(egui::Key::End);
    app.query_all(later()).next().unwrap().type_text("c");
    app.run_steps(2);
    assert_eq!(shown(&app).as_deref(), Some("ABc"));
    app.key_press(egui::Key::Tab);
    common::wait_until(&mut app, "the script's ABC", |app| {
        app.state().is_settled() && shown(app).as_deref() == Some("ABC")
    });
    app.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Tab);
    app.event(egui::Event::Text("d".into()));
    app.run_steps(2);
    assert_eq!(shown(&app).as_deref(), Some("ABCd"));
    // Erased back to the stored value, the box still replaces the
    // script's value.
    app.key_press(egui::Key::Backspace);
    app.key_press(egui::Key::Backspace);
    app.run_steps(2);
    assert_eq!(shown(&app).as_deref(), Some("AB"));
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(stored(&hosted, TABLE, &[(STATUS, 2)])[0].1, ["AB"]);
    wait_for_status(&mut app, "AB");

    // Its OnObjectSave setting a global of another table whose field has
    // Status's id: the typing in Status[2] stays and is saved.
    let hosted = host_with("browse-repetitions-other-global", |root| {
        repetitions(root);
        fixture::add_field(root, NOTES, STATUS, "gStatus", 1, 1, 0, 0x1_0000, 0);
        fixture::set_field_repetitions(root, NOTES, STATUS, 2);
        add_object_triggers(
            root,
            TASK_SETTING,
            &[(TriggerEvent::ObjectSave, NOTE_GLOBAL)],
        );
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    common::wait_until(&mut app, "later repetition editors", |app| {
        app.query_all(later()).count() == 2
    });
    app.query_all(later()).next().unwrap().focus();
    app.step();
    app.query_all(later()).next().unwrap().type_text("ab");
    app.run_steps(2);
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(
        stored(&hosted, TABLE, &[(STATUS, 1), (STATUS, 2), (STATUS, 3)])[0].1,
        ["", "ab", ""]
    );
}

/// A commit in one window shows in the file's other windows: the first
/// window reads the record W2 changed again.
#[test]
fn a_commit_in_one_window_refreshes_the_others() {
    let hosted = host("windows");
    let mut app = open(&hosted);
    expect(&mut app, "Second window", "back 0:Tasks");
    common::wait_until(&mut app, "both windows' Code", |app| {
        let codes: Vec<String> = app
            .query_all(
                By::new()
                    .role(egui::accesskit::Role::TextInput)
                    .label("Code"),
            )
            .map(|n| n.accesskit_node().value().unwrap_or_default())
            .collect();
        codes == ["w2", "w2"]
    });
}

/// OnRecordCommit is a UI pre-event trigger. Its Action is delivered
/// before its Finished event, so the save it releases queues behind it.
fn add_commit_gate(root: &mut OwnedNode) {
    let event = TriggerEvent::RecordCommit.id();
    let record = om_layout::triggers::encode_record(&om_layout::ScriptTrigger {
        event,
        script: Some(21),
        file_reference: None,
        external: false,
        modes: 1,
        option: 0,
        extra: Vec::new(),
        parameter: None,
    });
    let layout = uint_segment(PORTALS);
    let event_key = uint_segment(u64::from(event));
    root.put(
        &[&[4], &[5], &layout, &[0x30], &[4]],
        OwnedNode::leaf(Vec::new(), 1u16.to_be_bytes().to_vec()),
    );
    root.put(
        &[&[4], &[5], &layout, &[0x30], &[5], &event_key, &[1]],
        OwnedNode::leaf(Vec::new(), record),
    );
}

fn run_without_dialog(app: &mut common::App, name: &str) {
    run_script(app, name);
    common::wait_until(app, "the script", |app| !app.state().script_running());
}

/// Wait until the commit gate (OnRecordCommit, script 21) that an action
/// after the window's `started`th script start runs has run and ended. The
/// action starts it only once the record's field exit is through, a frame
/// or more later, so a wait for no running script alone can pass before it
/// starts; and the window discards the user's next menu command while it
/// runs (#544).
fn wait_commit_gate(app: &mut common::App, started: usize, what: &str) {
    common::wait_until(app, what, |app| {
        app.state().scripts_started()[started..]
            .iter()
            .any(|start| start == "RecordCommit 21")
            && !app.state().script_running()
    });
}

#[test]
fn a_trigger_released_save_finishes_before_navigation_and_rearms_the_trigger() {
    let hosted = host_with("commit-navigation", add_commit_gate);
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Allow commit");
    leave(&mut app);
    common::click(&mut app, "Next");
    wait_saved(&mut app);
    common::wait_until(&mut app, "the next record after the worker commit", |app| {
        common::record_number(app) == "2"
    });
    assert_eq!(left_values(&hosted).0[..2], ["a", "ab"]);
    // One trigger when leaving record 1; the worker commit consumes the
    // prior approval instead of firing a second copy.
    expect(&mut app, "Show commits", "commits 1");
    run_without_dialog(&mut app, "Refuse commit");
    common::text_field(&app, "Code").focus();
    app.step();
    common::text_field(&app, "Code").type_text("vetoed");
    app.run_steps(2);
    let started = app.state().scripts_started().len();
    common::save_record(&mut app);
    wait_commit_gate(&mut app, started, "the veto");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    expect(&mut app, "Show commits", "commits 2");
    assert_eq!(stored(&hosted, TABLE, &[(CODE, 1)])[1].1, [""]);
}

#[test]
fn deleting_the_first_related_row_moves_scalar_reads_and_writes_to_the_next_one() {
    let hosted = host("delete-then-edit");
    let mut app = open(&hosted);
    expect(
        &mut app,
        "Delete then edit first",
        "first second, list second, written 0:after, count 1",
    );
    assert_eq!(
        stored(&hosted, NOTES, &[(BODY, 1)]),
        [(1, vec!["Hi".to_owned()]), (3, vec!["after".to_owned()]),]
    );
}

fn add_mode_gates(root: &mut OwnedNode) {
    add_commit_gate(root);
    let event = TriggerEvent::ModeExit.id();
    let record = om_layout::triggers::encode_record(&om_layout::ScriptTrigger {
        event,
        script: Some(31),
        file_reference: None,
        external: false,
        modes: 1,
        option: 0,
        extra: Vec::new(),
        parameter: None,
    });
    let layout = uint_segment(PORTALS);
    let key = uint_segment(u64::from(event));
    root.put(
        &[&[4], &[5], &layout, &[0x30], &[4]],
        OwnedNode::leaf(Vec::new(), 2u16.to_be_bytes().to_vec()),
    );
    root.put(
        &[&[4], &[5], &layout, &[0x30], &[5], &key, &[1]],
        OwnedNode::leaf(Vec::new(), record),
    );
}
fn enter_find(app: &mut common::App) {
    common::open_menu(app, "View");
    common::click(app, "Find Mode");
}
fn wait_find(app: &mut common::App) {
    common::wait_until(app, "Find mode after saving", |app| {
        app.state().mode() == om_gui::Mode::Find
            && !app.state().script_running()
            && common::find_text_field(app, "Name").is_some()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

#[test]
fn entering_find_commits_repetitions_and_related_edits_once_before_changing_mode() {
    let hosted = host_with("mode-save", add_mode_gates);
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Allow mode");
    leave(&mut app);
    enter_find(&mut app);
    wait_find(&mut app);
    assert_eq!(
        left_values(&hosted),
        (
            vec!["a".into(), "ab".into(), String::new()],
            "pending".into()
        )
    );
    // Perform Find and a later commit cannot revive the old drafts.
    common::fill(&mut app, "Name", "Write tests");
    common::click(&mut app, "Perform Find");
    common::wait_until(&mut app, "the find", |app| {
        app.state().is_settled() && app.state().mode() == om_gui::Mode::Browse
    });
    expect(&mut app, "Show gates", "gates 1:1");
    expect(&mut app, "Status", "status 0:a:ab:pending/second tx 1");
}

#[test]
fn a_commit_veto_keeps_browse_mode_and_the_pending_record() {
    let hosted = host_with("mode-commit-veto", add_mode_gates);
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Allow mode");
    leave(&mut app);
    run_without_dialog(&mut app, "Refuse commit");
    let before = left_values(&hosted);
    let started = app.state().scripts_started().len();
    enter_find(&mut app);
    wait_commit_gate(&mut app, started, "the commit veto");
    assert_eq!(app.state().mode(), om_gui::Mode::Browse);
    assert_eq!(left_values(&hosted), before);
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    expect(&mut app, "Show gates", "gates 1:");
    run_without_dialog(&mut app, "Allow mode");
    enter_find(&mut app);
    wait_find(&mut app);
}

#[test]
fn a_mode_exit_veto_leaves_every_pending_change_uncommitted() {
    let hosted = host_with("mode-exit-veto", add_mode_gates);
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Refuse mode");
    leave(&mut app);
    let before = left_values(&hosted);
    enter_find(&mut app);
    common::wait_until(&mut app, "the mode veto", |app| {
        !app.state().script_running()
    });
    assert_eq!(app.state().mode(), om_gui::Mode::Browse);
    assert_eq!(left_values(&hosted), before);
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    expect(&mut app, "Show gates", "gates 1:1");
    run_without_dialog(&mut app, "Allow mode");
    enter_find(&mut app);
    wait_find(&mut app);
}

#[test]
fn a_user_save_keeps_a_scripts_new_record_and_its_repetitions() {
    let hosted = host("worker-new-save");
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Leave new");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    common::save_record(&mut app);
    wait_saved(&mut app);
    let rows = stored(&hosted, TABLE, &[(NAME, 1), (STATUS, 2)]);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows.last().unwrap().1, ["New task", "new"]);
}

#[test]
fn a_user_revert_removes_a_scripts_new_record() {
    let hosted = host("worker-new-revert");
    let before = stored(&hosted, TABLE, &[(NAME, 1)]);
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Leave new");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    common::revert_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), before);
}

#[test]
fn performing_find_after_a_ui_mode_change_keeps_pending_related_and_repeating_edits() {
    let hosted = host("mode-save-without-triggers");
    let mut app = open(&hosted);
    leave(&mut app);
    enter_find(&mut app);
    wait_find(&mut app);
    common::fill(&mut app, "Name", "Write tests");
    common::click(&mut app, "Perform Find");
    common::wait_until(&mut app, "the completed find", |app| {
        app.state().is_settled() && app.state().mode() == om_gui::Mode::Browse
    });
    assert_eq!(
        left_values(&hosted),
        (
            vec!["a".into(), "ab".into(), String::new()],
            "pending".into()
        )
    );
}

/// The Portals windows of "Two portal windows": window 1 ("Tasks") on
/// task 1 with Code set by the script and not committed, W2 in front on
/// its own found set (task 1 omitted).
fn two_portal_windows(tag: &str) -> (hosted::Hosted, common::App) {
    let hosted = host_with(tag, |root| {
        add_layout_trigger(root, TriggerEvent::RecordCommit, "commit")
    });
    let mut app = open(&hosted);
    run_script(&mut app, "Two portal windows");
    common::wait_until(
        &mut app,
        "both rendered windows and the pending edit",
        |app| {
            !app.state().script_running()
                && app.state().is_settled()
                && app
                    .query_all(
                        By::new()
                            .role(egui::accesskit::Role::TextInput)
                            .label("Code"),
                    )
                    .next()
                    .and_then(|field| field.value())
                    .as_deref()
                    == Some("w1")
        },
    );
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    assert_eq!(app.state_mut().window_titles()[0], "W2");
    (hosted, app)
}

/// Click the control `label` of the window behind the front one (the
/// root window, drawn first). The test backend embeds the windows in one
/// screen, the front one over the others, so the click goes to the
/// control itself (AccessKit), as a click in that window's own native
/// window would.
fn click_behind(app: &mut common::App, label: &str) {
    common::wait_until(app, label, |app| {
        app.query_all(By::new().role(egui::accesskit::Role::Button).label(label))
            .next()
            .is_some_and(|button| !button.accesskit_node().is_disabled())
    });
    app.query_all(By::new().role(egui::accesskit::Role::Button).label(label))
        .next()
        .unwrap_or_else(|| panic!("no {label}"))
        .click_accesskit();
    app.run_steps(2);
}

fn wait_quiet(app: &mut common::App) {
    common::wait_until(app, "the window to settle", |app| {
        !app.state().script_running() && !common::saving(app)
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// A quiet frame can occur before the worker starts the queued save.
/// Wait for its observable completion: the root window's record position
/// and the value independently read from the synthetic server. The tests
/// still assert the full stored rows and both windows' script context.
fn wait_behind_commit(hosted: &hosted::Hosted, app: &mut common::App, number: &str) {
    common::wait_until(app, "the background commit and record position", |app| {
        app.query_all(
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Record Number"),
        )
        .next()
        .and_then(|field| field.value())
        .as_deref()
            == Some(number)
            && codes(hosted) == ["w1", ""]
    });
    wait_quiet(app);
}

/// Next in the window behind the front one: its OnRecordCommit runs, its
/// record (not the front window's) is committed and it goes to its next
/// record; the front window stays on its own found set and record.
#[test]
fn next_behind_the_front_window_commits_and_moves_that_window() {
    let (hosted, mut app) = two_portal_windows("held-next");
    click_behind(&mut app, "Next");
    wait_behind_commit(&hosted, &mut app, "2");
    assert_eq!(
        stored(&hosted, TABLE, &[(CODE, 1)]),
        [(1, vec!["w1".to_owned()]), (2, vec![String::new()])]
    );
    expect(&mut app, "Where", "where 2/2/Ship 1/1/Ship events commit;");
}

/// Replace the text of the field labelled `label` by typing, and wait
/// until the window has taken the edit.
///
/// On a hosted file a record's first change waits for the host to lock
/// the record (`record.prepare_edit`). Until the answer comes the typing
/// is not yet the record's: the record counts nothing unsaved, and a save
/// or move asked for meanwhile is held until the lock is granted. A
/// [`wait_saved`] right after such a save then returned before the save
/// started, and the test read the old value on a loaded machine
/// ([#562](https://github.com/OpenMaker-Dev/openmaker/issues/562)).
fn retype(app: &mut common::App, label: &str, text: &str) {
    common::text_field(app, label).focus();
    app.step();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    common::text_field(app, label).type_text(text);
    app.run_steps(2);
    common::wait_until(app, "the edit taken", common::unsaved);
}

/// The Portals layout on task 1 with the given layout triggers (each
/// logged by [`COUNT`] in `$$events`), the events of getting there
/// cleared.
fn portals_with_triggers(
    tag: &str,
    triggers: &'static [(TriggerEvent, &'static str)],
) -> (hosted::Hosted, common::App) {
    let hosted = host_with(tag, |root| {
        for (event, name) in triggers {
            add_layout_trigger(root, *event, name);
        }
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    run_without_dialog(&mut app, "Reset events");
    (hosted, app)
}

/// The user's typed record saved by Next: OnRecordCommit runs, the next
/// record's OnRecordLoad runs after the save (OnWindowTransaction, which
/// starts after it, does not drop it), and the next record's own typed
/// save runs OnRecordCommit again.
#[test]
fn a_typed_save_on_next_runs_record_load_and_rearms_record_commit() {
    let (hosted, mut app) = portals_with_triggers(
        "typed-next",
        &[
            (TriggerEvent::RecordCommit, "commit"),
            (TriggerEvent::RecordLoad, "load"),
        ],
    );
    retype(&mut app, "Code", "x");
    common::click(&mut app, "Next");
    wait_saved(&mut app);
    common::wait_until(&mut app, "record 2", |app| {
        common::record_number(app) == "2"
    });
    retype(&mut app, "Code", "y");
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(
        stored(&hosted, TABLE, &[(CODE, 1)]),
        [(1, vec!["x".to_owned()]), (2, vec!["y".to_owned()])]
    );
    expect(&mut app, "Show events", "events commit;load;commit; tx 2");
}

/// A typed save refused on the way to another layout keeps the record and
/// the layout; trying again runs OnLayoutExit again.
#[test]
fn a_refused_typed_save_on_leaving_the_layout_runs_its_exit_again_on_retry() {
    let (hosted, mut app) =
        portals_with_triggers("typed-layout-retry", &[(TriggerEvent::LayoutExit, "exit")]);
    // Code is validated Always: at most 3 characters.
    retype(&mut app, "Code", "toolong");
    common::select_layout(&mut app, "Tasks");
    common::wait_until(&mut app, "the refusal", |app| {
        app.state().error().is_some() && !app.state().script_running()
    });
    common::click(&mut app, "OK");
    app.run_steps(2);
    assert!(
        common::find_text_field(&app, "Code").is_some(),
        "still on Portals"
    );
    retype(&mut app, "Code", "ok");
    common::select_layout(&mut app, "Tasks");
    common::wait_until(&mut app, "the Tasks layout", |app| {
        common::find_text_field(app, "Code").is_none() && !app.state().script_running()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    assert_eq!(stored(&hosted, TABLE, &[(CODE, 1)])[0].1, ["ok"]);
    expect(&mut app, "Show events", "events exit;exit; tx 1");
}

/// Entering Find mode saves the user's typing after OnRecordCommit and
/// OnModeExit; back in Browse mode the next typed save runs OnRecordCommit
/// again.
#[test]
fn a_typed_save_before_find_mode_rearms_record_commit_back_in_browse() {
    let (hosted, mut app) = portals_with_triggers(
        "typed-find",
        &[
            (TriggerEvent::RecordCommit, "commit"),
            (TriggerEvent::ModeExit, "mode"),
        ],
    );
    retype(&mut app, "Code", "f1");
    enter_find(&mut app);
    common::wait_until(&mut app, "Find mode", |app| {
        app.state().mode() == om_gui::Mode::Find && !app.state().script_running()
    });
    assert_eq!(stored(&hosted, TABLE, &[(CODE, 1)])[0].1, ["f1"]);
    common::open_menu(&mut app, "View");
    common::click(&mut app, "Browse Mode");
    common::wait_until(&mut app, "Browse mode", |app| {
        app.state().mode() == om_gui::Mode::Browse
            && !app.state().script_running()
            && common::find_text_field(app, "Code").is_some()
    });
    retype(&mut app, "Code", "f2");
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(stored(&hosted, TABLE, &[(CODE, 1)])[0].1, ["f2"]);
    expect(
        &mut app,
        "Show events",
        "events commit;mode;mode;commit; tx 2",
    );
}

/// Window 1 ("Tasks", in front) on task 1 and W2 on task 2, each with
/// Code set by the script and not committed: "w1", and `w2` in W2.
fn dirty_windows(id: u64, name: &str, w2: &str) -> Script {
    fixture::script(
        id,
        name,
        vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
            new_window("W2"),
            fixture::go_to_record(2),
            set_field(OCCURRENCE, CODE, 0, &format!("\"{w2}\"")),
            select_window("Tasks"),
            set_field(OCCURRENCE, CODE, 0, "\"w1\""),
        ],
    )
}

fn codes(hosted: &hosted::Hosted) -> Vec<String> {
    stored(hosted, TABLE, &[(CODE, 1)])
        .into_iter()
        .map(|(_, v)| v[0].clone())
        .collect()
}

/// File > Close closes every window of the file, each committing what
/// was left on its record first (the window behind the front one too).
#[test]
fn closing_the_file_commits_every_windows_record_first() {
    let hosted = host("close-dirty");
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Dirty windows");
    assert_eq!(app.state_mut().window_titles().len(), 2);
    open_root_menu(&mut app, "File");
    app.get_by_role_and_label(egui::accesskit::Role::Button, "Close")
        .click();
    common::wait_until(&mut app, "the file to close", |app| {
        !app.state().is_open() && !app.state().script_running()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    assert_eq!(codes(&hosted), ["w1", "w2"]);
}

/// A window whose record cannot be committed stops closing the file: it
/// stays open with its changes; the window closed before it kept its own.
#[test]
fn a_refused_commit_stops_closing_the_file_with_that_window_open() {
    let hosted = host("close-refused");
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Dirty refusal");
    open_root_menu(&mut app, "File");
    app.get_by_role_and_label(egui::accesskit::Role::Button, "Close")
        .click();
    common::wait_until(&mut app, "the refusal", |app| {
        app.state().error().is_some() && !app.state().script_running()
    });
    common::click(&mut app, "OK");
    app.run_steps(2);
    assert!(app.state().is_open());
    assert_eq!(app.state_mut().window_titles(), ["W2"]);
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    assert_eq!(
        common::find_text_field(&app, "Code")
            .and_then(|f| f.value())
            .as_deref(),
        Some("toolong")
    );
    assert_eq!(codes(&hosted), ["w1", ""]);
}

/// The root window's close box quits as Quit does: every window commits
/// and closes first.
#[test]
fn the_root_close_box_commits_every_window_before_quitting() {
    let hosted = host("close-box");
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Dirty windows");
    app.input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    app.step();
    common::wait_until(&mut app, "every window to close", |app| {
        !app.state().is_open() && !app.state().script_running()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    assert_eq!(codes(&hosted), ["w1", "w2"]);
}

/// A file opened after another one closed starts from a fresh window: not
/// the closed window's title or hidden toolbar.
#[test]
fn a_file_opened_again_starts_from_a_fresh_window() {
    let hosted = host("reopen");
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Restyle");
    assert_eq!(app.state_mut().window_titles(), ["Renamed"]);
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the file to close", |app| !app.state().is_open());
    // The Hosts form keeps what was entered but the password.
    common::fill(&mut app, "Password", PASSWORD);
    common::click(&mut app, "Open");
    common::wait_until(&mut app, "the file again", |app| app.state().is_settled());
    assert_eq!(app.state_mut().window_titles(), ["Tasks (127.0.0.1)"]);
    assert!(
        app.query(By::new().label("Show All")).is_some(),
        "toolbar shown"
    );
}

/// Open the menu `menu` of the root window, drawn first.
fn open_root_menu(app: &mut common::App, menu: &str) {
    app.query_all(By::new().role(egui::accesskit::Role::Button).label(menu))
        .next()
        .unwrap()
        .click();
    app.run_steps(2);
}

/// Closing the file runs OnWindowClose for each window in turn (here from
/// the layout's trigger cache, which the window consults as the file's):
/// the first window closes after committing, the second one's veto stops
/// closing the file with that window open and its changes kept.
#[test]
fn each_window_runs_its_close_trigger_and_a_veto_stops_closing_the_file() {
    let hosted = host_with("close-triggers", |root| {
        add_layout_trigger_script(root, TriggerEvent::WindowClose, CLOSE_GATE, "close")
    });
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Dirty windows");
    open_root_menu(&mut app, "File");
    app.get_by_role_and_label(egui::accesskit::Role::Button, "Close")
        .click();
    common::wait_until(&mut app, "the veto", |app| {
        !app.state().script_running() && app.query(By::new().label("W2")).is_none()
    });
    app.run_steps(4);
    assert!(app.state().is_open());
    assert_eq!(app.state_mut().window_titles(), ["W2"]);
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    assert_eq!(codes(&hosted), ["w1", ""]);
    expect(&mut app, "Show events", "events close;close; tx 1");
}

/// The script that opens a second window, "W2" on record 2, and leaves
/// "Tasks" on record 1 in front, without changing either record.
const TWO_WINDOWS: u64 = 92;

fn two_windows() -> Script {
    fixture::script(
        TWO_WINDOWS,
        "Two windows",
        vec![
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
            new_window("W2"),
            fixture::go_to_record(2),
            select_window("Tasks"),
        ],
    )
}

/// A close trigger whose script closes its own file (Close File), after
/// opening a window or not, or exits the application, after closing its
/// own window or not, closes the file: the close it takes over does not
/// run the trigger again, which would run the script again without end.
#[test]
fn a_close_trigger_that_closes_its_file_closes_it_once() {
    const CLOSE_ITSELF: u64 = 90;
    for (tag, steps, quit, two) in [
        (
            "close-file-trigger",
            vec![ScriptStep::new(34)],
            false,
            false,
        ),
        (
            "new-window-close-file-trigger",
            vec![new_window("Extra"), ScriptStep::new(34)],
            false,
            false,
        ),
        ("exit-app-trigger", vec![ScriptStep::new(44)], true, false),
        (
            "own-window-exit-app-trigger",
            vec![
                ScriptStep::new(121),
                new_window("Extra"),
                ScriptStep::new(44),
            ],
            true,
            true,
        ),
    ] {
        let hosted = host_with(tag, |root| {
            add_layout_trigger_script(root, TriggerEvent::WindowClose, CLOSE_ITSELF, "close");
            add_script(root, &fixture::script(CLOSE_ITSELF, "Close itself", steps));
            add_script(root, &two_windows());
        });
        let mut app = open(&hosted);
        expect(&mut app, "Show portals", "on Portals");
        if two {
            run_without_dialog(&mut app, "Two windows");
        }
        if quit {
            app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Q);
        } else {
            open_root_menu(&mut app, "File");
            app.get_by_role_and_label(egui::accesskit::Role::Button, "Close")
                .click();
        }
        common::wait_until(&mut app, "the file to close", |app| {
            !app.state().is_open() && !app.state().script_running()
        });
        assert!(
            app.state().error().is_none(),
            "{tag}: {:?}",
            app.state().error()
        );
    }
}

/// A script that freezes its window, sets a field there, selects another
/// window and runs Close File, run as a close trigger or from the Scripts
/// menu: its window still commits what the script left, which the worker
/// sends only as the script ends.
#[test]
fn close_file_keeps_a_frozen_window_s_edit() {
    const FREEZE_AND_CLOSE: u64 = 91;
    for trigger in [true, false] {
        let tag = if trigger {
            "frozen-close-file-trigger"
        } else {
            "frozen-close-file-script"
        };
        let hosted = host_with(tag, |root| {
            if trigger {
                add_layout_trigger_script(
                    root,
                    TriggerEvent::WindowClose,
                    FREEZE_AND_CLOSE,
                    "close",
                );
            }
            let steps = vec![
                ScriptStep::new(79),
                set_field(OCCURRENCE, CODE, 0, "\"fz\""),
                select_window("W2"),
                ScriptStep::new(34),
            ];
            add_script(
                root,
                &fixture::script(FREEZE_AND_CLOSE, "Freeze and close", steps),
            );
            add_script(root, &two_windows());
        });
        let mut app = open(&hosted);
        run_without_dialog(&mut app, "Two windows");
        // The close trigger is the Portals layout's, and "Two windows" can
        // finish before "Tasks" receives that layout. Until it arrives the
        // window knows no layout trigger: File > Close would close the file
        // without running "Freeze and close", leaving nothing to commit
        // ([#2237](https://github.com/OpenMaker-Dev/openmaker/issues/2237)).
        common::wait_until(&mut app, "Tasks on the Portals layout", |app| {
            app.state().window_name().starts_with("Tasks") && app.state().is_settled()
        });
        if trigger {
            open_root_menu(&mut app, "File");
            app.get_by_role_and_label(egui::accesskit::Role::Button, "Close")
                .click();
        } else {
            run_script(&mut app, "Freeze and close");
        }
        common::wait_until(&mut app, "the file to close", |app| {
            !app.state().is_open() && !app.state().script_running()
        });
        assert!(
            app.state().error().is_none(),
            "{tag}: {:?}",
            app.state().error()
        );
        // Code takes at most 3 characters.
        assert_eq!(codes(&hosted)[0], "fz", "{tag}");
    }
}

/// Run `script` and wait until it pauses.
fn run_to_pause(app: &mut common::App, script: &str) {
    run_script(app, script);
    common::wait_until(app, "the pause", |app| app.state().script_paused());
}

/// While a script is paused, run `script` on top of it and check its
/// dialog shows `expected`; the paused script stays paused.
fn expect_paused(app: &mut common::App, script: &str, expected: &str) {
    run_script(app, script);
    let start = expected.split(' ').next().unwrap_or_default().to_owned() + " ";
    common::wait_until(app, "the dialog", |app| {
        app.query(By::new().label_contains(&start)).is_some()
    });
    let shown = app
        .query(By::new().label_contains(&start))
        .map(|n| {
            let node = n.accesskit_node();
            node.label().or_else(|| node.value()).unwrap_or_default()
        })
        .unwrap_or_default();
    assert_eq!(shown, expected);
    common::click(app, "OK");
    common::wait_until(app, "the pause again", |app| app.state().script_paused());
}

/// Wait while the script stays paused until the window has gone to record
/// `number` with nothing left to save.
fn wait_paused_on(app: &mut common::App, number: &str) {
    common::wait_until(app, "the save and the move during the pause", |app| {
        app.state().script_paused()
            && common::record_number(app) == number
            && !common::saving(app)
            && !common::unsaved(app)
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// Esc here or in another window must keep the paused window's cleared
/// field as an edit, including its OnObjectSave on the user's later save.
#[test]
fn a_field_cleared_during_a_pause_stays_cleared_after_cancel_and_save() {
    for (tag, switch) in [("pause-clear", false), ("pause-other", true)] {
        let hosted = host_with(tag, |root| {
            add_script(root, &two_windows());
            add_object_triggers(root, TASK_NAME, &[(TriggerEvent::ObjectSave, BODY_LOG)]);
        });
        let mut app = open(&hosted);
        if switch {
            run_without_dialog(&mut app, "Two windows");
        }
        run_to_pause(&mut app, "Pause here");
        let owner = app.state_mut().window_titles()[0].clone();
        let fields = &[(NAME, 1), (fixture::COUNT, 1)];
        let mut expected = stored(&hosted, TABLE, fields);
        assert_eq!(expected[0].1[0], "Write tests");
        let name = || {
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Name")
        };
        common::wait_until(&mut app, "the first task", |app| {
            app.query_all(name())
                .any(|field| field.value().as_deref() == Some("Write tests"))
        });
        app.query_all(name())
            .find(|field| field.value().as_deref() == Some("Write tests"))
            .unwrap()
            .focus();
        app.step();
        app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        app.key_press(egui::Key::Backspace);
        common::wait_until(&mut app, "the field cleared", common::unsaved);
        if switch {
            open_root_menu(&mut app, "Window");
            app.get_by_role_and_label(egui::accesskit::Role::Button, "W2")
                .click();
            // The Window command waits for the cleared field's OnObjectSave.
            common::wait_until(&mut app, "W2 in front during the pause", |app| {
                app.state().script_paused() && app.state().window_name() == "W2"
            });
            assert_eq!(app.state_mut().window_titles()[0], "W2");
        }
        app.key_press(egui::Key::Escape);
        common::wait_until(&mut app, "the script stopped", |app| {
            !app.state().script_running()
        });
        assert_eq!(stored(&hosted, TABLE, fields), expected);
        assert_eq!(app.state_mut().window_titles()[0], owner);
        assert!(common::unsaved(&app));
        common::save_record(&mut app);
        wait_saved(&mut app);
        expected[0].1[0].clear();
        expected[0].1[1] = "77".into(); // BODY_LOG ran.
        assert_eq!(stored(&hosted, TABLE, fields), expected, "{tag}");
    }
}

/// What a paused script left on the record is saved by the user's Next
/// while it stays paused (its OnRecordCommit first, the save on top of the
/// paused script, in the window it was made in); the paused script then
/// goes on from the record the user left it on.
#[test]
fn next_during_a_pause_saves_what_the_script_left_and_moves() {
    let (hosted, mut app) =
        portals_with_triggers("pause-left", &[(TriggerEvent::RecordCommit, "commit")]);
    run_to_pause(&mut app, "Pause left");
    common::wait_until(&mut app, "unsaved record changes", common::unsaved);
    // New Record must not even start a save of the pending edit.
    let before = codes(&hosted);
    let started = app.state().scripts_started().len();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::N);
    app.run_steps(3);
    assert!(app.state().script_paused() && common::unsaved(&app));
    assert_eq!(app.state().scripts_started().len(), started);
    assert_eq!(codes(&hosted), before);
    common::click(&mut app, "Next");
    wait_paused_on(&mut app, "2");
    assert_eq!(codes(&hosted), ["p", ""]);
    common::click(&mut app, "Continue");
    common::wait_for_label(&mut app, "resumed 2:");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the end", |app| !app.state().script_running());
    expect(&mut app, "Show events", "events commit; tx 1");
}

/// The user's typed save during a pause, by Next: OnRecordCommit runs on
/// top of the paused script and the save and the move happen while it
/// stays paused. The next record's OnRecordLoad, a delayed trigger of the
/// user's event, waits for the running (paused) script (13.12), and so
/// does the save's OnWindowTransaction, as a script's commits' do; both
/// run when the paused script has ended, none is lost.
#[test]
fn a_typed_save_during_a_pause_keeps_every_trigger_for_after_the_pause() {
    let (hosted, mut app) = portals_with_triggers(
        "pause-typed",
        &[
            (TriggerEvent::RecordCommit, "commit"),
            (TriggerEvent::RecordLoad, "load"),
        ],
    );
    run_to_pause(&mut app, "Pause here");
    retype(&mut app, "Code", "q");
    common::click(&mut app, "Next");
    wait_paused_on(&mut app, "2");
    assert_eq!(codes(&hosted), ["q", ""]);
    // The script's own Go to Record loaded record 1 before the pause.
    expect_paused(&mut app, "Show events", "events load;commit; tx ");
    common::click(&mut app, "Continue");
    common::wait_for_label(&mut app, "resumed 2:");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the end", |app| !app.state().script_running());
    expect(&mut app, "Show events", "events load;commit;load; tx 1");
}

/// Exit Application commits its window, then, once its script ended,
/// every other window of the file commits and closes as Quit closes them.
#[test]
fn exit_application_commits_every_window_before_quitting() {
    let hosted = host("exit-app");
    let mut app = open(&hosted);
    run_without_dialog(&mut app, "Dirty windows");
    run_script(&mut app, "Exit app");
    common::wait_until(&mut app, "every window to close", |app| {
        !app.state().is_open() && !app.state().script_running()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    assert_eq!(codes(&hosted), ["w1", "w2"]);
}

/// A clicked related record changing the clicked record's join key must
/// not make the following related write target the next displayed row.
#[test]
fn clicked_identity_never_redirects_after_membership_change() {
    let hosted = host_with("review-membership", |root| {
        let mut capture = ScriptStep::new(86);
        capture.flags |= flag::TURN_ON;
        let script = fixture::script(
            ROW_BUTTON_SCRIPT,
            "Row button",
            vec![
                capture,
                note("$before", "Notes::Body"),
                set_field(NOTES_OCCURRENCE, TASK, 0, "\"Ship\""),
                note("$key_error", "Get ( LastError )"),
                set_field(NOTES_OCCURRENCE, BODY, 0, "\"wrong\""),
                note("$write_error", "Get ( LastError )"),
                without_dialog(75),
                show("\"probe \" & $before & \":\" & $key_error & \":\" & $write_error"),
            ],
        );
        add_script(root, &script);
    });
    let mut app = open(&hosted);
    expect(&mut app, "Show portals", "on Portals");
    click_row_button(&mut app, 1);
    common::wait_until(&mut app, "the probe dialog", |app| {
        app.query(By::new().label_contains("probe ")).is_some()
    });
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the script to end", |app| {
        !app.state().script_running()
    });
    let rows = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
    eprintln!("PROBE_PERSISTED {rows:?}");
    assert_eq!(
        rows[1].1[1], "Ship",
        "the clicked record's join key was changed"
    );
    assert_eq!(
        rows[2].1[0], "second",
        "the unclicked record must remain unchanged"
    );
}

/// The Portals record with a script's pending repetition (Status[2]
/// "ab") and the user's typing ("b" in Code): the window holds the record
/// on the host, as FileMaker Pro holds a record a script or the user began
/// editing (write-path.md 4.1).
fn mixed_edit(tag: &str) -> (hosted::Hosted, common::App) {
    let hosted = host(tag);
    let mut app = open(&hosted);
    expect(&mut app, "Repetition only", "reps 2:1:Status:ab");
    common::wait_until(&mut app, "the accepted editable record", |app| {
        app.state().is_settled() && common::text_field(app, "Code").value().is_some()
    });
    retype(&mut app, "Code", "b");
    assert_eq!(
        common::text_field(&app, "Code").value().as_deref(),
        Some("b")
    );
    (hosted, app)
}

/// Another client's change of a record the window holds with a script's
/// and the user's edits is refused (301), whether a field, a repetition or
/// the record's deletion; the window's save stores both edits.
#[test]
fn a_record_with_script_and_user_edits_refuses_a_peers_change() {
    let (hosted, mut app) = mixed_edit("mixed-ui-held");
    let mut other = hosted.opened();
    other.records(PORTALS as u32, 0, 10).unwrap();
    let refusals = [
        other
            .update_record(
                PORTALS as u32,
                1,
                [("Code".to_owned(), Some("c".to_owned()))].into(),
            )
            .map(|_| ()),
        other
            .write_record(&om_data::ScriptWrite {
                layout: PORTALS as u32,
                record: Some(1),
                cells: [(STATUS * 256 + 2, Some("xy".into()))].into(),
                ..Default::default()
            })
            .map(|_| ()),
        other.delete_record(PORTALS as u32, 1),
    ];
    for refused in refusals {
        assert_eq!(refused.unwrap_err().code, Some(301));
    }
    other.close();
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(
        stored(&hosted, TABLE, &[(CODE, 1), (STATUS, 2)])[0].1,
        ["b", "ab"]
    );
}

/// Reverting the record drops the script's pending repetition with the
/// user's typing, and lets the record go: the next edit starts from the
/// host's values.
#[test]
fn reverting_mixed_edits_drops_pending_worker_repetitions() {
    let (hosted, mut app) = mixed_edit("mixed-ui-revert");
    common::revert_record(&mut app);
    common::wait_until(&mut app, "the mixed edits reverted", |app| {
        app.state().is_settled()
            && !app.state().script_running()
            && common::text_field(app, "Code").value().as_deref() == Some("")
    });
    let mut other = hosted.opened();
    other.records(PORTALS as u32, 0, 10).unwrap();
    other
        .update_record(
            PORTALS as u32,
            1,
            [("Code".to_owned(), Some("c".to_owned()))].into(),
        )
        .unwrap();
    other.close();
    assert_eq!(
        stored(&hosted, TABLE, &[(CODE, 1), (STATUS, 2)])[0].1,
        ["c", ""]
    );
}

/// A script's pending repetition alone holds the record on the host, as
/// the user's typing does: another client's change of that repetition is
/// refused (301), and the window's save stores the script's value.
#[test]
fn a_scripts_repetition_alone_holds_the_record_against_a_peer() {
    let hosted = host("repetition-held");
    let mut app = open(&hosted);
    expect(&mut app, "Repetition only", "reps 2:1:Status:ab");
    common::wait_until(&mut app, "the accepted record", |app| {
        app.state().is_settled() && common::text_field(app, "Code").value().is_some()
    });
    let mut other = hosted.opened();
    other.records(PORTALS as u32, 0, 10).unwrap();
    let refused = other
        .write_record(&om_data::ScriptWrite {
            layout: PORTALS as u32,
            record: Some(1),
            cells: [(STATUS * 256 + 2, Some("xy".into()))].into(),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(refused.code, Some(301), "{refused:?}");
    other.close();
    common::save_record(&mut app);
    wait_saved(&mut app);
    assert_eq!(
        stored(&hosted, TABLE, &[(CODE, 1), (STATUS, 2)])[0].1,
        ["", "ab"]
    );
}

/// A record a script's New Record left uncommitted is held in the window's
/// record session, not on the host (#892): another client can neither see
/// nor change it, and Revert writes nothing, so it can never delete another
/// client's change. Before, the record was saved at once and its Revert
/// deleted it.
#[test]
fn a_scripts_new_record_stays_off_the_host_and_its_revert_writes_nothing() {
    let hosted = host("held-new-revert");
    let mut app = open(&hosted);
    let before = stored(&hosted, TABLE, &[(NAME, 1)]);
    run_without_dialog(&mut app, "Leave new");
    common::wait_until(&mut app, "new editable row", |app| {
        app.state().is_settled() && common::text_field(app, "Code").value().is_some()
    });
    assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), before);
    // Its id, the next after the stored ones, names no record another
    // client can write.
    let held = i64::try_from(before.iter().map(|row| row.0).max().unwrap() + 1).unwrap();
    let mut other = hosted.opened();
    other.records(PORTALS as u32, 0, 10).unwrap();
    assert!(other
        .update_record(
            PORTALS as u32,
            held,
            [("Code".to_owned(), Some("c".to_owned()))].into(),
        )
        .is_err());
    other.close();
    retype(&mut app, "Code", "b");
    common::revert_record(&mut app);
    common::wait_until(&mut app, "the new record released", |app| {
        app.state().is_settled() && !app.state().script_running() && !common::editing(app)
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    assert_eq!(stored(&hosted, TABLE, &[(NAME, 1)]), before);
}

/// A script's transaction opened in another window leaves the record a
/// window holds outside it (script-runtime.md 8.5): Commit Transaction run
/// from that window commits the record apart, not into the transaction,
/// and neither is lost (#892).
#[test]
fn a_held_new_record_is_committed_apart_from_another_windows_transaction() {
    let hosted = host("held-new-apart");
    let mut app = open(&hosted);
    expect(&mut app, "Apart from a transaction", "apart 0:Apart");
    assert!(
        stored(&hosted, TABLE, &[(NAME, 1)])
            .iter()
            .any(|(_, values)| values[0] == "Apart"),
        "the record is stored"
    );
}

/// A stored calculation of the window's record reads its value over the
/// record's unsaved changes before the commit (#1104): `Doubled = Count * 2`
/// after Set Field `Count` to 4 reads 8, as the commit stores it [I:
/// FileMaker's answer is unmeasured].
#[test]
fn a_stored_calculation_reads_over_the_records_unsaved_input() {
    let hosted = host("doubled-before-commit");
    let mut app = open(&hosted);
    expect(&mut app, "Doubled before commit", "doubled 8");
}

/// A refused save of a new record the window holds (#892) leaves its
/// record session as it found it: the portal row typed into the record is
/// written once, by the save that succeeds, not held again by each try.
#[test]
fn a_held_new_records_refused_save_writes_its_portal_row_once_when_retried() {
    let hosted = host("held-new-retry");
    let mut app = open(&hosted);
    let before = stored(&hosted, NOTES, &[(BODY, 1)]);
    run_without_dialog(&mut app, "Leave new");
    common::wait_until(&mut app, "new editable row", |app| {
        app.state().is_settled() && common::text_field(app, "Code").value().is_some()
    });
    // Its creation row. Notes::Body is validated Always: at most 10
    // characters.
    retype_first_row(&mut app, "", "far too long for it");
    common::save_record(&mut app);
    common::wait_until(&mut app, "the refusal", |app| {
        app.state().error().is_some() && !app.state().script_running()
    });
    common::click(&mut app, "OK");
    app.run_steps(2);
    assert!(common::unsaved(&app), "the row is kept");
    assert_eq!(stored(&hosted, NOTES, &[(BODY, 1)]), before);
    retype_first_row(&mut app, "far too long for it", "kept");
    common::save_record(&mut app);
    wait_saved(&mut app);
    let notes = stored(&hosted, NOTES, &[(BODY, 1), (TASK, 1)]);
    assert_eq!(notes.len(), before.len() + 1, "{notes:?}");
    assert_eq!(
        notes.last().map(|(_, values)| values.clone()),
        Some(vec!["kept".to_owned(), "New task".to_owned()])
    );
}

/// A new record the window holds relates records by the key it was
/// auto-entered with before anything is typed into it, as FileMaker's new
/// record does (Claris, "Creating related records"): with relationship 1
/// joining `Tasks::Creator = Notes::Task`, Creator auto-entered with the
/// account's name and both notes the account's, New Record's portal shows
/// them at once. The stored tasks have no creator and relate none. The
/// layout shows the portal alone, so nothing else reads the new record.
#[test]
fn a_held_new_records_portal_follows_its_auto_entered_key_before_typing() {
    let hosted = host_with("held-new-auto-key", |root| {
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), portal_only_store(NOTES_OCCURRENCE, BODY)),
        );
        fixture::add_relationship(root, 1, (OCCURRENCE, CREATOR), 0, (NOTES_OCCURRENCE, TASK));
        for note in [2u64, 3] {
            root.put(
                &[
                    &uint_segment(NOTES),
                    &[5],
                    &serial::encode(note),
                    &uint_segment(TASK),
                ],
                text_node(&[], fixture::ACCOUNT),
            );
        }
    });
    let mut app = open(&hosted);
    common::select_layout(&mut app, "Portals");
    let rows = |app: &common::App| -> Vec<String> {
        app.query_all(
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .label("Notes::Body"),
        )
        .filter_map(|row| row.value())
        .filter(|value| !value.is_empty())
        .collect()
    };
    common::wait_until(&mut app, "the Portals layout", |app| {
        app.state().is_settled()
    });
    assert!(common::find_text_field(&app, "Name").is_none());
    assert!(rows(&app).is_empty(), "{:?}", rows(&app));
    common::click(&mut app, "New Record");
    common::wait_until(&mut app, "the new record's related notes", |app| {
        app.state().is_settled() && rows(app) == ["first", "second"]
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// Find mode draws the layout itself: its fields, the portal's first row
/// among them, take the request's criteria; a global field takes none
/// (Claris "Making a find request"). A criterion in the portal's field
/// finds the records with a matching related record.
#[test]
fn find_mode_takes_criteria_in_the_layouts_own_and_portal_fields() {
    let hosted = host("find-layout");
    let mut app = open(&hosted);
    common::select_layout(&mut app, "Portals");
    common::wait_until(&mut app, "the layout", |app| app.state().is_settled());
    common::open_menu(&mut app, "View");
    common::click(&mut app, "Find Mode");
    common::wait_for_label(&mut app, "Perform Find");
    assert!(common::find_text_field(&app, "Name").is_some());
    assert!(common::find_text_field(&app, "Setting").is_none());
    common::fill(&mut app, "Notes::Body", "second");
    common::click(&mut app, "Perform Find");
    common::wait_until(&mut app, "the found set", |app| {
        app.state().is_settled()
            && app.state().mode() == om_gui::Mode::Browse
            && app.query_by_label("Found (Unsorted)").is_some()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    common::wait_for_value(&mut app, "Write tests");
    assert_eq!(common::record_number(&app), "1");
}

#[test]
fn insert_text_select_commits_to_the_related_occurrence_of_the_same_table() {
    let mut insert = ScriptStep::new(61);
    insert.set_field_spec(0, Some(field_spec(OTHER_TASKS, NAME, 0)));
    insert.set_text(0, Some("Updated"));
    insert.set_flag(flag::SELECT_ALL, true);
    let script = fixture::script(
        1,
        "Insert related text",
        vec![
            fixture::go_to_record(1),
            insert,
            without_dialog(75),
            show("\"Commit result \" & Get ( LastError )"),
        ],
    );
    let host = host_note_tasks("insert-related-text", &[script], add_other_tasks);
    let before = stored(&host, TABLE, &[(NAME, 1)]);
    assert_eq!(before.len(), 2);
    assert_ne!(before[0].1, before[1].1);
    let mut app = open(&host);
    expect(&mut app, "Insert related text", "Commit result 0");
    let after = stored(&host, TABLE, &[(NAME, 1)]);
    assert_eq!(
        after,
        vec![before[0].clone(), (before[1].0, vec!["Updated".into()])]
    );
}

/// Insert Text into the field entered on a saved portal row
/// ([#2150](https://github.com/OpenMaker-Dev/openmaker/issues/2150)). As in
/// FileMaker Pro 26.1.1 on macOS, the script goes to the related field,
/// to Portal Row [2] without Select, and to the field again. Insert Text
/// with no target and Select off then puts `9` at the end of the row's
/// text: a saved Number `7` becomes `79`, as there, and an ordinary Text
/// field takes it the same way (unmeasured). Naming that field with
/// Select on replaces its text. Revert Record drops the insert, which a
/// second insert and Commit Records then store. Set Field with no target
/// does not take this path: it fails with 3, which error capture
/// catches, and writes nothing. Insert Calculated Result must not
/// replace the saved `7` without its calculation, which gives empty text,
/// nor with a calculation that has only its context, which gives the
/// invalid value (`?`).
#[test]
fn insert_text_writes_the_field_entered_on_a_saved_portal_row() {
    const AMOUNT: u64 = 3;
    // Insert Text (61) or Set Field (76) with `text`, naming `target`
    // with Select on, or with no target.
    let insert = |id: u16, target: Option<u64>, text: &str| {
        let mut step = ScriptStep::new(id);
        if id == 61 {
            step.set_text(0, Some(text));
        } else {
            step.set_calculation(0, Some(&calc(&format!("\"{text}\""))));
        }
        if let Some(field) = target {
            step.set_field_spec(0, Some(field_spec(NOTES_OCCURRENCE, field, 0)));
            step.set_flag(flag::SELECT_ALL, true);
        }
        step
    };
    let read = "Get ( LastError ) & \":\" & Get ( ActivePortalRowNumber ) & \":\" & \
                Get ( ActiveFieldContents ) & \":\" & Get ( ActiveSelectionStart )";
    // Script, field entered, the step, its target and text; what each
    // step reads after it, and what is stored after the commit. Each
    // case starts from the text the one before stored.
    let cases = [
        (
            140,
            "Number",
            AMOUNT,
            61,
            None,
            "9",
            "0:2:7:2 0:2:79:3",
            "79",
        ),
        (
            141,
            "Appended",
            BODY,
            61,
            None,
            "9",
            "0:2:second:7 0:2:second9:8",
            "second9",
        ),
        (
            142,
            "Replaced",
            BODY,
            61,
            Some(BODY),
            "new",
            "0:2:second9:8 0:2:new:4",
            "new",
        ),
        (
            143,
            "Unset",
            BODY,
            76,
            None,
            "x",
            "0:2:new:4 3:2:new:4",
            "new",
        ),
    ];
    let enter = |field: u64| {
        [
            go_to_field(NOTES_OCCURRENCE, field),
            go_to_portal_row_number("2"),
            go_to_field(NOTES_OCCURRENCE, field),
        ]
    };
    let start = || {
        vec![
            fixture::on(86, true),
            fixture::go_to_layout(PORTALS),
            fixture::go_to_record(1),
        ]
    };
    let hosted = host_with("insert-entered-row", |root| {
        fixture::add_field(root, NOTES, AMOUNT, "Amount", 1, 2, 0, 0, 0);
        // Note 3, "second", is the portal's row 2.
        root.put(
            &[
                &uint_segment(NOTES),
                &[5],
                &serial::encode(3),
                &uint_segment(AMOUNT),
            ],
            text_node(&[], "7"),
        );
        // The portal's second column shows Notes::Amount.
        root.put(
            &[&[4], &[5], &uint_segment(PORTALS), &[7]],
            OwnedNode::leaf(Vec::new(), portal_store_columns(PORTAL_FLAGS, 0, AMOUNT)),
        );
        for (id, name, field, step, target, text, ..) in cases {
            let mut steps = start();
            steps.extend(enter(field));
            steps.extend([
                insert(step, target, text),
                note("$insert", read),
                without_dialog(51),
                note("$revert", "Get ( LastError )"),
            ]);
            steps.extend(enter(field));
            steps.extend([
                note("$before", read),
                insert(step, target, text),
                note("$again", read),
                without_dialog(75),
                show(&format!(
                    "\"{name} \" & $revert & \"/\" & ($insert = $again) & \" \" & $before & \" \" \
                     & $again & \" \" & Get ( LastError )"
                )),
            ]);
            add_script(root, &fixture::script(id, name, steps));
        }
        // Insert Calculated Result [Select; Notes::Amount] with no
        // calculation, or one with neither formula stream, then Commit
        // Records.
        let unreadable = om_scripts::Calculation {
            context: Some(om_scripts::Calculation::NO_CONTEXT.to_vec()),
            formatted: None,
            polish: None,
        };
        for (id, name, calculation) in [
            (144, "Missing", None),
            (145, "Unreadable", Some(&unreadable)),
        ] {
            let mut step = ScriptStep::new(77);
            step.set_field_spec(0, Some(field_spec(NOTES_OCCURRENCE, AMOUNT, 0)));
            step.set_flag(flag::SELECT_ALL, true);
            step.set_calculation(0, calculation);
            let mut steps = start();
            steps.extend(enter(AMOUNT));
            steps.extend([step, without_dialog(75)]);
            add_script(root, &fixture::script(id, name, steps));
        }
    });
    // Row 2's stored value of `field`.
    let saved = |field: u64| {
        let notes = stored(&hosted, NOTES, &[(field, 1)]);
        let row = notes.iter().find(|(id, _)| *id == 3);
        row.map(|(_, v)| v[0].clone())
    };
    let mut app = open(&hosted);
    // The step refuses the empty or invalid result and stops the script
    // before the commit. The Number case after them reads the 7 again.
    for script in ["Missing", "Unreadable"] {
        run_script(&mut app, script);
        common::wait_until(&mut app, "the refused insert", |app| {
            !app.state().script_running()
                && app
                    .state()
                    .error()
                    .is_some_and(|e| e.contains("(Insert Calculated Result) is not supported"))
        });
        common::click(&mut app, "OK");
        assert_eq!(saved(AMOUNT).as_deref(), Some("7"), "{script}");
    }
    for (_, name, field, _, _, _, reads, text) in cases {
        expect(&mut app, name, &format!("{name} 0/1 {reads} 0"));
        assert_eq!(saved(field).as_deref(), Some(text), "{name}");
    }
}
