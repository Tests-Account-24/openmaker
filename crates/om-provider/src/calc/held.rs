//! A transaction's held edits in the calculations a window reads
//! (script-runtime.md 13.10,
//! [#1889](https://github.com/OpenMaker-Dev/openmaker/issues/1889),
//! [#2015](https://github.com/OpenMaker-Dev/openmaker/issues/2015)): the
//! held cells of each record it edited over the host's values of the
//! record ([`apply`]). The calculation data a window asks for has them in
//! its answer (`NativeProvider::overlay_held_edits`), and a record page
//! computes its unstored calculations and summaries over them
//! ([`HeldSource`]). Pages also read records
//! [created in the transaction](https://github.com/OpenMaker-Dev/openmaker/issues/2376)
//! from the transaction itself, including their relationship keys.
//! Finds and related sets from saved records stay the host's.

use std::cell::{RefCell, RefMut};
use std::collections::BTreeMap;
use std::sync::Arc;

use om_data::calc::eval::{Pending, StoredContainer};
use om_data::calc::{CalcError, Ctx, Date, Value};
use om_data::containers::MemberInfo;
use om_data::host::{stored_value, CalcSchema, CalcSource, FieldClass, RecordValues, ScanRows};
use om_hbam::RidList;

use super::{cell_key, RecordCache, SessionInfo};
use crate::transaction::{HeldEdits, HeldIds};
use crate::NativeProvider;

/// `held`'s cells of record `key` over its values `row`, in the formats
/// of the file holding its table (a related file's its own). Global
/// fields, summaries and unstored calculations hold nothing.
pub(super) fn apply(
    held: &HeldEdits<'_>,
    schema: &CalcSchema,
    key: (u64, u64),
    row: &mut Arc<RecordValues>,
    today: Date,
) {
    let mut edits = held.of(key).peekable();
    if edits.peek().is_none() {
        return;
    }
    let Some(def) = schema.table(key.0) else {
        return;
    };
    let file = schema.table_context(key.0);
    let cx = Ctx::new(file.map_or(&schema.locale, |file| &file.locale), today);
    let values = Arc::make_mut(row);
    for cells in edits {
        for field in def.fields.values() {
            if field.global || field.class == FieldClass::Summary || field.is_unstored_calculation()
            {
                continue;
            }
            for rep in 1..=field.repetitions {
                let Some(cell) = cell_key(field.id, rep) else {
                    continue;
                };
                match cells.text(cell) {
                    Ok(Some(text)) => {
                        values.set(field.id, rep, stored_value(&text, field.value_type, &cx))
                    }
                    Ok(None) => {}
                    Err(_) => {
                        // A failed read must not expose the saved value.
                        Arc::make_mut(values.unavailable_fields.get_or_insert_with(Arc::default))
                            .insert(field.id);
                    }
                }
            }
        }
    }
}

/// SQL intersects index candidates with this list, so a deletion
/// excludes the record from both scans and indexed queries. A previous
/// page may already have applied the changes to this table.
pub(super) fn overlay_ids(ids: &mut Arc<[u64]>, changes: &HeldIds) {
    if changes
        .deleted
        .iter()
        .any(|id| ids.binary_search(&id).is_ok())
    {
        *ids = ids
            .iter()
            .copied()
            .filter(|id| !changes.deleted.contains(*id))
            .collect();
    }
    include_ids(ids, changes.created.iter());
}

/// Keep the id order of the host's record and index lists. Reuse a
/// page's shared list when it already includes all the new records.
fn include_ids(found: &mut Arc<[u64]>, extra: impl Iterator<Item = u64>) {
    let mut ids: Vec<_> = extra
        .filter(|id| found.binary_search(id).is_err())
        .collect();
    if !ids.is_empty() {
        ids.extend(found.iter().copied());
        ids.sort_unstable();
        ids.dedup();
        *found = ids.into();
    }
}

/// The index lists records under their saved values. Include records
/// edited in this field and new records so SQL can recheck their staged
/// values. A missing index still calls for a scan.
pub(super) fn include_edited(
    held: &HeldEdits<'_>,
    schema: &CalcSchema,
    table: u64,
    field: u64,
    created: &RidList,
    found: &mut Option<Arc<[u64]>>,
) {
    let Some(found) = found else {
        return;
    };
    let reps = schema
        .table(table)
        .and_then(|def| def.fields.get(&field))
        .map_or(1, |def| def.repetitions);
    let cells: Vec<u64> = (1..=reps).filter_map(|rep| cell_key(field, rep)).collect();
    let edits = held.editing(table, &cells);
    include_ids(found, edits.chain(created.iter()));
}

/// A record page reads edits over saved values ([`apply`]) and new
/// records directly from the transaction, once per page. Each table
/// the page queries gets its own adjusted record list.
/// An index lookup includes both kinds of record for SQL to recheck.
/// Only new records have no saved match keys. Scan their relationships
/// here, as the window's CachedSource does, so the host's working set
/// never caches a match that depends on the transaction.
pub(super) struct HeldSource<'a> {
    provider: &'a NativeProvider,
    changes: RefCell<BTreeMap<u64, HeldIds>>,
    tables: RefCell<BTreeMap<u64, Arc<[u64]>>>,
    inner: &'a dyn CalcSource,
    held: HeldEdits<'a>,
    schema: &'a CalcSchema,
    session: &'a SessionInfo,
    today: Date,
    rows: RefCell<RecordCache>,
}

impl<'a> HeldSource<'a> {
    pub(super) fn for_page(
        inner: &'a dyn CalcSource,
        provider: &'a NativeProvider,
        schema: &'a CalcSchema,
        session: &'a SessionInfo,
        today: Date,
    ) -> Option<Self> {
        if !provider.has_held_records() {
            return None;
        }
        Some(Self {
            inner,
            provider,
            changes: RefCell::default(),
            tables: RefCell::default(),
            held: provider.held_edits(),
            schema,
            session,
            today,
            rows: RefCell::default(),
        })
    }

    fn changes(&self, table: u64) -> RefMut<'_, HeldIds> {
        RefMut::map(self.changes.borrow_mut(), |tables| {
            tables
                .entry(table)
                .or_insert_with(|| self.provider.held_ids(table))
        })
    }

    fn created(&self, table: u64, record: u64) -> bool {
        self.changes(table).created.contains(record)
    }

    fn new_source(&self, schema: &CalcSchema, from: u64, record: u64) -> bool {
        schema
            .table_of(from)
            .is_some_and(|table| self.created(table.id, record))
    }
}

impl CalcSource for HeldSource<'_> {
    fn record(&self, table: u64, record: u64) -> Result<Option<Arc<RecordValues>>, CalcError> {
        let key = (table, record);
        if let Some(row) = self.rows.borrow().get(&key) {
            return Ok(row.clone());
        }
        let row = if self.created(table, record) {
            self.provider
                .held_new_values(self.schema, table, record, self.today)
        } else if self.held.of(key).next().is_some() {
            let mut row = self.inner.record(table, record)?;
            if let Some(values) = &mut row {
                apply(&self.held, self.schema, key, values, self.today);
            }
            row
        } else {
            return self.inner.record(table, record);
        };
        self.rows.borrow_mut().insert(key, row.clone());
        Ok(row)
    }

    fn records(&self, table: u64) -> Result<Arc<[u64]>, CalcError> {
        if let Some(ids) = self.tables.borrow().get(&table) {
            return Ok(Arc::clone(ids));
        }
        let mut ids = self.inner.records(table)?;
        overlay_ids(&mut ids, &self.changes(table));
        self.tables.borrow_mut().insert(table, Arc::clone(&ids));
        Ok(ids)
    }

    fn globals(&self, table: u64) -> Result<Arc<RecordValues>, CalcError> {
        self.inner.globals(table)
    }

    fn found_set(&self, occurrence: u64, table: u64) -> Result<Arc<[u64]>, CalcError> {
        self.inner.found_set(occurrence, table)
    }

    fn found_sort(&self, occurrence: u64) -> Option<Arc<[u64]>> {
        self.inner.found_sort(occurrence)
    }

    fn prefetch_records(&self, table: u64, records: &[u64]) {
        let _ = self.prefetch(table, records);
    }

    fn unavailable_read(&self, table: u64, record: u64, field: u64) {
        self.inner.unavailable_read(table, record, field);
    }

    fn scan_rows(&self, table: u64, fields: &[u64]) -> Option<ScanRows> {
        self.inner.scan_rows(table, fields)
    }

    fn may_scan_table(&self, table: u64) -> Result<(), CalcError> {
        self.inner.may_scan_table(table)
    }

    fn scan_keep_budget(&self) -> usize {
        self.inner.scan_keep_budget()
    }

    fn keep_scan_rows(&self, table: u64, fields: &[u64], rows: ScanRows, bytes: usize) {
        self.inner.keep_scan_rows(table, fields, rows, bytes);
    }

    fn related(
        &self,
        schema: &CalcSchema,
        from: u64,
        record: u64,
        to: u64,
        cx: &Ctx,
    ) -> Result<Arc<[u64]>, CalcError> {
        if self.new_source(schema, from, record) {
            return om_data::host::related_by_scan(self, schema, from, record, to, cx);
        }
        self.inner.related(schema, from, record, to, cx)
    }

    fn related_first(
        &self,
        schema: &CalcSchema,
        from: u64,
        record: u64,
        to: u64,
        cx: &Ctx,
    ) -> Result<Option<u64>, CalcError> {
        if !self.new_source(schema, from, record) {
            return self.inner.related_first(schema, from, record, to, cx);
        }
        if let Some([hop]) = schema.related_read_path(from, to).as_deref() {
            if hop.sort.is_none() {
                return om_data::host::scan_hop_first(self, schema, hop, &[record], cx);
            }
        }
        Ok(self.related(schema, from, record, to, cx)?.first().copied())
    }

    fn source_match_values(
        &self,
        schema: &CalcSchema,
        occurrence: u64,
        record: u64,
        field: u64,
        cx: &Ctx,
    ) -> Result<Vec<Value>, CalcError> {
        om_data::host::source_match_values(
            self,
            schema,
            occurrence,
            record,
            field,
            cx,
            Some(self.session),
        )
    }

    fn has_record(&self, table: u64, record: u64) -> bool {
        self.created(table, record) || self.inner.has_record(table, record)
    }

    fn prefetch(&self, table: u64, ids: &[u64]) -> Result<(), CalcError> {
        let changes = self.changes(table);
        if changes.created.is_empty() {
            return self.inner.prefetch(table, ids);
        }
        let stored: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| !changes.created.contains(*id))
            .collect();
        self.inner.prefetch(table, &stored)
    }

    fn lookup(&self, table: u64, field: u64, text: &str) -> Result<Option<Arc<[u64]>>, CalcError> {
        let mut found = self.inner.lookup(table, field, text)?;
        include_edited(
            &self.held,
            self.schema,
            table,
            field,
            &self.changes(table).created,
            &mut found,
        );
        Ok(found)
    }

    fn interrupted(&self) -> bool {
        self.inner.interrupted()
    }

    fn library_member(
        &self,
        table: u64,
        member: &[u8],
    ) -> Result<Option<Arc<MemberInfo>>, CalcError> {
        self.inner.library_member(table, member)
    }

    fn library_data(
        &self,
        table: u64,
        member: &[u8],
    ) -> Result<Option<Arc<StoredContainer>>, CalcError> {
        self.inner.library_data(table, member)
    }

    fn pending(&self) -> Pending {
        self.inner.pending()
    }

    fn need_occurrence(&self, occurrence: u64) {
        self.inner.need_occurrence(occurrence);
    }

    fn need_layout(&self, layout: u32) {
        self.inner.need_layout(layout);
    }

    fn missing_in_schema(&self, occurrence: u64, error: CalcError) {
        self.inner.missing_in_schema(occurrence, error);
    }
}
