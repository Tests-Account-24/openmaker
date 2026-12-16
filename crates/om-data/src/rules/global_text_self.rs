//! The measured local global Text auto-entry forms that read Self.

use om_calc::eval::{evaluate_formula, Context, MemoryHost};
use om_calc::{Date, Value, ValueType};
use om_formula::{Expr, Formula, Opcode};
use om_hbam::FieldOptions;

use crate::host::{for_each_child, CalcSchema, FieldClass, FieldDef};
use crate::DataError;

use super::{error, walk, BOOKKEEPING_OPTIONS, INDEX_OPTIONS, VALIDATE_ALWAYS};

#[derive(Clone, Copy, Default)]
pub(super) enum GlobalTextSelf {
    #[default]
    Unused,
    Supported,
    Unsupported,
}

fn self_value(expr: &Expr) -> bool {
    matches!(expr, Expr::Call { op: Opcode::SELF, args } if args.is_empty())
}

/// Replace each read of global `field` of `table` by name, through any
/// occurrence of that table, with `Self`. Both read the session value
/// being assigned or the current one at New Record. FileMaker Pro treated
/// them alike in a global Date default (auto-entry.md, "A global Date
/// defaulting to today"); the same for other formulas is inferred. False
/// when the formula also names the field in another way (a field
/// reference, a repetition, or an occurrence or key that does not
/// resolve), which is left unchanged.
pub(super) fn read_name_as_self(
    schema: &CalcSchema,
    table: u64,
    field: u64,
    expr: &mut Expr,
) -> bool {
    let mut understood = true;
    rewrite(expr, &mut |node| {
        let (reference, value) = match &*node {
            Expr::Field(reference) => (reference, true),
            Expr::FieldRef(reference) => (reference, false),
            _ => return,
        };
        let id = reference.field.id();
        if id.is_some_and(|id| id != field) {
            return;
        }
        let read =
            value && id.is_some() && reference.repetition == 1 && matches!(reference.flags, 0 | 4);
        match reference.occurrence.id().and_then(|o| schema.table_of(o)) {
            Some(other) if other.id != table => {}
            Some(_) if read => {
                *node = Expr::Call {
                    op: Opcode::SELF,
                    args: Vec::new(),
                }
            }
            _ => understood = false,
        }
    });
    understood
}

fn rewrite(expr: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    f(expr);
    for_each_child(expr, |child| rewrite(child, f));
}

fn text_self_branches(expr: &Expr) -> Option<(&str, &Expr)> {
    let Expr::Call {
        op: Opcode::IF,
        args,
    } = expr
    else {
        return None;
    };
    let [Expr::Call { op, args: tested }, Expr::Text(default), fallback] = args.as_slice() else {
        return None;
    };
    if op.name() != Some("IsEmpty")
        || !matches!(tested.as_slice(), [value] if self_value(value))
        || default.style.is_some()
    {
        return None;
    }
    Some((&default.value, fallback))
}

fn default_with_self(expr: &Expr) -> bool {
    let Some((_, fallback)) = text_self_branches(expr) else {
        return false;
    };
    self_value(fallback)
        || matches!(
            fallback,
            Expr::Call { op: Opcode::CONCAT, args }
                if matches!(args.as_slice(), [value, Expr::Text(suffix)]
                    if self_value(value) && suffix.style.is_none())
        )
}

/// The literal restored on leaving a cleared ordinary Text field in a local
/// desktop window. The measured formula returns nonempty input unchanged.
pub fn typed_text_self_default(field: &FieldDef) -> Option<&str> {
    if field.class != FieldClass::Data
        || field.global
        || field.value_type != ValueType::Text
        || field.repetitions != 1
        || !matches!(field.options, 0x0000_0088 | 0x8000_0088 | 0xa000_0088)
        || field.validation_options != 0
    {
        return None;
    }
    identity_default(&field.auto_enter.as_ref()?.polish)
}

/// A literal default whose other branch returns Self without changing it.
pub(super) fn identity_default(expr: &Expr) -> Option<&str> {
    let (default, fallback) = text_self_branches(expr)?;
    self_value(fallback).then_some(default)
}

pub(super) fn classify(
    field: &FieldDef,
    options: Option<&FieldOptions>,
    expr: &Expr,
    local: bool,
) -> GlobalTextSelf {
    let mut uses_self = false;
    walk(expr, &mut |node| uses_self |= self_value(node));
    if !uses_self {
        return GlobalTextSelf::Unused;
    }
    let measured = options.is_some_and(|options| {
        matches!(
            options.options & !(INDEX_OPTIONS | BOOKKEEPING_OPTIONS),
            0x0001_0008 | 0x0001_0088
        ) && options.validation_options & !VALIDATE_ALWAYS == 0
            && options.max_repetitions == 1
    });
    if local
        && measured
        && field.class == FieldClass::Data
        && field.value_type == ValueType::Text
        && default_with_self(expr)
    {
        GlobalTextSelf::Supported
    } else {
        GlobalTextSelf::Unsupported
    }
}

pub(super) fn unavailable(field: &str) -> DataError {
    DataError::with_code(
        error::UNAVAILABLE,
        format!("Field {field}: unsupported global auto-entry reading its own value."),
    )
}

/// The session global that a local scripted Set Field proposes for
/// `field` of `table`. `None` leaves the supplied value alone, including
/// when replacement is off and the supplied text is nonempty.
pub fn global_text_assignment(
    schema: &CalcSchema,
    table: u64,
    field: &FieldDef,
    options: Option<&FieldOptions>,
    local: bool,
    proposed: &str,
) -> Result<Option<String>, DataError> {
    let Some(formula) = &field.auto_enter else {
        return Ok(None);
    };
    if !proposed.is_empty() && !options.is_some_and(FieldOptions::calculation_replaces_existing) {
        return Ok(None);
    }
    // Naming the field must not bypass the rule its Self form has (#1461).
    let mut formula = Formula::clone(formula);
    if !read_name_as_self(schema, table, field.id, &mut formula.polish) {
        return Err(unavailable(&field.name));
    }
    match classify(field, options, &formula.polish, local) {
        GlobalTextSelf::Unused => return Ok(None),
        GlobalTextSelf::Unsupported => return Err(unavailable(&field.name)),
        GlobalTextSelf::Supported => {}
    }
    // The admitted expression reads only Self and literals. It does not
    // need a record, clock, or the session's other variables.
    let mut host = MemoryHost::new(schema.locale.clone(), Date::from_ymd(1, 1, 1).unwrap());
    let context = Context {
        self_value: Some(Value::text(proposed)),
        result_type: Some(ValueType::Text),
        ..Context::default()
    };
    let result = evaluate_formula(&formula, &mut host, &context);
    match result.value {
        Value::Text(text) if result.error.is_none() => Ok(Some(text.as_str().to_owned())),
        _ => Err(DataError::with_code(
            error::UNAVAILABLE,
            format!(
                "Field {}: could not evaluate global auto-entry.",
                field.name
            ),
        )),
    }
}
