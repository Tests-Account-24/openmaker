//! Local Date auto-entry rules that read their own proposed value or
//! compare it with today.

use om_calc::locale::DateOrder;
use om_calc::{Ctx, Date, Language, Locale, Value, ValueType};
use om_formula::{Expr, Opcode};

use crate::host::{session::selector::CURRENT_DATE, CalcSchema, FieldClass, FieldDef};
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

pub(super) fn rule(field: &FieldDef, locale: &Locale) -> Option<Rule> {
    if field.class != FieldClass::Data
        || field.global
        || field.value_type != ValueType::Date
        || field.repetitions != 1
        || field.options != 0x88
        || field.validation_options != 0
        || !measured_locale(locale)
    {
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
            // The final, unconditional Case result is stored as a pair with test 1.
            let [(empty, Expr::Get(CURRENT_DATE)), (test, Expr::Get(CURRENT_DATE)), (last, fallback)] =
                pairs.as_slice()
            else {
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
                && compares_today(test, Opcode::LESS)
                && !one.negative
                && one.whole == [1]
                && one.fraction.iter().all(|word| *word == 0)
                && is_self(fallback))
            .then_some(Rule::AtLeastToday)
        }
        _ => None,
    }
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
    if rule(field, locale).is_some() {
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
