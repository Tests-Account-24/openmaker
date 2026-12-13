//! Local Date auto-entry rules that read their own proposed value.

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

pub(super) fn supported(field: &FieldDef, locale: &Locale) -> bool {
    if field.class != FieldClass::Data
        || field.global
        || field.value_type != ValueType::Date
        || field.repetitions != 1
        || field.options != 0x88
        || field.validation_options != 0
        || !measured_locale(locale)
    {
        return false;
    }
    let Some(Expr::Call {
        op: Opcode::IF,
        args,
    }) = field.auto_enter.as_ref().map(|formula| &formula.polish)
    else {
        return false;
    };
    let [Expr::Call {
        op: Opcode::GREATER,
        args: test,
    }, Expr::Get(CURRENT_DATE), fallback] = args.as_slice()
    else {
        return false;
    };
    let self_value =
        |expr: &Expr| matches!(expr, Expr::Call { op: Opcode::SELF, args } if args.is_empty());
    self_value(fallback)
        && matches!(test.as_slice(), [value, Expr::Get(CURRENT_DATE)] if self_value(value))
}

pub(super) fn evaluate(proposed: &str, cx: &Ctx) -> Option<(Value, String)> {
    if proposed.is_empty() {
        return Some((Value::empty(ValueType::Date), String::new()));
    }
    let date = Date::parse(proposed, cx.locale, cx.today).ok().flatten()?;
    let (date, text) = if date > cx.today {
        (cx.today, cx.today.format(cx.locale))
    } else {
        (date, proposed.to_owned())
    };
    Some((Value::DateText(date, om_calc::Text::plain(&text)), text))
}

/// Related records have no measured field-exit or Set Field timing for this rule.
pub fn check_related_date_self(field: &FieldDef, locale: &Locale) -> Result<(), DataError> {
    if supported(field, locale) {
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
    if !supported(field, locale) || proposed.is_empty() {
        return None;
    }
    let cx = Ctx::new(locale, today);
    let entered = super::typing::entered(om_hbam::DataType::Date, proposed, &cx).ok()?;
    let (_, clamped) = evaluate(&entered, &cx)?;
    (clamped != entered).then_some(clamped)
}

/// The value to hold at a local Set Field, before the record commits.
pub fn scripted_date_self_clamp(
    field: &FieldDef,
    proposed: &str,
    locale: &Locale,
    today: Date,
) -> Result<Option<String>, DataError> {
    if !supported(field, locale) {
        return Ok(None);
    }
    let cx = Ctx::new(locale, today);
    let (_, clamped) = evaluate(proposed, &cx).ok_or_else(|| {
        DataError::with_code(
            super::error::UNAVAILABLE,
            format!("Field {}: unsupported Date input to Self.", field.name),
        )
    })?;
    Ok((clamped != proposed).then_some(clamped))
}
