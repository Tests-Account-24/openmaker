//! Local Date rules that compare the proposed value with today or another Date.

use std::collections::BTreeMap;

use om_calc::locale::DateOrder;
use om_calc::{Ctx, Date, Language, Locale, Value, ValueType};
use om_formula::{Expr, Opcode};

use super::{AutoEntrySelf, RecordPlan, WriteMode, WriteSequence};
use crate::host::{session::selector::CURRENT_DATE, FieldClass, FieldDef};
use crate::DataError;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Rule {
    AtMostToday,
    AtLeastToday,
}

fn supported(field: &FieldDef, locale: &Locale) -> bool {
    if field.class != FieldClass::Data
        || field.global
        || field.value_type != ValueType::Date
        || field.repetitions != 1
        || field.options != 0x88
        || field.validation_options != 0
        || locale.language != Language::English
        || locale.date_order != DateOrder::MonthDayYear
        || locale.date_separator != '/'
        || locale.pad_day
        || locale.pad_month
    {
        return false;
    }
    true
}

pub(super) fn rule(field: &FieldDef, locale: &Locale) -> Option<Rule> {
    if !supported(field, locale) {
        return None;
    }
    let is_self =
        |expr: &Expr| matches!(expr, Expr::Call { op: Opcode::SELF, args } if args.is_empty());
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
            let (empty, test, lower) = minimum(pairs)?;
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
fn minimum(pairs: &[(Expr, Expr)]) -> Option<(&Expr, &Expr, &Expr)> {
    let [(empty, blank), (test, lower), (last, fallback)] = pairs else {
        return None;
    };
    let Expr::Call { op, args } = empty else {
        return None;
    };
    let Expr::Number(om_formula::Number::Decimal(one)) = last else {
        return None;
    };
    let is_self =
        |expr: &Expr| matches!(expr, Expr::Call { op: Opcode::SELF, args } if args.is_empty());
    (op.name() == Some("IsEmpty")
        && matches!(args.as_slice(), [value] if is_self(value))
        && !one.negative
        && one.whole == [1]
        && one.fraction.iter().all(|word| *word == 0)
        && is_self(fallback))
    .then_some((blank, test, lower))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Minimum {
    pub(super) reference: u64,
    default_today: bool,
}

fn minimum_field(field: &FieldDef, locale: &Locale) -> Option<Minimum> {
    if !supported(field, locale) {
        return None;
    }
    let formula = field.auto_enter.as_ref()?;
    let Expr::Case(pairs) = &formula.polish else {
        return None;
    };
    let (blank, test, Expr::Field(lower)) = minimum(pairs)? else {
        return None;
    };
    let Expr::Call {
        op: Opcode::LESS,
        args,
    } = test
    else {
        return None;
    };
    let [Expr::Call {
        op: Opcode::SELF,
        args,
    }, Expr::Field(other)] = args.as_slice()
    else {
        return None;
    };
    let reference = lower.field.id()?;
    if !args.is_empty()
        || lower != other
        || lower.occurrence.id()? != formula.occurrence()?
        || reference == field.id
        || lower.repetition != 1
        || !matches!(lower.flags, 0 | 4)
    {
        return None;
    }
    let default_today = match blank {
        Expr::Get(CURRENT_DATE) => true,
        Expr::Text(text) if text.value.is_empty() && text.style.is_none() => false,
        _ => return None,
    };
    Some(Minimum {
        reference,
        default_today,
    })
}

pub(super) fn dependency(field: &FieldDef, schema: &crate::host::CalcSchema) -> Option<Minimum> {
    let result = minimum_field(field, &schema.locale)?;
    let occurrence = field.auto_enter.as_ref()?.occurrence()?;
    let mut source = schema.field(occurrence, result.reference)?;
    // The blank-preserving rule may read the other measured minimum.
    if !result.default_today {
        if let Some(parent) = minimum_field(source, &schema.locale) {
            if !parent.default_today || source.auto_enter.as_ref()?.occurrence()? != occurrence {
                return None;
            }
            source = schema.field(occurrence, parent.reference)?;
        }
    }
    (source.class == FieldClass::Data
        && source.value_type == ValueType::Date
        && !source.global
        && source.repetitions == 1
        && source.validation_options == 0
        && (source.options == 0 || rule(source, &schema.locale) == Some(Rule::AtMostToday)))
    .then_some(result)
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
    if rule(field, locale).is_some() || minimum_field(field, locale).is_some() {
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
    pub(super) fn date_minima(&self) -> impl Iterator<Item = (u64, Minimum)> + '_ {
        self.evaluation_order.iter().filter_map(|id| {
            let AutoEntrySelf::DependentDate(minimum) = self.fields[id].auto_enter_self else {
                return None;
            };
            Some((*id, minimum))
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
        let minima: Vec<_> = self.date_minima().collect();
        if minima.is_empty() {
            return Ok(results);
        }
        let inputs: std::collections::BTreeSet<_> = minima
            .iter()
            .flat_map(|(id, m)| [*id, m.reference])
            .collect();
        let mut supplied = changes.iter().filter(|(cell, _)| inputs.contains(cell));
        if mode == WriteMode::Update && supplied.clone().next().is_none() {
            return Ok(results);
        }
        let unsupported = || {
            DataError::with_code(super::error::UNAVAILABLE,
            "Date Self with a reference requires ordered local Set Field assignments and valid dates.")
        };
        if context.sequence == WriteSequence::Unmeasured || entry.imported {
            return Err(unsupported());
        }
        let today = session.info.now.ok_or_else(unsupported)?.date();
        let locale = &self.schema.locale;
        let parse = |text: &str| Date::parse(text, locale, today).map_err(|_| unsupported());
        let mut values = BTreeMap::new();
        for cell in &inputs {
            if let Some(text) = existing.get(cell) {
                values.insert(*cell, parse(text)?);
            }
        }
        let mut budget = session.calculation_budget();
        let mut apply = |step: Option<(u64, &str)>| -> Result<(), DataError> {
            let mut changed = std::collections::BTreeSet::new();
            if let Some((id, text)) = step {
                let mut date = parse(text)?;
                if matches!(
                    self.fields[&id].auto_enter_self,
                    AutoEntrySelf::ProposedDate(Rule::AtMostToday)
                ) {
                    date = date.map(|d| d.min(today));
                }
                values.insert(id, date);
                changed.insert(id);
            }
            for &(id, minimum) in &minima {
                budget = budget.checked_sub(1).ok_or_else(unsupported)?;
                if step.is_some() && !changed.contains(&id) && !changed.contains(&minimum.reference)
                {
                    continue;
                }
                let proposed = values.get(&id).copied().flatten();
                let result = match proposed {
                    None => minimum.default_today.then_some(today),
                    Some(d) => Some(
                        d.max(
                            values
                                .get(&minimum.reference)
                                .copied()
                                .flatten()
                                .unwrap_or(d),
                        ),
                    ),
                };
                if proposed != result {
                    changed.insert(id);
                }
                values.insert(id, result);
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
        } else if let Some((cell, text)) = supplied.next() {
            if supplied.next().is_some() || context.sequence != WriteSequence::SingleLocalFieldStep
            {
                return Err(unsupported());
            }
            apply(Some((*cell, text.as_deref().unwrap_or_default())))?;
        }
        Ok(results)
    }
}
