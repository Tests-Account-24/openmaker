//! The alpha scorecard (ROADMAP.md, "Alpha gate"; docs/development.md):
//! what still blocks a user of each given `.fmp12` file, measured with the
//! desktop client's own decisions. Each file is copied and opened as File >
//! Open does (`DataProvider::open_local`, the account the file suggests and
//! an empty password); nothing is drawn and no step runs.
//!
//! - Edit: each base table through the record planner the provider plans
//!   writes with, and each field object through Browse's edit gates
//!   ([`crate::document::browse_edits`]; option sets'
//!   `om_data::choice::availability`, or `related_availability` in a
//!   portal row or of a related field; a related field's
//!   `RecordCapabilities::can_edit_related`), and in a portal's creation
//!   row as `paint_new_row` decides. The gates that need a live window
//!   (`Evaluator::related_record`, `portal_allows_creation`,
//!   `new_related_field`) are mirrored here, assuming a related record;
//!   the repetitions the related editors take come from the check they
//!   share ([`crate::calc::field_cell`]).
//! - Scripts: each enabled step of the file's scripts and buttons, through
//!   the script runtime against [`Probe`], a host with the capabilities the
//!   desktop host leaves to the runtime's default (error 3), and those it
//!   has for some steps only, which refuse the steps the desktop host
//!   refuses by its own decision. Install Menu Set also checks the open
//!   file's saved default when the step selects it.
//! - Output: each layout through the report builder Preview and Save
//!   Records as PDF share, for one record of empty values.
//! - Browse: each layout's objects by kind, and those Browse does not draw
//!   or open as FileMaker does, by what `paint_object` does with them; a
//!   drop-down calendar opens where its field is a date the user may
//!   change (#562, #571).
//! - Build (criterion 7, the desktop route): on another copy, scripts,
//!   layouts, buttons, object frames and field options made through the
//!   operations the Script Workspace, Layout mode and Manage Database call,
//!   each closed and reopened ([`build`]).
//! - Trust: on another copy, records written in every base table as
//!   Browse writes them, through its layout or a portal, then the file
//!   closed and reopened ([`trust`]); with `OM_SCORECARD_TRUST` set to a
//!   folder, the written copies are left there for FileMaker's consistency
//!   check.
//! - Calculations: each function the file's fields, custom functions,
//!   script and button steps and layout objects call, evaluated alone with
//!   empty arguments by the calculation host Browse uses (`FileHost`); one
//!   that answers "not supported" has no implementation.
//!
//! What it leaves out: nothing is compared with FileMaker ("FileMaker lets
//! the user change it" is read from the object's Browse entry option, the
//! field's class and auto-entry, and whether the account's set gives the
//! field, the layout's records and the record access, or lets the user only
//! view them, as Browse reads it for `<No Access>` (#695's and #707's
//! readings) and for its guarded editor's refusals). Browse's gate is checked
//! on the first record page; a portal row's own record is not read. A step
//! that reaches a capability the desktop host has may still refuse
//! particular options, modes or targets with error 3; those refusals are
//! not measured. Reports
//! are measured without values: text overflow, sub-summary groups and
//! value-dependent refusals are not.
//! Functions are checked on the desktop's Browse host, not on FileMaker
//! Pro's own platform support (a mobile-only function counts as missing).
//!
//! ```text
//! OM_SCORECARD_FILES=a.fmp12:b.fmp12 OM_SCORECARD_OUT=<folder> \
//!   [OM_SCORECARD_TRUST=<folder>] \
//!   cargo test -p om-gui --lib scorecard::alpha_scorecard -- --ignored --exact --nocapture
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use om_data::calc::ValueType;
use om_data::host::{CalcSchema, FieldClass};
use om_data::rules::RecordPlan;
use om_data::runtime::{
    Accounts, Bar, Dialogs, FieldRef, Fields, Files, FoundSets, HostError, HostResult, Navigation,
    Network, Platform, Records, ScriptHost, StepCall, Visibility, Windows,
};
use om_data::{DataProvider, LocalFile, LocalOpen, RecordCapabilities, RenderLayout, ScriptStep};
use om_layout::{FieldEntry, Layout, LayoutObject, ObjectKind};
use serde::Serialize;

use crate::report::{self, ReportError};

mod build;
mod entry;
mod hosted;
mod md_steps;
pub(crate) mod server;
mod trust;

#[derive(Serialize, Default)]
struct FileCard {
    file: String,
    open: Open,
    tables: Vec<TableCard>,
    layouts: Vec<LayoutCard>,
    /// Scripts that are scripts (not folders or separators).
    scripts: usize,
    steps: Vec<StepCard>,
    functions: Vec<FunctionCard>,
    trust: trust::TrustCard,
    build: build::BuildCard,
}

#[derive(Serialize)]
struct FunctionCard {
    name: String,
    implemented: bool,
    /// The error the function gave alone with empty arguments, when it has
    /// no implementation (1225 "not supported").
    error: Option<i32>,
    /// Where it is called: `field T::F`, `custom function F`, `script S`,
    /// `layout L`.
    used_in: BTreeSet<String>,
}

#[derive(Serialize, Default)]
struct Open {
    opened: bool,
    account: Option<String>,
    read_only: Option<String>,
    error: Option<String>,
}

#[derive(Serialize)]
struct TableCard {
    name: String,
    writable: bool,
    /// Every field the record planner refuses, with its reason, in the
    /// order it refuses them; a refusal naming no field ends the list.
    refusals: Vec<Refusal>,
}

#[derive(Serialize)]
struct Refusal {
    field: Option<String>,
    reason: String,
}

#[derive(Serialize)]
struct LayoutCard {
    id: u32,
    name: String,
    error: Option<String>,
    /// `LayoutDef.orientation` (0 portrait, 2 landscape).
    orientation: Option<u32>,
    /// Objects by kind (field objects by control style).
    objects: BTreeMap<String, usize>,
    /// Objects Browse does not draw or open as FileMaker does, by why.
    browse: BTreeMap<&'static str, usize>,
    fields: Vec<FieldCard>,
    report: ReportCard,
}

#[derive(Serialize)]
struct FieldCard {
    object: u64,
    field: String,
    control: &'static str,
    /// FileMaker Pro lets the user type into or choose in it in Browse, on
    /// the first record.
    filemaker_edits: bool,
    /// As `filemaker_edits`, on a new record: what Entry plans. The first
    /// record's own access is left out.
    #[serde(skip)]
    new_record_edits: bool,
    /// OpenMaker's Browse does.
    editable: bool,
    /// Why not, when either refuses.
    class: Option<&'static str>,
    detail: Option<String>,
    /// For a drop-down calendar: why Browse does not open its calendar.
    #[serde(skip_serializing_if = "Option::is_none")]
    calendar_refusal: Option<String>,
    /// For a field in a portal: the portal's creation row.
    creation_row: Option<CreationRow>,
}

#[derive(Serialize)]
struct CreationRow {
    /// The portal's table occurrence.
    portal: String,
    /// The relationship from the layout's occurrence allows creation, so
    /// the portal shows a creation row.
    allowed: bool,
    /// The field takes typing in it.
    editable: bool,
    /// Why not, when the row is shown.
    why: Option<&'static str>,
}

#[derive(Serialize)]
struct ReportCard {
    accepted: bool,
    /// The layout's paper was refused: the other refusals were measured on
    /// the default paper.
    default_paper: bool,
    /// The layout prints in columns: what follows the refusal was measured
    /// as if it printed in one.
    one_column: bool,
    refusals: Vec<String>,
}

#[derive(Serialize)]
struct StepCard {
    id: u16,
    name: String,
    /// `implemented`, `error3` (OpenMaker), `filemaker` (FileMaker Pro has
    /// no handler either) or `unknown`.
    status: &'static str,
    why: Option<String>,
    /// Scripts with the step, by name.
    scripts: BTreeSet<String>,
    /// Buttons whose single step it is.
    buttons: usize,
    /// Enabled steps of this id in scripts.
    uses: usize,
}

#[test]
#[ignore = "requires .fmp12 files: OM_SCORECARD_FILES (a path list) and OM_SCORECARD_OUT (a folder)"]
fn alpha_scorecard() {
    let files: Vec<PathBuf> = std::env::split_paths(
        &std::env::var_os("OM_SCORECARD_FILES").expect("set OM_SCORECARD_FILES"),
    )
    .collect();
    let out = PathBuf::from(std::env::var_os("OM_SCORECARD_OUT").expect("set OM_SCORECARD_OUT"));
    // Where the Trust measure leaves the files it wrote, named for their
    // folders (`Assets.fmp12`), for FileMaker's consistency check.
    let keep = std::env::var_os("OM_SCORECARD_TRUST").map(PathBuf::from);
    let desktop = Desktop::read();
    let temp = tempfile::tempdir().expect("temporary folder");
    let cards: Vec<FileCard> = files
        .iter()
        .enumerate()
        .map(|(i, path)| {
            let dir = temp.path().join(i.to_string());
            let mut card = file_card(path, &dir, &desktop);
            let name = format!("{}.fmp12", label(path).split('/').next().unwrap_or("file"));
            card.trust = trust::card(path, &dir.join("trust"), keep.as_deref(), &name);
            card.build = build::card(path, &dir.join("build"));
            card
        })
        .collect();
    let created = build::create_new(&temp.path().join("create-new"), keep.as_deref());
    std::fs::create_dir_all(&out).expect("output folder");
    let json = serde_json::to_string_pretty(&(&cards, &created)).expect("JSON");
    std::fs::write(out.join("scorecard.json"), json).expect("write scorecard.json");
    let summary = with_create_new(summary(&cards), &created);
    std::fs::write(out.join("scorecard.md"), &summary).expect("write scorecard.md");
    println!("{summary}");
}

/// `summary` with File > Create New's row under the Build total, and its
/// detail.
fn with_create_new(summary: String, created: &build::CreateNewCard) -> String {
    let row = format!(
        "| 7 Build | File > Create New: a blank file made by the command, a field placed and two records added, read back after reopening | {} |",
        if created.done { "yes" } else { "no" }
    );
    let mut lines: Vec<String> = Vec::new();
    for line in summary.lines() {
        lines.push(line.to_owned());
        if line.starts_with("| 7 Build |") {
            lines.push(row.clone());
        }
    }
    format!(
        "{}\n\n## Build: File > Create New\n\n{}\n",
        lines.join("\n"),
        created.detail
    )
}

/// A file's last two path components: the starter solutions are all
/// `en.fmp12`, in folders named for them.
fn label(path: &Path) -> String {
    let mut parts: Vec<_> = path
        .components()
        .rev()
        .take(2)
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.reverse();
    parts.join("/")
}

fn file_card(path: &Path, dir: &Path, desktop: &Desktop) -> FileCard {
    let mut card = FileCard {
        file: label(path),
        ..FileCard::default()
    };
    // The client may write to the file it opens: it opens a copy.
    let copy = dir.join(path.file_name().unwrap_or_default());
    if let Err(error) = std::fs::create_dir_all(dir).and_then(|()| std::fs::copy(path, &copy)) {
        card.open.error = Some(format!("The file could not be copied: {error}"));
        return card;
    }
    let mut provider: Box<dyn DataProvider> = match om_provider::NativeProvider::from_env() {
        Ok(provider) => Box::new(provider),
        Err(error) => {
            card.open.error = Some(error.message);
            return card;
        }
    };
    match open(&mut *provider, &copy) {
        Ok((account, read_only)) => {
            card.open = Open {
                opened: true,
                account: Some(account),
                read_only,
                error: None,
            }
        }
        Err(error) => {
            card.open.error = Some(error);
            return card;
        }
    }
    measure_opened(&mut card, &mut *provider, Some(path), desktop, true);
    provider.close();
    card
}

/// Every measure but Trust and Build of the file opened by `provider`,
/// locally or over the wire, with only reading calls. Its table
/// definitions are read from `path`, the file or a copy of it on disk;
/// without one, Edit has no tables and no auto-entry prohibitions.
fn measure_opened(
    card: &mut FileCard,
    provider: &mut dyn DataProvider,
    path: Option<&Path>,
    desktop: &Desktop,
    opened_locally: bool,
) {
    let schema = match provider.calc_schema() {
        Ok(Some(schema)) => schema,
        Ok(None) => Arc::new(CalcSchema::new("", om_data::calc::Locale::en_us())),
        Err(error) => {
            card.open.error = Some(format!("No calculation schema: {}", error.message));
            return;
        }
    };
    let (tables, prohibited) = match path {
        Some(path) => tables(path, &schema, opened_locally).unwrap_or_else(|error| {
            card.open.error = Some(error);
            Default::default()
        }),
        None => Default::default(),
    };
    let read_only: BTreeSet<&str> = tables
        .iter()
        .filter(|t| !t.writable)
        .map(|t| t.name.as_str())
        .collect();
    let mut buttons: Vec<(ScriptStep, String)> = Vec::new();
    let mut uses = Uses::default();
    // Separators and folders of the layout menu are no layouts to use.
    let structural: BTreeSet<u32> = provider
        .layout_menu()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.flags & (0x01 | 0x02 | 0x10) != 0)
        .map(|entry| entry.id)
        .collect();
    match provider.layouts() {
        Ok(layouts) => {
            for info in layouts.into_iter().filter(|l| !structural.contains(&l.id)) {
                let layout = layout_card(
                    provider,
                    info,
                    &schema,
                    &read_only,
                    &prohibited,
                    &mut buttons,
                    &mut uses,
                );
                card.layouts.push(layout);
            }
        }
        Err(error) => card.open.error = Some(format!("No layouts: {}", error.message)),
    }
    card.tables = tables;
    match provider.scripts() {
        Ok(catalog) => {
            let scripts: Vec<_> = catalog
                .scripts
                .iter()
                .filter(|s| s.kind == om_data::ScriptKind::Script)
                .collect();
            card.scripts = scripts.len();
            card.steps = steps(&scripts, &buttons, desktop, provider);
            for script in &scripts {
                for step in script.steps.iter().filter(|s| s.is_enabled()) {
                    uses.step(step, &format!("script {}", script.name));
                }
            }
        }
        Err(error) => card.open.error = Some(format!("No scripts: {}", error.message)),
    }
    for (step, layout) in &buttons {
        uses.step(step, &format!("layout {layout}"));
    }
    for table in schema.tables() {
        for def in table.fields.values() {
            let place = format!("field {}::{}", table.name, def.name);
            for formula in [&def.formula, &def.auto_enter, &def.validation]
                .into_iter()
                .flatten()
            {
                uses.walk(&formula.polish, &place);
            }
        }
    }
    for function in schema.custom_functions() {
        uses.walk(
            &function.body,
            &format!("custom function {}", function.name),
        );
    }
    card.functions = uses.cards(&schema);
}

/// Open `path` as File > Open does: the client asks for an account and
/// suggests the one the file names; the scorecard answers with it and an
/// empty password, the starter solutions' default account.
fn open(provider: &mut dyn DataProvider, path: &Path) -> Result<(String, Option<String>), String> {
    let mut file = LocalFile {
        path: path.to_owned(),
        credentials: None,
    };
    let account = match provider.open_local(&file).map_err(|e| e.message)? {
        LocalOpen::Opened { read_only } => return Ok((String::new(), read_only)),
        LocalOpen::NeedsLogin { account } => account,
    };
    file.credentials = Some((account.clone(), Default::default()));
    match provider
        .open_local(&file)
        .map_err(|e| format!("{} (account “{account}”, empty password)", e.message))?
    {
        LocalOpen::Opened { read_only } => Ok((account, read_only)),
        LocalOpen::NeedsLogin { .. } => Err(format!("Account “{account}” was refused")),
    }
}

/// Fields whose auto-entry prohibits modification, by (table, field).
type Prohibited = BTreeSet<(u64, u64)>;

/// Each base table of the file through the record planner the provider
/// plans creation and edits with (`table_plan`): its definitions read
/// from the file, in the open file's calculation schema. A hosted
/// measurement can also have a local copy of the definitions. The
/// connection determines which auto-entry rules the desktop can run.
fn tables(
    path: &Path,
    schema: &CalcSchema,
    opened_locally: bool,
) -> Result<(Vec<TableCard>, Prohibited), String> {
    let file = om_hbam::HbamFile::open(path).map_err(|e| e.to_string())?;
    let tree = file.key_tree().map_err(|e| e.to_string())?;
    let catalog = om_hbam::Catalog::from_tree(&tree).map_err(|e| e.to_string())?;
    let mut cards = Vec::new();
    let mut prohibited = Prohibited::new();
    for table in &catalog.tables {
        let mut table = table.clone();
        table.fields = om_hbam::catalog::fields(&tree, table.id).map_err(|e| e.to_string())?;
        prohibited.extend(
            table
                .fields
                .iter()
                .filter(|f| {
                    f.decoded_options()
                        .is_some_and(|o| o.auto_entry_editing_prohibited())
                })
                .map(|f| (table.id, f.id)),
        );
        let name = table.name.clone();
        let refusals = plan_refusals(table, &tree, schema, opened_locally);
        cards.push(TableCard {
            name,
            writable: refusals.is_empty(),
            refusals,
        });
    }
    Ok((cards, prohibited))
}

/// The planner stops at the first field it refuses and names it ("Field
/// Name: reason"); that field is left out and the table planned again, so
/// every refused field is listed. A field that depends on one left out is
/// then refused as referencing an unavailable field.
fn plan_refusals(
    mut table: om_hbam::Table,
    tree: &om_hbam::KeyTree<'_>,
    schema: &CalcSchema,
    opened_locally: bool,
) -> Vec<Refusal> {
    let mut refusals = Vec::new();
    for _ in 0..=table.fields.len() {
        let Err(error) = RecordPlan::from_desktop_file_schema(&table, tree, schema, opened_locally)
        else {
            break;
        };
        let named = |name: &str| {
            error
                .message
                .strip_prefix("Field ")
                .and_then(|rest| rest.strip_prefix(name))
                .filter(|rest| rest.starts_with(':') || rest.starts_with(' '))
                .map(|rest| rest.trim_start_matches(':').trim().to_owned())
        };
        let field = table
            .fields
            .iter()
            .filter_map(|f| Some((f.id, f.name.clone(), named(&f.name)?)))
            .max_by_key(|(_, name, _)| name.len());
        match field {
            Some((id, name, reason)) => {
                refusals.push(Refusal {
                    field: Some(name),
                    reason,
                });
                table.fields.retain(|f| f.id != id);
            }
            None => {
                refusals.push(Refusal {
                    field: None,
                    reason: error.message,
                });
                break;
            }
        }
    }
    refusals
}

fn layout_card(
    provider: &mut dyn DataProvider,
    info: om_data::LayoutInfo,
    schema: &CalcSchema,
    read_only: &BTreeSet<&str>,
    prohibited: &Prohibited,
    buttons: &mut Vec<(ScriptStep, String)>,
    uses: &mut Uses,
) -> LayoutCard {
    let mut card = LayoutCard {
        id: info.id,
        name: info.name,
        error: None,
        orientation: None,
        objects: BTreeMap::new(),
        browse: BTreeMap::new(),
        fields: Vec::new(),
        report: ReportCard {
            accepted: false,
            default_paper: false,
            one_column: false,
            refusals: Vec::new(),
        },
    };
    let render = match provider.render_layout(info.id) {
        Ok(Some(render)) => render,
        Ok(None) => {
            card.error = Some("The provider has no layout to render".into());
            return card;
        }
        Err(error) => {
            card.error = Some(error.message);
            return card;
        }
    };
    let capabilities = provider
        .record_capabilities(info.id)
        .unwrap_or_else(|error| {
            card.error = Some(format!("Record capabilities: {}", error.message));
            RecordCapabilities::default()
        });
    // The first record page and what of it the account's set gives no
    // access, as Browse's worker reads them (`Request::Records`).
    let page = match provider.records(info.id, 0, 1) {
        Ok(page) => FirstPage {
            no_access: provider.no_access(info.id, &page),
            record: page.records.first().map(|record| record.id),
            fields: page.fields,
        },
        Err(error) => {
            card.error = Some(format!("Records: {}", error.message));
            FirstPage::default()
        }
    };
    let layout = &render.layout;
    card.orientation = layout.def.as_ref().map(|d| d.orientation);
    for object in &layout.objects.objects {
        *card.objects.entry(kind_name(object)).or_default() += 1;
        let step = match (&object.button, &object.group) {
            (Some(button), _) => button.script_step.as_ref(),
            (None, Some(group)) => group.script_step.as_ref(),
            (None, None) => None,
        };
        // A button without an action stores step 0: nothing runs.
        if let Some(step) = step
            .and_then(ScriptStep::from_layout)
            .filter(|s| s.id() != 0)
        {
            buttons.push((step, card.name.clone()));
        }
        if let Some(gap) = browse_gap(object) {
            *card.browse.entry(gap).or_default() += 1;
        }
        let place = format!("layout {}", card.name);
        let calcs = &object.calcs;
        for formula in [
            &calcs.label,
            &calcs.tooltip,
            &calcs.placeholder,
            &calcs.hide,
            &calcs.script_parameter,
            &calcs.active_segment,
            &calcs.web_address,
            &calcs.portal_filter,
        ]
        .into_iter()
        .flatten()
        .chain(calcs.conditions.iter().filter_map(|c| c.formula.as_ref()))
        {
            uses.walk(&formula.polish, &place);
        }
        if object.kind() == ObjectKind::Field {
            if let Some(field) = field_card(
                &render,
                object,
                &page,
                &capabilities,
                schema,
                read_only,
                prohibited,
            ) {
                let gap = calendar_gap(object, &field, schema);
                if let Some(gap) = gap.filter(|_| browse_gap(object).is_none()) {
                    *card.browse.entry(gap).or_default() += 1;
                }
                card.fields.push(field);
            }
        }
    }
    card.report = report_card(layout, schema);
    card
}

/// An object's kind; a field object's by its control style
/// (layout-model.md 5.4).
fn kind_name(object: &LayoutObject) -> String {
    match (object.kind(), &object.field_obj) {
        (ObjectKind::Field, Some(field)) => format!("Field: {}", control(field.display_type)),
        (kind, _) => format!("{kind:?}"),
    }
}

fn control(display_type: u32) -> &'static str {
    match display_type {
        1 => "drop-down list",
        2 => "pop-up menu",
        3 => "checkbox set",
        4 => "radio button set",
        6 => "drop-down calendar",
        7 => "concealed edit box",
        _ => "edit box",
    }
}

/// What Browse reads of a layout's first record page (`session::Page`):
/// its fields, its first record, and what of the page the account's set
/// gives no access (`DataProvider::no_access`).
#[derive(Default)]
struct FirstPage {
    fields: Vec<om_data::Field>,
    record: Option<i64>,
    no_access: om_data::NoAccess,
}

impl FirstPage {
    /// Whether layout field `name` of `record` shows `<No Access>` with no
    /// editor that changes it, as Browse decides for a field of the
    /// layout's own record outside portals: the layout gives its records
    /// no access (`Session::layout_masked`, #707), or the record or the
    /// field is one the set gives none (`Session::no_access`). `record` is
    /// the first record, or `None` to leave a record's own access out.
    fn hides(&self, name: &str, record: Option<i64>) -> bool {
        self.no_access.layout
            || self.no_access.fields.contains(name)
            || record.is_some_and(|record| self.no_access.hides(record, name))
    }

    /// Why Browse's guarded editor refuses typing in layout field `name`
    /// of `record`, which it shows (`browse_refusal`): the record's
    /// `Get ( RecordAccess )` and the set's view-only fields, through
    /// `RecordCapabilities::typing_refusal`. `record` as for
    /// [`Self::hides`].
    fn refusal(
        &self,
        name: &str,
        record: Option<i64>,
        capabilities: &RecordCapabilities,
    ) -> Option<om_data::EditRefusal> {
        let field = self.fields.iter().find(|field| field.name == name)?;
        let access = record.and_then(|record| self.no_access.record_access(record));
        capabilities.typing_refusal(field, access)
    }
}

/// Whether FileMaker and OpenMaker let the user change the field object
/// in Browse, and why not.
fn field_card(
    render: &RenderLayout,
    object: &LayoutObject,
    page: &FirstPage,
    capabilities: &RecordCapabilities,
    schema: &CalcSchema,
    read_only: &BTreeSet<&str>,
    prohibited: &Prohibited,
) -> Option<FieldCard> {
    let field_obj = object.field_obj.as_ref()?;
    let spec = object.field_spec()?;
    let layout = &render.layout;
    let alias = layout.def.as_ref().map_or(0, |d| d.table_alias_key);
    let occurrence = om_layout::occurrence_id(spec.table_key);
    let def = occurrence
        .zip(spec.field_id())
        .and_then(|(o, f)| schema.field(o, f));
    let table = occurrence.and_then(|o| schema.table_of(o));
    let name = match (occurrence.and_then(|o| schema.occurrence(o)), def) {
        (Some(o), Some(def)) => format!("{}::{}", o.name, def.name),
        _ => format!("(unresolved field of object {})", object.id),
    };
    let in_portal = crate::document::portals::enclosing(layout, object.id)
        .and_then(|id| layout.objects.get(id))
        .and_then(|p| p.portal.as_ref());
    let portal = in_portal.is_some();
    let portal_occurrence = in_portal.and_then(|p| om_layout::occurrence_id(p.table_alias_key));
    let layout_occurrence = om_layout::occurrence_id(alias);
    // The gates `paint_object` and `option_set_refusal` apply.
    let may_change = crate::document::browse_edits(render, &page.fields, capabilities, object.id);
    let option_set = matches!(field_obj.display_type, 2..=4);
    // `drop_down::offers_list`: a drop-down list.
    let list_control = field_obj.display_type == 1;
    // A drop-down calendar opens only on a Date field ([`calendar_gap`]).
    let date_calendar =
        field_obj.display_type == 6 && def.is_some_and(|d| d.value_type == ValueType::Date);
    let container = def.is_some_and(|d| d.value_type == ValueType::Container);
    let related_spec = spec.table_key != alias;
    // The cell Browse's related editors take: a repetition the field
    // defines (`Evaluator::related_record`, `new_related_field`).
    let cell = crate::calc::field_cell(schema, spec);
    // Browse's `<No Access>` (`denied` in `paint_object`), which takes no
    // input anywhere: the account's set gives the layout's records no
    // access (`Evaluator::layout_masked`, #707), in a portal row and the
    // creation row too (`paint_new_row`); it gives the field no access
    // (`related_no_access`, `creation_field_denied`, #695); or, for a
    // field of the layout's own record outside portals, the first record
    // page marks it ([`FirstPage::hides`]). Browse enters a field of a
    // record the set may not view, but its guarded editor refuses what is
    // typed (`browse_refusal`). A portal row of a record the set may not
    // view needs a live row, which there is not here.
    let binding = render.field_bindings.get(&object.id).filter(|_| !portal);
    let set_denied = crate::calc::layout_masked(schema, layout.id)
        || (!portal || portal_occurrence.is_some())
            && crate::calc::field_denied(schema, spec, portal_occurrence);
    let no_access_on = |record| set_denied || binding.is_some_and(|name| page.hides(name, record));
    let no_access = no_access_on(page.record);
    // A field of the layout's own record outside portals that the set lets
    // the user see but not change: Browse enters it, and its guarded
    // editor refuses what is typed (`browse_refusal`,
    // [`FirstPage::refusal`]). That is a field other than a global of a
    // record the set may view but not edit (`Get ( RecordAccess )` 1, as
    // under an edit formula not true on it); every field the provider
    // offers when it refuses the record's edits (records through the
    // layout view only, a set that edits no record); and a field the set
    // gives view-only access.
    let refusal_on = |record| {
        binding
            .filter(|_| !no_access_on(record))
            .and_then(|name| page.refusal(name, record, capabilities))
    };
    let refusal = refusal_on(page.record);
    // `paint_object`'s `related` target (#538, #571) through
    // `related_record`: a field of a related occurrence, in a portal row
    // only of the portal's own occurrence, no container, any repetition
    // `cell` takes. It needs a related record: the scorecard assumes there
    // is one.
    let related_target = cell.map(|c| (c.occurrence, c.field)).filter(|&(o, _)| {
        !container && Some(o) != layout_occurrence && (!portal || portal_occurrence == Some(o))
    });
    // Browse keeps the target only where the related table's rules let the
    // user change its field.
    let related_kept = related_target.is_some_and(|(o, f)| capabilities.can_edit_related(o, f));
    let enters = field_obj.field_entry(false) == FieldEntry::Edit;
    let related_edits = enters && related_kept;
    // Whether the user may choose here: `related_refusal` where Browse
    // keeps a related target, `option_set_refusal` otherwise (through
    // `paint_option_set`). An option set takes input only so; a drop-down
    // calendar's field takes typing either way, but its calendar opens
    // only so (#562, #571). The list's items are not read (there are no
    // records here): a list that is empty or cannot be read, which both
    // refusals also refuse, is not caught, in saved rows or the creation
    // row, except by `list_pick` below.
    let choice = || {
        if related_kept {
            om_data::choice::related_availability(object, true)
        } else {
            om_data::choice::availability(object, alias, portal, may_change)
        }
        .map_err(|e| e.message())
    };
    // Whether drop-down list `object` offers an item to pick, as Browse
    // reads its list (`Calculations::option_values`, `items_refusal`): one
    // this file defines and the set shows (`choice::value_list`), that
    // OpenMaker reads, with an item other than a divider (Browse draws a
    // divider as a line, and `choice::choose` refuses it). Custom values
    // are read here as Browse reads them. A field's values need records,
    // which there are not here: a pick from such a list is unverified, and
    // not counted.
    let list_pick = || -> Result<(), String> {
        let list = om_data::choice::value_list(schema, object).map_err(|e| e.message())?;
        if matches!(list.source, om_data::meta::ValueSource::Field { .. }) {
            return Err(
                "Its items are a field's values, which the scorecard does not read.".into(),
            );
        }
        let source = om_data::host::MemorySource::default();
        let today = om_data::host::session::today(0);
        let file = om_data::host::FileCalc::new(schema, &source, today);
        let context = om_data::calc::eval::Context::new();
        let items = om_data::choice::choices(&file, list, &context).map(Arc::new);
        if let Some(why) = crate::document::items_refusal(&items) {
            return Err(why);
        }
        match items {
            Ok(c) if c.items.iter().all(|item| c.is_divider(item)) => {
                Err("The value list offers only dividers.".into())
            }
            _ => Ok(()),
        }
    };
    // A container of the portal's occurrence in a portal row, saved or the
    // creation row (#584, `select_related_container`): a click selects it
    // and the Insert menu fills it. Browse selects its first repetition
    // only.
    let row_container = container
        && portal
        && occurrence.is_some()
        && occurrence == portal_occurrence
        && spec.repetition <= 1
        && occurrence
            .zip(spec.field_id())
            .is_some_and(|(o, f)| capabilities.can_edit_related(o, f));
    let gate = if no_access {
        Err(String::new())
    } else if option_set {
        choice()
    } else if row_container && enters {
        Ok(())
    } else if !portal && !related_spec && field_obj.field_entry(false) != FieldEntry::Edit {
        Err("field entry off in Browse".to_owned())
    } else if container && !portal && !related_spec {
        // A container takes no typing: Browse selects a bound one outside
        // a portal (`select_container`) and the Insert menu fills it when
        // the record may be updated (`container_insert` in app.rs).
        if render.field_bindings.contains_key(&object.id) && capabilities.update {
            Ok(())
        } else {
            Err(String::new())
        }
    } else if let Some(refusal) = refusal {
        // An option set keeps its own gate above, and a drop-down list and
        // a Date field's drop-down calendar take a pick past the refusal
        // of typing: Browse's picker asks `option_set_refusal`, which does
        // not read the record's access, and `apply_option_wait` writes the
        // pick. On a record the set may only view the save is then refused
        // with 200 ([#2428](https://github.com/OpenMaker-Dev/openmaker/issues/2428)).
        // A list must offer an item; a calendar offers days.
        let pick = if list_control {
            choice().and_then(|()| list_pick())
        } else if date_calendar {
            choice()
        } else {
            Err(String::new())
        };
        match pick {
            Ok(()) => Ok(()),
            Err(why) if why.is_empty() => Err(refusal.message().to_owned()),
            Err(why) => Err(format!(
                "{} A pick is not counted. {why}",
                refusal.message()
            )),
        }
    } else if (!portal && may_change) || related_edits {
        Ok(())
    } else {
        Err(String::new())
    };
    // The portal's creation row (#543, `paint_new_row`): shown when the
    // relationship from the layout's occurrence allows creation
    // (`Evaluator::portal_allows_creation`); a field of the portal's
    // occurrence (`Evaluator::new_related_field`) Browse may edit takes
    // input there as in a saved row: typing, its value-list control where
    // `related_refusal` lets the user choose (#591), or a file (#584), in
    // any repetition `cell` takes but a container's first only.
    let creation_row = in_portal.map(|_| {
        let allowed = layout_occurrence
            .zip(portal_occurrence)
            .is_some_and(|(own, other)| {
                other != own
                    && schema.table_of(other).is_some()
                    && schema.relationships().iter().any(|r| {
                        (r.left == own && r.right == other && r.options & 0x10 != 0)
                            || (r.right == own && r.left == other && r.options & 0x20 != 0)
                    })
            });
        let new_field = cell.filter(|c| Some(c.occurrence) == portal_occurrence);
        let editable = allowed
            && enters
            && !no_access
            && new_field.is_some_and(|c| capabilities.can_edit_related(c.occurrence, c.field))
            && (!container || spec.repetition <= 1)
            && (!option_set || choice().is_ok());
        let why = (allowed && !editable).then(|| {
            if occurrence != portal_occurrence {
                "field of another occurrence than the portal's"
            } else if !enters {
                "field entry off in Browse"
            } else if no_access {
                "no access"
            } else if spec.repetition > 1 && (new_field.is_none() || container || option_set) {
                // `related_availability` refuses a later repetition's
                // value-list control.
                "repetition"
            } else if table.is_some_and(|t| read_only.contains(t.name.as_str())) {
                "table read-only"
            } else if option_set {
                "value-list control refused"
            } else {
                "other"
            }
        });
        CreationRow {
            portal: portal_occurrence
                .and_then(|o| schema.occurrence(o))
                .map_or_else(String::new, |o| o.name.clone()),
            allowed,
            editable,
            why,
        }
    });
    let editable = gate.is_ok();
    // What FileMaker itself does not let the user change, given whether
    // the field shows `<No Access>` and whether typing in it is refused.
    let filemaker_on = |no_access: bool, refused: bool| {
        if !enters {
            Some("field entry off in Browse")
        } else if no_access {
            // FileMaker Pro 26.0.3 shows a related field without access as
            // `<No Access>` and gives it no insertion point, outside portals, in
            // saved rows and in the creation row (#695's reading [O],
            // session-identity.md). For a field of the layout's own occurrence
            // that is inferred. It draws every record-bound field of a layout
            // whose records the set gives no access as `<No Access>` (#707's
            // reading [O]; entry there, and its portals, unmeasured), and
            // refuses typing in a record the set may not view
            // (`RecordCapabilities::typing_refusal`, #137's reading).
            Some("no access")
        } else if refused {
            // FileMaker Pro 26.0.3 lets the user enter a field the set gives
            // view-only access and refuses what is typed (#7's reading [O],
            // session-identity.md 2.5). A record the set may view but not edit,
            // and records through a layout that makes them view only, are the
            // set's own refusal of the change; that FileMaker Pro refuses it in
            // Browse is inferred, unmeasured.
            Some("view only")
        } else {
            match def.map(|d| d.class) {
                Some(FieldClass::Calculation) => Some("calculation"),
                Some(FieldClass::Summary) => Some("summary"),
                _ if table
                    .zip(def)
                    .is_some_and(|(t, d)| prohibited.contains(&(t.id, d.id))) =>
                {
                    Some("auto-entry prohibits modification")
                }
                _ => None,
            }
        }
    };
    let filemaker = filemaker_on(no_access, refusal.is_some());
    // On a new record, as Entry adds one: the first record's own access
    // (`<No Access>`, `Get ( RecordAccess )`) is left out, and the set's
    // access to the field and to the layout's records kept. Entry checks
    // the new record's own after New Record.
    let new_record_edits = filemaker_on(no_access_on(None), refusal_on(None).is_some()).is_none();
    let blocker = || -> &'static str {
        let Some(def) = def else {
            return "other";
        };
        let related = portal || related_spec;
        if portal && portal_occurrence != occurrence {
            "portal field of another occurrence than the portal's"
        } else if table.is_some_and(|t| read_only.contains(t.name.as_str())) {
            "table read-only"
        } else if related && (option_set || list_control) {
            "value-list control in a portal or of a related field"
        } else if container && related {
            "container of a related field outside a portal row of its occurrence"
        } else if container {
            "container"
        } else if def.global {
            "global"
        } else if related_target.is_some() {
            // Browse's related editor takes the cell, in any repetition
            // `cell` takes and of any type: what refuses it is the related
            // table's rules.
            if portal {
                "portal field"
            } else {
                "related field"
            }
        } else if def.repetitions > 1
            || spec.repetition > 1
            || field_obj.shows_multiple_repetitions()
        {
            "repetition"
        } else if matches!(
            def.value_type,
            ValueType::Date | ValueType::Time | ValueType::Timestamp
        ) {
            "field type (date, time, timestamp)"
        } else if option_set {
            "control style"
        } else if portal {
            "portal field"
        } else if related_spec {
            "related field"
        } else {
            "other"
        }
    };
    let class = match (filemaker, editable) {
        (Some(class), _) => Some(class),
        (None, true) => None,
        (None, false) => Some(blocker()),
    };
    Some(FieldCard {
        object: object.id,
        field: name,
        control: control(field_obj.display_type),
        filemaker_edits: filemaker.is_none(),
        new_record_edits,
        editable,
        class,
        detail: gate.err().filter(|e| !e.is_empty()),
        calendar_refusal: (field_obj.display_type == 6)
            .then(choice)
            .and_then(Result::err),
        creation_row,
    })
}

/// A related Text field's later repetition takes typing through Browse's
/// related editor outside portals, in a portal row of its occurrence and
/// in that portal's creation row, as `Notes::Extra[2]` does in
/// `browse_repetitions_keep_their_cell_and_share_one_record_commit`
/// (client_portals.rs). A repetition the field does not define, the
/// related table's rules (`can_edit_related`), and a field the account's
/// set gives no access (`<No Access>`, #695), still refuse it.
#[test]
fn later_repetitions_score_as_browse_edits_them() {
    use om_data::host::privilege_set::{
        AccessLevel, Actions, Allow, CustomRules, ItemAccess, MenuCommands, TableRules,
    };
    const TASKS: u64 = 0x8001;
    const NOTES: u64 = 0x8002;
    const EXTRA: u64 = 2;
    const DUE: u64 = 3;
    const SECRET: u64 = 4;
    // The occurrences as a layout stores them.
    const TASKS_ALIAS: u64 = 1065089;
    const NOTES_ALIAS: u64 = 1065090;
    const PORTAL: u64 = 10;
    let tasks = om_layout::occurrence_id(TASKS_ALIAS).expect("an occurrence");
    let notes = om_layout::occurrence_id(NOTES_ALIAS).expect("an occurrence");
    let mut schema = CalcSchema::new("Repetitions", om_data::calc::Locale::en_us());
    schema.add_table(TASKS, "Tasks");
    schema.add_table(NOTES, "Notes");
    schema.add_occurrence(tasks, "Tasks", TASKS);
    schema.add_occurrence(notes, "Notes", NOTES);
    for (id, name, value_type) in [
        (EXTRA, "Extra", ValueType::Text),
        (DUE, "Due", ValueType::Date),
        (SECRET, "Secret", ValueType::Text),
    ] {
        let mut field = om_data::host::FieldDef::data(id, name, value_type);
        field.repetitions = 3;
        schema.add_field(NOTES, field);
    }
    // The account's set gives Secret no access, and every other field and
    // record of every table full access.
    schema.authenticated_account.set_access = Some(om_data::host::security::SetAccess::Custom(
        Box::new(CustomRules {
            default: TableRules {
                actions: Actions {
                    create: Allow::Yes,
                    view: Allow::Yes,
                    edit: Allow::Yes,
                    delete: Allow::Yes,
                },
                fields: AccessLevel::Modifiable,
                field_levels: [(om_hbam::slot::uint_segment(SECRET), AccessLevel::No)].into(),
            },
            tables: Default::default(),
            layouts: ItemAccess::default(),
            scripts: ItemAccess::default(),
            value_lists: ItemAccess::default(),
            prints: true,
            exports: true,
            menus: MenuCommands::All,
        }),
    ));
    // Records of Notes may be created from Tasks: the portal shows a
    // creation row.
    schema.add_relationship(om_data::host::RelationshipDef {
        options: 0x10,
        ..om_data::host::RelationshipDef::new(1, tasks, notes, Vec::new())
    });
    // `Notes::<field>[repetition]` on a Tasks layout, in a Notes portal or
    // not.
    let card = |field: u64, in_portal: bool, repetition: i32, capabilities: &RecordCapabilities| {
        let field = LayoutObject {
            id: 11,
            object_type: 1,
            parent: in_portal.then_some(PORTAL),
            field_obj: Some(om_layout::FieldObject {
                num_of_reps: 1,
                field_spec: Some(om_layout::FieldSpec {
                    table_key: NOTES_ALIAS,
                    field_key: field,
                    repetition,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let portal = LayoutObject {
            id: PORTAL,
            object_type: 9,
            portal: Some(om_layout::PortalObject {
                table_alias_key: NOTES_ALIAS,
                ..Default::default()
            }),
            ..Default::default()
        };
        let render = RenderLayout {
            layout: Layout {
                id: 1,
                def: Some(om_layout::LayoutDef {
                    table_alias_key: TASKS_ALIAS,
                    ..Default::default()
                }),
                objects: om_layout::ObjectStore {
                    objects: vec![portal, field.clone()],
                    ..Default::default()
                },
                ..Default::default()
            },
            field_bindings: BTreeMap::new(),
        };
        let (read_only, prohibited) = (BTreeSet::new(), Prohibited::new());
        let card = field_card(
            &render,
            &field,
            &FirstPage::default(),
            capabilities,
            &schema,
            &read_only,
            &prohibited,
        )
        .expect("a field object");
        let row = card.creation_row.map(|row| (row.editable, row.why));
        (card.editable, card.class, row)
    };
    // The related table's rules let the user change Extra, and Secret,
    // which the set hides.
    let writable = RecordCapabilities {
        related: [(notes, [EXTRA, SECRET].into())].into(),
        ..Default::default()
    };
    assert_eq!(card(EXTRA, false, 2, &writable), (true, None, None));
    assert_eq!(
        card(EXTRA, true, 2, &writable),
        (true, None, Some((true, None)))
    );
    // A repetition Extra does not define.
    assert_eq!(
        card(EXTRA, false, 4, &writable),
        (false, Some("repetition"), None)
    );
    assert_eq!(
        card(EXTRA, true, 4, &writable),
        (false, Some("repetition"), Some((false, Some("repetition"))))
    );
    // Secret shows `<No Access>` outside portals, in a saved row and in
    // the creation row: no editor in any (`related_no_access`,
    // `creation_field_denied`).
    assert_eq!(
        card(SECRET, false, 2, &writable),
        (false, Some("no access"), None)
    );
    assert_eq!(
        card(SECRET, true, 2, &writable),
        (false, Some("no access"), Some((false, Some("no access"))))
    );
    // The rules refuse the Date field Due: Browse offers no editor, and
    // neither the repetition nor the type is why.
    let refused = RecordCapabilities {
        related: [(notes, BTreeSet::new())].into(),
        ..Default::default()
    };
    assert_eq!(
        card(DUE, false, 2, &refused),
        (false, Some("related field"), None)
    );
    assert_eq!(
        card(DUE, true, 2, &refused),
        (false, Some("portal field"), Some((false, Some("other"))))
    );
}

/// Browse draws `<No Access>` with no editor that changes the field on a
/// layout whose records the account's set gives no access (#707) and in a
/// record the set may not view. For a field of the layout's own record
/// outside portals it reads that from the first record page's marks
/// (`Session::layout_masked`, `Session::no_access`), and from the set
/// itself everywhere, a portal row and its creation row included
/// (`Evaluator::layout_masked`). The scorecard refuses the field there, as
/// FileMaker does. Browse enters a field of the layout's own record that
/// the set lets the user see but not change, and its guarded editor
/// refuses what is typed (`browse_refusal`): in a record the set may view
/// but not edit, but not in a global field
/// ([#2405](https://github.com/OpenMaker-Dev/openmaker/issues/2405)),
/// through a layout whose records it makes view only, and in a field it
/// gives view-only access. The scorecard refuses the field there as "view
/// only", but Browse lets the user pick in a drop-down list whose list
/// offers an item, or a Date field's calendar, the set lets them change.
/// Entry, which adds a record, plans the field without the first record's
/// own access.
#[test]
fn fields_the_page_withholds_or_makes_view_only_score_refused() {
    use om_data::host::privilege_set::{
        AccessLevel, Actions, Allow, CustomRules, ItemAccess, MenuCommands, Quad, TableRules,
    };
    use om_data::meta::ValueSource;
    use om_data::{EditRefusal, NoAccess};
    const TASKS: u64 = 0x8001;
    const NOTES: u64 = 0x8002;
    const NAME: u64 = 1;
    const TEXT: u64 = 2;
    // The occurrences as a layout stores them.
    const TASKS_ALIAS: u64 = 1065089;
    const NOTES_ALIAS: u64 = 1065090;
    const PORTAL: u64 = 10;
    const RECORD: i64 = 7;
    let tasks = om_layout::occurrence_id(TASKS_ALIAS).expect("an occurrence");
    let notes = om_layout::occurrence_id(NOTES_ALIAS).expect("an occurrence");
    let mut schema = CalcSchema::new("Masked", om_data::calc::Locale::en_us());
    schema.add_table(TASKS, "Tasks");
    schema.add_table(NOTES, "Notes");
    schema.add_occurrence(tasks, "Tasks", TASKS);
    schema.add_occurrence(notes, "Notes", NOTES);
    let def = om_data::host::FieldDef::data;
    schema.add_field(TASKS, def(NAME, "Name", ValueType::Text));
    schema.add_field(NOTES, def(TEXT, "Text", ValueType::Text));
    // Records of Notes may be created from Tasks: the portal shows a
    // creation row.
    schema.add_relationship(om_data::host::RelationshipDef {
        options: 0x10,
        ..om_data::host::RelationshipDef::new(1, tasks, notes, Vec::new())
    });
    let field = |id: u64, parent: Option<u64>, table_key: u64, field_key: u64| LayoutObject {
        id,
        object_type: 1,
        parent,
        field_obj: Some(om_layout::FieldObject {
            num_of_reps: 1,
            field_spec: Some(om_layout::FieldSpec {
                table_key,
                field_key,
                repetition: 1,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    // A Tasks layout, 1, with Tasks::Name, bound to the page's Name, and
    // Notes::Text in a Notes portal.
    let name = field(11, None, TASKS_ALIAS, NAME);
    let text = field(12, Some(PORTAL), NOTES_ALIAS, TEXT);
    let portal = LayoutObject {
        id: PORTAL,
        object_type: 9,
        portal: Some(om_layout::PortalObject {
            table_alias_key: NOTES_ALIAS,
            ..Default::default()
        }),
        ..Default::default()
    };
    let render = RenderLayout {
        layout: Layout {
            id: 1,
            def: Some(om_layout::LayoutDef {
                table_alias_key: TASKS_ALIAS,
                ..Default::default()
            }),
            objects: om_layout::ObjectStore {
                objects: vec![portal, name.clone(), text.clone()],
                ..Default::default()
            },
            ..Default::default()
        },
        field_bindings: [(name.id, "Name".to_owned())].into(),
    };
    // The tables' rules let the user change both fields.
    let capabilities = RecordCapabilities {
        update: true,
        related: [(notes, [TEXT].into())].into(),
        ..Default::default()
    };
    // A custom set giving every table and field full access, and these
    // layouts and value lists.
    let custom = |layouts: ItemAccess, value_lists: ItemAccess| {
        om_data::host::security::SetAccess::Custom(Box::new(CustomRules {
            default: TableRules {
                actions: Actions {
                    create: Allow::Yes,
                    view: Allow::Yes,
                    edit: Allow::Yes,
                    delete: Allow::Yes,
                },
                fields: AccessLevel::Modifiable,
                field_levels: Default::default(),
            },
            tables: Default::default(),
            layouts,
            scripts: ItemAccess::default(),
            value_lists,
            prints: true,
            exports: true,
            menus: MenuCommands::All,
        }))
    };
    let field_with = |object: &LayoutObject,
                      schema: &CalcSchema,
                      no_access: NoAccess,
                      capabilities: &RecordCapabilities| {
        let page = FirstPage {
            fields: vec![om_data::Field {
                name: "Name".into(),
                kind: om_data::FieldKind::Text,
            }],
            record: Some(RECORD),
            no_access,
        };
        let (read_only, prohibited) = (BTreeSet::new(), Prohibited::new());
        field_card(
            &render,
            object,
            &page,
            capabilities,
            schema,
            &read_only,
            &prohibited,
        )
        .expect("a field object")
    };
    let card_with = |object: &LayoutObject,
                     schema: &CalcSchema,
                     no_access: NoAccess,
                     capabilities: &RecordCapabilities| {
        let card = field_with(object, schema, no_access, capabilities);
        let row = card.creation_row.map(|row| (row.editable, row.why));
        (card.editable, card.class, row)
    };
    let card = |object: &LayoutObject, schema: &CalcSchema, no_access: NoAccess| {
        card_with(object, schema, no_access, &capabilities)
    };
    let open_row = (true, None, Some((true, None)));
    assert_eq!(
        card(&name, &schema, NoAccess::default()),
        (true, None, None)
    );
    assert_eq!(card(&text, &schema, NoAccess::default()), open_row);
    // The page marks its record one the set may not view, or its layout
    // masked: the layout's own field shows `<No Access>`. A portal row is
    // judged by its own record, which the page does not hold.
    let withheld = NoAccess {
        records: [RECORD].into(),
        judged: true,
        ..Default::default()
    };
    let masked = NoAccess {
        layout: true,
        judged: true,
        ..Default::default()
    };
    assert_eq!(card(&text, &schema, withheld.clone()), open_row);
    for no_access in [withheld.clone(), masked.clone()] {
        assert_eq!(
            card(&name, &schema, no_access),
            (false, Some("no access"), None)
        );
    }
    // The page marks its record one the set may view but not edit (an edit
    // formula not true on it): the tables' rules still offer the edit, and
    // Browse refuses what is typed in the layout's own field. A global
    // field takes it, and a portal row is judged by its own record.
    let view_only = NoAccess {
        view_only: [RECORD].into(),
        judged: true,
        ..Default::default()
    };
    let refused = (false, Some("view only"), None);
    assert_eq!(card(&name, &schema, view_only.clone()), refused);
    assert_eq!(card(&text, &schema, view_only.clone()), open_row);
    let global = RecordCapabilities {
        globals: ["Name".to_owned()].into(),
        ..capabilities.clone()
    };
    assert_eq!(
        card_with(&name, &schema, view_only.clone(), &global),
        (true, None, None)
    );
    // Records through the layout view only: the provider refuses every
    // edit and offers Name to be entered and refused. A field the set gives
    // view-only access is entered and refused on any record.
    let through_view_only = RecordCapabilities {
        editable_fields: Some(BTreeSet::new()),
        refused: [("Name".to_owned(), EditRefusal::Privileges)].into(),
        ..Default::default()
    };
    assert_eq!(
        card_with(&name, &schema, view_only.clone(), &through_view_only),
        refused
    );
    let view_only_field = RecordCapabilities {
        editable_fields: Some(BTreeSet::new()),
        refused: [("Name".to_owned(), EditRefusal::ViewOnlyField)].into(),
        ..capabilities.clone()
    };
    assert_eq!(
        card_with(&name, &schema, NoAccess::default(), &view_only_field),
        refused
    );
    // A drop-down list, and a Date field's drop-down calendar, take a pick
    // on the view-only record past the refusal of typing (`apply_option_wait`
    // writes it; the save is refused, #2428), where the list offers an
    // item, as list 1 does, and list 5 after its divider. A list without
    // items (2), a field's values (3, not read here), a divider alone (4),
    // no list (0) and a list the set hides offer none. A calendar of a Text
    // field does not open, and through a view-only layout the list is
    // refused too: both input paths refuse.
    let shown_as = |display_type: u32, value_list_key: u64| {
        let mut object = name.clone();
        if let Some(field) = object.field_obj.as_mut() {
            field.display_type = display_type;
            field.value_list_key = value_list_key;
        }
        object
    };
    let value_list = |id: u64, source: ValueSource| om_data::meta::ValueList {
        id,
        name: format!("List {id}"),
        source,
        options: 0,
        sort_locale: 0,
        separator: " ".into(),
    };
    let mut listed = schema.clone();
    listed.add_value_list(value_list(1, ValueSource::Custom(vec!["Open".into()])));
    listed.add_value_list(value_list(2, ValueSource::Custom(Vec::new())));
    listed.add_value_list(value_list(4, ValueSource::Custom(vec!["-".into()])));
    let divided = ValueSource::Custom(vec!["-".into(), "Open".into()]);
    listed.add_value_list(value_list(5, divided));
    let names = om_data::specs::SpecField {
        occurrence: Some(tasks),
        field: NAME,
        repetition: 1,
    };
    listed.add_value_list(value_list(
        3,
        ValueSource::Field {
            primary: names,
            secondary: None,
            start: None,
        },
    ));
    let mut hidden = listed.clone();
    let every_layout = ItemAccess {
        default: Some(Quad(0xff)),
        items: Default::default(),
    };
    hidden.authenticated_account.set_access = Some(custom(every_layout, ItemAccess::default()));
    let (list, calendar) = (shown_as(1, 1), shown_as(6, 0));
    let mut dated = schema.clone();
    dated.add_field(TASKS, def(NAME, "Name", ValueType::Date));
    let picked = (true, Some("view only"), None);
    assert_eq!(card(&list, &listed, view_only.clone()), picked);
    assert_eq!(card(&shown_as(1, 5), &listed, view_only.clone()), picked);
    assert_eq!(card(&calendar, &dated, view_only.clone()), picked);
    let none = [
        (2, &listed),
        (3, &listed),
        (4, &listed),
        (0, &listed),
        (1, &hidden),
    ];
    for (key, schema) in none {
        let offers_none = card(&shown_as(1, key), schema, view_only.clone());
        assert_eq!(offers_none, refused, "list {key}");
    }
    let detail = |key: u64, schema: &CalcSchema| {
        let card = field_with(&shown_as(1, key), schema, view_only.clone(), &capabilities);
        card.detail.unwrap_or_default()
    };
    assert!(detail(3, &listed).ends_with("which the scorecard does not read."));
    assert!(detail(1, &hidden).ends_with("(error 9)."));
    assert_eq!(card(&calendar, &schema, view_only.clone()), refused);
    assert_eq!(
        card_with(&list, &listed, view_only.clone(), &through_view_only),
        refused
    );
    // Entry plans a new record: the first record's own access is left out,
    // the set's refusal of the field and of the layout's records kept.
    let plans = |no_access: NoAccess, capabilities: &RecordCapabilities| {
        field_with(&name, &schema, no_access, capabilities).new_record_edits
    };
    assert!(plans(view_only.clone(), &capabilities));
    assert!(plans(withheld, &capabilities));
    assert!(!plans(masked, &capabilities));
    assert!(!plans(view_only, &through_view_only));
    assert!(!plans(NoAccess::default(), &view_only_field));
    // The set shows layout 1 but gives its records no access (the quad of
    // `calc::tests::a_layout_whose_records_have_no_access_is_masked`), and
    // every table and field full access.
    let layout_1 = ItemAccess {
        default: None,
        items: [(vec![1], Quad(0xd7))].into(),
    };
    schema.authenticated_account.set_access = Some(custom(layout_1, ItemAccess::default()));
    assert_eq!(
        card(&name, &schema, NoAccess::default()),
        (false, Some("no access"), None)
    );
    assert_eq!(
        card(&text, &schema, NoAccess::default()),
        (false, Some("no access"), Some((false, Some("no access"))))
    );
}

/// The report builder's verdict on `layout` for Preview and Save Records
/// as PDF, without data: one record whose fields are empty, the layout's
/// own paper, no sort groups. Every object's refusal is listed; then the
/// first refusal of planning and drawing the page, if it is another, with
/// every conditional format holding. When
/// the layout's paper is refused, the rest is measured on the default
/// paper (US Letter, portrait), and a layout that prints in columns as if
/// it printed in one, so that what remains shows too. Each field, text and
/// button object's content is checked as the builder checks it while
/// drawing, whether or not planning gets that far.
fn report_card(layout: &Layout, schema: &CalcSchema) -> ReportCard {
    let mut refusals: Vec<String> = Vec::new();
    let mut refuse = |error: ReportError| {
        if !refusals.contains(&error.message) {
            refusals.push(error.message);
        }
    };
    let occurrence = layout
        .def
        .as_ref()
        .and_then(|d| om_layout::occurrence_id(d.table_alias_key))
        .unwrap_or(0);
    if let Err(error) = report::report_breaks(layout, schema, occurrence) {
        refuse(error);
    }
    let mut default_paper = false;
    let paper = om_layout::pagination::PageSize::for_layout(layout).unwrap_or_else(|error| {
        refuse(ReportError::unsupported(error));
        default_paper = true;
        om_layout::pagination::PageSize {
            margins: om_layout::paper::PaperSettings::default().printer_margins(),
            ..Default::default()
        }
    });
    let (object_refusals, placed) = report::report_object_refusals(layout, &paper);
    for error in object_refusals {
        refuse(error);
    }
    // What `pdf_field` checks before it reads a value; no value is read.
    let content = |object: &LayoutObject, group: Option<om_layout::BreakField>| {
        // An empty portal draws no children. Check their list bindings
        // here too, before a real record can expose a missing list.
        if report::checkbox::is_set(object) {
            report::checkbox::values(schema, object)?;
        }
        report::object_text(object, occurrence, schema, |piece| {
            let field = match piece {
                report::Piece::Field(field) => field,
                // Refused as Save Records as PDF refuses it. A symbol or
                // a layout calculation prints empty here, as a field does:
                // its value needs data.
                report::Piece::Literal(text) => {
                    report::script_printed(text)?;
                    let text = om_data::host::layout::without_calculations(text);
                    return Ok(om_data::host::layout::replace_symbols(&text, |_| {
                        Some(String::new())
                    }));
                }
            };
            let def = report::field_def(schema, field, object)?;
            report::group_summary(def, field, occurrence, group)?;
            Ok(String::new())
        })
    };
    // Only objects the report prints: not a navigation part's, nor what a
    // refused object holds. An image-only button's label is read only by
    // its conditional formats, as the report reads it.
    for object in placed.iter().filter_map(|id| layout.objects.get(*id)) {
        if matches!(
            object.kind(),
            ObjectKind::Field | ObjectKind::Text | ObjectKind::Button
        ) && (object.shows_label() || !object.calcs.conditions.is_empty())
        {
            if let Err(error) = content(object, None) {
                refuse(error);
            }
        }
    }
    // Without data no condition is decided: every conditional format
    // holds, so a style a condition would bring that reports refuse shows.
    struct Content<'a, F>(F, &'a CalcSchema);
    impl<F> report::ReportContent for Content<'_, F>
    where
        F: Fn(
            &LayoutObject,
            Option<om_layout::BreakField>,
        ) -> Result<report::ReportText, ReportError>,
    {
        fn text(
            &mut self,
            object: &LayoutObject,
            context: report::ContentContext,
        ) -> Result<String, ReportError> {
            self.text_with_fields(object, context)
                .map(|text| text.value)
        }

        fn text_with_fields(
            &mut self,
            object: &LayoutObject,
            context: report::ContentContext,
        ) -> Result<report::ReportText, ReportError> {
            (self.0)(object, context.group)
        }

        // Measure all potentially visible content with empty values.
        fn hidden(
            &mut self,
            _: &om_layout::LayoutObject,
            _: report::ContentContext,
        ) -> Result<bool, report::ReportError> {
            Ok(false)
        }

        fn conditions(
            &mut self,
            object: &LayoutObject,
            _: report::ContentContext,
        ) -> Result<Option<Vec<usize>>, ReportError> {
            Ok(Some((0..object.calcs.conditions.len()).collect()))
        }

        fn checkbox_values(&self, object: &LayoutObject) -> Result<Vec<&str>, ReportError> {
            report::checkbox::values(self.1, object)
        }

        // No related records: the rows print their backgrounds only.
        fn portal_records(
            &mut self,
            _: &LayoutObject,
            _: report::ContentContext,
        ) -> Result<Option<Vec<u64>>, ReportError> {
            Ok(Some(Vec::new()))
        }
    }
    let render = |layout: &Layout| {
        report::render_pdf_with(
            layout,
            1,
            paper.clone(),
            &[],
            &mut Content(&content, schema),
        )
        .err()
    };
    let mut one_column = false;
    if let Some(error) = render(layout) {
        // When printing in columns is what was refused, what follows is
        // measured in one column.
        let columns = om_layout::pagination::PRINT_IN_COLUMNS;
        if let Some(def) = layout.def.as_ref().filter(|d| d.flags & columns != 0) {
            let mut single = layout.clone();
            single.def = Some(om_layout::LayoutDef {
                flags: def.flags & !columns,
                ..def.clone()
            });
            let next = render(&single);
            if next.as_ref().map(|e| &e.message) != Some(&error.message) {
                one_column = true;
                if let Some(next) = next {
                    refuse(next);
                }
            }
        }
        refuse(error);
    }
    ReportCard {
        accepted: refusals.is_empty(),
        default_paper,
        one_column,
        refusals,
    }
}

/// Every enabled step of `scripts` and `buttons`, by id, with what the
/// desktop does with it.
fn steps(
    scripts: &[&om_data::Script],
    buttons: &[(ScriptStep, String)],
    desktop: &Desktop,
    provider: &mut dyn DataProvider,
) -> Vec<StepCard> {
    let mut cards: BTreeMap<u16, StepCard> = BTreeMap::new();
    // At most one catalog read for all File Default steps in this file.
    let standard = std::cell::LazyCell::new(|| provider.standard_menu_default().unwrap_or(false));
    let card = |cards: &mut BTreeMap<u16, StepCard>, step: &ScriptStep, button: bool| {
        let id = step.id();
        let entry = cards.entry(id).or_insert_with(|| StepCard {
            id,
            name: om_data::script_step_name(id).unwrap_or("?").to_owned(),
            status: "implemented",
            why: None,
            scripts: BTreeSet::new(),
            buttons: 0,
            uses: 0,
        });
        // Each stored form of the step: any refused one refuses the step.
        if entry.status == "implemented" {
            let (status, why) = desktop.status(step, button, || *standard);
            entry.status = status;
            entry.why = why;
        }
    };
    for script in scripts {
        for step in script.steps.iter().filter(|s| s.is_enabled()) {
            card(&mut cards, step, false);
            let entry = cards.get_mut(&step.id()).expect("the step's card");
            entry.scripts.insert(script.name.clone());
            entry.uses += 1;
        }
    }
    for (step, _) in buttons.iter().filter(|(s, _)| s.is_enabled()) {
        card(&mut cards, step, true);
        cards.get_mut(&step.id()).expect("the step's card").buttons += 1;
    }
    cards.into_values().collect()
}

/// Whether drop-down calendar `object` does not open as FileMaker's does:
/// Browse opens one on a date field (`calendar::is_calendar`) where
/// `option_set_refusal` or, in a portal row or of a related field,
/// `related_refusal` lets the user choose (#562, #571; the field card's
/// `calendar_refusal`). One FileMaker itself does not let the user change
/// opens in neither.
fn calendar_gap(
    object: &LayoutObject,
    field: &FieldCard,
    schema: &CalcSchema,
) -> Option<&'static str> {
    if object.field_obj.as_ref()?.display_type != 6 {
        return None;
    }
    let spec = object.field_spec()?;
    let date = om_layout::occurrence_id(spec.table_key)
        .zip(spec.field_id())
        .and_then(|(o, f)| schema.field(o, f))
        .is_some_and(|d| d.value_type == ValueType::Date);
    if !date {
        Some("drop-down calendar of a field other than a date: does not open")
    } else if field.filemaker_edits && field.calendar_refusal.is_some() {
        Some("drop-down calendar Browse does not open (read-only field, repetitions, or related-record rules)")
    } else {
        None
    }
}

/// What Browse does not draw or open of `object` as FileMaker does, read
/// from `paint_object` (document.rs): it turns only Text labels and buttons
/// (`LabelTurn`), paints no chart's or plug-in object's content (only its
/// styling) and no unknown kind; a web viewer's page needs the `web-viewer` feature and shows in Form view on the current record only
/// (#278). Containers draw their picture or a file icon (`container.rs`);
/// whether FileMaker would show a media player or an interactive PDF
/// there instead depends on an object option OpenMaker does not read.
fn browse_gap(object: &LayoutObject) -> Option<&'static str> {
    match object.kind() {
        _ if crate::document::LabelTurn::read(object).is_none() => {
            Some("rotated object: drawn unrotated")
        }
        ObjectKind::External if object.web_viewer().is_some() => {
            if cfg!(feature = "web-viewer") {
                Some("web viewer: page in Form view on the current record only")
            } else {
                Some("web viewer: a note (client built without the web-viewer feature)")
            }
        }
        ObjectKind::External => Some("chart or plug-in object: only its styling drawn"),
        ObjectKind::Unknown(_) => Some("unknown object kind: not drawn"),
        _ => None,
    }
}

/// A function a formula calls: a function, a `Get` selector, a built-in
/// plug-in function (Design, mobile), or a form with a node of its own
/// (`Case`, `Choose`, `Let`, `While`, `Evaluate`, `GetField`).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Callee {
    Function(u16),
    Get(u8),
    Plugin([u8; 4], u16),
    Form(&'static str),
}

/// The functions the file's formulas call: for each, its name, the call
/// alone with empty arguments, and where it is called.
#[derive(Default)]
struct Uses(BTreeMap<Callee, (String, om_data::formula::Expr, BTreeSet<String>)>);

impl Uses {
    fn add(&mut self, callee: Callee, name: String, call: om_data::formula::Expr, place: &str) {
        self.0
            .entry(callee)
            .or_insert_with(|| (name, call, BTreeSet::new()))
            .2
            .insert(place.to_owned());
    }

    /// Every slot calculation of a step (a button's single step included).
    fn step(&mut self, step: &ScriptStep, place: &str) {
        let slots: Vec<u16> = step
            .data
            .iter()
            .flat_map(|data| data.slots().map(|(slot, _)| slot))
            .collect();
        for slot in slots {
            let formula = step
                .calculation(slot)
                .and_then(|calc| calc.polish)
                .and_then(|polish| om_data::formula::Formula::decode(None, None, &polish).ok());
            if let Some(formula) = formula {
                self.walk(&formula.polish, place);
            }
        }
    }

    /// Record every call in `expr`, its arguments' included.
    fn walk(&mut self, expr: &om_data::formula::Expr, place: &str) {
        use om_data::formula::catalog::{self, Kind};
        use om_data::formula::{Expr, Text};
        let empty = |n: usize| {
            vec![
                Expr::Text(Text {
                    value: String::new(),
                    style: None,
                });
                n
            ]
        };
        let text = || {
            Expr::Text(Text {
                value: String::new(),
                style: None,
            })
        };
        // Walked without recursion: a formula's depth comes from the file.
        let mut pending = vec![expr];
        while let Some(expr) = pending.pop() {
            match expr {
                Expr::Call { op, args } => {
                    if let Some(info) = op.info().filter(|i| i.kind == Kind::Function) {
                        let call = Expr::Call {
                            op: *op,
                            args: empty(args.len()),
                        };
                        self.add(Callee::Function(op.0), info.name.to_owned(), call, place);
                    }
                    pending.extend(args);
                }
                Expr::Get(selector) => {
                    let name = catalog::get_selector_name(*selector).unwrap_or("?");
                    let call = Expr::Get(*selector);
                    self.add(
                        Callee::Get(*selector),
                        format!("Get ( {name} )"),
                        call,
                        place,
                    );
                }
                Expr::PluginCall { function, args } => {
                    let name = catalog::builtin(*function).map_or_else(
                        || format!("plug-in function {:?}", function.plugin),
                        |b| b.name.to_owned(),
                    );
                    let call = Expr::PluginCall {
                        function: *function,
                        args: empty(args.len()),
                    };
                    let callee = Callee::Plugin(function.plugin, function.function);
                    self.add(callee, name, call, place);
                    pending.extend(args);
                }
                Expr::List(items) => pending.extend(items),
                Expr::Case(pairs) => {
                    let call = Expr::Case(vec![(text(), text())]);
                    self.add(Callee::Form("Case"), "Case".into(), call, place);
                    pending.extend(pairs.iter().flat_map(|(a, b)| [a, b]));
                }
                Expr::Choose { test, results } => {
                    let call = Expr::Choose {
                        test: Box::new(text()),
                        results: vec![text()],
                    };
                    self.add(Callee::Form("Choose"), "Choose".into(), call, place);
                    pending.push(test);
                    pending.extend(results);
                }
                Expr::Let { bindings, body } => {
                    let call = Expr::Let {
                        bindings: Vec::new(),
                        body: Box::new(text()),
                    };
                    self.add(Callee::Form("Let"), "Let".into(), call, place);
                    pending.extend(bindings);
                    pending.push(body);
                }
                Expr::While {
                    initial,
                    condition,
                    logic,
                    result,
                } => {
                    let call = Expr::While {
                        initial: Vec::new(),
                        condition: Box::new(text()),
                        logic: Vec::new(),
                        result: Box::new(text()),
                    };
                    self.add(Callee::Form("While"), "While".into(), call, place);
                    pending.extend(initial);
                    pending.extend(logic);
                    pending.push(condition);
                    pending.push(result);
                }
                Expr::Evaluate { args, .. } => {
                    let call = Expr::Evaluate {
                        args: empty(args.len()),
                        need_field_ref: 0,
                    };
                    self.add(Callee::Form("Evaluate"), "Evaluate".into(), call, place);
                    pending.extend(args);
                }
                Expr::GetField { arg, .. } => {
                    let call = Expr::GetField {
                        arg: Box::new(text()),
                        need_field_ref: 0,
                    };
                    self.add(Callee::Form("GetField"), "GetField".into(), call, place);
                    pending.push(arg);
                }
                Expr::CustomCall { args, .. } => pending.extend(args),
                _ => {}
            }
        }
    }

    /// Each call alone, with empty arguments, through the calculation host
    /// Browse uses, over no records: "not supported" or an unknown function
    /// means no implementation; any other answer, an error included, means
    /// one.
    fn cards(self, schema: &CalcSchema) -> Vec<FunctionCard> {
        use om_data::calc::CalcError;
        let source = om_data::host::MemorySource::default();
        let session = om_data::host::SessionInfo::default();
        self.0
            .into_values()
            .map(|(name, call, used_in)| {
                let file =
                    om_data::host::FileCalc::new(schema, &source, om_data::host::session::today(0));
                let (mut locals, mut globals) = Default::default();
                let mut host =
                    om_data::host::FileHost::new(file, &session, &mut locals, &mut globals);
                // `Self` reads the value its object or field supplies.
                let context = om_data::calc::eval::Context {
                    self_value: Some(om_data::calc::Value::empty_text()),
                    ..Default::default()
                };
                let evaluated = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    om_data::calc::eval::evaluate(&call, &mut host, &context)
                }));
                let error = match evaluated {
                    Ok(evaluation) => evaluation
                        .error
                        .filter(|e| {
                            *e == CalcError::NOT_SUPPORTED || *e == CalcError::FUNCTION_NOT_FOUND
                        })
                        .map(|e| e.code()),
                    // A panic is a fault to file, not a missing function.
                    Err(_) => Some(-1),
                };
                FunctionCard {
                    name,
                    implemented: error.is_none(),
                    error,
                    used_in,
                }
            })
            .collect()
    }
}

/// The script host capabilities the desktop host (`WorkerHost`) leaves to
/// the runtime's default, error 3 "Command is unavailable". [`Desktop::read`]
/// checks this list against the sources it was built from.
const PROBED: [&str; 13] = [
    "undo_redo",
    "set_multi_user",
    "set_use_system_formats",
    "get_folder_path",
    "execute_data_api",
    "add_account",
    "delete_account",
    "reset_account_password",
    "enable_account",
    "change_password",
    "re_login",
    "dial_phone",
    "install_plugin_file",
];

/// What the desktop host does not answer: the step ids its `other_step`
/// answers, and the client its runtime stands for.
struct Desktop {
    other_steps: BTreeSet<u16>,
    client: om_data::scripts::Client,
}

impl Desktop {
    /// Read the desktop host's capabilities from the sources this test was
    /// built from: the script host traits' methods whose default is
    /// `HostError::Unsupported`, less those `WorkerHost` implements, must
    /// be [`PROBED`], so that [`Probe`] records exactly them.
    fn read() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |path: &Path| {
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        };
        let traits = read(&root.join("../om-scripts/src/runtime/host.rs"));
        let mut implemented = BTreeSet::new();
        let mut other_steps = BTreeSet::new();
        for path in rust_files(&root.join("src")) {
            let text = read(&path);
            for block in impl_blocks(&text, " for WorkerHost") {
                implemented.extend(methods(block).into_iter().map(|(name, _)| name));
                for (name, body) in methods(block) {
                    if name == "other_step" {
                        other_steps.extend(body.lines().filter_map(|line| {
                            line.trim().split_once(" =>")?.0.parse::<u16>().ok()
                        }));
                    }
                }
            }
        }
        let defaults: BTreeSet<String> = impl_blocks(&traits, "pub trait ")
            .into_iter()
            .flat_map(methods)
            .filter(|(_, body)| body.contains("Err(HostError::Unsupported)"))
            .map(|(name, _)| name)
            .collect();
        assert!(
            implemented.len() > 50 && defaults.len() > 50,
            "the host sources were not read"
        );
        let missing: BTreeSet<String> = defaults.difference(&implemented).cloned().collect();
        let probed: BTreeSet<String> = PROBED.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            missing, probed,
            "the desktop host's unimplemented capabilities changed: update PROBED and Probe"
        );
        assert!(
            !other_steps.is_empty(),
            "WorkerHost::other_step was not read"
        );
        // Reading the source also sees the Windows-only Send Event arm.
        #[cfg(not(windows))]
        other_steps.remove(&57);
        Desktop {
            other_steps,
            client: crate::scripting::host::options().client,
        }
    }

    /// What the desktop does with `step`: it runs alone in the desktop's
    /// runtime against [`Probe`], as a button's single step or as a script
    /// of one step; a step that reaches a capability the desktop host lacks
    /// fails with error 3.
    fn status(
        &self,
        step: &ScriptStep,
        button: bool,
        standard_default: impl FnOnce() -> bool,
    ) -> (&'static str, Option<String>) {
        let id = step.id();
        if !om_data::scripts::is_valid_step_id(id)
            || om_data::scripts::OBSOLETE_STEP_IDS.contains(&id)
        {
            return ("unknown", Some("not a step FileMaker Pro 26 runs".into()));
        }
        if !om_data::scripts::is_supported(id, self.client) {
            return (
                "filemaker",
                Some("FileMaker Pro has no handler for it either (error 3)".into()),
            );
        }
        // The bare step loses both its menu reference and its override
        // flag. Check the stored form against the file it runs in.
        if id == 142 {
            return if step.menu_set_id().is_some_and(|key| {
                crate::scripting::host::standard_menu_install(
                    key,
                    step.has_flag(om_data::scripts::flag::OPTION2),
                    standard_default,
                )
            }) {
                ("implemented", None)
            } else {
                (
                    "error3",
                    Some("the desktop cannot install this menu set".into()),
                )
            };
        }
        // The stored step, and the step with no options: a calculation the
        // probe cannot evaluate must not end the step before its host call.
        let mut bare = step.clone();
        bare.data = None;
        bare.flags = 0;
        for step in [step.clone(), bare] {
            let mut probe = Probe::default();
            let mut options = crate::scripting::host::options();
            options.step_budget = Some(1000);
            let mut runtime = om_data::runtime::Runtime::new(options);
            let started = if button {
                runtime.perform_step(&mut probe, step, None)
            } else {
                probe.script = Some(Arc::new(om_data::Script {
                    id: 1,
                    name: "Probe".into(),
                    steps: vec![step],
                    ..om_data::Script::default()
                }));
                runtime.perform_script(&mut probe, om_data::runtime::ScriptCall::new(0, 1))
            };
            if started.is_err() {
                continue;
            }
            for _ in 0..100 {
                if runtime.run(&mut probe) != om_data::runtime::RunState::Yielded {
                    break;
                }
            }
            if let Some(why) = probe.reached.first() {
                return ("error3", Some(why.clone()));
            }
            if probe.other.contains(&id) && !self.other_steps.contains(&id) {
                return (
                    "error3",
                    Some("the desktop host answers no such step (`other_step`)".into()),
                );
            }
        }
        ("implemented", None)
    }
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    files
}

/// The bodies of top-level items whose first line contains `marker`, up
/// to their closing brace at the start of a line (rustfmt's layout).
fn impl_blocks<'s>(text: &'s str, marker: &str) -> Vec<&'s str> {
    let mut blocks = Vec::new();
    let mut start = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if start.is_none()
            && !line.starts_with(' ')
            && line.contains(marker)
            && line.trim_end().ends_with('{')
        {
            start = Some(offset + line.len());
        } else if let Some(from) = start.filter(|_| line.trim_end() == "}") {
            blocks.push(&text[from..offset]);
            start = None;
        }
        offset += line.len();
    }
    blocks
}

/// The methods of an impl or trait body, with their bodies: each `fn` at
/// the block's indentation up to its closing brace there (a one-line body
/// is its own line).
fn methods(block: &str) -> Vec<(String, &str)> {
    let mut methods = Vec::new();
    let mut current: Option<(String, usize)> = None;
    let mut offset = 0;
    for line in block.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("    fn ") {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if line.trim_end().ends_with('}') {
                methods.push((name, &block[offset..offset + line.len()]));
            } else {
                current = Some((name, offset));
            }
        } else if line.trim_end() == "    }" {
            if let Some((name, from)) = current.take() {
                methods.push((name, &block[from..offset + line.len()]));
            }
        }
        offset += line.len();
    }
    methods
}

/// A script host with only the capabilities in [`PROBED`], each recording
/// that a step reached it. It also checks `other_step` and the partial
/// implementations of `open_menu_item`, `show_hide` and `save_a_copy_as`.
/// Everything else is the runtime's default.
struct Probe {
    calc: om_data::calc::eval::NullHost,
    /// The script a script step is probed in.
    script: Option<Arc<om_data::Script>>,
    /// Why a step reached a capability the desktop host lacks for it.
    reached: Vec<String>,
    other: Vec<u16>,
}

impl Default for Probe {
    fn default() -> Self {
        Probe {
            calc: om_data::calc::eval::NullHost::new(
                om_data::calc::Locale::en_us(),
                om_data::host::session::today(0),
            ),
            script: None,
            reached: Vec::new(),
            other: Vec::new(),
        }
    }
}

impl Probe {
    fn reach(&mut self, method: &'static str) -> HostResult {
        self.reached
            .push(format!("the desktop host has no `{method}` capability"));
        Err(HostError::Unsupported)
    }

    /// A capability the desktop host has for other steps than this one.
    fn refuse(&mut self, method: &'static str) -> HostResult {
        self.reached
            .push(format!("the desktop host's `{method}` refuses this step"));
        Err(HostError::Unsupported)
    }
}

impl om_data::calc::eval::CalcHost for Probe {
    fn locale(&self) -> &om_data::calc::Locale {
        self.calc.locale()
    }
    fn today(&self) -> om_data::calc::Date {
        self.calc.today()
    }
    fn variables(
        &mut self,
        scope: om_data::calc::eval::VarScope,
    ) -> &mut om_data::calc::eval::Variables {
        self.calc.variables(scope)
    }
}

impl ScriptHost for Probe {
    fn script(&mut self, _file: u64, id: u64) -> Option<Arc<om_data::Script>> {
        self.script.clone().filter(|s| s.id == id)
    }
    fn other_step(&mut self, call: &StepCall<'_>) -> HostResult<Option<om_data::calc::Value>> {
        self.other.push(call.id);
        Err(HostError::Unsupported)
    }
}
impl Navigation for Probe {}
impl Records for Probe {}
impl Fields for Probe {
    fn undo_redo(&mut self, _choice: u16) -> HostResult {
        self.reach("undo_redo")
    }
}
impl FoundSets for Probe {}
impl Windows for Probe {
    fn show_hide(&mut self, bar: Bar, _visibility: Visibility, _lock: bool) -> HostResult {
        let mut window = crate::scripting::WindowState::default();
        match crate::scripting::host::bar_flag(&mut window, bar) {
            Some(_) => Ok(()),
            None => self.refuse("show_hide"),
        }
    }
}
impl Dialogs for Probe {
    fn open_menu_item(&mut self, step: u16) -> HostResult {
        if crate::scripting::host::OPENED_MENU_ITEMS.contains(&step) {
            Ok(())
        } else {
            self.refuse("open_menu_item")
        }
    }
}
impl Files for Probe {
    fn save_a_copy_as(&mut self, _paths: &[String], kind: u16, _create: bool) -> HostResult {
        use om_data::CopyKind;
        // The bare step retains its copy kind but has no path. Only the
        // kind tells us about host support in both probes.
        match CopyKind::of_step(kind) {
            Some(CopyKind::Copy | CopyKind::Compacted) => Ok(()),
            _ => self.refuse("save_a_copy_as"),
        }
    }
    fn set_multi_user(&mut self, _choice: u16) -> HostResult {
        self.reach("set_multi_user")
    }
    fn set_use_system_formats(&mut self, _on: bool) -> HostResult {
        self.reach("set_use_system_formats")
    }
    fn get_folder_path(
        &mut self,
        _title: &str,
        _default: &str,
        _allow_create: bool,
    ) -> HostResult<om_data::calc::Value> {
        self.reach("get_folder_path")?;
        unreachable!()
    }
}
impl Network for Probe {
    fn execute_data_api(&mut self, _request: &str) -> HostResult<om_data::calc::Value> {
        self.reach("execute_data_api")?;
        unreachable!()
    }
}
impl Accounts for Probe {
    fn add_account(
        &mut self,
        _name: &str,
        _password: &str,
        _privilege_set: &[u8; 14],
        _expire: bool,
    ) -> HostResult {
        self.reach("add_account")
    }
    fn delete_account(&mut self, _name: &str) -> HostResult {
        self.reach("delete_account")
    }
    fn reset_account_password(
        &mut self,
        _name: &str,
        _password: &str,
        _expire: bool,
    ) -> HostResult {
        self.reach("reset_account_password")
    }
    fn enable_account(&mut self, _name: &str, _active: bool) -> HostResult {
        self.reach("enable_account")
    }
    fn change_password(&mut self, _old: &str, _new: &str, _with_dialog: bool) -> HostResult {
        self.reach("change_password")
    }
    fn re_login(&mut self, _account: &str, _password: &str, _with_dialog: bool) -> HostResult {
        self.reach("re_login")
    }
}
impl Platform for Probe {
    fn dial_phone(&mut self, _number: &str, _with_dialog: bool) -> HostResult {
        self.reach("dial_phone")
    }
    fn install_plugin_file(&mut self, _field: Option<FieldRef>) -> HostResult {
        self.reach("install_plugin_file")
    }
}

/// Group messages that differ only by object ids and other decimal
/// numbers; hexadecimal option bits (`0x...`) stay.
fn normalize(message: &str) -> String {
    message
        .split(' ')
        .map(|word| {
            if word.starts_with("0x") {
                return word.to_owned();
            }
            let mut out = String::with_capacity(word.len());
            for c in word.chars() {
                if !c.is_ascii_digit() {
                    out.push(c);
                } else if !out.ends_with('N') {
                    out.push('N');
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Reasons ranked by how many things (tables, layouts, scripts) each
/// blocks, most first.
fn ranked(reasons: BTreeMap<String, BTreeSet<String>>) -> Vec<(String, BTreeSet<String>)> {
    let mut ranked: Vec<_> = reasons.into_iter().collect();
    ranked.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
    ranked
}

fn summary(cards: &[FileCard]) -> String {
    use std::fmt::Write;
    let mut md = String::new();
    let opened = cards.iter().filter(|c| c.open.opened).count();
    let _ = writeln!(md, "## Totals\n");
    let _ = writeln!(md, "| Criterion | Measure | Result |\n|---|---|---|");
    let _ = writeln!(
        md,
        "| 1 Open | files that open with the account they suggest, empty password | {opened} of {} |",
        cards.len()
    );
    // Criterion 4.
    let tables: Vec<_> = cards
        .iter()
        .flat_map(|c| c.tables.iter().map(move |t| (c, t)))
        .collect();
    let writable = tables.iter().filter(|(_, t)| t.writable).count();
    let _ = writeln!(
        md,
        "| 4 Edit | base tables the record planner accepts | {writable} of {} |",
        tables.len()
    );
    let objects: Vec<_> = cards
        .iter()
        .flat_map(|c| c.layouts.iter().map(move |l| (c, l)))
        .flat_map(|(c, l)| l.fields.iter().map(move |f| (c, l, f)))
        .collect();
    let editable_in_fm: Vec<_> = objects
        .iter()
        .filter(|(_, _, f)| f.filemaker_edits)
        .collect();
    let editable = editable_in_fm.iter().filter(|(_, _, f)| f.editable).count();
    let _ = writeln!(
        md,
        "| 4 Edit | field objects FileMaker lets the user change that Browse lets the user change | {editable} of {} ({} more FileMaker does not let the user change) |",
        editable_in_fm.len(),
        objects.len() - editable_in_fm.len()
    );
    // Criterion 5.
    let steps: Vec<_> = cards
        .iter()
        .flat_map(|c| c.steps.iter().map(move |s| (c, s)))
        .collect();
    let mut by_id: BTreeMap<u16, (&StepCard, usize, BTreeSet<String>)> = BTreeMap::new();
    for (card, step) in &steps {
        let entry = by_id.entry(step.id).or_insert((step, 0, BTreeSet::new()));
        if step.status != "implemented" {
            entry.0 = step;
        }
        entry.1 += step.buttons;
        entry
            .2
            .extend(step.scripts.iter().map(|s| format!("{}: {s}", card.file)));
    }
    let failing = |status: &str| {
        by_id
            .values()
            .filter(|(s, _, _)| s.status == status)
            .count()
    };
    let scripts: usize = cards.iter().map(|c| c.scripts).sum();
    let blocked_scripts: BTreeSet<&String> = by_id
        .values()
        .filter(|(s, _, _)| s.status == "error3" || s.status == "unknown")
        .flat_map(|(_, _, scripts)| scripts)
        .collect();
    let _ = writeln!(
        md,
        "| 5 Script | distinct steps used: implemented / error 3 in OpenMaker / not in FileMaker Pro either | {} / {} / {} of {} |",
        failing("implemented"),
        failing("error3") + failing("unknown"),
        failing("filemaker"),
        by_id.len()
    );
    let _ = writeln!(
        md,
        "| 5 Script | scripts with a step that returns error 3 in OpenMaker only | {} of {scripts} |",
        blocked_scripts.len()
    );
    // Criterion 6.
    let layouts: Vec<_> = cards
        .iter()
        .flat_map(|c| c.layouts.iter().map(move |l| (c, l)))
        .collect();
    let accepted = layouts.iter().filter(|(_, l)| l.report.accepted).count();
    let _ = writeln!(
        md,
        "| 6 Output | layouts the report builder accepts for Preview and Save Records as PDF | {accepted} of {} |",
        layouts.len()
    );

    // Criterion 2.
    let all_objects: usize = layouts.iter().flat_map(|(_, l)| l.objects.values()).sum();
    let gaps: usize = layouts.iter().flat_map(|(_, l)| l.browse.values()).sum();
    let gap_layouts = layouts.iter().filter(|(_, l)| !l.browse.is_empty()).count();
    let _ = writeln!(
        md,
        "| 2 Browse | objects Browse does not draw or open as FileMaker does | {gaps} of {all_objects}, on {gap_layouts} of {} layouts |",
        layouts.len()
    );
    // Calculations.
    let mut functions: BTreeMap<&str, (bool, BTreeSet<String>)> = BTreeMap::new();
    for card in cards {
        for function in &card.functions {
            let entry = functions
                .entry(&function.name)
                .or_insert((true, BTreeSet::new()));
            entry.0 &= function.implemented;
            entry.1.extend(
                function
                    .used_in
                    .iter()
                    .map(|place| format!("{}: {place}", card.file)),
            );
        }
    }
    let missing_functions: Vec<_> = functions.iter().filter(|(_, (ok, _))| !ok).collect();
    let _ = writeln!(
        md,
        "| Calculations | functions, `Get` selectors and Design functions called, with no implementation | {} of {} |",
        missing_functions.len(),
        functions.len()
    );

    // Criterion 7 through the desktop's developer tools: each step, by
    // the files where it held after reopening.
    let mut build: Vec<(&str, &str, usize, Vec<String>)> = Vec::new();
    for card in cards {
        for step in &card.build.steps {
            let at = match build.iter().position(|b| b.0 == step.step) {
                Some(at) => at,
                None => {
                    build.push((step.step, step.made_by, 0, Vec::new()));
                    build.len() - 1
                }
            };
            if step.done {
                build[at].2 += 1;
            } else {
                build[at].3.push(format!("{}: {}", card.file, step.detail));
            }
        }
    }
    let built = cards
        .iter()
        .filter(|c| c.build.error.is_none() && c.build.steps.iter().all(|s| s.done))
        .count();
    let _ = writeln!(
        md,
        "| 7 Build | files where every step of building through the desktop's developer tools holds after reopening | {built} of {} |",
        cards.len()
    );
    let build_section = {
        let mut out = String::from(
            "\n## Build: the desktop's developer tools, each step closed and reopened\n\n| Step | Made by | Files | First failure |\n|---|---|---:|---|\n",
        );
        for (step, made_by, done, failures) in &build {
            let _ = writeln!(
                out,
                "| {step} | {made_by} | {done} of {} | {} |",
                cards.len(),
                failures
                    .first()
                    .map_or("", String::as_str)
                    .replace('|', "\\|")
            );
        }
        for card in cards.iter().filter(|c| c.build.error.is_some()) {
            let _ = writeln!(
                out,
                "| (stopped) | | | {}: {} |",
                card.file,
                card.build.error.as_deref().unwrap_or("")
            );
        }
        out
    };
    let trust: Vec<_> = cards
        .iter()
        .flat_map(|c| c.trust.tables.iter().map(move |t| (c, t)))
        .collect();
    let stopped: Vec<_> = cards.iter().filter(|c| c.trust.error.is_some()).collect();
    let _ = writeln!(
        md,
        "| 8 Trust | base tables whose records, written as Browse writes them (its layout or a portal), survive close and reopen as written | {} of {}{} |",
        trust.iter().filter(|(_, t)| t.passed).count(),
        tables.len(),
        if stopped.is_empty() {
            String::new()
        } else {
            format!(" ({} files stopped short)", stopped.len())
        }
    );

    let _ = writeln!(
        md,
        "\n## Trust: tables whose records did not survive as written\n"
    );
    let _ = writeln!(
        md,
        "| Table | Reached through | What failed |\n|---|---|---|"
    );
    for (card, table) in trust.iter().filter(|(_, t)| !t.passed) {
        let _ = writeln!(
            md,
            "| {}: {} | {} | {} |",
            card.file,
            table.table,
            table.route,
            table.error.as_deref().unwrap_or("").replace('|', "\\|")
        );
    }
    for card in &stopped {
        let _ = writeln!(
            md,
            "| {} | - | stopped: {} |",
            card.file,
            card.trust
                .error
                .as_deref()
                .unwrap_or("")
                .replace('|', "\\|")
        );
    }
    for card in cards.iter().filter(|c| c.trust.reopen_wait_ms.is_some()) {
        let _ = writeln!(
            md,
            "\n{}: reopening waited {} ms for the closed file to be released.",
            card.file,
            card.trust.reopen_wait_ms.unwrap_or_default()
        );
    }
    let written: Vec<_> = cards
        .iter()
        .filter_map(|c| c.trust.written.as_ref())
        .collect();
    if let Some(first) = written.first() {
        let _ = writeln!(
            md,
            "\nThe {} written files are in `{}`.",
            written.len(),
            first.parent().unwrap_or(first).display()
        );
    }

    md.push_str(&build_section);

    let _ = writeln!(md, "\n## Edit: why base tables are read-only\n");
    let mut reasons: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (card, table) in &tables {
        for refusal in &table.refusals {
            reasons
                .entry(refusal.reason.clone())
                .or_default()
                .insert(format!("{}: {}", card.file, table.name));
        }
    }
    let _ = writeln!(md, "| Reason | Tables | Which |\n|---|---:|---|");
    for (reason, which) in ranked(reasons) {
        let _ = writeln!(md, "| {reason} | {} | {} |", which.len(), list(&which, 6));
    }

    let _ = writeln!(
        md,
        "\n## Edit: why Browse does not let the user change a field object FileMaker does\n"
    );
    let mut classes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (card, layout, field) in &editable_in_fm {
        if let Some(class) = field.class.filter(|_| !field.editable) {
            classes
                .entry(class.into())
                .or_default()
                .insert(format!("{}: {}", card.file, layout.name));
            *counts.entry(class.into()).or_default() += 1;
        }
    }
    let _ = writeln!(md, "| Class | Layouts | Objects |\n|---|---:|---:|");
    for (class, which) in ranked(classes) {
        let _ = writeln!(md, "| {class} | {} | {} |", which.len(), counts[&class]);
    }
    if objects.iter().any(|(_, _, f)| f.class == Some("view only")) {
        let _ = writeln!(
            md,
            "\nObjects FileMaker does not let the user change are left out of these counts. \
             Of them, \"view only\" is observed for a field the set gives view-only access; \
             for a record the set may view but not edit, and records through a layout that \
             makes them view only, it is inferred (docs/re/session-identity.md 2.5)."
        );
    }

    let _ = writeln!(md, "\n## Script: steps that return error 3 in OpenMaker\n");
    let _ = writeln!(
        md,
        "| Step | Scripts | Buttons | Why |\n|---|---:|---:|---|"
    );
    let mut missing: Vec<_> = by_id
        .values()
        .filter(|(s, _, _)| s.status == "error3" || s.status == "unknown")
        .collect();
    missing.sort_by(|a, b| b.2.len().cmp(&a.2.len()).then(b.1.cmp(&a.1)));
    for (step, buttons, scripts) in missing {
        let _ = writeln!(
            md,
            "| {} ({}) | {} | {buttons} | {} |",
            step.name,
            step.id,
            scripts.len(),
            step.why.as_deref().unwrap_or("")
        );
    }

    let _ = writeln!(md, "\n## Output: why the report builder refuses a layout\n");
    let mut reasons: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (card, layout) in &layouts {
        for refusal in &layout.report.refusals {
            reasons
                .entry(normalize(refusal))
                .or_default()
                .insert(format!("{}: {}", card.file, layout.name));
        }
    }
    let _ = writeln!(md, "| Refusal | Layouts |\n|---|---:|");
    for (reason, which) in ranked(reasons) {
        let _ = writeln!(md, "| {reason} | {} |", which.len());
    }

    let _ = writeln!(
        md,
        "\n## Edit: portals (rows, and the creation row where the relationship allows creation)\n"
    );
    let _ = writeln!(
        md,
        "| Layout | Portal | Fields editable in rows | Why not | Creation row | Fields editable in it | Why not |\n|---|---|---:|---|---|---:|---|"
    );
    for (card, layout) in &layouts {
        let mut portals: BTreeMap<&str, Vec<&FieldCard>> = BTreeMap::new();
        for field in &layout.fields {
            if let Some(row) = &field.creation_row {
                portals.entry(&row.portal).or_default().push(field);
            }
        }
        for (portal, fields) in portals {
            let edited: Vec<_> = fields.iter().filter(|f| f.filemaker_edits).collect();
            let allowed = fields
                .iter()
                .any(|f| f.creation_row.as_ref().is_some_and(|r| r.allowed));
            let mut why: BTreeMap<&str, usize> = BTreeMap::new();
            for field in edited.iter().filter(|f| !f.editable) {
                *why.entry(field.class.unwrap_or("other")).or_default() += 1;
            }
            let mut why_new: BTreeMap<&str, usize> = BTreeMap::new();
            for field in &edited {
                if let Some(why) = field.creation_row.as_ref().and_then(|r| r.why) {
                    *why_new.entry(why).or_default() += 1;
                }
            }
            let list = |why: BTreeMap<&str, usize>| {
                let why: Vec<String> = why.iter().map(|(c, n)| format!("{c} ({n})")).collect();
                why.join(", ")
            };
            let _ = writeln!(
                md,
                "| {}: {} | {portal} | {} of {} | {} | {} | {} | {} |",
                card.file,
                layout.name,
                edited.iter().filter(|f| f.editable).count(),
                edited.len(),
                list(why),
                if allowed { "shown" } else { "none" },
                if allowed {
                    format!(
                        "{} of {}",
                        edited
                            .iter()
                            .filter(|f| f.creation_row.as_ref().is_some_and(|r| r.editable))
                            .count(),
                        edited.len()
                    )
                } else {
                    "-".to_owned()
                },
                list(why_new),
            );
        }
    }

    let _ = writeln!(
        md,
        "\n## Browse: what Browse does not draw or open as FileMaker does\n"
    );
    let mut gaps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut gap_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (card, layout) in &layouts {
        for (gap, n) in &layout.browse {
            gaps.entry(gap.to_string())
                .or_default()
                .insert(format!("{}: {}", card.file, layout.name));
            *gap_counts.entry(gap.to_string()).or_default() += n;
        }
    }
    let _ = writeln!(md, "| What | Layouts | Objects |\n|---|---:|---:|");
    for (gap, which) in ranked(gaps) {
        let _ = writeln!(md, "| {gap} | {} | {} |", which.len(), gap_counts[&gap]);
    }

    let _ = writeln!(md, "\n## Calculations: functions with no implementation\n");
    let _ = writeln!(
        md,
        "| Function | Formulas' places | Where |\n|---|---:|---|"
    );
    let mut missing_functions: Vec<_> = missing_functions
        .into_iter()
        .map(|(name, (_, places))| (name.to_string(), places.clone()))
        .collect();
    missing_functions.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
    for (name, places) in missing_functions {
        let _ = writeln!(md, "| {name} | {} | {} |", places.len(), list(&places, 4));
    }

    let _ = writeln!(md, "\n## Per file\n");
    let _ = writeln!(
        md,
        "| File | Opens | Writable tables | Field objects editable (of those FileMaker edits) | Steps error 3 | Layouts accepted for output |\n|---|---|---:|---:|---:|---:|"
    );
    for card in cards {
        let fields: Vec<_> = card
            .layouts
            .iter()
            .flat_map(|l| &l.fields)
            .filter(|f| f.filemaker_edits)
            .collect();
        let _ = writeln!(
            md,
            "| {} | {} | {} of {} | {} of {} | {} of {} | {} of {} |",
            card.file,
            match (&card.open.opened, &card.open.error) {
                (true, _) => "yes".to_owned(),
                (false, Some(error)) => format!("no: {error}"),
                (false, None) => "no".to_owned(),
            },
            card.tables.iter().filter(|t| t.writable).count(),
            card.tables.len(),
            fields.iter().filter(|f| f.editable).count(),
            fields.len(),
            card.steps
                .iter()
                .filter(|s| s.status == "error3" || s.status == "unknown")
                .count(),
            card.steps.len(),
            card.layouts.iter().filter(|l| l.report.accepted).count(),
            card.layouts.len(),
        );
    }
    md
}

/// Up to `n` names, then how many more.
fn list(names: &BTreeSet<String>, n: usize) -> String {
    let mut shown: Vec<&str> = names.iter().take(n).map(String::as_str).collect();
    let more = names.len().saturating_sub(n);
    let more = format!("and {more} more");
    if names.len() > n {
        shown.push(&more);
    }
    shown.join(", ")
}
