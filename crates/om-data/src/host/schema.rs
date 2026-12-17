//! What calculations need to know about a file: its tables and fields with
//! their types, repetitions and storage, table occurrences, relationships,
//! custom functions and layouts. A provider builds it from the file's
//! catalogs (schema-path.md 5, calc-encoding.md 8).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use om_calc::eval::{Context, CustomFunction, FieldInfo, Storage};
use om_calc::{Locale, ValueType};
use om_formula::{Formula, NameTable};
use om_scripts::specs::SortSpec;

use crate::meta::{FileOptions, Relationship, ScriptEntry, ValueList};
pub use crate::meta::{JoinOp, JoinPredicate, SummaryDef, SummaryKind};

use super::sql::SqlCatalog;
use super::Privileges;

mod import;
pub(crate) use import::for_each_child;
pub use import::{FileSchemaContext, ImportedFileMap};

/// Field option bit: evaluate the calculation even when every field it
/// references is empty (schema-path.md 5.5).
const EVALUATE_ALWAYS: u32 = 0x20;

/// A field's kind (definition byte 0, schema-path.md 5.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldClass {
    Data,
    Calculation,
    Summary,
}

/// A field of a base table.
#[derive(Clone, Debug)]
pub struct FieldDef {
    pub id: u64,
    pub name: String,
    pub class: FieldClass,
    /// The data type, or a calculation's or summary's result type.
    pub value_type: ValueType,
    pub repetitions: u32,
    /// Global storage: one value per file (option `0x10000`).
    pub global: bool,
    /// A calculation field's formula.
    pub formula: Option<Arc<Formula>>,
    /// Whether a calculation's result is stored (option `0x20000` clear and
    /// not global); data fields are stored.
    pub stored: bool,
    /// An auto-enter calculation (option `0x8`).
    pub auto_enter: Option<Arc<Formula>>,
    /// A validation calculation (`25`, validation option `0x1`).
    pub validation: Option<Arc<Formula>>,
    pub summary: Option<SummaryDef>,
    /// The option word of the definition (schema-path.md 5.5): indexing,
    /// auto-enter and storage bits.
    pub options: u32,
    /// The validation option word of the field definition.
    pub validation_options: u32,
    /// The index and sort language (`mIndexLang`, a `Locale::Type`); 0
    /// for the file's.
    pub language: u32,
    /// The field's comment (`03`).
    pub comment: String,
    /// An auto-enter serial number's next value (`0c`, text; option `0x2`
    /// or `0x200`), as the file was read (`GetNextSerialValue`).
    pub next_serial: Option<String>,
}

impl FieldDef {
    /// A stored data field.
    pub fn data(id: u64, name: impl Into<String>, value_type: ValueType) -> FieldDef {
        FieldDef {
            id,
            name: name.into(),
            class: FieldClass::Data,
            value_type,
            repetitions: 1,
            global: false,
            formula: None,
            stored: true,
            auto_enter: None,
            validation: None,
            summary: None,
            options: 0,
            validation_options: 0,
            language: 0,
            comment: String::new(),
            next_serial: None,
        }
    }

    /// A calculation field, stored or not.
    pub fn calculation(
        id: u64,
        name: impl Into<String>,
        value_type: ValueType,
        formula: Formula,
        stored: bool,
    ) -> FieldDef {
        FieldDef {
            class: FieldClass::Calculation,
            formula: Some(Arc::new(formula)),
            stored,
            ..FieldDef::data(id, name, value_type)
        }
    }

    pub fn with_repetitions(mut self, repetitions: u32) -> FieldDef {
        self.repetitions = repetitions.max(1);
        self
    }

    pub fn with_global(mut self, global: bool) -> FieldDef {
        self.global = global;
        self
    }

    /// The related global in the two-key trial (file-metadata.md 4.3).
    /// A plain global without a constant has not been measured.
    pub(crate) fn is_constant_text_global(&self) -> bool {
        self.class == FieldClass::Data
            && self.value_type == ValueType::Text
            && self.global
            && self.stored
            && self.repetitions == 1
            && self.options == 0x0001_0004
            && self.validation_options == 0
    }

    /// Indexed for finds and value lists (value or word index, option
    /// bits `0x80000000` and `0x20000000`).
    pub fn indexed(&self) -> bool {
        self.options & 0xa000_0000 != 0
    }

    /// Has a value index (option bit `0x80000000`), which whole-value
    /// finds read (query-program.md 6.3, 7.1).
    pub fn value_indexed(&self) -> bool {
        self.options & 0x8000_0000 != 0
    }

    /// Whether the calculation is evaluated when every field it references
    /// is empty: "Do not evaluate if all referenced fields are empty" is
    /// off (option `0x20`, auto-entry.md).
    pub fn evaluates_always(&self) -> bool {
        self.options & EVALUATE_ALWAYS != 0
    }

    /// Whether reading the field evaluates its formula: an unstored
    /// calculation (calc-values.md 8.8). A global calculation is computed
    /// when read too.
    pub fn is_unstored_calculation(&self) -> bool {
        self.class == FieldClass::Calculation && (!self.stored || self.global)
    }

    /// Whether the field auto-enters a serial number, generated on
    /// creation (`0x2`) or on commit (`0x200`; schema-path.md 5.5, 5.9).
    pub fn auto_enters_serial(&self) -> bool {
        self.class == FieldClass::Data && self.options & 0x202 != 0
    }

    /// Whether Duplicate Record copies the field's value into the copy: a
    /// stored data field's, unless the field auto-enters a value, which
    /// the copy gets anew. A lookup and a calculation that does not
    /// replace an existing value are copied (auto-entry.md, "Serial
    /// numbers"; script oracle s46-record-number-ae for a replacing
    /// calculation). The auto-entry bits (schema-path.md 5.5): a selected
    /// variable `0x1`, a serial `0x2` or `0x200`, a constant `0x4`, the
    /// last visited record's value `0x10`, a calculation `0x8` replacing
    /// with `0x80`.
    pub fn duplicate_copies(&self) -> bool {
        let replacing_calculation = self.options & 0x88 == 0x88;
        self.class == FieldClass::Data
            && self.stored
            && !self.global
            && self.options & (0x1 | 0x2 | 0x4 | 0x10 | 0x200) == 0
            && !replacing_calculation
    }

    /// The evaluator's view of the field.
    pub fn info(&self) -> FieldInfo {
        let storage = match (&self.class, &self.formula) {
            (FieldClass::Summary, _) => Storage::Summary,
            (FieldClass::Calculation, Some(formula)) if self.is_unstored_calculation() => {
                Storage::Unstored(Arc::clone(formula))
            }
            _ if self.global => Storage::Global,
            _ => Storage::Stored,
        };
        FieldInfo {
            value_type: self.value_type,
            repetitions: self.repetitions.max(1),
            storage,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TableDef {
    pub id: u64,
    pub name: String,
    /// The base table's comment (`[3, 16, 5, T, 03]`).
    pub comment: String,
    /// Fields by id.
    pub fields: BTreeMap<u64, FieldDef>,
}

#[derive(Clone, Debug)]
pub struct OccurrenceDef {
    pub id: u64,
    pub name: String,
    /// The base table it shows.
    pub table: u64,
}

/// An occurrence of another file's table (an external data source): no
/// fields or records here, but a name the Design functions list.
#[derive(Clone, Debug)]
pub struct ExternalOccurrence {
    pub id: u64,
    pub name: String,
    /// The data source's name (`[32, 5, D, 10]`).
    pub source: String,
}

/// A relationship between two occurrences (`[3, fb, 5, R]`,
/// file-metadata.md 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationshipDef {
    pub id: u64,
    pub left: u64,
    pub right: u64,
    /// `left op right`, all of which must hold.
    pub predicates: Vec<JoinPredicate>,
    /// The order of the left occurrence's records seen from the right
    /// (option bit `0x80`), and of the right's seen from the left (`0x40`);
    /// `None` when that side is unsorted (creation order).
    pub sort_left: Option<SortSpec>,
    pub sort_right: Option<SortSpec>,
    /// The option word (cascade delete and create, sorting).
    pub options: u32,
}

impl RelationshipDef {
    /// An unsorted relationship.
    pub fn new(id: u64, left: u64, right: u64, predicates: Vec<JoinPredicate>) -> RelationshipDef {
        RelationshipDef {
            id,
            left,
            right,
            predicates,
            sort_left: None,
            sort_right: None,
            options: 0,
        }
    }
}

impl From<&Relationship> for RelationshipDef {
    fn from(r: &Relationship) -> RelationshipDef {
        RelationshipDef {
            id: r.id,
            left: r.left,
            right: r.right,
            predicates: r.predicates.clone(),
            sort_left: r.order_of(r.left).cloned(),
            sort_right: r.order_of(r.right).cloned(),
            options: r.options,
        }
    }
}

/// One step of a relationship path: from the previous occurrence to `to`,
/// with the predicates oriented `from op to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hop {
    pub from: u64,
    pub to: u64,
    pub predicates: Vec<JoinPredicate>,
    /// The order of `to`'s records, when the relationship sorts them.
    pub sort: Option<SortSpec>,
}

impl Hop {
    /// The relationship sorts `to`'s records.
    pub fn sorted(&self) -> bool {
        self.sort.is_some()
    }
}

/// What a layout catalog member is (its flags `[4, 5, L, f0]`,
/// file-metadata.md 1.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayoutKind {
    /// A layout, also a separator (a layout named `-`, flag `0x10`).
    #[default]
    Layout,
    /// A folder of the layout list (flag `0x01`).
    Folder,
    /// The end of a folder, named `--` (flag `0x02`).
    FolderEnd,
}

#[derive(Clone, Debug)]
pub struct LayoutEntry {
    pub id: u32,
    pub name: String,
    pub kind: LayoutKind,
    /// The layout's table occurrence.
    pub occurrence: Option<u64>,
    /// Its field objects in object order, one per object, the order
    /// `FieldNames` lists them in (`FieldStyle`, `FieldBounds`).
    pub fields: Vec<LayoutField>,
    /// The decoded layout with its objects' names, bounds and contents
    /// (`LayoutObjectNames`, `GetLayoutObjectAttribute`), when read.
    pub layout: Option<Arc<om_layout::Layout>>,
}

impl LayoutEntry {
    /// A layout showing `occurrence`, without objects.
    pub fn new(id: u32, name: impl Into<String>, occurrence: Option<u64>) -> LayoutEntry {
        LayoutEntry {
            id,
            name: name.into(),
            kind: LayoutKind::Layout,
            occurrence,
            fields: Vec::new(),
            layout: None,
        }
    }

    /// A layout of the list, not a folder or a folder's end: what
    /// `LayoutNames` lists.
    pub fn listed(&self) -> bool {
        self.kind == LayoutKind::Layout
    }
}

/// A field object of a layout (layout-model.md 5.4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutField {
    /// The object's id within the layout.
    pub object: u64,
    pub occurrence: u64,
    pub field: u64,
    /// `displayType`: the control style.
    pub control: u32,
    /// The value list it shows (catalog id), `None` without one.
    pub value_list: Option<u64>,
    /// `numOfReps`: the repetitions shown.
    pub repetitions: u32,
    /// The repetitions run across (`numOfReps` stored negative).
    pub horizontal: bool,
    /// An edit box with a vertical scroll bar (field flag `0x100`).
    pub scrolling: bool,
    /// Left, top, right and bottom in layout coordinates, a portal's
    /// fields in its first row (`FieldBounds`).
    pub bounds: [f64; 4],
    /// Rotation in degrees.
    pub rotation: u32,
}

impl LayoutField {
    /// An edit box showing one repetition of `field`.
    pub fn new(occurrence: u64, field: u64) -> LayoutField {
        LayoutField {
            object: 0,
            occurrence,
            field,
            control: 0,
            value_list: None,
            repetitions: 1,
            horizontal: false,
            scrolling: false,
            bounds: [0.0; 4],
            rotation: 0,
        }
    }
}

/// A file's schema for calculations.
#[derive(Clone, Debug)]
pub struct CalcSchema {
    pub file_name: String,
    pub locale: Locale,
    /// Whether the file holds a locale record `[2, 0d]` that does not
    /// decode, so that [`Self::locale`] is only the en-US default: the
    /// file's own language, which index language 0 keys text in, is then
    /// unknown ([`Self::file_language`]).
    pub locale_unreadable: bool,
    /// This file's authenticated account metadata, retained when its schema
    /// is imported. `None` stays unavailable; script elevation is session-local.
    pub authenticated_privileges: Option<Privileges>,
    /// Account facts for calculations owned by this file.
    pub authenticated_account: super::AccountInfo,
    /// File-local font IDs from catalog `[25, 5]`, used by stored text.
    pub font_families: BTreeMap<u64, String>,
    tables: BTreeMap<u64, TableDef>,
    occurrences: BTreeMap<u64, OccurrenceDef>,
    external: BTreeMap<u64, ExternalOccurrence>,
    /// Occurrences of [`Self::external`] whose file has not been tried yet
    /// ([`Self::is_pending`]).
    pending: BTreeSet<u64>,
    /// Tables known from the schema catalog `[3]` whose field catalog
    /// `[T, 3]` has not been read yet ([`Self::set_fields_pending`]): their
    /// occurrences wait, bound or not.
    fields_pending: BTreeSet<u64>,
    /// Layouts listed from the layout catalog's index only, whose members
    /// (objects, parts, fields) are read when first needed
    /// ([`Self::is_layout_pending`]).
    pending_layouts: BTreeSet<u32>,
    relationships: Vec<RelationshipDef>,
    /// A relationship entry failed to decode. Known paths still work,
    /// but a missing path cannot establish that the tables are unrelated.
    pub relationships_unreadable: bool,
    custom_functions: HashMap<u64, Arc<CustomFunction>>,
    layouts: Vec<LayoutEntry>,
    names: NameTable,
    /// What ExecuteSQL lists beyond the above.
    sql: SqlCatalog,
    /// The document preferences: default layout and file triggers.
    pub file_options: Option<FileOptions>,
    /// The page setup the file stores, as stored ([`crate::meta::page_format`]).
    pub page_format: Option<Vec<u8>>,
    /// Value lists in display order.
    value_lists: Vec<ValueList>,
    /// The script catalog's members in display order.
    scripts: Vec<ScriptEntry>,
    /// The names of the external data sources `[32, 5]` by their serial
    /// id, the id a step's file reference `20` stores.
    source_names: BTreeMap<u64, String>,
    /// The display order of base tables and of occurrences (raw ids);
    /// `None` for id order.
    table_order: Option<Vec<u64>>,
    occurrence_order: Option<Vec<u64>>,
    /// Related files imported under client-only ids (`import`), and the
    /// file owning each of their occurrences and base tables.
    imported: Vec<FileSchemaContext>,
    occurrence_files: HashMap<u64, usize>,
    table_files: HashMap<u64, usize>,
    /// The data source of each occurrence of another file's table that
    /// was bound to an imported table.
    data_sources: HashMap<u64, String>,
    /// The lowest client-only id handed out; `u64::MAX` before any import.
    runtime_floor: u64,
}

impl CalcSchema {
    pub fn new(file_name: impl Into<String>, locale: Locale) -> CalcSchema {
        CalcSchema {
            file_name: file_name.into(),
            locale,
            locale_unreadable: false,
            authenticated_privileges: None,
            authenticated_account: super::AccountInfo::default(),
            font_families: BTreeMap::new(),
            tables: BTreeMap::new(),
            occurrences: BTreeMap::new(),
            external: BTreeMap::new(),
            pending: BTreeSet::new(),
            fields_pending: BTreeSet::new(),
            pending_layouts: BTreeSet::new(),
            relationships: Vec::new(),
            relationships_unreadable: false,
            custom_functions: HashMap::new(),
            layouts: Vec::new(),
            names: NameTable::default(),
            sql: SqlCatalog::default(),
            file_options: None,
            page_format: None,
            value_lists: Vec::new(),
            scripts: Vec::new(),
            source_names: BTreeMap::new(),
            table_order: None,
            occurrence_order: None,
            imported: Vec::new(),
            occurrence_files: HashMap::new(),
            table_files: HashMap::new(),
            data_sources: HashMap::new(),
            runtime_floor: u64::MAX,
        }
    }

    /// The file's own language (`Locale::Type`), which an index in
    /// language 0 keys text in (query-program.md 7.2). `None` when its
    /// locale record does not decode ([`Self::locale_unreadable`]): the
    /// en-US default would key a German file's `ä` as `a`. A file with no
    /// locale record reads as en-US's English.
    pub fn file_language(&self) -> Option<u32> {
        (!self.locale_unreadable).then(|| u32::from(self.locale.language.id()))
    }

    pub fn add_table(&mut self, id: u64, name: impl Into<String>) {
        let name = name.into();
        self.tables
            .entry(id)
            .and_modify(|t| t.name.clone_from(&name))
            .or_insert_with(|| TableDef {
                id,
                name,
                comment: String::new(),
                fields: BTreeMap::new(),
            });
    }

    /// A base table's comment (`BaseTableComment`).
    pub fn set_table_comment(&mut self, table: u64, comment: impl Into<String>) {
        if let Some(t) = self.tables.get_mut(&table) {
            t.comment = comment.into();
        }
    }

    /// Forget a table's fields, to add its current definitions again.
    pub fn clear_fields(&mut self, table: u64) {
        if let Some(t) = self.tables.get_mut(&table) {
            t.fields.clear();
        }
    }

    /// A field of base table `table` (added if missing).
    pub fn add_field(&mut self, table: u64, field: FieldDef) {
        self.names.add_field(table, field.id, &field.name);
        self.names
            .set_summary_field(table, field.id, field.class == FieldClass::Summary);
        let entry = self.tables.entry(table).or_insert_with(|| TableDef {
            id: table,
            name: String::new(),
            comment: String::new(),
            fields: BTreeMap::new(),
        });
        entry.fields.insert(field.id, field);
    }

    pub fn add_occurrence(&mut self, id: u64, name: impl Into<String>, table: u64) {
        let name = name.into();
        self.names.add_occurrence(id, &name, table);
        self.occurrences
            .insert(id, OccurrenceDef { id, name, table });
    }

    /// This file names the occurrence even before the other file opens.
    /// Only binding its table makes the name available to the compiler.
    pub fn add_external_occurrence(&mut self, occurrence: ExternalOccurrence) {
        if !self.occurrences.contains_key(&occurrence.id) {
            self.names
                .add_occurrence_for_display(occurrence.id, &occurrence.name);
        }
        self.external.insert(occurrence.id, occurrence);
    }

    /// The occurrences of other files' tables.
    pub fn external_occurrences(&self) -> impl Iterator<Item = &ExternalOccurrence> {
        self.external.values()
    }

    pub fn external_occurrence(&self, id: u64) -> Option<&ExternalOccurrence> {
        self.external.get(&id)
    }

    /// Mark unresolved occurrence `id` (one of [`Self::external_occurrences`])
    /// as waiting for its file, which has not been tried yet: what reads it
    /// waits ([`crate::host::CalcNeed::Occurrence`]) rather than showing
    /// the file missing. `false` when it is not unresolved.
    pub fn set_pending(&mut self, id: u64) -> bool {
        self.external.contains_key(&id) && self.pending.insert(id)
    }

    /// Whether occurrence `id` waits: it shows a table of a file not tried
    /// yet ([`Self::set_pending`], which binding it ends), or a table whose
    /// field catalog has not been read yet ([`Self::set_fields_pending`],
    /// which binding does not end). What reads it asks for it
    /// ([`crate::host::CalcNeed::Occurrence`]) rather than reading its
    /// fields missing.
    pub fn is_pending(&self, id: u64) -> bool {
        self.pending.contains(&id)
            || self
                .occurrences
                .get(&id)
                .is_some_and(|o| self.fields_pending.contains(&o.table))
    }

    /// Mark table `table` as known from the schema catalog `[3]` with its
    /// field catalog `[T, 3]` not read yet: it lists no fields, and its
    /// occurrences wait ([`Self::is_pending`]) until a schema with its fields
    /// replaces this one. An import keeps the mark on the table's client id.
    pub fn set_fields_pending(&mut self, table: u64) {
        self.fields_pending.insert(table);
    }

    /// Whether table `table`'s field catalog has not been read yet
    /// ([`Self::set_fields_pending`]).
    pub fn are_fields_pending(&self, table: u64) -> bool {
        self.fields_pending.contains(&table)
    }

    /// Whether any occurrence waits ([`Self::is_pending`]): one of a file
    /// not tried yet, which [`Self::pending_occurrences`] lists, or one,
    /// bound or not, whose table's field catalog is not read yet, which it
    /// does not. A reader that grows the schema for what waits checks this
    /// before looking further.
    pub fn waits(&self) -> bool {
        !self.pending.is_empty()
            || (!self.fields_pending.is_empty()
                && self
                    .occurrences
                    .values()
                    .any(|o| self.fields_pending.contains(&o.table)))
    }

    /// The occurrences waiting for their files, in id order.
    pub fn pending_occurrences(&self) -> impl Iterator<Item = u64> + '_ {
        self.pending.iter().copied()
    }

    /// Mark layout `id` as listed from the layout catalog's index only: its
    /// name, kind and table occurrence are known, its objects, parts and
    /// fields come with its member, which what reads them waits for
    /// ([`crate::host::CalcNeed::Layout`]) rather than finding none.
    pub fn set_layout_pending(&mut self, id: u32) {
        self.pending_layouts.insert(id);
    }

    /// Layout `id` waits no longer although its member was not read: the
    /// host has none, so it reads as a layout with no objects rather than
    /// being asked for again.
    pub fn settle_layout(&mut self, id: u32) {
        self.pending_layouts.remove(&id);
    }

    /// Whether layout `id`'s member has not been read yet
    /// ([`Self::set_layout_pending`]).
    pub fn is_layout_pending(&self, id: u32) -> bool {
        self.pending_layouts.contains(&id)
    }

    /// The layouts waiting for their members, in id order.
    pub fn pending_layouts(&self) -> impl Iterator<Item = u32> + '_ {
        self.pending_layouts.iter().copied()
    }

    pub fn add_relationship(&mut self, relationship: RelationshipDef) {
        self.relationships.push(relationship);
    }

    /// `file`'s locale, custom functions and value lists, for a schema
    /// decoded from a file's table, field, occurrence and relationship
    /// catalogs alone (Manage Database's edited copy), which do not hold
    /// them.
    pub fn adopt_file_settings(&mut self, file: &CalcSchema) {
        self.locale = file.locale.clone();
        self.locale_unreadable = file.locale_unreadable;
        for (id, function) in &file.custom_functions {
            self.names
                .add_custom_function(*id, &function.name, function.parameters.len() as u16);
            self.custom_functions.insert(*id, Arc::clone(function));
        }
        self.value_lists.clone_from(&file.value_lists);
    }

    pub fn add_custom_function(&mut self, id: u64, function: CustomFunction) {
        self.names
            .add_custom_function(id, &function.name, function.parameters.len() as u16);
        self.custom_functions.insert(id, Arc::new(function));
    }

    pub fn add_layout(&mut self, id: u32, name: impl Into<String>, occurrence: Option<u64>) {
        self.add_layout_entry(LayoutEntry::new(id, name, occurrence));
    }

    /// Add a layout, in display order.
    pub fn add_layout_entry(&mut self, layout: LayoutEntry) {
        self.layouts.push(layout);
    }

    /// Add a value list, in display order.
    pub fn add_value_list(&mut self, list: ValueList) {
        self.value_lists.push(list);
    }

    /// The value lists in display order.
    pub fn value_lists(&self) -> &[ValueList] {
        &self.value_lists
    }

    /// The value list named `name` (case-insensitively, as FileMaker
    /// matches names).
    pub fn value_list_named(&self, name: &str) -> Option<&ValueList> {
        self.value_lists
            .iter()
            .find(|l| l.name == name)
            .or_else(|| {
                self.value_lists
                    .iter()
                    .find(|l| l.name.to_lowercase() == name.to_lowercase())
            })
    }

    /// The script catalog's members (scripts, folders, separators) in
    /// display order.
    pub fn set_scripts(&mut self, scripts: Vec<ScriptEntry>) {
        self.scripts = scripts;
    }

    pub fn scripts(&self) -> &[ScriptEntry] {
        &self.scripts
    }

    /// External data source `id` (its serial id) is named `name`.
    pub fn add_data_source(&mut self, id: u64, name: impl Into<String>) {
        self.source_names.insert(id, name.into());
    }

    /// The external data sources' names by serial id ([`Self::add_data_source`]).
    pub fn data_sources(&self) -> &BTreeMap<u64, String> {
        &self.source_names
    }

    /// The display order of base tables (`[3, 16, 1, 03]`) and of
    /// occurrences (`[3, 17, 1, 03]`).
    pub fn set_display_order(&mut self, tables: Option<Vec<u64>>, occurrences: Option<Vec<u64>>) {
        self.table_order = tables;
        self.occurrence_order = occurrences;
    }

    /// Base tables in display order.
    pub fn tables_in_order(&self) -> Vec<&TableDef> {
        ordered(&self.tables, self.table_order.as_deref())
    }

    /// This file's calculation schema with its base tables, fields and
    /// occurrences replaced by `schema`'s, in `schema`'s order: what
    /// Specify Calculation names while Manage Database edits the schema,
    /// as the draft compiles it. The other files' tables its occurrences
    /// show are kept with their fields. Functions, the locale and
    /// everything else are kept.
    pub fn with_database_schema(&self, schema: &crate::DatabaseSchema) -> CalcSchema {
        let mut out = self.clone();
        out.tables.clear();
        out.occurrences.clear();
        out.names = self.names.functions_only();
        out.table_order = Some(schema.tables.iter().map(|t| t.id).collect());
        out.occurrence_order = Some(schema.occurrences.iter().map(|o| o.id).collect());
        for table in &schema.tables {
            out.add_table(table.id, &table.name);
            out.set_table_comment(table.id, &table.comment);
            for field in &table.fields {
                let mut def = FieldDef::data(
                    field.id,
                    &field.name,
                    crate::mock_calc::value_type(field.data_type),
                );
                def.class = match field.kind {
                    crate::SchemaFieldKind::Calculation => FieldClass::Calculation,
                    crate::SchemaFieldKind::Summary => FieldClass::Summary,
                    _ => FieldClass::Data,
                };
                def.stored = !field.unstored;
                def.comment.clone_from(&field.comment);
                out.add_field(table.id, def);
            }
        }
        // An occurrence of another file's table shows that table's fields
        // as Manage Database's draft names them
        // (`FormulaSettings::add_occurrences`): bound to the table this
        // schema imported, which keeps its client-only id.
        let related = crate::calc_field::RelatedTables::from_calc_schema(self);
        for occurrence in &schema.occurrences {
            let table = occurrence
                .table_id
                .or_else(|| related.occurrences.get(&occurrence.id).copied());
            let Some(table) = table else {
                continue;
            };
            if !out.tables.contains_key(&table) {
                let Some(imported) = self.tables.get(&table) else {
                    continue;
                };
                out.add_table(table, &imported.name);
                for field in imported.fields.values() {
                    out.add_field(table, field.clone());
                }
            }
            out.add_occurrence(occurrence.id, &occurrence.name, table);
        }
        out
    }

    /// Occurrences in display order.
    pub fn occurrences_in_order(&self) -> Vec<&OccurrenceDef> {
        ordered(&self.occurrences, self.occurrence_order.as_deref())
    }

    /// The occurrence named `name` (case-insensitively).
    pub fn occurrence_named(&self, name: &str) -> Option<&OccurrenceDef> {
        self.occurrences
            .values()
            .find(|o| o.name == name)
            .or_else(|| {
                self.occurrences
                    .values()
                    .find(|o| o.name.to_lowercase() == name.to_lowercase())
            })
    }

    /// The field of `table` a found-set sort key names (`Occurrence::Field`
    /// or a bare field name), as [`super::CalcSource::found_sort`] lists
    /// it: [`super::UNRESOLVED_SORT_FIELD`] for a field of another table's
    /// occurrence or no such field. A qualifier this graph does not name
    /// (another file's occurrence of the table) reads as the table's own.
    pub fn sort_key_field(&self, table: u64, key: &str) -> u64 {
        let (qualifier, name) = match key.rsplit_once("::") {
            Some((qualifier, name)) => (Some(qualifier), name),
            None => (None, key),
        };
        qualifier
            .and_then(|q| self.occurrence_named(q))
            .map_or(true, |occurrence| occurrence.table == table)
            .then(|| self.tables.get(&table))
            .flatten()
            .and_then(|def| def.fields.values().find(|f| f.name == name))
            .map_or(super::UNRESOLVED_SORT_FIELD, |f| f.id)
    }

    pub fn names(&self) -> &NameTable {
        &self.names
    }

    /// The names text is compiled against (`Evaluate`, a calculation's
    /// text), for a host whose engine lacks some built-in functions
    /// ([`crate::host::device::withhold_server_lacks`]).
    pub fn names_mut(&mut self) -> &mut NameTable {
        &mut self.names
    }

    pub fn tables(&self) -> impl Iterator<Item = &TableDef> {
        self.tables.values()
    }

    pub fn table(&self, id: u64) -> Option<&TableDef> {
        self.tables.get(&id)
    }

    pub fn occurrences(&self) -> impl Iterator<Item = &OccurrenceDef> {
        self.occurrences.values()
    }

    pub fn occurrence(&self, id: u64) -> Option<&OccurrenceDef> {
        self.occurrences.get(&id)
    }

    /// The base table an occurrence shows.
    pub fn table_of(&self, occurrence: u64) -> Option<&TableDef> {
        self.tables.get(&self.occurrences.get(&occurrence)?.table)
    }

    /// `field` of the table `occurrence` shows.
    pub fn field(&self, occurrence: u64, field: u64) -> Option<&FieldDef> {
        self.table_of(occurrence)?.fields.get(&field)
    }

    pub fn relationships(&self) -> &[RelationshipDef] {
        &self.relationships
    }

    pub fn custom_function(&self, id: u64) -> Option<Arc<CustomFunction>> {
        self.custom_functions.get(&id).cloned()
    }

    pub fn custom_functions(&self) -> impl Iterator<Item = &CustomFunction> {
        self.custom_functions.values().map(Arc::as_ref)
    }

    /// Whether value list `id`'s items may be read: not when the custom set
    /// of the account the owning file was opened with gives the list no
    /// access (session-identity.md 2.2). A related file's list is judged by
    /// that file's account under its own id. `ValueListItems`, layout
    /// controls, sorts by the list and ExecuteSQL then read no items; its
    /// name and id stay.
    pub fn shows_value_list(&self, id: u64) -> bool {
        let (account, id) = match self.value_list_context(id) {
            Some(file) => (&file.account_info, file.file_id(id)),
            None => (&self.authenticated_account, id),
        };
        account
            .set_access
            .as_ref()
            .is_none_or(|access| access.shows_value_list(id))
    }

    /// Drop the fields and objects of the layouts the authenticated
    /// account's custom set gives no access (session-identity.md 2.2), so
    /// that `FieldNames`, `FieldBounds`, `LayoutObjectNames`,
    /// `GetLayoutObjectAttribute` and the like read nothing in them. Their
    /// ids, names and occurrences stay, as the file's layout list.
    pub fn withhold_hidden_layouts(&mut self) {
        let Some(access) = self.authenticated_account.set_access.as_ref() else {
            return;
        };
        for layout in &mut self.layouts {
            if layout.kind == LayoutKind::Layout && !access.shows_layout(u64::from(layout.id)) {
                layout.fields.clear();
                layout.layout = None;
            }
        }
    }

    /// Every layout catalog member in display order, folders included.
    pub fn layouts(&self) -> &[LayoutEntry] {
        &self.layouts
    }

    /// The layouts of the list in display order: no folders or folder
    /// ends (`LayoutNames`, `Get ( LayoutCount )`).
    pub fn listed_layouts(&self) -> impl Iterator<Item = &LayoutEntry> {
        self.layouts.iter().filter(|l| l.listed())
    }

    /// The listed layout named `name` (case-insensitively).
    pub fn layout_named(&self, name: &str) -> Option<&LayoutEntry> {
        let lower = name.to_lowercase();
        self.listed_layouts().find(|l| l.name == name).or_else(|| {
            self.listed_layouts()
                .find(|l| l.name.to_lowercase() == lower)
        })
    }

    /// The catalog ExecuteSQL reads (system tables, value lists, options
    /// of calculations and indexes).
    pub fn sql(&self) -> &SqlCatalog {
        &self.sql
    }

    pub fn set_sql(&mut self, sql: SqlCatalog) {
        self.sql = sql;
    }

    /// The layout's parent record, except when its path to `related`
    /// passes through a displayed portal row. Pin that intermediate hop
    /// to the row. A reference to the portal occurrence itself retains the
    /// full parent-related set for aggregate/GetNthRecord semantics.
    pub fn relationship_origin(&self, context: &Context, related: u64) -> Option<(u64, u64)> {
        let parent = context.occurrence.zip(context.record)?;
        if let Some(portal) = context.portal {
            if self.path_through_portal(parent.0, portal.0, related) {
                return Some(portal);
            }
        }
        Some(parent)
    }

    /// Is the portal occurrence an intermediate stop on the path from
    /// the parent to the requested occurrence? A portal on another branch
    /// of the graph cannot select a record on this path.
    pub fn path_through_portal(&self, parent: u64, portal: u64, related: u64) -> bool {
        portal != related
            && self
                .path(parent, related)
                .is_some_and(|path| path.iter().any(|hop| hop.to == portal))
    }

    /// The relationship path from `from` to `to`, shortest first. `None`
    /// when the occurrences are not related; an empty path from an
    /// occurrence to itself.
    pub fn path(&self, from: u64, to: u64) -> Option<Vec<Hop>> {
        self.path_for(from, to, false)
    }

    /// The predicates that select related records for an ordinary read.
    /// Keep the full [stored path](Self::path) for metadata, creation
    /// and write planning, where each reader must qualify separately.
    pub fn related_read_path(&self, from: u64, to: u64) -> Option<Vec<Hop>> {
        self.path_for(from, to, true)
    }

    /// Whether an ordinary read from `from` relates `to`'s records over
    /// one relationship by its first equality alone
    /// ([#1438](https://github.com/OpenMaker-Dev/openmaker/issues/1438)).
    /// A write that saves a value read over that relationship may select
    /// it the same way only where this holds, so that the saved value is
    /// the one later reads return. Other shapes, such as the relationship
    /// stored from `to` to `from`, are unmeasured and keep both equalities
    /// ([#1444](https://github.com/OpenMaker-Dev/openmaker/issues/1444)).
    pub(crate) fn reads_by_first_key_only(&self, from: u64, to: u64) -> bool {
        let predicates = |read| match self.path_for(from, to, read).as_deref() {
            Some([hop]) => hop.predicates.len(),
            _ => 0,
        };
        predicates(true) == 1 && predicates(false) == 2
    }

    /// Whether the one relationship between `from` and `to`, however it
    /// is stored, has the trial's shape read from `from`
    /// ([`Self::global_second_key`]), with any options on the first key.
    /// Ordinary reads shorten only the measured part of it
    /// ([`Self::reads_by_first_key_only`]); a write may not save a value
    /// read over the rest until FileMaker is measured
    /// ([#1444](https://github.com/OpenMaker-Dev/openmaker/issues/1444)).
    pub(crate) fn has_global_second_key(&self, from: u64, to: u64) -> bool {
        match self.path(from, to).as_deref() {
            Some([hop]) => {
                !hop.sorted()
                    && self
                        .global_second_key(hop.from, hop.to, &hop.predicates)
                        .is_some()
            }
            _ => false,
        }
    }

    /// In the unsorted local trial Pro still returned the related
    /// Number with an empty calculation or global (file-metadata.md
    /// 4.3). Limit that inference to the measured pair of equalities,
    /// read from the relationship's left side.
    fn reads_by_first_key(&self, relationship: &RelationshipDef) -> bool {
        relationship.sort_right.is_none()
            && self
                .global_second_key(
                    relationship.left,
                    relationship.right,
                    &relationship.predicates,
                )
                .is_some_and(|first| {
                    first.options
                        & !(crate::rules::INDEX_OPTIONS | crate::rules::BOOKKEEPING_OPTIONS)
                        == 0
                })
    }

    /// The trial's pair of equalities read from `from` to `to`: a stored
    /// Text data key, then a stored Text calculation compared with a
    /// related global Text constant, between two tables of this file.
    /// The first key's definition, whose options the caller checks.
    fn global_second_key(
        &self,
        from: u64,
        to: u64,
        predicates: &[JoinPredicate],
    ) -> Option<&FieldDef> {
        let [first, second] = predicates else {
            return None;
        };
        let (from, to) = (self.table_of(from)?, self.table_of(to)?);
        let text = |field: &FieldDef| {
            field.value_type == ValueType::Text
                && field.stored
                && !field.global
                && field.repetitions == 1
        };
        let shape = first.op == JoinOp::Equal
            && second.op == JoinOp::Equal
            && from.id != to.id
            && self.table_context(from.id).is_none()
            && self.table_context(to.id).is_none()
            && to
                .fields
                .get(&first.right)
                .is_some_and(|f| text(f) && f.class == FieldClass::Data)
            && from.fields.get(&second.left).is_some_and(|f| {
                text(f)
                    && f.class == FieldClass::Calculation
                    && f.formula.is_some()
                    && f.options == 0x8000_0000
            })
            && to
                .fields
                .get(&second.right)
                .is_some_and(FieldDef::is_constant_text_global);
        from.fields
            .get(&first.left)
            .filter(|f| shape && text(f) && f.class == FieldClass::Data)
    }

    fn path_for(&self, from: u64, to: u64, read: bool) -> Option<Vec<Hop>> {
        let mut previous: HashMap<u64, Hop> = HashMap::new();
        let mut queue = VecDeque::from([from]);
        while let Some(at) = queue.pop_front() {
            if at == to {
                let mut path = Vec::new();
                let mut node = to;
                while node != from {
                    let hop = previous.remove(&node)?;
                    node = hop.from;
                    path.push(hop);
                }
                path.reverse();
                return Some(path);
            }
            for r in &self.relationships {
                let hop = if r.left == at {
                    Hop {
                        from: at,
                        to: r.right,
                        // Only a direct left-to-right read was measured.
                        predicates: if read
                            && at == from
                            && r.right == to
                            && self.reads_by_first_key(r)
                        {
                            r.predicates[..1].to_vec()
                        } else {
                            r.predicates.clone()
                        },
                        sort: r.sort_right.clone(),
                    }
                } else if r.right == at {
                    Hop {
                        from: at,
                        to: r.left,
                        predicates: r
                            .predicates
                            .iter()
                            .map(|p| JoinPredicate {
                                op: p.op.reversed(),
                                left: p.right,
                                right: p.left,
                            })
                            .collect(),
                        sort: r.sort_left.clone(),
                    }
                } else {
                    continue;
                };
                if hop.to != from && !previous.contains_key(&hop.to) {
                    queue.push_back(hop.to);
                    previous.insert(hop.to, hop);
                }
            }
        }
        None
    }
}

/// `map`'s values in `order` (raw ids), the rest after them in id order.
fn ordered<'a, T>(map: &'a BTreeMap<u64, T>, order: Option<&[u64]>) -> Vec<&'a T> {
    let mut items: Vec<(u64, &T)> = map.iter().map(|(id, item)| (*id, item)).collect();
    if let Some(order) = order {
        items.sort_by_key(|(id, _)| {
            (
                order.iter().position(|o| o == id).unwrap_or(usize::MAX),
                *id,
            )
        });
    }
    items.into_iter().map(|(_, item)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_keys_of_another_table_stay_unresolved() {
        let mut schema = CalcSchema::new("f", Locale::en_us());
        schema.add_table(10, "Rows");
        schema.add_table(20, "Other");
        schema.add_occurrence(1, "Rows", 10);
        schema.add_occurrence(2, "Rows Again", 10);
        schema.add_occurrence(3, "Other", 20);
        schema.add_field(10, FieldDef::data(4, "Region", ValueType::Text));
        schema.add_field(20, FieldDef::data(4, "Region", ValueType::Text));
        let key = |name| schema.sort_key_field(10, name);
        assert_eq!(key("Region"), 4);
        assert_eq!(key("Rows Again::Region"), 4);
        // Another file's name for the table is still the table's own field.
        assert_eq!(key("Remote Rows::Region"), 4);
        // Never the same-named field of the sorted table.
        assert_eq!(key("Other::Region"), super::super::UNRESOLVED_SORT_FIELD);
        assert_eq!(key("Missing"), super::super::UNRESOLVED_SORT_FIELD);
    }

    #[test]
    fn paths_follow_relationships_both_ways() {
        let mut schema = CalcSchema::new("f", Locale::en_us());
        for (id, table) in [(1, 10), (2, 20), (3, 30)] {
            schema.add_occurrence(id, format!("O{id}"), table);
        }
        let sorted = SortSpec {
            keep_sorted: true,
            blanks_last: false,
            fields: Vec::new(),
        };
        schema.add_relationship(RelationshipDef {
            sort_right: Some(sorted),
            ..RelationshipDef::new(
                1,
                1,
                2,
                vec![JoinPredicate {
                    op: JoinOp::Less,
                    left: 5,
                    right: 6,
                }],
            )
        });
        schema.add_relationship(RelationshipDef::new(
            2,
            3,
            2,
            vec![JoinPredicate {
                op: JoinOp::Equal,
                left: 7,
                right: 8,
            }],
        ));
        let path = schema.path(1, 3).unwrap();
        assert_eq!(path.len(), 2);
        assert_eq!((path[0].from, path[0].to, path[0].sorted()), (1, 2, true));
        assert!(!path[1].sorted());
        assert_eq!(
            path[1].predicates,
            [JoinPredicate {
                op: JoinOp::Equal,
                left: 8,
                right: 7
            }]
        );
        let back = schema.path(2, 1).unwrap();
        assert_eq!(back[0].predicates[0].op, JoinOp::Greater);
        assert!(schema.path(1, 4).is_none());
        assert_eq!(schema.path(1, 1), Some(vec![]));
    }
}
