//! The formulas and button actions of a file's layouts, as `get_source`
//! and `search_source` list them (docs/authoring.md, "Bulk source"): each
//! layout's own script triggers' parameters, and each object's formulas
//! (calc-encoding.md 8) and button action. Objects are decoded by
//! `om_layout` as `get_layout` decodes them
//! (`om_data::layout_placement::decode`); their formulas are found at the
//! attribute keys `om_layout::calcs` and `om_layout::triggers` read, by
//! the rules the design analysis reads them by (`om_data::design_refs`):
//! a tooltip only with the object's tooltip flag, a calculated icon only
//! with its button's flag, and an object's items only when they are not
//! its button step's data. A formula is kept as stored and shown as
//! `om_scripts::display::calculation_text` shows it; a button's step as
//! `get_layout`'s action `text`.

use std::collections::BTreeMap;

use om_data::layout_catalog::{self, LayoutWord};
use om_data::layout_placement;
use om_hbam::slot::{be_uint, uint_segment};
use om_hbam::{serial, OwnedNode};
use om_layout::{calcs, triggers, LayoutObject};
use om_provider::LayoutCatalogSnapshot;
use om_scripts::{Calculation, ScriptStep};

use crate::service::object_kind;

/// Layout catalog member flags of folders, their ends and separators
/// (file-metadata.md 1.1): not layouts.
const NOT_A_LAYOUT: u64 = 0x1 | 0x2 | 0x10;
/// A member's name, and a layout's object attributes `[4, 5, L, 5]`.
const NAME: u8 = 0x10;
const ATTRIBUTES: u8 = 0x05;

/// What a source holds.
pub(crate) enum Stored {
    Formula(Calculation),
    /// A button's step.
    Step(ScriptStep),
}

/// One formula or action, by its part (one of `sources::PARTS`) and, for
/// a part a holder has several of, its index: a conditional format's or
/// an item's place from 1, a trigger's event id.
pub(crate) struct Source {
    pub part: &'static str,
    pub index: Option<u64>,
    /// Why it does not read, else what it holds.
    pub stored: Result<Stored, &'static str>,
}

/// A layout, or one of its objects, with its sources.
pub(crate) struct Item {
    /// An object's name, `None` when it has none; a layout's name.
    pub name: Option<String>,
    /// An object's kind, as `get_layout` gives it; `None` for a layout.
    pub kind: Option<String>,
    pub sources: Vec<Source>,
}

/// Every layout's and object's sources, by layout and object key (`None`
/// for the layout itself), with each layout's name.
#[derive(Default)]
pub(crate) struct Layouts {
    pub names: BTreeMap<u64, String>,
    pub items: BTreeMap<(u64, Option<u64>), Item>,
}

/// The sources of the layouts in `snapshot`; folders and separators are
/// left out. A layout whose objects do not decode is listed with an
/// `objects` source that says so.
pub(crate) fn read(snapshot: &LayoutCatalogSnapshot) -> Layouts {
    let mut out = Layouts::default();
    for (&id, member) in &snapshot.members {
        let flags = layout_catalog::layout_word(
            Some(member),
            snapshot.index.as_ref(),
            id,
            LayoutWord::MemberFlags,
        );
        if flags.unwrap_or(0) & NOT_A_LAYOUT != 0 {
            continue;
        }
        let name = member
            .child(&[NAME])
            .and_then(om_scripts::node_text)
            .unwrap_or_default();
        let mut own = Vec::new();
        match layout_placement::decode(member) {
            Some(layout) => {
                for object in &layout.objects.objects {
                    let key = serial::encode(object.id);
                    let attributes = member.at(&[&[ATTRIBUTES], &key]);
                    let sources = object_sources(object, attributes);
                    // The first of a repeated key is listed.
                    if !sources.is_empty() {
                        let item = Item {
                            name: object.name.clone(),
                            kind: Some(object_kind(object)),
                            sources,
                        };
                        out.items.entry((id, Some(object.id))).or_insert(item);
                    }
                }
            }
            None => own.push(Source {
                part: "objects",
                index: None,
                stored: Err("the layout's objects do not decode, so their formulas were not read"),
            }),
        }
        trigger_sources(member, &mut own);
        if !own.is_empty() {
            let item = Item {
                name: Some(name.clone()),
                kind: None,
                sources: own,
            };
            out.items.insert((id, None), item);
        }
        out.names.insert(id, name);
    }
    out
}

/// The formula `node` holds as `part`.
fn formula(part: &'static str, index: Option<u64>, node: &OwnedNode) -> Source {
    Source {
        part,
        index,
        stored: Calculation::decode(node)
            .map(Stored::Formula)
            .ok_or("the formula's stored form does not read"),
    }
}

/// The formulas each entry of the list `node` holds at `key`, numbered
/// from 1 in stored order; only entries whose segment `keep` takes.
fn listed(
    part: &'static str,
    node: Option<&OwnedNode>,
    key: u64,
    keep: impl Fn(&OwnedNode) -> bool,
    out: &mut Vec<Source>,
) {
    let entries = node
        .into_iter()
        .flat_map(|n| &n.children)
        .filter(|e| keep(e));
    for (n, entry) in entries.enumerate() {
        if let Some(node) = entry.child(&uint_segment(key)) {
            out.push(formula(part, Some(n as u64 + 1), node));
        }
    }
}

/// An object's formulas, from its `attributes`, and its button action.
fn object_sources(object: &LayoutObject, attributes: Option<&OwnedNode>) -> Vec<Source> {
    let mut out = Vec::new();
    let step = object.script_step();
    if let Some(attributes) = attributes {
        let at = |key: u64| attributes.child(&uint_segment(key));
        let tooltip = object.flags & calcs::TOOLTIP_FLAG != 0;
        let calculated_icon = object.button.as_ref().is_some_and(|b| b.calculated_icon())
            || object
                .popover_button
                .as_ref()
                .is_some_and(|b| b.calculated_icon());
        for (key, part, active) in [
            (calcs::LABEL, "label", true),
            (calcs::TOOLTIP, "tooltip", tooltip),
            (calcs::BUTTON_TEXT, "button_text", true),
            (calcs::PLACEHOLDER, "placeholder", true),
            (calcs::PORTAL_FILTER, "portal_filter", true),
            (calcs::HIDE, "hide_condition", true),
            (calcs::ACTIVE_SEGMENT, "active_segment", true),
            (calcs::BUTTON_ICON, "calculated_icon", calculated_icon),
        ] {
            if let Some(node) = at(key).filter(|_| active) {
                out.push(formula(part, None, node));
            }
        }
        // A button's items are its step's data, read with its step.
        let entry = calcs::ENTRY_FORMULA;
        if step.is_none() {
            listed("item", at(calcs::ITEMS), entry, |_| true, &mut out);
        }
        // Each format is keyed by two bytes; their count beside them by one.
        let format = |entry: &OwnedNode| entry.segment.len() == 2;
        let conditions = at(calcs::CONDITIONS);
        listed("conditional_format", conditions, entry, format, &mut out);
        let web = attributes.child(calcs::WEB_ADDRESS);
        if let Some(node) = web.and_then(|w| w.child(&uint_segment(calcs::WEB_ADDRESS_FORMULA))) {
            out.push(formula("web_address", None, node));
        }
        trigger_sources(attributes, &mut out);
    }
    if let Some(step) = step {
        out.push(Source {
            part: "action",
            index: None,
            stored: ScriptStep::from_layout(step)
                .map(Stored::Step)
                .ok_or("the button's step does not read"),
        });
    }
    out
}

/// The parameter of each script trigger in `holder`'s trigger cache, by
/// event id.
fn trigger_sources(holder: &OwnedNode, out: &mut Vec<Source>) {
    let entries = holder.at(&[
        &uint_segment(triggers::CACHE),
        &uint_segment(triggers::ENTRIES),
    ]);
    for entry in entries.into_iter().flat_map(|n| &n.children) {
        let parameter = entry.child(&uint_segment(triggers::PARAMETER));
        if let (Some(event), Some(node)) = (be_uint(&entry.segment), parameter) {
            out.push(formula("script_trigger", Some(event), node));
        }
    }
}
