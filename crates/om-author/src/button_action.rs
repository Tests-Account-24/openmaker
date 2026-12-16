//! What a layout's buttons do, as `get_layout` gives each button's, button
//! bar segment's, grouped button's and popover button's `action`
//! (docs/authoring.md, "Buttons on layouts"). A button stores one script
//! step, Perform Script or a single step, with its data in the object's
//! attribute `11` (layout-model.md 5.3.3); `om_layout` decodes it,
//! `om_scripts` reads it as the runtime and design analysis do
//! (`om_data::design_refs`), and its text is the form `get_script` gives.
//! A step that does not read, or that the text form carries only in part,
//! says so in its action; it never fails the layout.
//!
//! The text and names the actions carry are bounded by [`Budget`]: a
//! file's step data and names can be as large as a hostile file makes
//! them, and one name can be repeated by every button that names it.

use std::cell::Cell;

use om_formula::{Function, Names, PluginFunctionId};
use om_hbam::OwnedNode;
use om_layout::{LayoutObject, ObjectKind};
use om_scripts::display::{calculation_text, step_text_fidelity, Fidelity, Lookup, StepNames};
use om_scripts::{specs, ScriptStep, ScriptTarget};
use serde_json::{json, Value};

use crate::refs::reference;

/// Perform Script (catalogs/script-steps.csv).
const PERFORM_SCRIPT: u16 = 1;

/// The most text and names one layout's actions give: far above what a
/// layout's buttons hold in practice, small next to the step data and
/// names a damaged or hostile file can store.
pub const MAX_ACTION_TEXT_BYTES: usize = 1 << 20;

/// What is left of [`MAX_ACTION_TEXT_BYTES`] for one layout's actions,
/// taken in the layout's stored order. Every text and name an action
/// carries is charged: its step text, `stored` parts, parameter, script
/// name calculation, script name and data source name. The first action
/// that does not fit spends it. That action and every later one keep
/// their kind, step, and script ids and references, give their text and
/// names as `null` and say so in `omitted`; they are not rendered and look
/// up no names. A step is decoded only when what it stores fits what is
/// left, so a step storing more, and every one after it, is never copied
/// out of the layout.
pub struct Budget {
    left: usize,
    spent: bool,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            left: MAX_ACTION_TEXT_BYTES,
            spent: false,
        }
    }
}

impl Budget {
    /// Whether `bytes` would fit; spends the budget when they would not.
    fn fits(&mut self, bytes: usize) -> bool {
        self.spent |= bytes > self.left;
        !self.spent
    }

    /// Take `bytes`, or spend the budget when they do not fit.
    fn take(&mut self, bytes: usize) -> bool {
        let fits = self.fits(bytes);
        if fits {
            self.left -= bytes;
        }
        fits
    }
}

/// What a layout object stores as its action, before the file's names are
/// read.
pub enum Stored<'a> {
    /// A button or button bar segment with no step (step 0): clicking it
    /// does nothing.
    Nothing,
    /// A popover button opens its popover, the object with this key (0
    /// when it names none).
    Popover(u64),
    /// A step whose id or value does not fit a script step.
    Unread(i32),
    /// A step, left in the layout: its data is decoded only when the
    /// budget has room for it, one step at a time.
    Step {
        stored: &'a om_layout::ScriptStep,
        /// The step read only as far as the script it performs
        /// ([`ScriptStep::from_layout_target`]), whatever it stores.
        outline: ScriptStep,
        /// The bytes its descriptor and data store.
        size: usize,
    },
}

impl<'a> Stored<'a> {
    pub fn is_step(&self) -> bool {
        matches!(self, Stored::Step { .. })
    }

    /// The layout's step `stored`, without copying its data.
    fn step(stored: &'a om_layout::ScriptStep) -> Self {
        match ScriptStep::from_layout_target(stored) {
            Some(outline) => Stored::Step {
                stored,
                outline,
                size: stored.reserved.len() + stored.data.as_ref().map_or(0, tree_bytes),
            },
            None => Stored::Unread(stored.id),
        }
    }
}

/// The action `object` stores, if it is an object that has one: a button
/// (each button bar segment is one), a group with a step (a grouped
/// button), or a popover button.
pub fn stored(object: &LayoutObject) -> Option<Stored<'_>> {
    if object.kind() == ObjectKind::PopoverButton {
        let popover = object.popover_button.as_ref().map_or(0, |p| p.popover_key);
        return Some(Stored::Popover(popover));
    }
    match object.script_step() {
        Some(step) => Some(Stored::step(step)),
        None => (object.kind() == ObjectKind::Button).then_some(Stored::Nothing),
    }
}

/// The bytes `node`'s tree stores, its keys and values, counted without
/// recursion.
fn tree_bytes(node: &OwnedNode) -> usize {
    let mut total = 0usize;
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        let value = node.value.as_ref().map_or(0, Vec::len);
        total = total.saturating_add(node.segment.len() + value);
        stack.extend(&node.children);
    }
    total
}

/// `stored` as `get_layout` gives it, an object of layout `layout` of
/// `file`, with the file's `names`, charged to `budget`.
pub fn action_json(
    stored: &Stored,
    layout: u64,
    file: &str,
    names: &dyn StepNames,
    budget: &mut Budget,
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
        Stored::Step {
            stored,
            outline,
            size,
        } => step_json(stored, outline, *size, file, names, budget),
    }
}

fn step_json(
    stored: &om_layout::ScriptStep,
    outline: &ScriptStep,
    size: usize,
    file: &str,
    names: &dyn StepNames,
    budget: &mut Budget,
) -> Value {
    let perform = outline.id() == PERFORM_SCRIPT;
    let mut out = json!({
        "kind": if perform { "perform_script" } else { "single_step" },
        "step_id": outline.id(),
        "step": outline.name(),
    });
    // Decoding and rendering grow with the data a step stores, and
    // rendering with the names it looks up. A step storing more than is
    // left is not decoded: its target is its outline's. `Metered` stops a
    // rendered step's names at what is left.
    let step = budget
        .fits(size)
        .then(|| ScriptStep::from_layout(stored))
        .flatten();
    let target = perform.then(|| Target::of(step.as_ref().unwrap_or(outline)));
    let shown = step
        .as_ref()
        .and_then(|step| Shown::render(step, target.as_ref(), names, budget.left))
        .filter(|shown| budget.take(shown.bytes()));
    if let Some(target) = &target {
        let name = shown.as_ref().and_then(|s| s.name.as_deref());
        out["script"] = target.json(file, name);
        out["parameter"] = json!(shown.as_ref().and_then(|s| s.parameter.as_deref()));
    }
    let Some(shown) = shown else {
        budget.spent = true;
        out["text"] = Value::Null;
        out["omitted"] = json!(format!(
            "The layout's button actions pass {} KB of text and names; this one's are left out.",
            MAX_ACTION_TEXT_BYTES / 1024
        ));
        return out;
    };
    out["text"] = json!(shown.text);
    out["fidelity"] = json!(shown.fidelity);
    if !shown.stored.is_empty() {
        out["stored"] = json!(shown.stored);
    }
    out
}

/// A step's text and names, rendered within a limit.
struct Shown {
    text: String,
    fidelity: &'static str,
    stored: Vec<String>,
    parameter: Option<String>,
    /// The name the `script` gives: the script name calculation's text,
    /// the script's name, or the other file's data source's name.
    name: Option<String>,
}

impl Shown {
    /// `step` with `names`, or `None` when the names it looks up pass
    /// `limit` bytes. A Perform Script's `target` adds its parameter and
    /// name.
    fn render(
        step: &ScriptStep,
        target: Option<&Target>,
        names: &dyn StepNames,
        limit: usize,
    ) -> Option<Self> {
        let names = Metered {
            names,
            limit,
            used: Cell::new(0),
        };
        let (text, fidelity) = step_text_fidelity(step, &names);
        let (fidelity, stored) = match fidelity {
            Fidelity::Display => ("display", Vec::new()),
            Fidelity::Extras(parts) => ("extras", parts),
            Fidelity::Raw(reasons) => ("raw", reasons),
        };
        let parameter = target
            .and_then(|_| step.calculation(0))
            .map(|c| calculation_text(&c, &names));
        let name = target.and_then(|t| t.name(step, &names));
        (!names.over()).then_some(Self {
            text,
            fidelity,
            stored,
            parameter,
            name,
        })
    }

    /// The bytes it adds to the output.
    fn bytes(&self) -> usize {
        let optional = |s: &Option<String>| s.as_ref().map_or(0, String::len);
        self.stored
            .iter()
            .map(String::len)
            .fold(self.text.len(), usize::saturating_add)
            .saturating_add(optional(&self.parameter))
            .saturating_add(optional(&self.name))
    }
}

/// The script a button's Perform Script performs, as the runtime picks it
/// ([`ScriptStep::script_target`]): named by a calculation, a script of
/// this file, or a script of another file.
enum Target {
    /// The calculation in this slot names the script.
    ByName(u16),
    Here(u64),
    /// Script `id` of the file the data source `source` names; `None` when
    /// the step stores no script key.
    There {
        id: Option<u64>,
        source: u64,
    },
    /// A target that does not read, and why; `id` when its key reads.
    Unread {
        id: Option<u64>,
        reason: String,
    },
}

impl Target {
    fn of(step: &ScriptStep) -> Self {
        let choice = step.list_value(1);
        if let Some(choice @ 2..) = choice {
            return Target::Unread {
                id: None,
                reason: format!("The step's script choice {choice} is not one OpenMaker knows."),
            };
        }
        match step.script_target(true) {
            ScriptTarget::Named(slot) => Target::ByName(slot),
            ScriptTarget::Key {
                id,
                file: Some(reference),
            } => match specs::data_source(reference) {
                Some(source) => Target::There { id, source },
                None => Target::Unread {
                    id,
                    reason: "The step's file reference does not read.".into(),
                },
            },
            ScriptTarget::Key {
                id: Some(id),
                file: None,
            } => Target::Here(id),
            ScriptTarget::Key {
                id: None,
                file: None,
            } => Target::Unread {
                id: None,
                reason: if choice == Some(1) {
                    "The step names its script by name but stores no name calculation, \
                     and it stores no script key."
                } else {
                    "The step stores no script key."
                }
                .into(),
            },
        }
    }

    /// The name `json` shows, looked up in `names`.
    fn name(&self, step: &ScriptStep, names: &dyn StepNames) -> Option<String> {
        match self {
            Target::ByName(slot) => step.calculation(*slot).map(|c| calculation_text(&c, names)),
            Target::Here(id) => names.script_name(*id).map(str::to_owned),
            Target::There { source, .. } => names.data_source_name(*source).map(str::to_owned),
            Target::Unread { .. } => None,
        }
    }

    /// The target as `get_layout`'s `script`, with its `name`.
    fn json(&self, file: &str, name: Option<&str>) -> Value {
        match self {
            Target::ByName(_) => json!({ "by_name": name }),
            Target::Here(id) => json!({
                "ref": reference("script", id, file),
                "id": id,
                "name": name,
            }),
            // The id is the other file's; this file's script with the
            // same id is not it, and its name is in that file
            // (script-steps.md, step text).
            Target::There { id, source } => {
                let mut out = json!({
                    "data_source": {
                        "ref": reference("data_source", source, file),
                        "name": name,
                    },
                });
                match id {
                    Some(id) => out["id"] = json!(id),
                    None => {
                        out["unread"] = json!("The step stores no script key for the other file.")
                    }
                }
                out
            }
            Target::Unread { id, reason } => {
                let mut out = json!({ "unread": reason });
                if let Some(id) = id {
                    out["id"] = json!(id);
                }
                out
            }
        }
    }
}

/// `names`, metered: each name it gives counts against `limit` bytes, and
/// past it, it gives and finds nothing more. Rendering a step whose names
/// pass what is left so copies no more than that, and looks nothing more
/// up, nor asks for a related file.
struct Metered<'a> {
    names: &'a dyn StepNames,
    limit: usize,
    used: Cell<usize>,
}

impl Metered<'_> {
    fn over(&self) -> bool {
        self.used.get() > self.limit
    }

    /// Count `bytes` of names; whether they stay within the limit.
    fn charge(&self, bytes: usize) -> bool {
        self.used.set(self.used.get().saturating_add(bytes));
        !self.over()
    }

    /// The name `lookup` gives, counted; `None`, without looking, once
    /// past the limit.
    fn ask<'s>(
        &'s self,
        lookup: impl FnOnce(&'s dyn StepNames) -> Option<&'s str>,
    ) -> Option<&'s str> {
        if self.over() {
            return None;
        }
        let name = lookup(self.names)?;
        self.charge(name.len()).then_some(name)
    }

    /// The function `lookup` gives, its name counted as [`Metered::ask`]
    /// counts a name.
    fn function<'s>(
        &'s self,
        lookup: impl FnOnce(&'s dyn Names) -> Option<Function<'s>>,
    ) -> Option<Function<'s>> {
        if self.over() {
            return None;
        }
        let function = lookup(self.names.calc_names())?;
        self.charge(function.name.len()).then_some(function)
    }

    /// What `lookup` finds, or `nothing`, without looking, once past the
    /// limit.
    fn find<T>(&self, nothing: T, lookup: impl FnOnce(&dyn StepNames) -> T) -> T {
        if self.over() {
            nothing
        } else {
            lookup(self.names)
        }
    }
}

impl Names for Metered<'_> {
    fn occurrence_name(&self, occurrence: u64) -> Option<&str> {
        self.ask(|n| n.calc_names().occurrence_name(occurrence))
    }

    fn find_occurrence(&self, name: &str) -> Option<u64> {
        self.find(None, |n| n.calc_names().find_occurrence(name))
    }

    fn field_name(&self, occurrence: u64, field: u64) -> Option<&str> {
        self.ask(|n| n.calc_names().field_name(occurrence, field))
    }

    fn find_field(&self, occurrence: u64, name: &str) -> Option<u64> {
        self.find(None, |n| n.calc_names().find_field(occurrence, name))
    }

    fn is_summary_field(&self, occurrence: u64, field: u64) -> Option<bool> {
        self.find(None, |n| n.calc_names().is_summary_field(occurrence, field))
    }

    fn custom_function(&self, id: u64) -> Option<Function<'_>> {
        self.function(|n| n.custom_function(id))
    }

    fn find_custom_function(&self, name: &str) -> Option<u64> {
        self.find(None, |n| n.calc_names().find_custom_function(name))
    }

    fn plugin_function(&self, id: PluginFunctionId) -> Option<Function<'_>> {
        self.function(|n| n.plugin_function(id))
    }

    fn find_plugin_function(&self, name: &str) -> Option<PluginFunctionId> {
        self.find(None, |n| n.calc_names().find_plugin_function(name))
    }

    fn builtin_known(&self, id: PluginFunctionId) -> bool {
        self.names.calc_names().builtin_known(id)
    }
}

impl StepNames for Metered<'_> {
    fn calc_names(&self) -> &dyn Names {
        self
    }

    fn decimal_comma(&self) -> bool {
        self.names.decimal_comma()
    }

    fn layout_name(&self, id: u64) -> Option<&str> {
        self.ask(|n| n.layout_name(id))
    }

    fn layout_occurrence_name(&self, id: u64) -> Option<&str> {
        self.ask(|n| n.layout_occurrence_name(id))
    }

    fn script_name(&self, id: u64) -> Option<&str> {
        self.ask(|n| n.script_name(id))
    }

    fn other_script_name(&self, source: u64, id: u64) -> Option<&str> {
        self.ask(|n| n.other_script_name(source, id))
    }

    fn table_name(&self, id: u64) -> Option<&str> {
        self.ask(|n| n.table_name(id))
    }

    fn data_source_name(&self, id: u64) -> Option<&str> {
        self.ask(|n| n.data_source_name(id))
    }

    fn menu_set_name(&self, id: u64) -> Option<&str> {
        self.ask(|n| n.menu_set_name(id))
    }

    fn find_layout(&self, name: &str, occurrence: Option<&str>) -> Lookup {
        self.find(Lookup::Missing, |n| n.find_layout(name, occurrence))
    }

    fn find_script(&self, name: &str) -> Lookup {
        self.find(Lookup::Missing, |n| n.find_script(name))
    }

    fn find_other_script(&self, source: u64, name: &str) -> Lookup {
        self.find(Lookup::Missing, |n| n.find_other_script(source, name))
    }

    fn find_data_source(&self, name: &str) -> Lookup {
        self.find(Lookup::Missing, |n| n.find_data_source(name))
    }

    fn find_table(&self, name: &str) -> Lookup {
        self.find(Lookup::Missing, |n| n.find_table(name))
    }

    fn find_value_list(&self, name: &str) -> Lookup {
        self.find(Lookup::Missing, |n| n.find_value_list(name))
    }

    fn find_occurrence(&self, name: &str) -> Lookup {
        self.find(Lookup::Missing, |n| n.find_occurrence(name))
    }

    fn find_field(&self, occurrence: u64, name: &str) -> Lookup {
        self.find(Lookup::Missing, |n| n.find_field(occurrence, name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_scripts::flag;

    /// Every script named by one long name, counting the lookups.
    struct LongNames {
        name: String,
        asked: Cell<usize>,
    }

    impl StepNames for LongNames {
        fn calc_names(&self) -> &dyn Names {
            &om_formula::NoNames
        }

        fn script_name(&self, _id: u64) -> Option<&str> {
            self.asked.set(self.asked.get() + 1);
            Some(&self.name)
        }
    }

    /// `step` as a layout object stores it.
    fn on_layout(step: &ScriptStep, data: Option<OwnedNode>) -> om_layout::ScriptStep {
        om_layout::ScriptStep {
            id: step.opcode.into(),
            value: step.value.into(),
            flags: step.flags as i32,
            reserved: step.reserved.to_vec(),
            data: data.or_else(|| step.data.as_ref().map(|d| d.encode(&[0x11]))),
            ..Default::default()
        }
    }

    /// One long script name repeated by many buttons, with and without
    /// `kScriptKey` (the text shows the name only with it), stays within
    /// the budget; once it is spent, the later actions keep their script's
    /// id and reference, are not rendered and look up no name. Steps
    /// storing more than is left are not decoded: they stay the layout's,
    /// and their target comes from an outline far smaller than what they
    /// store, the same target the whole step gives.
    #[test]
    fn button_actions_stay_within_their_budget() {
        let names = LongNames {
            name: "s".repeat(16 << 10),
            asked: Cell::new(0),
        };
        let mut budget = Budget::default();
        let mut carried = 0;
        let mut spent = None;
        for n in 0..96 {
            let mut step = om_data::layout_placement::perform_script_step(5, None).unwrap();
            step.set_flag(flag::SCRIPT_KEY, n % 2 == 0);
            let step = on_layout(&step, None);
            let asked = names.asked.get();
            let action = action_json(&Stored::step(&step), 1, "F.fmp12", &names, &mut budget);
            let script = &action["script"];
            assert_eq!(script["ref"], "script:5@F.fmp12", "{action:#}");
            assert_eq!(script["id"], 5);
            match &action["text"] {
                Value::String(text) => {
                    assert!(spent.is_none(), "action {n} shown after {spent:?}");
                    carried += text.len() + script["name"].as_str().unwrap().len();
                }
                _ => {
                    assert!(action["omitted"].is_string(), "{action:#}");
                    assert_eq!(script["name"], Value::Null);
                    match spent {
                        None => spent = Some(n),
                        Some(_) => assert_eq!(names.asked.get(), asked, "action {n} looked"),
                    }
                }
            }
        }
        assert!(carried <= MAX_ACTION_TEXT_BYTES, "{carried} bytes");
        assert!(spent.is_some_and(|n| n > 0), "{spent:?}");

        // Each step stores a 4 MiB calculation, chunked as FileMaker stores
        // one, in the slot the case names; script 7 is in `mReserved`.
        const LARGE: usize = 4 << 20;
        let calculation = || om_scripts::Calculation::new(None, vec![0x10; LARGE]).encode(&[5]);
        let slot = |n: u16, choice: Option<u32>, children: Vec<OwnedNode>| OwnedNode {
            segment: n.to_be_bytes().to_vec(),
            value: choice.map(|c| c.to_be_bytes().to_vec()),
            push: true,
            children,
        };
        let by_name = json!({ "by_name": null });
        let cases = [
            // No script key, a slot 1 name calculation.
            (0, vec![slot(1, None, vec![calculation()])], by_name.clone()),
            // By name: list choice 1, the name calculation in slot 2.
            (
                flag::SCRIPT_KEY,
                vec![slot(1, Some(1), vec![]), slot(2, None, vec![calculation()])],
                by_name,
            ),
            // Another file's script, with a parameter.
            (
                flag::SCRIPT_KEY | flag::FILE_REFERENCE,
                vec![
                    slot(0, None, vec![calculation()]),
                    OwnedNode::leaf([om_scripts::StepData::FILE_REFERENCES], [1, 1]),
                ],
                json!({
                    "data_source": { "ref": "data_source:1@F.fmp12", "name": null },
                    "id": 7,
                }),
            ),
            // Slot 1's `05` stores a value, not a calculation: the key.
            (
                0,
                vec![slot(1, None, vec![OwnedNode::leaf([5], vec![0; LARGE])])],
                json!({ "ref": "script:7@F.fmp12", "id": 7, "name": null }),
            ),
        ];
        let names = LongNames {
            name: "Greeting".into(),
            asked: Cell::new(0),
        };
        let mut budget = Budget::default();
        for (flags, children, script) in cases {
            let mut step = om_data::layout_placement::perform_script_step(7, None).unwrap();
            step.flags = flags;
            let step = on_layout(&step, Some(OwnedNode::list([0x11], children)));
            let stored = Stored::step(&step);
            let Stored::Step {
                stored: kept,
                outline,
                size,
            } = &stored
            else {
                panic!("{flags:#x} does not read");
            };
            assert!(std::ptr::eq(*kept, &step), "{flags:#x} copied the step");
            assert!(*size > LARGE, "{size}");
            let outline_bytes = outline.data.as_ref().unwrap().memory_within(4 << 10);
            assert!(outline_bytes.is_some(), "{flags:#x} outline");

            let action = action_json(&stored, 1, "F.fmp12", &names, &mut budget);
            assert!(action["omitted"].is_string(), "{action:#}");
            assert_eq!(action["script"], script, "{action:#}");
            let whole = ScriptStep::from_layout(&step).unwrap();
            assert_eq!(Target::of(&whole).json("F.fmp12", None), script);
        }
        assert_eq!(names.asked.get(), 0);
        assert_eq!(budget.left, MAX_ACTION_TEXT_BYTES);
    }
}
