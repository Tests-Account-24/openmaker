//! The formulas and button actions of a file's layouts, as `get_source`
//! and `search_source` list them (docs/authoring.md, "Bulk source"): each
//! layout's own script triggers' parameters, and each object's formulas
//! (calc-encoding.md 8) and button action, its table view's objects'
//! (`[4, 5, L, 0d]`, layout-model.md 10.14) as its own. Objects are
//! decoded by `om_layout` as `get_layout` decodes them
//! (`om_data::layout_placement::decode`); their formulas are found at the
//! attribute keys `om_layout::calcs` and `om_layout::triggers` read, by
//! the rules the design analysis reads them by (`om_data::design_refs`):
//! a tooltip only with the object's tooltip flag, a calculated icon only
//! with its button's flag, and an object's items only when they are not
//! its button step's data. A formula is kept as stored and shown as
//! `om_scripts::display::calculation_text` shows it; a button's step as
//! `get_layout`'s action `text`.
//!
//! What is kept is bounded: a layout's objects are counted, then their
//! ids read, in the store that is decoded, before the layout is decoded,
//! and a layout of more than [`MAX_LAYOUT_OBJECTS`], or whose objects
//! repeat an id, is not read; a table view's objects likewise. A layout
//! whose sources would take those kept past [`MAX_SOURCES`] is not read,
//! nor any after it. A layout whose objects are not read is listed with an
//! `objects` source that says why, one whose table view's are not with a
//! `table_view` source.

use std::collections::{BTreeMap, HashSet};

use om_data::layout_catalog::{self, LayoutWord};
use om_data::layout_placement;
use om_hbam::slot::{be_uint, uint_segment};
use om_hbam::{serial, OwnedNode};
use om_layout::wire::{Fields, Value};
use om_layout::{calcs, triggers, LayoutObject, ObjectStore};
use om_provider::LayoutCatalogSnapshot;
use om_scripts::{Calculation, ScriptStep};

use crate::service::object_kind;

/// Layout catalog member flags of folders, their ends and separators
/// (file-metadata.md 1.1): not layouts.
const NOT_A_LAYOUT: u64 = 0x1 | 0x2 | 0x10;
/// A member's name, a layout's object attributes `[4, 5, L, 5]`, its
/// table view `[4, 5, L, 0d]` and, in that, the view's object store `07`
/// (layout-model.md 10.14).
const NAME: u8 = 0x10;
const ATTRIBUTES: u8 = 0x05;
const TABLE_VIEW: u8 = 0x0d;
const OBJECT_STORE: u8 = 0x07;
/// A layout's objects: its object store's field 2 (layout-model.md 5).
const STORED_OBJECT: u32 = 2;

/// The most objects a layout may have for them to be decoded, each a
/// `LayoutObject` far larger than its stored bytes; a layout with more
/// is not read. OpenMaker's own bound.
const MAX_LAYOUT_OBJECTS: usize = 100_000;
/// The most formulas and actions kept from all layouts; the layouts past
/// it are not read. OpenMaker's own bound.
const MAX_SOURCES: usize = 1_000_000;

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

/// Which of a layout's items: the layout, one of its objects, or one of
/// its table view's objects, keyed apart from the layout's; in listing
/// order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Holder {
    Layout,
    Object(u64),
    TableView(u64),
}

/// A layout, one of its objects, or a catalog's member, with its sources.
pub(crate) struct Item {
    /// An object's name, `None` when it has none; a layout's name.
    pub name: Option<String>,
    /// An object's kind, as `get_layout` gives it; `None` for a layout or
    /// a catalog's member.
    pub kind: Option<String>,
    pub sources: Vec<Source>,
}

/// Every layout's and object's sources, by layout and holder, with each
/// layout's name.
#[derive(Default)]
pub(crate) struct Layouts {
    pub names: BTreeMap<u64, String>,
    pub items: BTreeMap<(u64, Holder), Item>,
}

/// The sources of the layouts in `snapshot`; folders and separators are
/// left out. A layout whose objects do not decode, or are not read (see
/// the module's bounds), is listed with an `objects` source that says so.
pub(crate) fn read(snapshot: &LayoutCatalogSnapshot) -> Layouts {
    let mut out = Layouts::default();
    let mut budget = Budget {
        left: MAX_SOURCES,
        passed: false,
    };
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
        let mut items = Vec::new();
        let read = if budget.passed {
            Err(PAST_SOURCES)
        } else {
            let check = |store: &[u8]| check_objects(store, false);
            layout_placement::decode_checked(member, check).and_then(|layout| {
                layout.ok_or("the layout's objects do not decode, so their formulas were not read")
            })
        };
        let attributes = member.child(&[ATTRIBUTES]);
        match read {
            Ok(layout) => {
                let objects = &layout.objects.objects;
                objects_sources(objects, attributes, Holder::Object, &mut items, &mut budget);
            }
            Err(reason) => own.push(not_read_because(reason)),
        }
        trigger_sources(member, &mut own, &mut budget);
        if let Some(view) = member.child(&[TABLE_VIEW]).filter(|_| !budget.passed) {
            table_view(view, &mut own, &mut items, &mut budget);
        }
        if budget.passed {
            // A layout is read whole or not at all.
            items.clear();
            own = vec![not_read_because(PAST_SOURCES)];
        }
        for (holder, item) in items {
            out.items.insert((id, holder), item);
        }
        if !own.is_empty() {
            let item = Item {
                name: Some(name.clone()),
                kind: None,
                sources: own,
            };
            out.items.insert((id, Holder::Layout), item);
        }
        out.names.insert(id, name);
    }
    out
}

/// Why a trigger's parameter was not read: its event's key is not two
/// bytes.
const NOT_AN_EVENT: &str =
    "the trigger's event is not keyed by two bytes, so its parameter was not read";

/// Why a layout's formulas were not read once the layouts' passed
/// [`MAX_SOURCES`].
const PAST_SOURCES: &str = "the layouts' formulas and actions passed 1,000,000, the most one \
                            read keeps, so this layout's were not read";

/// Each of `objects`' sources, from its attributes in `attributes`, kept
/// in `items` as `holder` makes its key, as far as `budget` lasts.
fn objects_sources(
    objects: &[LayoutObject],
    attributes: Option<&OwnedNode>,
    holder: fn(u64) -> Holder,
    items: &mut Vec<(Holder, Item)>,
    budget: &mut Budget,
) {
    for object in objects {
        if budget.passed {
            return;
        }
        let key = serial::encode(object.id);
        let attributes = attributes.and_then(|a| a.child(&key));
        let sources = object_sources(object, attributes, budget);
        if !sources.is_empty() {
            // A table view's objects are decoded without their attributes,
            // so their names are read from them as the layout's are.
            let stored = || attributes?.child(&[NAME]).and_then(om_scripts::node_text);
            let name = object.name.clone().or_else(stored);
            let item = Item {
                name: name.filter(|name| !name.is_empty()),
                kind: Some(object_kind(object)),
                sources,
            };
            items.push((holder(object.id), item));
        }
    }
}

/// The objects of a layout's table view `view` (layout-model.md 10.14),
/// with its own object store `07` and attributes `05`, and trigger caches
/// of their own (file-metadata.md 7.1), bounded as the layout's objects
/// are. A store that does not read or decode, or is not decoded, adds a
/// `table_view` source to `own` that says why.
fn table_view(
    view: &OwnedNode,
    own: &mut Vec<Source>,
    items: &mut Vec<(Holder, Item)>,
    budget: &mut Budget,
) {
    let Some(store) = view.child(&[OBJECT_STORE]) else {
        return;
    };
    let decoded = match om_scripts::node_bytes(store) {
        Some(bytes) if bytes.is_empty() => return,
        Some(bytes) => check_objects(&bytes, true).and_then(|()| {
            ObjectStore::decode(&bytes).map_err(|_| {
                "the table view's objects do not decode, so their formulas were not read"
            })
        }),
        None => Err(
            "the table view's object store does not read, so its objects' \
             formulas were not read",
        ),
    };
    match decoded {
        Ok(store) => {
            let attributes = view.child(&[ATTRIBUTES]);
            objects_sources(&store.objects, attributes, Holder::TableView, items, budget);
        }
        Err(reason) => budget.keep(own, || Source {
            part: "table_view",
            index: None,
            stored: Err(reason),
        }),
    }
}

/// The sources still to be kept, and whether a layout passed them.
struct Budget {
    left: usize,
    passed: bool,
}

impl Budget {
    /// Keep `source` in `out` while the budget lasts.
    fn keep(&mut self, out: &mut Vec<Source>, source: impl FnOnce() -> Source) {
        match self.left.checked_sub(1) {
            Some(left) if !self.passed => {
                self.left = left;
                out.push(source());
            }
            _ => self.passed = true,
        }
    }
}

/// A layout's `objects` source: why its objects' formulas were not read.
fn not_read_because(reason: &'static str) -> Source {
    Source {
        part: "objects",
        index: None,
        stored: Err(reason),
    }
}

/// Whether the layout whose object `store` this is, the one that is
/// decoded, or its table view, is decoded: its objects are counted
/// without decoding them, then each object's id is read as decoding reads
/// it, one object at a time and without its attributes. Decoding the layout gives each object
/// its id's attributes, formulas among them, so an id held by many
/// objects would be decoded once for each; ids are unique within a layout
/// (layout-model.md 5.2). A store that does not decode is left for
/// decoding to refuse.
fn check_objects(store: &[u8], table_view: bool) -> Result<(), &'static str> {
    let objects = || {
        Fields::new(store, "LayoutObjectStore")
            .map_while(Result::ok)
            .filter(|field| field.number == STORED_OBJECT)
    };
    if objects().take(MAX_LAYOUT_OBJECTS + 1).count() > MAX_LAYOUT_OBJECTS {
        return Err(match table_view {
            false => "the layout has more than 100,000 objects, so their formulas were not read",
            true => "the table view has more than 100,000 objects, so their formulas were not read",
        });
    }
    let mut ids = HashSet::new();
    for field in objects() {
        let Value::Bytes(bytes) = field.value else {
            continue;
        };
        let Ok(object) = LayoutObject::decode(bytes) else {
            return Ok(());
        };
        if !ids.insert(object.id) {
            return Err(match table_view {
                false => "the layout's objects repeat an id, so their formulas were not read",
                true => "the table view's objects repeat an id, so their formulas were not read",
            });
        }
    }
    Ok(())
}

/// The formula `node` holds as `part`.
pub(crate) fn formula(part: &'static str, index: Option<u64>, node: &OwnedNode) -> Source {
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
    budget: &mut Budget,
) {
    let entries = node
        .into_iter()
        .flat_map(|n| &n.children)
        .filter(|e| keep(e));
    for (n, entry) in entries.enumerate() {
        if budget.passed {
            return;
        }
        if let Some(node) = entry.child(&uint_segment(key)) {
            budget.keep(out, || formula(part, Some(n as u64 + 1), node));
        }
    }
}

/// An object's formulas, from its `attributes`, and its button action,
/// as far as `budget` lasts.
fn object_sources(
    object: &LayoutObject,
    attributes: Option<&OwnedNode>,
    budget: &mut Budget,
) -> Vec<Source> {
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
                budget.keep(&mut out, || formula(part, None, node));
            }
        }
        // A button's items are its step's data, read with its step.
        let entry = calcs::ENTRY_FORMULA;
        if step.is_none() {
            let items = at(calcs::ITEMS);
            listed("item", items, entry, |_| true, &mut out, budget);
        }
        // Each format is keyed by two bytes; their count beside them by one.
        let format = |entry: &OwnedNode| entry.segment.len() == 2;
        let conditions = at(calcs::CONDITIONS);
        listed(
            "conditional_format",
            conditions,
            entry,
            format,
            &mut out,
            budget,
        );
        let web = attributes.child(calcs::WEB_ADDRESS);
        if let Some(node) = web.and_then(|w| w.child(&uint_segment(calcs::WEB_ADDRESS_FORMULA))) {
            budget.keep(&mut out, || formula("web_address", None, node));
        }
        trigger_sources(attributes, &mut out, budget);
    }
    if let Some(step) = step {
        budget.keep(&mut out, || Source {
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
/// event id. An event is keyed by two bytes (file-metadata.md 7.1): an
/// entry keyed otherwise is listed with no index and not read, so it
/// neither takes nor shares another trigger's place.
fn trigger_sources(holder: &OwnedNode, out: &mut Vec<Source>, budget: &mut Budget) {
    let entries = holder.at(&[
        &uint_segment(triggers::CACHE),
        &uint_segment(triggers::ENTRIES),
    ]);
    for entry in entries.into_iter().flat_map(|n| &n.children) {
        let Some(node) = entry.child(&uint_segment(triggers::PARAMETER)) else {
            continue;
        };
        if budget.passed {
            return;
        }
        budget.keep(out, || match &entry.segment[..] {
            event @ [_, _] => formula("script_trigger", be_uint(event), node),
            _ => Source {
                part: "script_trigger",
                index: None,
                stored: Err(NOT_AN_EVENT),
            },
        });
    }
}
