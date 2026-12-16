//! A transaction's held edits in the calculations a window reads
//! (script-runtime.md 13.10,
//! [#1889](https://github.com/OpenMaker-Dev/openmaker/issues/1889),
//! [#2015](https://github.com/OpenMaker-Dev/openmaker/issues/2015)): the
//! held cells of each record it edited over the host's values of the
//! record ([`apply`]). The calculation data a window asks for has them in
//! its answer (`NativeProvider::overlay_held_edits`), and a record page
//! computes its unstored calculations and summaries over them
//! ([`HeldSource`]), so that the page shows what the script's own reads
//! give. Related sets and finds stay the host's, and the working set of
//! the host's records never takes the held cells.

use std::cell::RefCell;
use std::sync::Arc;

use om_data::calc::eval::{Pending, StoredContainer};
use om_data::calc::{CalcError, Ctx, Date, Value};
use om_data::containers::MemberInfo;
use om_data::host::{stored_value, CalcSchema, CalcSource, FieldClass, RecordValues, ScanRows};

use super::{cell_key, RecordCache};
use crate::transaction::HeldEdits;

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
                let Some(held) = cell_key(field.id, rep).and_then(|key| cells.get(&key)) else {
                    continue;
                };
                let text = held.as_deref().unwrap_or_default();
                values.set(field.id, rep, stored_value(text, field.value_type, &cx));
            }
        }
    }
}

/// The index lists records under their saved values. Include records
/// edited in this field so SQL can recheck the candidates against their
/// staged values, both on a record page and in a script. A missing index
/// still calls for a scan, even when the transaction has edits.
pub(super) fn include_edited(
    held: &HeldEdits<'_>,
    schema: &CalcSchema,
    table: u64,
    field: u64,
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
    let mut ids: Vec<u64> = held.editing(table, &cells).collect();
    if !ids.is_empty() {
        ids.extend(found.iter().copied());
        ids.sort_unstable();
        ids.dedup();
        *found = ids.into();
    }
}

/// A record page's source with the held edits over it: a record they
/// edit reads its held cells ([`apply`]), once per page, and an index
/// read ([`CalcSource::lookup`]) adds the records whose field they edit.
/// Every other read is `inner`'s, related sets and their match keys
/// included, as in the calculation data a window asks for. `inner` keeps
/// only the host's values, so what it read stays valid for the working
/// set.
pub(super) struct HeldSource<'a> {
    inner: &'a dyn CalcSource,
    held: HeldEdits<'a>,
    schema: &'a CalcSchema,
    today: Date,
    rows: RefCell<RecordCache>,
}

impl<'a> HeldSource<'a> {
    pub(super) fn new(
        inner: &'a dyn CalcSource,
        held: HeldEdits<'a>,
        schema: &'a CalcSchema,
        today: Date,
    ) -> Self {
        HeldSource {
            inner,
            held,
            schema,
            today,
            rows: RefCell::default(),
        }
    }
}

impl CalcSource for HeldSource<'_> {
    fn record(&self, table: u64, record: u64) -> Result<Option<Arc<RecordValues>>, CalcError> {
        let key = (table, record);
        if self.held.of(key).next().is_none() {
            return self.inner.record(table, record);
        }
        if let Some(row) = self.rows.borrow().get(&key) {
            return Ok(row.clone());
        }
        let mut row = self.inner.record(table, record)?;
        if let Some(values) = &mut row {
            apply(&self.held, self.schema, key, values, self.today);
        }
        self.rows.borrow_mut().insert(key, row.clone());
        Ok(row)
    }

    fn records(&self, table: u64) -> Result<Arc<[u64]>, CalcError> {
        self.inner.records(table)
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
        self.inner.prefetch_records(table, records);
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
        self.inner.related(schema, from, record, to, cx)
    }

    fn related_ids(
        &self,
        schema: &CalcSchema,
        from: u64,
        record: u64,
        to: u64,
        cx: &Ctx,
    ) -> Result<Arc<[u64]>, CalcError> {
        self.inner.related_ids(schema, from, record, to, cx)
    }

    fn related_first(
        &self,
        schema: &CalcSchema,
        from: u64,
        record: u64,
        to: u64,
        cx: &Ctx,
    ) -> Result<Option<u64>, CalcError> {
        self.inner.related_first(schema, from, record, to, cx)
    }

    fn source_match_values(
        &self,
        schema: &CalcSchema,
        occurrence: u64,
        record: u64,
        field: u64,
        cx: &Ctx,
    ) -> Result<Vec<Value>, CalcError> {
        self.inner
            .source_match_values(schema, occurrence, record, field, cx)
    }

    fn has_record(&self, table: u64, record: u64) -> bool {
        self.inner.has_record(table, record)
    }

    fn prefetch(&self, table: u64, ids: &[u64]) -> Result<(), CalcError> {
        self.inner.prefetch(table, ids)
    }

    fn lookup(&self, table: u64, field: u64, text: &str) -> Result<Option<Arc<[u64]>>, CalcError> {
        let mut found = self.inner.lookup(table, field, text)?;
        include_edited(&self.held, self.schema, table, field, &mut found);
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
