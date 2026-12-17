//! Trust (criterion 8, its OpenMaker half): whether records written
//! through the provider calls the desktop window makes survive closing and
//! reopening the file as written. On a fresh copy of each file, every base
//! table is reached as Browse reaches it:
//!
//! - through a layout of its own: New Record (`create_record` with no
//!   values), an edit committed (`update_record`), Duplicate Record (the
//!   copy and the write the Records menu's command makes, in a record
//!   session then committed) and Delete Record (`delete_record`);
//! - otherwise through a portal showing it on its parent's layout: typing
//!   into the creation row (`write_record` of a new related record with the
//!   relationship's match fields from the parent record, as the window's
//!   commit writes it), an edit committed in the row (`write_record`), and
//!   a portal row deleted (`delete_related_record`). Duplicate Record
//!   duplicates the layout's record, not a portal row's, so this route has
//!   no duplicate.
//!
//! The field edited is one the layout or portal shows in a control the
//! user types into (not an option set), with a different value at each
//! stage; on a layout, one Duplicate Record copies when there is one
//! (`FieldDef::duplicate_copies`). First a baseline record in every table,
//! created and edited; then in every table a record created and edited,
//! and a record deleted (the original after duplicating it, or a second
//! portal row); then the file is closed and opened again. A table passes
//! when every call succeeds, the edited field reads as entered in the
//! baseline record and the record edited (the original before it is
//! deleted, and its copy too when Duplicate Record copies the field; else
//! the copy enters its own), and, after reopening, the table holds exactly
//! the records it held before (unchanged) and those left, each with every
//! stored value as read before closing (`calc_data`, all fields). A panic
//! is caught and reported with its table. A record session a failure left
//! open is reverted; when that fails, the measure stops there and the
//! provider is not used again, the tables left reported as not measured.
//! The written copies are left where the caller asks, for FileMaker's
//! consistency check and FileMaker Pro, which this does not run.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use om_data::calc::{Ctx, Date, Locale, ValueType};
use om_data::host::{CalcNeed, CalcSchema, FieldClass, FieldDef, RecordValues, TableDef};
use om_data::meta::{relation_option, JoinOp};
use om_data::{DataProvider, FieldChanges, RecordCapabilities, ScriptWrite};
use om_layout::ObjectKind;
use serde::Serialize;

use crate::scripting::window::{DuplicateCopy, Window};

#[derive(Serialize, Default)]
pub(super) struct TrustCard {
    pub tables: Vec<TrustTable>,
    /// The written copy, where it was left.
    pub written: Option<PathBuf>,
    /// Why the measure stopped short, if it did.
    pub error: Option<String>,
    /// How long reopening waited for the closed file to be released, when
    /// it had to: the local host keeps a file in use until its last task
    /// ends (`om-provider`'s `local.rs`).
    pub reopen_wait_ms: Option<u64>,
}

#[derive(Serialize)]
pub(super) struct TrustTable {
    pub table: String,
    /// How Browse reaches it: its layout, or a portal on a layout.
    pub route: String,
    pub passed: bool,
    /// The first error, panic or difference.
    pub error: Option<String>,
}

enum Route {
    /// The table's own layout.
    Layout,
    /// A portal on the layout of `parent` (an index into the targets);
    /// each match field pairs the parent's field with this table's.
    Portal {
        parent: usize,
        matches: Vec<(u64, u64)>,
    },
}

struct Target {
    table: String,
    table_id: u64,
    /// The layout written through: the table's own, or the parent's.
    layout: u32,
    route_name: String,
    route: Route,
    /// The field edited: its id, name and type.
    field: Option<Edited>,
    /// Whether Duplicate Record copies the field edited
    /// (`FieldDef::duplicate_copies`), so that the copy reads as edited.
    duplicated: bool,
    capabilities: RecordCapabilities,
    baseline: Option<i64>,
    /// The record left from step 2, and the record deleted.
    kept: Option<i64>,
    deleted: Option<i64>,
    /// Each record's stored values (their debug form): those the table
    /// held before anything was written, and all, read before closing.
    existing: BTreeMap<u64, String>,
    before: BTreeMap<u64, String>,
    error: Option<String>,
}

impl Target {
    fn new(table: &TableDef, layout: u32, route_name: String, route: Route) -> Target {
        Target {
            table: table.name.clone(),
            table_id: table.id,
            layout,
            route_name,
            route,
            field: None,
            duplicated: false,
            capabilities: RecordCapabilities::default(),
            baseline: None,
            kept: None,
            deleted: None,
            existing: BTreeMap::new(),
            before: BTreeMap::new(),
            error: None,
        }
    }

    fn portal(&self) -> bool {
        matches!(self.route, Route::Portal { .. })
    }
}

/// The stages the field is written in: the baseline record, a new
/// record, its edit, a second portal row.
const BASELINE: usize = 0;
const CREATED: usize = 1;
const EDITED: usize = 2;
const SECOND: usize = 3;
const STAGES: [&str; 4] = ["baseline", "created", "edited", "second"];

/// What is entered into a field of type `kind` of `table` at `stage`:
/// different at each stage, so that an edit that is lost shows. A date is
/// typed as the file's `locale` shows one (`13/11/2026` in a French file),
/// the order its users type and its commit parses.
fn entered(locale: &Locale, kind: ValueType, table: &str, stage: usize) -> String {
    let n = stage as u32;
    let date = || {
        let date = Date::from_ymd(2026, 11, 13 + n).expect("a date");
        date.format(locale)
    };
    match kind {
        ValueType::Number => format!("{}", 41 + n),
        ValueType::Date => date(),
        ValueType::Time => format!("10:3{n}:00"),
        ValueType::Timestamp => format!("{} 10:3{n}:00", date()),
        _ => format!("Trust {} {table}", STAGES[stage]),
    }
}

/// A field object the user types into in Browse: no checkbox set, radio
/// button set or pop-up menu (which offer their list's values instead),
/// and entry allowed.
fn typing_control(object: &om_layout::LayoutObject) -> bool {
    object.field_obj.as_ref().is_some_and(|f| {
        !matches!(f.display_type, 2..=4) && f.field_entry(false) == om_layout::FieldEntry::Edit
    })
}

/// A field the user may type into: stored data, not global, container or
/// repeating.
fn typed_field(def: &FieldDef) -> bool {
    def.class == FieldClass::Data
        && !def.global
        && def.value_type != ValueType::Container
        && def.repetitions <= 1
}

/// A field edited: its id, name and type.
type Edited = (u64, String, ValueType);

/// The field to edit among `fields`, each with whether Duplicate Record
/// copies it: one it copies, so that the copy reads as edited, else one it
/// enters anew (an auto-entry); among those a text field, else the first.
fn pick(fields: Vec<(Edited, bool)>) -> Option<(Edited, bool)> {
    fields
        .into_iter()
        .min_by_key(|(field, copied)| (!copied, field.2 != ValueType::Text))
}

fn panic_text(panic: Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| "a panic".into())
}

/// `f`'s result, a panic in it as an error.
fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f))
        .map_err(|p| format!("panicked: {}", panic_text(p)))
        .and_then(|r| r)
}

/// Every record of `table` with its stored values, as the window's
/// calculations read them.
fn records(
    provider: &mut dyn DataProvider,
    table: u64,
) -> Result<BTreeMap<u64, RecordValues>, String> {
    let data = provider
        .calc_data(&[CalcNeed::Records { table }])
        .map_err(|e| e.message)?;
    let ids: Vec<u64> = data
        .tables
        .get(&table)
        .map(|ids| ids.to_vec())
        .unwrap_or_default();
    let needs: Vec<CalcNeed> = ids
        .iter()
        .map(|&record| CalcNeed::Record { table, record })
        .collect();
    let data = provider.calc_data(&needs).map_err(|e| e.message)?;
    ids.into_iter()
        .map(|id| {
            let values = data
                .records
                .get(&(table, id))
                .cloned()
                .flatten()
                .ok_or_else(|| format!("record {id} does not read"))?;
            Ok((id, (*values).clone()))
        })
        .collect()
}

/// Record `id` of `table` with its stored values.
fn record(provider: &mut dyn DataProvider, table: u64, id: i64) -> Result<RecordValues, String> {
    let key = (table, id as u64);
    let data = provider
        .calc_data(&[CalcNeed::Record {
            table,
            record: key.1,
        }])
        .map_err(|e| e.message)?;
    let values = data.records.get(&key).cloned().flatten();
    values
        .map(|values| (*values).clone())
        .ok_or_else(|| format!("record {id} does not read"))
}

fn text(schema: &CalcSchema, values: &RecordValues, field: u64) -> String {
    let cx = Ctx::new(
        &schema.locale,
        Date::from_ymd(2026, 11, 13).expect("a date"),
    );
    values
        .get(field, 1)
        .map(|v| v.to_text(&cx).as_str().to_owned())
        .unwrap_or_default()
}

/// The table's own layout, the field edited there, and what Browse may do.
fn layout_target(
    provider: &mut dyn DataProvider,
    table: &TableDef,
    (layout, occurrence): (u32, u64),
    name: &str,
) -> Target {
    let mut t = Target::new(table, layout, format!("layout {name}"), Route::Layout);
    let read = guarded(|| {
        let capabilities = provider
            .record_capabilities(layout)
            .map_err(|e| e.message)?;
        // The table's fields the layout shows outside portals in a control
        // the user types into.
        let render = provider
            .render_layout(layout)
            .map_err(|e| e.message)?
            .ok_or("the layout does not render")?;
        let shown: BTreeSet<u64> = render
            .layout
            .objects
            .objects
            .iter()
            .filter(|o| {
                typing_control(o)
                    && crate::document::portals::enclosing(&render.layout, o.id).is_none()
            })
            .filter_map(|o| {
                let spec = o.field_spec()?;
                (om_layout::occurrence_id(spec.table_key)? == occurrence && spec.repetition <= 1)
                    .then_some(spec.field_id()?)
            })
            .collect();
        let page = provider.records(layout, 0, 1).map_err(|e| e.message)?;
        let fields = page
            .fields
            .iter()
            .filter(|f| capabilities.can_edit(f))
            .filter_map(|f| {
                let def = table.fields.values().find(|d| d.name == f.name)?;
                (typed_field(def) && shown.contains(&def.id)).then(|| {
                    let field = (def.id, f.name.clone(), def.value_type);
                    (field, def.duplicate_copies())
                })
            })
            .collect();
        if !capabilities.create || !capabilities.delete {
            return Err("the provider does not let Browse create and delete records".into());
        }
        let field = pick(fields).ok_or("no field on the layout takes typing")?;
        Ok((capabilities, field))
    });
    match read {
        Ok((capabilities, (field, duplicated))) => {
            t.capabilities = capabilities;
            t.field = Some(field);
            t.duplicated = duplicated;
        }
        Err(e) => t.error = Some(format!("reading the layout: {e}")),
    }
    t
}

/// A portal of `table` on a layout of one of `targets`' tables, through a
/// direct relationship that allows creating its records: its route and
/// the portal's field of the table the user may type into.
fn portal_target(
    provider: &mut dyn DataProvider,
    schema: &CalcSchema,
    targets: &[Target],
    table: &TableDef,
) -> Option<Target> {
    for entry in schema.layouts() {
        let Some(own) = entry.occurrence else {
            continue;
        };
        let Some(parent) = schema.table_of(own).and_then(|t| {
            targets
                .iter()
                .position(|p| p.table_id == t.id && !p.portal())
        }) else {
            continue;
        };
        let Ok(Some(render)) = provider.render_layout(entry.id) else {
            continue;
        };
        let layout = &render.layout;
        let capabilities = provider.record_capabilities(entry.id).unwrap_or_default();
        for portal in layout
            .objects
            .objects
            .iter()
            .filter(|o| o.kind() == ObjectKind::Portal)
        {
            let Some(occurrence) = portal
                .portal
                .as_ref()
                .and_then(|p| om_layout::occurrence_id(p.table_alias_key))
            else {
                continue;
            };
            if schema.table_of(occurrence).map(|t| t.id) != Some(table.id) {
                continue;
            }
            let Some(path) = schema.path(own, occurrence) else {
                continue;
            };
            let [hop] = path.as_slice() else {
                continue;
            };
            let creates = schema.relationships().iter().any(|r| {
                (r.left == hop.from
                    && r.right == hop.to
                    && r.options & relation_option::CREATE_LEFT_TO_RIGHT != 0)
                    || (r.right == hop.from
                        && r.left == hop.to
                        && r.options & relation_option::CREATE_RIGHT_TO_LEFT != 0)
            });
            if !creates {
                continue;
            }
            let matches: Vec<(u64, u64)> = hop
                .predicates
                .iter()
                .filter(|p| p.op == JoinOp::Equal)
                .map(|p| (p.left, p.right))
                .collect();
            let fields = layout
                .objects
                .objects
                .iter()
                .filter(|o| {
                    typing_control(o)
                        && crate::document::portals::enclosing(layout, o.id) == Some(portal.id)
                })
                .filter_map(|o| {
                    let spec = o.field_spec()?;
                    if om_layout::occurrence_id(spec.table_key)? != occurrence {
                        return None;
                    }
                    let def = table.fields.get(&spec.field_id()?)?;
                    // A portal row is not duplicated: every field ranks
                    // as copied.
                    (typed_field(def)
                        && !matches.iter().any(|m| m.1 == def.id)
                        && capabilities.can_edit_related(occurrence, def.id))
                    .then(|| ((def.id, def.name.clone(), def.value_type), true))
                })
                .collect();
            let mut t = Target::new(
                table,
                entry.id,
                format!("portal on layout {}", entry.name),
                Route::Portal { parent, matches },
            );
            t.field = pick(fields).map(|(field, _)| field);
            if t.field.is_none() {
                t.error = Some("no field of the portal takes typing".into());
            }
            return Some(t);
        }
    }
    None
}

/// How Browse reaches each base table: tables with a layout of their own
/// first, as portals need their parents' records.
fn targets(
    provider: &mut dyn DataProvider,
    schema: &CalcSchema,
    card: &mut TrustCard,
) -> Vec<Target> {
    let mut out = Vec::new();
    let mut unreached = Vec::new();
    for table in schema.tables() {
        let layout = schema.layouts().iter().find(|l| {
            l.occurrence
                .and_then(|o| schema.table_of(o))
                .is_some_and(|t| t.id == table.id)
        });
        match layout {
            Some(l) => out.push(layout_target(
                provider,
                table,
                (l.id, l.occurrence.unwrap_or_default()),
                &l.name,
            )),
            None => unreached.push(table),
        }
    }
    for table in unreached {
        match portal_target(provider, schema, &out, table) {
            Some(t) => out.push(t),
            None => card.tables.push(TrustTable {
                table: table.name.clone(),
                route: "-".into(),
                passed: false,
                error: Some(
                    "no layout or creating portal shows the table: Browse cannot reach it".into(),
                ),
            }),
        }
    }
    out
}

/// A new record with its field set as at `stage`, as Browse makes one: New
/// Record then the edit committed, or typing into the creation row.
fn create(
    provider: &mut dyn DataProvider,
    schema: &CalcSchema,
    targets: &[Target],
    t: &Target,
    stage: usize,
) -> Result<i64, String> {
    match &t.route {
        Route::Layout => {
            let record = provider
                .create_record(t.layout, FieldChanges::new())
                .map_err(|e| format!("New Record: {}", e.message))?;
            edit(provider, &schema.locale, t, record.id, stage)?;
            Ok(record.id)
        }
        Route::Portal { parent, matches } => {
            let parent = &targets[*parent];
            let key = parent.baseline.ok_or("the parent record was not made")?;
            let values = records(provider, parent.table_id)?
                .remove(&(key as u64))
                .ok_or("the parent record does not read")?;
            let mut cells: BTreeMap<u64, Option<String>> = matches
                .iter()
                .map(|&(left, right)| {
                    let key = self::text(schema, &values, left);
                    (right, (!key.is_empty()).then_some(key))
                })
                .collect();
            let mut typed = BTreeSet::new();
            if let Some((id, _, kind)) = &t.field {
                let entered = entered(&schema.locale, *kind, &t.table, stage);
                cells.insert(*id, Some(entered));
                typed.insert(*id);
            }
            let record = provider
                .write_record(&ScriptWrite {
                    layout: t.layout,
                    table: Some(t.table_id),
                    record: None,
                    cells,
                    fields: FieldChanges::new(),
                    entered: typed.clone(),
                    typed,
                    skip_validation: false,
                    privilege_set: None,
                    record_number: None,
                    prepared: None,
                    single_field_step: false,
                    assignments: None,
                    assigned_history: None,
                    styled: Default::default(),
                })
                .map_err(|e| format!("typing into the creation row: {}", e.message))?;
            Ok(record.id)
        }
    }
}

/// The field of `record` set as at `stage` and committed.
fn edit(
    provider: &mut dyn DataProvider,
    locale: &Locale,
    t: &Target,
    record: i64,
    stage: usize,
) -> Result<(), String> {
    let (id, name, kind) = t.field.as_ref().ok_or("no field to edit")?;
    let entered = entered(locale, *kind, &t.table, stage);
    let result = if t.portal() {
        provider.write_record(&ScriptWrite {
            layout: t.layout,
            table: Some(t.table_id),
            record: Some(record),
            cells: BTreeMap::from([(*id, Some(entered))]),
            fields: FieldChanges::new(),
            typed: BTreeSet::from([*id]),
            entered: BTreeSet::from([*id]),
            skip_validation: false,
            privilege_set: None,
            record_number: None,
            prepared: None,
            single_field_step: false,
            assignments: None,
            assigned_history: None,
            styled: Default::default(),
        })
    } else {
        provider.update_record(
            t.layout,
            record,
            FieldChanges::from([(name.clone(), Some(entered))]),
        )
    };
    result
        .map(|_| ())
        .map_err(|e| format!("committing an edit of {name}: {}", e.message))
}

/// Duplicate Record of `record` as the Records menu's command makes it
/// (`WorkerHost::create_duplicate`), in a window showing the record on the
/// table's layout: the copy the command writes ([`DuplicateCopy::of`]),
/// written by [`Window::make_duplicate`] in the record session the window
/// opens for a new record (#892), which is then committed, as leaving the
/// record commits it.
fn duplicate(
    provider: &mut dyn DataProvider,
    schema: &CalcSchema,
    t: &Target,
    record: i64,
) -> Result<i64, String> {
    let mut window = Window::default();
    window.state.layout = Some(t.layout);
    window.state.record = Some(record);
    let session = window.open_new_record(provider);
    let copy = match window.current(provider) {
        Ok(Some((fields, row))) if row.id == record => DuplicateCopy::of(
            provider,
            t.layout,
            schema.table(t.table_id),
            &t.capabilities,
            (fields, row),
            false,
        )
        .map_err(|e| e.message),
        Ok(_) => Err("the record to duplicate is not on the layout".into()),
        Err(e) => Err(e.message),
    };
    let copy = copy.map_err(|e| {
        if session {
            let _ = provider.revert_transaction();
        }
        format!("Duplicate Record: {e}")
    })?;
    // The set Get ( CurrentPrivilegeSetName ) names, as the window's write
    // carries it (`WorkerHost::current_set_name`).
    let privilege_set = provider
        .account_privileges()
        .map(|set| set.account_set_name)
        .filter(|name| !name.is_empty());
    let made = window
        .make_duplicate(provider, session, copy, privilege_set)
        .map_err(|e| format!("Duplicate Record: {}", e.message))?;
    if session {
        if let Err(e) = provider.commit_record_session(false) {
            if provider.record_session_open() {
                let _ = provider.revert_transaction();
            }
            return Err(format!("committing Duplicate Record: {}", e.message));
        }
    }
    Ok(made.record.id)
}

/// Step 2 for one table: the record created and edited, and the one
/// deleted.
fn work(
    provider: &mut dyn DataProvider,
    schema: &CalcSchema,
    targets: &[Target],
    t: &Target,
) -> Result<(i64, i64), String> {
    let made = create(provider, schema, targets, t, CREATED)?;
    edit(provider, &schema.locale, t, made, EDITED)?;
    if t.portal() {
        // A second row, deleted as a portal row is.
        let second = create(provider, schema, targets, t, SECOND)?;
        provider
            .delete_related_record(t.table_id, second)
            .map_err(|e| format!("deleting a portal row: {}", e.message))?;
        Ok((made, second))
    } else {
        let copy = duplicate(provider, schema, t, made)?;
        // The edit, on the record duplicated: a copy enters its own value
        // of a field Duplicate Record does not copy.
        let values = record(provider, t.table_id, made)?;
        reads_as_entered(schema, t, made, &values, EDITED)?;
        provider
            .delete_record(t.layout, made)
            .map_err(|e| format!("Delete Record: {}", e.message))?;
        Ok((copy, made))
    }
}

/// Whether the field edited of `record` (`values` its stored values) reads
/// as entered at `stage`.
fn reads_as_entered(
    schema: &CalcSchema,
    t: &Target,
    record: i64,
    values: &RecordValues,
    stage: usize,
) -> Result<(), String> {
    let Some((id, name, kind)) = &t.field else {
        return Ok(());
    };
    let shown = text(schema, values, *id);
    let entered = entered(&schema.locale, *kind, &t.table, stage);
    if shown != entered {
        return Err(format!(
            "record {record}'s {name} reads “{shown}”, not “{entered}”"
        ));
    }
    Ok(())
}

/// Before closing: the edited fields read as entered, and a portal's
/// records match its parent record (so they show in its portal); every
/// record's stored values kept to compare.
fn read_before(
    provider: &mut dyn DataProvider,
    schema: &CalcSchema,
    targets: &[Target],
    t: &Target,
) -> Result<BTreeMap<u64, String>, String> {
    let records = records(provider, t.table_id)?;
    for (id, values) in &t.existing {
        let now = records.get(id).map(|v| format!("{:?}", v.values));
        if now.as_ref() != Some(values) {
            return Err(format!(
                "record {id}, there before anything was written, is gone or changed"
            ));
        }
    }
    if let Route::Portal { parent, matches } = &t.route {
        let parent = &targets[*parent];
        let key = parent.baseline.ok_or("the parent record was not made")? as u64;
        let parent_values = self::records(provider, parent.table_id)?
            .remove(&key)
            .ok_or("the parent record is gone")?;
        for record in [t.baseline, t.kept].into_iter().flatten() {
            let values = records
                .get(&(record as u64))
                .ok_or_else(|| format!("record {record} is gone"))?;
            for &(left, right) in matches {
                let (want, got) = (
                    text(schema, &parent_values, left),
                    text(schema, values, right),
                );
                if want.is_empty() || want != got {
                    return Err(format!(
                        "record {record}'s match field reads “{got}”, the parent's key “{want}”"
                    ));
                }
            }
        }
    }
    // A copy of a layout's record entered its own value of a field
    // Duplicate Record does not copy: only its stored values, read here,
    // are compared, after reopening.
    let kept = t.kept.filter(|_| t.portal() || t.duplicated);
    for (record, stage) in [(t.baseline, BASELINE), (kept, EDITED)] {
        let Some(record) = record else { continue };
        let values = records
            .get(&(record as u64))
            .ok_or_else(|| format!("record {record} is gone"))?;
        reads_as_entered(schema, t, record, values, stage)?;
    }
    Ok(records
        .into_iter()
        .map(|(id, values)| (id, format!("{:?}", values.values)))
        .collect())
}

/// After reopening: exactly the records left, each as before.
fn read_after(provider: &mut dyn DataProvider, t: &Target) -> Result<(), String> {
    let after: BTreeMap<u64, String> = records(provider, t.table_id)?
        .into_iter()
        .map(|(id, values)| (id, format!("{:?}", values.values)))
        .collect();
    let expected: BTreeSet<u64> = t
        .existing
        .keys()
        .copied()
        .chain(
            [t.baseline, t.kept]
                .into_iter()
                .flatten()
                .map(|id| id as u64),
        )
        .collect();
    let ids: BTreeSet<u64> = after.keys().copied().collect();
    if ids != expected {
        return Err(format!(
            "records {ids:?}, expected {expected:?} (record {:?} deleted)",
            t.deleted
        ));
    }
    match after
        .iter()
        .find(|(id, values)| t.before.get(id) != Some(values))
    {
        Some((id, _)) => Err(format!("record {id}'s stored values changed")),
        None => Ok(()),
    }
}

/// The measure on a copy of `original` in `dir`; the written copy left in
/// `keep` as `name`.
pub(super) fn card(original: &Path, dir: &Path, keep: Option<&Path>, name: &str) -> TrustCard {
    let mut card = TrustCard::default();
    let copy = dir.join("trust.fmp12");
    if let Err(e) = std::fs::create_dir_all(dir).and_then(|()| std::fs::copy(original, &copy)) {
        card.error = Some(format!("The file could not be copied: {e}"));
        return card;
    }
    if let Err(e) = guarded(|| measure(&copy, &mut card)) {
        card.error = Some(e);
    }
    if let Some(keep) = keep {
        let to = keep.join(name);
        match std::fs::create_dir_all(keep).and_then(|()| copy_released(&copy, &to)) {
            Ok(()) => card.written = Some(to),
            Err(e) => card.error = Some(format!("The written copy could not be kept: {e}")),
        }
    }
    card
}

/// Copy the file at `from` once its host has let go of it, holding the
/// lock the host takes (an exclusive `flock` on the file at the path;
/// `om-server`'s `filelock.rs`) so that what is copied is the file as last
/// saved, never one being written. Waits up to 30 s.
pub(super) fn copy_released(from: &Path, to: &Path) -> std::io::Result<()> {
    let started = std::time::Instant::now();
    loop {
        let file = std::fs::File::open(from)?;
        match file.try_lock() {
            Ok(()) => {
                #[cfg(unix)]
                {
                    // A save renames a new file into place: lock what is at
                    // the path now.
                    use std::os::unix::fs::MetadataExt;
                    let (held, there) = (file.metadata()?, std::fs::metadata(from)?);
                    if (held.dev(), held.ino()) != (there.dev(), there.ino()) {
                        continue;
                    }
                }
                std::fs::copy(from, to)?;
                return Ok(());
            }
            Err(std::fs::TryLockError::WouldBlock)
                if started.elapsed() < std::time::Duration::from_secs(30) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::other(
                    "the file was still in use 30 s after it was closed",
                ))
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

fn open(copy: &Path) -> Result<Box<dyn DataProvider>, String> {
    let mut provider: Box<dyn DataProvider> = om_provider::NativeProvider::from_env()
        .map(|p| Box::new(p) as Box<dyn DataProvider>)
        .map_err(|e| e.message)?;
    super::open(&mut *provider, copy)?;
    Ok(provider)
}

/// After a table's step failed: the record session it left open reverted,
/// as Revert Record leaves a new record. A panic skips the step's own
/// revert, and the session would hold its record, and the container
/// references it took, into the next table's steps. Err when one is still
/// held.
fn settle(provider: &mut dyn DataProvider) -> Result<(), String> {
    guarded(|| {
        if !provider.record_session_held() {
            return Ok(());
        }
        provider.revert_record_session().map_err(|e| e.message)?;
        if provider.record_session_held() {
            return Err("it is still open after Revert".into());
        }
        Ok(())
    })
    .map_err(|e| format!("the record session it left open did not revert: {e}"))
}

/// `step` for each table not failed yet, its result kept by `keep`, a
/// failure (`what` before it) the table's error, then [`settle`]d. Err
/// when that fails: the table's index and why.
fn each<T>(
    provider: &mut dyn DataProvider,
    targets: &mut [Target],
    what: &str,
    step: impl Fn(&mut dyn DataProvider, &[Target], &Target) -> Result<T, String>,
    keep: impl Fn(&mut Target, T),
) -> Result<(), (usize, String)> {
    for i in 0..targets.len() {
        if targets[i].error.is_some() {
            continue;
        }
        match guarded(|| step(provider, targets, &targets[i])) {
            Ok(value) => keep(&mut targets[i], value),
            Err(e) => {
                targets[i].error = Some(format!("{what}: {e}"));
                settle(provider).map_err(|e| (i, e))?;
            }
        }
    }
    Ok(())
}

/// Each table's result on the card.
fn report(card: &mut TrustCard, targets: Vec<Target>) {
    for t in targets {
        card.tables.push(TrustTable {
            passed: t.error.is_none(),
            table: t.table,
            route: t.route_name,
            error: t.error,
        });
    }
}

fn measure(copy: &Path, card: &mut TrustCard) -> Result<(), String> {
    let mut provider = open(copy).map_err(|e| format!("Opening: {e}"))?;
    let schema = provider
        .calc_schema()
        .map_err(|e| e.message)?
        .ok_or("no calculation schema")?;
    let mut targets = targets(&mut *provider, &schema, card);
    let schema = &schema;
    let written = each(
        &mut *provider,
        &mut targets,
        // The records each table holds before anything is written, which
        // are to survive unchanged.
        "reading the records there",
        |provider, _, t| records(provider, t.table_id),
        |t, records| {
            t.existing = records
                .into_iter()
                .map(|(id, values)| (id, format!("{:?}", values.values)))
                .collect()
        },
    )
    .and_then(|()| {
        each(
            &mut *provider,
            &mut targets,
            "the baseline record",
            |provider, all, t| create(provider, schema, all, t, BASELINE),
            |t, id| t.baseline = Some(id),
        )
    })
    .and_then(|()| {
        each(
            &mut *provider,
            &mut targets,
            "creating, editing and deleting",
            |provider, all, t| work(provider, schema, all, t),
            |t, (kept, deleted)| {
                t.kept = Some(kept);
                t.deleted = Some(deleted);
            },
        )
    })
    .and_then(|()| {
        each(
            &mut *provider,
            &mut targets,
            "reading back before closing",
            |provider, all, t| read_before(provider, schema, all, t),
            |t, before| t.before = before,
        )
    });
    if let Err((at, why)) = written {
        // A session that would not revert could hold records into any
        // later step: the provider is not used again.
        drop(provider);
        let why = format!("after {}'s failure, {why}", targets[at].table);
        for t in &mut targets {
            t.error
                .get_or_insert_with(|| format!("not measured: {why}"));
        }
        report(card, targets);
        return Err(format!("The measure stopped {why}."));
    }
    provider.close();
    drop(provider);

    // Reopened as soon as the closed file is released, within 30 s.
    let started = std::time::Instant::now();
    let mut provider = loop {
        match open(copy) {
            Ok(provider) => break provider,
            Err(e)
                if e.contains("already open")
                    && started.elapsed() < std::time::Duration::from_secs(30) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(format!("Reopening: {e}")),
        }
    };
    let waited = started.elapsed().as_millis() as u64;
    card.reopen_wait_ms = (waited >= 100).then_some(waited);
    for t in &mut targets {
        if t.error.is_some() {
            continue;
        }
        if let Err(e) = guarded(|| read_after(&mut *provider, t)) {
            t.error = Some(format!("after reopening: {e}"));
        }
    }
    provider.close();
    report(card, targets);
    Ok(())
}

#[path = "../../../om-server/tests/fixtures/tasks.rs"]
mod fixture;

/// The Tasks fixture's tree, opened as the measure opens files: the
/// account the file suggests, with an empty password.
fn tasks_tree() -> om_hbam::OwnedNode {
    let mut root = fixture::tree(&[fixture::script(1, "Greet", Vec::new())], true);
    fixture::add_local_accounts(&mut root);
    fixture::put_account(&mut root, 2, "", Some(&fixture::ACTIVE_STATUS), 1);
    root
}

/// The whole measure of Tasks when its layout lets the user type into Name,
/// auto-entered as the constant "Default" (Data, `0x4`), alone or with Due,
/// an ordinary Date, in a French file. Duplicate Record enters the copy's
/// own Name, not the edited one (`FieldDef::duplicate_copies`), so the edit
/// is checked on the record duplicated, and the copy is checked by its own
/// values across reopening. With Due shown, Due is edited, as Duplicate
/// Record copies it, and typed day first as the file's locale has it (a
/// US date, 11/13/2026, is no date there).
#[test]
fn trust_passes_a_table_whose_edited_field_duplicate_record_enters_anew() {
    use fixture::{DUE, NAME, OCCURRENCE, TABLE};
    use om_data::calc::Locale;
    use om_hbam::slot::uint_segment;
    use om_hbam::{serial, OwnedNode};
    use om_layout::encode::{bytes, double, uint};
    for (locale, shown) in [
        (Locale::en_us(), &[NAME][..]),
        (Locale::fr_fr(), &[NAME, DUE][..]),
    ] {
        let dir = tempfile::tempdir().expect("a temporary folder");
        let mut root = tasks_tree();
        root.put(
            &[&[2], &[0x0d]],
            OwnedNode::leaf(Vec::new(), locale.to_record()),
        );
        fixture::set_field_options(&mut root, TABLE, NAME, 0x4);
        root.put(
            &[
                &uint_segment(TABLE),
                &[3],
                &[5],
                &uint_segment(NAME),
                &[0x0d],
            ],
            om_scripts::text_node(&[], "Default"),
        );
        // Layout 1 a Form layout whose body holds only an edit box of each
        // field shown.
        let layout = uint_segment(fixture::LAYOUT);
        let alias = serial::decode(&uint_segment(OCCURRENCE)).expect("an occurrence key");
        let mut def = Vec::new();
        uint(2, alias, &mut def);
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
        let mut part = vec![0, 0, 0, shown.len() as u8];
        let mut store = Vec::new();
        for key in 1..=shown.len() as u64 {
            part.extend([2, 1, key as u8]);
            uint(1, key, &mut store);
        }
        for (key, &field) in (1..).zip(shown) {
            let top = 20.0 + 40.0 * (key - 1) as f64;
            let frame = om_layout::Rect {
                top,
                left: 110.0,
                bottom: top + 22.0,
                right: 230.0,
                other: Vec::new(),
            };
            let object = om_layout::encode::field_object(key, &frame, alias, field);
            bytes(2, &object, &mut store);
        }
        root.put(
            &[&[4], &[5], &layout, &[3], &[1], &[7]],
            OwnedNode::leaf(Vec::new(), part),
        );
        root.put(
            &[&[4], &[5], &layout, &[7]],
            OwnedNode::leaf(Vec::new(), store),
        );
        let path = dir.path().join(fixture::FILE);
        fixture::write_tree(&path, &root);

        let card = card(&path, &dir.path().join("trust"), None, fixture::FILE);
        assert_eq!(card.error, None, "{shown:?}");
        let tasks = card.tables.iter().find(|t| t.table == "Tasks");
        let tasks = tasks.expect("Tasks measured");
        assert_eq!(tasks.route, "layout Tasks");
        assert!(tasks.passed, "{shown:?}: {:?}", tasks.error);
    }
}

/// A table's step that panics with a new record held in the window's
/// record session (Duplicate Record written, not yet committed): the
/// session is reverted, the record with it, before the next table's step.
#[test]
fn a_panic_with_a_record_held_reverts_its_session() {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let path = dir.path().join(fixture::FILE);
    fixture::write_tree(&path, &tasks_tree());
    let mut provider = open(&path).expect("the file opens");
    let schema = provider.calc_schema().unwrap().expect("a schema");
    let tables = [
        (fixture::TABLE, fixture::LAYOUT),
        (fixture::NOTES, fixture::NOTES_LAYOUT),
    ];
    let mut targets: Vec<Target> = tables
        .into_iter()
        .map(|(table, layout)| {
            let table = schema.table(table).expect("a table");
            Target::new(table, layout as u32, table.name.clone(), Route::Layout)
        })
        .collect();
    let stepped = each(
        &mut *provider,
        &mut targets,
        "the step",
        |provider, _, t| {
            if t.table_id == fixture::TABLE {
                let mut window = Window::default();
                window.state.layout = Some(t.layout);
                window.state.record = Some(1);
                assert!(window.open_new_record(provider), "a record session");
                let capabilities = provider.record_capabilities(t.layout).unwrap();
                let (fields, row) = window.current(provider).unwrap().expect("record 1");
                let table = schema.table(t.table_id);
                let copy = DuplicateCopy::of(
                    provider,
                    t.layout,
                    table,
                    &capabilities,
                    (fields, row),
                    false,
                );
                let copy = copy.expect("the copy");
                window.make_duplicate(provider, true, copy, None).unwrap();
                panic!("the record held");
            }
            let made = provider.create_record(t.layout, FieldChanges::new());
            made.map(|_| ()).map_err(|e| e.message)
        },
        |_, ()| (),
    );
    assert_eq!(stepped, Ok(()));
    let error = targets[0].error.as_deref().unwrap_or_default();
    assert!(error.ends_with("panicked: the record held"), "{error}");
    assert_eq!(targets[1].error, None);
    assert!(!provider.record_session_held());
    let tasks = records(&mut *provider, fixture::TABLE).unwrap();
    assert_eq!(tasks.into_keys().collect::<Vec<_>>(), [1, 2]);
    provider.close();
}

/// Duplicate Record of a record of a local table with an ordinary Text
/// field, an empty embedded Container of 4 repetitions and a replacing
/// Text auto-entry of 4 repetitions reading its filenames (#1313): the
/// copy takes the fields the Records menu's command copies, and the
/// calculated filenames, which the provider refuses a direct write into,
/// are entered anew, not written.
#[test]
fn duplicate_copies_what_the_records_menu_copies() {
    use fixture::{OCCURRENCE, TABLE};
    const ATTACHMENT: u64 = 40;
    const FILENAMES: u64 = 41;
    let dir = tempfile::tempdir().expect("a temporary folder");
    let mut root = tasks_tree();
    fixture::add_field(&mut root, TABLE, ATTACHMENT, "Attachment", 1, 6, 0, 0, 0);
    fixture::set_field_repetitions(&mut root, TABLE, ATTACHMENT, 4);
    fixture::add_field(&mut root, TABLE, FILENAMES, "Filenames", 1, 1, 0, 0x88, 0);
    fixture::set_field_repetitions(&mut root, TABLE, FILENAMES, 4);
    let mut names = fixture::names();
    names.add_field(TABLE, ATTACHMENT, "Attachment");
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, OCCURRENCE),
        FILENAMES,
        5,
        "GetContainerAttribute ( Attachment ; \"Filename\" )",
    );
    let path = dir.path().join(fixture::FILE);
    fixture::write_tree(&path, &root);

    let mut provider = open(&path).expect("the file opens");
    let schema = provider.calc_schema().unwrap().expect("a schema");
    let table = schema.table(TABLE).expect("Tasks");
    let layout = fixture::LAYOUT as u32;
    let mut t = Target::new(table, layout, "layout Tasks".into(), Route::Layout);
    t.capabilities = provider.record_capabilities(layout).unwrap();
    let copy = duplicate(&mut *provider, &schema, &t, 1).expect("Duplicate Record");
    assert_ne!(copy, 1);
    let records = records(&mut *provider, TABLE).unwrap();
    let (original, made) = (&records[&1], &records[&(copy as u64)]);
    // The fields Duplicate Record copies, Name the ordinary Text among them.
    for field in table.fields.values().filter(|f| f.duplicate_copies()) {
        let id = field.id;
        let (is, was) = (made.get(id, 1), original.get(id, 1));
        assert_eq!(format!("{is:?}"), format!("{was:?}"), "{}", field.name);
    }
    assert_eq!(text(&schema, made, fixture::NAME), "Write tests");
    // Auto-entered on the copy: its creator, and the filenames of its
    // container, which is empty as the original's is.
    assert_eq!(text(&schema, made, fixture::CREATOR), "Admin");
    for repetition in 1..=4 {
        for field in [ATTACHMENT, FILENAMES] {
            let value = made.get(field, repetition);
            assert!(value.is_none(), "{field}, {repetition}: {value:?}");
        }
    }
    provider.close();
}
