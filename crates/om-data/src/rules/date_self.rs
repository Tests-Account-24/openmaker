//! Local Date auto-entry rules that read their own proposed value or
//! compare it with today or another Date.

use std::collections::{BTreeMap, BTreeSet};

use om_calc::locale::DateOrder;
use om_calc::{Ctx, Date, Language, Locale, Value, ValueType};
use om_formula::{Expr, Opcode};

use super::{AutoEntrySelf, RecordPlan, WriteMode, WriteSequence};
use crate::host::{session::selector::CURRENT_DATE, CalcSchema, FieldClass, FieldDef, TableDef};
use crate::DataError;

fn measured_locale(locale: &Locale) -> bool {
    locale.language == Language::English
        && locale.date_order == DateOrder::MonthDayYear
        && locale.date_separator == '/'
        && !locale.pad_day
        && !locale.pad_month
}

/// The global Date rule in auto-entry.md, "A global Date defaulting to
/// today". All three reads must be the same reference to this field.
fn global_rule(schema: &CalcSchema, table: u64, field: &FieldDef) -> bool {
    if field.class != FieldClass::Data
        || field.repetitions != 1
        || !field.global
        || field.value_type != ValueType::Date
        || field.options != 0x0001_0088
        || field.validation_options != 0
    {
        return false;
    }
    let Some(formula) = &field.auto_enter else {
        return false;
    };
    let Some(occurrence) = formula.occurrence() else {
        return false;
    };
    if schema.table_of(occurrence).is_none_or(|t| t.id != table) {
        return false;
    }
    let Expr::Call {
        op: Opcode::IF,
        args,
    } = &formula.polish
    else {
        return false;
    };
    let [Expr::Call {
        op: Opcode::OR,
        args: tests,
    }, Expr::Get(CURRENT_DATE), input] = args.as_slice()
    else {
        return false;
    };
    match input {
        Expr::Call {
            op: Opcode::SELF,
            args,
        } if args.is_empty() => {}
        Expr::Field(r)
            if r.occurrence.id() == Some(occurrence)
                && r.field.id() == Some(field.id)
                && r.repetition == 1
                && matches!(r.flags, 0 | 4) => {}
        _ => return false,
    }
    let [Expr::Call {
        op: Opcode::EQUAL,
        args: equal,
    }, Expr::Call { op, args: empty }] = tests.as_slice()
    else {
        return false;
    };
    op.name() == Some("IsEmpty")
        && matches!(empty.as_slice(), [value] if value == input)
        && matches!(equal.as_slice(), [value, Expr::Text(s)] if value == input && s.style.is_none() && s.value == "?")
}

pub(super) fn global_default(schema: &CalcSchema, table: u64, field: &FieldDef) -> bool {
    global_rule(schema, table, field)
        && !schema.locale_unreadable
        && measured_locale(&schema.locale)
}

/// A session assignment for the measured global Date rule. Other rules
/// continue through the provider's ordinary assignment checks.
pub fn global_date_assignment(
    schema: &CalcSchema,
    table: u64,
    field: u64,
    local_single: bool,
    proposed: &str,
    today: impl FnOnce() -> Date,
) -> Result<Option<String>, DataError> {
    let Some(def) = schema
        .table(table)
        .and_then(|t| t.fields.get(&field))
        .filter(|def| global_rule(schema, table, def))
    else {
        return Ok(None);
    };
    // A named read would otherwise fall through to raw assignment while
    // the equivalent Self formula refuses on an unsupported host.
    if !local_single || schema.locale_unreadable || !measured_locale(&schema.locale) {
        return Err(DataError::with_code(
            super::error::UNAVAILABLE,
            format!(
                "Field {}: global Date default requires a supported local file.",
                def.name
            ),
        ));
    }
    let today = today();
    let value = if proposed.is_empty() || proposed == "?" {
        today.format(&schema.locale)
    } else if matches!(Date::parse(proposed, &schema.locale, today), Ok(Some(_))) {
        proposed.to_owned()
    } else {
        return Err(DataError::with_code(
            super::error::UNAVAILABLE,
            format!(
                "Field {}: unsupported input to a global Date default.",
                def.name
            ),
        ));
    };
    Ok(Some(value))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Rule {
    AtMostToday,
    AtLeastToday,
}

fn supported(field: &FieldDef, locale: &Locale) -> bool {
    field.class == FieldClass::Data
        && !field.global
        && field.value_type == ValueType::Date
        && field.repetitions == 1
        && field.validation_options == 0
        && measured_locale(locale)
}

fn is_self(expr: &Expr) -> bool {
    matches!(expr, Expr::Call { op: Opcode::SELF, args } if args.is_empty())
}

pub(super) fn rule(field: &FieldDef, locale: &Locale) -> Option<Rule> {
    if !supported(field, locale) || field.options != 0x88 {
        return None;
    }
    let compares_today = |expr: &Expr, comparison| {
        matches!(expr, Expr::Call { op, args } if *op == comparison
            && matches!(args.as_slice(), [value, Expr::Get(CURRENT_DATE)] if is_self(value)))
    };
    match &field.auto_enter.as_ref()?.polish {
        Expr::Call {
            op: Opcode::IF,
            args,
        } => {
            let [test, Expr::Get(CURRENT_DATE), fallback] = args.as_slice() else {
                return None;
            };
            (compares_today(test, Opcode::GREATER) && is_self(fallback))
                .then_some(Rule::AtMostToday)
        }
        Expr::Case(pairs) => {
            let (empty, [(test, lower)]) = limits(pairs)? else {
                return None;
            };
            (matches!(
                (empty, lower),
                (Expr::Get(CURRENT_DATE), Expr::Get(CURRENT_DATE))
            ) && compares_today(test, Opcode::LESS))
            .then_some(Rule::AtLeastToday)
        }
        _ => None,
    }
}

/// The unconditional Case result is stored as a pair with test 1.
fn limits(pairs: &[(Expr, Expr)]) -> Option<(&Expr, &[(Expr, Expr)])> {
    let [(empty, blank), bounds @ .., (last, fallback)] = pairs else {
        return None;
    };
    let Expr::Call { op, args } = empty else {
        return None;
    };
    let Expr::Number(om_formula::Number::Decimal(one)) = last else {
        return None;
    };
    (op.name() == Some("IsEmpty")
        && matches!(args.as_slice(), [value] if is_self(value))
        && !one.negative
        && one.whole == [1]
        && one.fraction.iter().all(|word| *word == 0)
        && is_self(fallback))
    .then_some((blank, bounds))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Bounds {
    TodayOnBlank(u64),
    KeepBlank(u64),
    Lower(u64),
    Between(u64, u64),
}

impl Bounds {
    pub(super) fn inputs(self) -> impl Iterator<Item = u64> {
        let (lower, upper) = match self {
            Self::TodayOnBlank(id) | Self::KeepBlank(id) | Self::Lower(id) => (id, None),
            Self::Between(lo, hi) => (lo, Some(hi)),
        };
        std::iter::once(lower).chain(upper)
    }

    // Empty compares earlier than any day. The Case branches run in order,
    // including when the lower limit is later than the upper one.
    fn apply(
        self,
        proposed: Option<Date>,
        values: &BTreeMap<u64, Date>,
        today: Date,
    ) -> Option<Date> {
        let day = |id| values.get(&id).copied();
        match self {
            Self::TodayOnBlank(_) if proposed.is_none() => Some(today),
            Self::KeepBlank(_) | Self::Between(..) if proposed.is_none() => None,
            Self::Between(lo, hi) if proposed >= day(lo) => proposed.min(day(hi)),
            Self::Lower(lo)
            | Self::Between(lo, _)
            | Self::KeepBlank(lo)
            | Self::TodayOnBlank(lo) => proposed.max(day(lo)),
        }
    }
}

/// A direct same-occurrence comparison returning exactly the field it tested.
fn bounds(field: &FieldDef, locale: &Locale) -> Option<Bounds> {
    if !supported(field, locale) {
        return None;
    }
    let formula = field.auto_enter.as_ref()?;
    let bound = |test: &Expr, result: &Expr, comparison: Opcode| {
        let (Expr::Call { op, args }, Expr::Field(reference)) = (test, result) else {
            return None;
        };
        let [value, Expr::Field(other)] = args.as_slice() else {
            return None;
        };
        let id = reference.field.id()?;
        (*op == comparison
            && is_self(value)
            && other == reference
            && id != field.id
            && reference.occurrence.id()? == formula.occurrence()?
            && reference.repetition == 1
            && matches!(reference.flags, 0 | 4))
        .then_some(id)
    };
    match &formula.polish {
        Expr::Call {
            op: Opcode::IF,
            args,
        } if matches!(field.options, 0x88 | 0xa8) => {
            let [test, result, fallback] = args.as_slice() else {
                return None;
            };
            is_self(fallback).then_some(Bounds::Lower(bound(test, result, Opcode::LESS)?))
        }
        Expr::Case(pairs) if field.options == 0x88 => {
            let (blank, [(test, result), rest @ ..]) = limits(pairs)? else {
                return None;
            };
            let lo = bound(test, result, Opcode::LESS)?;
            match blank {
                Expr::Get(CURRENT_DATE) if rest.is_empty() => Some(Bounds::TodayOnBlank(lo)),
                Expr::Text(t) if t.value.is_empty() && t.style.is_none() => match rest {
                    [] => Some(Bounds::KeepBlank(lo)),
                    [(test, result)] => {
                        Some(Bounds::Between(lo, bound(test, result, Opcode::GREATER)?))
                    }
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

// The planner visits inputs first. A dependent Date can only read a plain
// Date, the existing upper limit of today, or another checked Date rule.
pub(super) fn dependency(
    field: &FieldDef,
    schema: &crate::host::CalcSchema,
    fields: &BTreeMap<u64, super::PlannedField>,
) -> Option<Bounds> {
    let limits = bounds(field, &schema.locale)?;
    let occurrence = field.auto_enter.as_ref()?.occurrence()?;
    for id in limits.inputs() {
        let input = fields.get(&id)?;
        let source = schema.field(occurrence, id)?;
        if !supported(source, &schema.locale) {
            return None;
        }
        if source.options != 0
            && (!matches!(
                input.auto_enter_self,
                AutoEntrySelf::ProposedDate(Rule::AtMostToday) | AutoEntrySelf::DependentDate(_)
            ) || source.auto_enter.as_ref()?.occurrence()? != occurrence)
        {
            return None;
        }
    }
    Some(limits)
}

impl Rule {
    pub(super) fn evaluate(self, proposed: &str, cx: &Ctx) -> Option<(Value, String)> {
        let date = if proposed.is_empty() {
            if self == Self::AtMostToday {
                return Some((Value::empty(ValueType::Date), String::new()));
            }
            cx.today
        } else {
            Date::parse(proposed, cx.locale, cx.today).ok().flatten()?
        };
        let (date, text) = match self {
            Self::AtMostToday if date <= cx.today => (date, proposed.to_owned()),
            Self::AtMostToday => (cx.today, cx.today.format(cx.locale)),
            Self::AtLeastToday => {
                let result = date.max(cx.today);
                (result, result.format(cx.locale))
            }
        };
        Some((Value::DateText(date, om_calc::Text::plain(&text)), text))
    }
}

/// Related records have no measured field-exit or Set Field timing for this rule.
pub fn check_related_date_self(field: &FieldDef, locale: &Locale) -> Result<(), DataError> {
    if rule(field, locale).is_some() || bounds(field, locale).is_some() {
        return Err(DataError::with_code(
            super::error::UNAVAILABLE,
            format!(
                "Field {}: Date Self is unsupported through a relationship.",
                field.name
            ),
        ));
    }
    Ok(())
}

/// A changed Date value to show after leaving the typed editor. Keep
/// unparseable input in the editor for ordinary Date validation.
pub fn typed_date_self_clamp(
    field: &FieldDef,
    proposed: &str,
    locale: &Locale,
    today: Date,
) -> Option<String> {
    let rule = rule(field, locale)?;
    let cx = Ctx::new(locale, today);
    let entered = super::typing::entered(om_hbam::DataType::Date, proposed, &cx).ok()?;
    let (_, clamped) = rule.evaluate(&entered, &cx)?;
    (clamped != entered).then_some(clamped)
}

/// What leaving a typed Date limited by other Dates does
/// ([`typed_date_limit`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypedDate {
    /// Show this date in place of the typed text.
    Shown(String),
    /// Keep the typed text, and give it to the save even where it matches
    /// the stored value. A Date a limit reads was typed, so the save has
    /// no order for its exits and refuses with 3 (#2313), even after the
    /// stored date was typed back. Or the save evaluates the typed value
    /// once more, and a value shown now would change there: a clear under
    /// a limit later than today (#2314).
    Held,
}

/// The other Dates [`typed_date_limit`] reads for `field`.
pub fn typed_date_limit_inputs(field: &FieldDef, locale: &Locale) -> impl Iterator<Item = u64> {
    bounds(field, locale).into_iter().flat_map(Bounds::inputs)
}

/// What leaving a typed Date does when its limits are other Dates of
/// `table`, or when it is one such limit. `value_of` gives each limit as
/// the window shows it. A result is shown only for a Date no limit reads,
/// the one kind a save evaluates without the order of field exits
/// ([`RecordPlan::ordered_dates`]).
pub fn typed_date_limit(
    table: &TableDef,
    field: &FieldDef,
    proposed: &str,
    locale: &Locale,
    today: Date,
    value_of: impl Fn(&FieldDef) -> Option<String>,
) -> Option<TypedDate> {
    let reads_field =
        |def: &FieldDef| bounds(def, locale).is_some_and(|b| b.inputs().any(|id| id == field.id));
    if supported(field, locale) && table.fields.values().any(reads_field) {
        return Some(TypedDate::Held);
    }
    let limits = bounds(field, locale)?;
    let occurrence = field.auto_enter.as_ref()?.occurrence()?;
    let parse = |text: &str| match text {
        "" => Some(None),
        _ => Date::parse(text, locale, today).ok().flatten().map(Some),
    };
    let mut values = BTreeMap::new();
    for id in limits.inputs() {
        let source = table.fields.get(&id)?;
        // The planner's check in `dependency`, from the definitions alone.
        let derived =
            rule(source, locale) == Some(Rule::AtMostToday) || bounds(source, locale).is_some();
        if !supported(source, locale)
            || source.options != 0
                && (!derived || source.auto_enter.as_ref()?.occurrence()? != occurrence)
        {
            return None;
        }
        if let Some(day) = parse(&value_of(source)?)? {
            values.insert(id, day);
        }
    }
    let cx = Ctx::new(locale, today);
    let entered = super::typing::entered(om_hbam::DataType::Date, proposed, &cx).ok()?;
    let result = limits.apply(parse(&entered)?, &values, today);
    // The save evaluates the editor's value again. A result it would
    // change stays raw until then: today for a clear under a later limit.
    if limits.apply(result, &values, today) != result {
        return Some(TypedDate::Held);
    }
    // The formatted result completes a two-digit year typed in place.
    let text = result.map(|day| day.format(locale)).unwrap_or_default();
    (text != proposed).then_some(TypedDate::Shown(text))
}

/// The value to hold at a local Set Field or Set Field by Name, before commit.
pub fn scripted_date_self_clamp(
    field: &FieldDef,
    proposed: &str,
    locale: &Locale,
    today: Date,
) -> Result<Option<String>, DataError> {
    let Some(rule) = rule(field, locale) else {
        return Ok(None);
    };
    let cx = Ctx::new(locale, today);
    let (_, clamped) = rule.evaluate(proposed, &cx).ok_or_else(|| {
        DataError::with_code(
            super::error::UNAVAILABLE,
            format!("Field {}: unsupported Date input to Self.", field.name),
        )
    })?;
    Ok((clamped != proposed).then_some(clamped))
}

impl RecordPlan {
    pub(super) fn date_limits(&self) -> impl Iterator<Item = (u64, Bounds)> + '_ {
        self.evaluation_order.iter().filter_map(|id| {
            let AutoEntrySelf::DependentDate(rule) = self.fields[id].auto_enter_self else {
                return None;
            };
            Some((*id, rule))
        })
    }

    /// Replay just the Date inputs, in assignment order. Lowering an input
    /// cannot undo an earlier increase to a dependent value. A clear also
    /// takes the blank branch exactly once, even with a later reference.
    pub(super) fn ordered_dates(
        &self,
        mode: WriteMode,
        existing: &BTreeMap<u64, String>,
        changes: &BTreeMap<u64, Option<String>>,
        session: &super::Evaluation,
        context: &super::WriteContext,
        entry: super::Entry<'_>,
    ) -> Result<BTreeMap<u64, String>, DataError> {
        let mut results = BTreeMap::new();
        if entry.skip_auto_enter {
            return Ok(results);
        }
        let limits: Vec<_> = self.date_limits().collect();
        if limits.is_empty() {
            return Ok(results);
        }
        // The Dates a limit reads, then every Date the replay may change.
        let read: BTreeSet<_> = limits.iter().flat_map(|(_, rule)| rule.inputs()).collect();
        let mut inputs = read.clone();
        inputs.extend(limits.iter().map(|(id, _)| *id));
        let supplied = changes.iter().filter(|(cell, _)| inputs.contains(cell));
        if mode == WriteMode::Update && supplied.clone().next().is_none() {
            return Ok(results);
        }
        let unsupported = || {
            DataError::with_code(
                super::error::UNAVAILABLE,
                "Dependent Dates require ordered local assignments and valid dates.",
            )
        };
        if context.sequence == WriteSequence::Unmeasured || entry.imported {
            return Err(unsupported());
        }
        let today = session.info.now.ok_or_else(unsupported)?.date();
        let locale = &self.schema.locale;
        let parse = |text: &str| {
            if text.is_empty() {
                return Ok(None);
            }
            Date::parse(text, locale, today)
                .ok()
                .flatten()
                .map(Some)
                .ok_or_else(unsupported)
        };
        let mut values = BTreeMap::new();
        for cell in &inputs {
            if let Some(text) = existing.get(cell) {
                if let Some(date) = parse(text)? {
                    values.insert(*cell, date);
                }
            }
        }
        // A stored date the host could not read is not read as empty
        // (#2012).
        let none = BTreeSet::new();
        let unknown = session.marks.as_ref().map_or(&none, |m| m.unknown());
        let mut budget = session.calculation_budget();
        let mut apply = |step: Option<(u64, &str)>| -> Result<(), DataError> {
            let mut changed = BTreeSet::new();
            if let Some((id, text)) = step {
                let mut date = parse(text)?;
                if matches!(
                    self.fields
                        .get(&id)
                        .ok_or_else(unsupported)?
                        .auto_enter_self,
                    AutoEntrySelf::ProposedDate(Rule::AtMostToday)
                ) {
                    date = date.map(|d| d.min(today));
                }
                if let Some(d) = date {
                    values.insert(id, d);
                } else {
                    values.remove(&id);
                }
                changed.insert(id);
            }
            for &(id, rule) in &limits {
                // Checking for changed inputs costs work even on a skip.
                // Bound the whole scan across all assignments.
                budget = budget.checked_sub(1).ok_or_else(unsupported)?;
                if step.is_some()
                    && !changed.contains(&id)
                    && !rule.inputs().any(|input| changed.contains(&input))
                {
                    continue;
                }
                if std::iter::once(id)
                    .chain(rule.inputs())
                    .any(|cell| unknown.contains(&cell))
                {
                    return Err(self.unknown_text(id));
                }
                let proposed = values.get(&id).copied();
                let result = rule.apply(proposed, &values, today);
                if proposed != result {
                    changed.insert(id);
                }
                if let Some(d) = result {
                    values.insert(id, d);
                } else {
                    values.remove(&id);
                }
                results.insert(id, result.map(|d| d.format(locale)).unwrap_or_default());
            }
            Ok(())
        };
        if mode == WriteMode::Create {
            apply(None)?;
        }
        if let Some(steps) = context.assignments.as_deref() {
            let mut last = BTreeMap::new();
            for (cell, text) in steps.iter().filter(|(cell, _)| inputs.contains(cell)) {
                apply(Some((*cell, text.as_deref().unwrap_or_default())))?;
                last.insert(cell, text);
            }
            if last.into_iter().ne(supplied) {
                return Err(unsupported());
            }
        } else {
            // Without an order, only Dates no limit reads may change.
            // Each result needs just its last value and the unchanged
            // limits, as for a Browse save of the measured dependent Date.
            let steps: Vec<_> = supplied.collect();
            let leaves = steps.iter().all(|(cell, _)| !read.contains(cell));
            if !leaves
                && (steps.len() > 1 || context.sequence != WriteSequence::SingleLocalFieldStep)
            {
                return Err(unsupported());
            }
            for (cell, text) in steps {
                apply(Some((*cell, text.as_deref().unwrap_or_default())))?;
            }
        }
        Ok(results)
    }
}
