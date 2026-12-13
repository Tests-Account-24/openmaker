//! Source-side calculated relationship keys. A target's match fields
//! continue to be read from storage, so this does not invent indexes for
//! unstored target calculations.

use std::collections::BTreeSet;
use std::sync::Arc;

use om_calc::eval::{evaluate, Context, Variables};
use om_calc::{CalcError, Ctx, Value, ValueType};
use om_formula::{Expr, Field, Opcode};

use super::session::selector;
use super::{
    CalcSchema, CalcSource, FieldClass, FileCalc, FileHost, ReadDepth, Recorder, SessionInfo,
};

/// Nonempty repetitions of `field` on the source record of a relationship.
/// Uses the normal field evaluator (types, repetitions, empty-input rule,
/// custom functions and formula context), with a provider's session when
/// supplied. A circular key is bounded by the host's normal read limit.
///
/// This record-only host has no script variables, window state or dynamic
/// evaluation context. Such dependencies (including in nested fields,
/// custom functions and untaken branches) are refused with error 1225,
/// rather than silently evaluating them with empty/default session state.
pub fn source_match_values<S: CalcSource + ?Sized>(
    source: &S,
    schema: &CalcSchema,
    occurrence: u64,
    record: u64,
    field: u64,
    cx: &Ctx,
    session: Option<&SessionInfo>,
) -> Result<Vec<Value>, CalcError> {
    let Some(def) = schema.field(occurrence, field) else {
        // Its occurrence waits for its file or its table's fields: asked
        // for, the key waits (1224).
        if schema.is_pending(occurrence) {
            source.need_occurrence(occurrence);
            return Err(CalcError::from_code(1224).expect("nonzero"));
        }
        return Err(CalcError::FIELD_MISSING);
    };
    if def.class == FieldClass::Summary {
        return Err(unsupported());
    }
    let _depth = ReadDepth::enter().ok_or(CalcError::OUT_OF_MEMORY)?;
    let mut keys = KeyContext::default();
    keys.field(schema, occurrence, field, session.is_some(), 0)?;
    // A field the key's formula reads of an occurrence still waiting: each
    // is asked for, and the key waits rather than reading it missing.
    if !keys.waiting.is_empty() {
        for &waiting in &keys.waiting {
            source.need_occurrence(waiting);
        }
        return Err(CalcError::from_code(1224).expect("nonzero"));
    }
    // A sized forwarding source lets the default CalcSource method also
    // work through a trait object. Recorder forwards pending-data counts.
    let recorder = Recorder::new(source);
    let fallback = SessionInfo {
        file_name: schema.file_name.clone(),
        ..Default::default()
    };
    let (mut locals, mut globals) = (Variables::new(), Variables::new());
    let mut host = FileHost::new(
        FileCalc::new(schema, &recorder, cx.today),
        session.unwrap_or(&fallback),
        &mut locals,
        &mut globals,
    );
    let reference = Expr::Field(Field::new(occurrence, field, true));
    let mut values = Vec::new();
    for repetition in 1..=def.repetitions.max(1) {
        let before = source.pending();
        let result = evaluate(
            &reference,
            &mut host,
            &Context {
                repetition,
                ..Context::record(occurrence, record)
            },
        );
        if source.pending().reads > before.reads {
            return Err(CalcError::from_code(1224).expect("nonzero"));
        }
        if result.value.is_invalid() {
            return Err(result.error.unwrap_or(CalcError::UNKNOWN));
        }
        if !result.value.is_empty() {
            values.push(result.value);
        }
    }
    Ok(values)
}

fn unsupported() -> CalcError {
    CalcError::from_code(1225).expect("nonzero")
}

/// Check dependencies before running anything: an IsValid/If fallback must
/// not turn unavailable session state into an apparently valid match key.
/// Expression traversal is iterative; field/function recursion is bounded
/// and each definition is visited only once, including recursive functions.
#[derive(Default)]
struct KeyContext {
    fields: BTreeSet<(u64, u64)>,
    functions: BTreeSet<u64>,
    /// Occurrences a field it read waits on ([`CalcSchema::is_pending`]).
    waiting: BTreeSet<u64>,
}

impl KeyContext {
    fn field(
        &mut self,
        schema: &CalcSchema,
        occurrence: u64,
        field: u64,
        session: bool,
        depth: u32,
    ) -> Result<(), CalcError> {
        if !self.fields.insert((occurrence, field)) {
            return Ok(());
        }
        let Some(def) = schema.field(occurrence, field) else {
            if schema.is_pending(occurrence) {
                self.waiting.insert(occurrence);
                return Ok(());
            }
            return Err(CalcError::FIELD_MISSING);
        };
        if def.class == FieldClass::Summary {
            return Err(unsupported());
        }
        if def.is_unstored_calculation() {
            let formula = def.formula.as_ref().ok_or(unsupported())?;
            self.expression(schema, &formula.polish, session, depth + 1)?;
        }
        Ok(())
    }

    fn expression(
        &mut self,
        schema: &CalcSchema,
        expression: &Expr,
        session: bool,
        depth: u32,
    ) -> Result<(), CalcError> {
        if depth > 64 {
            return Err(CalcError::OUT_OF_MEMORY);
        }
        let mut stack = vec![expression];
        while let Some(expr) = stack.pop() {
            match expr {
                Expr::Variable(_)
                | Expr::Evaluate { .. }
                | Expr::GetField { .. }
                | Expr::PluginCall { .. } => return Err(unsupported()),
                Expr::Get(selector) if !supported_get(*selector, session) => {
                    return Err(unsupported())
                }
                Expr::Field(field) | Expr::FieldRef(field) => self.field(
                    schema,
                    field.occurrence.id().ok_or(CalcError::FIELD_MISSING)?,
                    field.field.id().ok_or(CalcError::FIELD_MISSING)?,
                    session,
                    depth + 1,
                )?,
                Expr::CustomCall { function, args, .. } => {
                    let id = function.id().ok_or(unsupported())?;
                    if self.functions.insert(id) {
                        let function = schema.custom_function(id).ok_or(unsupported())?;
                        self.expression(schema, &function.body, session, depth + 1)?;
                    }
                    stack.extend(args);
                }
                // SQL can name unstored fields dynamically. Layout-object
                // answers require the GUI's current layout and focus.
                Expr::Call { op, .. } if matches!(op.0, 2301 | 2302 | 2312) => {
                    return Err(unsupported())
                }
                Expr::Call { args, .. } | Expr::List(args) => stack.extend(args),
                Expr::Case(pairs) => stack.extend(pairs.iter().flat_map(|(a, b)| [a, b])),
                Expr::Choose { test, results } => {
                    stack.push(test);
                    stack.extend(results);
                }
                Expr::Let { bindings, body } => {
                    stack.extend(bindings);
                    stack.push(body);
                }
                Expr::While {
                    initial,
                    condition,
                    logic,
                    result,
                } => {
                    stack.extend(initial);
                    stack.push(condition);
                    stack.extend(logic);
                    stack.push(result);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn supported_get(get: u8, session: bool) -> bool {
    match get {
        selector::FILE_NAME | selector::FILE_LOCALE_ELEMENTS | selector::LAYOUT_COUNT
            | selector::TOTAL_RECORD_COUNT | selector::RECORD_ID
            | selector::RECORD_MODIFICATION_COUNT | 68 /* CalculationRepetitionNumber */ => true,
        selector::APPLICATION_VERSION | selector::HOST_APPLICATION_VERSION
            | selector::ACCOUNT_NAME | selector::USER_NAME | selector::HOST_NAME
            | selector::FILE_PATH | selector::MULTI_USER_STATE | selector::NETWORK_PROTOCOL
            | selector::SYSTEM_LANGUAGE | selector::APPLICATION_LANGUAGE | selector::SYSTEM_VERSION
            | selector::SYSTEM_PLATFORM | selector::DEVICE | selector::APPLICATION_ARCHITECTURE
            | selector::SYSTEM_LOCALE_ELEMENTS | selector::CURRENT_DATE | selector::CURRENT_TIME
            | selector::CURRENT_TIMESTAMP | selector::CURRENT_TIME_UTC_MILLISECONDS
            | selector::CURRENT_TIME_UTC_MICROSECONDS | selector::DB_ENGINE_VERSION
            | selector::UUID | selector::UUID_NUMBER | selector::ACCOUNT_TYPE => session,
        _ => false,
    }
}

/// A direct aggregate whose source Date calculation needs the local window.
/// Only the aggregate evaluator opts in. Record-only sources, relationship
/// writes, and the provider's shared related-set cache never use this key.
pub struct WindowMatch {
    from: u64,
    to: u64,
    field: u64,
    repetitions: u32,
    panel: bool,
}

impl WindowMatch {
    /// Identify the source without running the formula. Leave ordinary
    /// aggregates on the provider's indexed path.
    pub fn for_aggregate(schema: &CalcSchema, from: u64, to: u64, target: u64) -> Option<Self> {
        if cfg!(any(target_os = "ios", target_os = "android")) {
            return None;
        }
        let left = schema.table_of(from)?;
        if !left
            .fields
            .values()
            .any(|f| f.global && f.repetitions > 1 && f.is_unstored_calculation())
        {
            return None;
        }
        let right = schema.table_of(to)?;
        if [left.id, right.id]
            .iter()
            .any(|id| schema.table_file(*id).unwrap_or_default() != 0)
            || !readable(schema, right.id, target)
            || !(1..=255).contains(&right.fields.get(&target)?.repetitions)
        {
            return None;
        }
        let path = schema.path(from, to)?;
        let [hop] = path.as_slice() else { return None };
        if hop.predicates.len() > 16 {
            return None;
        }
        let mut key = None;
        for p in &hop.predicates {
            let a = left.fields.get(&p.left)?;
            let b = right.fields.get(&p.right)?;
            if p.op != super::JoinOp::Equal
                || !readable(schema, left.id, p.left)
                || !stored_target(schema, right.id, b)
                || a.class == FieldClass::Summary
                || a.value_type == ValueType::Container
                || a.repetitions > 255
            {
                return None;
            }
            if !a.is_unstored_calculation() {
                if a.repetitions != 1 {
                    return None;
                }
                continue;
            }
            let formula = a.formula.as_ref()?;
            if key.is_some()
                || !a.global
                || a.repetitions < 2
                || a.value_type != ValueType::Date
                || a.value_type != b.value_type
                || formula.occurrence() != Some(from)
            {
                return None;
            }
            let panel = window_date(schema, from, &formula.polish)?;
            key = Some(Self {
                from,
                to,
                field: a.id,
                repetitions: a.repetitions,
                panel,
            });
        }
        if let Some(sort) = &hop.sort {
            if sort.fields.len() > 16 {
                return None;
            }
            for entry in &sort.fields {
                let field = right.fields.get(&entry.field.field)?;
                if entry.summary.is_some()
                    || entry.value_list.is_some()
                    || entry
                        .field
                        .occurrence
                        .is_some_and(|o| schema.table_of(o).map(|t| t.id) != Some(right.id))
                    || u32::from(entry.field.repetition.max(1)) > field.repetitions
                    || !stored_target(schema, right.id, field)
                {
                    return None;
                }
            }
        }
        key
    }

    /// Run each repetition with the previous one's assignments, discarding
    /// them all at the end. A variable snapshot omits pending assignments,
    /// so wait for those before copying it.
    pub fn records(
        &self,
        file: &FileCalc<'_>,
        record: u64,
        session: &SessionInfo,
        vars: (&Variables, &Variables),
    ) -> Result<Vec<u64>, CalcError> {
        let _depth = ReadDepth::enter().ok_or(CalcError::OUT_OF_MEMORY)?;
        if vars.0.has_pending_assignments() || vars.1.has_pending_assignments() {
            return Err(waiting());
        }
        if self.panel {
            let layout = file
                .schema
                .layout_named(&session.layout_name)
                .ok_or_else(unsupported)?;
            if file.schema.is_layout_pending(layout.id) {
                file.source.need_layout(layout.id);
                return Err(waiting());
            }
            if layout.layout.is_none() {
                return Err(unsupported());
            }
        }
        let (mut locals, mut globals) = (vars.0.clone(), vars.1.clone());
        let mut host = FileHost::new(*file, session, &mut locals, &mut globals);
        let before = file.source.pending();
        let mut values = Vec::new();
        let reference = Expr::Field(Field::new(self.from, self.field, true));
        for repetition in 1..=self.repetitions {
            let result = evaluate(
                &reference,
                &mut host,
                &Context {
                    repetition,
                    ..Context::record(self.from, record)
                },
            );
            if result.pending_execution || file.source.pending().reads > before.reads {
                return Err(waiting());
            }
            if let Some(error) = result.error {
                return Err(error);
            }
            if host.read_provenance().unknown || result.value.is_invalid() {
                return Err(unsupported());
            }
            if !result.value.is_empty() {
                values.push(result.value);
            }
        }
        let source = WindowRows {
            source: file.source,
            field: self.field,
            values,
        };
        let ids = super::related_by_scan(
            &source,
            file.schema,
            self.from,
            record,
            self.to,
            &file.cx_for(self.from),
        )?;
        Ok(ids.to_vec())
    }
}

fn waiting() -> CalcError {
    CalcError::from_code(1224).expect("nonzero")
}

fn readable(schema: &CalcSchema, table: u64, field: u64) -> bool {
    !schema
        .authenticated_account
        .set_access
        .as_ref()
        .is_some_and(|access| {
            !access.views_every_record_id(table) || access.hides_field_id(table, field)
        })
}

fn stored_target(schema: &CalcSchema, table: u64, field: &super::FieldDef) -> bool {
    !field.global
        && !field.is_unstored_calculation()
        && field.class != FieldClass::Summary
        && field.value_type != ValueType::Container
        && field.repetitions == 1
        && readable(schema, table, field.id)
}

/// Reuse ordinary predicate comparison and relationship ordering without
/// caching membership under a key that omits the layout and variables.
struct WindowRows<'a> {
    source: &'a dyn CalcSource,
    field: u64,
    values: Vec<Value>,
}

impl CalcSource for WindowRows<'_> {
    fn record(
        &self,
        table: u64,
        record: u64,
    ) -> Result<Option<Arc<super::RecordValues>>, CalcError> {
        let row = self
            .source
            .record(table, record)?
            .ok_or_else(super::record_missing)?;
        check_access(&row)?;
        Ok(Some(row))
    }
    fn globals(&self, table: u64) -> Result<Arc<super::RecordValues>, CalcError> {
        let row = self.source.globals(table)?;
        check_access(&row)?;
        Ok(row)
    }
    fn records(&self, table: u64) -> Result<Arc<[u64]>, CalcError> {
        self.source.may_scan_table(table)?;
        let ids = self.source.records(table)?;
        // Bound the work before asking for whole rows. A larger set needs
        // an index lookup parameterized by the window's keys.
        if ids.len() > 4096 {
            return Err(unsupported());
        }
        self.source.prefetch(table, &ids)?;
        Ok(ids)
    }
    fn interrupted(&self) -> bool {
        self.source.interrupted()
    }
    fn need_layout(&self, layout: u32) {
        self.source.need_layout(layout)
    }
    fn need_occurrence(&self, occurrence: u64) {
        self.source.need_occurrence(occurrence)
    }
    fn source_match_values(
        &self,
        _schema: &CalcSchema,
        _occurrence: u64,
        _record: u64,
        field: u64,
        _cx: &Ctx,
    ) -> Result<Vec<Value>, CalcError> {
        if field != self.field {
            return Err(unsupported());
        }
        Ok(self.values.clone())
    }
}

fn check_access(row: &super::RecordValues) -> Result<(), CalcError> {
    if row.no_access
        || row
            .unavailable_fields
            .as_ref()
            .is_some_and(|fields| !fields.is_empty())
    {
        return Err(unsupported());
    }
    Ok(())
}

/// Require only window variables, calendar arithmetic and ordinary
/// globals. Evaluate must receive a quoted literal. Check even skipped
/// branches, and remember whether a layout member must be loaded.
fn window_date(schema: &CalcSchema, from: u64, expr: &Expr) -> Option<bool> {
    const CALCULATION_REPETITION_NUMBER: u8 = 68;
    let table = schema.table_of(from)?;
    let mut stack = vec![expr];
    let mut variable = false;
    let mut panel = false;
    let mut nodes = 0;
    while let Some(node) = stack.pop() {
        nodes += 1;
        if nodes > 512 {
            return None;
        }
        match node {
            Expr::Variable(_) => variable = true,
            Expr::Get(
                selector::LAYOUT_NAME | selector::CURRENT_DATE | CALCULATION_REPETITION_NUMBER,
            )
            | Expr::Text(_)
            | Expr::Number(_)
            | Expr::Local(_)
            | Expr::Empty => (),
            Expr::Field(field) | Expr::FieldRef(field) => {
                let id = field.field.id()?;
                let def = table.fields.get(&id)?;
                if field.occurrence.id() != Some(from)
                    || !readable(schema, table.id, id)
                    || def.class != FieldClass::Data
                    || !def.global
                    || def.repetitions != 1
                    || def.value_type == ValueType::Container
                {
                    return None;
                }
            }
            Expr::Evaluate { args, .. } => {
                let Expr::Call { op, args: quoted } = args.first()? else {
                    return None;
                };
                if op.name() != Some("Quote") || quoted.len() != 1 {
                    return None;
                }
                stack.extend(args);
            }
            Expr::Call { op, args } if op.name() == Some("GetLayoutObjectAttribute") => {
                let [Expr::Text(_), Expr::Text(attr)] = args.as_slice() else {
                    return None;
                };
                if !attr.value.eq_ignore_ascii_case("isFrontTabPanel") {
                    return None;
                }
                panel = true;
            }
            Expr::Call { op, args }
                if matches!(
                    *op,
                    Opcode::NOT
                        | Opcode::AND
                        | Opcode::OR
                        | Opcode::ADD
                        | Opcode::SUBTRACT
                        | Opcode::EQUAL
                        | Opcode::IF
                        | Opcode::SET_VARIABLE
                ) || matches!(
                    op.name(),
                    Some(
                        "Div"
                            | "IsEmpty"
                            | "PatternCount"
                            | "GetAsDate"
                            | "Date"
                            | "Day"
                            | "DayOfWeek"
                            | "Month"
                            | "Year"
                            | "Quote"
                    )
                ) =>
            {
                stack.extend(args)
            }
            Expr::Case(pairs) => stack.extend(pairs.iter().flat_map(|(a, b)| [a, b])),
            Expr::Let { bindings, body } => {
                stack.extend(bindings);
                stack.push(body)
            }
            _ => return None,
        }
    }
    variable.then_some(panel)
}
