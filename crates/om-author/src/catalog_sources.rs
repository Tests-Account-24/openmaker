//! The stored formulas of a file's value lists, custom menus and fields'
//! storage options, as `get_source` and `search_source` list them
//! (docs/authoring.md, "Bulk source"; calc-encoding.md 8). Each is read
//! where, and by the rules by which, the design analysis reads it
//! (`om_data::design_refs::catalogs`): a value list's calculation
//! `[21, 5, V, 05]` only when its definition says the list is calculated
//! (`om_data::meta::ValueList`), since one kept from when it was is never
//! evaluated; a field's external storage path `[T, 3, 5, F, 27]` only when
//! its definition stores the container externally (containers.md 8.1); a
//! field's display names calculation `[T, 3, 5, F, 31]` whenever stored
//! (file-metadata.md 1.2). The design analysis does not decode custom
//! menus; their install-when formula `[41, 5, M, 25]` and each item's name
//! and install-when formulas `[41, 5, M, 05, I, 10]` and `[.., 25]` are read
//! at the keys calc-encoding.md 8.1 gives, with the same formula codec.
//!
//! A formula is kept as stored and shown as a layout's is
//! ([`crate::layout_sources`]); what is kept is no larger than the
//! catalogs read.

use std::collections::BTreeMap;

use om_data::meta::{ValueList, ValueSource};
use om_data::{SchemaField, SchemaFieldKind};
use om_hbam::slot::{be_uint, uint_segment};
use om_hbam::{FieldOptions, KeySegment, Node, OwnedNode};

use crate::layout_sources::{formula, Item, Source};

/// A catalog member's name.
const NAME: u8 = 0x10;
/// A value list's calculation (file-metadata.md 6).
const LIST_CALCULATION: u8 = 0x05;
/// A custom menu's and an item's install-when formula (`KFilter`), the
/// menu's items (`KItems`) and an item's name formula (`KName`).
const INSTALL_WHEN: u8 = 0x25;
const MENU_ITEMS: u8 = 0x05;
const ITEM_NAME: u8 = 0x10;
/// A field catalog's members `[T, 3, 5]`, and a field's storage path
/// (`KStorageFormula`) and display names (`KFieldDisplayNames`) formulas.
const FIELD_MEMBERS: u8 = 0x05;
const STORAGE_PATH: u8 = 0x27;
const DISPLAY_NAMES: u8 = 0x31;
/// `kRemoteContainer`: the field's container data is stored externally.
const EXTERNAL_STORAGE: u32 = 0x1000;

/// Why an item's formula was not read: its key is not one number.
const NOT_AN_ITEM: &str =
    "the menu item's key is not one number as FileMaker keys items, so its formula was not read";

fn name(member: &OwnedNode) -> Option<String> {
    member.child(&[NAME]).and_then(om_scripts::node_text)
}

/// `node` as a key tree's node, which the value list decoder reads.
fn view(node: &OwnedNode) -> Node<'_> {
    Node {
        segment: KeySegment(&node.segment),
        value: node.value.as_deref(),
        push: node.push,
        children: node.children.iter().map(view).collect(),
    }
}

/// Each value list's calculation, by the list's key: a calculated list's
/// formula, or why it does not read; a list whose definition does not
/// read but that stores a formula, with why it was not read. Other lists
/// are left out.
pub(crate) fn value_lists(members: &BTreeMap<u64, OwnedNode>) -> BTreeMap<u64, Item> {
    let mut out = BTreeMap::new();
    for (&id, member) in members {
        let calculated = ValueList::from_node(&view(member))
            .map(|list| matches!(list.source, ValueSource::Calculation(_)));
        let stored = match (calculated, member.child(&[LIST_CALCULATION])) {
            (Some(true), Some(node)) => formula("calculation", None, node),
            (Some(true), None) => Source {
                part: "calculation",
                index: None,
                stored: Err("the list is calculated but stores no formula"),
            },
            (None, Some(_)) => Source {
                part: "calculation",
                index: None,
                stored: Err("the list's definition does not read, so its calculation was not read"),
            },
            (Some(false), _) | (None, None) => continue,
        };
        let item = Item {
            name: name(member),
            kind: None,
            sources: vec![stored],
        };
        out.insert(id, item);
    }
    out
}

/// Each custom menu's formulas, by the menu's key: its install-when
/// formula, then each item's name and install-when formulas, indexed by
/// the item's key read as a number. An item keyed by anything but that
/// number's shortest form is listed with no index, and not read, so no
/// two items share an index. A menu with none is left out.
pub(crate) fn custom_menus(members: &BTreeMap<u64, OwnedNode>) -> BTreeMap<u64, Item> {
    let mut out = BTreeMap::new();
    for (&id, member) in members {
        let mut sources = Vec::new();
        if let Some(node) = member.child(&[INSTALL_WHEN]) {
            sources.push(formula("install_when", None, node));
        }
        let items = member.child(&[MENU_ITEMS]).into_iter();
        for item in items.flat_map(|items| &items.children) {
            let index = be_uint(&item.segment).filter(|n| uint_segment(*n) == item.segment);
            for (key, part) in [
                (ITEM_NAME, "item_name"),
                (INSTALL_WHEN, "item_install_when"),
            ] {
                let Some(node) = item.child(&[key]) else {
                    continue;
                };
                sources.push(match index {
                    Some(index) => formula(part, Some(index), node),
                    None => Source {
                        part,
                        index: None,
                        stored: Err(NOT_AN_ITEM),
                    },
                });
            }
        }
        if !sources.is_empty() {
            let item = Item {
                name: name(member),
                kind: None,
                sources,
            };
            out.insert(id, item);
        }
    }
    out
}

/// The formulas of `field`'s storage options, from its table's field
/// catalog `[T, 3]`: its external storage path, when its definition
/// stores its container externally (or why not, when it stores none),
/// and its display names calculation.
/// None for a field whose definition does not read, or of a kind
/// OpenMaker does not read, as the design analysis reads none.
pub(crate) fn field_sources(catalog: Option<&OwnedNode>, field: &SchemaField) -> Vec<Source> {
    let definition = field.definition.as_deref().and_then(FieldOptions::decode);
    let member = catalog.and_then(|c| c.at(&[&[FIELD_MEMBERS], &uint_segment(field.id)]));
    let (Some(definition), Some(member)) = (definition, member) else {
        return Vec::new();
    };
    if matches!(field.kind, SchemaFieldKind::Unknown(_)) {
        return Vec::new();
    }
    let external = definition.options & EXTERNAL_STORAGE != 0;
    let mut out = Vec::new();
    match member.child(&[STORAGE_PATH]) {
        Some(node) if external => out.push(formula("storage_path", None, node)),
        None if external => out.push(Source {
            part: "storage_path",
            index: None,
            stored: Err("the field is stored externally but stores no path formula"),
        }),
        _ => {}
    }
    if let Some(node) = member.child(&[DISPLAY_NAMES]) {
        out.push(formula("display_names", None, node));
    }
    out
}
