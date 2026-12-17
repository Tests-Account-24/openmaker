//! A script's field writes on the desktop (script-runtime.md 13.19-13.22,
//! "Implementation notes (desktop client)", Writes): Set Field, Set Field
//! By Name and the insert, paste and replace steps go through
//! [`WorkerHost::write_field`]. As on FileMaker Server, a script's write
//! follows a script's rules, not a user's:
//!
//! - the rules checked as a value is entered (maximum characters, strict
//!   data types, range, value list) are Set Field's own errors, for a field
//!   validated Always, and the field keeps its value
//!   (`DataProvider::check_entry`);
//! - the record is committed with a script's rules
//!   (`DataProvider::write_record`): any normal field and repetition,
//!   prohibit-modification auto-entry ignored, "only during data entry"
//!   rules other than the entry rules applying, Commit Records' "Skip data
//!   entry validation";
//! - a global field takes the session's value, a calculation or summary
//!   field is 201 at Set Field;
//! - a related field writes the active portal row's record, else the
//!   first related record, else creates one when the relationship allows
//!   it ([`super::portals`]); the related records are committed with the
//!   current record;
//! - text with character styles keeps them in the current record's Text
//!   field when the record writer can store them on new text (a color
//!   alone or a size alone, `rules::new_style`); any other style, and
//!   styled text into another field, is 3 at the step (#1990). An insert
//!   step joins them with the styled text the field holds and writes the
//!   result the same way (#2389).

use om_data::calc::eval::CalcHost;
use om_data::calc::{Ctx, Text, Value};
use om_data::host::FieldClass;
use om_data::runtime::{ErrorCode, FieldRef, HostError, HostResult, Mode};

use super::portals::{InsertEditor, Target};
use super::{data_error, WorkerHost, FIELD_LOCKED};
use crate::scripting::{DraftKey, InsertedEntry, InsertedLine};

/// "Repetition number is invalid" (Set Field past the field's
/// repetitions, as on FileMaker Server).
const REPETITION_INVALID: i32 = 111;

/// The cell of repetition `repetition` of `field`: the field's id for the
/// first, `F * 256 + n` for the others (record-writes.md).
pub(crate) fn cell_of(field: u64, repetition: u32) -> u64 {
    if repetition <= 1 {
        field
    } else {
        field * 256 + u64::from(repetition)
    }
}

/// Whether `error` is an entry rule refusing a value
/// (`DataProvider::check_entry`: maximum characters 511, strict data
/// types 500-502, range 503, value list 506), not a failure to check it.
fn entry_refusal(error: &om_data::DataError) -> bool {
    use om_data::rules::error::{DATE, NOT_IN_LIST, NUMBER, RANGE, TIME, TOO_LONG};
    !error.lost
        && !error.unsupported
        && matches!(
            error.code,
            Some(DATE | TIME | NUMBER | RANGE | NOT_IN_LIST | TOO_LONG)
        )
}

/// Both Set Field steps apply local Date rules immediately. Only the
/// direct step can request ordered GetField entry and related creation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Assignment {
    SetField,
    SetFieldByName,
    Other,
}

impl WorkerHost<'_> {
    pub(super) fn assign_script_field(
        &mut self,
        field: FieldRef,
        value: &Value,
        assignment: Assignment,
    ) -> HostResult {
        self.write_field(field, value, assignment)?;
        // A step's value is no longer being typed (6.3 O2).
        if let Ok(name) = self.field_name(field) {
            let state = &mut self.s.file.window.state;
            if state.typing.as_deref() == Some(name.as_str()) {
                state.typing = None;
            }
        }
        Ok(())
    }

    /// `schema`, or, when `occurrence` waits for its related file not open
    /// yet (`CalcSchema::is_pending`), the schema after that file opens: a
    /// step writing into it opens it now, as a read does (#983,
    /// `WorkerHost::field`), and writes over the schema that has it
    /// (#1149).
    pub(super) fn open_pending(
        &mut self,
        schema: &std::sync::Arc<om_data::host::CalcSchema>,
        occurrence: u64,
    ) -> HostResult<std::sync::Arc<om_data::host::CalcSchema>> {
        if !schema.is_pending(occurrence) {
            return Ok(std::sync::Arc::clone(schema));
        }
        let _ = self
            .p()
            .calc_data(&[om_data::host::CalcNeed::Occurrence { occurrence }]);
        self.reread_schema();
        self.schema().cloned().ok_or(HostError::Unsupported)
    }

    /// Write `value` into `field` as a script step does (see the module
    /// documentation).
    pub(super) fn write_field(
        &mut self,
        field: FieldRef,
        value: &Value,
        assignment: Assignment,
    ) -> HostResult {
        self.write_field_to(field, value, assignment, None)
    }

    /// A field entered by Insert Calculated Result or Insert Text is saved
    /// on exit. Reuse an existing draft so the row keeps its identity and
    /// any other assignments through field exit and commit.
    pub(super) fn insert_portal_value(
        &mut self,
        field: FieldRef,
        editor: InsertEditor,
        value: &Value,
    ) -> HostResult {
        let InsertEditor {
            object,
            target,
            index,
        } = editor;
        let state = &self.s.file.window.state;
        let layout = state.layout.ok_or(HostError::Unsupported)?;
        let mut row = state.portal.ok_or(HostError::Unsupported)?;
        let capabilities = self.p().record_capabilities(layout).map_err(data_error)?;
        if !capabilities.can_edit_related(field.occurrence, field.field) {
            return Err(ErrorCode(FIELD_LOCKED).into());
        }
        // The editor's original is the stored text, as when the user
        // begins typing. Set Field's assignment to this field on a saved
        // row stays the editor's baseline above it, as when typing over
        // it (13.24): the window compares the entry with the assignment,
        // and totals read after the insert take the entry (`saved_input`,
        // [#1869](https://github.com/OpenMaker-Dev/openmaker/issues/1869)).
        let (original, assigned) = match target {
            Target::Record(record) => {
                let table = self
                    .schema()
                    .and_then(|schema| schema.table_of(field.occurrence))
                    .ok_or(HostError::Error(ErrorCode::FIELD_MISSING))?
                    .id;
                let stored = self
                    .stored_values(table, record)
                    .ok_or(HostError::Unsupported)?;
                let original = stored
                    .get(field.field, 1)
                    .map(|value| self.text(value))
                    .unwrap_or_default();
                let assigned = self
                    .s
                    .file
                    .window
                    .state
                    .uncommitted
                    .related
                    .get(index)
                    .and_then(|draft| draft.assigned_inputs.get(&field.field).cloned());
                (Some(original), assigned)
            }
            Target::Create | Target::Draft(_) => (None, None),
        };
        self.write_field_to(field, value, Assignment::Other, Some(target))?;
        let state = &mut self.s.file.window.state;
        let draft = state
            .uncommitted
            .related
            .get_mut(index)
            .ok_or(HostError::Unsupported)?;
        if let Some(assigned) = assigned {
            draft.assigned_inputs.insert(field.field, assigned);
        }
        if let Some(original) = original {
            let written = draft.cells.get(&field.field).cloned();
            draft.inserted.insert(
                field.field,
                InsertedEntry {
                    original,
                    key: DraftKey::fresh(),
                    scripted: None,
                    written,
                },
            );
        }
        draft.typed.insert(field.field);
        if matches!(target, Target::Draft(_)) {
            // Like typing over an assignment, keep the assigned value in
            // the calculation until this entry reaches field save (13.24).
            draft.first_totals.remove(&field.field);
        }
        if matches!(target, Target::Create) {
            draft.inserted_line = Some(InsertedLine {
                field: field.field,
                left: false,
            });
            row.identity = Some(crate::scripting::PortalIdentity::New(draft.key));
        }
        row.field = Some(object);
        row.repetition = 1;
        state.portal = Some(row);
        state.field_focus = true;
        state.select = false;
        state.selection = None;
        Ok(())
    }

    /// Other inserts with Select on require an existing related row.
    /// Into the field entered on a saved row the insert is an entry in its
    /// editor, as typing is: the field has an unsaved change that its
    /// OnObjectValidate and OnObjectSave see when it is left, and the
    /// window shows the entry in the editor. The value is still a
    /// script's: the commit applies a script's write rules to it until the
    /// user types another value into the editor. Set Field, or an insert
    /// into another row or field, is not an entry
    /// ([#1807](https://github.com/OpenMaker-Dev/openmaker/issues/1807)).
    pub(super) fn replace_related_text(&mut self, field: FieldRef, value: &Value) -> HostResult {
        let target = self.related_target(field.occurrence)?;
        if matches!(target, Target::Create) {
            return Err(HostError::Unsupported);
        }
        let entered = match target {
            Target::Record(record) if self.entered_row_field(field) == Some(record) => {
                let table = self
                    .schema()
                    .and_then(|schema| schema.table_of(field.occurrence))
                    .ok_or(HostError::Error(ErrorCode::FIELD_MISSING))?
                    .id;
                let repetition = field.repetition.max(1);
                // The editor's original is the stored text, as when the
                // user begins typing, not an earlier step's draft.
                let stored = self
                    .stored_values(table, record)
                    .ok_or(HostError::Unsupported)?;
                let original = stored
                    .get(field.field, repetition)
                    .map(|value| self.text(value))
                    .unwrap_or_default();
                Some((table, record, cell_of(field.field, repetition), original))
            }
            _ => None,
        };
        self.write_field_to(field, value, Assignment::Other, Some(target))?;
        if let Some((table, record, cell, original)) = entered {
            let related = &mut self.s.file.window.state.uncommitted.related;
            let draft = related
                .iter_mut()
                .find(|d| !d.deleted && d.table == table && d.record == Some(record))
                .ok_or(HostError::Unsupported)?;
            // The value stays a script's, committed under a script's
            // rules, until the user types another (`user_typed`).
            let scripted = draft.cells.get(&cell).cloned();
            draft.typed.insert(cell);
            draft.inserted.insert(
                cell,
                InsertedEntry {
                    original,
                    key: DraftKey::fresh(),
                    written: scripted.clone(),
                    scripted,
                },
            );
        }
        Ok(())
    }

    fn write_field_to(
        &mut self,
        field: FieldRef,
        value: &Value,
        assignment: Assignment,
        target: Option<Target>,
    ) -> HostResult {
        let direct_set_field = assignment == Assignment::SetField;
        let Some(mut schema) = self.schema().cloned() else {
            // Without a calculation schema only the layout's own fields
            // are known, by name, and written as text.
            let text = self.schemaless_text(value)?;
            let name = self.field_name(field)?;
            return self.set_named(&name, text);
        };
        if schema.field(field.occurrence, field.field).is_none() {
            schema = self.open_pending(&schema, field.occurrence)?;
        }
        let def = schema
            .field(field.occurrence, field.field)
            .ok_or(HostError::Error(ErrorCode::FIELD_MISSING))?
            .clone();
        let table = schema
            .table_of(field.occurrence)
            .ok_or(HostError::Error(ErrorCode::FIELD_MISSING))?
            .id;
        let repetition = field.repetition.max(1);
        if repetition > def.repetitions.max(1) {
            return Err(ErrorCode(REPETITION_INVALID).into());
        }
        // Repetition n of 2 to 255 is cell `field * 256 + n` (`cell_of`):
        // one past 255, or whose cell is another field's id in a malformed
        // file, names no cell of its own and would be written into another
        // field's, so it is not written (3).
        if repetition > 1
            && (repetition > 255
                || def.id.checked_mul(256).is_none()
                || schema
                    .table(table)
                    .is_some_and(|t| t.fields.contains_key(&cell_of(def.id, repetition))))
        {
            return Err(HostError::Unsupported);
        }
        // A stored time or timestamp keeps its spelling only in a field of
        // its own type or text (`Value::parsed_for_field`).
        let parsed = value.parsed_for_field(def.value_type);
        let written = parsed.as_ref().unwrap_or(value);
        let mut text = self.text(written);
        if def.global {
            // A global field holds this session's value, in Browse and
            // Find mode alike (it takes no criterion, script-runtime.md
            // 13.19): in a hosted file a client's global values are its
            // own and last until it closes the file (Claris "Global
            // fields").
            if def.value_type == om_data::calc::ValueType::Container {
                return Err(ErrorCode(FIELD_LOCKED).into());
            }
            // The session's global values are text alone (#2390), so text
            // with character styles is refused, even the global's own,
            // whose styles a plain session value would drop.
            if !self.styled_text(written).is_plain() {
                return Err(ErrorCode::UNAVAILABLE.into());
            }
            self.p()
                .set_global(table, def.id, repetition, &text)
                .map_err(data_error)?;
            // The user's draft of that repetition gives way (#185).
            self.s
                .file
                .window
                .forget_typed_cell(table, cell_of(def.id, repetition));
            *self.s.file.cache.borrow_mut() = Default::default();
            self.s.file.window.changed_data();
            return Ok(());
        }
        if self.s.file.window.state.mode == Mode::Find {
            // A summary field takes no criterion (201, 13.19); a related
            // field's criterion is named `Occurrence::Field`.
            if def.class == FieldClass::Summary {
                return Err(ErrorCode(FIELD_LOCKED).into());
            }
            let name = self.find_field_name(field)?;
            return self.set_criterion(&name, text);
        }
        if def.class != FieldClass::Data {
            // Set Field into a calculation or summary field (13.10).
            return Err(ErrorCode(FIELD_LOCKED).into());
        }
        let related = self.is_related(field.occurrence);
        if def.value_type == om_data::calc::ValueType::Container {
            // Text with character styles is no container data and would
            // replace the field's data as plain text: refused before the
            // field changes (#1990).
            if !matches!(value, Value::Container(_)) && !self.styled_text(value).is_plain() {
                return Err(ErrorCode::UNAVAILABLE.into());
            }
            // Container data is written through the field's library, not
            // as text (containers.md).
            if repetition > 1 {
                return Err(HostError::Unsupported);
            }
            if related {
                let Value::Container(data) = value else {
                    return Err(HostError::Unsupported);
                };
                if !direct_set_field || def.options & 0x1000 != 0 {
                    return Err(HostError::Unsupported);
                }
                return self.set_related_container(field, table, data);
            }
            return self.set_container(&def.name, value.clone());
        }
        // The record writer stores styles on the current record's Text
        // fields only, and a script's transaction would hold them with its
        // latest write alone (`DataProvider::write_record`). A history
        // assignment below writes its own style. The commit compares the
        // current record's styles with its stored cell, a new record's
        // with none. A related field or portal row's record is found only
        // when it is written below, so its styled text is not compared
        // with another record's cell and is refused even if it matches.
        let state = &self.s.file.window.state;
        let elsewhere = related || target.is_some();
        let saved = state
            .record
            .filter(|_| !state.uncommitted.new && !elsewhere);
        let styled = self.new_styles(written, |host| {
            saved
                .and_then(|record| u64::try_from(record).ok())
                .and_then(|record| host.stored_values(table, record))
                .and_then(|stored| stored.get(def.id, repetition).cloned())
        });
        if !matches!(styled, Ok(None))
            && (def.value_type != om_data::calc::ValueType::Text
                || elsewhere
                || self.s.file.transaction.is_some())
        {
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        let cell = cell_of(def.id, repetition);
        if !cfg!(any(target_os = "ios", target_os = "android"))
            && matches!(
                assignment,
                Assignment::SetField | Assignment::SetFieldByName
            )
            && Some(field.occurrence) == self.s.file.occurrence
            && def.value_type == om_data::calc::ValueType::Date
            && !schema.locale_unreadable
            && schema.table_context(table).is_none()
            && !(self.s.file.transaction.is_some() && self.s.file.transaction_skips_auto_entry)
            && self.p().local_path().is_some()
        {
            let today = om_data::host::session::today(om_provider::local_utc_offset());
            if let Some(clamped) =
                om_data::rules::scripted_date_self_clamp(&def, &text, &schema.locale, today)
                    .map_err(data_error)?
            {
                text = clamped;
            }
        }
        if def.value_type == om_data::calc::ValueType::Timestamp {
            if let Some(dated) =
                om_data::rules::scripted_timestamp(&schema, table, &text).map_err(data_error)?
            {
                text = dated;
            }
        }
        // Both Set Field steps store a valid date given as text in the
        // file's format (#1464). A date read from a Date field keeps its
        // stored spelling, as OpenMaker Server's `to_stored` keeps it.
        // The day is the one this host's calculations use, so the two-digit
        // year window is theirs.
        let formatted = (def.value_type == om_data::calc::ValueType::Date
            && matches!(value, Value::Text(_))
            && matches!(
                assignment,
                Assignment::SetField | Assignment::SetFieldByName
            ))
        .then(|| om_data::rules::scripted_date(&schema, table, &text, self.today))
        .flatten();
        if !text.is_empty() {
            self.p()
                .check_entry(table, cell, &text)
                .map_err(|e| self.failed(e))?;
        }
        // The entry checks read the date as given: a two-digit year fails
        // a four-digit-year rule (script oracle s18). Commit checks the
        // stored spelling again, so Set Field checks it too. When the rules
        // refuse only that spelling (not the one a text field's value list
        // holds), the field keeps the given text, but only when it is the
        // same date under the same index key; else the stored spelling's
        // refusal is Set Field's and the draft is unchanged: `1/2/26` past
        // a six-character limit is 511, since the value index keys no
        // two-digit year and a find would miss it. OpenMaker's choice;
        // FileMaker is unmeasured (script-runtime.md 13.21,
        // [#2278](https://github.com/OpenMaker-Dev/openmaker/issues/2278)).
        // Any other error, such as a failed read of a value list's source,
        // fails the step before the draft changes.
        if let Some(date) = formatted {
            let locale = schema
                .table_context(table)
                .map_or(&schema.locale, |file| &file.locale);
            match self.p().check_entry(table, cell, &date) {
                Ok(()) => text = date,
                Err(e)
                    if entry_refusal(&e)
                        && om_data::rules::same_typed_value(
                            def.value_type,
                            &text,
                            &date,
                            locale,
                            self.today,
                        ) => {}
                Err(e) => return Err(self.failed(e)),
            }
        }
        if let Some(target) = target {
            return self.set_related_target(
                target,
                field.occurrence,
                table,
                cell,
                text,
                assignment,
            );
        }
        if related {
            return self.set_related(field.occurrence, table, cell, text, assignment);
        }
        let (ordered, force_edit) = if assignment != Assignment::Other
            && Some(field.occurrence) == self.s.file.occurrence
        {
            self.p()
                .ordered_script_entry(table, cell, assignment == Assignment::SetFieldByName)
        } else {
            (false, false)
        };
        let state = &self.s.file.window.state;
        // A typed or self-related draft value could be read by Set Field
        // before a later script step overwrites it in the current row.
        let record = state.record.and_then(|id| u64::try_from(id).ok());
        let ordered = ordered
            && !record.is_some_and(|record| {
                state
                    .uncommitted
                    .related
                    .iter()
                    .any(|draft| draft.table == table && draft.record == Some(record))
            })
            && schema.table(table).is_some_and(|table| {
                state.drafts.iter().all(|(name, value)| {
                    table
                        .fields
                        .values()
                        .find(|def| def.name == *name)
                        .is_some_and(|def| state.uncommitted.cells.get(&def.id) == Some(value))
                })
            });
        let name = (repetition == 1).then_some(def.name.as_str());
        // A styled history can replace itself during Set Field and again
        // at Commit. Keep the first result with this record's draft.
        let scope = self
            .commit_scope
            .as_ref()
            .filter(|scope| {
                scope.file == self.s.file.id
                    && direct_set_field
                    && Some(field.occurrence) == self.s.file.occurrence
                    && def.auto_enter.is_some()
                    && value.as_text().is_some_and(|t| !t.is_plain())
                    && !state.uncommitted.new
                    && state.uncommitted.related.is_empty()
                    && self.s.file.transaction.is_none()
            })
            .map(|scope| scope.locals.clone());
        let (window, provider) = self.wp();
        let assigned = match (scope, window.state.record) {
            (Some(locals), Some(record)) => provider
                .assign_history(
                    table,
                    record,
                    cell,
                    &window.state.uncommitted.cells,
                    value,
                    &locals,
                )
                .map_err(data_error)?,
            _ => None,
        };
        if let Some(assignment) = &assigned {
            text = assignment.text().to_owned();
        }
        let styled = match assigned {
            Some(_) => None,
            None => styled?,
        };
        if styled
            .as_ref()
            .is_some_and(|styled| styled.as_str() != text)
        {
            return Err(HostError::Unsupported);
        }
        window
            .set_cell(
                provider,
                name,
                cell,
                text,
                (ordered, force_edit && ordered || assigned.is_some()),
            )
            .map_err(data_error)?;
        if assigned.is_some() {
            window.state.uncommitted.assigned_history = assigned;
        }
        if let Some(styled) = styled {
            window.state.uncommitted.styled.insert(cell, styled);
        }
        Ok(())
    }

    /// `value`'s text with its character styles, as [`Self::text`] gives
    /// its text.
    pub(super) fn styled_text(&self, value: &Value) -> Text {
        value.to_text(&Ctx::new(CalcHost::locale(self), CalcHost::today(self)))
    }

    /// The text `value` gives a layout field written by name with no
    /// calculation schema, which takes text alone: text with character
    /// styles is refused (3) rather than saved plain (#1990). A Find
    /// criterion takes the text.
    pub(super) fn schemaless_text(&self, value: &Value) -> HostResult<String> {
        if self.s.file.window.state.mode != Mode::Find && !self.styled_text(value).is_plain() {
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        Ok(self.text(value))
    }

    /// The styled text `value` gives a field for its commit to write
    /// (`ScriptWrite::styled`, #1990), compared with what the field holds,
    /// read by `held` only for styled text: `None` for text with no styles,
    /// or the text and styles it holds, which a write leaves as they are.
    /// Refused (3): the held text in other styles, as a calculation that
    /// changes only the formatting of its text is (record-writes.md), and
    /// a style the record writer cannot store on new text
    /// (`rules::new_style`).
    fn new_styles(
        &mut self,
        value: &Value,
        held: impl FnOnce(&mut Self) -> Option<Value>,
    ) -> HostResult<Option<Text>> {
        let styled = self.styled_text(value);
        if styled.is_plain() {
            return Ok(None);
        }
        if let Some(held) = held(self) {
            let held = self.styled_text(&held);
            if held == styled {
                return Ok(None);
            }
            if held.as_str() == styled.as_str() {
                return Err(ErrorCode::UNAVAILABLE.into());
            }
        }
        let writable = styled
            .styled_runs()
            .iter()
            .all(|(_, style)| om_data::rules::new_style(style).is_some());
        if !writable {
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        Ok(Some(styled))
    }

    /// An insert of `value` into the layout's field `name`, which holds
    /// `current`, when the value's text has character styles
    /// ([#2389](https://github.com/OpenMaker-Dev/openmaker/issues/2389)):
    /// the field, the text it holds with its styles and the inserted text
    /// with its styles, for the caller to join and write as Set Field
    /// writes styled text ([`Self::write_field`]). `None` for text with no
    /// styles, and in Find mode, whose criterion takes the text: the
    /// caller inserts the text. A field reached by name alone takes text
    /// alone, so styled text is 3 there, and so is an insert that keeps
    /// stored text whose formatting its value does not carry exactly, or
    /// whose record could not be read, which the write would restyle.
    pub(super) fn styled_insert(
        &mut self,
        name: &str,
        value: &Value,
        current: &str,
        select_all: bool,
        focused: bool,
    ) -> HostResult<Option<(FieldRef, Text, Text)>> {
        // A styled value is text, which `Value::parsed_for_field` leaves
        // as it is.
        let inserted = self.styled_text(value);
        if inserted.is_plain() || self.s.file.window.state.mode == Mode::Find {
            return Ok(None);
        }
        let field = self.own_field(name).ok_or(ErrorCode::UNAVAILABLE)?;
        let held = match self.held_styles(field, current) {
            Some(held) => held,
            // Nothing is lost when the insert replaces all of it.
            None => {
                let len = current.chars().count();
                if self.replaced(len, select_all, focused).1 < len {
                    return Err(ErrorCode::UNAVAILABLE.into());
                }
                Text::plain(current)
            }
        };
        Ok(Some((field, held, inserted)))
    }

    /// The text with its character styles that the current record's
    /// `field` holds as `current`: the styled text a step left in the
    /// draft, else the stored cell's while the field holds the stored
    /// text, else `current` alone, which a write of text alone or the
    /// user's typing gave it. `None` for stored text whose value does not
    /// carry its formatting exactly (`RecordValues::inexact_styles`: a
    /// color's alpha, paragraph styles, a form the record writer does not
    /// read), and when the saved record cannot be read: its text may be
    /// the stored cell's, whose runs the write would drop.
    fn held_styles(&self, field: FieldRef, current: &str) -> Option<Text> {
        let repetition = field.repetition.max(1);
        let state = &self.s.file.window.state;
        let draft = state
            .uncommitted
            .styled
            .get(&cell_of(field.field, repetition));
        if let Some(styled) = draft.filter(|styled| styled.as_str() == current) {
            return Some(styled.clone());
        }
        let saved = state
            .record
            .filter(|_| !state.uncommitted.new)
            .and_then(|record| u64::try_from(record).ok());
        let Some(record) = saved else {
            return Some(Text::plain(current));
        };
        let table = self
            .schema()
            .and_then(|schema| schema.table_of(field.occurrence))?
            .id;
        let stored = self.stored_values(table, record)?;
        let held = stored.get(field.field, repetition);
        match held.map(|held| self.styled_text(held)) {
            Some(held) if held.as_str() == current => {
                (!stored.inexact_styles(field.field, repetition)).then_some(held)
            }
            _ => Some(Text::plain(current)),
        }
    }

    /// Write `text` into field `name` of the layout's table (the insert,
    /// paste and replace steps, Set Field By Name), as
    /// [`Self::write_field`] does.
    pub(super) fn write_named(&mut self, name: &str, text: String) -> HostResult {
        if self.s.file.window.state.mode == Mode::Find {
            return self.set_criterion(name, text);
        }
        let Some(field) = self.own_field(name) else {
            return self.set_named(name, text);
        };
        self.write_field(field, &Value::text(text), Assignment::Other)
    }

    /// The text a step inserts or replaces for `value` in `field`, or in
    /// the layout's field `name`: a stored time or timestamp keeps its
    /// spelling only in a field of its own type or text, as Set Field
    /// writes it (`Value::parsed_for_field`).
    pub(super) fn written_text(
        &self,
        field: Option<FieldRef>,
        name: &str,
        value: &Value,
    ) -> String {
        let ty = self.schema().and_then(|schema| {
            let def = match field {
                Some(field) => schema.field(field.occurrence, field.field),
                None => schema
                    .table_of(self.s.file.occurrence?)?
                    .fields
                    .values()
                    .find(|f| f.name == name),
            };
            def.map(|def| def.value_type)
        });
        match ty.and_then(|ty| value.parsed_for_field(ty)) {
            Some(parsed) => self.text(&parsed),
            None => self.text(value),
        }
    }

    /// The layout's field named `name` as a step's target.
    fn own_field(&mut self, name: &str) -> Option<FieldRef> {
        let occurrence = self.s.file.occurrence?;
        let schema = self.schema()?.clone();
        let def = schema
            .table_of(occurrence)?
            .fields
            .values()
            .find(|f| f.name == name)?;
        Some(FieldRef {
            occurrence,
            field: def.id,
            repetition: 1,
        })
    }

    /// Whether a field of `occurrence` belongs to a related record rather
    /// than the current one: another occurrence the window's reaches
    /// through relationships (a self-join included). An occurrence of the
    /// same table without a path writes the current record.
    pub(super) fn is_related(&mut self, occurrence: u64) -> bool {
        let Some(current) = self.s.file.occurrence else {
            return false;
        };
        if occurrence == current {
            return false;
        }
        let Some(schema) = self.schema() else {
            return false;
        };
        if schema.path(current, occurrence).is_some() {
            return true;
        }
        let same_table = schema
            .table_of(current)
            .zip(schema.table_of(occurrence))
            .is_some_and(|(a, b)| a.id == b.id);
        !same_table
    }

    /// A Find mode criterion of the current request.
    fn set_criterion(&mut self, name: &str, text: String) -> HostResult {
        let (window, provider) = self.wp();
        window.set(provider, name, text, false).map_err(data_error)
    }
}
