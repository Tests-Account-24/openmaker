//! Bulk reads of a file's source (docs/authoring.md, "Bulk source"):
//! `get_source` lists, a page at a time, the text of every script (as
//! `get_script` gives it), every field's formulas (as Manage Database
//! shows them), every custom function's body, every layout's, layout
//! object's and table view object's formulas and button actions, and the
//! formulas of value lists and custom menus, and `search_source` finds a
//! plain substring in them. Each call reads the schema, the script
//! catalog, the layout catalog, the value list and custom menu catalogs,
//! the file's names and the custom functions over the service's reading
//! connection (the custom functions with the names, once), and renders
//! with what the single-object commands use: `step_text_fidelity` for a
//! script's steps, indented as `get_script`'s `source`, and for a button's
//! step, as `get_layout`'s action; the schema's formula text
//! (`NativeProvider::database_schema_snapshot`) for the field formulas
//! Manage Database shows; the printer of `om_data::calc_field::formula_text`
//! for custom functions and the other stored formulas
//! ([`crate::layout_sources`], [`crate::catalog_sources`]), and
//! `calculation_text` for one whose formatted stream does not decode.
//!
//! Output and memory are bounded. A response, as compact JSON, takes at
//! most `max_bytes`, and a page ends at `limit` objects or matches. A text
//! is written a piece at a time and kept only while it fits: a script is
//! never rendered whole, nor indented past what is kept. A search looks at
//! one step's or formula's text at a time and folds case a character at a
//! time. A cursor names where a page ended by the object's kind and ids
//! (and a match's part, offset and a digest of its text), so the next page,
//! read after a design change, neither repeats nor skips an object or part
//! that is still there.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::sync::Arc;

use om_data::field_options::{AutoEnterValue, Message, OptionFormula};
use om_data::host::CalcSchema;
use om_data::meta::CustomFunctionEntry;
use om_data::{DataProvider, DatabaseSchema, SchemaField, SchemaFieldKind, ScriptKind};
use om_formula::formatted::Token;
use om_provider::ScriptDefinitions;
use om_scripts::display::{
    calculation_text_into, step_depths, step_text_fidelity, Fidelity, StepNames,
};
use om_scripts::{Calculation, ScriptStep};
use serde_json::{json, Value};

use crate::api::{AuthorError, ErrorKind, SearchSourceParams, SourceKind, SourceParams};
use crate::catalog_sources;
use crate::layout_sources::{self, Holder, Item, Layouts, Source, Stored};
use crate::refs::{self, reference};
use crate::service::{Opened, ReadRetry, Service, SOURCE_FORMAT};

const DEFAULT_LIMIT: usize = 500;
const MAX_LIMIT: usize = 100_000;
const DEFAULT_MAX_BYTES: usize = 100_000;
const MIN_MAX_BYTES: usize = 1_000;
const MAX_MAX_BYTES: usize = 50_000_000;
const MAX_SEARCH_CHARS: usize = 1_000;
/// How much of a long line a match shows: characters before the match,
/// and in all.
const LINE_BEFORE: usize = 100;
const LINE_CHARS: usize = 400;
/// How many texts that are not searched a search lists; all are counted.
const NOT_SEARCHED_LISTED: usize = 20;
/// The most bytes of JSON a custom function's body or a layout formula
/// printed from its formatted stream is searched in as text; a longer one
/// is not searched, and said so.
const MAX_SEARCHED_BYTES: usize = 16 << 20;
/// The most bytes of a stored formula's formatted or Polish stream that
/// are decoded, as a custom function's body is read
/// (`om_data::meta::MAX_FUNCTION_BODY_BYTES`); FileMaker formulas are at
/// most 30,000 characters. Each byte can decode into a token or node many
/// times its size, so formulas are decoded one at a time, only to be
/// checked and printed, and one past this is not read.
const MAX_FORMULA_BYTES: usize = 1 << 20;

/// The parts of an object's texts, in the order they are listed and
/// searched: a script's `source`, a field's formulas (`options` stands for
/// a field whose definition does not read) and a value list's
/// `calculation`, a custom function's `body`, a layout's and its objects'
/// formulas and button `action` (`objects` and `table_view` stand for a
/// layout whose objects, or table view's objects, do not decode), and a
/// custom menu's formulas. A search cursor names a part by its name, so a
/// part added to an object does not move the others.
const PARTS: [&str; 27] = [
    "source",
    "calculation",
    "auto_enter",
    "validation",
    "validation_message",
    "options",
    "storage_path",
    "display_names",
    "body",
    "objects",
    "label",
    "tooltip",
    "button_text",
    "placeholder",
    "item",
    "action",
    "portal_filter",
    "conditional_format",
    "hide_condition",
    "active_segment",
    "calculated_icon",
    "web_address",
    "script_trigger",
    "table_view",
    "install_when",
    "item_name",
    "item_install_when",
];

fn rank(part: &str) -> Option<usize> {
    PARTS.iter().position(|p| *p == part)
}

/// A part of an object: its place in [`PARTS`], and its index when the
/// object has several (a conditional format's, an item's, a trigger's, a
/// menu item's).
type PartId = (usize, Option<u64>);

/// A part as a cursor and an error name it: `conditional_format.2`.
fn part_text((rank, index): PartId) -> String {
    match index {
        Some(index) => format!("{}.{index}", PARTS[rank]),
        None => PARTS[rank].to_owned(),
    }
}

fn parse_part(text: &str) -> Option<PartId> {
    match text.split_once('.') {
        Some((name, index)) => Some((rank(name)?, Some(index.parse().ok()?))),
        None => Some((rank(text)?, None)),
    }
}

/// A part's index in a result: `index`, and a trigger's `event` name.
fn add_index(out: &mut Value, name: &str, index: Option<u64>) {
    let Some(index) = index else { return };
    out["index"] = json!(index);
    if name == "script_trigger" {
        let event = u16::try_from(index).ok();
        out["event"] = json!(event.and_then(om_layout::triggers::event_name));
    }
}

/// An object's place in a listing: scripts, then fields (by table, then
/// field), then custom functions, then layouts, then value lists, then
/// custom menus, each by id; a layout's objects follow it, by key, then
/// its table view's objects, by key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Script(u64),
    Field(u64, u64),
    CustomFunction(u64),
    /// A layout, one of its objects or one of its table view's objects.
    Layout(u64, Holder),
    ValueList(u64),
    CustomMenu(u64),
}

impl Key {
    fn reference(self, file: &str) -> String {
        match self {
            Key::Script(id) => reference("script", id, file),
            Key::Field(table, field) => reference("field", format!("{table}.{field}"), file),
            Key::CustomFunction(id) => reference("custom_function", id, file),
            Key::Layout(id, Holder::Layout) => reference("layout", id, file),
            Key::Layout(id, Holder::Object(object)) => {
                reference("layout_object", format!("{id}.{object}"), file)
            }
            Key::Layout(id, Holder::TableView(object)) => {
                reference("table_view_object", format!("{id}.{object}"), file)
            }
            Key::ValueList(id) => reference("value_list", id, file),
            Key::CustomMenu(id) => reference("custom_menu", id, file),
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Key::Script(_) => "script",
            Key::Field(..) => "field",
            Key::CustomFunction(_) => "custom_function",
            Key::Layout(_, Holder::Layout) => "layout",
            Key::Layout(_, Holder::Object(_)) => "layout_object",
            Key::Layout(_, Holder::TableView(_)) => "table_view_object",
            Key::ValueList(_) => "value_list",
            Key::CustomMenu(_) => "custom_menu",
        }
    }

    /// The object `text`, a reference this module gave, names.
    fn parse(text: &str, file: &str) -> Result<Key, AuthorError> {
        match text.split_once(':').map(|(kind, _)| kind) {
            Some("script") => Ok(Key::Script(refs::script_id(text, file)?)),
            Some("field") => {
                let (table, field) = refs::field_id(text, file)?;
                Ok(Key::Field(table, field))
            }
            Some("custom_function") => {
                Ok(Key::CustomFunction(refs::custom_function_id(text, file)?))
            }
            Some("layout") => Ok(Key::Layout(refs::layout_id(text, file)?, Holder::Layout)),
            Some("layout_object") => {
                let (layout, object) = refs::layout_object_id(text, file)?;
                Ok(Key::Layout(layout, Holder::Object(object)))
            }
            Some("table_view_object") => {
                let (layout, object) = refs::table_view_object_id(text, file)?;
                Ok(Key::Layout(layout, Holder::TableView(object)))
            }
            Some("value_list") => Ok(Key::ValueList(refs::value_list_id(text, file)?)),
            Some("custom_menu") => Ok(Key::CustomMenu(refs::custom_menu_id(text, file)?)),
            _ => Err(bad_cursor(text)),
        }
    }

    /// The longest reference of `keys`, the objects of `file` a page can
    /// end at.
    fn longest_reference(keys: &[Key], file: &str) -> String {
        let references = keys.iter().map(|key| key.reference(file));
        references.max_by_key(String::len).unwrap_or_default()
    }
}

fn bad_cursor(text: &str) -> AuthorError {
    AuthorError::new(
        ErrorKind::InvalidRequest,
        format!("“{text}” is not a cursor; give the `next_cursor` of the page before."),
    )
}

/// `max_bytes` cannot hold even `what`, which takes `needs` bytes.
fn too_small(max_bytes: usize, needs: usize, what: &str) -> AuthorError {
    AuthorError::new(
        ErrorKind::InvalidRequest,
        format!(
            "max_bytes is {max_bytes}, but {what} takes {needs} bytes of JSON; give a \
             max_bytes of at least {needs}."
        ),
    )
    .with_details(json!({"max_bytes": max_bytes, "needs": needs}))
}

/// Where a search page ended: the last match's object, part and byte
/// offset in the part's text, with a digest of that text, which the next
/// page checks before going on from the offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SearchCursor {
    at: (Key, PartId, u64),
    digest: u64,
}

impl SearchCursor {
    fn format(&self, file: &str) -> String {
        let (key, part, offset) = self.at;
        format!(
            "{}|{}|{offset}|{:016x}",
            key.reference(file),
            part_text(part),
            self.digest
        )
    }

    fn parse(text: &str, file: &str) -> Result<Self, AuthorError> {
        let mut fields = text.rsplitn(4, '|');
        let (digest, offset, part, object) =
            (fields.next(), fields.next(), fields.next(), fields.next());
        let digest = digest
            .filter(|d| d.len() == 16)
            .and_then(|d| u64::from_str_radix(d, 16).ok());
        let offset = offset.and_then(|o| o.parse::<u64>().ok());
        match (object, part.and_then(parse_part), offset, digest) {
            (Some(object), Some(part), Some(offset), Some(digest)) => Ok(Self {
                at: (Key::parse(object, file)?, part, offset),
                digest,
            }),
            _ => Err(bad_cursor(text)),
        }
    }

    /// The longest cursor a search of `keys`, objects of `file`, can give:
    /// only a layout's, an object's or a custom menu's part has an index.
    fn longest(keys: &[Key], file: &str) -> String {
        let part = PARTS.iter().map(|p| p.len()).max().unwrap_or_default();
        let indexed = |key: &Key| matches!(key, Key::Layout(..) | Key::CustomMenu(_));
        let index = match keys.iter().any(indexed) {
            true => format!(".{}", u64::MAX),
            false => String::new(),
        };
        format!(
            "{}|{}{index}|{}|{:016x}",
            Key::longest_reference(keys, file),
            "p".repeat(part),
            u64::MAX,
            u64::MAX
        )
    }
}

/// FNV-1a, 64 bits: a digest of a part's text, to tell whether it changed
/// between two pages of a search. Not a check against tampering.
struct Digest(u64);

impl Digest {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// Where a text comes from.
enum Body<'a> {
    /// A script's steps, rendered one at a time.
    Steps(&'a [ScriptStep]),
    /// A text the schema read: a field's formula.
    Text(&'a str),
    /// A custom function's body, a layout formula or another formula a
    /// catalog stores as it is.
    Formula(Formula<'a>),
    /// A button's step, as `get_layout`'s action text.
    Step(&'a ScriptStep),
}

/// A formula printed with the file's names.
enum Formula<'a> {
    /// Its formatted stream, which decodes: decoded again to be printed,
    /// so an object's formulas are never held decoded together.
    Formatted(&'a [u8]),
    /// A stored formula whose formatted stream does not decode, shown from
    /// its Polish stream as `calculation_text` shows it.
    Calc(&'a Calculation),
}

impl Formula<'_> {
    /// The text, written to `out` a piece at a time: an error from `out`
    /// stops the printing, so a text a few stored bytes expand into (a
    /// long name repeated many times) is never built whole.
    fn print(&self, names: &dyn StepNames, out: &mut dyn fmt::Write) -> fmt::Result {
        match self {
            Formula::Formatted(bytes) => match om_formula::formatted::decode(bytes) {
                Ok(tokens) => print_body(&tokens, names, out),
                // It decoded when its part was made.
                Err(_) => Ok(()),
            },
            Formula::Calc(calc) => calculation_text_into(calc, names, out),
        }
    }
}

/// One text of an object.
struct Part<'a> {
    /// One of [`PARTS`].
    name: &'static str,
    /// For a part the object has several of, which.
    index: Option<u64>,
    /// Why it does not read, else where it comes from.
    body: Result<Body<'a>, &'static str>,
    /// A formula's context occurrence.
    context: Option<u64>,
}

impl Part<'_> {
    fn id(&self) -> Option<PartId> {
        Some((rank(self.name)?, self.index))
    }
}

/// An object with its texts.
struct Object<'a> {
    key: Key,
    name: Option<&'a str>,
    /// What holds it, as a match names it: a field's `table`, a layout
    /// object's or table view object's `layout`, with its name.
    holder: Option<(&'static str, &'a str)>,
    parts: Vec<Part<'a>>,
}

/// A field's formulas, in the order Manage Database's tabs show them,
/// then `stored`, those of its storage options as stored.
fn field_parts<'a>(field: &'a SchemaField, stored: &'a [Source]) -> Vec<Part<'a>> {
    let mut out = Vec::new();
    if field.kind == SchemaFieldKind::Calculation {
        out.push(match &field.calculation {
            Some(calculation) => Part {
                name: "calculation",
                index: None,
                body: Ok(Body::Text(&calculation.formula)),
                context: Some(calculation.context),
            },
            None => Part {
                name: "calculation",
                index: None,
                body: Err("the calculation's definition or formula does not read"),
                context: None,
            },
        });
    }
    fn formula<'a>(name: &'static str, formula: &'a OptionFormula) -> Part<'a> {
        Part {
            name,
            index: None,
            body: formula
                .text
                .as_deref()
                .map(Body::Text)
                .ok_or("the formula's text is not stored or does not read"),
            context: Some(formula.context).filter(|c| *c != 0),
        }
    }
    match &field.options {
        Some(options) => {
            if let AutoEnterValue::Calculated(calculation) = &options.auto_enter.value {
                out.push(formula("auto_enter", &calculation.formula));
            }
            if let Some(validation) = &options.validation.calculation {
                out.push(formula("validation", &validation.formula));
            }
            if let Some(Message::Calculation(message)) = &options.validation.message {
                out.push(formula("validation_message", message));
            }
        }
        None if field.kind == SchemaFieldKind::Normal => out.push(Part {
            name: "options",
            index: None,
            body: Err("the field's definition does not read, so its formulas were not read"),
            context: None,
        }),
        None => {}
    }
    out.extend(stored.iter().map(stored_part));
    out
}

/// The bytes `c` takes in a JSON string.
fn escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

fn escaped(text: &str) -> usize {
    text.chars().map(escaped_len).sum()
}

/// The size of `value` as JSON.
fn json_len(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(0, |bytes| bytes.len())
}

/// A text written a piece at a time: kept from its start while its JSON
/// (between the quotes) fits `room` bytes, and measured whole; or, for a
/// search, while the text itself fits.
struct Kept {
    text: String,
    /// The JSON bytes left for more of the text, or a searched text's.
    room: usize,
    /// A character's size in `room`: its JSON's, or its UTF-8 bytes'.
    size: fn(char) -> usize,
    /// The whole text's bytes.
    len: usize,
    /// A piece did not fit, so nothing after it is kept.
    cut: bool,
    /// Stop writing at the first piece that does not fit, when the whole
    /// text's size is not wanted.
    stop: bool,
}

impl Kept {
    fn new(room: usize, stop: bool) -> Self {
        Self {
            text: String::new(),
            room,
            size: escaped_len,
            len: 0,
            cut: false,
            stop,
        }
    }

    /// A text to search, kept while it fits `room` bytes, and no further.
    fn searched(room: usize) -> Self {
        Self {
            size: char::len_utf8,
            ..Self::new(room, true)
        }
    }

    fn going_on(&self) -> fmt::Result {
        match self.cut && self.stop {
            true => Err(fmt::Error),
            false => Ok(()),
        }
    }

    /// `n` tabs, counted without being written once the text is cut.
    fn tabs(&mut self, n: usize) -> fmt::Result {
        self.len = self.len.saturating_add(n);
        if !self.cut {
            // A tab is `\t` in JSON, two bytes; one in a searched text.
            let size = (self.size)('\t');
            let fit = n.min(self.room / size);
            self.text.extend(std::iter::repeat_n('\t', fit));
            self.room -= size * fit;
            self.cut = fit < n;
        }
        self.going_on()
    }
}

impl fmt::Write for Kept {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.len = self.len.saturating_add(s.len());
        if !self.cut {
            let mut end = s.len();
            for (at, c) in s.char_indices() {
                let size = (self.size)(c);
                if size > self.room {
                    end = at;
                    self.cut = true;
                    break;
                }
                self.room -= size;
            }
            self.text.push_str(&s[..end]);
        }
        self.going_on()
    }
}

/// An object's texts as a page lists them.
struct Texts {
    /// By part; `None` for a part that does not read.
    parts: Vec<Option<Kept>>,
    /// A script's steps with stored options and stored whole.
    extras: usize,
    raw: usize,
}

impl Texts {
    fn cut(&self) -> bool {
        self.parts.iter().flatten().any(|kept| kept.cut)
    }
}

/// `object`'s texts written with `names`, kept while their JSON fits
/// `room` bytes in all; when `stop`, writing ends at the first that does
/// not fit.
fn render(object: &Object<'_>, names: &dyn StepNames, room: usize, stop: bool) -> Texts {
    let mut texts = Texts {
        parts: Vec::new(),
        extras: 0,
        raw: 0,
    };
    let mut room = room;
    for part in &object.parts {
        let Ok(body) = &part.body else {
            texts.parts.push(None);
            continue;
        };
        let mut kept = Kept::new(room, stop);
        match body {
            Body::Text(text) => {
                let _ = kept.write_str(text);
            }
            Body::Steps(steps) => {
                for (step, depth) in steps.iter().zip(step_depths(steps)) {
                    let (text, fidelity) = step_text_fidelity(step, names);
                    match fidelity {
                        Fidelity::Display => {}
                        Fidelity::Extras(_) => texts.extras += 1,
                        Fidelity::Raw(_) => texts.raw += 1,
                    }
                    let written = kept
                        .tabs(depth)
                        .and_then(|()| kept.write_str(&text))
                        .and_then(|()| kept.write_char('\n'));
                    if written.is_err() {
                        break;
                    }
                }
            }
            Body::Formula(formula) => {
                let _ = formula.print(names, &mut kept);
            }
            Body::Step(step) => {
                let _ = kept.write_str(&step_text_fidelity(step, names).0);
            }
        }
        room = kept.room;
        let stopped = kept.cut && stop;
        texts.parts.push(Some(kept));
        if stopped {
            break;
        }
    }
    texts
}

/// A custom function's body as `calc_field::formula_text` prints it.
fn print_body(tokens: &[Token], names: &dyn StepNames, out: &mut dyn fmt::Write) -> fmt::Result {
    let ctx = om_formula::Context {
        decimal_comma: names.decimal_comma(),
        ..om_formula::Context::new(names.calc_names())
    };
    om_formula::print_into(tokens, &ctx, out)
}

/// The script folders, each with the folder it is in, and the folder each
/// script is in: a script's path is built only when it is listed, so deep
/// folders cost no copy per script.
#[derive(Default)]
struct Folders {
    /// Each folder's place in the catalog and its parent folder's here.
    folders: Vec<(usize, Option<usize>)>,
    of: BTreeMap<u64, usize>,
}

impl Folders {
    /// As `Service::folders` reads them: a folder's members follow it up
    /// to its end.
    fn new(definitions: &ScriptDefinitions) -> Self {
        let mut out = Self::default();
        let mut open: Vec<usize> = Vec::new();
        for (n, script) in definitions.catalog.scripts.iter().enumerate() {
            match script.kind {
                ScriptKind::FolderEnd => {
                    open.pop();
                }
                kind => {
                    match open.last() {
                        Some(folder) => out.of.insert(script.id, *folder),
                        None => out.of.remove(&script.id),
                    };
                    if kind == ScriptKind::Folder {
                        out.folders.push((n, open.last().copied()));
                        open.push(out.folders.len() - 1);
                    }
                }
            }
        }
        out
    }

    fn path(&self, definitions: &ScriptDefinitions, id: u64) -> Vec<String> {
        let mut path = Vec::new();
        let mut at = self.of.get(&id).copied();
        while let Some(folder) = at {
            let (n, parent) = self.folders[folder];
            path.push(definitions.catalog.scripts[n].name.clone());
            at = parent;
        }
        path.reverse();
        path
    }
}

/// What the commands read of the file.
struct Loaded {
    file: String,
    scripts: Option<ScriptDefinitions>,
    folders: Folders,
    schema: Option<DatabaseSchema>,
    /// Where each script and field is: its place in the catalog, or its
    /// table's and its own in the schema.
    at: BTreeMap<Key, (usize, usize)>,
    /// The formulas of each field's storage options that has any.
    field_sources: BTreeMap<Key, Vec<Source>>,
    /// The occurrences' names, by id, each with its size in a JSON string
    /// (between the quotes), measured once.
    occurrences: BTreeMap<u64, (String, usize)>,
    functions: BTreeMap<u64, CustomFunctionEntry>,
    layouts: Layouts,
    value_lists: BTreeMap<u64, Item>,
    custom_menus: BTreeMap<u64, Item>,
    /// Every object with source, in listing order.
    keys: Vec<Key>,
}

impl Loaded {
    fn object(&self, key: Key) -> Object<'_> {
        match key {
            Key::Script(_) => {
                let definitions = self.scripts.as_ref().expect("scripts were read");
                let script = &definitions.catalog.scripts[self.at[&key].0];
                Object {
                    key,
                    name: Some(&script.name),
                    holder: None,
                    parts: vec![Part {
                        name: "source",
                        index: None,
                        body: Ok(Body::Steps(&script.steps)),
                        context: None,
                    }],
                }
            }
            Key::Field(..) => {
                let schema = self.schema.as_ref().expect("the schema was read");
                let (t, f) = self.at[&key];
                let table = &schema.tables[t];
                let field = &table.fields[f];
                let stored = self.field_sources.get(&key).map_or(&[][..], Vec::as_slice);
                Object {
                    key,
                    name: Some(&field.name),
                    holder: Some(("table", &table.name)),
                    parts: field_parts(field, stored),
                }
            }
            Key::CustomFunction(id) => {
                let function = &self.functions[&id];
                let body = match &function.formatted {
                    Ok(formatted) if om_formula::formatted::decode(formatted).is_ok() => {
                        Ok(Body::Formula(Formula::Formatted(formatted)))
                    }
                    Ok(_) => Err("the body's stored text does not decode"),
                    Err(reason) => Err(*reason),
                };
                Object {
                    key,
                    name: function.name.as_deref(),
                    holder: None,
                    parts: vec![Part {
                        name: "body",
                        index: None,
                        body,
                        context: None,
                    }],
                }
            }
            Key::Layout(layout, holder) => {
                let item = &self.layouts.items[&(layout, holder)];
                let layout = self.layouts.names.get(&layout).map(String::as_str);
                let held = holder != Holder::Layout;
                Object {
                    holder: layout.filter(|_| held).map(|name| ("layout", name)),
                    ..item_object(key, item)
                }
            }
            Key::ValueList(id) => item_object(key, &self.value_lists[&id]),
            Key::CustomMenu(id) => item_object(key, &self.custom_menus[&id]),
        }
    }

    /// `object`'s formulas as `get_source` lists them, their texts empty
    /// and their contexts' names null: [`Self::named_len`] measures them
    /// named, and [`Self::name_contexts`] names them.
    fn formulas(&self, object: &Object<'_>) -> Vec<Value> {
        let formulas = object.parts.iter().map(|part| {
            let mut formula = json!({"part": part.name});
            add_index(&mut formula, part.name, part.index);
            if !matches!(part.body, Ok(Body::Step(_))) {
                formula["context"] = json!(part.context.map(|c| self.occurrence(c)));
            }
            match part.body {
                Ok(_) => formula["text"] = json!(""),
                Err(reason) => {
                    formula["text"] = Value::Null;
                    formula["unreadable"] = json!(reason);
                }
            }
            formula
        });
        formulas.collect()
    }

    /// An occurrence's reference, and its name null.
    fn occurrence(&self, id: u64) -> Value {
        json!({
            "ref": reference("occurrence", id, &self.file),
            "name": null,
        })
    }

    /// The named contexts of `object`'s formulas: each formula's place in
    /// its skeleton's `formulas`, and its occurrence's name and size.
    fn named_contexts<'s>(
        &'s self,
        object: &'s Object<'_>,
    ) -> impl Iterator<Item = (usize, &'s (String, usize))> + 's {
        let has_formulas = !matches!(object.key, Key::Script(_) | Key::CustomFunction(_));
        let parts = object.parts.iter().filter(move |_| has_formulas);
        parts.enumerate().filter_map(|(n, part)| {
            if matches!(part.body, Ok(Body::Step(_))) {
                return None;
            }
            Some((n, self.occurrences.get(&part.context?)?))
        })
    }

    /// The size of `object`'s skeleton, `unnamed` bytes with its contexts'
    /// names null, once they are named: each name's size measured once,
    /// so a page does not copy a name repeated by many formulas before
    /// it knows the object fits.
    fn named_len(&self, object: &Object<'_>, unnamed: usize) -> usize {
        let null = "null".len();
        self.named_contexts(object)
            .fold(unnamed, |len, (_, (_, size))| len - null + size + 2)
    }

    /// Name the contexts in `item`, `object`'s skeleton.
    fn name_contexts(&self, object: &Object<'_>, item: &mut Value) {
        for (n, (name, _)) in self.named_contexts(object) {
            item["formulas"][n]["context"]["name"] = json!(name);
        }
    }

    /// `object` as `get_source` lists it with its texts empty: a script's
    /// counts of steps at their largest, as they take no more room filled.
    fn skeleton(&self, svc: &Service, object: &Object<'_>) -> Value {
        let file = &self.file;
        let text = |part: &Part<'_>| match part.body {
            Ok(_) => json!(""),
            Err(_) => Value::Null,
        };
        match object.key {
            Key::Script(id) => {
                let definitions = self.scripts.as_ref().expect("scripts were read");
                let script = &definitions.catalog.scripts[self.at[&object.key].0];
                let folder = self.folders.path(definitions, id);
                let mut out =
                    svc.script_json_entry(script, &folder, definitions.definitions.get(&id));
                out["steps_with_stored_options"] = json!(script.steps.len());
                out["steps_stored_whole"] = json!(script.steps.len());
                out["source"] = json!("");
                out
            }
            Key::Field(..) => {
                let schema = self.schema.as_ref().expect("the schema was read");
                let (t, f) = self.at[&object.key];
                let table = &schema.tables[t];
                let field = &table.fields[f];
                let formulas = self.formulas(object);
                json!({
                    "kind": "field",
                    "ref": object.key.reference(file),
                    "id": field.id,
                    "name": field.name,
                    "table": {"ref": reference("table", table.id, file), "name": table.name},
                    "field_kind": match field.kind {
                        SchemaFieldKind::Calculation => "calculation",
                        _ => "normal",
                    },
                    "formulas": formulas,
                })
            }
            Key::CustomFunction(id) => {
                let function = &self.functions[&id];
                let body = &object.parts[0];
                let mut out = json!({
                    "kind": "custom_function",
                    "ref": object.key.reference(file),
                    "id": id,
                    "name": function.name,
                    "parameters": function.parameters.as_ref().ok(),
                    "body": text(body),
                });
                if let Err(reason) = function.parameters {
                    out["parameters_unreadable"] = json!(reason);
                }
                if let Err(reason) = body.body {
                    out["unreadable"] = json!(reason);
                }
                out
            }
            Key::Layout(id, Holder::Layout) | Key::ValueList(id) | Key::CustomMenu(id) => json!({
                "kind": object.key.kind(),
                "ref": object.key.reference(file),
                "id": id,
                "name": object.name,
                "formulas": self.formulas(object),
            }),
            Key::Layout(layout, holder @ (Holder::Object(key) | Holder::TableView(key))) => {
                let item = &self.layouts.items[&(layout, holder)];
                json!({
                    "kind": object.key.kind(),
                    "ref": object.key.reference(file),
                    "key": key,
                    "name": object.name,
                    "object_kind": item.kind,
                    "layout": {
                        "ref": reference("layout", layout, file),
                        "name": self.layouts.names.get(&layout),
                    },
                    "formulas": self.formulas(object),
                })
            }
        }
    }
}

/// An object whose texts are `item`'s sources, in part order; held by
/// nothing.
fn item_object(key: Key, item: &Item) -> Object<'_> {
    let mut parts: Vec<Part<'_>> = item.sources.iter().map(stored_part).collect();
    parts.sort_by_key(Part::id);
    Object {
        key,
        name: item.name.as_deref(),
        holder: None,
        parts,
    }
}

/// A stored formula's context occurrence.
fn context(calc: &Calculation) -> Option<u64> {
    let key = om_formula::Key(calc.context.clone()?);
    key.id().filter(|id| *id != 0)
}

/// A stored `source` as a part: a formula from its formatted stream, else
/// its Polish stream; a button's step.
fn stored_part(source: &Source) -> Part<'_> {
    let (body, context) = match &source.stored {
        Err(reason) => (Err(*reason), None),
        Ok(Stored::Step(step)) => (Ok(Body::Step(step)), None),
        Ok(Stored::Formula(calc)) => (formula_body(calc), context(calc)),
    };
    Part {
        name: source.part,
        index: source.index,
        body,
        context,
    }
}

/// A stored formula as a part's body: from its formatted stream when that
/// decodes, else from its Polish stream when that does. Each is decoded
/// here only to be checked, and a formula with a stream past
/// [`MAX_FORMULA_BYTES`] is not read.
fn formula_body(calc: &Calculation) -> Result<Body<'_>, &'static str> {
    let streams = [calc.formatted.as_deref(), calc.polish.as_deref()];
    if streams
        .iter()
        .flatten()
        .any(|s| s.len() > MAX_FORMULA_BYTES)
    {
        return Err("the formula's stored text passes 1 MiB, so it was not read");
    }
    let decodes = |bytes: &&[u8]| om_formula::formatted::decode(bytes).is_ok();
    if let Some(formatted) = calc.formatted.as_deref().filter(decodes) {
        return Ok(Body::Formula(Formula::Formatted(formatted)));
    }
    match calc.polish.as_deref().map(om_formula::polish::decode) {
        Some(Ok(_)) => Ok(Body::Formula(Formula::Calc(calc))),
        _ => Err("the formula's text is not stored or does not decode"),
    }
}

/// Put `texts` into `item`, `object`'s skeleton.
fn fill(item: &mut Value, object: &Object<'_>, texts: Texts) {
    if let Key::Script(_) = object.key {
        item["steps_with_stored_options"] = json!(texts.extras);
        item["steps_stored_whole"] = json!(texts.raw);
    }
    for (n, kept) in texts.parts.into_iter().enumerate() {
        let Some(kept) = kept else { continue };
        match object.key {
            Key::Script(_) => item["source"] = json!(kept.text),
            Key::CustomFunction(_) => item["body"] = json!(kept.text),
            _ => item["formulas"][n]["text"] = json!(kept.text),
        }
    }
}

/// `out` with as many of `warnings` as fit `max_bytes`, the rest counted,
/// and `bytes`, its own size as compact JSON. `out` holds every other field
/// already, and room for these was kept.
fn finish(mut out: Value, warnings: &[String], max_bytes: usize) -> Value {
    out["related_file_warnings"] = json!([]);
    out["related_file_warnings_omitted"] = json!(u64::MAX);
    out["bytes"] = json!(u64::MAX);
    let mut size = json_len(&out);
    let mut listed = Vec::new();
    for warning in warnings {
        let needs = json_len(&json!(warning)) + usize::from(!listed.is_empty());
        if size + needs <= max_bytes {
            size += needs;
            listed.push(warning);
        }
    }
    let omitted = warnings.len() - listed.len();
    let fields = out.as_object_mut().expect("a response is an object");
    if listed.is_empty() {
        fields.remove("related_file_warnings");
    } else {
        fields.insert("related_file_warnings".into(), json!(listed));
    }
    if omitted == 0 {
        fields.remove("related_file_warnings_omitted");
    } else {
        fields.insert("related_file_warnings_omitted".into(), json!(omitted));
    }
    // The size counts its own digits.
    out["bytes"] = json!(0);
    let base = json_len(&out) - 1;
    let bytes = (1..=20)
        .map(|digits| base + digits)
        .find(|total| total.to_string().len() + base == *total)
        .unwrap_or(base);
    out["bytes"] = json!(bytes);
    out
}

/// A match of a search in one text.
#[derive(Clone, Copy, Debug)]
struct Found {
    /// Its byte range in the text.
    offset: usize,
    end: usize,
    /// Its line and column (characters), each from 1.
    line: usize,
    column: usize,
    /// The byte range of its line.
    line_start: usize,
    line_end: usize,
}

/// A search's text, and how it is matched.
struct Needle {
    text: String,
    fold: bool,
    /// When `fold`: each character lowercased by itself, as the text looked
    /// in is folded (no final-sigma rule), and its Knuth-Morris-Pratt
    /// failure table.
    folded: Vec<char>,
    fail: Vec<usize>,
}

impl Needle {
    fn new(text: &str, fold: bool) -> Self {
        let folded: Vec<char> = if fold {
            text.chars().flat_map(char::to_lowercase).collect()
        } else {
            Vec::new()
        };
        let mut fail = vec![0; folded.len()];
        let mut k = 0;
        for i in 1..folded.len() {
            while k > 0 && folded[i] != folded[k] {
                k = fail[k - 1];
            }
            if folded[i] == folded[k] {
                k += 1;
            }
            fail[i] = k;
        }
        Self {
            text: text.to_owned(),
            fold,
            folded,
            fail,
        }
    }
}

/// Each match of `needle` in `text`, in order, line by line (lines end at
/// CR, LF or CRLF), handed to `each` as it is found. Nothing the size of a
/// line is allocated: a folded search folds a character at a time, keeping
/// where the last characters came from in `ring`.
fn find(text: &str, needle: &Needle, ring: &mut Vec<(usize, usize)>, mut each: impl FnMut(Found)) {
    let mut start = 0;
    let mut line = 1;
    loop {
        let end = text[start..]
            .find(['\r', '\n'])
            .map_or(text.len(), |i| start + i);
        let slice = &text[start..end];
        let mut emit = |offset: usize, column: usize, to: usize| {
            each(Found {
                offset: start + offset,
                end: start + to,
                line,
                column,
                line_start: start,
                line_end: end,
            })
        };
        if needle.fold {
            folded_matches(slice, needle, ring, &mut emit);
        } else {
            // Columns are counted onward from the match before.
            let (mut counted, mut column) = (0, 1);
            for (i, found) in slice.match_indices(needle.text.as_str()) {
                column += slice[counted..i].chars().count();
                counted = i;
                emit(i, column, i + found.len());
            }
        }
        if end == text.len() {
            return;
        }
        start = if text[end..].starts_with("\r\n") {
            end + 2
        } else {
            end + 1
        };
        line += 1;
    }
}

/// The matches of the folded `needle` in `line`, each character of which is
/// lowercased by itself, leftmost first and not overlapping: each as its
/// byte offset, column (from 1) and end. A match starts in the character
/// whose lowercase holds its first character; two matches starting in one
/// character are one.
fn folded_matches(
    line: &str,
    needle: &Needle,
    ring: &mut Vec<(usize, usize)>,
    each: &mut impl FnMut(usize, usize, usize),
) {
    let m = needle.folded.len();
    if m == 0 {
        return;
    }
    ring.clear();
    ring.resize(m, (0, 0));
    // The needle's characters matched so far, and folded characters seen.
    let (mut q, mut seen) = (0usize, 0usize);
    let mut last = None;
    for (column, (at, c)) in line.char_indices().enumerate() {
        for lower in c.to_lowercase() {
            ring[seen % m] = (at, column);
            seen += 1;
            while q > 0 && needle.folded[q] != lower {
                q = needle.fail[q - 1];
            }
            if needle.folded[q] == lower {
                q += 1;
            }
            if q == m {
                q = 0;
                // The match's first folded character is `m` back.
                let (from, from_column) = ring[seen % m];
                if last != Some(from) {
                    last = Some(from);
                    each(from, from_column + 1, at + c.len_utf8());
                }
            }
        }
    }
}

/// The line ends in `text`: CR, LF and CRLF, each one.
fn line_ends(text: &str) -> usize {
    let bytes = text.as_bytes();
    (0..bytes.len())
        .filter(|&i| bytes[i] == b'\n' || (bytes[i] == b'\r' && bytes.get(i + 1) != Some(&b'\n')))
        .count()
}

/// A line as a match shows it: `indent` tabs (a script step's first line
/// is indented), then `text`.
#[derive(Clone, Copy)]
struct Line<'a> {
    indent: usize,
    text: &'a str,
}

/// The line of a match at byte `start` of `line.text`, at `column` (from 1,
/// counting the indent): the whole line when it has at most
/// [`LINE_CHARS`] characters, else the [`LINE_CHARS`] from up to
/// [`LINE_BEFORE`] before the match, with the column they start at.
fn shown(line: Line<'_>, start: usize, column: usize) -> (String, Option<usize>) {
    let rest = LINE_CHARS.saturating_sub(line.indent);
    if line.indent <= LINE_CHARS && line.text.chars().nth(rest).is_none() {
        let mut whole = "\t".repeat(line.indent);
        whole.push_str(line.text);
        return (whole, None);
    }
    let back = (column - 1).min(LINE_BEFORE);
    let (in_text, bytes) = line.text[..start]
        .chars()
        .rev()
        .take(back)
        .fold((0, 0), |(n, bytes), c| (n + 1, bytes + c.len_utf8()));
    let tabs = (back - in_text).min(line.indent);
    let mut out = "\t".repeat(tabs);
    out.extend(line.text[start - bytes..].chars().take(LINE_CHARS - tabs));
    (out, Some(column - back))
}

/// The line of a match at bytes `start..end` of `line.text`, at `column`,
/// cut so its JSON takes at most `room` bytes: the match first, then up to
/// [`LINE_BEFORE`] characters before it, then what follows, at most
/// [`LINE_CHARS`] in all; with the column it starts at.
fn shrunk(line: Line<'_>, start: usize, end: usize, column: usize, room: usize) -> (String, usize) {
    let mut room = room;
    let mut count = 0;
    let mut take = |c: char, room: &mut usize| {
        let size = escaped_len(c);
        let fits = count < LINE_CHARS && size <= *room;
        if fits {
            *room -= size;
            count += 1;
        }
        fits
    };
    let mut after = String::new();
    let mut whole_match = true;
    for c in line.text[start..end].chars() {
        if !take(c, &mut room) {
            whole_match = false;
            break;
        }
        after.push(c);
    }
    let mut before = Vec::new();
    let tabs = std::iter::repeat_n('\t', line.indent);
    for c in line.text[..start].chars().rev().chain(tabs) {
        if before.len() == LINE_BEFORE || !take(c, &mut room) {
            break;
        }
        before.push(c);
    }
    if whole_match {
        for c in line.text[end..].chars() {
            if !take(c, &mut room) {
                break;
            }
            after.push(c);
        }
    }
    let from = column - before.len();
    before.reverse();
    let mut out: String = before.into_iter().collect();
    out.push_str(&after);
    (out, from)
}

/// A search's page so far.
#[derive(Clone, Copy)]
struct Room {
    max_bytes: usize,
    limit: usize,
    /// The response's bytes so far, with room kept for its own fields.
    used: usize,
    listed: usize,
    stopped_by: Option<&'static str>,
    /// Whether `used` keeps room for the page's own fields at their
    /// largest, so a first match that does not fit whole beside them
    /// waits to be sized once they are known; else it is cut or refused.
    largest: bool,
    /// A first match waits, so the page lists it alone.
    waiting: bool,
}

/// One object's matches, found against a copy of the page so far.
struct Hits<'a> {
    key: Key,
    reference: String,
    name: Option<&'a str>,
    holder: Option<(&'static str, &'a str)>,
    after: Option<SearchCursor>,
    room: Room,
    total: usize,
    items: Vec<Value>,
    /// The last match listed, and once its part is searched, its digest.
    last: Option<((Key, PartId, u64), Option<u64>)>,
    /// Texts not searched: their part, its index and why.
    not_searched: Vec<(&'static str, Option<u64>, &'static str)>,
    error: Option<AuthorError>,
}

impl Hits<'_> {
    /// A match at `at` in part `part`, at `line` and `column` of the text,
    /// on `view` (its bytes `start..end`).
    #[allow(clippy::too_many_arguments)]
    fn hit(
        &mut self,
        part: PartId,
        at: u64,
        line: usize,
        column: usize,
        view: Line<'_>,
        (start, end): (usize, usize),
        step: Option<usize>,
    ) {
        self.total += 1;
        let place = (self.key, part, at);
        if self.room.stopped_by.is_some()
            || self.error.is_some()
            || self.after.is_some_and(|after| place <= after.at)
        {
            return;
        }
        if self.room.listed == self.room.limit {
            self.room.stopped_by = Some("limit");
            return;
        }
        if self.room.waiting {
            let limit = self.room.limit == 1;
            self.room.stopped_by = Some(if limit { "limit" } else { "max_bytes" });
            return;
        }
        let mut item = json!({
            "ref": self.reference,
            "kind": self.key.kind(),
            "name": self.name,
            "part": PARTS[part.0],
            "line": line,
            "column": column,
            "line_text": "",
        });
        add_index(&mut item, PARTS[part.0], part.1);
        if let Some(step) = step {
            item["step"] = json!(step);
        }
        if let Some((holder, name)) = self.holder {
            item[holder] = json!(name);
        }
        let first = self.room.listed == 0;
        let comma = usize::from(!first);
        let skeleton = json_len(&item);
        let Some(room) = self
            .room
            .max_bytes
            .checked_sub(self.room.used + comma + skeleton)
        else {
            match first {
                true if self.room.largest => self.wait(place),
                true => {
                    self.error = Some(too_small(
                        self.room.max_bytes,
                        self.room.used + skeleton,
                        &format!("the place of a match in {}", self.reference),
                    ))
                }
                false => self.room.stopped_by = Some("max_bytes"),
            }
            return;
        };
        let column_cost = r#","line_text_column":"#.len() + column.to_string().len();
        let (text, from) = shown(view, start, column);
        let cost = escaped(&text) + from.map_or(0, |_| column_cost);
        let (text, from) = if cost <= room {
            (text, from)
        } else if !first {
            // The next page lists it whole.
            self.room.stopped_by = Some("max_bytes");
            return;
        } else if self.room.largest {
            self.wait(place);
            return;
        } else if let Some(room) = room.checked_sub(column_cost) {
            let (text, from) = shrunk(view, start, end, column, room);
            (text, Some(from))
        } else {
            self.error = Some(too_small(
                self.room.max_bytes,
                self.room.used + skeleton + column_cost,
                &format!("the place of a match in {}", self.reference),
            ));
            return;
        };
        item["line_text"] = json!(text);
        if let Some(from) = from {
            item["line_text_column"] = json!(from);
        }
        self.room.used += comma + json_len(&item);
        self.room.listed += 1;
        self.items.push(item);
        self.last = Some((place, None));
    }

    /// The page's first match, at `place`, waits to be listed alone.
    fn wait(&mut self, place: (Key, PartId, u64)) {
        self.room.waiting = true;
        self.last = Some((place, None));
    }

    /// Part `part` was searched whole, its text digested as `digest`.
    fn searched(&mut self, part: PartId, digest: u64) {
        if let Some((at, kept @ None)) = &mut self.last {
            if (at.0, at.1) == (self.key, part) {
                *kept = Some(digest);
            }
        }
        if let Some(after) = self.after {
            let (key, at, _) = after.at;
            if (key, at) == (self.key, part) && after.digest != digest && self.error.is_none() {
                self.error = Some(AuthorError::new(
                    ErrorKind::Conflict,
                    format!(
                        "The {} of {} changed since the page before, so the cursor's place \
                         in it is lost; search again without a cursor.",
                        part_text(part),
                        self.reference
                    ),
                ));
            }
        }
    }
}

/// Search `object`'s texts for `needle` with `names`, against `room`, a
/// copy of the page so far.
fn search_object<'a>(
    object: &'a Object<'_>,
    names: &dyn StepNames,
    needle: &Needle,
    after: Option<SearchCursor>,
    room: Room,
    file: &str,
) -> Hits<'a> {
    let mut hits = Hits {
        key: object.key,
        reference: object.key.reference(file),
        name: object.name,
        holder: object.holder,
        after,
        room,
        total: 0,
        items: Vec::new(),
        last: None,
        not_searched: Vec::new(),
        error: None,
    };
    let mut ring = Vec::new();
    for part in &object.parts {
        let Some(rank) = part.id() else {
            continue;
        };
        let body = match &part.body {
            Ok(body) => body,
            Err(reason) => {
                hits.not_searched.push((part.name, part.index, reason));
                continue;
            }
        };
        let mut digest = Digest::new();
        match body {
            Body::Steps(steps) => {
                // Where the step starts in the source: its byte and line.
                let (mut offset, mut line) = (0u64, 1usize);
                for (index, (step, depth)) in steps.iter().zip(step_depths(steps)).enumerate() {
                    let (text, _) = step_text_fidelity(step, names);
                    digest.write(&(depth as u64).to_le_bytes());
                    digest.write(text.as_bytes());
                    digest.write(b"\n");
                    // The tabs that indent a step are not searched.
                    find(&text, needle, &mut ring, |found| {
                        let indent = if found.line == 1 { depth } else { 0 };
                        hits.hit(
                            rank,
                            offset + (depth + found.offset) as u64,
                            line + found.line - 1,
                            indent + found.column,
                            Line {
                                indent,
                                text: &text[found.line_start..found.line_end],
                            },
                            (
                                found.offset - found.line_start,
                                found.end - found.line_start,
                            ),
                            Some(index + 1),
                        );
                    });
                    offset += (depth + text.len() + 1) as u64;
                    line += line_ends(&text) + usize::from(!text.ends_with('\r'));
                }
            }
            Body::Text(text) => {
                digest.write(text.as_bytes());
                search_text(&mut hits, rank, text, needle, &mut ring);
            }
            Body::Formula(formula) => {
                let mut kept = Kept::searched(MAX_SEARCHED_BYTES);
                if formula.print(names, &mut kept).is_err() || kept.cut {
                    let reason = "the text is too long to search (16 MiB)";
                    hits.not_searched.push((part.name, part.index, reason));
                    continue;
                }
                digest.write(kept.text.as_bytes());
                search_text(&mut hits, rank, &kept.text, needle, &mut ring);
            }
            Body::Step(step) => {
                let text = step_text_fidelity(step, names).0;
                digest.write(text.as_bytes());
                search_text(&mut hits, rank, &text, needle, &mut ring);
            }
        }
        hits.searched(rank, digest.0);
    }
    hits
}

fn search_text(
    hits: &mut Hits<'_>,
    part: PartId,
    text: &str,
    needle: &Needle,
    ring: &mut Vec<(usize, usize)>,
) {
    find(text, needle, ring, |found| {
        hits.hit(
            part,
            found.offset as u64,
            found.line,
            found.column,
            Line {
                indent: 0,
                text: &text[found.line_start..found.line_end],
            },
            (
                found.offset - found.line_start,
                found.end - found.line_start,
            ),
            None,
        );
    });
}

fn bounded(
    name: &str,
    value: Option<usize>,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, AuthorError> {
    match value {
        None => Ok(default),
        Some(n) if (min..=max).contains(&n) => Ok(n),
        Some(n) => Err(AuthorError::new(
            ErrorKind::InvalidRequest,
            format!("{name} is {n}; give {min} to {max}."),
        )),
    }
}

fn kinds(include: &Option<Vec<SourceKind>>) -> Result<Vec<SourceKind>, AuthorError> {
    match include {
        None => Ok(vec![
            SourceKind::Scripts,
            SourceKind::FieldFormulas,
            SourceKind::CustomFunctions,
            SourceKind::Layouts,
            SourceKind::ValueLists,
            SourceKind::CustomMenus,
        ]),
        Some(kinds) if kinds.is_empty() => Err(AuthorError::new(
            ErrorKind::InvalidRequest,
            "include is empty; leave it out for every kind.",
        )),
        Some(kinds) => {
            let mut kinds = kinds.clone();
            kinds.sort();
            kinds.dedup();
            Ok(kinds)
        }
    }
}

impl Service {
    /// [`Self::read_sources`], with the value list catalog bounded on
    /// every path that downloads it: the file's names read it too.
    fn load_sources(
        &self,
        opened: &mut Opened,
        reused: bool,
        include: &[SourceKind],
    ) -> Result<(Loaded, Arc<CalcSchema>), ReadRetry> {
        opened.bound_value_list_catalog(true);
        let loaded = self.read_sources(opened, reused, include);
        opened.bound_value_list_catalog(false);
        loaded
    }

    fn read_sources(
        &self,
        opened: &mut Opened,
        reused: bool,
        include: &[SourceKind],
    ) -> Result<(Loaded, Arc<CalcSchema>), ReadRetry> {
        let wants = |kind| include.contains(&kind);
        // The schema first: reading it drops the names scripts and custom
        // functions are shown with. Its field catalogs hold the formulas
        // of the fields' storage options.
        let (schema, field_catalogs) = if wants(SourceKind::FieldFormulas) {
            let snapshot = opened
                .database_schema_snapshot()
                .map_err(Self::read_error)?;
            (Some(snapshot.schema), snapshot.field_catalogs)
        } else {
            (None, BTreeMap::new())
        };
        let scripts = if wants(SourceKind::Scripts) {
            Some(opened.script_definitions().map_err(Self::read_error)?)
        } else {
            None
        };
        // Each layout read, then the catalog dropped: what is kept is its
        // formulas and button steps.
        let layouts = if wants(SourceKind::Layouts) {
            let snapshot = opened.layout_catalog_snapshot().map_err(Self::read_error)?;
            Some(layout_sources::read(&snapshot))
        } else {
            None
        };
        // Likewise the value lists' and custom menus' formulas.
        let value_lists = if wants(SourceKind::ValueLists) {
            let members = opened.value_list_members().map_err(Self::read_error)?;
            Some(catalog_sources::value_lists(&members))
        } else {
            None
        };
        let custom_menus = if wants(SourceKind::CustomMenus) {
            let members = opened.custom_menu_members().map_err(Self::read_error)?;
            Some(catalog_sources::custom_menus(&members))
        } else {
            None
        };
        // The names and custom functions may come from what this
        // connection read before: with no read above, ask the host, so its
        // changes arrive and a lost connection is found, before trusting
        // them.
        let read_none = schema.is_none()
            && scripts.is_none()
            && layouts.is_none()
            && value_lists.is_none()
            && custom_menus.is_none();
        if reused && read_none {
            opened.probe_host().map_err(Self::read_error)?;
            if opened.take_host_changes() {
                return Err(ReadRetry::Stale);
            }
        }
        let names = opened
            .calc_schema()
            .map_err(Self::read_error)?
            .ok_or_else(|| {
                AuthorError::new(
                    ErrorKind::Unsupported,
                    "The file's names are not available.",
                )
            })?;
        // After the names, whose read keeps the catalog it read them from.
        let functions = if wants(SourceKind::CustomFunctions) {
            opened
                .custom_function_definitions()
                .map_err(Self::read_error)?
        } else {
            Vec::new()
        };
        if reused && opened.take_host_changes() {
            return Err(ReadRetry::Stale);
        }
        // The first of a repeated id is listed.
        let mut at = BTreeMap::new();
        let mut folders = Folders::default();
        if let Some(definitions) = &scripts {
            folders = Folders::new(definitions);
            for (n, script) in definitions.catalog.scripts.iter().enumerate() {
                if script.kind == ScriptKind::Script {
                    at.entry(Key::Script(script.id)).or_insert((n, 0));
                }
            }
        }
        let mut occurrences = BTreeMap::new();
        let mut field_sources = BTreeMap::new();
        if let Some(schema) = &schema {
            for (t, table) in schema.tables.iter().enumerate() {
                let catalog = field_catalogs.get(&table.id);
                for (f, field) in table.fields.iter().enumerate() {
                    let key = Key::Field(table.id, field.id);
                    if at.contains_key(&key) {
                        continue;
                    }
                    let stored = catalog_sources::field_sources(catalog, field);
                    if !field_parts(field, &stored).is_empty() {
                        at.insert(key, (t, f));
                    }
                    if !stored.is_empty() {
                        field_sources.insert(key, stored);
                    }
                }
            }
            for occurrence in &schema.occurrences {
                occurrences
                    .entry(occurrence.id)
                    .or_insert_with(|| (occurrence.name.clone(), escaped(&occurrence.name)));
            }
        }
        let mut by_id = BTreeMap::new();
        for function in functions {
            by_id.entry(function.id).or_insert(function);
        }
        drop(field_catalogs);
        let layouts = layouts.unwrap_or_default();
        let value_lists = value_lists.unwrap_or_default();
        let custom_menus = custom_menus.unwrap_or_default();
        // Stored formulas' contexts, named without the schema.
        let items = layouts.items.values();
        let items = items
            .chain(value_lists.values())
            .chain(custom_menus.values());
        let formulas = items
            .flat_map(|item| &item.sources)
            .chain(field_sources.values().flatten());
        for source in formulas {
            if let Ok(Stored::Formula(calc)) = &source.stored {
                if let Some(id) = context(calc).filter(|id| !occurrences.contains_key(id)) {
                    if let Some(name) = om_formula::Names::occurrence_name(names.names(), id) {
                        occurrences.insert(id, (name.to_owned(), escaped(name)));
                    }
                }
            }
        }
        let mut keys: Vec<Key> = at.keys().copied().collect();
        keys.extend(by_id.keys().map(|id| Key::CustomFunction(*id)));
        keys.extend(layouts.items.keys().map(|(l, o)| Key::Layout(*l, *o)));
        keys.extend(value_lists.keys().map(|id| Key::ValueList(*id)));
        keys.extend(custom_menus.keys().map(|id| Key::CustomMenu(*id)));
        keys.sort();
        let loaded = Loaded {
            file: self.file(),
            scripts,
            folders,
            schema,
            at,
            field_sources,
            occurrences,
            functions: by_id,
            layouts,
            value_lists,
            custom_menus,
            keys,
        };
        Ok((loaded, names))
    }

    pub(crate) fn get_source(&mut self, params: &SourceParams) -> Result<Value, AuthorError> {
        let limit = bounded("limit", params.limit, DEFAULT_LIMIT, 1, MAX_LIMIT)?;
        let max_bytes = bounded(
            "max_bytes",
            params.max_bytes,
            DEFAULT_MAX_BYTES,
            MIN_MAX_BYTES,
            MAX_MAX_BYTES,
        )?;
        let include = kinds(&params.include)?;
        let file = self.file();
        let after = params
            .cursor
            .as_deref()
            .map(|cursor| Key::parse(cursor, &file))
            .transpose()?;
        self.with_reader(|svc, opened, reused| {
            let (loaded, mut names) = svc.load_sources(opened, reused, &include)?;
            let keys = &loaded.keys;
            let count = |kind: &str| keys.iter().filter(|k| k.kind() == kind).count();
            let totals = json!({
                "scripts": count("script"),
                "fields": count("field"),
                "custom_functions": count("custom_function"),
                "layouts": count("layout"),
                "layout_objects": count("layout_object"),
                "table_view_objects": count("table_view_object"),
                "value_lists": count("value_list"),
                "custom_menus": count("custom_menu"),
            });
            let envelope = |listed: usize,
                            truncated: bool,
                            stopped_by: Option<&str>,
                            next_cursor: Option<String>| {
                json!({
                    "file": loaded.file,
                    "source_format": SOURCE_FORMAT,
                    "include": include,
                    "items": [],
                    "listed": listed,
                    "total": keys.len(),
                    "totals": totals,
                    "truncated": truncated,
                    "stopped_by": stopped_by,
                    "next_cursor": next_cursor,
                    "max_bytes": max_bytes,
                    "cut": [],
                })
            };
            // Room for the page's own fields at their largest.
            let reserve = json_len(&finish_room(envelope(
                usize::MAX,
                false,
                Some("max_bytes"),
                Some(Key::longest_reference(keys, &loaded.file)),
            )));
            if reserve > max_bytes {
                return Err(too_small(max_bytes, reserve, "the page's own fields").into());
            }
            // The page's own fields when it lists only `key`'s object, with
            // `warnings` related-file warnings, none of which fit.
            let alone = |key: &Key, warnings: usize| {
                let more = keys.last() != Some(key);
                let next = more.then(|| key.reference(&loaded.file));
                let mut out = envelope(1, more, more.then_some("max_bytes"), next);
                if warnings > 0 {
                    out["related_file_warnings_omitted"] = json!(warnings);
                }
                out["bytes"] = json!(max_bytes);
                json_len(&out)
            };
            let start = after.map_or(0, |after| keys.partition_point(|k| *k <= after));
            let mut used = reserve;
            let mut items = Vec::new();
            let mut cut = Vec::new();
            let mut stopped_by = None;
            let mut last = None;
            let mut listed_alone = false;
            for key in &keys[start..] {
                if items.len() == limit {
                    stopped_by = Some("limit");
                    break;
                }
                if listed_alone {
                    stopped_by = Some("max_bytes");
                    break;
                }
                let object = loaded.object(*key);
                let mut item = loaded.skeleton(svc, &object);
                let first = items.is_empty();
                let comma = usize::from(!first);
                let skeleton = loaded.named_len(&object, json_len(&item));
                let what = || format!("the summary of {}", key.reference(&loaded.file));
                // The room beside the page's own fields at their largest;
                // none for a first object that does not fit there, whose
                // texts are measured, then listed alone below.
                let room = max_bytes.checked_sub(used + comma + skeleton);
                if room.is_none() && !first {
                    stopped_by = Some("max_bytes");
                    break;
                }
                // A first object that cannot fit even listed alone is
                // refused before its texts are rendered.
                if room.is_none() {
                    let needs = alone(key, opened.related_file_warnings().len()) + skeleton;
                    if needs > max_bytes {
                        return Err(too_small(max_bytes, needs, &what()).into());
                    }
                }
                let texts = Service::render_with_names(opened, &mut names, |recording| {
                    render(&object, recording, room.unwrap_or(0), !first)
                })?;
                let room = match room {
                    Some(room) if !texts.cut() => room,
                    _ if !first => {
                        stopped_by = Some("max_bytes");
                        break;
                    }
                    // Listed alone, beside the page's own fields at their
                    // size for it: rendering opened the files its texts
                    // name, so the warnings are all known.
                    _ => {
                        used = alone(key, opened.related_file_warnings().len());
                        listed_alone = true;
                        let needs = used + skeleton;
                        max_bytes
                            .checked_sub(needs)
                            .ok_or_else(|| too_small(max_bytes, needs, &what()))?
                    }
                };
                // Named once its summary fits, so a page does not copy
                // names it cannot list.
                loaded.name_contexts(&object, &mut item);
                // Listed alone, its texts may fit whole in the room left;
                // else they are cut, sized by the measured render.
                let texts = if listed_alone && texts.cut() {
                    let whole = Service::render_with_names(opened, &mut names, |recording| {
                        render(&object, recording, room, true)
                    })?;
                    if whole.cut() {
                        texts
                    } else {
                        whole
                    }
                } else {
                    texts
                };
                let texts = if !texts.cut() {
                    texts
                } else {
                    // Its texts cut to fit with what names the cut: room
                    // for each text's entry at its largest.
                    let reference = key.reference(&loaded.file);
                    let entries: Vec<Value> = object
                        .parts
                        .iter()
                        .zip(&texts.parts)
                        .filter_map(|(part, kept)| Some((part, kept.as_ref()?.len)))
                        .map(|(part, len)| {
                            let mut entry = json!({"ref": reference, "part": part.name,
                                                   "bytes": len, "kept_bytes": len});
                            add_index(&mut entry, part.name, part.index);
                            entry
                        })
                        .collect();
                    let overhead = r#","cut":true"#.len()
                        + json_len(&json!(entries))
                        + r#","cut_note":"#.len()
                        + json_len(&json!(CUT_NOTE));
                    let Some(room) = room.checked_sub(overhead) else {
                        return Err(too_small(
                            max_bytes,
                            used + skeleton + overhead,
                            &format!("{}, cut", what()),
                        )
                        .into());
                    };
                    let texts = Service::render_with_names(opened, &mut names, |recording| {
                        render(&object, recording, room, false)
                    })?;
                    let kept = texts.parts.iter().flatten();
                    for (mut entry, kept) in entries.into_iter().zip(kept) {
                        if kept.cut {
                            entry["kept_bytes"] = json!(kept.text.len());
                            cut.push(entry);
                        }
                    }
                    item["cut"] = json!(true);
                    used += overhead;
                    texts
                };
                fill(&mut item, &object, texts);
                used += comma + json_len(&item);
                items.push(item);
                last = Some(*key);
            }
            let more = start + items.len() < keys.len();
            let next_cursor = last.filter(|_| more).map(|k| k.reference(&loaded.file));
            let mut out = envelope(items.len(), more, stopped_by, next_cursor);
            out["items"] = json!(items);
            if !cut.is_empty() {
                out["cut"] = json!(cut);
                out["cut_note"] = json!(CUT_NOTE);
            }
            Ok(finish(out, opened.related_file_warnings(), max_bytes))
        })
    }

    pub(crate) fn search_source(
        &mut self,
        params: &SearchSourceParams,
    ) -> Result<Value, AuthorError> {
        let limit = bounded("limit", params.limit, DEFAULT_LIMIT, 1, MAX_LIMIT)?;
        let max_bytes = bounded(
            "max_bytes",
            params.max_bytes,
            DEFAULT_MAX_BYTES,
            MIN_MAX_BYTES,
            MAX_MAX_BYTES,
        )?;
        let include = kinds(&params.include)?;
        let chars = params.text.chars().count();
        if chars == 0 || chars > MAX_SEARCH_CHARS || params.text.contains(['\r', '\n']) {
            return Err(AuthorError::new(
                ErrorKind::InvalidRequest,
                format!("text must be 1 to {MAX_SEARCH_CHARS} characters, without a line break."),
            ));
        }
        let needle = Needle::new(&params.text, !params.case_sensitive);
        let file = self.file();
        let after = params
            .cursor
            .as_deref()
            .map(|cursor| SearchCursor::parse(cursor, &file))
            .transpose()?;
        self.with_reader(|svc, opened, reused| {
            let (loaded, mut names) = svc.load_sources(opened, reused, &include)?;
            let keys = &loaded.keys;
            let envelope = |listed: usize,
                            total: usize,
                            matched: usize,
                            not_searched: usize,
                            truncated: bool,
                            stopped_by: Option<&str>,
                            next_cursor: Option<String>| {
                json!({
                    "file": loaded.file,
                    "text": params.text,
                    "case_sensitive": params.case_sensitive,
                    "include": include,
                    "matches": [],
                    "listed": listed,
                    "total": total,
                    "objects_matched": matched,
                    "objects_searched": keys.len(),
                    "not_searched": {"total": not_searched, "texts": []},
                    "truncated": truncated,
                    "stopped_by": stopped_by,
                    "next_cursor": next_cursor,
                    "max_bytes": max_bytes,
                })
            };
            let max = usize::MAX;
            let reserve = json_len(&finish_room(envelope(
                max,
                max,
                max,
                max,
                false,
                Some("max_bytes"),
                Some(SearchCursor::longest(keys, &loaded.file)),
            )));
            if reserve > max_bytes {
                return Err(too_small(max_bytes, reserve, "the page's own fields").into());
            }
            let mut room = Room {
                max_bytes,
                limit,
                used: reserve,
                listed: 0,
                stopped_by: None,
                largest: true,
                waiting: false,
            };
            let mut matches = Vec::new();
            let mut total = 0;
            let mut objects_matched = 0;
            let mut not_searched = Vec::new();
            let mut not_searched_total = 0;
            let mut last = None;
            for key in keys {
                let object = loaded.object(*key);
                let hits = Service::render_with_names(opened, &mut names, |recording| {
                    search_object(&object, recording, &needle, after, room, &loaded.file)
                })?;
                if let Some(error) = hits.error {
                    return Err(error.into());
                }
                total += hits.total;
                objects_matched += usize::from(hits.total > 0);
                room = hits.room;
                matches.extend(hits.items);
                if let Some((at, digest)) = hits.last {
                    last = Some(SearchCursor {
                        at,
                        digest: digest.unwrap_or_default(),
                    });
                }
                // Counted all, and the first kept as examples, listed only
                // in the room the matches leave.
                for (part, index, reason) in hits.not_searched {
                    not_searched_total += 1;
                    if not_searched.len() < NOT_SEARCHED_LISTED {
                        let mut entry = json!({
                            "ref": hits.reference,
                            "part": part,
                            "reason": reason,
                        });
                        add_index(&mut entry, part, index);
                        not_searched.push(entry);
                    }
                }
            }
            let stopped_by = room.stopped_by;
            let next_cursor = last
                .filter(|_| stopped_by.is_some())
                .map(|cursor| cursor.format(&loaded.file));
            // A first match that waits is listed alone, beside the page's
            // own fields at their size for it: the scan has counted them
            // and opened the files the texts name, so the warnings are
            // all known.
            if let Some(cursor) = last.filter(|_| room.waiting) {
                let mut alone = envelope(
                    1,
                    total,
                    objects_matched,
                    not_searched_total,
                    stopped_by.is_some(),
                    stopped_by,
                    next_cursor.clone(),
                );
                let warnings = opened.related_file_warnings().len();
                if warnings > 0 {
                    alone["related_file_warnings_omitted"] = json!(warnings);
                }
                alone["bytes"] = json!(max_bytes);
                let page = Room {
                    max_bytes,
                    limit: 1,
                    used: json_len(&alone),
                    listed: 0,
                    stopped_by: None,
                    largest: false,
                    waiting: false,
                };
                let object = loaded.object(cursor.at.0);
                let hits = Service::render_with_names(opened, &mut names, |recording| {
                    search_object(&object, recording, &needle, after, page, &loaded.file)
                })?;
                if let Some(error) = hits.error {
                    return Err(error.into());
                }
                matches = hits.items;
                room.used = hits.room.used;
            }
            let mut listed = Vec::new();
            for entry in not_searched {
                let needs = json_len(&entry) + usize::from(!listed.is_empty());
                if room.used + needs <= room.max_bytes {
                    room.used += needs;
                    listed.push(entry);
                }
            }
            let mut out = envelope(
                matches.len(),
                total,
                objects_matched,
                not_searched_total,
                stopped_by.is_some(),
                stopped_by,
                next_cursor,
            );
            out["matches"] = json!(matches);
            out["not_searched"]["texts"] = json!(listed);
            Ok(finish(out, opened.related_file_warnings(), max_bytes))
        })
    }
}

/// What a page that lists a cut object says of it.
const CUT_NOTE: &str = "An object passed max_bytes alone, so its texts were cut. Raise \
                        max_bytes, or read a script whole with get_script.";

/// `out` with the fields [`finish`] adds at their largest, to size the room
/// kept for them.
fn finish_room(mut out: Value) -> Value {
    out["related_file_warnings"] = json!([]);
    out["related_file_warnings_omitted"] = json!(u64::MAX);
    out["bytes"] = json!(u64::MAX);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Matches by line and column across CR, LF and CRLF, case folded
    /// beyond ASCII, with each long line walked once; and a long line's
    /// text shown around its match, within a byte budget when asked.
    #[test]
    fn matches_are_placed_by_line_and_column() {
        let all = |text: &str, needle: &str, fold_case: bool| {
            let mut found = Vec::new();
            find(
                text,
                &Needle::new(needle, fold_case),
                &mut Vec::new(),
                |f| found.push(f),
            );
            found
        };
        let text = "Set Field [ a ]\r\nIf [ É = \"é\" ]\rx\nset field";
        let found = all(text, "SET field", true);
        let places: Vec<(usize, usize, usize)> =
            found.iter().map(|f| (f.offset, f.line, f.column)).collect();
        assert_eq!(places, [(0, 1, 1), (text.len() - 9, 4, 1)]);
        let found = all(text, "É", true);
        let places: Vec<(usize, usize)> = found.iter().map(|f| (f.line, f.column)).collect();
        assert_eq!(places, [(2, 6), (2, 11)]);
        assert!(all(text, "SET", false).is_empty());
        // A capital sigma folds alike wherever it stands; İ folds to two
        // characters, so a match inside it starts at it.
        assert_eq!(all("ΟΔΟΣ İx", "οδοΣ", true).len(), 1);
        let found = all("ΟΔΟΣ İx", "\u{307}x", true);
        assert_eq!((found[0].offset, found[0].column), ("ΟΔΟΣ ".len(), 6));
        // Matches do not overlap.
        assert_eq!(all("aaaaa", "AA", true).len(), 2);
        assert_eq!(all("aaaaa", "aa", false).len(), 2);
        let long = format!("{}needle{}", "é".repeat(500), "x".repeat(500));
        assert!(all(&long, "NEEDLE", false).is_empty());
        let found = all(&long, "needle", true)[0];
        assert_eq!((found.line, found.column), (1, 501));
        let line = Line {
            indent: 0,
            text: &long,
        };
        let (text, from) = shown(line, found.offset, found.column);
        assert_eq!(from, Some(401));
        assert_eq!(text.chars().count(), LINE_CHARS);
        assert!(text.starts_with('é') && text[LINE_BEFORE * 2..].starts_with("needle"));
        // Within a budget: the match first, then before it, then after.
        let (text, from) = shrunk(line, found.offset, found.end, found.column, 6 + 2 * 2);
        assert_eq!((text.as_str(), from), ("ééneedle", 499));
        let (text, from) = shrunk(line, found.offset, found.end, found.column, 6 + 200 + 3);
        assert_eq!((text, from), (format!("{}needlexxx", "é".repeat(100)), 401));
        let (text, from) = shrunk(line, found.offset, found.end, found.column, 3);
        assert_eq!((text.as_str(), from), ("nee", 501));
        // A line of at most 400 characters is shown whole, however many
        // bytes they take; the tabs that indent a step count.
        let wide = format!("{}xyz", "界".repeat(203));
        let found = all(&wide, "xyz", true)[0];
        let indented = |indent| Line {
            indent,
            text: &wide,
        };
        assert_eq!(
            shown(indented(0), found.offset, found.column),
            (wide.clone(), None)
        );
        let (text, from) = shown(indented(200), found.offset, 200 + found.column);
        assert_eq!(from, Some(200 + found.column - LINE_BEFORE));
        assert!(text.ends_with("xyz") && !text.starts_with('\t'));
        let (text, from) = shown(indented(5_000), 0, 5_001);
        assert_eq!(
            (text.chars().count(), from),
            (LINE_BEFORE + 206, Some(4_901))
        );
        assert!(text.starts_with(&"\t".repeat(100)) && text[100..].starts_with('界'));
    }
}
