//! `Get` selectors in the desktop window, as FileMaker Pro 26.0.3 answers
//! them for a local file (calc-functions.md 6.3): scripts run on the
//! provider worker read the window on the desktop and its toolbar, focus
//! and selection, Find mode's requests, the record's open state and
//! changed fields, Preview, layout objects in screen points, and fields in
//! Find mode and without a record. Each probe script sets the Note field
//! of the record it ends on to its answers joined with `|`.
mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use om_data::calc::{Ctx, Date, Locale, ValueType};
use om_data::formula::{compile, formatted, polish, Context, Formula, Key, NameTable};
use om_data::found::{FoundSet, FoundSetChange, MemoryFoundSet};
use om_data::host::{
    stored_value, CalcData, CalcNeed, CalcSchema, FieldDef, LayoutEntry, MemorySource,
    RecordValues, Recorder,
};
use om_data::{
    flag, Calculation, Connection, DataError, DataProvider, Field, FieldChanges, FieldKind,
    FieldSpec, HostedFile, LayoutInfo, Record, RecordPage, RenderLayout, Script, ScriptCatalog,
    ScriptStep, StoredKey,
};
use om_layout::{FieldObject, Layout, LayoutDef, LayoutObject, ObjectStore, Part, Rect};

/// The layout's table occurrence: alias 5 is occurrence 5.
const OCCURRENCE: u64 = 5;
/// The fields records pages show; `Created` is auto-entered.
const FIELDS: [&str; 4] = ["Name", "Age", "Note", "Created"];
/// A stored calculation on Name, and a global field.
const INITIAL: u64 = 5;
const GLOBAL: u64 = 6;
const ENTRY: u32 = 1;
/// The UUID `[0xaa; 16]` as `GetLayoutObjectAttribute` writes it.
const UUID_A: &str = "AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA";

#[derive(Default)]
struct State {
    rows: Vec<Record>,
    found: MemoryFoundSet,
    scripts: ScriptCatalog,
    global: Option<String>,
    account_info: om_data::host::AccountInfo,
    /// A layout in place of `render()`'s.
    layout: Option<RenderLayout>,
}

struct Provider(Arc<Mutex<State>>);

fn fields() -> Vec<Field> {
    FIELDS
        .iter()
        .map(|name| Field {
            name: (*name).into(),
            kind: if *name == "Age" {
                FieldKind::Number
            } else {
                FieldKind::Text
            },
        })
        .collect()
}

impl DataProvider for Provider {
    fn account_info(&self) -> om_data::host::AccountInfo {
        self.0.lock().unwrap().account_info.clone()
    }
    fn can_write_records(&self) -> bool {
        true
    }
    fn open(&mut self, _: &Connection) -> Result<(), DataError> {
        Ok(())
    }
    fn list_files(&mut self, _: &str, _: u16) -> Result<Vec<HostedFile>, DataError> {
        Ok(vec![])
    }
    fn layouts(&mut self) -> Result<Vec<LayoutInfo>, DataError> {
        Ok(vec![LayoutInfo {
            id: ENTRY,
            name: "Entry".into(),
        }])
    }
    fn scripts(&mut self) -> Result<ScriptCatalog, DataError> {
        Ok(self.0.lock().unwrap().scripts.clone())
    }
    fn records(&mut self, _: u32, offset: u64, limit: u32) -> Result<RecordPage, DataError> {
        let state = self.0.lock().unwrap();
        Ok(state.found.page(fields(), &state.rows, offset, limit))
    }
    fn change_found_set(&mut self, _: u32, change: FoundSetChange) -> Result<FoundSet, DataError> {
        let mut state = self.0.lock().unwrap();
        let State { rows, found, .. } = &mut *state;
        found.apply(&fields(), rows, change)
    }
    fn set_global(&mut self, _: u64, _: u64, _: u32, text: &str) -> Result<(), DataError> {
        self.0.lock().unwrap().global = Some(text.to_owned());
        Ok(())
    }
    /// A new record auto-enters `Created`.
    fn create_record(&mut self, _: u32, values: FieldChanges) -> Result<Record, DataError> {
        let mut state = self.0.lock().unwrap();
        let id = state.rows.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        let row = Record {
            id,
            values: FIELDS
                .iter()
                .map(|name| match *name {
                    "Created" => Some("auto".into()),
                    _ => values.get(*name).cloned().flatten(),
                })
                .collect(),
        };
        state.rows.push(row.clone());
        state.found.add(id);
        Ok(row)
    }
    fn delete_record(&mut self, _: u32, id: i64) -> Result<(), DataError> {
        self.0.lock().unwrap().rows.retain(|r| r.id != id);
        Ok(())
    }
    fn update_record(
        &mut self,
        _: u32,
        id: i64,
        values: FieldChanges,
    ) -> Result<Record, DataError> {
        let mut state = self.0.lock().unwrap();
        let row = state
            .rows
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or_else(|| DataError::new("Missing record"))?;
        for (name, value) in values {
            let i = FIELDS.iter().position(|n| *n == name).unwrap();
            row.values[i] = value;
        }
        Ok(row.clone())
    }
    fn calc_schema(&mut self) -> Result<Option<Arc<CalcSchema>>, DataError> {
        let mut schema = CalcSchema::new("Contacts", Locale::en_us());
        schema.authenticated_account = self.account_info();
        schema.add_table(OCCURRENCE, "Contacts");
        schema.add_occurrence(OCCURRENCE, "Contacts", OCCURRENCE);
        for (i, name) in FIELDS.iter().enumerate() {
            let ty = if *name == "Age" {
                ValueType::Number
            } else {
                ValueType::Text
            };
            let mut def = FieldDef::data(i as u64 + 1, *name, ty);
            if *name == "Created" {
                // An auto-entered creation value.
                def.options = 0x1;
            }
            schema.add_field(OCCURRENCE, def);
        }
        schema.add_field(
            OCCURRENCE,
            FieldDef::calculation(
                INITIAL,
                "Initial",
                ValueType::Text,
                formula("Left ( Name ; 1 )"),
                true,
            ),
        );
        schema.add_field(
            OCCURRENCE,
            FieldDef::data(GLOBAL, "gText", ValueType::Text).with_global(true),
        );
        schema.add_layout_entry(LayoutEntry {
            layout: Some(Arc::new(render().layout)),
            ..LayoutEntry::new(ENTRY, "Entry", Some(OCCURRENCE))
        });
        Ok(Some(Arc::new(schema)))
    }
    fn calc_data(&mut self, needs: &[CalcNeed]) -> Result<CalcData, DataError> {
        let schema = self.calc_schema()?.expect("a calculation schema");
        let locale = Locale::en_us();
        let cx = Ctx::new(&locale, Date::from_ymd(2026, 10, 29).unwrap());
        let mut source = MemorySource::new();
        let state = self.0.lock().unwrap();
        for row in &state.rows {
            let mut values = RecordValues::default();
            for (i, value) in row.values.iter().enumerate() {
                if let Some(text) = value {
                    let ty = if i == 1 {
                        ValueType::Number
                    } else {
                        ValueType::Text
                    };
                    values.set(i as u64 + 1, 1, stored_value(text, ty, &cx));
                }
            }
            if let Some(name) = &row.values[0] {
                let initial = name.chars().take(1).collect::<String>();
                values.set(INITIAL, 1, stored_value(&initial, ValueType::Text, &cx));
            }
            source.put_record(OCCURRENCE, row.id as u64, values);
        }
        let mut globals = RecordValues::default();
        if let Some(text) = &state.global {
            globals.set(GLOBAL, 1, stored_value(text, ValueType::Text, &cx));
        }
        source.set_globals(OCCURRENCE, globals);
        let found: Vec<u64> = state
            .found
            .page(fields(), &state.rows, 0, 1000)
            .records
            .iter()
            .map(|r| r.id as u64)
            .collect();
        source.set_found_set(OCCURRENCE, &found, None);
        drop(state);
        let recorder = Recorder::new(&source);
        for need in needs {
            recorder
                .fetch(&schema, need, &cx)
                .map_err(|e| DataError::new(format!("{need:?}: {e}")))?;
        }
        Ok(recorder.take())
    }
    fn render_layout(&mut self, _: u32) -> Result<Option<RenderLayout>, DataError> {
        Ok(Some(
            self.0.lock().unwrap().layout.clone().unwrap_or_else(render),
        ))
    }
    /// A file hosted by FileMaker Server 26.0.3.
    fn host_application_version(&self) -> Option<String> {
        Some("Server 26.0.3".into())
    }
    fn close(&mut self) {}
}

/// The Entry layout: a 300-point body, 800 wide, the fields top to bottom
/// from 60 points, anchored left and top; Name's object is named. The tab
/// order starts at Age, then Name and Note; Created is not in it. Note is a
/// drop-down calendar with its arrow, the others edit boxes.
fn render() -> RenderLayout {
    let label = |id: u64, text: &str, left: f64| LayoutObject {
        id,
        object_type: 2,
        text: Some(text.into()),
        bounds: Some(Rect {
            top: 5.0,
            left,
            bottom: 35.0,
            right: left + 200.0,
            ..Default::default()
        }),
        ..Default::default()
    };
    // Two labels hidden when `LayoutObjectUUID` is UUID_A: only the one
    // whose own UUID it is.
    let hidden_when_a = |mut object: LayoutObject, uuid: [u8; 16]| {
        object.uuid = Some(uuid);
        object.calcs.hide = Some(formula(&format!("LayoutObjectUUID = \"{UUID_A}\"")));
        object
    };
    let mut objects = vec![
        label(1, "ENTRY LAYOUT", 20.0),
        hidden_when_a(label(2, "OWN UUID", 300.0), [0xaa; 16]),
        hidden_when_a(label(3, "OTHER UUID", 520.0), [0xbb; 16]),
        // Hidden on a FileMaker Server 26.0.3 host.
        {
            let mut object = label(4, "HOST VERSION", 740.0);
            object.calcs.hide = Some(formula(
                "Get ( HostApplicationVersion ) = \"Server 26.0.3\"",
            ));
            object
        },
    ];
    let mut expiry_label = label(5, "EXPIRY WARNING", 20.0);
    expiry_label.name = Some("Expiry warning".into());
    expiry_label.calcs.hide = Some(formula("Get ( AccountPasswordDaysRemaining ) = 0"));
    objects.push(expiry_label);
    let mut bindings = BTreeMap::new();
    for (i, name) in FIELDS.iter().enumerate() {
        let object = 10 + i as u64;
        let top = 60.0 + 40.0 * i as f64;
        objects.push(LayoutObject {
            id: object,
            object_type: 1,
            flags: 0x3000_0000,
            name: (i == 0).then(|| "Name field".to_owned()),
            tab_order: [2, 1, 3, 0][i],
            field_obj: Some(FieldObject {
                field_spec: Some(om_layout::FieldSpec {
                    table_key: OCCURRENCE,
                    field_key: i as u64 + 1,
                    repetition: 1,
                    ..Default::default()
                }),
                num_of_reps: 1,
                display_type: if *name == "Note" { 6 } else { 0 },
                flags: if *name == "Note" { 0x400 } else { 0 },
                ..Default::default()
            }),
            bounds: Some(Rect {
                top,
                left: 20.0,
                bottom: top + 30.0,
                right: 280.0,
                ..Default::default()
            }),
            ..Default::default()
        });
        bindings.insert(object, (*name).to_owned());
    }
    RenderLayout {
        layout: Layout {
            id: u64::from(ENTRY),
            name: "Entry".into(),
            def: Some(LayoutDef {
                base_width: 800.0,
                table_alias_key: OCCURRENCE,
                ..Default::default()
            }),
            parts: vec![Part {
                id: 1,
                part_type: 4,
                top: 0.0,
                height: 300.0,
                ..Default::default()
            }],
            objects: ObjectStore {
                root: objects.iter().map(|o| o.id).collect(),
                objects,
                ..Default::default()
            },
            ..Default::default()
        },
        field_bindings: bindings,
    }
}

// ----- building scripts ---------------------------------------------------------

fn names() -> NameTable {
    let mut names = NameTable::default();
    names.add_occurrence(OCCURRENCE, "Contacts", OCCURRENCE);
    for (i, name) in FIELDS.iter().enumerate() {
        names.add_field(OCCURRENCE, i as u64 + 1, name);
    }
    names.add_field(OCCURRENCE, INITIAL, "Initial");
    names.add_field(OCCURRENCE, GLOBAL, "gText");
    names
}

fn formula(source: &str) -> Formula {
    let names = names();
    let mut context = Context::new(&names);
    context.occurrence = Some(OCCURRENCE);
    Formula {
        context: Some(Key::from_id(OCCURRENCE)),
        formatted: None,
        polish: compile(source, &context).expect("formula compiles").expr,
    }
}

fn calc(source: &str) -> Calculation {
    let names = names();
    let compiled = compile(source, &Context::new(&names)).expect("formula compiles");
    Calculation::new(
        Some(formatted::encode(&compiled.tokens)),
        polish::encode(&compiled.expr),
    )
}

fn field(name: &str) -> FieldSpec {
    let id = FIELDS.iter().position(|n| *n == name).unwrap() as u8 + 1;
    FieldSpec::new(
        StoredKey::new(&[1, OCCURRENCE as u8]).unwrap(),
        StoredKey::new(&[1, id]).unwrap(),
        1,
    )
}

fn step(id: u16) -> ScriptStep {
    ScriptStep::new(id)
}

fn with_value(mut s: ScriptStep, value: u16) -> ScriptStep {
    s.value = value;
    s.flags |= flag::MENU_SELECTION;
    s
}

fn set_field(target: FieldSpec, value: &str) -> ScriptStep {
    let mut s = step(76);
    s.set_field_spec(0, Some(target));
    s.set_calculation(0, Some(&calc(value)));
    s
}

fn set_variable(name: &str, value: &str) -> ScriptStep {
    let mut s = step(141);
    s.set_text(0, Some(name));
    s.set_calculation(1, Some(&calc(value)));
    s
}

/// Collect `expressions` into `$$r`, joined with `|`.
fn probe(expressions: &[&str]) -> ScriptStep {
    let joined: Vec<String> = expressions.iter().map(|e| format!("( {e} )")).collect();
    set_variable(
        "$$r",
        &format!("$$r & \"#\" & {}", joined.join(" & \"|\" & ")),
    )
}

/// Write `$$r` into the first record's Note: to the first record, clear
/// the found set and leave every mode first.
fn report() -> Vec<ScriptStep> {
    vec![
        step(55),
        step(23),
        with_value(step(16), 1),
        set_field(field("Note"), "$$r"),
        step(75),
    ]
}

fn go_to_field(name: &str, select: bool) -> ScriptStep {
    let mut s = step(17);
    s.set_field_spec(0, Some(field(name)));
    if select {
        s.flags |= flag::SELECT_ALL;
    }
    s
}

fn insert_text(name: &str, text: &str) -> ScriptStep {
    let mut s = step(61);
    s.set_field_spec(0, Some(field(name)));
    s.set_text(1, Some(text));
    s
}

fn set_selection(name: &str, start: i64, end: i64) -> ScriptStep {
    let mut s = step(130);
    s.set_field_spec(0, Some(field(name)));
    s.set_calculation(0, Some(&calc(&start.to_string())));
    s.set_calculation(1, Some(&calc(&end.to_string())));
    s
}

fn no_dialog(mut s: ScriptStep) -> ScriptStep {
    s.flags |= flag::NO_INTERACT;
    s
}

fn script(id: u64, name: &str, steps: Vec<ScriptStep>) -> Script {
    Script {
        id,
        name: name.into(),
        steps,
        ..Default::default()
    }
}

fn rows() -> Vec<Record> {
    [("Ada", "36"), ("Grace", "85"), ("Alan", "41")]
        .iter()
        .enumerate()
        .map(|(i, (name, age))| Record {
            id: i as i64 + 1,
            values: vec![Some((*name).into()), Some((*age).into()), None, None],
        })
        .collect()
}

/// Open the file with `scripts`, the window placed like FileMaker Pro's
/// probe window: its client area 28 points below the frame's top at 166,
/// 150 on a 1920 x 1080 screen (the desktop area is the screen here: no
/// X11 display gives a work area).
fn open(scripts: Vec<Script>) -> (common::App, Arc<Mutex<State>>) {
    open_with_account(scripts, Default::default())
}

fn open_with_account(
    scripts: Vec<Script>,
    account_info: om_data::host::AccountInfo,
) -> (common::App, Arc<Mutex<State>>) {
    open_with(scripts, account_info, None)
}

fn open_with(
    scripts: Vec<Script>,
    account_info: om_data::host::AccountInfo,
    layout: Option<RenderLayout>,
) -> (common::App, Arc<Mutex<State>>) {
    std::env::remove_var("DISPLAY");
    let state = Arc::new(Mutex::new(State {
        rows: rows(),
        account_info,
        scripts: ScriptCatalog {
            scripts,
            ..ScriptCatalog::default()
        },
        layout,
        ..State::default()
    }));
    let mut app = common::harness(Box::new(Provider(state.clone())));
    {
        let viewport = app
            .input_mut()
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap();
        viewport.monitor_size = Some(egui::vec2(1920.0, 1080.0));
        viewport.outer_rect = Some(egui::Rect::from_min_size(
            egui::pos2(166.0, 150.0),
            egui::vec2(1060.0, 788.0),
        ));
        viewport.inner_rect = Some(egui::Rect::from_min_size(
            egui::pos2(166.0, 178.0),
            egui::vec2(1060.0, 760.0),
        ));
        viewport.focused = Some(true);
    }
    common::fill(
        &mut app,
        "Path",
        "fmnet:/scripts.example.invalid/Contacts.fmp12",
    );
    common::click(&mut app, "Open");
    common::wait_for_label(&mut app, "ENTRY LAYOUT");
    common::wait_until(&mut app, "first record", |app| {
        common::find_text_field(app, "Name")
            .and_then(|f| f.value())
            .as_deref()
            == Some("Ada")
    });
    (app, state)
}

/// Run script `name` and return its answers, one list per probe step.
fn answers(app: &mut common::App, state: &Arc<Mutex<State>>, name: &str) -> Vec<Vec<String>> {
    common::open_menu(app, "Scripts");
    common::click(app, name);
    common::wait_until(app, "the script to end", |app| {
        !app.state().script_running()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    let note = state.lock().unwrap().rows[0].values[2]
        .clone()
        .unwrap_or_default();
    let answers: Vec<Vec<String>> = note
        .split('#')
        .skip(1)
        .map(|p| p.split('|').map(str::to_owned).collect())
        .collect();
    assert!(!answers.is_empty(), "{name} wrote no answers: {note:?}");
    answers
}

fn with_report(mut steps: Vec<ScriptStep>) -> Vec<ScriptStep> {
    steps.extend(report());
    steps
}

#[test]
fn focus_selection_and_the_records_open_state() {
    let focus = [
        "Get ( ActiveFieldName )",
        "Get ( ActiveFieldTableName )",
        "Get ( ActiveFieldContents )",
        "Get ( ActiveRepetitionNumber )",
        "Get ( ActiveSelectionStart )",
        "Get ( ActiveSelectionSize )",
        "Get ( ActiveLayoutObjectName )",
        "Get ( ActivePortalRowNumber )",
        "Get ( RecordOpenState )",
        "Get ( RecordOpenCount )",
        "Get ( ModifiedFields )",
        "GetLayoutObjectAttribute ( \"Name field\" ; \"hasFocus\" )",
        "GetLayoutObjectAttribute ( \"Name field\" ; \"content\" )",
        "Get ( ActiveModifierKeys )",
    ];
    let scripts = vec![script(
        201,
        "Focus probe",
        with_report(vec![
            set_variable("$$r", "\"\""),
            probe(&focus),
            // Ann typed into Name, nn selected (O2).
            go_to_field("Name", true),
            insert_text("Name", "Ann"),
            set_selection("Name", 2, 3),
            probe(&focus),
            // Go to Field [ ]: the field is left, which commits (O2).
            step(17),
            probe(&[
                "Get ( RecordOpenState )",
                "Get ( ActiveFieldName )",
                "Get ( ModifiedFields )",
                "Contacts::Name",
            ]),
            // Set Field: the field and the stored calculation on it (O3).
            set_field(field("Name"), "\"Ada\""),
            set_field(field("Age"), "37"),
            probe(&[
                "Get ( RecordOpenState )",
                "Get ( RecordOpenCount )",
                "Get ( ModifiedFields )",
                "Get ( ActiveFieldName )",
            ]),
            step(75),
            // A new record: its auto-entered field (O3).
            step(7),
            probe(&[
                "Get ( RecordOpenState )",
                "Get ( RecordOpenCount )",
                "Get ( ModifiedFields )",
                "Get ( RecordModificationCount )",
                "Get ( FoundCount )",
                "Get ( ActiveFieldName )",
            ]),
            no_dialog(step(51)),
            probe(&[
                "Get ( RecordOpenState )",
                "Get ( ModifiedFields )",
                "Get ( FoundCount )",
                "Length ( Get ( TriggerCurrentPanel ) )",
                "Code ( Get ( TriggerTargetPanel ) )",
                "Get ( TriggerKeystroke )",
            ]),
        ]),
    )];
    let (mut app, state) = open(scripts);
    let all = answers(&mut app, &state, "Focus probe");
    assert_eq!(
        all[0],
        ["", "", "", "0", "", "", "", "0", "0", "0", "", "0", "Ada", "0"]
    );
    assert_eq!(
        all[1],
        [
            "Name",
            "Contacts",
            "Ann",
            "1",
            "2",
            "2",
            "Name field",
            "0",
            "2",
            "1",
            "",
            "1",
            "Ann",
            "0"
        ]
    );
    assert_eq!(all[2], ["0", "", "", "Ann"]);
    assert_eq!(
        state.lock().unwrap().rows[0].values[0].as_deref(),
        Some("Ada")
    );
    assert_eq!(all[3], ["2", "1", "Name\rAge\rInitial", ""]);
    // New Record focuses the first field of the tab order.
    assert_eq!(all[4], ["1", "1", "Created", "0", "4", "Age"]);
    // This provider has no record sessions, so New Record saved the record
    // at once, and Revert keeps a stored record rather than delete it
    // (#892): the record is closed, still found. A held record is removed
    // (client_conflicts).
    assert_eq!(all[5], ["0", "", "4", "2", "1300048", ""]);
}

/// The text field that has the focus: its label and its top.
fn focused(app: &common::App) -> Option<(String, f32)> {
    use egui_kittest::kittest::{NodeT as _, Queryable as _};
    app.query_all_by_role(egui::Role::TextInput)
        .find(|field| field.is_focused())
        .and_then(|field| Some((field.accesskit_node().label()?, field.rect().min.y)))
}

/// New Record from the toolbar, until a field has the focus.
fn new_record(app: &mut common::App) -> (String, f32) {
    common::click(app, "New Record");
    common::wait_until(app, "the new record's focused field", |app| {
        app.state().is_settled() && focused(app).is_some()
    });
    focused(app).unwrap()
}

/// Tab and Shift-Tab move the focus through the layout's stored tab order
/// (#848), not egui's widget order: from Age (place 1), where New Record
/// puts it, to Name (2), on to Note (3), and round to Age past Created,
/// which is outside the order. Shift-Tab goes back. The keys typed in the
/// frame of a Tab, after it, reach the field entered and no other; an edit
/// box's insertion point is after its text, nothing selected (FileMaker
/// Pro 26.0.3, #848), while the calendar's text is selected, so typing
/// replaces it (#964). With no widget focused, Tab goes to the first field.
#[test]
fn tab_moves_the_focus_through_the_stored_tab_order() {
    let (mut app, _state) = open(Vec::new());
    assert_eq!(new_record(&mut app).0, "Age");
    let tab = |app: &mut common::App, modifiers: egui::Modifiers, typed: &str| {
        let key = egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        app.event_modifiers(key, modifiers);
        if !typed.is_empty() {
            app.event(egui::Event::Text(typed.to_owned()));
        }
        app.run_steps(4);
        focused(app).map(|(label, _)| label)
    };
    let value =
        |app: &common::App, field: &str| common::text_field(app, field).value().unwrap_or_default();
    let (next, back) = (egui::Modifiers::NONE, egui::Modifiers::SHIFT);
    assert_eq!(tab(&mut app, next, "Zed").as_deref(), Some("Name"));
    assert_eq!(
        (value(&app, "Age"), value(&app, "Name")),
        ("".into(), "Zed".into())
    );
    assert_eq!(tab(&mut app, next, "").as_deref(), Some("Note"));
    assert_eq!(tab(&mut app, back, "Q").as_deref(), Some("Name"));
    assert_eq!(
        (value(&app, "Name"), value(&app, "Note")),
        ("ZedQ".into(), "".into()),
        "typed after Name's text, which stays in its draft"
    );
    assert_eq!(tab(&mut app, next, "").as_deref(), Some("Note"));
    assert_eq!(tab(&mut app, next, "").as_deref(), Some("Age"));
    // A click on blank canvas leaves no widget focused.
    let blank = egui::pos2(500.0, 300.0);
    app.event(egui::Event::PointerMoved(blank));
    for pressed in [true, false] {
        app.event(egui::Event::PointerButton {
            pos: blank,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    common::wait_until(&mut app, "the click's commit", |app| {
        app.state().is_settled() && app.ctx.memory(|memory| memory.focused()).is_none()
    });
    assert_eq!(tab(&mut app, next, "").as_deref(), Some("Age"));
    // Two Tabs and a key in one frame: the key reaches the field the second
    // Tab enters.
    for event in [
        egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: next,
        },
        egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: next,
        },
        egui::Event::Text("X".into()),
    ] {
        app.event(event);
    }
    app.run_steps(6);
    assert_eq!(
        focused(&app).map(|(label, _)| label).as_deref(),
        Some("Note")
    );
    assert_eq!(
        (value(&app, "Name"), value(&app, "Note")),
        ("ZedQ".into(), "X".into())
    );
    // Back round to the calendar, which holds text now: typing replaces it.
    assert_eq!(tab(&mut app, next, "").as_deref(), Some("Age"));
    assert_eq!(tab(&mut app, next, "").as_deref(), Some("Name"));
    assert_eq!(tab(&mut app, next, "Y").as_deref(), Some("Note"));
    assert_eq!(
        (value(&app, "Name"), value(&app, "Note")),
        ("ZedQ".into(), "Y".into()),
        "the calendar's text was selected"
    );
}

#[test]
fn window_names_and_uuids_follow_new_window() {
    let mut new_window = step(122);
    new_window.set_calculation(0, Some(&calc("\"Second\"")));
    // Select Window by name finds a name without case, else a window's
    // UUID (Claris, select-window.html; #320).
    let select = |name: &str| {
        let mut select = with_value(step(123), 1);
        select.set_calculation(0, Some(&calc(name)));
        select
    };
    let scripts = vec![script(
        205,
        "Windows probe",
        with_report(vec![
            set_variable("$$r", "\"\""),
            set_variable("$$u", "Get ( WindowUUID )"),
            probe(&["WindowNames", "WindowNames ( \"Contacts\" )"]),
            new_window,
            probe(&[
                "WindowNames",
                "Get ( WindowName )",
                "Get ( WindowUUID ) <> $$u",
                "Length ( Get ( WindowUUID ) )",
            ]),
            select("$$u"),
            probe(&["Get ( LastError )", "Get ( WindowName )"]),
            select("\"sECOND\""),
            probe(&["Get ( LastError )", "Get ( WindowName )"]),
            // A name as given wins over one that differs only in case.
            {
                let mut upper = step(122);
                upper.set_calculation(0, Some(&calc("\"SECOND\"")));
                upper
            },
            select("\"Second\""),
            probe(&["Get ( LastError )", "Get ( WindowName )"]),
            // Close Second, then SECOND, the window current before it.
            step(121),
            step(121),
            probe(&["WindowNames", "Get ( WindowUUID ) = $$u"]),
        ]),
    )];
    let (mut app, state) = open(scripts);
    let all = answers(&mut app, &state, "Windows probe");
    assert_eq!(all[0], ["Contacts", "Contacts"]);
    assert_eq!(all[1], ["Second\rContacts", "Second", "1", "32"]);
    assert_eq!(all[2], ["0", "Contacts"]);
    assert_eq!(all[3], ["0", "Second"]);
    assert_eq!(all[4], ["0", "Second"]);
    assert_eq!(all[5], ["Contacts", "1"]);
}
