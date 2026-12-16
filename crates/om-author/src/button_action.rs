//! What a layout's buttons do, as `get_layout` gives each button's, button
//! bar segment's, grouped button's and popover button's `action`
//! (docs/authoring.md, "Buttons on layouts"). A button stores one script
//! step, Perform Script or a single step, with its data in the object's
//! attribute `11` (layout-model.md 5.3.3); `om_layout` decodes it,
//! `om_scripts` reads it as the runtime and design analysis do
//! (`om_data::design_refs`), and its text is the form `get_script` gives.
//! A step that does not read, or that the text form carries only in part,
//! says so in its action; it never fails the layout.

use om_layout::{LayoutObject, ObjectKind};
use om_scripts::display::{calculation_text, step_text_fidelity, Fidelity, StepNames};
use om_scripts::{flag, specs, ScriptStep, StepData};
use serde_json::{json, Value};

use crate::refs::reference;

/// Perform Script (catalogs/script-steps.csv).
const PERFORM_SCRIPT: u16 = 1;

/// The most action text one layout gives: far above what a layout's
/// buttons hold in practice, small next to the step data a damaged or
/// hostile file can store. Past it, each further action keeps its kind,
/// step and script but leaves out its text, parameter and script name
/// calculation, and says so.
pub const MAX_ACTION_TEXT_BYTES: usize = 1 << 20;

/// What a layout object stores as its action, before the file's names are
/// read.
pub enum Stored {
    /// A button or button bar segment with no step (step 0): clicking it
    /// does nothing.
    Nothing,
    /// A popover button opens its popover, the object with this key (0
    /// when it names none).
    Popover(u64),
    /// A step whose id or value does not fit a script step.
    Unread(i32),
    Step(Box<ScriptStep>),
}

impl Stored {
    pub fn is_step(&self) -> bool {
        matches!(self, Stored::Step(_))
    }
}

/// The action `object` stores, if it is an object that has one: a button
/// (each button bar segment is one), a group with a step (a grouped
/// button), or a popover button.
pub fn stored(object: &LayoutObject) -> Option<Stored> {
    if object.kind() == ObjectKind::PopoverButton {
        let popover = object.popover_button.as_ref().map_or(0, |p| p.popover_key);
        return Some(Stored::Popover(popover));
    }
    match object.script_step() {
        Some(step) => Some(match ScriptStep::from_layout(step) {
            Some(step) => Stored::Step(Box::new(step)),
            None => Stored::Unread(step.id),
        }),
        None => (object.kind() == ObjectKind::Button).then_some(Stored::Nothing),
    }
}

/// `stored` as `get_layout` gives it, an object of layout `layout` of
/// `file`, with the file's `names`. Each action's text counts against
/// `budget` ([`MAX_ACTION_TEXT_BYTES`]).
pub fn action_json(
    stored: &Stored,
    layout: u64,
    file: &str,
    names: &dyn StepNames,
    budget: &mut usize,
) -> Value {
    match stored {
        Stored::Nothing => json!({ "kind": "none" }),
        Stored::Popover(key) => json!({
            "kind": "open_popover",
            "popover": (*key != 0)
                .then(|| reference("layout_object", format!("{layout}.{key}"), file)),
        }),
        Stored::Unread(id) => json!({
            "kind": "unread",
            "step_id": id,
            "reason": "The button's step does not read: its id or value is not a script step's.",
        }),
        Stored::Step(step) => step_json(step, file, names, budget),
    }
}

fn step_json(step: &ScriptStep, file: &str, names: &dyn StepNames, budget: &mut usize) -> Value {
    let perform = step.id() == PERFORM_SCRIPT;
    let mut out = json!({
        "kind": if perform { "perform_script" } else { "single_step" },
        "step_id": step.id(),
        "step": step.name(),
    });
    let (text, fidelity) = step_text_fidelity(step, names);
    // The parameter and a script name calculation are parts of the text,
    // so the text's size bounds them too.
    let shown = text.len() <= *budget;
    if perform {
        out["script"] = script_json(step, file, names, shown);
        out["parameter"] = json!(step
            .calculation(0)
            .filter(|_| shown)
            .map(|c| calculation_text(&c, names)));
    }
    if !shown {
        out["text"] = Value::Null;
        out["omitted"] = json!(format!(
            "The layout's button texts pass {} KB; this one's text is left out.",
            MAX_ACTION_TEXT_BYTES / 1024
        ));
        return out;
    }
    *budget -= text.len();
    out["text"] = json!(text);
    let (fidelity, stored) = match fidelity {
        Fidelity::Display => ("display", Vec::new()),
        Fidelity::Extras(parts) => ("extras", parts),
        Fidelity::Raw(reasons) => ("raw", reasons),
    };
    out["fidelity"] = json!(fidelity);
    if !stored.is_empty() {
        out["stored"] = json!(stored);
    }
    out
}

/// The script a button's Perform Script performs: chosen from the list, in
/// this file or another, or named by a calculation (`by_name`, its text
/// when `shown`).
fn script_json(step: &ScriptStep, file: &str, names: &dyn StepNames, shown: bool) -> Value {
    match step.list_value(1) {
        Some(1) => {
            return json!({
                "by_name": step
                    .calculation(2)
                    .filter(|_| shown)
                    .map(|c| calculation_text(&c, names)),
            })
        }
        Some(0) | None => {}
        Some(choice) => {
            return json!({
                "unread": format!("a script choice {choice} OpenMaker does not know"),
            })
        }
    }
    // A layout button's step names its script whatever its flags say, as
    // the runtime reads it (`ScriptStep::target_script_id`).
    let id = step.script_id().or_else(|| step.target_script_id());
    let external = step
        .has_flag(flag::FILE_REFERENCE)
        .then(|| step.data_leaf(StepData::FILE_REFERENCES))
        .flatten();
    match (external, id) {
        // The id is the other file's; this file's script with the same id
        // is not it, and its name is in that file (script-steps.md, step
        // text).
        (Some(node), id) => match specs::data_source(node) {
            Some(source) => json!({
                "id": id,
                "data_source": {
                    "ref": reference("data_source", source, file),
                    "name": names.data_source_name(source),
                },
            }),
            None => json!({ "id": id, "unread": "a file reference that does not read" }),
        },
        (None, Some(id)) => json!({
            "ref": reference("script", id, file),
            "id": id,
            "name": names.script_name(id),
        }),
        (None, None) => json!({ "unread": "a script key that does not read" }),
    }
}
