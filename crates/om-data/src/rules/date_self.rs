//! Local Date rules that compare the proposed value with today.

use om_calc::locale::DateOrder;
use om_calc::{Ctx, Date, Language, Locale, Value, ValueType};
use om_formula::{Expr, Opcode};

use crate::host::{session::selector::CURRENT_DATE, FieldClass, FieldDef};
use crate::DataError;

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
        || locale.language != Language::English
        || locale.date_order != DateOrder::MonthDayYear
        || locale.date_separator != '/'
        || locale.pad_day
        || locale.pad_month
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
