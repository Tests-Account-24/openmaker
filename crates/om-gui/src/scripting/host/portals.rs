//! Portals in the desktop window (script-steps.md: Go to Portal Row 99, Go
//! to Object 145, Delete Portal Row 104; the Claris pages of those steps;
//! script-runtime.md "Implementation notes (desktop client)", Portals).
//!
//! A portal (`ObjectKind::Portal`, layout-model.md 5.3) shows the records
//! of its table occurrence related to the current record, in the
//! relationship's order (file-metadata.md 4.3); a portal of the layout's
//! own occurrence shows the found set. As FileMaker Server's engine
//! answered (script-runtime.md 13.24, battery s35-portals):
//!
//! - after the related records comes the empty creation row when the
//!   relationship allows creating records and the portal scrolls (portal
//!   option `0x1`); a portal that does not scroll reaches only its visible
//!   rows;
//! - the window keeps the active row ([`PortalRow`]; row 0 when the portal
//!   itself is active): Go to Portal Row, Go to Object and Go to Field set
//!   it, Go to Record keeps a related row's number or follows the current
//!   record in a found-set portal, Commit Records and leaving the layout
//!   clear it;
//! - a field step into the portal's occurrence writes the active row's
//!   record, the creation row a new record; Delete Portal Row deletes the
//!   row's record; both belong to the current record and are committed
//!   (or reverted) with it.
//!
//! A portal that sorts its own rows or filters them (`ObjectCalcs`
//! `portal_sort` with portal option `0x8`, `portal_filter`) numbers them as
//! Browse shows them (#192, [`WorkerHost::order_rows`]), and a row a step
//! moves to keeps its record from then on ([`Portal::own_order`]). Only a
//! sort or filter that does not decode leaves the order unknown: a read
//! through the active row then fails (3), and a step that writes, deletes
//! or goes to its record is refused (3; the error alert says why) rather
//! than reach another record. The creation row is the exception for reads
//! where that order cannot move it ([`WorkerHost::fixed_creation_row`]):
//! a step that chose it there reads it empty, as a click on it does.
//!
//! A click in a portal row (a button there, `Start::Button`) brings the
//! row's record from the window, which drew the rows in the portal's own
//! order ([`WorkerHost::enter_clicked_row`]). That row is active, without
//! a field, before the button's parameter and step: found again by its
//! record among the portal's rows (a row of the relationship's order is
//! numbered where the record is now), never by its old number. In a
//! portal of any order the record itself is the active row's while it stays
//! one of the portal's related records (otherwise steps refuse): related
//! fields read it, Set Field writes it, Delete Portal Row deletes it and
//! Go to Related Record starts from it. Moving the active row forgets
//! that identity, as before.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use om_data::calc::eval::{CalcHost, Context, FieldId, NumericAggregate};
use om_data::calc::Value;
use om_data::formula::Expr;
use om_data::host::session::selector;
use om_data::host::{CalcNeed, CalcSchema, FieldClass, Hop, VALUE_SEPARATORS};
use om_data::meta::{relation_option, JoinOp};
use om_data::rules::{
    related_number_self, stores_record_number, RecordNumber, RelatedNumberSelf,
    COPIED_UUID_KEY_VALIDATION,
};
use om_data::runtime::{ErrorCode, FieldRef, HostError, HostResult, RecordMove};
use om_data::specs::SortSpec;
use om_layout::ObjectKind;

use super::super::window::{Cells, PreparedDraft, RelatedDraft, RelatedSelfPreview};
use super::super::PortalRow;
use super::writes::{cell_of, Assignment};
use super::{data_error, note_failure, Act, PortalTarget, WorkerHost, BEGUN_RECORD};
use crate::scripting::PortalIdentity as Row;
use crate::worker::{LineParent, LinePreview};

/// Whether the account's set (a related file's own, for its table)
/// limits which records of base table `table` it may view.
pub(super) fn limits_viewing(schema: &CalcSchema, table: u64) -> bool {
    let (access, id) = match schema.table_context(table) {
        None => (schema.authenticated_account.set_access.as_ref(), table),
        Some(file) => (file.account_info.set_access.as_ref(), file.file_id(table)),
    };
    access.is_some_and(|access| !access.views_every_record_id(id))
}

// The measured price has a lookup. Only auto-enter calculations take
// the separate default path here (script-runtime.md 13.24).
pub(super) fn plain_number(schema: &CalcSchema, related: u64, field: u64) -> bool {
    schema.field(related, field).is_some_and(|f| {
        f.class == FieldClass::Data
            && f.value_type == om_data::calc::ValueType::Number
            && f.auto_enter.is_none()
            && f.repetitions == 1
            && !f.global
    })
}

/// The relationship checks are shared, but the field rules differ.
enum DraftUse {
    Number,
    List,
    InsertOnExistingRow,
    Editor,
}

enum LineRead<'a> {
    Script,
    Total,
    /// A script update uses the worker's parent. A field exit in the
    /// window supplies the parent the user is editing instead.
    Display(Option<&'a LineParent>),
}

/// Match a pending related row against the same key as the saved rows.
#[derive(PartialEq, Eq)]
struct AggregateKey {
    table: u64,
    field: u64,
    value: om_data::calc::Text,
}

/// A script flushes after each step. Keep only the last window's
/// displayed calculations, separate from script reads and totals.
pub(crate) struct LinePreviews {
    schema: Arc<CalcSchema>,
    render: Arc<om_data::RenderLayout>,
    window: u32,
    record: u64,
    generation: u64,
    privileges: Option<String>,
    keys: BTreeMap<u64, AggregateKey>,
    lines: Vec<Option<Box<SavedLine>>>,
}

struct SavedLine {
    /// Includes the draft key and the saved and typed inputs. The
    /// display itself is output, so it is empty in both operands.
    input: RelatedDraft,
    saving: bool,
    display: BTreeMap<u64, String>,
}

impl AggregateKey {
    fn matches(&self, draft: &RelatedDraft) -> bool {
        if draft.table != self.table {
            return false;
        }
        // For a saved match the provider already checked the key.
        if draft.record.is_some() {
            return !draft.cells.contains_key(&self.field);
        }
        // Set Field copies the key. An editor may defer it to match_begun_records.
        if draft.matched || draft.cells.contains_key(&self.field) {
            return draft.cells.get(&self.field).and_then(|v| v.as_deref())
                == Some(self.value.as_str());
        }
        draft.begun.is_some()
    }
}

/// A portal on the window's layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Portal {
    pub object: u64,
    pub occurrence: u64,
    /// "Allow vertical scrolling" (portal option `0x1`); without it only
    /// the visible rows are reached.
    pub scrolls: bool,
    /// "Place row for new record at top" in a portal that does not scroll
    /// (portal option `0x400`, layout-model.md 5.3.2): the rows without a
    /// record come first, as Browse draws them.
    pub new_row_top: bool,
    pub visible: u64,
    /// The records before its initial row (portal option `5`), which
    /// Browse does not draw; its drawn rows are numbered from there.
    pub first: usize,
    /// The portal sorts or filters its own rows by a definition that does
    /// not read, so which record a row shows is not known here (see the
    /// module documentation).
    pub ordered: bool,
    /// It sorts (`0x8`) or filters its rows by a definition that reads: a
    /// row a step moves to is that row's record from then on, as a clicked
    /// row is, so that a step's own change of the record does not move the
    /// row to another record (#192).
    pub own_order: bool,
    /// It filters them.
    pub filtered: bool,
}

/// Where a related field's write goes.
#[derive(Clone, Copy)]
pub(super) enum Target {
    Record(u64),
    Draft(usize),
    Create,
}

/// The field object and the draft that will hold the inserted cell.
/// Resolve them together so a reused draft keeps its accepted version.
pub(super) struct InsertEditor {
    pub object: u64,
    pub target: Target,
    pub index: usize,
}

struct CreationMatch {
    cells: Cells,
    parent: Option<(u64, u64)>,
}

/// Set Field into a related field that has no related record, through a
/// relationship that does not allow creating one (s35: 101).
const NO_RELATED_RECORD: ErrorCode = ErrorCode::RECORD_MISSING;
/// "Relationship is missing" (no path from the window's occurrence).
const RELATIONSHIP_MISSING: ErrorCode = ErrorCode(103);
/// "One or more required related records are not available": Set Field
/// two relationships away with no record between and no creation through
/// the relationship to it (s49).
const BETWEEN_MISSING: ErrorCode = ErrorCode(415);
/// "Layout object is missing" (Go to Object by a name no object has).
const OBJECT_MISSING: ErrorCode = ErrorCode(116);
/// The portal scrolls (`PortalLayoutObject.flags`, s35 `-word0`/`-word1`).
const PORTAL_SCROLLS: i32 = 0x1;
/// "Place row for new record at top" (FileMaker Pro 26.1).
const PORTAL_NEW_ROW_TOP: i32 = 0x400;
/// The portal sorts its rows by its stored sort order (`portalFlags`
/// `0x8`): a stored order alone does not sort them, as in Browse.
const PORTAL_SORTS: i32 = 0x8;

/// Auto-entry a parent's edit can change a data field by: a creation or
/// modification value (`0x1`), a calculation (`0x8`) or a lookup (`0x400`,
/// schema-path.md 5.5).
const DERIVED_ENTRY: u32 = 0x1 | 0x8 | 0x400;

/// Why a step on the active row of a portal that sorts or filters its
/// rows was refused (the error alert's detail).
const ORDER_UNKNOWN: &str = "The portal sorts or filters its rows, whose order this \
                             window does not know yet: the step would reach another record.";

fn portal(object: &om_layout::LayoutObject) -> Option<Portal> {
    let def = object.portal.as_ref()?;
    let calcs = &object.calcs;
    // The rows are numbered as Browse shows them (`portal_rows`): only a
    // sort or filter that does not read leaves their order unknown here.
    let unread_sort = def.flags & PORTAL_SORTS != 0
        && calcs
            .portal_sort
            .as_deref()
            .is_some_and(|bytes| SortSpec::decode(bytes).is_none());
    let unread_filter = calcs.undecodable.contains(&om_layout::calcs::PORTAL_FILTER);
    let sorts = def.flags & PORTAL_SORTS != 0
        && calcs
            .portal_sort
            .as_deref()
            .and_then(SortSpec::decode)
            .is_some_and(|spec| !spec.fields.is_empty());
    Some(Portal {
        object: object.id,
        occurrence: om_layout::occurrence_id(def.table_alias_key)?,
        scrolls: def.flags & PORTAL_SCROLLS != 0,
        new_row_top: def.flags & PORTAL_NEW_ROW_TOP != 0 && def.flags & PORTAL_SCROLLS == 0,
        visible: (def.num_rows.max(1.0) as u64).max(1),
        first: usize::try_from(def.initial_row.saturating_sub(1)).unwrap_or(0),
        ordered: unread_sort || unread_filter,
        own_order: sorts || calcs.portal_filter.is_some(),
        filtered: calcs.portal_filter.is_some() || unread_filter,
    })
}

/// Why a click in a portal row ran nothing: the row is not the portal's
/// any more.
const ROW_GONE: &str = "The portal row whose button was clicked is no longer in the portal; \
                        the button did not run.";

impl super::Held {
    /// An exit trigger can start or commit a draft while the move waits.
    /// Only rebind a target belonging to this window and parent.
    fn held_row(&mut self, window: u32, owner: Option<(u32, i64)>) -> Option<&mut PortalRow> {
        match &mut self.act {
            Act::Portal {
                target: PortalTarget::Bound(parent),
                row: Some(row),
                ..
            } if self.window == window && Some(*parent) == owner => Some(row),
            _ => None,
        }
    }
}

impl WorkerHost<'_> {
    /// The root and child lists give the stacking order. Definitions
    /// can be stored in a different order (script-runtime.md 13.24).
    fn first_portal(&mut self) -> Option<Portal> {
        let layout = self.s.file.window.state.layout?;
        let render = self.render(layout)?;
        om_data::host::layout_objects::objects_in_order(&render.layout)
            .into_iter()
            .filter(|o| o.kind() == ObjectKind::Portal)
            .find_map(portal)
    }

    /// The portal that contains layout object `object` (its parent chain).
    pub(super) fn portal_of(&mut self, object: u64) -> Option<Portal> {
        let layout = self.s.file.window.state.layout?;
        let render = self.render(layout)?;
        let objects = &render.layout.objects;
        let mut at = objects.get(object)?.parent;
        while let Some(id) = at {
            let parent = objects.get(id)?;
            if parent.kind() == ObjectKind::Portal {
                return portal(parent);
            }
            at = parent.parent;
        }
        None
    }

    /// Resolve the selected row and its Number editor together
    /// (Insert Calculated Result and Insert Text, script-runtime.md 13.24).
    pub(super) fn insert_editor(&mut self, field: FieldRef) -> Option<InsertEditor> {
        let row = self.s.file.window.state.portal?;
        // In an order that does not read, a creation row a step chose is
        // written as Set Field writes it there: refused (3).
        if row.identity == Some(Row::Creation)
            && !row.uses_identity()
            && self.portal_by_id(row.object).is_some_and(|p| p.ordered)
        {
            return None;
        }
        let file = &self.s.file;
        let state = &file.window.state;
        let layout = state.layout?;
        if row.occurrence != field.occurrence
            || row.row == 0
            || (row.field.is_some() && !matches!(row.identity, Some(Row::New(_))))
            || state.focus.is_some()
            || field.repetition > 1
        {
            return None;
        }
        let identity = row.identity?;
        let key = self.aggregate_key(
            file.occurrence?,
            u64::try_from(state.record?).ok()?,
            field.occurrence,
            field.field,
            match identity {
                Row::Record(_) | Row::New(_) => DraftUse::InsertOnExistingRow,
                Row::Creation => DraftUse::Number,
            },
        )?;
        let access = self.schema()?.authenticated_account.set_access.as_ref()?;
        if !access.modifies_field_id(key.table, field.field) {
            return None;
        }
        let drafts = &state.uncommitted.related;
        let mut index = drafts.len();
        let target = match identity {
            Row::Creation
                if access.can_create_in_table(key.table)
                    && access.modifies_field_id(key.table, key.field) =>
            {
                Target::Create
            }
            // Replacing an assignment on a line the user began is another
            // entry in that editor, with the same pending match and key.
            // So is another insert into the field an insert began a line
            // with on the creation row (script-runtime.md 13.24, #2017),
            // whether or not the window has shown that line yet. Only that
            // field: the window marks every cell the user edits as typed.
            Row::New(id)
                if access.can_create_in_table(key.table)
                    && access.modifies_field_id(key.table, key.field) =>
            {
                index = state.uncommitted.draft_index(id)?;
                let draft = drafts.get(index)?;
                let assigned = draft.begun.is_some()
                    && draft.assigned_inputs.contains_key(&field.field)
                    && draft
                        .first_totals
                        .get(&field.field)
                        .is_some_and(|t| t.assigned);
                if draft.deleted
                    || draft.record.is_some()
                    || draft.prepared.is_some()
                    || draft.occurrence != field.occurrence
                    || !key.matches(draft)
                    || !draft.typed.contains(&field.field)
                    || !(assigned
                        || draft
                            .inserted_line
                            .is_some_and(|line| line.field == field.field))
                {
                    return None;
                }
                Target::Draft(index)
            }
            // A prior Set Field can supply a different Number on the
            // same line. Preserve its draft, key and accepted version.
            // Set Field's nonempty assignment to this same plain Number is
            // the editor's baseline for the insert, which FileMaker Pro
            // 26.1.1 accepted (13.24). A default there is unmeasured. So
            // is a clear: Average could then need the clear's Sum reading
            // with the entry's Count, which a saved row's single
            // contribution cannot give
            // ([#1869](https://github.com/OpenMaker-Dev/openmaker/issues/1869)).
            Row::Record(id) if access.edits_every_record_id(key.table) => {
                if let Some((i, draft)) = drafts
                    .iter()
                    .enumerate()
                    .find(|(_, d)| d.table == key.table && d.record == Some(id))
                {
                    index = i;
                    if draft.deleted
                        || draft.occurrence != field.occurrence
                        || !key.matches(draft)
                        || !draft.typed.is_empty()
                        || !draft.saved.is_empty()
                        || !draft.inserted.is_empty()
                        || draft.related_self.is_some()
                        || draft.cells.len() != 1
                    {
                        return None;
                    }
                    let prior = *draft.cells.keys().next()?;
                    let input = self.schema()?.field(field.occurrence, prior)?;
                    let same = prior == field.field;
                    let assigned = draft.cells.get(&prior);
                    if input.class != FieldClass::Data
                        || input.global
                        || input.repetitions != 1
                        || input.value_type != om_data::calc::ValueType::Number
                        || input.validation_options != 0
                        || (input.auto_enter.is_some()
                            && (same || !om_data::rules::named_number_default(input)))
                        || (same
                            && (draft.assigned_inputs.get(&prior) != assigned
                                || assigned
                                    .and_then(Option::as_deref)
                                    .is_none_or(str::is_empty)))
                        || !access.modifies_field_id(key.table, prior)
                    {
                        return None;
                    }
                }
                Target::Record(id)
            }
            _ => return None,
        };
        let portal = self.portal_by_id(row.object)?;
        if portal.occurrence != field.occurrence
            || portal.ordered
            || portal.own_order
            || self.row_of(&portal, row.row).ok()?? != identity
        {
            return None;
        }
        let fields = self.portal_fields(row.object);
        let render = self.render(layout)?;
        let mut matching = fields.into_iter().filter(|&id| {
            render
                .layout
                .objects
                .get(id)
                .and_then(|o| o.field_spec())
                .is_some_and(|spec| {
                    om_layout::occurrence_id(spec.table_key) == Some(field.occurrence)
                        && spec.field_id() == Some(field.field)
                })
        });
        let object = matching.next()?;
        matching.next().is_none().then_some(InsertEditor {
            object,
            target,
            index,
        })
    }

    /// The field objects inside `portal`, top to bottom and left to right:
    /// the first one is the field Go to Portal Row enters.
    fn portal_fields(&mut self, portal: u64) -> Vec<u64> {
        let Some(layout) = self.s.file.window.state.layout else {
            return Vec::new();
        };
        let Some(render) = self.render(layout) else {
            return Vec::new();
        };
        let mut fields: Vec<(f64, f64, u64)> = render
            .layout
            .objects
            .objects
            .iter()
            .filter(|o| o.field_spec().is_some())
            .filter(|o| {
                let mut at = o.parent;
                while let Some(id) = at {
                    if id == portal {
                        return true;
                    }
                    at = render.layout.objects.get(id).and_then(|p| p.parent);
                }
                false
            })
            .filter_map(|o| {
                let bounds = render.layout.absolute_bounds(o.id)?;
                Some((bounds.top, bounds.left, o.id))
            })
            .collect();
        fields.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        });
        fields.into_iter().map(|(_, _, id)| id).collect()
    }

    /// The portal (object) of an active row.
    pub(super) fn portal_by_id(&mut self, object: u64) -> Option<Portal> {
        let layout = self.s.file.window.state.layout?;
        let render = self.render(layout)?;
        render
            .layout
            .objects
            .get(object)
            .filter(|o| o.kind() == ObjectKind::Portal)
            .and_then(portal)
    }

    /// The rows of `portal` for the current record, as Browse draws them
    /// (`document::portals::paint_rows`): the related records from the
    /// portal's initial row on, in the relationship's order (without those
    /// a script deleted), the records a script is creating through it, and
    /// the creation row when the relationship allows creating records and
    /// the portal scrolls; a portal that does not scroll has its visible
    /// rows at most, those without a record first when it places the new
    /// record's row at the top. A portal of the layout's own occurrence
    /// shows the found set.
    pub(super) fn portal_rows(&mut self, portal: &Portal) -> Result<Vec<Row>, HostError> {
        Ok(self.numbered_rows(portal)?.1)
    }

    /// [`Self::portal_rows`], numbered after the positions before the
    /// portal's initial row, whether or not records fill them, as Browse
    /// numbers them: the first number less one, and the rows. No step
    /// reaches a number before the initial row [I: whether FileMaker lets
    /// a step reach a record before the initial row, and how it numbers a
    /// row drawn at the top, are unmeasured].
    fn numbered_rows(&mut self, portal: &Portal) -> Result<(u64, Vec<Row>), HostError> {
        let occurrence = portal.occurrence;
        let current = self.s.file.occurrence;
        if Some(occurrence) == current {
            let (window, provider) = self.wp();
            let ids = window.found_ids(provider).map_err(data_error)?;
            let rows = ids
                .into_iter()
                .filter_map(|id| u64::try_from(id).ok())
                .map(Row::Record)
                .collect();
            return Ok((0, rows));
        }
        let offset = u64::try_from(portal.first).unwrap_or(u64::MAX);
        let Some(related) = self.related_rows(occurrence)? else {
            return Ok((offset, Vec::new()));
        };
        let related = self.order_rows(portal, related)?;
        let rows = self.related_display_rows(portal, related.into_iter().skip(portal.first));
        Ok((offset, rows))
    }

    /// The displayed rows after the initial-row offset has been applied
    /// to the saved records.
    fn related_display_rows(
        &mut self,
        portal: &Portal,
        records: impl Iterator<Item = u64>,
    ) -> Vec<Row> {
        let occurrence = portal.occurrence;
        let records = records.map(Row::Record);
        let begun: Vec<Row> = self
            .s
            .file
            .window
            .state
            .uncommitted
            .related
            .iter()
            .filter(|d| d.occurrence == occurrence && d.record.is_none())
            .map(|d| Row::New(d.key))
            .collect();
        if portal.scrolls {
            let mut rows: Vec<_> = records.collect();
            rows.extend(begun);
            if self.creation_allowed(occurrence) {
                rows.push(Row::Creation);
            }
            return rows;
        }
        let mut rows = Vec::new();
        if portal.new_row_top {
            // The rows without a record first, the creation row among
            // them, where Browse draws and numbers them.
            rows.extend(begun);
            if self.creation_allowed(occurrence) {
                rows.push(Row::Creation);
            }
            rows.extend(records);
        } else {
            rows.extend(records);
            rows.extend(begun);
        }
        rows.truncate(usize::try_from(portal.visible).unwrap_or(usize::MAX));
        rows
    }

    /// `records`, the related records `portal` shows in the relationship's
    /// order, in the order and with the filter Browse shows them (#192;
    /// `calc.rs` `portal_records`): its stored sort order when the portal
    /// sorts by it (`0x8`), then its filter, evaluated on each record's
    /// row (numbered from 1 in that order) in the window's record's
    /// context. A sort that cannot be read refuses the step (3) rather than
    /// numbering the rows in another order.
    fn order_rows(&mut self, portal: &Portal, records: Vec<u64>) -> HostResult<Vec<u64>> {
        let Some(layout) = self.s.file.window.state.layout else {
            return Ok(records);
        };
        let Some(object) = self
            .render(layout)
            .and_then(|render| render.layout.objects.get(portal.object).cloned())
        else {
            return Ok(records);
        };
        let sorts = object
            .portal
            .as_ref()
            .is_some_and(|def| def.flags & PORTAL_SORTS != 0);
        let sort = object
            .calcs
            .portal_sort
            .as_deref()
            .filter(|_| sorts)
            .and_then(SortSpec::decode)
            .filter(|spec| !spec.fields.is_empty());
        let mut records = records;
        if let Some(sort) = sort {
            let schema = self.schema().cloned().ok_or(HostError::Unsupported)?;
            if !portal.filtered
                && self.s.file.occurrence.is_some_and(|parent| {
                    crate::calc::disconnected_portal_sort(&schema, parent, portal.occurrence, &sort)
                })
            {
                return Ok(records);
            }
            let sorted = self.file(|f| {
                om_data::host::sort_records(
                    f.source,
                    &schema,
                    portal.occurrence,
                    records.clone(),
                    &sort,
                    &f.cx(),
                )
            });
            records = match sorted {
                Some(Ok(sorted)) => sorted,
                _ => {
                    note_failure(ORDER_UNKNOWN.into());
                    return Err(ErrorCode::UNAVAILABLE.into());
                }
            };
        }
        if let Some(filter) = &object.calcs.portal_filter {
            let (Some(occurrence), Some(parent)) = (self.s.file.occurrence, {
                let (window, provider) = self.wp();
                window.record_id(provider).map_err(data_error)?
            }) else {
                return Ok(records);
            };
            let parent = u64::try_from(parent).map_err(|_| ErrorCode::RECORD_MISSING)?;
            // The filter reads the script's variables but sets none of them,
            // as Browse evaluates it over copies.
            let variables = self.s.file.variables.clone();
            let mut shown = Vec::with_capacity(records.len());
            for (index, record) in records.iter().enumerate() {
                let context = Context::record(occurrence, parent)
                    .with_portal(portal.occurrence, *record)
                    .with_portal_row_number(index as u64 + 1);
                if om_data::host::layout::holds(self, filter, &context) {
                    shown.push(*record);
                }
            }
            self.s.file.variables = variables;
            records = shown;
        }
        Ok(records)
    }

    /// The records of `occurrence` related to the window's record, in the
    /// relationship's order, without those a script deleted or the
    /// account's set may not view; `None` without a record.
    fn related_rows(&mut self, occurrence: u64) -> Result<Option<Vec<u64>>, HostError> {
        let Some(current) = self.s.file.occurrence else {
            return Ok(None);
        };
        let record = {
            let (window, provider) = self.wp();
            window.record_id(provider).map_err(data_error)?
        };
        let Some(record) = record.and_then(|r| u64::try_from(r).ok()) else {
            return Ok(None);
        };
        let related = self
            .file(|f| f.related_records(current, record, occurrence))
            .unwrap_or(Ok(Vec::new()))
            .map_err(|_| HostError::Error(RELATIONSHIP_MISSING))?;
        let table = self
            .schema()
            .and_then(|s| s.table_of(occurrence))
            .map(|t| t.id);
        // A record the account's set may not view is left out, as the
        // window's portal leaves it out (#695): row numbers follow the rows
        // listed [I]. The provider marks such a record when it reads it, so
        // under a set that limits viewing the table, every candidate is
        // read first; a row is never counted, gone to or deleted on a
        // guess. A read that fails fails the step.
        if let Some(table) = table.filter(|table| self.limits_viewing(*table)) {
            let missing: Vec<CalcNeed> = {
                let cache = self.s.file.cache.borrow();
                related
                    .iter()
                    .filter(|record| !cache.records.contains_key(&(table, **record)))
                    .map(|&record| CalcNeed::Record { table, record })
                    .collect()
            };
            if !missing.is_empty() {
                let data = self
                    .provider
                    .borrow_mut()
                    .calc_data(&missing)
                    .map_err(data_error)?;
                self.s.file.cache.borrow_mut().merge(data);
            }
        }
        let open = &self.s.file.window.state.uncommitted;
        let cache = self.s.file.cache.borrow();
        let withheld = |table: u64, record: u64| {
            cache
                .records
                .get(&(table, record))
                .and_then(|values| values.as_deref())
                .is_some_and(|values| values.no_access)
        };
        Ok(Some(
            related
                .into_iter()
                .filter(|r| {
                    !table.is_some_and(|table| open.deletes(table, *r) || withheld(table, *r))
                })
                .collect(),
        ))
    }

    fn limits_viewing(&self, table: u64) -> bool {
        self.schema()
            .is_some_and(|schema| limits_viewing(schema, table))
    }

    /// A click on a button in row `clicked` of a portal (the window's row,
    /// its identity the row's related record): that row becomes the active
    /// row, without a field, before the button's parameter and step, at
    /// the record's row in a portal of the relationship's order, at the
    /// window's row in one that sorts or filters its rows. A row whose
    /// record is not the portal's any more, a portal no longer on the
    /// layout and a portal of the layout's own occurrence are refused
    /// before anything runs (the error alert's text).
    pub(crate) fn enter_clicked_row(&mut self, clicked: PortalRow) -> Result<(), String> {
        if self.s.file.window.state.mode != om_data::runtime::Mode::Browse {
            return Err(ROW_GONE.into());
        }
        if clicked.row == 0 {
            return Err(ROW_GONE.into());
        }
        let Some(portal) = self
            .portal_by_id(clicked.object)
            .filter(|p| p.occurrence == clicked.occurrence)
        else {
            return Err(ROW_GONE.into());
        };
        if Some(portal.occurrence) == self.s.file.occurrence {
            return Err(
                "Buttons in a portal of the layout's own table occurrence are not \
                        supported yet; the button did not run."
                    .into(),
            );
        }
        let refused = |error: HostError| format!("{ROW_GONE} ({error:?})");
        let Some(Row::Record(record)) = clicked.identity else {
            // A row without a record: the creation row, or a record being
            // created through the portal, still one of the portal's rows.
            // It is active by that identity, which the window's row number
            // (in the portal's own order and filter) does not change.
            let row = match clicked.identity {
                Some(row @ (Row::New(_) | Row::Creation))
                    if self.number_of(&portal, row).map_err(refused)?.is_some() =>
                {
                    row
                }
                _ => return Err(ROW_GONE.into()),
            };
            let state = &mut self.s.file.window.state;
            state.focus = None;
            state.object = None;
            state.typing = None;
            state.selection = None;
            state.select = false;
            state.portal = Some(PortalRow {
                object: portal.object,
                occurrence: portal.occurrence,
                row: clicked.row,
                identity: Some(row),
                binding: crate::scripting::PortalBinding::Identity,
                field: clicked.field,
                repetition: 1,
            });
            self.s.file.window.row_record = None;
            self.s.file.window.touch();
            return Ok(());
        };
        let row = if portal.ordered {
            let related = self.related_rows(portal.occurrence).map_err(refused)?;
            if !related.unwrap_or_default().contains(&record) {
                return Err(ROW_GONE.into());
            }
            clicked.row
        } else {
            let Some(number) = self
                .number_of(&portal, Row::Record(record))
                .map_err(refused)?
            else {
                return Err(ROW_GONE.into());
            };
            number
        };
        let state = &mut self.s.file.window.state;
        state.focus = None;
        state.object = None;
        state.typing = None;
        state.selection = None;
        state.select = false;
        state.portal = Some(PortalRow {
            object: portal.object,
            occurrence: portal.occurrence,
            row,
            identity: Some(Row::Record(record)),
            binding: crate::scripting::PortalBinding::Identity,
            field: clicked.field,
            repetition: 1,
        });
        self.s.file.window.row_record = None;
        self.s.file.window.touch();
        Ok(())
    }

    /// A clicked row retains its record in every portal order. If it leaves
    /// the relationship, refuse instead of falling back to the old position.
    fn clicked_record(&mut self, portal: &Portal) -> Result<Option<u64>, HostError> {
        let Some(row) = self
            .s
            .file
            .window
            .state
            .portal
            .filter(|r| r.object == portal.object && r.row > 0 && r.uses_identity())
        else {
            return Ok(None);
        };
        let record = match row.identity {
            Some(Row::Record(record)) => record,
            // A clicked row without a record ([`Self::clicked_unsaved`]).
            Some(Row::New(_) | Row::Creation) => return Ok(None),
            // Refresh could not resolve the order. Let check_order
            // refuse the step (3) just as it does for a direct write.
            None if portal.ordered => return Ok(None),
            None => return Err(ErrorCode::RECORD_MISSING.into()),
        };
        if !self
            .related_rows(portal.occurrence)?
            .unwrap_or_default()
            .contains(&record)
        {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        Ok(Some(record))
    }

    /// The clicked row of `portal` that has no record, the creation row
    /// or a record being created ([`Self::enter_clicked_row`]): steps reach
    /// it by that identity in a portal of any order.
    fn clicked_unsaved(&self, portal: &Portal) -> Option<Row> {
        self.s
            .file
            .window
            .state
            .portal
            .filter(|r| r.object == portal.object && r.row > 0 && r.uses_identity())
            .and_then(|r| r.identity)
            .filter(|row| matches!(row, Row::New(_) | Row::Creation))
    }

    /// The number (from 1) of the row of `portal` showing `identity`, if it
    /// still shows it where a step reaches it (not before its initial row).
    pub(super) fn number_of(&mut self, portal: &Portal, identity: Row) -> HostResult<Option<u64>> {
        let (offset, rows) = self.numbered_rows(portal)?;
        Ok(rows
            .iter()
            .position(|row| *row == identity)
            .map(|i| offset.saturating_add(i as u64 + 1)))
    }

    /// The row `row` (from 1) of `portal`.
    pub(super) fn row_of(&mut self, portal: &Portal, row: u64) -> Result<Option<Row>, HostError> {
        let (offset, rows) = self.numbered_rows(portal)?;
        Ok(row
            .checked_sub(offset.saturating_add(1))
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| rows.get(i).copied()))
    }

    /// A peer can move a draft or the blank row just as it can move a
    /// saved record. Refuse the operation with 101 if the old
    /// number no longer identifies the selected row.
    fn checked_position(&mut self, portal: &Portal, active: PortalRow) -> HostResult<Row> {
        self.row_of(portal, active.row)?
            .filter(|row| Some(*row) == active.identity)
            .ok_or(HostError::Error(ErrorCode::RECORD_MISSING))
    }

    /// The number of the creation row of a portal whose order does not read
    /// ([`Portal::ordered`]), when that order cannot move it. In a portal
    /// that scrolls the creation row follows the saved rows and the records
    /// being created; in one that does not it comes before the saved rows
    /// or not at all. So only how many saved rows show can move it. An
    /// unread sort leaves that count alone. A filter, readable or not, can
    /// change it unless no related record is left past the initial row:
    /// even a readable filter can read the row's number (`Get (
    /// RecordNumber )`), which follows the sort.
    pub(super) fn fixed_creation_row(&mut self, portal: &Portal) -> HostResult<Option<u64>> {
        if Some(portal.occurrence) == self.s.file.occurrence {
            return Ok(None);
        }
        if portal.scrolls
            && portal.filtered
            && !self
                .related_rows(portal.occurrence)?
                .is_none_or(|rows| rows.len() <= portal.first)
        {
            return Ok(None);
        }
        self.number_of(portal, Row::Creation)
    }

    /// A step that writes, deletes or goes to the record of `portal`'s
    /// active row is refused (3) when the portal sorts or filters its
    /// rows, whose order is not known here.
    fn check_order(&mut self, portal: &Portal) -> HostResult {
        if portal.ordered {
            note_failure(ORDER_UNKNOWN.into());
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        Ok(())
    }

    /// The active row of a portal of `occurrence`, if any, and its portal.
    fn active_row(&mut self, occurrence: u64) -> Option<(Portal, PortalRow)> {
        let active = self
            .s
            .file
            .window
            .state
            .portal
            .filter(|r| r.occurrence == occurrence && r.row > 0)?;
        Some((self.portal_by_id(active.object)?, active))
    }

    /// [`Self::check_order`] for the active row of a portal of
    /// `occurrence` (Go to Related Record): a clicked row's record passes,
    /// and another row's when the portal's order is known.
    pub(super) fn check_row_order(&mut self, occurrence: u64) -> HostResult {
        match self
            .s
            .file
            .window
            .state
            .portal
            .filter(|row| row.occurrence == occurrence)
            .and_then(|row| self.portal_by_id(row.object))
        {
            Some(portal) => {
                if self.clicked_record(&portal)?.is_some() {
                    Ok(())
                } else {
                    self.check_order(&portal)
                }
            }
            None => Ok(()),
        }
    }

    /// The saved filter matches for Go to Related Record with "Show
    /// only related records" (#192). The initial row limits navigation
    /// into the portal, but earlier matches still belong to the found set.
    /// `None` when no filtering portal row of `occurrence` is active.
    pub(super) fn filtered_rows(&mut self, occurrence: u64) -> HostResult<Option<Vec<u64>>> {
        let Some((portal, _)) = self.active_row(occurrence) else {
            return Ok(None);
        };
        if !portal.filtered {
            return Ok(None);
        }
        self.check_order(&portal)?;
        let rows = if Some(occurrence) == self.s.file.occurrence {
            self.portal_rows(&portal)?
        } else {
            let Some(related) = self.related_rows(occurrence)? else {
                return Ok(Some(Vec::new()));
            };
            let related = self.order_rows(&portal, related)?;
            if portal.scrolls {
                return Ok(Some(related));
            }
            // Keep the pre-offset matches and the saved rows in the
            // existing visible-row limit for a non-scrolling portal.
            let mut related = related.into_iter();
            let mut rows: Vec<_> = related
                .by_ref()
                .take(portal.first)
                .map(Row::Record)
                .collect();
            rows.extend(self.related_display_rows(&portal, related));
            rows
        };
        Ok(Some(
            rows.into_iter()
                .filter_map(|row| match row {
                    Row::Record(record) => Some(record),
                    Row::New(_) | Row::Creation => None,
                })
                .collect(),
        ))
    }

    /// Go to Portal Row: the active portal, else the first portal in the
    /// stacking order. `Ok(false)` past the first or last row (Exit after
    /// last: 101). A move to a row the portal does not have is 101 and
    /// changes nothing. In a found-set portal, selecting the current
    /// record leaves edits open. Moving to a different record commits them.
    pub(super) fn go_to_row(&mut self, movement: RecordMove, select: bool) -> HostResult<bool> {
        let active = self.s.file.window.state.portal;
        let portal = active
            .and_then(|r| self.portal_by_id(r.object))
            .or_else(|| self.first_portal())
            .ok_or(HostError::Error(ErrorCode::UNAVAILABLE))?;
        // The rows are numbered from the initial row, the first a step
        // reaches; `rows` is the last one's number.
        let found = Some(portal.occurrence) == self.s.file.occurrence;
        let (first, rows, current, targets) = if found {
            let state = &self.s.file.window.state;
            if state.mode != om_data::runtime::Mode::Browse || state.uncommitted.new {
                return om_data::runtime::Navigation::go_to_record(self, movement, false);
            }
            // Relative moves start at the current record even with no
            // portal active. Read the destination by position below.
            let (window, provider) = self.wp();
            window
                .record_id(provider)
                .map_err(data_error)?
                .ok_or(ErrorCode::RECORD_MISSING)?;
            let count = window.found_count(provider).map_err(data_error)?;
            (1, count, window.state.index.saturating_add(1), Vec::new())
        } else {
            let (offset, targets) = self.numbered_rows(&portal)?;
            let current = active
                .filter(|r| r.object == portal.object)
                .map_or(0, |r| r.row);
            (
                offset.saturating_add(1),
                offset.saturating_add(targets.len() as u64),
                current,
                targets,
            )
        };
        let missing = || Err(HostError::Error(ErrorCode::RECORD_MISSING));
        let row = match movement {
            _ if rows < first => return missing(),
            RecordMove::First => first,
            RecordMove::Last => rows,
            RecordMove::Previous if current <= first => return Ok(false),
            RecordMove::Previous => current - 1,
            RecordMove::Next if current >= rows => return Ok(false),
            RecordMove::Next => (current + 1).max(first),
            RecordMove::Number(n) if n < 1 || (n as u64) < first || n as u64 > rows => {
                return missing()
            }
            RecordMove::Number(n) => n as u64,
        };
        // The step keeps the same field (and repetition) when it changes
        // rows; with none it enters the row's first field; with Select the
        // row itself is active (no field).
        let kept = active.filter(|r| r.object == portal.object && r.field.is_some());
        let (field, repetition) = if select {
            (None, 1)
        } else {
            match kept {
                Some(r) => (r.field, r.repetition),
                None => (self.portal_fields(portal.object).first().copied(), 1),
            }
        };
        // Choose from the same rows we numbered. A trigger may remove
        // this record or draft before the step can enter it.
        let numbered = row
            .checked_sub(first)
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|index| targets.get(index).copied());
        let layout = self
            .s
            .file
            .window
            .state
            .layout
            .ok_or(ErrorCode::RECORD_MISSING)?;
        let identity = if found {
            let (id, _) = self
                .found_row(layout, row)?
                .ok_or(ErrorCode::RECORD_MISSING)?;
            // A peer may have changed the position of the current
            // record. Do not silently turn a selection into a move.
            if (row == current) != (self.s.file.window.state.record == Some(id)) {
                return missing();
            }
            Some(Row::Record(id as u64))
        } else if portal.ordered {
            // Which record a row shows is unknown here, but the creation
            // row can still be where its number says.
            (numbered == Some(Row::Creation) && self.fixed_creation_row(&portal)? == Some(row))
                .then_some(Row::Creation)
        } else {
            Some(numbered.ok_or(ErrorCode::RECORD_MISSING)?)
        };
        // Without Select the active field and repetition stay put (13.24).
        // A peer may have replaced the record at this number during a pause.
        // A field can also be active on a different found-set record.
        if !select
            && (!found || row == current)
            && identity.is_some()
            && kept.is_some_and(|r| {
                r.occurrence == portal.occurrence && r.row == row && r.identity == identity
            })
        {
            // In an order that does not read, the move below binds the
            // creation row by its number, so a write there is refused (3).
            // Keeping the user's click binding would let Set Field create
            // a record through it.
            if !found && portal.ordered {
                if let Some(active) = self.s.file.window.state.portal.as_mut() {
                    active.binding = crate::scripting::PortalBinding::Position;
                }
            }
            return Ok(true);
        }
        let target = PortalRow {
            object: portal.object,
            occurrence: portal.occurrence,
            row,
            identity,
            binding: crate::scripting::PortalBinding::Position,
            field,
            repetition,
        };
        if found {
            let from = self
                .s
                .file
                .window
                .state
                .record
                .ok_or(ErrorCode::RECORD_MISSING)?;
            self.run_act(
                Act::FoundRow {
                    layout,
                    from,
                    row: target,
                    select,
                },
                0,
            )?;
        } else if matches!(identity, Some(Row::Record(_) | Row::New(_))) {
            self.enter_bound_row(target, select)?;
        } else {
            // An explicit move to the blank row still wants the blank
            // row if the trigger starts a draft there.
            self.run_act(
                Act::Portal {
                    target: PortalTarget::Object(layout),
                    row: Some(target),
                    select,
                },
                0,
            )?;
        }
        Ok(true)
    }

    fn found_row(
        &mut self,
        layout: u32,
        row: u64,
    ) -> HostResult<Option<(i64, om_data::RecordPage)>> {
        let index = row.checked_sub(1).ok_or(ErrorCode::RECORD_MISSING)?;
        let page = self
            .p()
            .records_with_calculations(layout, index, 1, &[])
            .map_err(data_error)?;
        let id = page.records.first().map(|r| r.id).filter(|id| *id >= 0);
        Ok(id.map(|id| (id, page)))
    }

    /// Recheck the destination after exit and commit triggers. A new
    /// occupant of the requested position must not receive a later write.
    pub(super) fn move_in_found_set(
        &mut self,
        layout: u32,
        from: i64,
        row: PortalRow,
    ) -> HostResult {
        let state = &self.s.file.window.state;
        if state.mode != om_data::runtime::Mode::Browse
            || state.layout.zip(state.record) != Some((layout, from))
            || self.s.file.occurrence != Some(row.occurrence)
        {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        let Some(Row::Record(id)) = row.identity else {
            return Err(ErrorCode::RECORD_MISSING.into());
        };
        let moving = id != from as u64;
        if moving == (state.index.saturating_add(1) == row.row) {
            // An exit trigger changed the found set under this move.
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        if moving {
            self.commit_window()?;
        }
        let (record, page) = self
            .found_row(layout, row.row)?
            .ok_or(ErrorCode::RECORD_MISSING)?;
        if record as u64 != id {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        if moving {
            let window = &mut self.s.file.window;
            window.go_to(row.row - 1);
            window.accept_current_page(page);
            self.after(om_data::runtime::TriggerEvent::RecordLoad, None);
        }
        Ok(())
    }

    pub(super) fn focus_portal_row(&mut self, row: Option<PortalRow>, select: bool) {
        let state = &mut self.s.file.window.state;
        state.focus = None;
        state.object = None;
        state.typing = None;
        state.selection = None;
        state.select = select;
        state.field_focus = row.is_some_and(|row| row.field.is_some());
        state.portal = row;
        self.s.file.window.touch();
    }

    /// Go to Record keeps the row number in a related portal (s35 A7).
    /// A found-set row follows the current record instead (13.24).
    pub(super) fn keep_row(&mut self, kept: Option<PortalRow>) -> HostResult {
        let Some(mut row) = kept else {
            return Ok(());
        };
        let Some(portal) = self.portal_by_id(row.object) else {
            return Ok(());
        };
        let found = Some(portal.occurrence) == self.s.file.occurrence;
        let target = if row.row == 0 {
            None
        } else if found {
            // Reading the destination can adjust the index when the found
            // set shrank. Take both the ID and the position from the window.
            let (window, provider) = self.wp();
            let id = window
                .record_id(provider)
                .map_err(data_error)?
                .and_then(|id| u64::try_from(id).ok())
                .ok_or(ErrorCode::RECORD_MISSING)?;
            row.row = window.state.index.saturating_add(1);
            Some(Row::Record(id))
        } else {
            Some(
                self.row_of(&portal, row.row)?
                    .ok_or(ErrorCode::RECORD_MISSING)?,
            )
        };
        row.identity = if portal.ordered { None } else { target };
        row.bind_after_move(!found && portal.own_order);
        self.s.file.window.state.portal = Some(row);
        self.s.file.window.touch();
        Ok(())
    }

    /// Go to Object: the layout object named `name` (layout-model.md 5.5),
    /// as FileMaker Server's engine answered (s35 A3): a portal becomes the
    /// active object (no row, or the row it had); a field in a portal is
    /// entered in the active row, else the first row (none: 101, the portal
    /// active); a field of the layout's table gets the focus with its
    /// object triggers. No such object is 116, an empty name 5, a
    /// repetition the field does not have 102. If the portal's previous
    /// row disappeared, return 101 and keep the old target.
    pub(super) fn go_to_named_object(&mut self, name: &str, repetition: u32) -> HostResult {
        if name.is_empty() {
            self.leave_objects()?;
            return Err(ErrorCode::INVALID.into());
        }
        let Some(layout) = self.s.file.window.state.layout else {
            return Err(OBJECT_MISSING.into());
        };
        let Some(render) = self.render(layout) else {
            return Err(OBJECT_MISSING.into());
        };
        let Some(object) = render
            .layout
            .objects
            .objects
            .iter()
            .find(|o| o.name.as_deref() == Some(name))
        else {
            self.leave_objects()?;
            return Err(OBJECT_MISSING.into());
        };
        let (id, kind) = (object.id, object.kind());
        let spec = object
            .field_spec()
            .and_then(|s| Some((om_layout::occurrence_id(s.table_key)?, s.field_id()?)));
        if let Some((occurrence, field)) = spec {
            let repetitions = self
                .schema()
                .and_then(|s| s.field(occurrence, field))
                .map_or(1, |f| f.repetitions.max(1));
            if repetition > repetitions {
                self.leave_objects()?;
                return Err(ErrorCode::FIELD_MISSING.into());
            }
        }
        self.front_panels(u64::from(layout), &render.layout.objects, id);
        let field = render.field_bindings.get(&id).cloned();
        if kind == ObjectKind::Portal {
            let portal = self
                .portal_by_id(id)
                .ok_or(HostError::Error(OBJECT_MISSING))?;
            let active = self.s.file.window.state.portal.filter(|r| r.object == id);
            if let Some(mut row) = self.active_related_row(&portal) {
                row.field = None;
                row.repetition = 1;
                return self.enter_bound_row(row, false);
            }
            return self.run_act(
                Act::Portal {
                    target: PortalTarget::Object(layout),
                    row: Some(PortalRow {
                        object: portal.object,
                        occurrence: portal.occurrence,
                        row: active.map_or(0, |r| r.row),
                        identity: None,
                        binding: crate::scripting::PortalBinding::Position,
                        field: None,
                        repetition: 1,
                    }),
                    select: false,
                },
                0,
            );
        }
        if let Some(portal) = self.portal_of(id) {
            return self.enter_portal_field(
                portal,
                id,
                (repetition.max(1), false),
                PortalTarget::Object(layout),
            );
        }
        let result = match field {
            Some(field) => self.run_act(
                Act::Focus {
                    field: Some(field),
                    select: false,
                    reveal_on: None,
                    selection: None,
                },
                0,
            ),
            None => self.leave_objects(),
        };
        if result.is_ok() {
            self.s.file.window.state.object = Some(id);
        }
        result
    }

    /// Reveal the editor on field entry or Set Selection (13.24).
    /// Go to Object already reveals its panels before requesting focus.
    pub(super) fn reveal_field(&mut self, object: Option<u64>) {
        if let Some((layout, id)) = self.s.file.window.state.layout.zip(object) {
            if let Some(render) = self.render(layout) {
                self.front_panels(u64::from(layout), &render.layout.objects, id);
            }
        }
    }

    /// Bring each tab panel holding object `id` on `layout`, and `id` when
    /// it is one, to the front of its tab control, as Go to Object does in
    /// FileMaker Pro 26: it fronts Inventory's "Units on Hand" panel it
    /// names, and the panel of Meetings' "Topics" portal (#866). A panel
    /// inside another one fronts both [I: not measured]; slide panels are
    /// left as they are (unmeasured). Print and Save Records as PDF print
    /// the panels this leaves in `panels`; the window shows them with its
    /// next update (`fronted`), which Freeze Window holds.
    fn front_panels(&mut self, layout: u64, objects: &om_layout::ObjectStore, id: u64) {
        let mut next = Some(id);
        // A malformed store's parents could loop: no chain is longer than
        // the store.
        for _ in 0..objects.len() {
            let Some(object) = next.and_then(|id| objects.get(id)) else {
                break;
            };
            if let (ObjectKind::TabPanel, Some(control)) = (object.kind(), object.parent) {
                let window = &mut self.s.file.window;
                if window.state.panels.insert((layout, control), object.id) != Some(object.id) {
                    window.fronted.push((layout, control, object.id));
                    window.touch();
                }
            }
            next = object.parent;
        }
    }

    /// Leave the active object and portal row through the field exit triggers.
    pub(super) fn leave_objects(&mut self) -> HostResult {
        self.run_act(
            Act::Portal {
                target: PortalTarget::Leave,
                row: None,
                select: false,
            },
            0,
        )
    }

    /// Returning to the same related portal or one of its fields keeps
    /// what the script chose. The old number can now name another record.
    fn active_related_row(&self, portal: &Portal) -> Option<PortalRow> {
        self.s.file.window.state.portal.filter(|row| {
            row.object == portal.object
                && row.row > 0
                && Some(portal.occurrence) != self.s.file.occurrence
                && !portal.ordered
        })
    }

    fn enter_bound_row(&mut self, row: PortalRow, select: bool) -> HostResult {
        // Refresh Portal may already have lost the record.
        if row.identity.is_none() {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        let state = &self.s.file.window.state;
        let owner = state
            .layout
            .zip(state.record)
            .ok_or(ErrorCode::RECORD_MISSING)?;
        self.run_act(
            Act::Portal {
                target: PortalTarget::Bound(owner),
                row: Some(row),
                select,
            },
            0,
        )
    }

    /// Enter repetition `repetition` of field object `object` of `portal`
    /// in its active row, else its first row; a portal without rows becomes
    /// the active object and the step is 101.
    fn enter_portal_field(
        &mut self,
        portal: Portal,
        object: u64,
        (repetition, select): (u32, bool),
        target: PortalTarget,
    ) -> HostResult {
        let row = self.portal_entry_row(portal, object, repetition)?;
        if row.identity.is_some() {
            return self.enter_bound_row(row, select);
        }
        self.run_act(
            Act::Portal {
                target,
                row: Some(row),
                select: select && row.field.is_some(),
            },
            0,
        )?;
        if row.field.is_none() {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        Ok(())
    }

    fn portal_entry_row(
        &mut self,
        portal: Portal,
        object: u64,
        repetition: u32,
    ) -> HostResult<PortalRow> {
        if let Some(mut row) = self.active_related_row(&portal) {
            // A trigger can select a row on the new layout. Never fall
            // back to its position if that row has already disappeared.
            row.identity.ok_or(ErrorCode::RECORD_MISSING)?;
            row.field = Some(object);
            row.repetition = repetition;
            return Ok(row);
        }
        // Its first drawn row: the initial row.
        let (offset, rows) = self.numbered_rows(&portal)?;
        let (rows, first) = (
            offset.saturating_add(rows.len() as u64),
            offset.saturating_add(1),
        );
        let row = self
            .s
            .file
            .window
            .state
            .portal
            .filter(|r| r.object == portal.object && r.row > 0)
            .map_or(first, |r| r.row);
        let some = rows >= first;
        Ok(PortalRow {
            object: portal.object,
            occurrence: portal.occurrence,
            row: if some { row.clamp(first, rows) } else { 0 },
            identity: None,
            binding: crate::scripting::PortalBinding::Position,
            field: some.then_some(object),
            repetition: if some { repetition } else { 1 },
        })
    }

    /// The name of the active portal object, or of the field in its row
    /// that has the focus (`Get ( ActiveLayoutObjectName )`, s35 A1; empty
    /// when it has none).
    pub(super) fn portal_object_name(
        &mut self,
        state: &super::super::WindowState,
    ) -> Option<String> {
        let row = state.portal?;
        let render = self.render(state.layout?)?;
        let object = render.layout.objects.get(row.field.unwrap_or(row.object))?;
        Some(object.name.clone().unwrap_or_default())
    }

    /// The active row's value of the portal field that has the focus
    /// (`Get ( ActiveFieldContents )`), with the row's unsaved changes.
    pub(super) fn portal_field_text(
        &mut self,
        state: &super::super::WindowState,
    ) -> Option<String> {
        let row = state.portal?;
        let render = self.render(state.layout?)?;
        let spec = render.layout.objects.get(row.field?)?.field_spec()?;
        let occurrence = om_layout::occurrence_id(spec.table_key)?;
        let field = spec.field_id()?;
        let record = match self.active_row_target(row.occurrence).ok()?? {
            Row::Record(record) => record,
            // A record begun in the creation row: what it holds so far.
            Row::New(key) => {
                let uncommitted = &self.s.file.window.state.uncommitted;
                let draft = &uncommitted.related[uncommitted.draft_index(key)?];
                let cell = cell_of(field, row.repetition.max(1));
                return Some(
                    draft
                        .cells
                        .get(&cell)
                        .cloned()
                        .flatten()
                        .unwrap_or_default(),
                );
            }
            Row::Creation => return Some(String::new()),
        };
        let value = self
            .file(|f| f.field_value(occurrence, record, field, row.repetition.max(1)))?
            .ok()?;
        Some(self.text(&value))
    }

    /// The name and occurrence name of the portal field that has the
    /// focus in `state`, for `Get ( ActiveFieldName )` and `Get (
    /// ActiveFieldTableName )`.
    pub(super) fn portal_field_name(
        &mut self,
        state: &super::super::WindowState,
    ) -> Option<(String, String)> {
        let object = state.portal?.field?;
        let layout = state.layout?;
        let render = self.render(layout)?;
        let spec = render.layout.objects.get(object)?.field_spec()?;
        let occurrence = om_layout::occurrence_id(spec.table_key)?;
        let schema = self.schema()?;
        let field = schema.field(occurrence, spec.field_id()?)?.name.clone();
        let table = schema.occurrence(occurrence)?.name.clone();
        Some((field, table))
    }

    fn related_field_object(&mut self, field: FieldRef) -> Option<(u32, u64)> {
        let layout = self.s.file.window.state.layout?;
        let render = self.render(layout)?;
        let object = render
            .layout
            .objects
            .objects
            .iter()
            .find(|o| {
                o.field_spec().is_some_and(|s| {
                    om_layout::occurrence_id(s.table_key) == Some(field.occurrence)
                        && s.field_id() == Some(field.field)
                })
            })
            .map(|o| o.id)?;
        let repetitions = self
            .schema()
            .and_then(|s| s.field(field.occurrence, field.field))
            .map_or(1, |f| f.repetitions.max(1));
        (field.repetition.max(1) <= repetitions).then_some((layout, object))
    }

    /// The exit already ran. Resolve the destination without firing another exit.
    pub(super) fn portal_field_after_switch(&mut self, field: FieldRef) -> HostResult<PortalRow> {
        let (_, object) = self
            .related_field_object(field)
            .ok_or(ErrorCode::FIELD_MISSING)?;
        let portal = self.portal_of(object).ok_or(HostError::Unsupported)?;
        if portal.occurrence != field.occurrence {
            return Err(HostError::Unsupported);
        }
        let row = self.portal_entry_row(portal, object, field.repetition.max(1))?;
        if row.field.is_none() {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        Ok(row)
    }

    /// Go to Field into a field of a related occurrence (s35 A3): the
    /// field of a portal of that occurrence, entered in the active row,
    /// else the first row (a portal without rows: 101); a related field
    /// outside a portal gets no row. A field not on the layout, or a
    /// repetition it does not have, is 102. A missing active row stays
    /// the target so a later write also fails.
    pub(super) fn go_to_portal_field(&mut self, field: FieldRef, select: bool) -> HostResult {
        let Some((layout, object)) = self.related_field_object(field) else {
            self.leave_objects()?;
            return Err(ErrorCode::FIELD_MISSING.into());
        };
        // Act::Portal applies Select/perform only after the exit triggers agree.
        match self.portal_of(object) {
            Some(portal) => {
                let entered = self.enter_portal_field(
                    portal,
                    object,
                    (field.repetition.max(1), select),
                    PortalTarget::Field(layout, field),
                );
                // Clearing a missing active target would send the next
                // Set Field to the first related record.
                if entered.is_err() && self.active_related_row(&portal).is_none() {
                    self.s.file.window.state.portal = None;
                }
                entered
            }
            None => self.leave_objects(),
        }
    }

    /// Delete Portal Row (s35 A5): the active row's related record is
    /// deleted with the current record's commit (Revert Record brings it
    /// back; inside a transaction Commit Transaction deletes it), a record
    /// the script was creating is dropped, the creation row deletes
    /// nothing. No active row is error 3. A portal of the layout's own
    /// occurrence deletes the current record, as Delete Record does.
    /// Success clears the active row. A stale position returns 101.
    pub(super) fn delete_row(&mut self, with_dialog: bool) -> HostResult {
        self.check_record_edit()?;
        let Some(active) = self.s.file.window.state.portal.filter(|r| r.row > 0) else {
            return Err(ErrorCode::UNAVAILABLE.into());
        };
        let Some(portal) = self.portal_by_id(active.object) else {
            return Err(ErrorCode::UNAVAILABLE.into());
        };
        let clicked = self.clicked_record(&portal)?;
        let unsaved = self.clicked_unsaved(&portal);
        if clicked.is_none() && unsaved.is_none() {
            self.check_order(&portal)?;
        }
        if with_dialog {
            // FileMaker Pro's alert (client-ui.md, "Delete
            // confirmations"), which has no title of its own.
            self.confirm(
                "",
                "Permanently delete this one related record?".into(),
                "Delete",
            )?;
        }
        if Some(active.occurrence) == self.s.file.occurrence {
            return om_data::runtime::Records::delete_record(self, false);
        }
        let row = match (clicked, unsaved) {
            (Some(record), _) => Row::Record(record),
            (None, Some(row)) => row,
            (None, None) => self.checked_position(&portal, active)?,
        };
        match row {
            Row::Creation => {}
            Row::New(key) => {
                self.release_removed_containers(|d| d.key == key);
                let uncommitted = &mut self.s.file.window.state.uncommitted;
                if let Some(draft) = uncommitted.draft_index(key) {
                    let removed = uncommitted.related.remove(draft);
                    uncommitted.discarded_related_draft = true;
                    // Its record is not to be created: its preview goes (#1047).
                    if let Some(prepared) = removed.prepared {
                        self.p().discard_prepared(prepared.id);
                    }
                    self.refresh_saved_totals(active.occurrence);
                }
            }
            Row::Record(record) => {
                let table = self
                    .schema()
                    .and_then(|s| s.table_of(active.occurrence))
                    .map(|t| t.id)
                    .ok_or(HostError::Error(ErrorCode::FIELD_MISSING))?;
                // The record's own pending changes go with it.
                let removed = |d: &RelatedDraft| d.table == table && d.record == Some(record);
                self.release_removed_containers(removed);
                let related = &mut self.s.file.window.state.uncommitted.related;
                related.retain(|d| !removed(d));
                related.push(RelatedDraft {
                    first_totals: Default::default(),
                    inserted: Default::default(),
                    line_display: Default::default(),
                    assigned_inputs: Default::default(),
                    key: crate::scripting::DraftKey::fresh(),
                    reserved: None,
                    matched_cells: Default::default(),
                    occurrence: active.occurrence,
                    table,
                    record: Some(record),
                    cells: Cells::new(),
                    typed: BTreeSet::new(),
                    version: None,
                    begun: None,
                    matched: false,
                    initial_number: None,
                    inserted_line: None,
                    creation_parent: None,
                    first_related_key: None,
                    related_self: None,
                    deleted: true,
                    saved: BTreeMap::new(),
                    prepared: None,
                });
                self.refresh_saved_totals(active.occurrence);
            }
        }
        self.s.file.window.state.portal = None;
        self.s.file.window.state.focus = None;
        *self.s.file.cache.borrow_mut() = Default::default();
        self.s.file.window.touch();
        Ok(())
    }

    /// Deleting a saved line or a draft starts a new set of aggregate
    /// readings. Deleting an untouched creation row leaves them alone (13.24).
    fn refresh_saved_totals(&mut self, related: u64) {
        let file = &self.s.file;
        let (Some(parent), Some(Ok(record))) =
            (file.occurrence, file.window.state.record.map(u64::try_from))
        else {
            return;
        };
        if self.related_key(parent, record, related).is_none() {
            return;
        }
        let Some(schema) = self.schema().cloned() else {
            return;
        };
        let open = &mut self.s.file.window.state.uncommitted;
        open.refreshed_totals.entry(related).or_default().clear();
        for draft in &mut open.related {
            if draft.occurrence == related && draft.record.is_some() {
                draft.first_totals.retain(|&field, _| {
                    !draft.assigned_inputs.contains_key(&field)
                        || !plain_number(&schema, related, field)
                });
            }
        }
    }

    /// The first read after a deletion can precede the first edit of a
    /// surviving line. Keep it separate from the readings for new lines.
    pub(super) fn remember_refreshed_total(
        &mut self,
        context: &Context,
        field: FieldId,
        function: NumericAggregate,
    ) {
        let file = &self.s.file;
        let state = &file.window.state;
        if self.elevated
            || self.report_record.is_some()
            || !state
                .uncommitted
                .refreshed_totals
                .contains_key(&field.occurrence)
            || context.occurrence != file.occurrence
            || context.record != state.record.and_then(|r| u64::try_from(r).ok())
            || !self
                .schema()
                .is_some_and(|s| plain_number(s, field.occurrence, field.field))
        {
            return;
        }
        let open = &mut self.s.file.window.state.uncommitted;
        if let Some(fields) = open.refreshed_totals.get_mut(&field.occurrence) {
            let seen = fields.entry(field.field).or_default();
            if !seen.contains(&function) {
                seen.push(function);
            }
        }
    }

    /// A saved Number first read after Set Field contributes the assignment,
    /// including a clear. Editor input still uses the saved value (13.24),
    /// except an insert over that assignment: after Set Field changed 7 to
    /// 11 and Insert Calculated Result entered 17, the first Min gave 17
    /// in FileMaker Pro 26.1.1 while Sum kept its reading of 11
    /// ([#1869](https://github.com/OpenMaker-Dev/openmaker/issues/1869)).
    pub(super) fn saved_input(&self, draft: &RelatedDraft, field: u64) -> Option<String> {
        if self.elevated || self.report_record.is_some() {
            return None;
        }
        let assigned = draft.assigned_inputs.get(&field)?;
        let value = if !draft.typed.contains(&field) {
            assigned
        } else if draft.inserted.contains_key(&field) {
            draft.cells.get(&field)?
        } else {
            return None;
        };
        let access = self.schema()?.authenticated_account.set_access.as_ref()?;
        access
            .modifies_field_id(draft.table, field)
            .then(|| value.clone().unwrap_or_default())
    }

    /// A scalar read and Go to Related Record must agree on which row
    /// the script chose. In a related portal a stale position cannot be
    /// read and cannot supply the destination record. A found-set portal
    /// still reads by position.
    pub(super) fn active_row_target(&mut self, occurrence: u64) -> HostResult<Option<Row>> {
        let Some((portal, active)) = self.active_row(occurrence) else {
            return Ok(None);
        };
        if let Some(record) = self.clicked_record(&portal)? {
            return Ok(Some(Row::Record(record)));
        }
        if let Some(unsaved) = self.clicked_unsaved(&portal) {
            if let Row::New(key) = unsaved {
                self.draft_target(key)?;
            }
            return Ok(Some(unsaved));
        }
        if portal.ordered {
            // Go to Portal Row chose the creation row where the order
            // could not move it. It must still be there.
            if active.identity == Some(Row::Creation) {
                match self.fixed_creation_row(&portal)? {
                    Some(row) if row == active.row => return Ok(Some(Row::Creation)),
                    Some(_) => return Err(ErrorCode::RECORD_MISSING.into()),
                    None => {}
                }
            }
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        if Some(occurrence) == self.s.file.occurrence {
            // Every step calculation comes through here. Go to Portal Row
            // made this record current, so use the window's checked page.
            // Other steps can keep a row at a different position.
            let (window, provider) = self.wp();
            if active.row == window.state.index.saturating_add(1) {
                let current = window.record_id(provider).map_err(data_error)?;
                // A refresh can relocate the current record by ID.
                if active.row == window.state.index.saturating_add(1) {
                    return Ok(current
                        .and_then(|id| u64::try_from(id).ok())
                        .map(Row::Record));
                }
            }
            let layout = window.state.layout.ok_or(ErrorCode::RECORD_MISSING)?;
            return Ok(self
                .found_row(layout, active.row)?
                .map(|(id, _)| Row::Record(id as u64)));
        }
        self.checked_position(&portal, active).map(Some)
    }

    /// A valid creation row or draft has no saved record. A stale
    /// position is an error instead of a request for the first match.
    pub(super) fn active_row_record(&mut self, occurrence: u64) -> HostResult<Option<u64>> {
        Ok(match self.active_row_target(occurrence)? {
            Some(Row::Record(id)) => Some(id),
            _ => None,
        })
    }

    /// A script's write of `text` into `cell` of a related record of
    /// `occurrence` (base table `table`): the active portal row's record,
    /// else the first related record, else a new record when the
    /// relationship allows creating one. The write waits for the current
    /// record's commit.
    pub(super) fn set_related(
        &mut self,
        occurrence: u64,
        table: u64,
        cell: u64,
        text: String,
        assignment: Assignment,
    ) -> HostResult {
        let target = self.related_target(occurrence)?;
        self.set_related_target(target, occurrence, table, cell, text, assignment)
    }

    pub(super) fn set_related_target(
        &mut self,
        target: Target,
        occurrence: u64,
        table: u64,
        cell: u64,
        text: String,
        assignment: Assignment,
    ) -> HostResult {
        self.check_record_edit()?;
        let direct_set_field = assignment == Assignment::SetField;
        self.p()
            .check_related_entry(table, cell)
            .map_err(data_error)?;
        // The draft below is written only at the commit, which a file that
        // cannot be written refuses: refuse the step instead (6), as
        // `record.prepare_edit` refuses the current record's field
        // ([#2033](https://github.com/OpenMaker-Dev/openmaker/issues/2033)).
        self.p().refuse_read_only().map_err(data_error)?;
        let value = (!text.is_empty()).then_some(text);
        match target {
            Target::Draft(i) => {
                let draft = &self.s.file.window.state.uncommitted.related[i];
                if let Some(key) = draft.first_related_key {
                    if !direct_set_field || key == cell {
                        return Err(ErrorCode::UNAVAILABLE.into());
                    }
                    let mut cells = draft.cells.clone();
                    cells.insert(cell, value);
                    let id = draft.prepared.as_ref().map(|prepared| prepared.id);
                    let (_, _, position) = self
                        .first_related_match_fields(occurrence, table)
                        .filter(|(_, match_key, _)| *match_key == key)
                        .ok_or(ErrorCode::UNAVAILABLE)?;
                    let prepared = self.preview_first_related(table, &cells, id, position)?;
                    let draft = &mut self.s.file.window.state.uncommitted.related[i];
                    draft.cells = cells;
                    draft.prepared = Some(prepared);
                } else {
                    // Set Field supersedes a saved input even on a later
                    // line or one with a numeric default. Keep the typed
                    // marker for validation and OnObjectSave.
                    let begun_number = draft.begun.is_some()
                        && self
                            .schema()
                            .and_then(|s| s.field(occurrence, cell))
                            .is_some_and(|f| f.value_type == om_data::calc::ValueType::Number);
                    let assigned_input = assignment != Assignment::Other
                        && begun_number
                        && draft.typed.contains(&cell)
                        && self.line_input(occurrence, cell);
                    let replacing = assigned_input
                        || (direct_set_field
                            && draft.typed.contains(&cell)
                            && ((begun_number && draft.saved.contains_key(&cell))
                                || self.first_total_index(occurrence, cell) == Some(i)));
                    // Assigning a second input exposes the value currently
                    // being entered. Later keystrokes must not replace
                    // that value in the calculation until field save.
                    let entering = if begun_number
                        && assignment != Assignment::Other
                        && !draft.typed.contains(&cell)
                        && !draft.typed.is_empty()
                    {
                        self.focused_related_cell().filter(|(index, _)| *index == i)
                    } else {
                        None
                    };
                    let draft = &mut self.s.file.window.state.uncommitted.related[i];
                    if replacing {
                        draft.first_totals.entry(cell).or_default().assigned = true;
                    }
                    if assigned_input {
                        // Keep the assignment visible during later typing.
                        // Typing back to an older field save must still
                        // pass through OnObjectSave (script-runtime 13.24).
                        if draft.saved.get(&cell) != Some(&value) {
                            draft.saved.remove(&cell);
                        }
                        draft.assigned_inputs.insert(cell, value.clone());
                    }
                    if let Some((_, input)) = entering.filter(|(_, input)| {
                        draft.typed.contains(input) && !draft.saved.contains_key(input)
                    }) {
                        if let Some(text) = draft.cells.get(&input) {
                            draft.assigned_inputs.insert(input, text.clone());
                        }
                    }
                    draft.cells.insert(cell, value);
                }
            }
            Target::Record(record) => {
                let related_self = if direct_set_field {
                    self.preview_related_self(occurrence, table, record, cell, &value)?
                } else {
                    None
                };
                // Mixed recovery needs the row accepted before
                // this first script edit, not a read made while saving later.
                let capture = self.s.file.window.state.uncommitted.session
                    && !self
                        .s
                        .file
                        .window
                        .state
                        .uncommitted
                        .related
                        .iter()
                        .any(|d| d.table == table && d.record == Some(record));
                let accepted = if capture {
                    match self
                        .s
                        .file
                        .window
                        .state
                        .related_versions
                        .get(&(table, record))
                        .copied()
                    {
                        Some(version) => Some(version),
                        None => crate::worker::read_related(
                            self.p(),
                            table,
                            i64::try_from(record)
                                .map_err(|_| HostError::Error(ErrorCode::RECORD_MISSING))?,
                        )
                        .map_err(|e| self.failed(e))?
                        .and_then(|r| r.mod_count),
                    }
                } else {
                    None
                };
                let assigned = (assignment != Assignment::Other
                    && related_self.is_none()
                    && self.line_input(occurrence, cell))
                .then(|| value.clone());
                let related = &mut self.s.file.window.state.uncommitted.related;
                match related
                    .iter_mut()
                    .find(|d| d.table == table && d.record == Some(record))
                {
                    Some(draft) => {
                        draft.cells.insert(cell, value);
                        if related_self.is_some()
                            || draft
                                .related_self
                                .as_ref()
                                .is_some_and(|known| known.cell == cell)
                        {
                            draft.related_self = related_self;
                        }
                        // A replacement supersedes an earlier field save.
                        draft.typed.remove(&cell);
                        draft.inserted.remove(&cell);
                        draft.saved.remove(&cell);
                        if let Some(baseline) = assigned {
                            draft.assigned_inputs.insert(cell, baseline);
                        } else {
                            draft.assigned_inputs.remove(&cell);
                        }
                    }
                    None => related.push(RelatedDraft {
                        first_totals: Default::default(),
                        inserted: Default::default(),
                        line_display: Default::default(),
                        assigned_inputs: assigned.into_iter().map(|v| (cell, v)).collect(),
                        key: crate::scripting::DraftKey::fresh(),
                        reserved: None,
                        matched_cells: Default::default(),
                        occurrence,
                        table,
                        record: Some(record),
                        cells: Cells::from([(cell, value)]),
                        typed: BTreeSet::new(),
                        version: accepted,
                        begun: None,
                        matched: false,
                        initial_number: None,
                        inserted_line: None,
                        creation_parent: None,
                        first_related_key: None,
                        related_self,
                        deleted: false,
                        saved: BTreeMap::new(),
                        prepared: None,
                    }),
                }
            }
            Target::Create => {
                let CreationMatch { mut cells, parent } = self.match_cells(occurrence)?;
                let first_related = if direct_set_field {
                    self.first_related_key(occurrence, table, &cells, cell)
                } else {
                    None
                };
                cells.insert(cell, value);
                let prepared = first_related
                    .map(|(_, position)| self.preview_first_related(table, &cells, None, position))
                    .transpose()?;
                let initial_number = (direct_set_field
                    && prepared.is_none()
                    && self
                        .s
                        .file
                        .window
                        .state
                        .portal
                        .is_some_and(|row| row.occurrence == occurrence && row.row > 0)
                    && self
                        .schema()
                        .and_then(|s| s.field(occurrence, cell))
                        .is_some_and(|f| f.value_type == om_data::calc::ValueType::Number)
                    && self.line_input(occurrence, cell))
                .then_some(cell);
                let key = crate::scripting::DraftKey::fresh();
                self.s
                    .file
                    .window
                    .state
                    .uncommitted
                    .related
                    .push(RelatedDraft {
                        first_totals: Default::default(),
                        inserted: Default::default(),
                        line_display: Default::default(),
                        assigned_inputs: Default::default(),
                        key,
                        reserved: None,
                        matched_cells: Default::default(),
                        occurrence,
                        table,
                        record: None,
                        cells,
                        typed: BTreeSet::new(),
                        version: None,
                        begun: None,
                        matched: true,
                        initial_number,
                        inserted_line: None,
                        creation_parent: parent,
                        first_related_key: first_related.map(|(key, _)| key),
                        related_self: None,
                        deleted: false,
                        saved: BTreeMap::new(),
                        prepared,
                    });
                self.bind_created_row(occurrence, key);
            }
        }
        *self.s.file.cache.borrow_mut() = Default::default();
        self.s.file.window.touch();
        Ok(())
    }

    /// The selected blank is now this draft. Remember its key even
    /// for a numbered row, so later steps can distinguish two drafts.
    fn bind_created_row(&mut self, occurrence: u64, key: crate::scripting::DraftKey) {
        let window = self.s.file.window.id();
        let state = &mut self.s.file.window.state;
        let owner = state.layout.zip(state.record);
        let Some(active) = state
            .portal
            .as_mut()
            .filter(|row| row.occurrence == occurrence && row.identity == Some(Row::Creation))
        else {
            return;
        };
        active.identity = Some(Row::New(key));

        // A move back to this portal or into another column can be
        // waiting for the exit trigger that started this draft.
        for to in self
            .s
            .held
            .values_mut()
            .filter_map(|h| h.held_row(window, owner))
        {
            if to.object == active.object
                && to.occurrence == occurrence
                && to.row == active.row
                && to.identity == Some(Row::Creation)
            {
                to.identity = active.identity;
            }
        }
    }

    /// Commit Records in an exit trigger replaces a draft with a saved
    /// record. A held move follows the assigned id, never the old position.
    pub(super) fn bind_committed_rows(&mut self, pending: &super::super::window::Pending) {
        let window = &self.s.file.window;
        let owner = window.state.layout.zip(window.state.record);
        for to in self
            .s
            .held
            .values_mut()
            .filter_map(|h| h.held_row(window.id(), owner))
        {
            let Some(Row::New(key)) = to.identity else {
                continue;
            };
            if let Some(id) = window.committed_related_id(pending, key) {
                to.identity = Some(Row::Record(id));
            }
        }
    }

    /// Evaluate the measured replacing Self assignment to the stored match
    /// after an intermediate Commit. Preview through the same record rules
    /// that will write it, leaving the proposed cell untouched for Commit.
    fn preview_related_self(
        &mut self,
        occurrence: u64,
        table: u64,
        record: u64,
        cell: u64,
        input: &Option<String>,
    ) -> HostResult<Option<RelatedSelfPreview>> {
        let Some(definitions) = self.schema().and_then(|schema| schema.table(table)) else {
            return Ok(None);
        };
        if definitions.fields.get(&cell).and_then(related_number_self)
            != Some(RelatedNumberSelf::Replace)
            || definitions.fields.values().any(stores_record_number)
            || !self.has_stored_related_parent()
            || self.first_related_match_fields(occurrence, table).is_none()
            || self.p().local_path().is_none()
        {
            return Ok(None);
        }
        let layout = self
            .s
            .file
            .window
            .state
            .layout
            .ok_or(ErrorCode::UNAVAILABLE)?;
        let write = om_data::ScriptWrite {
            layout,
            table: Some(table),
            record: Some(i64::try_from(record).map_err(|_| ErrorCode::RECORD_MISSING)?),
            cells: Cells::from([(cell, input.clone())]),
            privilege_set: self.current_set_name(),
            single_field_step: true,
            ..Default::default()
        };
        let pending = self
            .p()
            .compute_pending(&write, &[])
            .map_err(|error| self.failed(error))?
            .filter(|pending| pending.proposed_self.contains(&cell))
            .ok_or(ErrorCode::UNAVAILABLE)?;
        let value = pending
            .values
            .get(&cell)
            .cloned()
            .ok_or(ErrorCode::UNAVAILABLE)?;
        Ok(Some(RelatedSelfPreview {
            cell,
            input: input.clone(),
            value,
        }))
    }

    /// The match fields of the measured local, direct unsorted equality
    /// relationship. The child must belong to a different table in this
    /// file. The copied global value wins even over the measured replacing
    /// UUID default: the provider keeps explicit cells on a scripted create.
    fn first_related_match_fields(
        &self,
        occurrence: u64,
        table: u64,
    ) -> Option<(u64, u64, RecordNumber)> {
        let schema = self.schema()?;
        let current = self.s.file.occurrence?;
        let own = schema.table_of(current)?;
        if table == own.id
            || schema.table_file(table).unwrap_or(0) != 0
            || schema.table_file(own.id).unwrap_or(0) != 0
            || self.limits_viewing(table)
        {
            return None;
        }
        let path = schema.path(current, occurrence)?;
        let [hop] = path.as_slice() else {
            return None;
        };
        let [predicate] = hop.predicates.as_slice() else {
            return None;
        };
        if hop.sorted() || predicate.op != JoinOp::Equal || !creates_through(schema, hop) {
            return None;
        }
        let from = schema.field(current, predicate.left)?;
        let to = schema.field(occurrence, predicate.right)?;
        if from.class != FieldClass::Data
            || from.value_type != om_data::calc::ValueType::Text
            || from.options != 0x0001_0000
            || from.repetitions != 1
            || to.class != FieldClass::Data
            || to.value_type != om_data::calc::ValueType::Text
            || to.global
            || to.repetitions != 1
        {
            return None;
        }
        let replacing_uuid = to.options == 0xa000_0088
            && from.validation_options == 0
            && matches!(to.validation_options, 0 | COPIED_UUID_KEY_VALIDATION)
            && to
                .auto_enter
                .as_ref()
                .is_some_and(|formula| matches!(formula.polish, Expr::Get(selector::UUID)));
        let plain_key = to.auto_enter.is_none() && to.options & 0x0000_07ff == 0;
        if !plain_key && !replacing_uuid {
            return None;
        }
        let fields = &schema.table(table)?.fields;
        let has_position = fields.values().any(|field| {
            stores_record_number(field)
                && (!replacing_uuid
                    || field.options == 0x8008_0000 && field.validation_options == 0)
        });
        // The UUID key also occurs in the separately measured indexed
        // Number default case, with no stored Position on the table.
        let has_self_default = replacing_uuid
            && !fields.values().any(stores_record_number)
            && fields
                .values()
                .any(|field| related_number_self(field).is_some());
        // The validated UUID key was measured with both indexed fields.
        // The normal write path still checks the copied key's validation.
        let supported = if replacing_uuid && to.validation_options != 0 {
            has_position
                && fields
                    .values()
                    .any(|field| related_number_self(field) == Some(RelatedNumberSelf::KeepIndexed))
        } else {
            has_position || has_self_default
        };
        let position = if replacing_uuid {
            RecordNumber::LocalFirstRelatedUuid { key: to.id }
        } else {
            RecordNumber::LocalFirstRelated
        };
        supported.then_some((from.id, to.id, position))
    }

    fn has_stored_related_parent(&self) -> bool {
        let state = &self.s.file.window.state;
        state.record.is_some()
            && state.portal.is_none()
            && !state.uncommitted.new
            && state.drafts.is_empty()
            && state.uncommitted.cells.is_empty()
            && self.s.file.transaction.is_none()
    }

    /// Prepare the early read only for the measured first related creation.
    fn first_related_key(
        &mut self,
        occurrence: u64,
        table: u64,
        cells: &Cells,
        target: u64,
    ) -> Option<(u64, RecordNumber)> {
        let (_, key, position) = self.first_related_match_fields(occurrence, table)?;
        if target == key
            || !self.has_stored_related_parent()
            || !self.s.file.window.state.uncommitted.related.is_empty()
        {
            return None;
        }
        let value = cells.get(&key)?.as_ref()?;
        if value.is_empty() || value.contains(VALUE_SEPARATORS) {
            return None;
        }
        self.p().local_path().is_some().then_some((key, position))
    }

    fn preview_first_related(
        &mut self,
        table: u64,
        cells: &Cells,
        prepared: Option<om_data::PreparedId>,
        position: RecordNumber,
    ) -> HostResult<PreparedDraft> {
        let layout = self
            .s
            .file
            .window
            .state
            .layout
            .ok_or(ErrorCode::UNAVAILABLE)?;
        let write = om_data::ScriptWrite {
            layout,
            table: Some(table),
            cells: cells.clone(),
            privilege_set: self.current_set_name(),
            record_number: Some(position),
            prepared,
            ..Default::default()
        };
        let preview = self
            .p()
            .preview_new_record(&write)
            .map_err(|error| self.failed(error))?
            .ok_or(ErrorCode::UNAVAILABLE)?;
        Ok(PreparedDraft {
            id: preview.id,
            values: preview.values,
            over: cells.clone(),
            context: None,
        })
    }

    /// Only retain readings of a Number visible to the current account
    /// on the window's first matching creation draft.
    pub(super) fn first_total_index(&self, related: u64, field: u64) -> Option<usize> {
        let parent = self.s.file.occurrence?;
        let record = u64::try_from(self.s.file.window.state.record?).ok()?;
        let (index, draft) = self.aggregate_draft(parent, record, related, field, None)?;
        let access = self.schema()?.authenticated_account.set_access.as_ref();
        if access.is_some_and(|set| set.hides_field_id(draft.table, field)) {
            return None;
        }
        Some(index)
    }

    /// First new match for a Number aggregate when there are no saved
    /// matches (script-runtime.md 13.24). A later creation row can be
    /// active without contributing to Count or Sum.
    pub(super) fn first_aggregate_draft(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
        field: u64,
    ) -> Option<u64> {
        let (index, draft) = self.aggregate_draft(occurrence, record, related, field, None)?;
        self.visible_draft_row(occurrence, record, field, index, draft, DraftUse::Number)
    }

    /// List sees later unsaved matches too. Append matching creation
    /// rows in draft order.
    pub(super) fn list_drafts(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
        field: u64,
        records: &mut Vec<u64>,
    ) {
        let file = &self.s.file;
        let state = &file.window.state;
        let drafts = state
            .uncommitted
            .related
            .iter()
            .enumerate()
            .filter(|(_, d)| d.occurrence == related && d.record.is_none() && !d.deleted);
        // List follows the current calculation, even when a total has
        // retained an earlier reading. On a line begun by assignment it
        // also sees the defaulted Number while the user is typing.
        if self
            .schema()
            .and_then(|s| s.field(related, field))
            .is_some_and(|f| {
                f.class == FieldClass::Calculation || om_data::rules::named_number_default(f)
            })
        {
            if file.occurrence == Some(occurrence)
                && state.record.and_then(|id| u64::try_from(id).ok()) == Some(record)
            {
                records.extend(drafts.filter_map(|(index, draft)| {
                    self.new_line_value(draft, field)?;
                    BEGUN_RECORD.checked_add(u64::try_from(index).ok()?)
                }));
            }
            return;
        }
        let mut drafts = drafts
            .filter(|(_, d)| d.cells.contains_key(&field))
            .peekable();
        if drafts.peek().is_none() {
            return;
        }
        let Some(key) = self.aggregate_key(occurrence, record, related, field, DraftUse::List)
        else {
            return;
        };
        // With no saved matches, a Number aggregate can already have
        // supplied the first draft as its only row.
        let first = records.first().copied();
        for (index, draft) in drafts {
            if !key.matches(draft) {
                continue;
            }
            if let Some(row) =
                self.visible_draft_row(occurrence, record, field, index, draft, DraftUse::List)
            {
                if Some(row) != first {
                    records.push(row);
                }
            }
        }
    }

    fn visible_draft_row(
        &self,
        occurrence: u64,
        record: u64,
        field: u64,
        index: usize,
        draft: &RelatedDraft,
        usage: DraftUse,
    ) -> Option<u64> {
        use om_data::runtime::TriggerEvent;
        let related = draft.occurrence;
        let value = draft.cells.get(&field)?;
        let row = BEGUN_RECORD.checked_add(u64::try_from(index).ok()?)?;
        let entry = draft.first_totals.get(&field);
        if draft.typed.contains(&field)
            && draft.saved.get(&field) != Some(value)
            && !entry.is_some_and(|r| r.assigned)
        {
            // List keeps the entered Number after a refused exit (13.24).
            // This does not mark it saved for triggers or change Sum.
            if matches!(usage, DraftUse::List) && draft.input_visible(field, value) {
                let schema = self.schema()?;
                if schema.field(related, field)?.value_type == om_data::calc::ValueType::Number {
                    let access = schema.authenticated_account.set_access.as_ref()?;
                    return (!access.hides_field_id(draft.table, field)).then_some(row);
                }
            }
            // OnObjectSave reads the new value before its stage completes.
            let saving = (self.s.file.window.id(), TriggerEvent::ObjectSave.id());
            if !self.s.firing.values().any(|f| *f == saving)
                || self.calculation_row(occurrence, record) != Some((related, Ok(Some(row))))
            {
                return None;
            }
        }
        Some(row)
    }

    /// The first new match or the pending edit of a particular saved
    /// match. Both use the same local Number and relationship checks.
    pub(super) fn aggregate_draft(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
        field: u64,
        child: Option<u64>,
    ) -> Option<(usize, &RelatedDraft)> {
        let state = &self.s.file.window.state;
        let (index, draft) = state
            .uncommitted
            .related
            .iter()
            .enumerate()
            .find(|(_, d)| d.occurrence == related && d.record == child && !d.deleted)?;
        draft.cells.get(&field)?;
        let key = self.aggregate_key(occurrence, record, related, field, DraftUse::Number)?;
        key.matches(draft).then_some((index, draft))
    }

    /// A saved local parent joined by a single stored Text key.
    /// List and the saved-row editor also take Text (script-runtime.md 13.24).
    fn aggregate_key(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
        field: u64,
        usage: DraftUse,
    ) -> Option<AggregateKey> {
        use om_data::calc::ValueType;
        let result = self.schema()?.field(related, field)?;
        if result.class != FieldClass::Data
            || !(result.value_type == ValueType::Number
                || matches!(usage, DraftUse::List | DraftUse::Editor)
                    && result.value_type == ValueType::Text)
            || result.global
            || result.repetitions != 1
        {
            return None;
        }
        // The first-match rule and creation-row inserts still exclude
        // auto-enter calculations. Typed line totals use the editor check.
        if result.auto_enter.is_some()
            && !(matches!(usage, DraftUse::InsertOnExistingRow | DraftUse::Editor)
                && om_data::rules::named_number_default(result))
        {
            return None;
        }
        self.related_key(occurrence, record, related)
    }

    fn related_key(&self, occurrence: u64, record: u64, related: u64) -> Option<AggregateKey> {
        self.line_key(occurrence, record, related, None)
    }

    fn line_key(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
        ui: Option<&LineParent>,
    ) -> Option<AggregateKey> {
        use om_data::calc::ValueType;
        use om_data::runtime::Mode;

        let file = &self.s.file;
        let state = &file.window.state;
        if cfg!(any(target_os = "ios", target_os = "android"))
            || file.transaction.is_some()
            || (ui.is_none()
                && (file.context.local.is_none()
                    || state.mode != Mode::Browse
                    || state.uncommitted.new
                    || file.occurrence != Some(occurrence)
                    || u64::try_from(state.record?).ok()? != record))
        {
            return None;
        }
        let schema = self.schema()?;
        let parent = schema.table_of(occurrence)?.id;
        let child = schema.table_of(related)?.id;
        if parent == child
            || schema.table_file(parent).unwrap_or(0) != 0
            || schema.table_file(child).unwrap_or(0) != 0
            || self.limits_viewing(child)
        {
            return None;
        }
        let path = schema.path(occurrence, related)?;
        let [hop] = path.as_slice() else { return None };
        let [join] = hop.predicates.as_slice() else {
            return None;
        };
        if hop.sorted() || join.op != JoinOp::Equal || !creates_through(schema, hop) {
            return None;
        }
        let source = schema.field(occurrence, join.left)?;
        let target = schema.field(related, join.right)?;
        if [source, target].iter().any(|key| {
            key.class != FieldClass::Data
                || key.global
                || key.repetitions != 1
                || key.value_type != ValueType::Text
        }) || target.auto_enter.is_some()
        {
            return None;
        }
        // Browse can have moved or edited the parent since any script
        // ran. Only the requesting window knows which keys it changed.
        let value = if let Some(ui) = ui {
            let access = schema.authenticated_account.set_access.as_ref()?;
            if ui.changed_names.contains(&source.name)
                || ui.changed_ids.contains(&source.id)
                || access.hides_field_id(parent, source.id)
            {
                return None;
            }
            let stored = self.stored_values(parent, record)?;
            if stored.no_access || stored.unavailable(source.id) {
                return None;
            }
            stored.get(source.id, 1)?.clone()
        } else {
            if state.drafts.contains_key(&source.name)
                || state.uncommitted.cells.contains_key(&source.id)
            {
                return None;
            }
            self.file(|f| f.field_value(occurrence, record, source.id, 1))?
                .ok()?
        };
        let Value::Text(key) = value else {
            return None;
        };
        if key.as_str().is_empty() || key.as_str().contains(VALUE_SEPARATORS) {
            return None;
        }
        Some(AggregateKey {
            table: child,
            field: target.id,
            value: key,
        })
    }

    /// Typing the stored value over either Set Field step still changes
    /// the editor. Keep the assignment only for an editable line input.
    fn line_input(&self, related: u64, cell: u64) -> bool {
        let file = &self.s.file;
        let (Some(parent), Some(record)) = (file.occurrence, file.window.state.record) else {
            return false;
        };
        let Ok(record) = u64::try_from(record) else {
            return false;
        };
        let Some(key) = self.aggregate_key(parent, record, related, cell, DraftUse::Editor) else {
            return false;
        };
        self.schema()
            .and_then(|s| s.authenticated_account.set_access.as_ref())
            .is_some_and(|a| a.modifies_field_id(key.table, cell))
    }

    /// Paint the same pending values as a direct script read, without
    /// taking a first aggregate reading or running rules on the UI thread.
    pub(crate) fn preview_portal_lines(&self, update: &mut crate::scripting::WindowUpdate) {
        let state = &mut update.state;
        if !self.preview_lines(
            state.layout,
            state.record,
            &mut state.uncommitted.related,
            None,
        ) {
            self.s.file.line_previews.take();
        }
    }

    pub(crate) fn refresh_line_display(&mut self, preview: &mut LinePreview) -> bool {
        // The first edit can come entirely from the keyboard. The
        // script window need never have visited this layout or row.
        let parent = &preview.parent;
        if self.render_layout(parent.layout).is_none() {
            return false;
        }
        self.preview_lines(
            Some(parent.layout),
            Some(parent.record),
            std::slice::from_mut(&mut preview.draft),
            Some(parent),
        )
    }

    /// A newly saved input can affect a different calculation than the
    /// script's assignment. Check every displayed result on both paths.
    fn preview_lines(
        &self,
        layout: Option<u32>,
        record: Option<i64>,
        drafts: &mut [RelatedDraft],
        ui: Option<&LineParent>,
    ) -> bool {
        let file = &self.s.file;
        if (ui.is_none() && file.context.local.is_none())
            || self.elevated
            || !drafts.iter().any(RelatedDraft::can_preview_line)
        {
            return false;
        }
        let (Some(record), Some(layout), Some(schema)) = (
            record.and_then(|id| u64::try_from(id).ok()),
            layout,
            self.schema(),
        ) else {
            return false;
        };
        let Some(Some(render)) = file.rendered.get(&layout) else {
            return false;
        };

        let Some(parent) = render
            .layout
            .def
            .as_ref()
            .and_then(|d| om_layout::occurrence_id(d.table_alias_key))
        else {
            return false;
        };
        let defaults = drafts.iter().any(|d| d.record.is_none());
        let mut fields = BTreeMap::<u64, BTreeSet<u64>>::new();
        for object in &render.layout.objects.objects {
            let Some(spec) = object.field_spec() else {
                continue;
            };
            let Some((related, field)) =
                om_layout::occurrence_id(spec.table_key).zip(spec.field_id())
            else {
                continue;
            };
            if schema.field(related, field).is_some_and(|f| {
                (f.class == FieldClass::Calculation && f.stored)
                    || (defaults && om_data::rules::named_number_default(f))
            }) && crate::document::portals::enclosing(&render.layout, object.id).is_some()
            {
                fields.entry(related).or_default().insert(field);
            }
        }
        // The single editor preview supplies its own parent values. Only
        // script updates of saved records share the worker's context.
        let mut previews = if ui.is_none() {
            self.saved_line_previews(parent, record, render, drafts, &fields)
        } else {
            None
        };
        let saving = self.saving_line(parent, record);
        for (index, draft) in drafts.iter_mut().enumerate() {
            let mut slot = previews.as_mut().map(|cache| &mut cache.lines[index]);
            let previous = slot.as_deref_mut().and_then(Option::take);
            if !draft.can_preview_line() {
                continue;
            }
            draft.line_display.clear();
            let Some(shown) = fields.get(&draft.occurrence) else {
                continue;
            };
            let saving = saving == Some((draft.occurrence, draft.record));
            if let Some(cached) = previous.filter(|p| p.saving == saving && p.input == *draft) {
                draft.line_display.clone_from(&cached.display);
                if let Some(slot) = slot {
                    *slot = Some(cached);
                }
                continue;
            }
            let mut display = BTreeMap::new();
            for &field in shown {
                if let Some(text) =
                    self.line_result(parent, record, draft, field, LineRead::Display(ui))
                {
                    display.insert(field, text);
                }
            }
            // Retry unavailable or incomplete results on the next flush.
            if let Some(slot) =
                slot.filter(|_| draft.record.is_some() && display.len() == shown.len())
            {
                *slot = Some(Box::new(SavedLine {
                    input: draft.clone(),
                    saving,
                    display: display.clone(),
                }));
            }
            draft.line_display = display;
        }
        if ui.is_none() {
            // A provider read can itself advance the generation.
            file.line_previews.replace(previews.filter(|cache| {
                self.provider.borrow().calc_generation() == Some(cache.generation)
            }));
        }
        true
    }

    fn saved_line_previews(
        &self,
        parent: u64,
        record: u64,
        render: &Arc<om_data::RenderLayout>,
        drafts: &[RelatedDraft],
        fields: &BTreeMap<u64, BTreeSet<u64>>,
    ) -> Option<LinePreviews> {
        let file = &self.s.file;
        if fields.is_empty() || file.window.state.uncommitted.session {
            return None;
        }
        let generation = self.provider.borrow().calc_generation()?;
        let schema = self.schema()?;
        let window = file.window.id();
        let privileges = self.privilege_set_name();
        // A parent edit can break the join without changing the child
        // or the provider generation. Check it once per occurrence.
        let mut keys = BTreeMap::new();
        for draft in drafts.iter().filter(|d| {
            d.record.is_some() && d.can_preview_line() && fields.contains_key(&d.occurrence)
        }) {
            if let std::collections::btree_map::Entry::Vacant(entry) = keys.entry(draft.occurrence)
            {
                entry.insert(self.line_key(parent, record, draft.occurrence, None)?);
            }
        }
        if keys.is_empty() {
            return None;
        }
        let mut cache = file
            .line_previews
            .take()
            .filter(|old| {
                old.window == window
                    && old.record == record
                    && old.generation == generation
                    && Arc::ptr_eq(&old.schema, schema)
                    && Arc::ptr_eq(&old.render, render)
                    && old.privileges == privileges
                    && old.keys == keys
            })
            .unwrap_or_else(|| LinePreviews {
                schema: schema.clone(),
                render: render.clone(),
                window,
                record,
                generation,
                privileges,
                keys,
                lines: Vec::new(),
            });
        cache.lines.resize_with(drafts.len(), || None);
        Some(cache)
    }

    /// The active line while OnObjectSave runs. A row the host could not
    /// identify is none of the lines.
    fn saving_line(&self, parent: u64, current: u64) -> Option<(u64, Option<u64>)> {
        let saving = (
            self.s.file.window.id(),
            om_data::runtime::TriggerEvent::ObjectSave.id(),
        );
        let (portal, row) = self
            .s
            .firing
            .values()
            .any(|f| *f == saving)
            .then(|| self.calculation_row(parent, current))
            .flatten()?;
        Some((portal, row.ok()?))
    }

    /// A total can be read in a different script before there is any
    /// draft (script-runtime.md 13.24). One marker covers the whole set.
    pub(super) fn remember_line_total(
        &mut self,
        context: &Context,
        field: FieldId,
        function: NumericAggregate,
    ) {
        let file = &self.s.file;
        if file.context.local.is_none() || self.elevated || self.report_record.is_some() {
            return;
        }
        let Some((parent, record)) = context.occurrence.zip(context.record) else {
            return;
        };
        if file
            .window
            .early_line_totals
            .get(&(parent, record, field))
            .is_some_and(|seen| seen.contains(&function))
        {
            return;
        }
        let Some(result) = self
            .schema()
            .and_then(|s| s.field(field.occurrence, field.field))
        else {
            return;
        };
        let eligible = match result.class {
            FieldClass::Calculation if result.stored => {
                self.related_key(parent, record, field.occurrence)
            }
            FieldClass::Data => self.aggregate_key(
                parent,
                record,
                field.occurrence,
                field.field,
                DraftUse::Editor,
            ),
            _ => None,
        };
        if eligible.is_none() {
            return;
        }
        // Bound the readings a scan can carry in this window, even
        // when a calculation reaches other records without navigation.
        const MAX_LINE_TOTALS: usize = 4096;
        let totals = &mut self.s.file.window.early_line_totals;
        let key = (parent, record, field);
        if totals.len() >= MAX_LINE_TOTALS && !totals.contains_key(&key) {
            totals.clear();
        }
        totals.entry(key).or_default().push(function);
    }

    /// A stored Number on a saved line keeps earlier assignments and
    /// saved inputs while another input is being entered. OnObjectSave
    /// sees that input too (script-runtime.md 13.24).
    pub(super) fn line_calculation(
        &self,
        context: &Context,
        related: u64,
        record: u64,
        field: u64,
    ) -> Option<(usize, String)> {
        let (parent, current) = context.occurrence.zip(context.record)?;
        let (index, draft) = self
            .s
            .file
            .window
            .state
            .uncommitted
            .related
            .iter()
            .enumerate()
            .find(|(_, d)| d.occurrence == related && d.record == Some(record) && !d.deleted)?;
        self.line_result(parent, current, draft, field, LineRead::Script)
            .map(|text| (index, text))
    }

    // A background save leaves the row before OnRecordCommit. Last
    // can still see the prepared line through List's checks (13.24).
    pub(super) fn committing_line_number(
        &self,
        parent: u64,
        record: u64,
        related: u64,
        field: u64,
    ) -> bool {
        let window = &self.s.file.window;
        let event = (
            window.id(),
            om_data::runtime::TriggerEvent::RecordCommit.id(),
        );
        if self.elevated
            || self.report_record.is_some()
            || !self.s.firing.values().any(|f| *f == event)
        {
            return false;
        }
        let mut lines = window
            .state
            .uncommitted
            .related
            .iter()
            .filter(|d| d.occurrence == related && d.record.is_none() && !d.deleted);
        let Some(line) = lines.next() else {
            return false;
        };
        if lines.next().is_some()
            || line.saved.is_empty()
            || !line.prepared.as_ref().is_some_and(|p| p.over == line.cells)
            || !line.can_read_new_line()
        {
            return false;
        }
        let Some(schema) = self.schema() else {
            return false;
        };
        let Some(def) = schema.field(related, field) else {
            return false;
        };
        def.value_type == om_data::calc::ValueType::Number
            && def.stored
            && !def.global
            && def.repetitions == 1
            && matches!(def.class, FieldClass::Data | FieldClass::Calculation)
            && schema
                .authenticated_account
                .set_access
                .as_ref()
                .is_some_and(|a| !a.hides_field_id(line.table, field))
            && self
                .related_key(parent, record, related)
                .is_some_and(|key| key.matches(line))
    }

    /// On the creation row Last waits for field save even though a
    /// direct reference already reads the keystrokes (13.24). Keep
    /// the direct read for later edits and script assignments.
    pub(super) fn entering_line_number(&self, related: u64, row: u64, field: u64) -> bool {
        let Some(index) = row
            .checked_sub(BEGUN_RECORD)
            .and_then(|n| usize::try_from(n).ok())
        else {
            return false;
        };
        let Some(draft) = self.s.file.window.state.uncommitted.related.get(index) else {
            return false;
        };
        draft.occurrence == related
            && draft.record.is_none()
            && draft.can_preview_line()
            // An edit after a prepared save is no longer first entry.
            && draft.prepared.is_none()
            && !draft.saved.contains_key(&field)
            && !draft.assigned_inputs.contains_key(&field)
            && !draft.first_totals.get(&field).is_some_and(|r| r.assigned)
            && draft
                .cells
                .get(&field)
                .is_some_and(|v| !draft.input_visible(field, v))
            && self.typed_line_number(draft, field)
    }

    fn typed_line_number(&self, draft: &RelatedDraft, field: u64) -> bool {
        self.typed_line_field(draft, field, om_data::calc::ValueType::Number)
    }

    fn typed_line_field(
        &self,
        draft: &RelatedDraft,
        field: u64,
        kind: om_data::calc::ValueType,
    ) -> bool {
        let file = &self.s.file;
        let (Some(parent), Some(record)) = (file.occurrence, file.window.state.record) else {
            return false;
        };
        let Ok(record) = u64::try_from(record) else {
            return false;
        };
        let Some(schema) = self.schema() else {
            return false;
        };
        !draft.matched
            && draft.typed.contains(&field)
            && schema
                .field(draft.occurrence, field)
                .is_some_and(|f| f.value_type == kind)
            && schema
                .authenticated_account
                .set_access
                .as_ref()
                .is_some_and(|a| !a.hides_field_id(draft.table, field))
            && self
                .aggregate_key(parent, record, draft.occurrence, field, DraftUse::Editor)
                .is_some_and(|key| key.matches(draft))
    }

    // A default entered by the refused save is already part of the
    // line. Last, List and totals see its replacement before field exit.
    fn editing_line_default(&self, draft: &RelatedDraft, field: u64) -> bool {
        draft
            .prepared
            .as_ref()
            .is_some_and(|p| !p.over.contains_key(&field) && p.values.contains_key(&field))
            && draft.retyped_input().is_some()
            && self
                .schema()
                .and_then(|s| s.field(draft.occurrence, field))
                .is_some_and(om_data::rules::named_number_default)
    }

    // Use the same schema check for totals and the calculation. An
    // unsupported extra input must not leave a blank first reading.
    fn supported_line_inputs(&self, draft: &RelatedDraft) -> bool {
        draft.prepared.as_ref().is_none_or(|p| {
            draft.cells.keys().all(|&id| {
                p.over.contains_key(&id)
                    || self.typed_line_field(draft, id, om_data::calc::ValueType::Text)
                    || (self.editing_line_default(draft, id) && self.typed_line_number(draft, id))
            })
        })
    }

    pub(super) fn new_line_total(&self, draft: &RelatedDraft, field: u64) -> Option<String> {
        if !draft.can_read_new_line() || !self.supported_line_inputs(draft) {
            return None;
        }
        let file = &self.s.file;
        let parent = file.occurrence?;
        let record = u64::try_from(file.window.state.record?).ok()?;
        let schema = self.schema()?;
        let result = schema.field(draft.occurrence, field)?;
        if result.class == FieldClass::Data {
            // When Set Field started the line, the initial assignment
            // and the defaulted input contribute even during entry (13.24).
            if draft.initial_number.is_some() {
                return self.new_line_value(draft, field);
            }
            if draft.matched || result.value_type != om_data::calc::ValueType::Number {
                return None;
            }
            if let Some(value) = draft.cells.get(&field) {
                if !self.typed_line_number(draft, field) {
                    return None;
                }
                return Some(
                    if draft.input_visible(field, value) || self.editing_line_default(draft, field)
                    {
                        value.clone().unwrap_or_default()
                    } else {
                        String::new()
                    },
                );
            }
        }
        self.line_result(parent, record, draft, field, LineRead::Total)
    }

    /// A new line has no stored result to fall back to during entry.
    /// Preview it for script reads without reserving a record or
    /// interfering with commit preparation.
    pub(super) fn new_line_value(&self, draft: &RelatedDraft, field: u64) -> Option<String> {
        if !draft.can_read_new_line() || !self.supported_line_inputs(draft) {
            return None;
        }
        let file = &self.s.file;
        let parent = file.occurrence?;
        let record = u64::try_from(file.window.state.record?).ok()?;
        let schema = self.schema()?;
        let result = schema.field(draft.occurrence, field)?;
        // An untouched default follows the same timing as the portal.
        // An explicit empty value still belongs to the editor (13.24).
        let (FieldClass::Data, Some(value)) = (result.class, draft.cells.get(&field)) else {
            return self.line_result(parent, record, draft, field, LineRead::Script);
        };
        let access = schema.authenticated_account.set_access.as_ref()?;
        if (draft.initial_number != Some(field) && !om_data::rules::named_number_default(result))
            || access.hides_field_id(draft.table, field)
            || !self
                .related_key(parent, record, draft.occurrence)?
                .matches(draft)
        {
            return None;
        }
        if let Some(initial) = draft.initial_number {
            if access.hides_field_id(draft.table, initial) {
                return None;
            }
        } else {
            // List sees a typed input from the first save attempt,
            // including a replacement after a refused click (13.24).
            if !draft.typed.contains(&field)
                || !(draft.input_visible(field, value) || self.editing_line_default(draft, field))
            {
                return None;
            }
        }
        Some(value.clone().unwrap_or_default())
    }

    fn line_result(
        &self,
        parent: u64,
        current: u64,
        draft: &RelatedDraft,
        field: u64,
        read: LineRead<'_>,
    ) -> Option<String> {
        use om_data::calc::ValueType;
        let related = draft.occurrence;
        let schema = self.schema()?;
        let result = schema.field(related, field)?;
        let ui = match read {
            LineRead::Script | LineRead::Total => None,
            LineRead::Display(parent) => parent,
        };
        let access = schema.authenticated_account.set_access.as_ref()?;
        let visible_number = |id| {
            !access.hides_field_id(draft.table, id)
                && schema.field(related, id).is_some_and(|f| {
                    f.class == FieldClass::Data
                        && f.value_type == ValueType::Number
                        && f.repetitions == 1
                        && !f.global
                })
        };
        let reached_save = |id| {
            draft.saved.contains_key(&id)
                || draft
                    .first_totals
                    .get(&id)
                    .is_some_and(|r| r.reached_save || r.retyping)
        };
        // Set Field shows the defaults immediately. A line begun by
        // typing a price shows them once it reaches field save (13.24).
        let defaults = (matches!(read, LineRead::Display(_)) || result.class == FieldClass::Data)
            && draft.record.is_none()
            && (draft.initial_number.is_some()
                || draft
                    .typed
                    .iter()
                    .any(|&id| visible_number(id) && reached_save(id)));
        let calculated = result.class == FieldClass::Calculation
            && result.stored
            && result.value_type == ValueType::Number
            && result.repetitions == 1;
        // A total read during the first entry remembers the missing
        // default as blank. A Text edit alone cannot start that reading.
        let early_default = !defaults
            && matches!(read, LineRead::Total)
            && result.class == FieldClass::Data
            && draft.typed.iter().any(|&id| visible_number(id));
        if !calculated
            && !((defaults || early_default)
                && !draft.cells.contains_key(&field)
                && om_data::rules::named_number_default(result))
        {
            return None;
        }
        let key = self.line_key(parent, current, related, ui)?;
        if !key.matches(draft) || access.hides_field_id(draft.table, field) {
            return None;
        }
        if defaults
            && draft
                .initial_number
                .is_some_and(|id| access.hides_field_id(draft.table, id))
        {
            return None;
        }
        if early_default {
            return Some(String::new());
        }
        if !calculated {
            return self.pending_line_value(
                draft,
                field,
                draft.cells.clone(),
                draft.typed.clone(),
                ui,
            );
        }
        let formula = result.formula.as_ref()?;
        let origin = formula.occurrence()?;
        if schema.table_of(origin)?.id != draft.table {
            return None;
        }
        let saving_row = ui.is_none()
            && draft.record.is_some()
            && self.saving_line(parent, current) == Some((related, draft.record));
        let inputs = formula.polish.field_references();
        // A second input can make the calculation available before
        // OnObjectSave. Only typing up to the assignment counts (13.24).
        let assigned_input = draft.record.is_none()
            && inputs.iter().any(|r| {
                r.field
                    .id()
                    .is_some_and(|id| draft.cells.contains_key(&id) && !draft.typed.contains(&id))
            });
        let mut cells = draft.cells.clone();
        let mut typed = draft.typed.clone();
        let mut changed = false;
        let mut visible = false;
        let mut contributing_input = false;
        for reference in inputs {
            let input = schema.field(origin, reference.field.id()?)?;
            if reference.occurrence.id()? != origin
                || reference.repetition != 1
                || input.class != FieldClass::Data
                || input.global
                || input.repetitions != 1
                || input.value_type != ValueType::Number
                || access.hides_field_id(draft.table, input.id)
            {
                return None;
            }
            // The initial quantity also feeds amounts whose other input
            // is empty, such as cost when only price was set (13.24).
            if defaults && om_data::rules::named_number_default(input) {
                changed = true;
                visible = true;
                contributing_input = true;
            }
            if !draft.cells.contains_key(&input.id) {
                continue;
            }
            changed = true;
            let entry = draft.first_totals.get(&input.id);
            // The first refused save exposed this value to the calculation
            // without marking it saved for the trigger's next invocation.
            let saved = draft.saved.get(&input.id).or_else(|| {
                entry.filter(|r| r.retyping)?;
                draft.prepared.as_ref()?.over.get(&input.id)
            });
            let show_entry = draft.record.is_none() && entry.is_some_and(|r| r.reached_save);
            contributing_input |= draft.typed.contains(&input.id)
                && (show_entry
                    || assigned_input
                    || saved.is_some()
                    || draft.assigned_inputs.contains_key(&input.id));
            // Hide only the entry in progress. Other inputs may already
            // have been saved on field exit or assigned by Set Field.
            let assigned = draft.record.is_none() && entry.is_some_and(|r| r.assigned);
            if !saving_row && !show_entry && !assigned && draft.typed.contains(&input.id) {
                if let Some(saved) = saved.or_else(|| draft.assigned_inputs.get(&input.id)) {
                    cells.insert(input.id, saved.clone());
                } else {
                    cells.remove(&input.id);
                    typed.remove(&input.id);
                    continue;
                }
            }
            visible = true;
        }
        if !changed {
            return None;
        }
        if draft.record.is_none() && !contributing_input && draft.initial_number.is_none() {
            // Remember a blank only when the entry in progress hid the
            // input. An assignment alone on a line begun in an unrelated
            // field has no measured result and must not fix a total.
            return (!visible && matches!(read, LineRead::Total)).then(String::new);
        }
        if !visible {
            let stored = self.stored_values(draft.table, draft.record?)?;
            let text = stored
                .get(field, 1)
                .map(|value| self.text(value))
                .unwrap_or_default();
            return Some(text);
        }
        self.pending_line_value(draft, field, cells, typed, ui)
    }

    fn pending_line_value(
        &self,
        draft: &RelatedDraft,
        field: u64,
        cells: Cells,
        typed: BTreeSet<u64>,
        ui: Option<&LineParent>,
    ) -> Option<String> {
        // Use the same default or calculated value as a direct read
        // during a background save (13.24). Never prepare a second
        // record or reuse a preview over different inputs.
        if let Some(prepared) = &draft.prepared {
            if prepared.over == cells {
                return prepared.values.get(&field)?.clone();
            }
            // line_result has put back the last field save or omitted
            // the default still being edited. Check both inputs before
            // computing over that copy, without reserving another record.
            let input = draft.retyped_input()?;
            if !self.typed_line_number(draft, input) || !self.supported_line_inputs(draft) {
                return None;
            }
        }
        let state = &self.s.file.window.state;
        let write = om_data::ScriptWrite {
            layout: ui.map(|p| p.layout).or(state.layout)?,
            table: Some(draft.table),
            record: draft.record.map(i64::try_from).transpose().ok()?,
            cells,
            typed,
            privilege_set: self.privilege_set_name(),
            ..Default::default()
        };
        let session = ui.map_or(state.uncommitted.session, |p| p.session);
        let pending = self.pending_values(write, Vec::new(), session)?;
        if pending.unknown.contains(&field) || pending.unavailable.contains(&field) {
            return None;
        }
        let text = pending
            .values
            .get(&field)
            .cloned()
            .flatten()
            .unwrap_or_default();
        Some(text)
    }

    /// Pending first match for the window's current record. The current
    /// global key still has to match the one copied into the draft.
    pub(super) fn first_related_draft(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
    ) -> Option<usize> {
        let state = &self.s.file.window.state;
        if Some(occurrence) != self.s.file.occurrence || state.record != i64::try_from(record).ok()
        {
            return None;
        }
        let (index, draft) = state
            .uncommitted
            .related
            .iter()
            .enumerate()
            .find(|(_, draft)| {
                draft.occurrence == related
                    && draft.first_related_key.is_some()
                    && draft.record.is_none()
                    && !draft.deleted
            })?;
        let (source, key, _) = self.first_related_match_fields(related, draft.table)?;
        if draft.first_related_key != Some(key) {
            return None;
        }
        let value = draft.cells.get(&key)?.as_deref()?;
        let global = self
            .file(|f| f.field_value(occurrence, record, source, 1))?
            .ok()?;
        matches!(global, Value::Text(text) if text.as_str() == value).then_some(index)
    }

    pub(super) fn related_creation_numbers(&mut self) -> BTreeMap<usize, RecordNumber> {
        let mut numbers = self.begun_record_numbers();
        let state = &self.s.file.window.state;
        let [draft] = state.uncommitted.related.as_slice() else {
            return numbers;
        };
        if draft.first_related_key.is_none()
            || !self.has_stored_related_parent()
            || !draft
                .prepared
                .as_ref()
                .is_some_and(|prepared| prepared.over == draft.cells)
        {
            return numbers;
        }
        if let Some((occurrence, record)) = self
            .s
            .file
            .occurrence
            .zip(state.record.and_then(|record| u64::try_from(record).ok()))
        {
            if self.first_related_draft(occurrence, record, draft.occurrence) == Some(0)
                && self
                    .file(|f| f.related_records(occurrence, record, draft.occurrence))
                    .is_some_and(|rows| rows.is_ok_and(|rows| rows.is_empty()))
            {
                if let Some((_, _, position)) =
                    self.first_related_match_fields(draft.occurrence, draft.table)
                {
                    numbers.insert(0, position);
                }
            }
        }
        numbers
    }

    /// The draft cell of the target resolved before an Insert upload.
    pub(super) fn related_draft_cell_at(
        &self,
        target: Target,
        table: u64,
        cell: u64,
    ) -> Option<String> {
        let related = &self.s.file.window.state.uncommitted.related;
        let draft = match target {
            Target::Draft(i) => related.get(i)?,
            Target::Record(record) => related
                .iter()
                .find(|d| d.table == table && d.record == Some(record))?,
            Target::Create => return None,
        };
        draft.cells.get(&cell).cloned().flatten()
    }

    fn release_removed_containers(&mut self, removed: impl Fn(&RelatedDraft) -> bool) {
        let references = self.related_container_releases(removed);
        self.release_related_containers(references);
    }

    /// Check ownership while the provider still holds its transaction.
    /// Commit or rollback will settle the provider's own acquisitions.
    pub(super) fn related_container_releases(
        &mut self,
        removed: impl Fn(&RelatedDraft) -> bool,
    ) -> Vec<(u64, String)> {
        let mut references = self.related_container_drafts(removed);
        if !references.is_empty() {
            self.leave_provider_owned(&mut Vec::new(), &mut references);
        }
        references
    }

    pub(super) fn release_related_containers(&mut self, references: Vec<(u64, String)>) {
        for (table, reference) in references {
            let _ = self.p().adjust_related_container(table, &reference, -1);
        }
    }

    /// The container references held by the selected related drafts, by base table.
    pub(super) fn related_container_drafts(
        &self,
        selected: impl Fn(&RelatedDraft) -> bool,
    ) -> Vec<(u64, String)> {
        let Some(schema) = self.schema() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let open = &self.s.file.window.state.uncommitted;
        for draft in &open.related {
            if !selected(draft) {
                continue;
            }
            let Some(table) = schema.table(draft.table) else {
                continue;
            };
            let cells = if draft.deleted {
                let Some(cells) = open.deleted_row_containers.get(&draft.key) else {
                    continue;
                };
                cells
            } else {
                &draft.cells
            };
            for (cell, value) in cells {
                let container = table
                    .fields
                    .values()
                    .any(|f| f.id == *cell && f.value_type == om_data::calc::ValueType::Container);
                if let Some(value) = value.as_ref().filter(|_| container) {
                    if om_data::containers::reference(value).is_some() {
                        out.push((draft.table, value.clone()));
                    }
                }
            }
        }
        out
    }

    /// The draft `key` names, as a write's target: missing (101) once it
    /// is gone.
    fn draft_target(&self, key: crate::scripting::DraftKey) -> Result<Target, HostError> {
        self.s
            .file
            .window
            .state
            .uncommitted
            .draft_index(key)
            .map(Target::Draft)
            .ok_or(HostError::Error(ErrorCode::RECORD_MISSING))
    }

    /// Set Field and Go to Related Record must follow the same line as
    /// the field reference. An empty row has no item, even when the
    /// parent has items on other lines (script-runtime.md 13.24).
    pub(super) fn item_through_row(&mut self, row: PortalRow, related: u64) -> HostResult<u64> {
        self.check_row_order(row.occurrence)?;
        let id = self
            .active_row_record(row.occurrence)?
            .ok_or(ErrorCode::RECORD_MISSING)?;
        if row.identity.is_some_and(|saved| saved != Row::Record(id)) {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        self.related_record(row.occurrence, id, related, 0)
            .map_err(|_| HostError::Error(RELATIONSHIP_MISSING))?
            .ok_or(HostError::Error(ErrorCode::RECORD_MISSING))
    }

    pub(super) fn related_target(&mut self, occurrence: u64) -> Result<Target, HostError> {
        let current = self
            .s
            .file
            .occurrence
            .ok_or(HostError::Error(ErrorCode::RECORD_MISSING))?;
        if let Some(active) = self.s.file.window.state.portal {
            if active.occurrence == occurrence {
                if let Some(portal) = self.portal_by_id(active.object) {
                    if let Some(record) = self.clicked_record(&portal)? {
                        return Ok(Target::Record(record));
                    }
                    match self.clicked_unsaved(&portal) {
                        Some(Row::New(key)) => return self.draft_target(key),
                        Some(Row::Creation) => return Ok(Target::Create),
                        _ => {}
                    }
                    self.check_order(&portal)?;
                    // Only row zero may fall through to the first match.
                    if active.row > 0 {
                        return match self.checked_position(&portal, active)? {
                            Row::Record(id) => Ok(Target::Record(id)),
                            Row::New(key) => self.draft_target(key),
                            Row::Creation => Ok(Target::Create),
                        };
                    }
                }
            }
        }
        let record = {
            let (window, provider) = self.wp();
            window.record_id(provider).map_err(data_error)?
        }
        .and_then(|r| u64::try_from(r).ok())
        .ok_or(HostError::Error(ErrorCode::RECORD_MISSING))?;
        let records = self
            .related_records(current, record, occurrence)
            .map_err(|_| HostError::Error(RELATIONSHIP_MISSING))?;
        if let Some(row) = self.s.file.window.state.portal.filter(|row| row.row > 0) {
            let schema = self.current_schema().ok_or(HostError::Unsupported)?;
            if schema.path_through_portal(current, row.occurrence, occurrence) {
                let item = match self.item_through_row(row, occurrence) {
                    // Creating through this line is unmeasured. Falling
                    // through to match_cells could use another line's key.
                    Err(HostError::Error(NO_RELATED_RECORD))
                        if schema.path(current, occurrence).is_some_and(|path| {
                            path.last().is_some_and(|hop| creates_through(&schema, hop))
                        }) =>
                    {
                        return Err(HostError::Unsupported);
                    }
                    result => result?,
                };
                // A deleted or no longer related item cannot be replaced
                // by whichever item now happens to be first.
                if !records.contains(&item) {
                    return Err(HostError::Unsupported);
                }
                return Ok(Target::Record(item));
            }
        }
        if let Some(first) = records.first().copied() {
            if let Some(index) = first
                .checked_sub(BEGUN_RECORD)
                .and_then(|index| usize::try_from(index).ok())
            {
                return Ok(Target::Draft(index));
            }
            return Ok(Target::Record(first));
        }
        let pending = self
            .s
            .file
            .window
            .state
            .uncommitted
            .related
            .iter()
            .position(|d| {
                d.occurrence == occurrence && d.record.is_none() && d.first_related_key.is_none()
            });
        Ok(pending.map_or(Target::Create, Target::Draft))
    }

    /// The records the user began in portals' creation rows
    /// (`RelatedDraft::begun`) take their match fields from the
    /// current record as it is now, as a script's do ([`Self::match_cells`]);
    /// a value the user typed into a match field stays. A record a step
    /// created keeps the match fields it was created with
    /// (`RelatedDraft::matched`). A relationship that does not allow
    /// creating records fails (101).
    pub(super) fn match_begun_records(&mut self) -> HostResult {
        let begun: Vec<(usize, u64)> = self
            .s
            .file
            .window
            .state
            .uncommitted
            .related
            .iter()
            .enumerate()
            .filter(|(_, d)| d.record.is_none() && d.begun.is_some() && !d.matched)
            .map(|(i, d)| (i, d.occurrence))
            .collect();
        for (index, occurrence) in begun {
            let CreationMatch { cells, parent } = self.match_cells(occurrence)?;
            let draft = &mut self.s.file.window.state.uncommitted.related[index];
            draft.creation_parent = parent;
            for (cell, value) in cells {
                let typed = draft.typed.contains(&cell)
                    && draft.cells.get(&cell).is_some_and(Option::is_some);
                if !typed {
                    draft.cells.insert(cell, value);
                    draft.matched_cells.insert(cell);
                }
            }
        }
        Ok(())
    }

    /// `Get ( RecordNumber )` of the records the commit creates from
    /// portals' creation rows, by their place in
    /// `Uncommitted::related` (`ScriptWrite::record_number`, #1038): only
    /// in the shape FileMaker Pro 26.0.3 was measured in, where a row
    /// typed into the creation row of an ordinary portal stores its place
    /// after the records related before the save (1 with none, 3 with
    /// two; auto-entry.md, "Get ( RecordNumber )"). That shape is:
    /// - one record begun in a creation row, the only record of its table
    ///   the commit writes (the window's own record too, through a
    ///   relationship to its own table);
    /// - a direct relationship from the window's stored record that does
    ///   not sort, from match fields the commit does not change, nor can
    ///   change through a calculation or auto-entry;
    /// - every portal of the occurrence on the layout neither sorts (no
    ///   `0x8`) nor filters its rows;
    /// - an account's set that views every record of the table.
    ///
    /// Any other record has none, which refuses only a write whose formula
    /// evaluates the selector.
    fn begun_record_numbers(&mut self) -> BTreeMap<usize, RecordNumber> {
        let mut numbers = BTreeMap::new();
        let open = &self.s.file.window.state.uncommitted;
        if open.new {
            return numbers;
        }
        let begun: Vec<(usize, u64, u64)> = open
            .related
            .iter()
            .enumerate()
            .filter(|(_, d)| d.record.is_none() && d.begun.is_some() && !d.matched && !d.deleted)
            // A stored record of the table changed in the same commit can
            // change which records are related (calculations see the
            // window's drafts).
            .filter(|(index, d)| {
                !open
                    .related
                    .iter()
                    .enumerate()
                    .any(|(other, o)| other != *index && o.table == d.table)
            })
            .map(|(index, d)| (index, d.occurrence, d.table))
            .collect();
        for (index, occurrence, table) in begun {
            if let Some(number) = self.begun_record_number(occurrence, table) {
                numbers.insert(index, RecordNumber::Window(number));
            }
        }
        numbers
    }

    /// [`Self::begun_record_numbers`] of the one record begun through
    /// `occurrence` (of base table `table`).
    fn begun_record_number(&mut self, occurrence: u64, table: u64) -> Option<u64> {
        if self.limits_viewing(table) || !self.plain_portals(occurrence) {
            return None;
        }
        let schema = self.schema()?.clone();
        let current = self.s.file.occurrence?;
        let path = schema.path(current, occurrence)?;
        let [hop] = path.as_slice() else {
            return None;
        };
        if hop.sorted() || !self.creation_allowed(occurrence) {
            return None;
        }
        // A changed match field relates the record to others than the
        // stored ones [I: unmeasured]: one the commit writes, or one whose
        // value the commit's changes can give it anew (a calculation, a
        // global, an auto-entered modification value, calculation or
        // lookup), whatever the commit changes.
        let own = schema.table_of(current)?;
        let state = &self.s.file.window.state;
        let parent_written = !state.drafts.is_empty() || !state.uncommitted.cells.is_empty();
        // Through a relationship to the window's own table, the window's
        // record is a record of the table the commit writes too: its edit
        // can change which records are related (a self-join).
        if own.id == table && parent_written {
            return None;
        }
        let pending = parent_written || state.uncommitted.related.len() > 1;
        let changes = |field: u64| {
            let Some(def) = own.fields.get(&field) else {
                return true;
            };
            let derived = def.class != FieldClass::Data
                || def.formula.is_some()
                || def.auto_enter.is_some()
                || def.summary.is_some()
                || def.global
                || def.options & DERIVED_ENTRY != 0;
            state.drafts.contains_key(&def.name)
                || state
                    .uncommitted
                    .cells
                    .keys()
                    .any(|cell| *cell == field || cell / 256 == field)
                || (derived && pending)
        };
        if hop.predicates.iter().any(|p| changes(p.left)) {
            return None;
        }
        let record = {
            let (window, provider) = self.wp();
            window.record_id(provider).ok()??
        };
        let record = u64::try_from(record).ok()?;
        let related = self
            .file(|f| f.related_records(current, record, occurrence))?
            .ok()?;
        u64::try_from(related.len()).ok()?.checked_add(1)
    }

    /// Whether the layout shows `occurrence` in a portal, and every
    /// portal of it there neither sorts (`0x8`) nor filters its rows.
    fn plain_portals(&mut self, occurrence: u64) -> bool {
        let Some(layout) = self.s.file.window.state.layout else {
            return false;
        };
        let Some(render) = self.render(layout) else {
            return false;
        };
        let mut shown = false;
        for object in &render.layout.objects.objects {
            let Some(def) = object.portal.as_ref() else {
                continue;
            };
            if om_layout::occurrence_id(def.table_alias_key) != Some(occurrence) {
                continue;
            }
            let calcs = &object.calcs;
            if def.flags & PORTAL_SORTS != 0
                || calcs.portal_filter.is_some()
                || calcs.undecodable.contains(&om_layout::calcs::PORTAL_FILTER)
            {
                return false;
            }
            shown = true;
        }
        shown
    }

    /// The records the user began in portals' creation rows as an ordinary
    /// commit's OnObjectSave script reads them (#1047): with their match
    /// fields from the current record ([`Self::match_begun_records`]), and
    /// with what their own file's rules enter, computed by its provider
    /// without writing anything (`DataProvider::preview_new_record`;
    /// FileMaker Pro 26.0.3 showed a new portal row's auto-entered value to
    /// that script, auto-entry.md "Get ( RecordNumber )"). A row previewed
    /// before is computed again only when its cells changed since, under the
    /// same preview; one the provider no longer holds (its file
    /// reconnected) is previewed anew. A row the provider cannot preview
    /// reads as before: what was typed, and its match fields.
    pub(crate) fn prepare_begun_records(&mut self) {
        if self.match_begun_records().is_err() {
            // The commit reports it.
            return;
        }
        let Some(layout) = self.s.file.window.state.layout else {
            return;
        };
        let begun: Vec<usize> = self
            .s
            .file
            .window
            .state
            .uncommitted
            .related
            .iter()
            .enumerate()
            .filter(|(_, d)| d.record.is_none() && d.begun.is_some() && !d.deleted)
            .map(|(index, _)| index)
            .collect();
        // A global field the user typed reaches the session only with the
        // commit (`take_typed_globals`): a preview would read the value
        // before it, which the commit does not. Nothing is previewed then,
        // and what an earlier preview showed is not shown.
        if self.typed_globals_pending() {
            for &index in &begun {
                if let Some(prepared) =
                    &mut self.s.file.window.state.uncommitted.related[index].prepared
                {
                    prepared.values.clear();
                    prepared.over.clear();
                    prepared.context = None;
                }
            }
            return;
        }
        let numbers = self.begun_record_numbers();
        let set = self.current_set_name();
        // A row's preview reads the others' (a self-join, an aggregate):
        // each pass previews again, under its own preview, the rows whose
        // cells or other records changed since, until none did. A cycle of
        // rows reading each other is cut after a pass per row.
        for _ in 0..=begun.len() {
            let mut changed = false;
            for &index in &begun {
                changed |= self.prepare_begun_record(index, layout, &numbers, &set);
            }
            if !changed {
                break;
            }
        }
        // What a row still reading changed records showed is not shown.
        for &index in &begun {
            let context = self.pending_records(index);
            let draft = &mut self.s.file.window.state.uncommitted.related[index];
            if let Some(prepared) = &mut draft.prepared {
                if prepared.over != draft.cells || prepared.context != context {
                    prepared.values.clear();
                }
            }
        }
    }

    /// [`Self::prepare_begun_records`] of the begun row at `index` in
    /// `Uncommitted::related`: whether it was previewed (again).
    fn prepare_begun_record(
        &mut self,
        index: usize,
        layout: u32,
        numbers: &BTreeMap<usize, RecordNumber>,
        set: &Option<String>,
    ) -> bool {
        let context = self.pending_records(index);
        let draft = &self.s.file.window.state.uncommitted.related[index];
        if draft
            .prepared
            .as_ref()
            .is_some_and(|prepared| prepared.over == draft.cells && prepared.context == context)
        {
            return false;
        }
        let mut write = om_data::ScriptWrite {
            layout,
            table: Some(draft.table),
            record: None,
            cells: draft.cells.clone(),
            fields: om_data::FieldChanges::new(),
            typed: draft.user_typed(),
            entered: draft.user_entered(),
            skip_validation: false,
            privilege_set: set.clone(),
            record_number: numbers.get(&index).copied(),
            prepared: draft.prepared.as_ref().map(|prepared| prepared.id),
            single_field_step: false,
            assignments: None,
            assigned_history: None,
            styled: Default::default(),
        };
        let preview_over = |host: &mut Self, write: &om_data::ScriptWrite| match &context {
            Some(pending) => host.p().preview_new_record_over(write, pending),
            None => host.p().preview_new_record(write),
        };
        let mut preview = preview_over(self, &write);
        if write.prepared.is_some()
            && preview
                .as_ref()
                .is_err_and(|e| e.code == Some(om_data::found::code::UNSUPPORTED))
        {
            write.prepared = None;
            preview = preview_over(self, &write);
        }
        let draft = &mut self.s.file.window.state.uncommitted.related[index];
        match preview {
            Ok(Some(preview)) => {
                draft.prepared = Some(PreparedDraft {
                    id: preview.id,
                    values: preview.values,
                    over: draft.cells.clone(),
                    context,
                });
                true
            }
            // It cannot be previewed now: the preview it has, if any, still
            // names its reservations, with nothing known to show.
            Ok(None) => {
                if let Some(prepared) = &mut draft.prepared {
                    prepared.values.clear();
                    prepared.over = draft.cells.clone();
                    prepared.context = context;
                }
                false
            }
            // What it showed was computed over what changed since: it is not
            // shown (the rows reading it are previewed again), and the next
            // prepare tries again; the commit reports a failure that lasts.
            Err(_) => match &mut draft.prepared {
                Some(prepared) => {
                    let shown = !prepared.values.is_empty();
                    prepared.values.clear();
                    prepared.over.clear();
                    prepared.context = None;
                    shown
                }
                None => false,
            },
        }
    }

    /// The user typed a global field into the window's record or a related
    /// record, which the session has not taken yet (`take_typed_globals`).
    fn typed_globals_pending(&self) -> bool {
        let Some(schema) = self.schema() else {
            return false;
        };
        let state = &self.s.file.window.state;
        let own = self.s.file.occurrence.and_then(|o| schema.table_of(o));
        let own_global = own.is_some_and(|table| {
            state
                .drafts
                .keys()
                .any(|name| table.fields.values().any(|f| f.global && f.name == *name))
        });
        let related_global = state.uncommitted.related.iter().any(|draft| {
            schema.table(draft.table).is_some_and(|table| {
                draft.cells.keys().any(|cell| {
                    table
                        .fields
                        .get(cell)
                        .or_else(|| table.fields.get(&(cell / 256)))
                        .is_some_and(|f| f.global)
                })
            })
        });
        own_global || related_global
    }

    /// The window's records it has not saved, besides the begun row at
    /// `except` in `Uncommitted::related`, as the preview of that row reads
    /// them (`DataProvider::preview_new_record_over`, #1063): the window's
    /// own record with what was typed or set into it, the portal rows
    /// edited through it, and the other rows begun in its portals (with what
    /// their own previews entered), each by its table's id in this file.
    /// `None` when the window holds a change they cannot say: a record to
    /// delete with the commit, or a record New Record made and has not
    /// saved yet. The preview then reads no other record, as without them.
    fn pending_records(&mut self, except: usize) -> Option<Vec<om_data::PendingRecord>> {
        let ids = self.layout_field_ids();
        let table = self.s.file.window.table;
        let record = {
            let (window, provider) = self.wp();
            window.record_id(provider).ok().flatten()
        };
        let state = &self.s.file.window.state;
        let open = &state.uncommitted;
        if open.new || open.related.iter().any(|draft| draft.deleted) {
            return None;
        }
        let mut pending = Vec::new();
        // The window's own record, its cells as its commit writes them
        // (`Window::commit`): a value no script set is the user's typing.
        let mut cells = open.cells.clone();
        let mut typed = BTreeSet::new();
        for (name, value) in &state.drafts {
            if let Some(cell) = ids.get(name).copied() {
                if open.cells.get(&cell) != Some(value) {
                    typed.insert(cell);
                }
                cells.insert(cell, value.clone());
            }
        }
        for draft in &open.related {
            if Some(draft.table) == table
                && draft.record == record.and_then(|id| u64::try_from(id).ok())
            {
                cells.extend(draft.cells.clone());
                typed.extend(draft.user_typed());
            }
        }
        if !cells.is_empty() {
            pending.push(om_data::PendingRecord {
                table: table?,
                record: Some(record?),
                cells,
                typed,
            });
        }
        for (index, draft) in open.related.iter().enumerate() {
            if index == except
                || Some(draft.table) == table
                    && draft.record == record.and_then(|id| u64::try_from(id).ok())
            {
                continue;
            }
            pending.push(om_data::PendingRecord {
                table: draft.table,
                record: match draft.record {
                    Some(record) => Some(i64::try_from(record).ok()?),
                    None => None,
                },
                cells: draft.previewed_cells(),
                typed: draft.user_typed(),
            });
        }
        Some(pending)
    }

    /// The match fields of a record created through the relationships from
    /// the window's occurrence to `occurrence`: each `=` predicate's
    /// related field takes the value of the record it is made from (Claris
    /// "Creating and changing relationships": the related record is created
    /// "based on the match field in the current table"). The relationship to
    /// `occurrence` must allow creating its records ("Allow creation of
    /// records in this table via this relationship" on that side), else
    /// 101, whatever the others allow (s49). Through more than one
    /// relationship the record is made from the first related record of the
    /// occurrence before it, along the path. Also returns the stored parent
    /// of a multi-hop draft so its commit can detect a later deletion.
    /// Missing middle records that FileMaker would create (s49), and middle
    /// records still in a draft, are unsupported here (#41).
    fn match_cells(&mut self, occurrence: u64) -> Result<CreationMatch, HostError> {
        let schema = self.schema().cloned().ok_or(HostError::Unsupported)?;
        let current = self
            .s
            .file
            .occurrence
            .ok_or(HostError::Error(ErrorCode::RECORD_MISSING))?;
        let path = schema
            .path(current, occurrence)
            .ok_or(HostError::Error(RELATIONSHIP_MISSING))?;
        let Some((hop, before)) = path.split_last() else {
            return Err(NO_RELATED_RECORD.into());
        };
        if !creates_through(&schema, hop) {
            return Err(NO_RELATED_RECORD.into());
        }
        let record = {
            let (window, provider) = self.wp();
            window.record_id(provider).map_err(data_error)?
        }
        .and_then(|r| u64::try_from(r).ok())
        .ok_or(HostError::Error(ErrorCode::RECORD_MISSING))?;
        // The record the new one is made from: the window's, else the first
        // related record of each occurrence on the way.
        let mut parent = record;
        let mut creation_parent = None;
        for between in before {
            let records = self
                .file(|f| f.related_records(between.from, parent, between.to))
                .ok_or(HostError::Unsupported)?
                .map_err(|_| HostError::Error(RELATIONSHIP_MISSING))?;
            let table = schema.table_of(between.to).ok_or(RELATIONSHIP_MISSING)?.id;
            let open = &self.s.file.window.state.uncommitted;
            let Some(next) = records.iter().copied().find(|r| !open.deletes(table, *r)) else {
                if !records.is_empty() {
                    return Err(BETWEEN_MISSING.into());
                }
                let pending = open.related.iter().any(|draft| {
                    draft.occurrence == between.to && draft.record.is_none() && !draft.deleted
                });
                return Err(if pending || creates_through(&schema, between) {
                    HostError::Unsupported
                } else {
                    BETWEEN_MISSING.into()
                });
            };
            parent = next;
            creation_parent = Some((table, parent));
        }
        let mut cells = Cells::new();
        for predicate in hop.predicates.iter().filter(|p| p.op == JoinOp::Equal) {
            let from = schema
                .field(hop.from, predicate.left)
                .ok_or(BETWEEN_MISSING)?;
            let text = if from.is_unstored_calculation() {
                let to = schema
                    .field(hop.to, predicate.right)
                    .ok_or(BETWEEN_MISSING)?;
                // A computed key must supply one scalar text value that
                // can be copied unchanged and read back as a match key.
                if from.formula.is_none()
                    || from.repetitions != 1
                    || to.class != FieldClass::Data
                    || to.global
                    || to.value_type != om_data::calc::ValueType::Text
                {
                    return Err(HostError::Unsupported);
                }
                let values = self
                    .file(|f| {
                        f.source.source_match_values(
                            f.schema,
                            hop.from,
                            parent,
                            predicate.left,
                            &f.cx_for(hop.from),
                        )
                    })
                    .ok_or(HostError::Unsupported)?
                    .map_err(|_| BETWEEN_MISSING)?;
                let [Value::Text(key)] = values.as_slice() else {
                    return Err(BETWEEN_MISSING.into());
                };
                if key.as_str().contains(VALUE_SEPARATORS) {
                    return Err(HostError::Unsupported);
                }
                key.as_str().to_owned()
            } else {
                let value = self
                    .file(|f| f.field_value(hop.from, parent, predicate.left, 1))
                    .ok_or(HostError::Unsupported)?
                    .map_err(|_| BETWEEN_MISSING)?;
                self.text(&value)
            };
            cells.insert(
                cell_of(predicate.right, 1),
                (!text.is_empty()).then_some(text),
            );
        }
        Ok(CreationMatch {
            cells,
            parent: creation_parent,
        })
    }

    /// Whether the relationship from the window's occurrence to
    /// `occurrence` allows creating its records: a direct relationship
    /// whose "Allow creation of records in this table via this
    /// relationship" is on for that side (file-metadata.md 4.1).
    pub(super) fn creation_allowed(&mut self, occurrence: u64) -> bool {
        let (Some(schema), Some(current)) = (self.schema(), self.s.file.occurrence) else {
            return false;
        };
        let Some(path) = schema.path(current, occurrence) else {
            return false;
        };
        let [hop] = path.as_slice() else {
            return false;
        };
        creates_through(schema, hop)
    }
}

/// Whether `hop`'s relationship allows creating records of its far
/// occurrence (file-metadata.md 4.1).
fn creates_through(schema: &CalcSchema, hop: &Hop) -> bool {
    schema.relationships().iter().any(|r| {
        (r.left == hop.from
            && r.right == hop.to
            && r.options & relation_option::CREATE_LEFT_TO_RIGHT != 0)
            || (r.right == hop.from
                && r.left == hop.to
                && r.options & relation_option::CREATE_RIGHT_TO_LEFT != 0)
    })
}

#[cfg(test)]
mod tests {
    use om_layout::{LayoutObject, ObjectCalcs, PortalObject};

    use super::*;

    fn portal_of(calcs: ObjectCalcs, flags: i32) -> Portal {
        let object = LayoutObject {
            id: 1,
            portal: Some(PortalObject {
                table_alias_key: 1,
                flags,
                ..PortalObject::default()
            }),
            calcs,
            ..LayoutObject::default()
        };
        portal(&object).expect("a portal")
    }

    /// The worker numbers a portal's rows in its own sort and filter order
    /// (#192): only a definition that does not read leaves it unknown.
    #[test]
    fn only_a_portal_order_that_does_not_read_is_unknown() {
        let sort = |fields: Vec<om_data::specs::SortEntry>| ObjectCalcs {
            portal_sort: Some(
                SortSpec {
                    keep_sorted: true,
                    blanks_last: false,
                    fields,
                }
                .encode(),
            ),
            ..ObjectCalcs::default()
        };
        let field = om_data::specs::SortEntry {
            field: om_data::specs::SpecField {
                occurrence: Some(0xd0_0002),
                field: 1,
                repetition: 1,
            },
            summary: None,
            value_list: None,
            descending: false,
            locale: 0,
        };
        let filter = ObjectCalcs {
            portal_filter: Some(om_formula::Formula {
                context: None,
                formatted: None,
                polish: om_formula::Expr::Empty,
            }),
            ..ObjectCalcs::default()
        };
        for flags in [0, PORTAL_SORTS] {
            assert!(!portal_of(ObjectCalcs::default(), flags).ordered);
            assert!(!portal_of(sort(Vec::new()), flags).ordered);
            assert!(!portal_of(sort(vec![field.clone()]), flags).ordered);
            let filtered = portal_of(filter.clone(), flags);
            assert!(!filtered.ordered && filtered.filtered);
        }
        // A stored order that does not read sorts only with option 0x8.
        let unread = ObjectCalcs {
            portal_sort: Some(vec![0, 0, 0]),
            ..ObjectCalcs::default()
        };
        assert!(!portal_of(unread.clone(), 0).ordered);
        assert!(portal_of(unread, PORTAL_SORTS).ordered);
        let unread_filter = portal_of(
            ObjectCalcs {
                undecodable: vec![om_layout::calcs::PORTAL_FILTER],
                ..ObjectCalcs::default()
            },
            0,
        );
        assert!(unread_filter.ordered && unread_filter.filtered);
    }
}
