//! Hide object when in a printed part (layout-model.md 5.5.2). Both
//! report hosts use FileHost so a fallback answer can be distinguished
//! from a real FileMaker result, including a '?' that hides the object.
//! A field decides once for all of its cells, before the cells are
//! drawn: a hidden field skips the reads only drawing needs.

use om_data::calc::eval::{display, evaluate, CalcHost, Context};
use om_data::calc::Value;
use om_data::formula::{Expr, Field};
use om_data::host::{layout, FileHost};
use om_layout::{LayoutObject, ObjectKind};

use super::{field_def, group_summary, in_row, object_text, ContentContext, Piece, ReportError};

pub(crate) fn unresolved() -> ReportError {
    ReportError::unsupported("A report object's hide condition could not be evaluated")
}

/// The caller checks for pending and failed provider reads as well.
pub(crate) fn hidden(
    host: &mut FileHost<'_>,
    object: &LayoutObject,
    origin: u64,
    record: u64,
    report: ContentContext,
) -> Result<bool, ReportError> {
    let formula = object.calcs.hide.as_ref().ok_or_else(unresolved)?;
    let mut context = in_row(Context::record(origin, record), report.portal);
    // Do not fetch an object's content to decide whether to print it
    // unless the calculation can actually use Self.
    if formula.polish.may_read_self() {
        let own = self_value(host, object, origin, record, report, unresolved)?;
        context = context.with_self(own);
    }
    host.layout_object = object
        .uuid
        .as_ref()
        .map(om_data::host::layout_objects::uuid_text);
    // As in Browse, one answer covers every cell of a field. Its repetition
    // number and unsubscripted reads of a repeating field are the first
    // displayed repetition's; other fields keep their values
    // (layout-model.md 5.4). Only a field object: a text object the file
    // also gives a field binding keeps repetition 0, so a stray binding
    // cannot change what a merge label's condition sees (review of #2169).
    let condition = if object.kind() == ObjectKind::Field {
        layout::condition_context(object, &context)
    } else {
        std::borrow::Cow::Borrowed(&context)
    };
    let hidden = layout::holds(host, formula, &condition);
    if host.read_provenance().unknown {
        return Err(unresolved());
    }
    Ok(hidden)
}

/// `object`'s Self in a report's checked calculations, on `host` and with
/// its reads: a field object's value, in the report's group (a sub-summary
/// part's summary) and portal row, at its first displayed repetition;
/// otherwise the object's text. A read that fails is `unresolved`.
pub(crate) fn self_value(
    host: &mut FileHost<'_>,
    object: &LayoutObject,
    origin: u64,
    record: u64,
    report: ContentContext,
    unresolved: fn() -> ReportError,
) -> Result<Value, ReportError> {
    let context = in_row(Context::record(origin, record), report.portal);
    let schema = host.file.schema;
    let mut own = None;
    let text = object_text(object, origin, schema, |piece| {
        let field = match piece {
            Piece::Literal(text) => {
                return layout::merge_text_checked(host, text, &context).map_err(|_| unresolved());
            }
            Piece::Field(field) => field,
        };
        let def = field_def(schema, field, object)?;
        let value = match group_summary(def, field, origin, report.group)? {
            Some((summary, by)) => host
                .summary(&context, summary, by)
                .map_err(|_| unresolved())?,
            None => {
                let expr = Expr::Field(Field::new(field.occurrence, field.field, true));
                let at = context.clone().with_repetition(field.repetition);
                let result = evaluate(&expr, host, &at);
                if result.pending_execution || result.error.is_some() {
                    return Err(unresolved());
                }
                result.value
            }
        };
        if value.is_invalid() {
            return Err(unresolved());
        }
        if object.kind() == ObjectKind::Field {
            own = Some(value);
            return Ok(String::new());
        }
        Ok(crate::document::data_format::display(
            &display(&value, host),
            def.value_type,
            object.data_format.as_ref(),
            &host.file.cx(),
        )
        .into_owned())
    })?;
    Ok(own.unwrap_or_else(|| Value::text(text.value)))
}
