//! A local replacing calculation that walks a literal list of Number
//! fields at Set Field and Commit Records (auto-entry.md, A styled previous value).
//! Prove the targets and the decreasing recursion before allowing the
//! ordinary evaluator to run the file's own custom function.

use std::collections::BTreeMap;
use std::sync::Arc;

use om_calc::{CharStyle, Value};
use om_formula::{Expr, Formula, Opcode};
use om_hbam::{DataType, EntryVariable, Field, FieldKind, Table};

use super::{error, Entry, RecordEnvironment, RecordPlan, RunError};
use crate::host::{session::selector, CalcSchema};
use crate::DataError;

pub(super) struct History {
    pub inputs: Vec<u64>,
    pub stamp: u64,
    pub variable: String,
}

pub(super) fn classify(
    schema: &CalcSchema,
    table: &Table,
    output: &Field,
    formula: &Formula,
) -> Option<History> {
    let Expr::CustomCall { function, args, .. } = &formula.polish else {
        return None;
    };
    let [Expr::Field(previous), Expr::Field(timestamp), Expr::Text(list)] = args.as_slice() else {
        return None;
    };
    let occurrence = formula.occurrence()?;
    let stamp = timestamp.field.id()?;
    let trigger = table.field(stamp)?;
    let options = trigger.decoded_options()?;
    if previous.field.id()? != output.id
        || schema.occurrence(occurrence)?.table != table.id
        || [previous, timestamp]
            .iter()
            .any(|f| f.occurrence.id() != Some(occurrence) || f.repetition != 1 || f.flags != 0)
        || trigger.kind != FieldKind::Normal
        || trigger.data_type != DataType::Timestamp
        || options.auto_entry_variable() != Some(EntryVariable::ModificationTimestamp)
        || options.max_repetitions != 1
        || options.options & super::GLOBAL != 0
        || list.style.is_some()
        || list.value.len() > 4096
    {
        return None;
    }
    let id = function.id()?;
    let helper = schema.custom_function(id)?;
    if helper.parameters.len() != 3 {
        return None;
    }
    let variable = check_body(&helper.body, id)?;
    let mut inputs = Vec::new();
    let mut context = om_formula::Context::new(schema.names());
    context.occurrence = Some(occurrence);
    for name in list
        .value
        .split_terminator(om_calc::text::is_value_separator)
    {
        if inputs.len() >= 32 || name.is_empty() {
            return None;
        }
        let field = table.fields.iter().find(|f| f.name == name)?;
        let options = field.decoded_options()?;
        if field.kind != FieldKind::Normal
            || field.data_type != DataType::Number
            || options.max_repetitions != 1
            || options.options & (super::GLOBAL | super::UNSTORED) != 0
            || options.validation_options != 0
        {
            return None;
        }
        // GetField compiles its argument. A name match alone cannot rule
        // out a qualified or subscripted reference or a different binding.
        let resolved = om_formula::compile(name, &context).ok()?;
        let Expr::Field(binding) = resolved.expr else {
            return None;
        };
        if binding.occurrence.id() != Some(occurrence)
            || binding.field.id() != Some(field.id)
            || binding.repetition != 1
            || binding.flags != 0
        {
            return None;
        }
        inputs.push(field.id);
    }
    (!inputs.is_empty()).then_some(History {
        inputs,
        stamp,
        variable,
    })
}

fn one(expr: &Expr) -> bool {
    let Expr::Number(om_formula::Number::Decimal(n)) = expr else {
        return false;
    };
    !n.negative && n.whole == [1] && n.fraction.iter().all(|v| *v == 0)
}

fn count(expr: &Expr) -> bool {
    matches!(expr, Expr::Call { op, args } if op.name() == Some("ValueCount")
        && matches!(args.as_slice(), [Expr::Local(2)]))
}

fn rest(expr: &Expr) -> bool {
    // RightValues ( names ; ValueCount ( names ) - 1 )
    let Expr::Call { op, args } = expr else {
        return false;
    };
    let [Expr::Local(2), Expr::Call {
        op: Opcode::SUBTRACT,
        args,
    }] = args.as_slice()
    else {
        return false;
    };
    op.name() == Some("RightValues") && matches!(args.as_slice(), [n, k] if count(n) && one(k))
}

// The measured helper searches the log (optionally with a final return)
// and extracts the old value between two positions. A direct copy into
// the new entry would need the old character runs there as well.
fn safe_previous_use(expr: &Expr) -> bool {
    match expr {
        Expr::Local(0) => false,
        // Position only returns a number. The ordinary expression check
        // below still walks all of its arguments.
        Expr::Call { op, .. } if op.name() == Some("Position") => true,
        Expr::Call { op, args }
            if op.name() == Some("Middle") && matches!(args.first(), Some(Expr::Local(0))) =>
        {
            // Middle ( log ; start ; end - start ), with positions held
            // in Let bindings after the field name in slot 3.
            let [_, Expr::Local(start), Expr::Call {
                op: Opcode::SUBTRACT,
                args,
            }] = args.as_slice()
            else {
                return false;
            };
            matches!(args.as_slice(), [Expr::Local(end), Expr::Local(from)]
                if *start >= 4 && *end >= 4 && start == from)
        }
        _ => super::children(expr).into_iter().all(safe_previous_use),
    }
}

fn check_body(body: &Expr, id: u64) -> Option<String> {
    let Expr::Case(cases) = body else { return None };
    let [(
        Expr::Call {
            op: Opcode::AND,
            args: condition,
        },
        Expr::Let { bindings, body },
    ), (fallback, Expr::Local(0))] = cases.as_slice()
    else {
        return None;
    };
    let [n, Expr::Call {
        op: Opcode::NOT,
        args,
    }] = condition.as_slice()
    else {
        return None;
    };
    let [Expr::Variable(name)] = args.as_slice() else {
        return None;
    };
    if !count(n) || !one(fallback) || !name.starts_with('$') || name.starts_with("$$") {
        return None;
    }
    // Slot 3 is the first Let binding after the three arguments. No
    // assignments or inner scopes may change which field it names.
    let Expr::Call { op, args } = bindings.first()? else {
        return None;
    };
    if op.name() != Some("GetValue") || !matches!(args.as_slice(), [Expr::Local(2), k] if one(k)) {
        return None;
    }
    let Expr::Call {
        op: Opcode::CONCAT,
        args,
    } = body.as_ref()
    else {
        return None;
    };
    let [prefix, Expr::CustomCall { function, args, .. }] = args.as_slice() else {
        return None;
    };
    if function.id()? != id
        || !matches!(args.as_slice(), [Expr::Local(0), Expr::Local(1), tail] if rest(tail))
    {
        return None;
    }
    let mut reads = 0;
    let mut valid = true;
    for part in bindings.iter().chain([prefix]) {
        if !safe_previous_use(part) {
            return None;
        }
        super::walk(part, &mut |expr| {
            valid &= match expr {
                Expr::GetField {
                    arg,
                    need_field_ref: 0,
                } if matches!(arg.as_ref(), Expr::Local(3)) => {
                    reads += 1;
                    true
                }
                Expr::Variable(v) => v == name,
                Expr::Empty | Expr::Number(_) | Expr::Local(_) => true,
                Expr::Text(t) => t.style.is_none(),
                Expr::Get(selector::ACCOUNT_NAME | selector::CURRENT_HOST_TIMESTAMP) => true,
                Expr::Call { op, .. } => {
                    matches!(
                        *op,
                        Opcode::IF
                            | Opcode::AND
                            | Opcode::NOT
                            | Opcode::CONCAT
                            | Opcode::ADD
                            | Opcode::SUBTRACT
                            | Opcode::MULTIPLY
                            | Opcode::EQUAL
                            | Opcode::PARAGRAPH
                            | Opcode::SUBSTITUTE
                    ) || matches!(
                        op.name(),
                        Some(
                            "GetValue"
                                | "Length"
                                | "Position"
                                | "Middle"
                                | "IsEmpty"
                                | "Exact"
                                | "TextStyleAdd"
                                | "TextColor"
                                | "Italic"
                                | "GetAsDate"
                                | "GetAsTime"
                        )
                    )
                }
                _ => false,
            };
        });
    }
    (valid && reads == 1).then(|| name.clone())
}

/// The evaluator sees the prior text without its formatting. Only an
/// intact, unstyled suffix can take the original runs back unchanged.
pub(super) fn prefix(value: &Value, result: &str, prior: &str) -> Option<CharStyle> {
    let Value::Text(text) = value else {
        return None;
    };
    let prefix = result.strip_suffix(prior)?;
    if text.as_str() != result || prefix.is_empty() {
        return None;
    }
    let mut runs = text.runs().into_iter();
    let (range, style) = runs.next()?;
    if range != (0..prefix.len())
        || style.font.is_some()
        || style.size.is_some()
        || style.color.is_none()
        || !matches!(style.flags, 0xffff0000 | 0x200)
    {
        return None;
    }
    if !prior.is_empty() {
        let (range, old) = runs.next()?;
        if range != (prefix.len()..result.len()) || !old.is_plain() {
            return None;
        }
    }
    runs.next().is_none().then_some(style)
}

/// The format to apply when writing a measured history cell.
pub enum HistoryStyle {
    /// Keep the old runs after a new, uniformly styled entry.
    Prepend(CharStyle),
    /// Set Field explicitly supplied a whole new styled value.
    Replace(CharStyle),
}

/// A single direct assignment to the history of a stored record. The
/// snapshot belongs to this edit, even if a different step commits it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryAssignment {
    table: u64,
    record: i64,
    pub(super) field: u64,
    text: Arc<str>,
    style: CharStyle,
    inputs: Arc<[(u64, String)]>,
}

impl HistoryAssignment {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn belongs_to(&self, table: u64, record: i64) -> bool {
        (self.table, self.record) == (table, record)
    }

    pub fn field(&self) -> u64 {
        self.field
    }

    pub(super) fn matches(&self, table: u64, field: u64, row: &BTreeMap<u64, String>) -> bool {
        self.table == table
            && self.field == field
            && row.get(&field).map(String::as_str) == Some(self.text())
            && self
                .inputs
                .iter()
                .all(|(id, text)| row.get(id).map_or("", String::as_str) == text)
    }

    pub(super) fn style_with(&self, added: Option<CharStyle>) -> Result<HistoryStyle, DataError> {
        if added.is_some_and(|style| style != self.style) {
            return Err(unsupported());
        }
        Ok(HistoryStyle::Replace(self.style.clone()))
    }
}

pub(super) fn unsupported() -> DataError {
    DataError::with_code(
        error::UNAVAILABLE,
        "History requires a single styled assignment with final Number inputs.",
    )
}

pub(super) fn added_style(
    value: &Value,
    text: &str,
    prior: &str,
) -> Result<Option<CharStyle>, DataError> {
    if text == prior {
        return Ok(None);
    }
    prefix(value, text, prior).map(Some).ok_or_else(|| {
        DataError::with_code(
            error::UNAVAILABLE,
            "History must prepend uniformly styled text and keep the previous value.",
        )
    })
}

impl RecordPlan {
    /// Avoid reading the stored row for styled assignments to other fields.
    pub fn is_history_field(&self, field: u64) -> bool {
        self.fields
            .get(&field)
            .is_some_and(|rule| rule.history.is_some())
    }

    /// Apply the rule while Set Field still has the assigning frame's
    /// variables. The helper sees the supplied text, not the stored cell
    /// (auto-entry.md, Direct assignment to the history).
    pub fn assign_history(
        &self,
        record: i64,
        field: u64,
        existing: &BTreeMap<u64, String>,
        changes: &BTreeMap<u64, Option<String>>,
        proposed: &Value,
        environment: &RecordEnvironment,
    ) -> Result<Option<HistoryAssignment>, DataError> {
        let Some(rule) = self.fields.get(&field) else {
            return Ok(None);
        };
        let Some(history) = &rule.history else {
            return Ok(None);
        };
        let Value::Text(text) = proposed else {
            return Err(unsupported());
        };
        let prior = text.as_str();
        // The draft keeps one styled assignment for the whole record.
        // A second history must not displace it before Commit.
        if prior.len() > 65_535
            || self.fields.iter().any(|(id, f)| {
                f.history
                    .as_ref()
                    .is_some_and(|h| changes.contains_key(id) || changes.contains_key(&h.stamp))
            })
        {
            return Err(unsupported());
        }
        let style = prefix(proposed, prior, "").ok_or_else(unsupported)?;
        let (mut row, _) = self.written(existing, changes, Entry::script(false, false))?;
        row.insert(field, prior.to_owned());
        let expression = rule.expression.as_ref().ok_or_else(unsupported)?;
        let session = environment.session();
        let mut remaining = session.calculation_budget();
        let (typed, result) = self
            .evaluate_repetition_value(field, 1, expression, &row, &session, &mut remaining)
            .map_err(RunError::into_error)?;
        if result.len() > 65_535 || added_style(&typed, &result, prior)?.is_some_and(|s| s != style)
        {
            return Err(unsupported());
        }
        Ok(Some(HistoryAssignment {
            table: self.table,
            record,
            field,
            text: result.into(),
            style,
            inputs: history
                .inputs
                .iter()
                .map(|id| (*id, row.get(id).cloned().unwrap_or_default()))
                .collect(),
        }))
    }
}
