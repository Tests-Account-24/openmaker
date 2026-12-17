//! Name resolution: formulas store fields, table occurrences, custom
//! functions and plug-in functions by id, and show them by their current
//! names (calc-encoding.md 4.2). Callers plug in a file's catalogs.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use crate::operand::PluginFunctionId;

/// A file's names as the tokenizer, compiler and printer need them. Every
/// lookup by name compares case-insensitively, as FileMaker does. The
/// defaults know no names.
pub trait Names {
    /// The name of table occurrence `occurrence`.
    fn occurrence_name(&self, _occurrence: u64) -> Option<&str> {
        None
    }
    fn find_occurrence(&self, _name: &str) -> Option<u64> {
        None
    }
    /// The name of `field` of the base table shown by `occurrence`.
    fn field_name(&self, _occurrence: u64, _field: u64) -> Option<&str> {
        None
    }
    fn find_field(&self, _occurrence: u64, _name: &str) -> Option<u64> {
        None
    }
    /// Whether `field` is a summary field, which `GetSummary` requires
    /// (error 1216 otherwise); `None` when unknown, which skips the check.
    fn is_summary_field(&self, _occurrence: u64, _field: u64) -> Option<bool> {
        None
    }
    /// A custom function (`16/5/<id>`); its argument counts are its
    /// parameter count.
    fn custom_function(&self, _id: u64) -> Option<Function<'_>> {
        None
    }
    fn find_custom_function(&self, _name: &str) -> Option<u64> {
        None
    }
    /// Whether two custom functions share `name`, which then finds neither
    /// ([`NameTable`]): a formula naming it is refused, not read as a field
    /// or another function of that name.
    fn custom_function_shared(&self, _name: &str) -> bool {
        false
    }
    /// An installed plug-in's function. FileMaker's built-in Design and
    /// mobile functions come from the catalog and need no entry here.
    fn plugin_function(&self, _id: PluginFunctionId) -> Option<Function<'_>> {
        None
    }
    fn find_plugin_function(&self, _name: &str) -> Option<PluginFunctionId> {
        None
    }
    /// Whether FileMaker's built-in function `id` (a Design or mobile
    /// function of the catalog) is one the compiling engine has: one it
    /// lacks is an unknown name there, error 1208 wherever the formula
    /// names it, as FileMaker Server's engine fails the location functions
    /// (calc-functions.md, s48). Every one by default.
    fn builtin_known(&self, _id: PluginFunctionId) -> bool {
        true
    }
}

/// A function the file defines or a plug-in provides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Function<'a> {
    pub name: &'a str,
    pub min_args: u16,
    /// `None` when unlimited.
    pub max_args: Option<u16>,
}

/// No names: formulas that reference nothing a file defines.
pub struct NoNames;

impl Names for NoNames {}

fn fold(name: &str) -> String {
    name.to_lowercase()
}

/// An in-memory [`Names`] filled from a file's catalogs. A name that two
/// occurrences, two fields of one table or two custom functions share
/// finds neither, so a formula naming it is refused as naming something
/// missing rather than given one of them (or, for two custom functions,
/// the field or other function of that name): printed with the names, a
/// stored formula would otherwise compile back to another reference than
/// it holds. FileMaker keeps these names unique in a file; only a damaged
/// or crafted file has such a pair. Of two plug-in functions with one name
/// the first wins.
#[derive(Clone, Debug, Default)]
pub struct NameTable {
    /// Each occurrence's name and base table; no table for one whose
    /// table is not known here ([`Self::add_occurrence_without_table`]).
    occurrences: HashMap<u64, (String, Option<u64>)>,
    /// By folded name: the one entry with it, `None` when shared.
    occurrence_names: HashMap<String, Option<u64>>,
    fields: HashMap<(u64, u64), String>,
    /// Field kinds where known: true for summary fields.
    summary: HashMap<(u64, u64), bool>,
    field_names: HashMap<(u64, String), Option<u64>>,
    custom_functions: HashMap<u64, (String, u16)>,
    custom_function_names: HashMap<String, Option<u64>>,
    plugins: HashMap<PluginFunctionId, (String, u16, Option<u16>)>,
    plugin_names: HashMap<String, PluginFunctionId>,
    /// Built-in functions the engine these names are for lacks
    /// ([`Names::builtin_known`]).
    withheld: HashSet<PluginFunctionId>,
}

/// List `id` under `name`; a name another id has is shared by both.
fn list<K: Eq + Hash>(names: &mut HashMap<K, Option<u64>>, name: K, id: u64) {
    names
        .entry(name)
        .and_modify(|listed| {
            if *listed != Some(id) {
                *listed = None;
            }
        })
        .or_insert(Some(id));
}

impl NameTable {
    /// A table occurrence showing base table `table`.
    pub fn add_occurrence(&mut self, id: u64, name: &str, table: u64) {
        self.occurrences.insert(id, (name.to_owned(), Some(table)));
        list(&mut self.occurrence_names, fold(name), id);
    }

    /// An occurrence whose base table is not known here, such as one of
    /// another file's table when that file's schema was not read: it shows
    /// its name and its name finds it, but no field resolves in it.
    pub fn add_occurrence_without_table(&mut self, id: u64, name: &str) {
        self.add_occurrence_for_display(id, name);
        list(&mut self.occurrence_names, fold(name), id);
    }

    /// Print a stored occurrence id while its table is unavailable.
    /// Neither the occurrence nor its fields can be looked up by name.
    pub fn add_occurrence_for_display(&mut self, id: u64, name: &str) {
        self.occurrences.insert(id, (name.to_owned(), None));
    }

    /// Another file's occurrence `name` of base table `table`: fields
    /// resolve in it and it shows its name, but no name finds it.
    pub fn add_foreign_occurrence(&mut self, id: u64, name: &str, table: u64) {
        self.occurrences.insert(id, (name.to_owned(), Some(table)));
    }

    /// A field of base table `table`.
    pub fn add_field(&mut self, table: u64, id: u64, name: &str) {
        self.fields.insert((table, id), name.to_owned());
        list(&mut self.field_names, (table, fold(name)), id);
    }

    /// Record whether a field of base table `table` is a summary field.
    pub fn set_summary_field(&mut self, table: u64, id: u64, summary: bool) {
        self.summary.insert((table, id), summary);
    }

    pub fn add_custom_function(&mut self, id: u64, name: &str, parameters: u16) {
        self.custom_functions
            .insert(id, (name.to_owned(), parameters));
        list(&mut self.custom_function_names, fold(name), id);
    }

    pub fn add_plugin_function(
        &mut self,
        id: PluginFunctionId,
        name: &str,
        min_args: u16,
        max_args: Option<u16>,
    ) {
        self.plugins
            .insert(id, (name.to_owned(), min_args, max_args));
        self.plugin_names.entry(fold(name)).or_insert(id);
    }

    /// Built-in function `id` is not the engine's: formulas compiled
    /// against these names fail its name ([`Names::builtin_known`]).
    pub fn withhold_builtin(&mut self, id: PluginFunctionId) {
        self.withheld.insert(id);
    }

    fn table(&self, occurrence: u64) -> Option<u64> {
        self.occurrences.get(&occurrence).and_then(|(_, t)| *t)
    }

    /// The custom and plug-in functions alone, without occurrences and
    /// fields: for compiling against a schema being edited.
    pub fn functions_only(&self) -> NameTable {
        NameTable {
            custom_functions: self.custom_functions.clone(),
            custom_function_names: self.custom_function_names.clone(),
            plugins: self.plugins.clone(),
            plugin_names: self.plugin_names.clone(),
            withheld: self.withheld.clone(),
            ..NameTable::default()
        }
    }
}

impl Names for NameTable {
    fn occurrence_name(&self, occurrence: u64) -> Option<&str> {
        self.occurrences.get(&occurrence).map(|(n, _)| n.as_str())
    }
    fn find_occurrence(&self, name: &str) -> Option<u64> {
        self.occurrence_names.get(&fold(name)).copied().flatten()
    }
    fn field_name(&self, occurrence: u64, field: u64) -> Option<&str> {
        let table = self.table(occurrence)?;
        self.fields.get(&(table, field)).map(String::as_str)
    }
    fn find_field(&self, occurrence: u64, name: &str) -> Option<u64> {
        let table = self.table(occurrence)?;
        self.field_names
            .get(&(table, fold(name)))
            .copied()
            .flatten()
    }
    fn is_summary_field(&self, occurrence: u64, field: u64) -> Option<bool> {
        let table = self.table(occurrence)?;
        self.summary.get(&(table, field)).copied()
    }
    fn custom_function(&self, id: u64) -> Option<Function<'_>> {
        self.custom_functions.get(&id).map(|(name, n)| Function {
            name,
            min_args: *n,
            max_args: Some(*n),
        })
    }
    fn find_custom_function(&self, name: &str) -> Option<u64> {
        self.custom_function_names
            .get(&fold(name))
            .copied()
            .flatten()
    }
    fn custom_function_shared(&self, name: &str) -> bool {
        self.custom_function_names.get(&fold(name)) == Some(&None)
    }
    fn plugin_function(&self, id: PluginFunctionId) -> Option<Function<'_>> {
        self.plugins.get(&id).map(|(name, min, max)| Function {
            name,
            min_args: *min,
            max_args: *max,
        })
    }
    fn find_plugin_function(&self, name: &str) -> Option<PluginFunctionId> {
        self.plugin_names.get(&fold(name)).copied()
    }
    fn builtin_known(&self, id: PluginFunctionId) -> bool {
        !self.withheld.contains(&id)
    }
}
