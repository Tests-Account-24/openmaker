//! Bulk reads of a file's source (docs/authoring.md, "Bulk source"):
//! `get_source` lists, a page at a time, the text of every script (as
//! `get_script` gives it), every field's formulas (as Manage Database
//! shows them) and every custom function's body, and `search_source` finds
//! a plain substring in them. Each reads the script catalog, the schema
//! and the custom functions once, over the service's reading connection,
//! and renders with what the single-object commands use:
//! `source::script_text` for scripts, the schema's formula text
//! (`NativeProvider::database_schema_snapshot`) for fields, and
//! `om_data::calc_field::formula_text` for custom functions.
//!
//! Output is bounded: a page ends at `limit` objects or matches, or before
//! passing `max_bytes` of JSON. A cursor names where a page ended by the
//! object's kind and ids, so the next page, read after a design change,
//! neither repeats nor skips an object that is still there.

use std::collections::BTreeMap;
use std::sync::Arc;

use om_data::calc_field;
use om_data::field_options::{AutoEnterValue, Message, OptionFormula};
use om_data::host::CalcSchema;
use om_data::meta::CustomFunctionEntry;
use om_data::{DataProvider, DatabaseSchema, SchemaField, SchemaFieldKind, ScriptKind};
use om_provider::ScriptDefinitions;
use om_scripts::display::{StepNames, TEXT_INDENT};
use serde_json::{json, Value};

use crate::api::{AuthorError, ErrorKind, SearchSourceParams, SourceKind, SourceParams};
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
/// How many texts that do not read a search lists; all are counted.
const NOT_SEARCHED_LISTED: usize = 20;

/// An object's place in a listing: scripts, then fields (by table, then
/// field), then custom functions, each by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Script(u64),
    Field(u64, u64),
    CustomFunction(u64),
}

impl Key {
    fn reference(self, file: &str) -> String {
        match self {
            Key::Script(id) => reference("script", id, file),
            Key::Field(table, field) => reference("field", format!("{table}.{field}"), file),
            Key::CustomFunction(id) => reference("custom_function", id, file),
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
            _ => Err(bad_cursor(text)),
        }
    }
}

fn bad_cursor(text: &str) -> AuthorError {
    AuthorError::new(
        ErrorKind::InvalidRequest,
        format!("“{text}” is not a cursor; give the `next_cursor` of the page before."),
    )
}

/// One text of an object.
struct Text {
    /// `source` (a script's), `calculation`, `auto_enter`, `validation`,
    /// `validation_message` (a field's formulas) or `body` (a custom
    /// function's).
    part: &'static str,
    /// `None` when it does not read, with why.
    text: Option<String>,
    unreadable: Option<&'static str>,
    /// A field formula's context occurrence.
    context: Option<u64>,
}

/// An object with its texts.
struct Object {
    key: Key,
    name: Option<String>,
    /// What is listed of it besides its texts.
    summary: Value,
    texts: Vec<Text>,
    /// A script's steps' byte offsets in its source, for a match's step.
    step_starts: Vec<usize>,
    /// A field's table's name.
    table: Option<String>,
}

/// What the commands read of the file.
struct Loaded {
    file: String,
    scripts: Option<ScriptDefinitions>,
    folders: BTreeMap<u64, Vec<String>>,
    schema: Option<DatabaseSchema>,
    /// Where each script and field is: its place in the catalog, or its
    /// table's and its own in the schema.
    at: BTreeMap<Key, (usize, usize)>,
    /// The occurrences' names, by id.
    occurrences: BTreeMap<u64, String>,
    functions: BTreeMap<u64, CustomFunctionEntry>,
    names: Arc<CalcSchema>,
    /// Every object with source, in listing order.
    keys: Vec<Key>,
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

/// The size of `value` as JSON.
fn json_len(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(0, |bytes| bytes.len())
}

/// The bytes `c` takes in a JSON string.
fn escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// A field's formulas, in the order Manage Database's tabs show them.
fn field_texts(field: &SchemaField) -> Vec<Text> {
    let mut out = Vec::new();
    if field.kind == SchemaFieldKind::Calculation {
        out.push(match &field.calculation {
            Some(calculation) => Text {
                part: "calculation",
                text: Some(calculation.formula.clone()),
                unreadable: None,
                context: Some(calculation.context),
            },
            None => Text {
                part: "calculation",
                text: None,
                unreadable: Some("the calculation's definition or formula does not read"),
                context: None,
            },
        });
    }
    let formula = |part, formula: &OptionFormula| Text {
        part,
        text: formula.text.clone(),
        unreadable: formula
            .text
            .is_none()
            .then_some("the formula's text is not stored or does not read"),
        context: Some(formula.context).filter(|c| *c != 0),
    };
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
        None if field.kind == SchemaFieldKind::Normal => out.push(Text {
            part: "options",
            text: None,
            unreadable: Some("the field's definition does not read, so its formulas were not read"),
            context: None,
        }),
        None => {}
    }
    out
}

impl Loaded {
    fn object(
        &mut self,
        opened: &mut Opened,
        svc: &Service,
        key: Key,
    ) -> Result<Object, AuthorError> {
        let file = &self.file;
        match key {
            Key::Script(id) => {
                let definitions = self.scripts.as_ref().expect("scripts were read");
                let script = &definitions.catalog.scripts[self.at[&key].0];
                let folder = self.folders.get(&id).map(Vec::as_slice).unwrap_or(&[]);
                let mut summary =
                    svc.script_json_entry(script, folder, definitions.definitions.get(&id));
                let (text, steps) =
                    Service::render_script_steps(opened, &mut self.names, &script.steps)?;
                let count =
                    |fidelity: &str| steps.iter().filter(|s| s.fidelity == fidelity).count();
                summary["steps_with_stored_options"] = json!(count("extras"));
                summary["steps_stored_whole"] = json!(count("raw"));
                // Where each step starts: `script_text` writes its tabs, its
                // text and a line feed.
                let mut at = 0;
                let step_starts = steps
                    .iter()
                    .map(|step| {
                        let start = at;
                        at += TEXT_INDENT.len() * step.depth + step.text.len() + 1;
                        start
                    })
                    .collect();
                Ok(Object {
                    key,
                    name: Some(script.name.clone()),
                    summary,
                    texts: vec![Text {
                        part: "source",
                        text: Some(text),
                        unreadable: None,
                        context: None,
                    }],
                    step_starts,
                    table: None,
                })
            }
            Key::Field(..) => {
                let schema = self.schema.as_ref().expect("the schema was read");
                let (t, f) = self.at[&key];
                let table = &schema.tables[t];
                let field = &table.fields[f];
                let summary = json!({
                    "kind": "field",
                    "ref": key.reference(file),
                    "id": field.id,
                    "name": field.name,
                    "table": {"ref": reference("table", table.id, file), "name": table.name},
                    "field_kind": match field.kind {
                        SchemaFieldKind::Calculation => "calculation",
                        _ => "normal",
                    },
                });
                Ok(Object {
                    key,
                    name: Some(field.name.clone()),
                    summary,
                    texts: field_texts(field),
                    step_starts: Vec::new(),
                    table: Some(table.name.clone()),
                })
            }
            Key::CustomFunction(id) => {
                let function = &self.functions[&id];
                let text = match &function.formatted {
                    Some(formatted) => {
                        Service::with_related_names(opened, &mut self.names, |names| {
                            calc_field::formula_text(formatted, names, names.decimal_comma())
                        })?
                    }
                    None => None,
                };
                let summary = json!({
                    "kind": "custom_function",
                    "ref": key.reference(file),
                    "id": id,
                    "name": function.name,
                    "parameters": function.parameters,
                });
                Ok(Object {
                    key,
                    name: function.name.clone(),
                    summary,
                    texts: vec![Text {
                        part: "body",
                        unreadable: text
                            .is_none()
                            .then_some("the body's text is not stored or does not read"),
                        text,
                        context: None,
                    }],
                    step_starts: Vec::new(),
                    table: None,
                })
            }
        }
    }

    /// An occurrence's reference and name.
    fn occurrence(&self, id: u64) -> Value {
        json!({
            "ref": reference("occurrence", id, &self.file),
            "name": self.occurrences.get(&id),
        })
    }
}

impl Object {
    /// The object as `get_source` lists it.
    fn to_json(&self, loaded: &Loaded) -> Value {
        let mut out = self.summary.clone();
        let readable = |text: &Text, out: &mut Value| {
            if let Some(reason) = text.unreadable {
                out["unreadable"] = json!(reason);
            }
        };
        match self.key {
            Key::Script(_) => out["source"] = json!(self.texts[0].text),
            Key::Field(..) => {
                let formulas: Vec<Value> = self
                    .texts
                    .iter()
                    .map(|text| {
                        let mut formula = json!({
                            "part": text.part,
                            "context": text.context.map(|c| loaded.occurrence(c)),
                            "text": text.text,
                        });
                        readable(text, &mut formula);
                        formula
                    })
                    .collect();
                out["formulas"] = json!(formulas);
            }
            Key::CustomFunction(_) => {
                out["body"] = json!(self.texts[0].text);
                readable(&self.texts[0], &mut out);
            }
        }
        out
    }

    /// Cut the texts so the object, marked `"cut": true`, takes `budget`
    /// bytes of JSON at most, unless the rest of it alone takes more; what
    /// was cut, as `get_source` names it.
    fn cut_to(&mut self, loaded: &Loaded, budget: usize) -> Vec<Value> {
        const MARK: usize = r#","cut":true"#.len();
        let full: Vec<Option<String>> = self.texts.iter_mut().map(|t| t.text.take()).collect();
        for (text, full) in self.texts.iter_mut().zip(&full) {
            text.text = full.as_ref().map(|_| String::new());
        }
        let mut left = budget.saturating_sub(json_len(&self.to_json(loaded)) + MARK);
        let mut cut = Vec::new();
        for (text, full) in self.texts.iter_mut().zip(full) {
            let Some(full) = full else { continue };
            let mut kept = 0;
            for (at, c) in full.char_indices() {
                let size = escaped_len(c);
                if size > left {
                    break;
                }
                left -= size;
                kept = at + c.len_utf8();
            }
            if kept < full.len() {
                cut.push(json!({
                    "ref": self.key.reference(&loaded.file),
                    "part": text.part,
                    "bytes": full.len(),
                    "kept_bytes": kept,
                }));
            }
            let mut full = full;
            full.truncate(kept);
            text.text = Some(full);
        }
        cut
    }

    /// The step (from 1) of a script whose source holds `offset`.
    fn step_at(&self, offset: usize) -> Option<usize> {
        (!self.step_starts.is_empty()).then(|| self.step_starts.partition_point(|s| *s <= offset))
    }
}

/// A match of a search in one text.
struct Found {
    /// Its byte offset in the text.
    offset: usize,
    /// Its line and column (characters), each from 1.
    line: usize,
    column: usize,
    /// The byte range of its line.
    line_start: usize,
    line_end: usize,
}

/// Each character of `text` lowercased by itself, as a search folds both
/// the text it looks for and the text it looks in (no final-sigma rule).
fn fold(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// Each match of `needle` in `text`, in order, line by line (lines end at
/// CR, LF or CRLF); `needle` is folded already when `fold_case`. Matches
/// are handed to `each` as they are found, and a line is walked once.
fn find(text: &str, needle: &str, fold_case: bool, mut each: impl FnMut(Found)) {
    let mut start = 0;
    let mut line = 1;
    loop {
        let end = text[start..]
            .find(['\r', '\n'])
            .map_or(text.len(), |i| start + i);
        let slice = &text[start..end];
        // Columns are counted onward from the match before.
        let (mut counted, mut column) = (0, 1);
        let mut emit = |offset: usize| {
            column += slice[counted..offset].chars().count();
            counted = offset;
            each(Found {
                offset: start + offset,
                line,
                column,
                line_start: start,
                line_end: end,
            });
        };
        if !fold_case {
            slice.match_indices(needle).for_each(|(i, _)| emit(i));
        } else if slice.is_ascii() {
            // ASCII folds to ASCII, byte for byte.
            let folded = slice.to_ascii_lowercase();
            folded.match_indices(needle).for_each(|(i, _)| emit(i));
        } else {
            // A match starts in the character whose lowercase holds its
            // first byte; two matches starting in one character are one.
            let folded = fold(slice);
            let mut chars = slice.char_indices();
            // The current character's offset, and where its lowercase ends.
            let (mut at, mut to) = (0, 0);
            let mut last = None;
            for (i, _) in folded.match_indices(needle) {
                while to <= i {
                    let Some((offset, c)) = chars.next() else {
                        break;
                    };
                    at = offset;
                    to += c.to_lowercase().map(char::len_utf8).sum::<usize>();
                }
                if last != Some(at) {
                    last = Some(at);
                    emit(at);
                }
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

/// The line of `found` as a match shows it: whole, or when long, up to
/// [`LINE_CHARS`] characters from [`LINE_BEFORE`] before the match, with
/// the column it starts at.
fn line_text(text: &str, found: &Found) -> (String, Option<usize>) {
    let line = &text[found.line_start..found.line_end];
    if line.len() <= LINE_CHARS {
        return (line.to_owned(), None);
    }
    let at = found.offset - found.line_start;
    let (back, from) = line[..at]
        .char_indices()
        .rev()
        .take(LINE_BEFORE)
        .fold((0, at), |(n, _), (i, _)| (n + 1, i));
    let shown: String = line[from..].chars().take(LINE_CHARS).collect();
    if from == 0 && shown.len() == line.len() {
        return (shown, None);
    }
    (shown, Some(found.column - back))
}

impl Service {
    fn load_sources(
        &self,
        opened: &mut Opened,
        reused: bool,
        include: &[SourceKind],
    ) -> Result<Loaded, ReadRetry> {
        let wants = |kind| include.contains(&kind);
        // The schema first: reading it drops the names scripts and custom
        // functions are shown with.
        let schema = if wants(SourceKind::FieldFormulas) {
            Some(
                opened
                    .database_schema_snapshot()
                    .map_err(Self::read_error)?
                    .schema,
            )
        } else {
            None
        };
        let scripts = if wants(SourceKind::Scripts) {
            Some(opened.script_definitions().map_err(Self::read_error)?)
        } else {
            None
        };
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
        let names = opened
            .calc_schema()
            .map_err(Self::read_error)?
            .ok_or_else(|| {
                AuthorError::new(
                    ErrorKind::Unsupported,
                    "The file's names are not available.",
                )
            })?;
        // The first of a repeated id is listed.
        let mut at = BTreeMap::new();
        let mut folders = BTreeMap::new();
        if let Some(definitions) = &scripts {
            folders = Self::folders(definitions);
            for (n, script) in definitions.catalog.scripts.iter().enumerate() {
                if script.kind == ScriptKind::Script {
                    at.entry(Key::Script(script.id)).or_insert((n, 0));
                }
            }
        }
        let mut occurrences = BTreeMap::new();
        if let Some(schema) = &schema {
            for (t, table) in schema.tables.iter().enumerate() {
                for (f, field) in table.fields.iter().enumerate() {
                    if !field_texts(field).is_empty() {
                        at.entry(Key::Field(table.id, field.id)).or_insert((t, f));
                    }
                }
            }
            for occurrence in &schema.occurrences {
                occurrences
                    .entry(occurrence.id)
                    .or_insert_with(|| occurrence.name.clone());
            }
        }
        let functions: BTreeMap<u64, CustomFunctionEntry> =
            functions.into_iter().map(|f| (f.id, f)).collect();
        let mut keys: Vec<Key> = at.keys().copied().collect();
        keys.extend(functions.keys().map(|id| Key::CustomFunction(*id)));
        keys.sort();
        Ok(Loaded {
            file: self.file(),
            scripts,
            folders,
            schema,
            at,
            occurrences,
            functions,
            names,
            keys,
        })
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
            let mut loaded = svc.load_sources(opened, reused, &include)?;
            let keys = loaded.keys.clone();
            let start = after.map_or(0, |after| keys.partition_point(|k| *k <= after));
            let mut items = Vec::new();
            let mut bytes = 0;
            let mut cut = Vec::new();
            let mut stopped_by = None;
            let mut last = None;
            for key in &keys[start..] {
                if items.len() == limit {
                    stopped_by = Some("limit");
                    break;
                }
                let mut object = loaded.object(opened, svc, *key)?;
                let mut item = object.to_json(&loaded);
                let mut size = json_len(&item);
                if bytes + size > max_bytes {
                    if !items.is_empty() {
                        stopped_by = Some("max_bytes");
                        break;
                    }
                    cut = object.cut_to(&loaded, max_bytes);
                    item = object.to_json(&loaded);
                    item["cut"] = json!(true);
                    size = json_len(&item);
                }
                bytes += size;
                items.push(item);
                last = Some(*key);
            }
            let more = start + items.len() < keys.len();
            let mut out = json!({
                "file": loaded.file,
                "source_format": SOURCE_FORMAT,
                "include": include,
                "items": items,
                "listed": items.len(),
                "total": keys.len(),
                "totals": {
                    "scripts": keys.iter().filter(|k| matches!(k, Key::Script(_))).count(),
                    "fields": keys.iter().filter(|k| matches!(k, Key::Field(..))).count(),
                    "custom_functions":
                        keys.iter().filter(|k| matches!(k, Key::CustomFunction(_))).count(),
                },
                "truncated": more,
                "stopped_by": stopped_by,
                "next_cursor": last.filter(|_| more).map(|k| k.reference(&loaded.file)),
                "bytes": bytes,
                "max_bytes": max_bytes,
                "cut": cut,
            });
            if !cut.is_empty() {
                out["cut_note"] = json!(
                    "An object passed max_bytes alone, so its texts were cut. Raise max_bytes, \
                     or read a script whole with get_script."
                );
            }
            let warnings = opened.related_file_warnings();
            if !warnings.is_empty() {
                out["related_file_warnings"] = json!(warnings);
            }
            Ok(out)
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
        let needle = if params.case_sensitive {
            params.text.clone()
        } else {
            fold(&params.text)
        };
        let file = self.file();
        // A search cursor is the last match's object, part and offset.
        let after = match params.cursor.as_deref() {
            None => None,
            Some(cursor) => {
                let mut fields = cursor.rsplitn(3, '|');
                let (offset, part, object) = (fields.next(), fields.next(), fields.next());
                let number = |text: Option<&str>| text.and_then(|t| t.parse::<usize>().ok());
                match (number(offset), number(part), object) {
                    (Some(offset), Some(part), Some(object)) => {
                        Some((Key::parse(object, &file)?, part, offset))
                    }
                    _ => return Err(bad_cursor(cursor)),
                }
            }
        };
        self.with_reader(|svc, opened, reused| {
            let mut loaded = svc.load_sources(opened, reused, &include)?;
            let keys = loaded.keys.clone();
            let mut matches = Vec::new();
            let mut bytes = 0;
            let mut total = 0;
            let mut objects_matched = 0;
            let mut not_searched = Vec::new();
            let mut not_searched_total = 0;
            let mut stopped_by = None;
            let mut last = None;
            for key in &keys {
                let object = loaded.object(opened, svc, *key)?;
                let mut matched = false;
                for (part, text) in object.texts.iter().enumerate() {
                    let Some(body) = &text.text else {
                        not_searched_total += 1;
                        if not_searched.len() < NOT_SEARCHED_LISTED {
                            not_searched.push(json!({
                                "ref": key.reference(&loaded.file),
                                "part": text.part,
                                "reason": text.unreadable,
                            }));
                        }
                        continue;
                    };
                    find(body, &needle, !params.case_sensitive, |found| {
                        total += 1;
                        matched = true;
                        let at = (*key, part, found.offset);
                        if stopped_by.is_some() || after.is_some_and(|after| at <= after) {
                            return;
                        }
                        if matches.len() == limit {
                            stopped_by = Some("limit");
                            return;
                        }
                        let (shown, from) = line_text(body, &found);
                        let mut item = json!({
                            "ref": key.reference(&loaded.file),
                            "kind": match key {
                                Key::Script(_) => "script",
                                Key::Field(..) => "field",
                                Key::CustomFunction(_) => "custom_function",
                            },
                            "name": object.name,
                            "part": text.part,
                            "line": found.line,
                            "column": found.column,
                            "line_text": shown,
                        });
                        if let Some(from) = from {
                            item["line_text_column"] = json!(from);
                        }
                        if let Some(step) = object.step_at(found.offset) {
                            item["step"] = json!(step);
                        }
                        if let Some(table) = &object.table {
                            item["table"] = json!(table);
                        }
                        // A page lists one match at least, so it always
                        // moves on.
                        let size = json_len(&item);
                        if bytes + size > max_bytes && !matches.is_empty() {
                            stopped_by = Some("max_bytes");
                            return;
                        }
                        bytes += size;
                        matches.push(item);
                        last = Some(at);
                    });
                }
                objects_matched += usize::from(matched);
            }
            let next_cursor = last
                .filter(|_| stopped_by.is_some())
                .map(|(key, part, offset)| {
                    format!("{}|{part}|{offset}", key.reference(&loaded.file))
                });
            let mut out = json!({
                "file": loaded.file,
                "text": params.text,
                "case_sensitive": params.case_sensitive,
                "include": include,
                "matches": matches,
                "listed": matches.len(),
                "total": total,
                "objects_matched": objects_matched,
                "objects_searched": keys.len(),
                "not_searched": {"total": not_searched_total, "texts": not_searched},
                "truncated": stopped_by.is_some(),
                "stopped_by": stopped_by,
                "next_cursor": next_cursor,
                "bytes": bytes,
                "max_bytes": max_bytes,
            });
            let warnings = opened.related_file_warnings();
            if !warnings.is_empty() {
                out["related_file_warnings"] = json!(warnings);
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Matches by line and column across CR, LF and CRLF, case folded
    /// beyond ASCII, with each long line walked once; and a long line's
    /// text shown around its match.
    #[test]
    fn matches_are_placed_by_line_and_column() {
        let all = |text: &str, needle: &str, fold_case: bool| {
            let mut found = Vec::new();
            find(text, needle, fold_case, |f| found.push(f));
            found
        };
        let text = "Set Field [ a ]\r\nIf [ É = \"é\" ]\rx\nset field";
        let found = all(text, "set field", true);
        let places: Vec<(usize, usize, usize)> =
            found.iter().map(|f| (f.offset, f.line, f.column)).collect();
        assert_eq!(places, [(0, 1, 1), (text.len() - 9, 4, 1)]);
        let found = all(text, &fold("É"), true);
        let places: Vec<(usize, usize)> = found.iter().map(|f| (f.line, f.column)).collect();
        assert_eq!(places, [(2, 6), (2, 11)]);
        assert!(all(text, "SET", false).is_empty());
        // A capital sigma folds alike wherever it stands; İ folds to two
        // characters, so a match inside it starts at it.
        let found = all("ΟΔΟΣ İx", &fold("οδοΣ"), true);
        assert_eq!(found.len(), 1);
        let found = all("ΟΔΟΣ İx", "\u{307}x", true);
        assert_eq!((found[0].offset, found[0].column), ("ΟΔΟΣ ".len(), 6));
        let long = format!("{}needle{}", "é".repeat(500), "x".repeat(500));
        assert!(all(&long, "NEEDLE", false).is_empty());
        let found = all(&long, "needle", true);
        assert_eq!((found[0].line, found[0].column), (1, 501));
        let (shown, from) = line_text(&long, &found[0]);
        assert_eq!(from, Some(401));
        assert_eq!(shown.chars().count(), LINE_CHARS);
        assert!(shown.starts_with('é') && shown[LINE_BEFORE * 2..].starts_with("needle"));
    }
}
