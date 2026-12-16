//! Narrow a relationship with the host's value index before reading its
//! records. The index only supplies candidates: the same comparisons as the
//! scan still decide which records relate.

use std::collections::BTreeSet;
use std::sync::Arc;

use om_data::calc::ops::CompareOp;
use om_data::calc::{CalcError, Ctx, Date, Locale, Number, TimeStyle, Timestamp, Value, ValueType};
use om_data::host::{
    join_compare_op, join_matches_in, join_text_keys, CalcSchema, CalcSource, FieldClass, FieldDef,
    Hop, JoinOp, RecordValues, TableDef,
};
use om_query::find::{
    value_match_finder, value_range_finder, FieldIndex, IndexKind, RelatedClause,
};
use om_query::keys::{TextKeys, EMPTY_TEXT_KEY, INVALID_KEY};

use super::NativeSource;

/// Records per JoinProjection when one call reads many records' related
/// sets through one relationship (#982): it bounds the program, the union
/// of candidates downloaded for it, and the comparisons that sort them out.
const JOIN_BATCH: usize = 256;
/// The field keys a join's source rows carry their match keys under: any
/// key the rows use (query-program.md 9.2). A number's neighborhood takes
/// both, its lower and its upper bound.
const LOW: u64 = 1;
const HIGH: u64 = 2;
/// `DBJoinPred::Type` (query-program.md 9.2).
const JOIN_EQUAL: u8 = 0;
const JOIN_LESS_EQUAL: u8 = 3;
const JOIN_GREATER_EQUAL: u8 = 5;

impl NativeSource<'_> {
    /// Before one call answers the related sets of many `records` of
    /// `from` through one relationship to `to` (a footer summary over the
    /// found set, #982), find their candidates together: a JoinProjection
    /// per [`JOIN_BATCH`] records on the value index the record's own find
    /// would use ([`indexed_hop`]), their union downloaded in bulk, and
    /// each record's set kept for its need. Each record keeps only the
    /// candidates its own keys select, so a set does not depend on which
    /// records were joined with it, and the scan's comparison decides as
    /// for one record. Anything this does not settle (an index the host
    /// does not have yet, a refused program, keys one whole-value lookup
    /// cannot stand for, a path of several hops) each need reads as
    /// before; a connection that fails fails the table instead, as one
    /// need's read would, so the needs do not each try it again.
    pub(super) fn prepare_related(
        &self,
        schema: &CalcSchema,
        from: u64,
        records: &[u64],
        to: u64,
        cx: &Ctx,
    ) {
        // A failure here is the need's to report when it reads.
        let _ = self.try_prepare_related(schema, from, records, to, cx);
    }

    fn try_prepare_related(
        &self,
        schema: &CalcSchema,
        from: u64,
        records: &[u64],
        to: u64,
        cx: &Ctx,
    ) -> Result<(), CalcError> {
        // Volatile keys or sorts are read again by every need.
        if !self.reusable_related(from, to) {
            return Ok(());
        }
        let Some(path) = schema.related_read_path(from, to) else {
            return Ok(());
        };
        let [hop] = path.as_slice() else {
            return Ok(());
        };
        let Some(plan) = hop_plan(schema, hop, cx) else {
            return Ok(());
        };
        let Some(eq_index) = plan.eq_index else {
            return Ok(());
        };
        let index = plan.fields[eq_index].2;
        if !matches!(index.value_type, ValueType::Text | ValueType::Number) {
            return Ok(());
        }
        let target = Ctx {
            locale: plan.target,
            ..*cx
        };
        let pending: Vec<u64> = {
            let known = self.related.borrow();
            let mut seen = BTreeSet::new();
            records
                .iter()
                .copied()
                .filter(|record| !known.contains_key(&(from, *record, to)) && seen.insert(*record))
                .collect()
        };
        if pending.len() < 2 {
            return Ok(());
        }
        let to_table = plan.to_table.id;
        let right_globals = plan
            .fields
            .iter()
            .any(|(_, _, right)| right.global)
            .then(|| self.globals(to_table))
            .transpose()?;
        for chunk in pending.chunks(JOIN_BATCH) {
            // A read the window stopped joins no further batch (#987).
            if self.stopped() {
                return Ok(());
            }
            self.download_ahead(plan.from_table.id, chunk)?;
            let mut rows: Vec<om_query::find::JoinRow> = Vec::new();
            let mut joined: Vec<(u64, Vec<Vec<Value>>, Vec<JoinKey>)> = Vec::new();
            for &record in chunk {
                let keys = match_keys(self, schema, from, &plan, record, cx)?;
                // An empty match field relates no records.
                if keys.iter().any(Vec::is_empty) {
                    self.related
                        .borrow_mut()
                        .insert((from, record, to), Arc::from([]));
                    continue;
                }
                let Some(own) = keys[eq_index]
                    .iter()
                    .map(|value| join_key(value, index.value_type, &target))
                    .collect::<Option<Vec<_>>>()
                else {
                    continue;
                };
                rows.push((record, join_row(&own)));
                joined.push((record, keys, own));
            }
            if rows.is_empty() {
                continue;
            }
            let Some(union) = self.join_candidates(to_table, index.id, index.value_type, &rows)?
            else {
                // The index cannot answer: each need reads as before.
                return Ok(());
            };
            let union: Vec<u64> = union.iter().collect();
            self.download_ahead(to_table, &union)?;
            let union: BTreeSet<u64> = union.into_iter().collect();
            // Creation order, as one record's read puts them.
            let mut candidates = Vec::new();
            for id in creation_order(self, to_table, &union)? {
                candidates.push((id, self.record(to_table, id)?));
            }
            let shelves = Shelves::of(
                &candidates,
                index,
                joined.iter().flat_map(|(_, _, own)| own),
            );
            for (record, keys, own) in joined {
                let mut related: Vec<u64> = shelves
                    .positions(&own)
                    .into_iter()
                    .map(|at| &candidates[at])
                    .filter(|(_, row)| {
                        let theirs = values(index, row.as_deref(), None);
                        own.iter()
                            .any(|key| theirs.iter().any(|value| key.selects(value)))
                            && relates(&plan, &keys, row.as_deref(), right_globals.as_deref(), cx)
                    })
                    .map(|(id, _)| *id)
                    .collect();
                if let Some(sort) = &hop.sort {
                    related = om_data::host::sort_records(self, schema, to, related, sort, cx)?;
                }
                self.related
                    .borrow_mut()
                    .insert((from, record, to), related.into());
            }
        }
        Ok(())
    }

    /// The union of the records of `table` whose `field` the host's value
    /// index matches to any of `rows`' keys: one JoinProjection after a
    /// check that the index exists (query-program.md 9.2, 8.5), on the
    /// connection holding the table, or more when the rows' keys do not
    /// fit one request (halves, joined). `None` when the index cannot
    /// answer: it does not exist yet, the host refuses the program with an
    /// error, or one row's keys alone do not fit (the records' own finds
    /// then read as before). A request that fails fails the table.
    fn join_candidates(
        &self,
        table: u64,
        field: u64,
        kind: ValueType,
        rows: &[om_query::find::JoinRow],
    ) -> Result<Option<om_hbam::RidList>, CalcError> {
        match self.join_once(table, field, kind, rows)? {
            Joined::Answer(answer) => Ok(answer),
            Joined::TooBig if rows.len() > 1 => {
                let (first, second) = rows.split_at(rows.len() / 2);
                let Some(mut union) = self.join_candidates(table, field, kind, first)? else {
                    return Ok(None);
                };
                let Some(more) = self.join_candidates(table, field, kind, second)? else {
                    return Ok(None);
                };
                for id in more.iter() {
                    union.insert(id);
                }
                Ok(Some(union))
            }
            Joined::TooBig => Ok(None),
        }
    }

    /// [`Self::join_candidates`] in one program, or [`Joined::TooBig`].
    fn join_once(
        &self,
        table: u64,
        field: u64,
        kind: ValueType,
        rows: &[om_query::find::JoinRow],
    ) -> Result<Joined, CalcError> {
        use om_query::find::{self as finders, IndexKind};
        let predicates: Vec<(u8, u64, u64)> = match kind {
            ValueType::Number => vec![
                (JOIN_GREATER_EQUAL, field, LOW),
                (JOIN_LESS_EQUAL, field, HIGH),
            ],
            _ => vec![(JOIN_EQUAL, field, LOW)],
        };
        let join = |session: &mut om_session::Session, wire: u64| {
            let file_id = session
                .opened_file()
                .ok_or_else(|| om_data::DataError::new("No hosted file is open."))?
                .reply
                .file_id;
            // The join follows the check.
            let key = om_crypto::query_access_key(2, session.connection_key(), file_id);
            // A program larger than one request is not sent (Session::query).
            let Some(program) = finders::checked_join_program(
                file_id,
                wire,
                &[(field, IndexKind::Value)],
                rows,
                &predicates,
                Some(key),
            )
            .filter(|program| program.len() <= om_protocol::PAGE_LIMIT) else {
                return Ok(Joined::TooBig);
            };
            let reply = session
                .query(&program)
                .map_err(|e| crate::failure("join related records", e))?;
            if crate::found::query_error(&reply.slots).is_some() {
                return Ok(Joined::Answer(None));
            }
            match finders::indexes_existed(&reply.slots, 1) {
                Some(existed) if existed == [true] => {}
                Some(_) => return Ok(Joined::Answer(None)),
                None => {
                    return Err(om_data::DataError::new(
                        "The host's join reply could not be read.",
                    ))
                }
            }
            finders::found(&reply.slots)
                .map(|found| Joined::Answer(Some(found)))
                .ok_or_else(|| om_data::DataError::new("The host's join reply could not be read."))
        };
        // with_table fails the table on an error: the request failed.
        self.with_table(table, join)
    }

    pub(super) fn resolve_related(
        &self,
        schema: &CalcSchema,
        from: u64,
        record: u64,
        to: u64,
        cx: &Ctx,
    ) -> Result<Arc<[u64]>, CalcError> {
        resolve_related(self, schema, from, record, to, cx)
    }

    pub(super) fn resolve_related_first(
        &self,
        schema: &CalcSchema,
        from: u64,
        record: u64,
        to: u64,
        cx: &Ctx,
    ) -> Result<Option<u64>, CalcError> {
        resolve_related_first(self, schema, from, record, to, cx)
    }
}

/// What [`RecordOrder::query_related_index`] returned for one hop.
pub(super) enum IndexAnswer {
    /// The host answered from existing value indexes: `(definite, borderline)`.
    Found(om_hbam::RidList, om_hbam::RidList),
    /// An index was missing, the program did not fit one request, or the host
    /// refused it: scan this hop without retrying.
    Unavailable,
    /// The source does not support multi-clause index queries (unit-test mock):
    /// fall back to [`CalcSource::lookup`] when an `=` predicate is available.
    Unsupported,
}

/// Resolve a relationship path hop by hop, using the host's value index for
/// every hop it can answer (including ranges, inequalities and mixed `×`
/// predicates), listing Cartesian hops without reading rows, and scanning
/// only the individual hops the index cannot serve.
fn resolve_related<S: CalcSource + RecordOrder + ?Sized>(
    source: &S,
    schema: &CalcSchema,
    from: u64,
    record: u64,
    to: u64,
    cx: &Ctx,
) -> Result<Arc<[u64]>, CalcError> {
    let path = schema
        .related_read_path(from, to)
        .ok_or_else(om_data::host::relationship_missing)?;
    let (Some(last), Some(table)) = (path.last(), schema.table_of(to)) else {
        return Err(om_data::host::relationship_missing());
    };
    let mut current: Vec<u64> = vec![record];
    // Whether `current` came from a table-wide hop (`×`, range/inequality-only
    // index hop, or scan) rather than an indexed `=` narrowing hop. Only
    // table-wide sets are subject to `may_read_hop_records` deferral during
    // `calc_data_without_scans`, so indexed `=` relationships (sorted or
    // multi-hop) continue to answer between script steps as on main.
    let mut table_wide = false;
    for hop in &path {
        let mut waiting = false;
        for occurrence in [hop.from, hop.to] {
            if schema.is_pending(occurrence) {
                source.need_occurrence(occurrence);
                waiting = true;
            }
        }
        if waiting {
            return Err(CalcError::from_code(1224).expect("nonzero"));
        }
        let (next, next_wide): (Vec<u64>, bool) =
            if let Some(records) = cartesian_hop(source, schema, hop)? {
                (records.to_vec(), true)
            } else if let Some(plan) = hop_plan(schema, hop, cx) {
                if table_wide {
                    om_data::host::may_read_hop_records(
                        source,
                        plan.from_table.id,
                        current.iter().copied(),
                    )?;
                }
                if current.len() > 1 {
                    source.prefetch_records(plan.from_table.id, &current);
                }
                let mut combined = BTreeSet::new();
                let mut narrowed_by_eq = true;
                let mut fell_back = false;
                for &src in &current {
                    match indexed_hop_with_plan(source, schema, hop, &plan, src, cx)? {
                        Some(matched) => {
                            if !matched.ids.is_empty() {
                                narrowed_by_eq &= matched.narrowed_by_eq;
                            }
                            combined.extend(matched.ids.iter().copied());
                        }
                        None => {
                            fell_back = true;
                            break;
                        }
                    }
                }
                if fell_back {
                    (
                        om_data::host::scan_hop(source, schema, hop, &current, cx)?,
                        true,
                    )
                } else {
                    (combined.into_iter().collect(), !narrowed_by_eq)
                }
            } else {
                (
                    om_data::host::scan_hop(source, schema, hop, &current, cx)?,
                    true,
                )
            };
        if next.is_empty() {
            return Ok(Arc::from([]));
        }
        current = next;
        table_wide = next_wide;
    }
    let set: BTreeSet<u64> = current.into_iter().collect();
    let mut records = creation_order(source, table.id, &set)?;
    if let Some(sort) = &last.sort {
        if table_wide {
            om_data::host::may_read_hop_records(source, table.id, records.iter().copied())?;
        }
        records = om_data::host::sort_records(source, schema, to, records, sort, cx)?;
    }
    Ok(records.into())
}

/// Resolve only the first related record along a relationship path. When the
/// last hop is unsorted, stops as soon as the first creation-order match is
/// found (both for indexed hops with borderline candidates and for scan hops).
/// When the last hop is sorted, falls back to [`resolve_related`].
fn resolve_related_first<S: CalcSource + RecordOrder + ?Sized>(
    source: &S,
    schema: &CalcSchema,
    from: u64,
    record: u64,
    to: u64,
    cx: &Ctx,
) -> Result<Option<u64>, CalcError> {
    let path = schema
        .related_read_path(from, to)
        .ok_or_else(om_data::host::relationship_missing)?;
    let (Some(last), Some(table)) = (path.last(), schema.table_of(to)) else {
        return Err(om_data::host::relationship_missing());
    };
    if last.sort.is_some() {
        return Ok(resolve_related(source, schema, from, record, to, cx)?
            .first()
            .copied());
    }
    let mut current: Vec<u64> = vec![record];
    let mut table_wide = false;
    for hop in &path[..path.len() - 1] {
        let mut waiting = false;
        for occurrence in [hop.from, hop.to] {
            if schema.is_pending(occurrence) {
                source.need_occurrence(occurrence);
                waiting = true;
            }
        }
        if waiting {
            return Err(CalcError::from_code(1224).expect("nonzero"));
        }
        let (next, next_wide): (Vec<u64>, bool) =
            if let Some(records) = cartesian_hop(source, schema, hop)? {
                (records.to_vec(), true)
            } else if let Some(plan) = hop_plan(schema, hop, cx) {
                if table_wide {
                    om_data::host::may_read_hop_records(
                        source,
                        plan.from_table.id,
                        current.iter().copied(),
                    )?;
                }
                if current.len() > 1 {
                    source.prefetch_records(plan.from_table.id, &current);
                }
                let mut combined = BTreeSet::new();
                let mut narrowed_by_eq = true;
                let mut fell_back = false;
                for &src in &current {
                    match indexed_hop_with_plan(source, schema, hop, &plan, src, cx)? {
                        Some(matched) => {
                            if !matched.ids.is_empty() {
                                narrowed_by_eq &= matched.narrowed_by_eq;
                            }
                            combined.extend(matched.ids.iter().copied());
                        }
                        None => {
                            fell_back = true;
                            break;
                        }
                    }
                }
                if fell_back {
                    (
                        om_data::host::scan_hop(source, schema, hop, &current, cx)?,
                        true,
                    )
                } else {
                    (combined.into_iter().collect(), !narrowed_by_eq)
                }
            } else {
                (
                    om_data::host::scan_hop(source, schema, hop, &current, cx)?,
                    true,
                )
            };
        if next.is_empty() {
            return Ok(None);
        }
        current = next;
        table_wide = next_wide;
    }

    // Last hop (unsorted): stop at the first creation-order match.
    let mut waiting = false;
    for occurrence in [last.from, last.to] {
        if schema.is_pending(occurrence) {
            source.need_occurrence(occurrence);
            waiting = true;
        }
    }
    if waiting {
        return Err(CalcError::from_code(1224).expect("nonzero"));
    }
    if let Some(records) = cartesian_hop(source, schema, last)? {
        return Ok(records.first().copied());
    }
    if let Some(plan) = hop_plan(schema, last, cx) {
        if table_wide {
            om_data::host::may_read_hop_records(
                source,
                plan.from_table.id,
                current.iter().copied(),
            )?;
        }
        if current.len() > 1 {
            source.prefetch_records(plan.from_table.id, &current);
        }
        if current.len() == 1 {
            if let Some(found) = indexed_hop_first(source, schema, last, &plan, current[0], cx)? {
                return Ok(found);
            }
            return om_data::host::scan_hop_first(source, schema, last, &current, cx);
        }
        let mut combined = BTreeSet::new();
        let mut fell_back = false;
        for &src in &current {
            match indexed_hop_with_plan(source, schema, last, &plan, src, cx)? {
                Some(matched) => combined.extend(matched.ids.iter().copied()),
                None => {
                    fell_back = true;
                    break;
                }
            }
        }
        if !fell_back {
            return Ok(creation_order(source, table.id, &combined)?
                .into_iter()
                .next());
        }
    }
    om_data::host::scan_hop_first(source, schema, last, &current, cx)
}

/// Strictly indexed path resolution (returns `None` if any hop cannot use
/// the value index). Retained for unit tests that assert no partial index
/// result is returned before falling back.
#[cfg(test)]
fn indexed_related<S: CalcSource + RecordOrder + ?Sized>(
    source: &S,
    schema: &CalcSchema,
    from: u64,
    record: u64,
    to: u64,
    cx: &Ctx,
) -> Result<Option<Arc<[u64]>>, CalcError> {
    let Some(path) = schema.related_read_path(from, to) else {
        return Ok(None);
    };
    let (Some(last), Some(table)) = (path.last(), schema.table_of(to)) else {
        return Ok(None);
    };
    let mut related = BTreeSet::from([record]);
    for hop in &path {
        let mut next = BTreeSet::new();
        if let Some(records) = cartesian_hop(source, schema, hop)? {
            next.extend(records.iter().copied());
        } else {
            let Some(plan) = hop_plan(schema, hop, cx) else {
                return Ok(None);
            };
            om_data::host::may_read_hop_records(
                source,
                plan.from_table.id,
                related.iter().copied(),
            )?;
            for &record in &related {
                let Some(matched) = indexed_hop_with_plan(source, schema, hop, &plan, record, cx)?
                else {
                    return Ok(None);
                };
                next.extend(matched.ids.iter().copied());
            }
        }
        if next.is_empty() {
            return Ok(Some(Arc::from([])));
        }
        related = next;
    }
    let mut records = creation_order(source, table.id, &related)?;
    if let Some(sort) = &last.sort {
        records = om_data::host::sort_records(source, schema, to, records, sort, cx)?;
    }
    Ok(Some(records.into()))
}

/// A hop whose predicates are all `×`: it relates every record of its
/// destination to each record (file-metadata.md 4.3), so its destination's
/// RID list, read without any record. `None` for any other hop.
fn cartesian_hop<S: CalcSource + ?Sized>(
    source: &S,
    schema: &CalcSchema,
    hop: &Hop,
) -> Result<Option<Arc<[u64]>>, CalcError> {
    let cartesian = !hop.predicates.is_empty()
        && hop
            .predicates
            .iter()
            .all(|predicate| predicate.op == JoinOp::Cartesian);
    match (
        cartesian,
        schema.table_of(hop.from),
        schema.table_of(hop.to),
    ) {
        (true, Some(_), Some(to_table)) => source.records(to_table.id).map(Some),
        _ => Ok(None),
    }
}

/// One hop's non-Cartesian predicates as the index path reads them: each
/// comparison with its fields, the indices of predicates whose value index
/// can narrow candidates, the first `=` indexed predicate (for bulk joins
/// and legacy `lookup` fallback), and the target file's locale.
struct HopPlan<'s> {
    from_table: &'s TableDef,
    to_table: &'s TableDef,
    fields: Vec<(CompareOp, &'s FieldDef, &'s FieldDef)>,
    /// For each of `fields`, the form a Text equality compares lines in,
    /// its target field's index form, as the scan does
    /// ([`join_text_keys`]); `None` for any other comparison.
    forms: Vec<Option<TextKeys>>,
    indexed: Vec<usize>,
    eq_index: Option<usize>,
    target: &'s Locale,
}

/// Whether one predicate can be narrowed by its target field's value index.
/// `form` is the predicate's [`HopPlan::forms`] entry.
fn predicate_indexable(
    op: CompareOp,
    left: &FieldDef,
    right: &FieldDef,
    form: Option<TextKeys>,
    target: &Locale,
    cx: &Ctx,
) -> bool {
    !right.global
        && right.value_indexed()
        && left.value_type == right.value_type
        && match right.value_type {
            ValueType::Text => {
                // The finders and joins below key Text in English
                // (`om_collate::text_key`), the form of an English index
                // only: a target indexed in another language is scanned,
                // in its own form (#2044). Language 0 is the field's
                // file's own. A file whose locale record does not decode
                // reads as English but its language is unknown, so its
                // index form is too (`join_text_keys` is `None`):
                // `NativeSource::lookup` gives no answer for it and one
                // record's read scans, so a batch of records does too
                // ([#2175](https://github.com/OpenMaker-Dev/openmaker/issues/2175)).
                let language = match right.language {
                    0 => u32::from(target.language.id()),
                    language => language,
                };
                op == CompareOp::Eq
                    && form == Some(TextKeys::Collated)
                    && cx.locale.language.id() == 21
                    && language == 21
            }
            ValueType::Number | ValueType::Date | ValueType::Time | ValueType::Timestamp => true,
            _ => false,
        }
}

/// [`HopPlan`] of `hop`, or `None` when the index cannot narrow any
/// predicate (no value-indexed comparable predicate, or a summary/unstored
/// target). Mixed `×` predicates hold for every nonempty source set and are
/// ignored when building the compared predicates.
fn hop_plan<'s>(schema: &'s CalcSchema, hop: &Hop, cx: &Ctx) -> Option<HopPlan<'s>> {
    if hop.predicates.is_empty() {
        return None;
    }
    let from_table = schema.table_of(hop.from)?;
    let to_table = schema.table_of(hop.to)?;
    let mut fields = Vec::with_capacity(hop.predicates.len());
    for predicate in &hop.predicates {
        if predicate.op == JoinOp::Cartesian {
            continue;
        }
        let op = join_compare_op(predicate.op)?;
        let left = from_table.fields.get(&predicate.left)?;
        let right = to_table.fields.get(&predicate.right)?;
        if left.class == FieldClass::Summary || !stored_match_field(right) {
            return None;
        }
        fields.push((op, left, right));
    }
    if fields.is_empty() {
        return None;
    }
    let forms: Vec<Option<TextKeys>> = fields
        .iter()
        .map(|(op, _, right)| {
            (*op == CompareOp::Eq)
                .then(|| join_text_keys(schema, to_table.id, right))
                .flatten()
        })
        .collect();
    // A lookup's text is in the formats of the file holding the table it
    // finds in (`CalcSource::lookup`), which may be a related file's.
    let target = schema
        .table_context(to_table.id)
        .map_or(&schema.locale, |file| &file.locale);
    let indexed: Vec<usize> = fields
        .iter()
        .zip(&forms)
        .enumerate()
        .filter(|(_, ((op, left, right), form))| {
            predicate_indexable(*op, left, right, **form, target, cx)
        })
        .map(|(i, _)| i)
        .collect();
    if indexed.is_empty() {
        return None;
    }
    let eq_index = indexed.iter().copied().find(|&i| {
        fields[i].0 == CompareOp::Eq
            && matches!(
                fields[i].2.value_type,
                ValueType::Text | ValueType::Date | ValueType::Number
            )
    });
    Some(HopPlan {
        from_table,
        to_table,
        fields,
        forms,
        indexed,
        eq_index,
        target,
    })
}

/// Ordered value-index key bounds for one source value of an ordered type
/// (`Number`, `Date`, `Time`, `Timestamp`).
struct OrderedBounds {
    eq: Vec<u8>,
    eq_definite: bool,
    /// `(key, inclusive)` bound for the definite `< x` region `(01, lo]` or `(01, lo)`.
    lo: Option<(Vec<u8>, bool)>,
    /// `(key, inclusive)` bound for the definite `> x` region `[hi, fe ff)` or `(hi, fe ff)`.
    hi: Option<(Vec<u8>, bool)>,
    /// Whether keys between `lo` and `hi` (other than `eq` when `eq_definite`)
    /// can round to `x` and must be placed in `borderline`.
    has_strip: bool,
}

fn date_index_key(date: Date) -> Option<Vec<u8>> {
    let (year, month, day) = date.ymd();
    om_collate::date_key(
        &format!("{month}/{day}/{year:04}"),
        om_collate::DateOrder::MonthDayYear,
    )
}

fn time_micros_key(micros: i128) -> Option<Vec<u8>> {
    let sign = if micros < 0 { "-" } else { "" };
    let abs = micros.unsigned_abs();
    let secs = abs / 1_000_000;
    let frac = abs % 1_000_000;
    let hours = secs / 3600;
    let mins = (secs / 60) % 60;
    let s = secs % 60;
    let text = if frac == 0 {
        format!("{sign}{hours}:{mins:02}:{s:02}")
    } else {
        format!("{sign}{hours}:{mins:02}:{s:02}.{frac:06}")
    };
    om_collate::time_key(&text)
}

fn timestamp_micros_key(micros: i128) -> Option<Vec<u8>> {
    let ts = Timestamp::from_micros(micros, TimeStyle::TimeOfDay)?;
    let (year, month, day) = ts.date().ymd();
    let tod = ts.time_of_day().micros();
    let secs = (tod / 1_000_000) as u64;
    let frac = (tod % 1_000_000) as u64;
    let hours = secs / 3600;
    let mins = (secs / 60) % 60;
    let s = secs % 60;
    let text = if frac == 0 {
        format!("{month}/{day}/{year:04} {hours}:{mins:02}:{s:02}")
    } else {
        format!("{month}/{day}/{year:04} {hours}:{mins:02}:{s:02}.{frac:06}")
    };
    om_collate::timestamp_key(&text, om_collate::DateOrder::MonthDayYear)
}

fn valid_index_key(key: &[u8]) -> bool {
    key.len() < om_collate::INDEX_KEY_LIMIT && key > EMPTY_TEXT_KEY && key < INVALID_KEY
}

fn ordered_bounds(value: &Value, kind: ValueType) -> Option<OrderedBounds> {
    match (kind, value) {
        (ValueType::Date, Value::Date(date) | Value::DateText(date, _)) => {
            let eq = date_index_key(*date)?;
            if !valid_index_key(&eq) {
                return None;
            }
            Some(OrderedBounds {
                lo: Some((eq.clone(), false)),
                hi: Some((eq.clone(), false)),
                eq,
                eq_definite: true,
                has_strip: false,
            })
        }
        (ValueType::Time, Value::Time(time) | Value::TimeText(time, _)) => {
            let m = time.micros();
            let eq = time_micros_key(m)?;
            if !valid_index_key(&eq) {
                return None;
            }
            let lo = m
                .checked_sub(1)
                .and_then(time_micros_key)
                .filter(|k| valid_index_key(k) && k.as_slice() < eq.as_slice())
                .map(|k| (k, true));
            let hi = m
                .checked_add(1)
                .and_then(time_micros_key)
                .filter(|k| valid_index_key(k) && eq.as_slice() < k.as_slice())
                .map(|k| (k, true));
            Some(OrderedBounds {
                eq,
                eq_definite: true,
                lo,
                hi,
                has_strip: true,
            })
        }
        (ValueType::Timestamp, Value::Timestamp(ts) | Value::TimestampText(ts, _)) => {
            let m = ts.micros();
            let eq = timestamp_micros_key(m)?;
            if !valid_index_key(&eq) {
                return None;
            }
            let lo = m
                .checked_sub(1)
                .and_then(timestamp_micros_key)
                .filter(|k| valid_index_key(k) && k.as_slice() < eq.as_slice())
                .map(|k| (k, true));
            let hi = m
                .checked_add(1)
                .and_then(timestamp_micros_key)
                .filter(|k| valid_index_key(k) && eq.as_slice() < k.as_slice())
                .map(|k| (k, true));
            Some(OrderedBounds {
                eq,
                eq_definite: true,
                lo,
                hi,
                has_strip: true,
            })
        }
        (ValueType::Number, Value::Number(n) | Value::NumberText(n, _)) => {
            if n.is_nan() {
                return None;
            }
            // Empty Number inside NumberText (e.g. "abc") compares as 0.
            let zero = Number::from_i64(0);
            let x = if n.is_empty() { &zero } else { n };
            // 10^-12 strictly exceeds the worst-case +/- 0.5e-16 rounding
            // delta of Number::compare (precision >= 16).
            let eps = Number::from_literal("0.000000000001", '.').ok()?;
            let x_full = x.add(&zero, 400);
            let x_full_text = x_full.to_text_with('.');
            let x_disp_text = x.to_text_with('.');
            let lo_text = x.sub(&eps, 400).to_text_with('.');
            let hi_text = x.add(&eps, 400).to_text_with('.');
            let eq = om_collate::number_key(&x_full_text)?;
            let lo = om_collate::number_key(&lo_text)?;
            let hi = om_collate::number_key(&hi_text)?;
            // `om_collate::number_key` (`decimal_key`) keeps at most 200 digits:
            // 2-byte head + 100 nibble bytes = 102 bytes (positive) or 103 bytes
            // (negative). Any value with >= 200 digits produces a 102- or 103-byte
            // key that can collide with a distinct value differing past digit 200,
            // so `eq` is definite only when `eq.len() < 102` (<= 198 digits).
            let eq_definite = x_full_text == x_disp_text && eq.len() < 102;
            // Restrict |x| < 10^170 (head in 0x7f55..=0x80aa) so that even a
            // 200-digit cut key differs from its exact value by at most
            // 10^-30 << eps = 10^-12 and cannot cross (lo, hi).
            let head = u16::from_be_bytes([eq[0], eq[1]]);
            if !(0x7f55..=0x80aa).contains(&head)
                || !valid_index_key(&eq)
                || !valid_index_key(&lo)
                || !valid_index_key(&hi)
                || !(lo < eq && eq < hi)
            {
                return None;
            }
            Some(OrderedBounds {
                eq,
                eq_definite,
                lo: Some((lo, false)),
                hi: Some((hi, false)),
                has_strip: true,
            })
        }
        _ => None,
    }
}

/// Emit definite and borderline value-index finders for one source value of
/// an ordered predicate (`ours op theirs`).
fn push_ordered_finders(
    table: u64,
    field: u64,
    op: CompareOp,
    b: &OrderedBounds,
    definite: &mut Vec<Vec<u8>>,
    borderline: &mut Vec<Vec<u8>>,
) -> Option<()> {
    let push_lt_x = |out: &mut Vec<Vec<u8>>| -> Option<()> {
        if let Some((ref lo, inc)) = b.lo {
            out.push(value_range_finder(
                table,
                field,
                EMPTY_TEXT_KEY,
                false,
                lo,
                inc,
            )?);
        }
        Some(())
    };
    let push_gt_x = |out: &mut Vec<Vec<u8>>| -> Option<()> {
        if let Some((ref hi, inc)) = b.hi {
            out.push(value_range_finder(
                table,
                field,
                hi,
                inc,
                INVALID_KEY,
                false,
            )?);
        }
        Some(())
    };
    let push_eq = |out: &mut Vec<Vec<u8>>| -> Option<()> {
        if b.eq_definite {
            out.push(value_match_finder(table, field, &b.eq)?);
        }
        Some(())
    };

    // Remember: `ours op theirs`, so `Lt` means `theirs > ours` (`> x`).
    match op {
        CompareOp::Eq => push_eq(definite)?,
        CompareOp::Ne => {
            push_lt_x(definite)?;
            push_gt_x(definite)?;
        }
        CompareOp::Lt => push_gt_x(definite)?,
        CompareOp::Le => {
            if !b.has_strip && b.eq_definite {
                definite.push(value_range_finder(
                    table,
                    field,
                    &b.eq,
                    true,
                    INVALID_KEY,
                    false,
                )?);
            } else {
                push_eq(definite)?;
                push_gt_x(definite)?;
            }
        }
        CompareOp::Gt => push_lt_x(definite)?,
        CompareOp::Ge => {
            if !b.has_strip && b.eq_definite {
                definite.push(value_range_finder(
                    table,
                    field,
                    EMPTY_TEXT_KEY,
                    false,
                    &b.eq,
                    true,
                )?);
            } else {
                push_lt_x(definite)?;
                push_eq(definite)?;
            }
        }
    }

    if b.has_strip {
        if b.eq_definite {
            match &b.lo {
                Some((lo, inc)) => {
                    borderline.push(value_range_finder(table, field, lo, !*inc, &b.eq, false)?);
                }
                None => {
                    borderline.push(value_range_finder(
                        table,
                        field,
                        EMPTY_TEXT_KEY,
                        false,
                        &b.eq,
                        false,
                    )?);
                }
            }
            match &b.hi {
                Some((hi, inc)) => {
                    borderline.push(value_range_finder(table, field, &b.eq, false, hi, !*inc)?);
                }
                None => {
                    borderline.push(value_range_finder(
                        table,
                        field,
                        &b.eq,
                        false,
                        INVALID_KEY,
                        false,
                    )?);
                }
            }
        } else {
            let (lo, lo_inc) = b.lo.as_ref()?;
            let (hi, hi_inc) = b.hi.as_ref()?;
            borderline.push(value_range_finder(
                table, field, lo, !*lo_inc, hi, !*hi_inc,
            )?);
        }
    }
    Some(())
}

/// Build one [`RelatedClause`] for an indexed predicate and its source
/// values on wire table `wire`, or `None` when any source value cannot be
/// answered safely by the value index.
fn build_predicate_clause(
    wire: u64,
    op: CompareOp,
    right: &FieldDef,
    source_values: &[Value],
    target: &Ctx,
) -> Option<RelatedClause> {
    let mut definite = Vec::new();
    let mut borderline = Vec::new();
    let mut invert_definite = false;
    match right.value_type {
        ValueType::Text => {
            if op != CompareOp::Eq {
                return None;
            }
            for value in source_values {
                let text = lookup_text(value, ValueType::Text, target)?;
                let key = om_collate::text_key(&text);
                borderline.push(om_query::find::whole_value_finder(wire, right.id, &key)?);
            }
        }
        ValueType::Number | ValueType::Date | ValueType::Time | ValueType::Timestamp => {
            // For a single-repetition Number field with `≠` and one exact
            // source value, every record of the table has exactly one key in
            // the number value index (`01` empty, a number key, or `fe ff`
            // invalid; query-program.md 7.3). Inverting `empty ∪ eq` via
            // `InvertRidList` (op 8) avoids scanning every distinct key in
            // broad inequality matches (#1714), while the rounding strip and
            // `fe ff` still go to `borderline` and are subtracted from
            // `definite`.
            if op == CompareOp::Ne
                && right.value_type == ValueType::Number
                && right.repetitions == 1
                && source_values.len() == 1
            {
                let bounds = ordered_bounds(&source_values[0], right.value_type)?;
                if bounds.eq_definite {
                    definite.push(value_match_finder(wire, right.id, EMPTY_TEXT_KEY)?);
                    definite.push(value_match_finder(wire, right.id, &bounds.eq)?);
                    invert_definite = true;
                    // Push only the rounding strip into `borderline`.
                    let mut ignored = Vec::new();
                    push_ordered_finders(
                        wire,
                        right.id,
                        CompareOp::Eq,
                        &bounds,
                        &mut ignored,
                        &mut borderline,
                    )?;
                } else {
                    push_ordered_finders(
                        wire,
                        right.id,
                        op,
                        &bounds,
                        &mut definite,
                        &mut borderline,
                    )?;
                }
            } else {
                for value in source_values {
                    let bounds = ordered_bounds(value, right.value_type)?;
                    push_ordered_finders(
                        wire,
                        right.id,
                        op,
                        &bounds,
                        &mut definite,
                        &mut borderline,
                    )?;
                }
            }
            // Invalid values (`fe ff`, e.g. `"abc"`, `"?"`, date-only
            // timestamps) always go to borderline and are subtracted from
            // `definite`.
            borderline.push(value_match_finder(wire, right.id, INVALID_KEY)?);
        }
        _ => return None,
    }
    if definite.is_empty() && borderline.is_empty() {
        return None;
    }
    Some(RelatedClause {
        definite,
        borderline,
        invert_definite,
    })
}

/// The values on `record`'s side of each predicate of `plan`, an unstored
/// calculation evaluated.
fn match_keys<S: CalcSource + ?Sized>(
    source: &S,
    schema: &CalcSchema,
    from: u64,
    plan: &HopPlan,
    record: u64,
    cx: &Ctx,
) -> Result<Vec<Vec<Value>>, CalcError> {
    let left_record = source.record(plan.from_table.id, record)?;
    let left_globals = plan
        .fields
        .iter()
        .any(|(_, left, _)| left.global)
        .then(|| source.globals(plan.from_table.id))
        .transpose()?;
    plan.fields
        .iter()
        .map(|(_, left, _)| {
            if left.is_unstored_calculation() {
                source.source_match_values(schema, from, record, left.id, cx)
            } else {
                Ok(values(
                    left,
                    left_record.as_deref(),
                    left_globals.as_deref(),
                ))
            }
        })
        .collect()
}

/// Whether `row` relates to the record whose [`match_keys`] are `keys`:
/// every predicate holds for some value of each side, with the scan's
/// comparison, a Text equality in its target's index form.
fn relates(
    plan: &HopPlan,
    keys: &[Vec<Value>],
    row: Option<&RecordValues>,
    right_globals: Option<&RecordValues>,
    cx: &Ctx,
) -> bool {
    plan.fields
        .iter()
        .zip(&plan.forms)
        .enumerate()
        .all(|(index, ((op, _, right), form))| {
            let theirs = values(right, row, right_globals);
            keys[index].iter().any(|ours| {
                theirs
                    .iter()
                    .any(|theirs| join_matches_in(ours, *op, theirs, *form, cx))
            })
        })
}

/// Candidates returned by one value-index hop query.
struct HopCandidates {
    definite: om_hbam::RidList,
    borderline: om_hbam::RidList,
    /// Whether at least one usable `=` clause (any value-indexed type:
    /// `Text`, `Number`, `Date`, `Time` or `Timestamp`) narrowed this query.
    narrowed_by_eq: bool,
}

/// Query `(definite, borderline)` record IDs for one source record's `keys`
/// on `plan`, returning `Ok(None)` when the hop must fall back to scanning.
fn query_hop_candidates<S: CalcSource + RecordOrder + ?Sized>(
    source: &S,
    plan: &HopPlan<'_>,
    keys: &[Vec<Value>],
    target: &Ctx,
) -> Result<Option<HopCandidates>, CalcError> {
    // Each source value emits up to 4 finders (~2 instructions each); cap
    // source values upfront so a field with thousands of repetitions bails
    // before allocating clause vectors or op86 programs.
    const MAX_INDEXED_SOURCE_VALUES: usize = 256;

    let to_table = plan.to_table.id;
    let total_values: usize = plan
        .indexed
        .iter()
        .map(|&i| keys[i].len())
        .fold(0usize, usize::saturating_add);
    if total_values > MAX_INDEXED_SOURCE_VALUES {
        return Ok(None);
    }

    let mut usable: Vec<usize> = Vec::with_capacity(plan.indexed.len());
    let mut checks: Vec<FieldIndex> = Vec::with_capacity(plan.indexed.len());
    let mut wire0_clauses: Vec<RelatedClause> = Vec::with_capacity(plan.indexed.len());
    for &i in &plan.indexed {
        let (op, _, right) = plan.fields[i];
        if let Some(clause) = build_predicate_clause(0, op, right, &keys[i], target) {
            usable.push(i);
            checks.push((right.id, IndexKind::Value));
            wire0_clauses.push(clause);
        }
    }
    if usable.is_empty() {
        return Ok(None);
    }
    let all_exact = usable.len() == plan.fields.len();
    let narrowed_by_eq = usable.iter().any(|&i| plan.fields[i].0 == CompareOp::Eq);

    // Single `Text =` predicate has no definite set and already benefits from
    // `CalcSource::lookup`'s cross-call cache (`CalcData::lookups`).
    let single_text_eq = usable.len() == 1
        && plan.fields[usable[0]].0 == CompareOp::Eq
        && plan.fields[usable[0]].2.value_type == ValueType::Text;
    if single_text_eq {
        let index = plan.fields[usable[0]].2;
        let Some(texts) = keys[usable[0]]
            .iter()
            .map(|value| lookup_text(value, index.value_type, target))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let mut candidates = om_hbam::RidList::new();
        for text in texts {
            let Some(ids) = source.lookup(to_table, index.id, &text)? else {
                return Ok(None);
            };
            for &id in ids.iter() {
                candidates.insert(id);
            }
        }
        return Ok(Some(HopCandidates {
            definite: om_hbam::RidList::new(),
            borderline: candidates,
            narrowed_by_eq: true,
        }));
    }

    let build_clauses = |wire: u64| -> Option<Vec<RelatedClause>> {
        usable
            .iter()
            .map(|&i| {
                let (op, _, right) = plan.fields[i];
                build_predicate_clause(wire, op, right, &keys[i], target)
            })
            .collect()
    };
    match source.query_related_index(to_table, &checks, wire0_clauses, &build_clauses, all_exact)? {
        IndexAnswer::Found(definite, borderline) => Ok(Some(HopCandidates {
            definite,
            borderline,
            narrowed_by_eq,
        })),
        IndexAnswer::Unavailable => Ok(None),
        IndexAnswer::Unsupported => {
            // Legacy mock path: single `=` predicate via `CalcSource::lookup`.
            let Some(eq_index) = plan.eq_index else {
                return Ok(None);
            };
            let index = plan.fields[eq_index].2;
            let Some(texts) = keys[eq_index]
                .iter()
                .map(|value| lookup_text(value, index.value_type, target))
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(None);
            };
            let mut candidates = om_hbam::RidList::new();
            for text in texts {
                let Some(ids) = source.lookup(to_table, index.id, &text)? else {
                    return Ok(None);
                };
                for &id in ids.iter() {
                    candidates.insert(id);
                }
            }
            Ok(Some(HopCandidates {
                definite: om_hbam::RidList::new(),
                borderline: candidates,
                narrowed_by_eq: true,
            }))
        }
    }
}

/// One indexed hop's verified record IDs and whether a usable `=` clause
/// narrowed the query.
struct HopMatch {
    ids: Arc<[u64]>,
    narrowed_by_eq: bool,
}

/// The records one hop relates to `record` of its `from` occurrence, in
/// creation order, plus whether a usable value-indexed `=` clause narrowed
/// the hop, or `None` when the index cannot answer it. Uses a single checked
/// multi-clause query when supported (returning `definite` records without
/// downloading their rows and verifying only `borderline` candidates),
/// falling back to [`CalcSource::lookup`] only on mock sources that do not
/// implement [`RecordOrder::query_related_index`].
fn indexed_hop_with_plan<S: CalcSource + RecordOrder + ?Sized>(
    source: &S,
    schema: &CalcSchema,
    hop: &Hop,
    plan: &HopPlan<'_>,
    record: u64,
    cx: &Ctx,
) -> Result<Option<HopMatch>, CalcError> {
    let target = Ctx {
        locale: plan.target,
        ..*cx
    };
    let keys = match_keys(source, schema, hop.from, plan, record, cx)?;
    // An empty match field relates no records, including empty global
    // values and empty repetitions (file-metadata.md 4.3).
    if keys.iter().any(Vec::is_empty) {
        return Ok(Some(HopMatch {
            ids: Arc::from([]),
            narrowed_by_eq: true,
        }));
    }
    let to_table = plan.to_table.id;
    let Some(HopCandidates {
        definite,
        borderline,
        narrowed_by_eq,
    }) = query_hop_candidates(source, plan, &keys, &target)?
    else {
        return Ok(None);
    };
    if definite.is_empty() && borderline.is_empty() {
        return Ok(Some(HopMatch {
            ids: Arc::from([]),
            narrowed_by_eq,
        }));
    }
    let mut verified: BTreeSet<u64> = definite.iter().collect();
    if !borderline.is_empty() {
        let to_read: Vec<u64> = borderline.iter().collect();
        // When no usable `=` clause narrowed this hop (for example a range
        // paired with an unindexed predicate or a multi-line Text source key),
        // `borderline` can span the whole table; defer past the uncached
        // allowance during `calc_data_without_scans` just as a scan would.
        if !narrowed_by_eq {
            om_data::host::may_read_hop_records(source, to_table, to_read.iter().copied())?;
        }
        source.prefetch(to_table, &to_read)?;
        let right_globals = plan
            .fields
            .iter()
            .any(|(_, _, right)| right.global)
            .then(|| source.globals(to_table))
            .transpose()?;
        let bord_set: BTreeSet<u64> = to_read.into_iter().collect();
        for id in creation_order(source, to_table, &bord_set)? {
            let row = source.record(to_table, id)?;
            if relates(plan, &keys, row.as_deref(), right_globals.as_deref(), cx) {
                verified.insert(id);
            }
        }
    }
    if verified.is_empty() {
        return Ok(Some(HopMatch {
            ids: Arc::from([]),
            narrowed_by_eq,
        }));
    }
    Ok(Some(HopMatch {
        ids: creation_order(source, to_table, &verified)?.into(),
        narrowed_by_eq,
    }))
}

/// Bounded first-match indexed hop: returns `Ok(Some(first_id))` when the
/// index answered (`first_id` is `None` when nothing relates), or `Ok(None)`
/// when the hop must fall back to [`om_data::host::scan_hop_first`].
/// Borderline candidates past the first definite record in creation order
/// are never downloaded, and preceding borderline records are fetched in
/// progressive chunks stopping at the first match.
fn indexed_hop_first<S: CalcSource + RecordOrder + ?Sized>(
    source: &S,
    schema: &CalcSchema,
    hop: &Hop,
    plan: &HopPlan<'_>,
    record: u64,
    cx: &Ctx,
) -> Result<Option<Option<u64>>, CalcError> {
    const CHUNKS: &[usize] = &[16, 64, 256];
    const FULL_CHUNK: usize = 500;

    let target = Ctx {
        locale: plan.target,
        ..*cx
    };
    let keys = match_keys(source, schema, hop.from, plan, record, cx)?;
    if keys.iter().any(Vec::is_empty) {
        return Ok(Some(None));
    }
    let to_table = plan.to_table.id;
    let Some(HopCandidates {
        definite,
        borderline,
        narrowed_by_eq,
    }) = query_hop_candidates(source, plan, &keys, &target)?
    else {
        return Ok(None);
    };
    if definite.is_empty() && borderline.is_empty() {
        return Ok(Some(None));
    }
    let (first_definite, to_check): (Option<u64>, Vec<u64>) = match source.known_records(to_table) {
        Some(all) => {
            let mut check = Vec::new();
            let mut first = None;
            for &id in all.iter() {
                if definite.contains(id) {
                    first = Some(id);
                    break;
                }
                if borderline.contains(id) {
                    check.push(id);
                }
            }
            (first, check)
        }
        None if source.records_in_id_order() => {
            // RidList iterates in ascending record-ID order, so the lowest
            // definite ID is O(1) without materializing a BTreeSet (#1714).
            let first = definite.iter().next();
            let check = match first {
                Some(fd) => borderline.iter().take_while(|&id| id < fd).collect(),
                None => borderline.iter().collect(),
            };
            (first, check)
        }
        None => {
            let all = source.records(to_table)?;
            let mut check = Vec::new();
            let mut first = None;
            for &id in all.iter() {
                if definite.contains(id) {
                    first = Some(id);
                    break;
                }
                if borderline.contains(id) {
                    check.push(id);
                }
            }
            (first, check)
        }
    };
    if !to_check.is_empty() {
        // Without a usable `=` clause, checking borderline candidates until a
        // match appears can walk the whole table when nothing matches; defer
        // past the uncached allowance during `calc_data_without_scans`.
        if !narrowed_by_eq {
            om_data::host::may_read_hop_records(source, to_table, to_check.iter().copied())?;
        }
        let right_globals = plan
            .fields
            .iter()
            .any(|(_, _, right)| right.global)
            .then(|| source.globals(to_table))
            .transpose()?;
        let mut offset = 0usize;
        let mut step = 0usize;
        while offset < to_check.len() {
            let chunk_len = CHUNKS.get(step).copied().unwrap_or(FULL_CHUNK);
            step = step.saturating_add(1);
            let end = offset.saturating_add(chunk_len).min(to_check.len());
            let chunk = &to_check[offset..end];
            source.prefetch(to_table, chunk)?;
            for &id in chunk {
                let row = source.record(to_table, id)?;
                if relates(plan, &keys, row.as_deref(), right_globals.as_deref(), cx) {
                    return Ok(Some(Some(id)));
                }
            }
            offset = end;
        }
    }
    Ok(Some(first_definite))
}

/// How a source lists a table's records ([`CalcSource::records`]) and queries
/// value indexes for relationship hops.
pub(super) trait RecordOrder {
    /// Whether it lists every table's records in ascending record id
    /// order, as a host's record list does. Creation order is then the
    /// ids' order (file-metadata.md 4.3), so [`creation_order`] can sort a
    /// set of records rather than read the table's whole list (#1100).
    fn records_in_id_order(&self) -> bool;

    /// `table`'s record list when the source holds it without reading it.
    fn known_records(&self, table: u64) -> Option<Arc<[u64]>>;

    /// Run a checked multi-predicate value-index query on `table`.
    fn query_related_index(
        &self,
        _table: u64,
        _checks: &[FieldIndex],
        _wire0_clauses: Vec<RelatedClause>,
        _clauses: &dyn Fn(u64) -> Option<Vec<RelatedClause>>,
        _all_exact: bool,
    ) -> Result<IndexAnswer, CalcError> {
        Ok(IndexAnswer::Unsupported)
    }
}

fn related_query_entry_bytes(
    checks: &[FieldIndex],
    clauses: &[RelatedClause],
    definite: &om_hbam::RidList,
    borderline: &om_hbam::RidList,
) -> usize {
    let clause_bytes: usize = clauses
        .iter()
        .map(|c| {
            c.definite
                .iter()
                .chain(&c.borderline)
                .map(|f| f.len() + 24)
                .sum::<usize>()
                + 48
        })
        .sum();
    checks.len() * 16 + clause_bytes + (definite.blocks() + borderline.blocks()) * 16 + 64
}

impl RecordOrder for NativeSource<'_> {
    /// Its record lists are the host's (`RidList`, ascending ids), or the
    /// window's table's as the page read adjusted it (`with_held`), still
    /// ascending.
    fn records_in_id_order(&self) -> bool {
        true
    }

    fn known_records(&self, table: u64) -> Option<Arc<[u64]>> {
        self.tables.borrow().get(&table).cloned()
    }

    fn query_related_index(
        &self,
        table: u64,
        checks: &[FieldIndex],
        wire0_clauses: Vec<RelatedClause>,
        clauses: &dyn Fn(u64) -> Option<Vec<RelatedClause>>,
        all_exact: bool,
    ) -> Result<IndexAnswer, CalcError> {
        const MAX_RELATED_QUERY_CACHE: usize = 256;
        const MAX_RELATED_QUERY_CACHE_BYTES: usize = 1 << 20;
        self.check_sort_read()?;
        let cache_key = (table, checks.to_vec(), wire0_clauses, all_exact);
        if let Some((definite, borderline)) = self.related_queries.borrow().get(&cache_key) {
            return Ok(IndexAnswer::Found(definite.clone(), borderline.clone()));
        }
        let found = self.with_table(table, |session, wire| {
            let Some(clauses) = clauses(wire) else {
                return Ok(None);
            };
            crate::found::indexed_related_query(session, wire, checks, &clauses, all_exact)
        })?;
        match found {
            Some((definite, borderline)) => {
                if self.related_limit.is_some() {
                    self.charge_related_ids(definite.len().saturating_add(borderline.len()))?;
                }
                let entry_bytes =
                    related_query_entry_bytes(&cache_key.1, &cache_key.2, &definite, &borderline);
                let next_bytes = self.related_queries_bytes.get().saturating_add(entry_bytes);
                let mut cache = self.related_queries.borrow_mut();
                if cache.len() < MAX_RELATED_QUERY_CACHE
                    && next_bytes <= MAX_RELATED_QUERY_CACHE_BYTES
                {
                    self.related_queries_bytes.set(next_bytes);
                    cache.insert(cache_key, (definite.clone(), borderline.clone()));
                }
                Ok(IndexAnswer::Found(definite, borderline))
            }
            None => Ok(IndexAnswer::Unavailable),
        }
    }
}

/// `ids`, records of `table`, in creation order. A list the source holds
/// orders and filters them, as before: the one the page read keeps leaves
/// out the records the open transaction deleted, which the host's index
/// still lists. Without one, where the source lists records in id order,
/// the ids are sorted rather than the whole list read: the list it would
/// read is the host's, of the same records as its index (#1100).
fn creation_order<S: CalcSource + RecordOrder + ?Sized>(
    source: &S,
    table: u64,
    ids: &BTreeSet<u64>,
) -> Result<Vec<u64>, CalcError> {
    let all = match source.known_records(table) {
        Some(all) => all,
        None if source.records_in_id_order() => return Ok(ids.iter().copied().collect()),
        None => source.records(table)?,
    };
    Ok(all.iter().copied().filter(|id| ids.contains(id)).collect())
}

fn stored_match_field(field: &FieldDef) -> bool {
    field.class != FieldClass::Summary && !field.is_unstored_calculation()
}

fn values(
    field: &FieldDef,
    record: Option<&RecordValues>,
    globals: Option<&RecordValues>,
) -> Vec<Value> {
    let store = if field.global { globals } else { record };
    (1..=field.repetitions)
        .filter_map(|repetition| store?.get(field.id, repetition))
        .filter(|value| !value.is_empty())
        .cloned()
        .collect()
}

/// The text [`CalcSource::lookup`] finds `value` by, or `None` where one
/// whole-value lookup cannot stand for the scan's comparison. A text is
/// looked up by its value-index key, not read as a find, so characters a
/// find reads as operators (`#`, `.`, `=`, quotes) are its own (#1068). An
/// empty text, edge spaces, and line breaks or other control characters
/// keep the scan. A multiline source needs the union of its lines'
/// candidates, which one lookup cannot supply.
fn lookup_text(value: &Value, kind: ValueType, cx: &Ctx) -> Option<String> {
    match (kind, value) {
        (ValueType::Text, Value::Text(_)) => {
            let text = value.to_text(cx).into_string();
            if text.is_empty()
                || text.trim() != text
                || text
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
                // Finder operands have one-byte lengths.
                || om_collate::text_key(&text).len() > 253
            {
                None
            } else {
                Some(text)
            }
        }
        (ValueType::Date, Value::Date(date) | Value::DateText(date, _)) => {
            Some(date.format(cx.locale))
        }
        (ValueType::Number, Value::Number(number) | Value::NumberText(number, _)) => {
            let integer = number.to_i64()?;
            if number.compare(&Number::from_i64(integer)) != Some(std::cmp::Ordering::Equal) {
                return None;
            }
            let text = integer.to_string();
            numeric_lookup_criterion(&text)?;
            Some(text)
        }
        _ => None,
    }
}

/// What one JoinProjection gave ([`NativeSource::join_candidates`]): its
/// answer, or that its program would not fit one request.
enum Joined {
    Answer(Option<om_hbam::RidList>),
    TooBig,
}

/// One match key of a record, as its own find would look it up
/// ([`lookup_text`]): a text's whole-value key, or a whole number's
/// neighborhood `n - 1 ... n + 1` ([`numeric_lookup_criterion`]).
enum JoinKey {
    Text(Vec<u8>),
    Number(i64),
}

impl JoinKey {
    /// Whether this key's own find would list a record holding `value`:
    /// the same text key, or a number within the neighborhood. A record
    /// another record's key brought along is kept only so.
    fn selects(&self, value: &Value) -> bool {
        match self {
            JoinKey::Text(key) => {
                matches!(value, Value::Text(text) | Value::InvalidDate(text) if text.as_str()
                    .split(om_query::keys::VALUE_SEPARATORS)
                    .any(|line| !line.is_empty() && om_collate::text_key(line.trim()) == *key))
            }
            JoinKey::Number(n) => match value {
                Value::Number(number) | Value::NumberText(number, _) => {
                    number.compare(&Number::from_i64(n - 1)) != Some(std::cmp::Ordering::Less)
                        && number.compare(&Number::from_i64(n + 1))
                            != Some(std::cmp::Ordering::Greater)
                }
                _ => false,
            },
        }
    }
}

/// A batch's candidates by what their index field holds, so that a record
/// visits only those its keys could select ([`JoinKey::selects`] still
/// decides): positions in creation order by text key, and by a number's
/// whole part toward zero (one in `n - 1 ... n + 1` has `n - 1`, `n` or
/// `n + 1`).
#[derive(Default)]
struct Shelves {
    text: std::collections::HashMap<Vec<u8>, Vec<usize>>,
    number: std::collections::HashMap<i64, Vec<usize>>,
}

impl Shelves {
    fn of<'a>(
        candidates: &[(u64, Option<Arc<RecordValues>>)],
        index: &FieldDef,
        keys: impl Iterator<Item = &'a JoinKey>,
    ) -> Self {
        let mut shelves = Shelves::default();
        // Only store lines requested by this batch. Repeated lines or
        // repetitions of a key need one position per candidate.
        for key in keys {
            if let JoinKey::Text(key) = key {
                shelves.text.entry(key.clone()).or_default();
            }
        }
        for (at, (_, row)) in candidates.iter().enumerate() {
            for value in values(index, row.as_deref(), None) {
                match &value {
                    Value::Text(text) | Value::InvalidDate(text) => {
                        for line in text
                            .as_str()
                            .split(om_query::keys::VALUE_SEPARATORS)
                            .filter(|s| !s.is_empty())
                        {
                            if let Some(positions) =
                                shelves.text.get_mut(&om_collate::text_key(line.trim()))
                            {
                                if positions.last() != Some(&at) {
                                    positions.push(at);
                                }
                            }
                        }
                    }
                    Value::Number(number) | Value::NumberText(number, _) => {
                        if let Some(whole) = number.to_i64() {
                            shelves.number.entry(whole).or_default().push(at);
                        }
                    }
                    _ => {}
                }
            }
        }
        shelves
    }

    /// The positions `keys` could select, ascending (creation order).
    fn positions(&self, keys: &[JoinKey]) -> Vec<usize> {
        let mut at = Vec::new();
        for key in keys {
            match key {
                JoinKey::Text(key) => at.extend(self.text.get(key).into_iter().flatten()),
                JoinKey::Number(n) => {
                    // Two wider: the comparison rounds to the display
                    // precision, the whole part does not.
                    for whole in n - 2..=n + 2 {
                        at.extend(self.number.get(&whole).into_iter().flatten());
                    }
                }
            }
        }
        at.sort_unstable();
        at.dedup();
        at
    }
}

/// [`JoinKey`] of `value`, or `None` where its own lookup could not stand
/// for the scan either ([`lookup_text`]).
fn join_key(value: &Value, kind: ValueType, cx: &Ctx) -> Option<JoinKey> {
    let text = lookup_text(value, kind, cx)?;
    match kind {
        // A key the index holds only the start of makes the record's own
        // find approximate, which leaves it to the scan.
        ValueType::Text => Some(om_collate::text_key(&text))
            .filter(|key| key.len() < om_collate::INDEX_KEY_LIMIT)
            .map(JoinKey::Text),
        // lookup_text gave a whole number of at least 1; its shelves reach
        // two past the neighborhood.
        ValueType::Number => text
            .parse::<i64>()
            .ok()
            .filter(|n| n.checked_add(2).is_some())
            .map(JoinKey::Number),
        _ => None,
    }
}

/// A join source row's match keys: under [`LOW`] the text keys or each
/// number's lower bound, under [`HIGH`] each number's upper bound.
fn join_row(keys: &[JoinKey]) -> Vec<(u64, Vec<Vec<u8>>)> {
    let mut low = Vec::new();
    let mut high = Vec::new();
    for key in keys {
        match key {
            JoinKey::Text(key) => low.push(key.clone()),
            JoinKey::Number(n) => {
                if let (Some(a), Some(b)) = (
                    om_collate::number_key(&(n - 1).to_string()),
                    om_collate::number_key(&(n + 1).to_string()),
                ) {
                    low.push(a);
                    high.push(b);
                }
            }
        }
    }
    let mut row = vec![(LOW, low)];
    if !high.is_empty() {
        row.push((HIGH, high));
    }
    row
}

/// Number `=` rounds to the operands' display precision. A tiny fraction
/// can therefore compare equal to an integer while having a distinct
/// index key. Use established whole-number bounds around the value and
/// retain the existing exact comparison after downloading candidates.
/// No fraction or negative-number key encoding is assumed here.
pub(super) fn numeric_lookup_criterion(text: &str) -> Option<String> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let integer: i64 = text.parse().ok()?;
    let low = integer.checked_sub(1).filter(|n| *n >= 0)?;
    let high = integer.checked_add(1)?;
    Some(format!("{low}...{high}"))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use om_data::calc::{Date, Locale};
    use om_data::host::{related_by_scan, JoinPredicate, MemorySource, RelationshipDef};

    use super::*;

    const PARENT: u64 = 0x8001;
    const CHILD: u64 = 0x8002;
    const FROM: u64 = 0xd00001;
    const TO: u64 = 0xd00002;

    struct Source {
        data: MemorySource,
        candidates: BTreeMap<String, Option<Arc<[u64]>>>,
        reads: RefCell<Vec<(u64, u64)>>,
        lookups: RefCell<Vec<String>>,
        /// The tables whose record lists were read.
        listed: RefCell<Vec<u64>>,
    }

    /// Its records are in insertion order, which the fixtures make differ
    /// from id order to check that creation order is kept.
    impl RecordOrder for Source {
        fn records_in_id_order(&self) -> bool {
            false
        }

        fn known_records(&self, _table: u64) -> Option<Arc<[u64]>> {
            None
        }
    }

    impl CalcSource for Source {
        fn record(&self, table: u64, record: u64) -> Result<Option<Arc<RecordValues>>, CalcError> {
            self.reads.borrow_mut().push((table, record));
            self.data.record(table, record)
        }

        fn records(&self, table: u64) -> Result<Arc<[u64]>, CalcError> {
            self.listed.borrow_mut().push(table);
            self.data.records(table)
        }

        fn globals(&self, table: u64) -> Result<Arc<RecordValues>, CalcError> {
            self.data.globals(table)
        }

        fn lookup(
            &self,
            _table: u64,
            _field: u64,
            text: &str,
        ) -> Result<Option<Arc<[u64]>>, CalcError> {
            self.lookups.borrow_mut().push(text.into());
            Ok(self.candidates.get(text).cloned().flatten())
        }
    }

    /// A source keeping a scan's match values up to `budget` bytes, as the
    /// window's does (#804).
    struct Keeping<'a> {
        data: &'a MemorySource,
        budget: usize,
        kept: RefCell<Option<(om_data::host::ScanRows, usize)>>,
        /// How many times a table's record list was read.
        listed: std::cell::Cell<usize>,
    }

    impl CalcSource for Keeping<'_> {
        fn record(&self, table: u64, record: u64) -> Result<Option<Arc<RecordValues>>, CalcError> {
            self.data.record(table, record)
        }

        fn records(&self, table: u64) -> Result<Arc<[u64]>, CalcError> {
            self.listed.set(self.listed.get() + 1);
            self.data.records(table)
        }

        fn globals(&self, table: u64) -> Result<Arc<RecordValues>, CalcError> {
            self.data.globals(table)
        }

        fn scan_rows(&self, _table: u64, _fields: &[u64]) -> Option<om_data::host::ScanRows> {
            self.kept
                .borrow()
                .as_ref()
                .map(|(rows, _)| Arc::clone(rows))
        }

        fn scan_keep_budget(&self) -> usize {
            self.budget
        }

        fn keep_scan_rows(
            &self,
            _table: u64,
            _fields: &[u64],
            rows: om_data::host::ScanRows,
            bytes: usize,
        ) {
            *self.kept.borrow_mut() = Some((rows, bytes));
        }
    }

    fn fixture() -> (CalcSchema, Source) {
        fixture_with(RelationshipDef::new(
            1,
            FROM,
            TO,
            vec![JoinPredicate {
                op: JoinOp::Equal,
                left: 1,
                right: 1,
            }],
        ))
    }

    fn fixture_with(relationship: RelationshipDef) -> (CalcSchema, Source) {
        let mut schema = CalcSchema::new("Related", Locale::en_us());
        schema.add_table(PARENT, "Parent");
        schema.add_table(CHILD, "Child");
        schema.add_occurrence(FROM, "Parent", PARENT);
        schema.add_occurrence(TO, "Child", CHILD);
        schema.add_field(
            PARENT,
            FieldDef::data(1, "Key", ValueType::Text).with_repetitions(3),
        );
        let mut key = FieldDef::data(1, "Key", ValueType::Text).with_repetitions(2);
        key.options = 0x8000_0000;
        schema.add_field(CHILD, key);
        schema.add_relationship(relationship);
        let mut data = MemorySource::new();
        let mut parent = RecordValues::default();
        parent.set(1, 1, Value::text("A"));
        parent.set(1, 2, Value::text("B"));
        parent.set(1, 3, Value::text(""));
        data.put_record(PARENT, 1, parent);
        // Deliberately use creation order different from numeric RID order.
        for (id, text, second) in [(30, "A", ""), (10, "wrong", "B"), (20, "A\rB", "")] {
            let mut row = RecordValues::default();
            row.set(1, 1, Value::text(text));
            row.set(1, 2, Value::text(second));
            data.put_record(CHILD, id, row);
        }
        // A related set does not inherit the window's omitted records.
        data.set_found_set(TO, &[20], None);
        let candidates: BTreeMap<String, Option<Arc<[u64]>>> = BTreeMap::from([
            ("A".into(), Some(Arc::from([20, 30]))),
            ("B".into(), Some(Arc::from([10, 20]))),
        ]);
        (
            schema,
            Source {
                data,
                candidates,
                reads: RefCell::default(),
                lookups: RefCell::default(),
                listed: RefCell::default(),
            },
        )
    }

    fn today() -> Date {
        Date::from_ymd(2026, 10, 29).unwrap()
    }

    /// A scan offers its match values when they fit the source's budget,
    /// with a global target field's values read once rather than copied
    /// into every row, and the next scan matches against them (#804).
    #[test]
    fn a_scan_keeps_match_values_within_its_budget_and_globals_once() {
        let (mut schema, mut source) = fixture_with(RelationshipDef::new(
            1,
            FROM,
            TO,
            vec![
                JoinPredicate {
                    op: JoinOp::Equal,
                    left: 1,
                    right: 1,
                },
                JoinPredicate {
                    op: JoinOp::Equal,
                    left: 1,
                    right: 2,
                },
            ],
        ));
        schema.add_field(
            CHILD,
            FieldDef::data(2, "gKey", ValueType::Text).with_global(true),
        );
        let mut globals = RecordValues::default();
        globals.set(2, 1, Value::text("B"));
        source.data.set_globals(CHILD, globals);
        let cx = Ctx::new(&schema.locale, today());
        let keeping = |budget| Keeping {
            data: &source.data,
            budget,
            kept: RefCell::default(),
            listed: Default::default(),
        };
        let roomy = keeping(1 << 20);
        let scan = |source: &Keeping| related_by_scan(source, &schema, FROM, 1, TO, &cx).unwrap();
        assert_eq!(&*scan(&roomy), &[30, 10, 20]);
        let (rows, bytes) = roomy.kept.borrow().clone().expect("the scan was kept");
        assert_eq!(
            rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [30, 10, 20]
        );
        assert!(rows.iter().all(|(_, values)| values[1].is_empty()));
        assert_eq!(
            bytes,
            rows.iter()
                .map(|(_, values)| om_data::host::scan_values_bytes(values))
                .sum::<usize>()
        );
        assert_eq!(&*scan(&roomy), &[30, 10, 20]);
        assert_eq!(roomy.listed.get(), 1, "the second scan reads no records");
        // One byte short of what they hold: nothing is kept.
        let tight = keeping(bytes - 1);
        assert_eq!(&*scan(&tight), &[30, 10, 20]);
        assert!(tight.kept.borrow().is_none());
    }

    #[test]
    fn indexed_repetitions_filter_supersets_and_preserve_creation_order() {
        let (schema, mut source) = fixture();
        // 20 matches both lines but occurs only once. 40 is a false
        // positive from the index and must still fail the comparison.
        let mut other = RecordValues::default();
        other.set(1, 1, Value::text("AB"));
        source.data.put_record(CHILD, 40, other);
        source
            .candidates
            .insert("A".into(), Some(Arc::from([40, 20, 30])));
        let cx = Ctx::new(&schema.locale, today());
        let result = indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .unwrap();
        assert_eq!(&*result, &[30, 10, 20]);
        assert_eq!(
            result,
            related_by_scan(&source.data, &schema, FROM, 1, TO, &cx).unwrap()
        );
        assert_eq!(&*source.lookups.borrow(), &["A", "B"]);
    }

    #[test]
    fn a_calculated_source_key_uses_the_stored_targets_index() {
        use om_data::formula::{self, Formula, Key};
        let (mut schema, mut source) = fixture_with(RelationshipDef::new(
            1,
            FROM,
            TO,
            vec![JoinPredicate {
                op: JoinOp::Equal,
                left: 4,
                right: 1,
            }],
        ));
        let formula = {
            let mut context = formula::Context::new(schema.names());
            context.occurrence = Some(FROM);
            Formula {
                context: Some(Key::from_id(FROM)),
                formatted: None,
                polish: formula::compile("Key", &context).unwrap().expr,
            }
        };
        schema.add_field(
            PARENT,
            FieldDef::calculation(4, "Calculated key", ValueType::Text, formula, false)
                .with_repetitions(3),
        );
        for id in 100..1000 {
            let mut row = RecordValues::default();
            row.set(1, 1, Value::text("unrelated"));
            source.data.put_record(CHILD, id, row);
        }
        let cx = Ctx::new(&schema.locale, today());
        let result = indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .unwrap();
        assert_eq!(&*result, &[30, 10, 20]);
        assert_eq!(
            result,
            related_by_scan(&source.data, &schema, FROM, 1, TO, &cx).unwrap()
        );
        assert_eq!(&*source.lookups.borrow(), &["A", "B"]);
        assert!(source
            .reads
            .borrow()
            .iter()
            .all(|(t, r)| *t != CHILD || *r < 100));
    }

    #[test]
    fn numeric_candidates_keep_alternate_text_and_rounding_matches_without_scanning() {
        let (mut schema, mut source) = fixture();
        schema.add_field(PARENT, FieldDef::data(1, "Ref", ValueType::Number));
        let mut field = FieldDef::data(1, "Ref", ValueType::Number);
        field.options = 0x8000_0000;
        schema.add_field(CHILD, field);
        let cx = Ctx::new(&schema.locale, today());
        let numeric = |text| om_data::host::stored_value(text, ValueType::Number, &cx);
        let mut parent = RecordValues::default();
        parent.set(1, 1, numeric("0250000.00"));
        source.data.put_record(PARENT, 1, parent);
        for (id, text) in [
            (30, "250000"),
            (10, "250000.0"),
            (20, "250001"),
            (40, "250000.00000000000000001"),
            (50, "249999"),
        ] {
            let mut row = RecordValues::default();
            let value = if id == 40 {
                // A computed number can retain guard digits beyond its
                // display precision; `=` rounds them away.
                let guard = Number::from_i64(1)
                    .div(&Number::from_i64(100_000_000_000_000_000), 16)
                    .unwrap();
                Value::Number(Number::from_i64(250000).add(&guard, 16))
            } else {
                numeric(text)
            };
            row.set(1, 1, value);
            source.data.put_record(CHILD, id, row);
        }
        for id in 100..10_000 {
            let mut row = RecordValues::default();
            row.set(1, 1, numeric("990000"));
            source.data.put_record(CHILD, id, row);
        }
        source.candidates.clear();
        source
            .candidates
            .insert("250000".into(), Some(Arc::from([30, 10, 20, 40, 50])));
        let actual = indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .unwrap();
        assert_eq!(&*actual, &[30, 10, 40]);
        assert_eq!(
            actual,
            related_by_scan(&source.data, &schema, FROM, 1, TO, &cx).unwrap()
        );
        assert_eq!(&*source.lookups.borrow(), &["250000"]);
        assert!(source
            .reads
            .borrow()
            .iter()
            .all(|(t, r)| *t != CHILD || *r < 100));
    }

    #[test]
    fn numeric_lookup_uses_only_proven_whole_number_bounds() {
        let locale = Locale::en_us();
        let cx = Ctx::new(&locale, today());
        assert_eq!(
            numeric_lookup_criterion("250000").as_deref(),
            Some("249999...250001")
        );
        for text in ["0", "-1", "3.25", "", "?", "1e9", "9223372036854775807"] {
            assert!(numeric_lookup_criterion(text).is_none(), "{text}");
        }
        for text in ["0", "-1", "3.25", "", "?", "9223372036854775808"] {
            let value = om_data::host::stored_value(text, ValueType::Number, &cx);
            assert!(
                lookup_text(&value, ValueType::Number, &cx).is_none(),
                "{text}"
            );
        }
        assert_eq!(
            lookup_text(
                &om_data::host::stored_value("0250000.00", ValueType::Number, &cx),
                ValueType::Number,
                &cx
            )
            .as_deref(),
            Some("250000")
        );
    }

    #[test]
    fn only_index_candidates_are_read() {
        let (schema, mut source) = fixture();
        for id in 100..10_000 {
            let mut row = RecordValues::default();
            row.set(1, 1, Value::text("unrelated"));
            source.data.put_record(CHILD, id, row);
        }
        let cx = Ctx::new(&schema.locale, today());
        let result = indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .unwrap();
        assert_eq!(&*result, &[30, 10, 20]);
        assert_eq!(
            &*source.reads.borrow(),
            &[(PARENT, 1), (CHILD, 30), (CHILD, 10), (CHILD, 20)]
        );
    }

    #[test]
    fn unsupported_lookup_discards_every_partial_result() {
        let (schema, mut source) = fixture();
        source.candidates.insert("B".into(), None);
        let cx = Ctx::new(&schema.locale, today());
        assert!(indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .is_none());
        assert_eq!(&*source.reads.borrow(), &[(PARENT, 1)]);
    }

    #[test]
    fn global_match_values_and_empty_values_follow_the_scan() {
        let (mut schema, mut source) = fixture();
        schema.add_field(
            PARENT,
            FieldDef::data(1, "Key", ValueType::Text).with_global(true),
        );
        let mut globals = RecordValues::default();
        globals.set(1, 1, Value::text("B"));
        source.data.set_globals(PARENT, globals);
        let cx = Ctx::new(&schema.locale, today());
        assert_eq!(
            indexed_related(&source, &schema, FROM, 1, TO, &cx)
                .unwrap()
                .unwrap(),
            related_by_scan(&source.data, &schema, FROM, 1, TO, &cx).unwrap()
        );
        source.data.set_globals(PARENT, RecordValues::default());
        source.lookups.borrow_mut().clear();
        assert!(indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .unwrap()
            .is_empty());
        assert!(source.lookups.borrow().is_empty());

        // In the two-key trial the related Number was visible even
        // when the calculated key was empty. The indexed control
        // with the same empty key returned no record. Reads keep both
        // equalities for what the trial did not vary: the relationship
        // stored from the related side, and a first key with the
        // replacement bit
        // ([#1444](https://github.com/OpenMaker-Dev/openmaker/issues/1444)).
        use om_data::formula::{self, Formula, Key};
        for ((left, right), key_options) in [((FROM, TO), 0), ((TO, FROM), 0), ((FROM, TO), 0x80)] {
            let measured = left == FROM && key_options == 0;
            let (mut schema, source) = fixture_with(RelationshipDef::new(
                1,
                left,
                right,
                vec![
                    JoinPredicate {
                        op: JoinOp::Equal,
                        left: 1,
                        right: 1,
                    },
                    JoinPredicate {
                        op: JoinOp::Equal,
                        left: 2,
                        right: 2,
                    },
                ],
            ));
            let mut key = FieldDef::data(1, "Key", ValueType::Text);
            key.options = key_options;
            schema.add_field(PARENT, key);
            let mut first = FieldDef::data(1, "Key", ValueType::Text);
            first.options = 0x8000_0000;
            schema.add_field(CHILD, first);
            schema.add_field(PARENT, FieldDef::data(3, "Tokens", ValueType::Text));
            let formula = {
                let mut context = formula::Context::new(schema.names());
                context.occurrence = Some(FROM);
                Formula {
                    context: Some(Key::from_id(FROM)),
                    formatted: None,
                    polish: formula::compile("Tokens", &context).unwrap().expr,
                }
            };
            let mut calc = FieldDef::calculation(2, "Token", ValueType::Text, formula, true);
            calc.options = 0x8000_0000;
            schema.add_field(PARENT, calc);
            for (options, expected) in
                [(0xa000_0000, &[][..]), (0x10000, &[]), (0x10004, &[30, 20])]
            {
                let expected: &[u64] = if measured { expected } else { &[] };
                let mut gate =
                    FieldDef::data(2, "Gate", ValueType::Text).with_global(options != 0xa000_0000);
                gate.options = options;
                schema.add_field(CHILD, gate);
                let cx = Ctx::new(&schema.locale, today());
                assert_eq!(
                    &*related_by_scan(&source.data, &schema, FROM, 1, TO, &cx).unwrap(),
                    expected
                );
                assert_eq!(
                    &*indexed_related(&source, &schema, FROM, 1, TO, &cx)
                        .unwrap()
                        .unwrap(),
                    expected
                );
                assert_eq!(
                    &*resolve_related(&source, &schema, FROM, 1, TO, &cx).unwrap(),
                    expected
                );
                assert_eq!(
                    resolve_related_first(&source, &schema, FROM, 1, TO, &cx).unwrap(),
                    expected.first().copied()
                );
            }
            let predicates = |from, to| {
                schema.related_read_path(from, to).unwrap()[0]
                    .predicates
                    .len()
            };
            assert_eq!(schema.path(FROM, TO).unwrap()[0].predicates.len(), 2);
            assert_eq!(predicates(FROM, TO), if measured { 1 } else { 2 });
            assert_eq!(predicates(TO, FROM), 2);
        }
    }

    #[test]
    fn unsupported_fields_leave_the_scan_untouched() {
        for field in [
            FieldDef::data(1, "Key", ValueType::Text), // no index
            FieldDef {
                // A word index alone: whole-value finds read the value index.
                options: 0x2000_0000,
                ..FieldDef::data(1, "Key", ValueType::Text)
            },
            FieldDef {
                options: 0x8000_0000,
                language: 25, // German index keys
                ..FieldDef::data(1, "Key", ValueType::Text)
            },
            FieldDef {
                options: 0x8000_0000,
                ..FieldDef::data(1, "Key", ValueType::Number)
            },
            FieldDef {
                options: 0x8000_0000,
                class: FieldClass::Calculation,
                stored: false,
                ..FieldDef::data(1, "Key", ValueType::Text)
            },
        ] {
            let (mut schema, source) = fixture();
            schema.add_field(CHILD, field);
            let cx = Ctx::new(&schema.locale, today());
            assert!(indexed_related(&source, &schema, FROM, 1, TO, &cx)
                .unwrap()
                .is_none());
            assert!(source.reads.borrow().is_empty());
            assert!(source.lookups.borrow().is_empty());
        }
    }

    #[test]
    fn sorted_relationships_order_only_matching_index_candidates() {
        use om_scripts::specs::{SortEntry, SortSpec, SpecField};
        let mut relation = RelationshipDef::new(
            1,
            FROM,
            TO,
            vec![JoinPredicate {
                op: JoinOp::Equal,
                left: 1,
                right: 1,
            }],
        );
        relation.sort_right = Some(SortSpec {
            keep_sorted: true,
            blanks_last: false,
            fields: vec![SortEntry {
                field: SpecField {
                    occurrence: Some(TO),
                    field: 1,
                    repetition: 1,
                },
                summary: None,
                value_list: None,
                descending: true,
                locale: 0,
            }],
        });
        let (schema, mut source) = fixture_with(relation);
        for id in 100..10_000 {
            let mut row = RecordValues::default();
            row.set(1, 1, Value::text("unrelated"));
            source.data.put_record(CHILD, id, row);
        }
        let cx = Ctx::new(&schema.locale, today());
        let actual = indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .unwrap();
        assert_eq!(&*actual, &[10, 20, 30]);
        assert_eq!(
            actual,
            related_by_scan(&source.data, &schema, FROM, 1, TO, &cx).unwrap()
        );
        assert!(source
            .reads
            .borrow()
            .iter()
            .all(|(t, r)| *t != CHILD || *r < 100));
    }

    const GRAND: u64 = 0x8003;
    const FAR: u64 = 0xd00003;

    fn descending(occurrence: u64, field: u64) -> om_scripts::specs::SortSpec {
        use om_scripts::specs::{SortEntry, SortSpec, SpecField};
        SortSpec {
            keep_sorted: true,
            blanks_last: false,
            fields: vec![SortEntry {
                field: SpecField {
                    occurrence: Some(occurrence),
                    field,
                    repetition: 1,
                },
                summary: None,
                value_list: None,
                descending: true,
                locale: 0,
            }],
        }
    }

    /// The single-hop fixture, then `TO` → `FAR` over `predicate` from
    /// Child::Link (2) to an indexed Grandchild::Link (1). Parent 1 relates
    /// children 30 (L1), 10 (L2) and 20 (L1, matching both A and B). Each
    /// hop may sort its records descending by the destination's Rank (3).
    fn path_fixture(predicate: JoinPredicate, sorts: (bool, bool)) -> (CalcSchema, Source) {
        let mut first = RelationshipDef::new(
            1,
            FROM,
            TO,
            vec![JoinPredicate {
                op: JoinOp::Equal,
                left: 1,
                right: 1,
            }],
        );
        first.sort_right = sorts.0.then(|| descending(TO, 3));
        let (mut schema, mut source) = fixture_with(first);
        schema.add_table(GRAND, "Grandchild");
        schema.add_occurrence(FAR, "Grandchild", GRAND);
        schema.add_field(CHILD, FieldDef::data(2, "Link", ValueType::Text));
        schema.add_field(CHILD, FieldDef::data(3, "Rank", ValueType::Number));
        let mut link = FieldDef::data(1, "Link", ValueType::Text);
        link.options = 0x8000_0000;
        schema.add_field(GRAND, link);
        schema.add_field(GRAND, FieldDef::data(3, "Rank", ValueType::Number));
        let mut second = RelationshipDef::new(2, TO, FAR, vec![predicate]);
        second.sort_right = sorts.1.then(|| descending(FAR, 3));
        schema.add_relationship(second);
        let row = |values: &[(u64, u32, Value)]| {
            let mut row = RecordValues::default();
            for (field, repetition, value) in values {
                row.set(*field, *repetition, value.clone());
            }
            row
        };
        let number = |n| Value::Number(Number::from_i64(n));
        for (id, key, second, link, rank) in [
            (30, "A", "", "L1", 1),
            (10, "wrong", "B", "L2", 3),
            (20, "A\rB", "", "L1", 2),
        ] {
            let values = [
                (1, 1, Value::text(key)),
                (1, 2, Value::text(second)),
                (2, 1, Value::text(link)),
                (3, 1, number(rank)),
            ];
            source.data.put_record(CHILD, id, row(&values));
        }
        // Creation order differs from record id order; 9 is a candidate
        // the index offers for L1 that does not match.
        for (id, link, rank) in [(7, "L2", 1), (5, "L1", 3), (9, "L3", 4), (6, "L1", 2)] {
            let values = [(1, 1, Value::text(link)), (3, 1, number(rank))];
            source.data.put_record(GRAND, id, row(&values));
        }
        for id in 100..2000 {
            let values = [(1, 1, Value::text("unrelated"))];
            source.data.put_record(GRAND, id, row(&values));
        }
        source
            .candidates
            .insert("L1".into(), Some(Arc::from([5, 6, 9])));
        source.candidates.insert("L2".into(), Some(Arc::from([7])));
        (schema, source)
    }

    fn link() -> JoinPredicate {
        JoinPredicate {
            op: JoinOp::Equal,
            left: 2,
            right: 1,
        }
    }

    #[test]
    fn multi_hop_paths_narrow_every_hop_and_match_the_scan() {
        for (sorts, expected) in [
            ((false, false), [7, 5, 6]),
            // Only the last relationship's sort orders the set.
            ((true, false), [7, 5, 6]),
            ((false, true), [5, 6, 7]),
            ((true, true), [5, 6, 7]),
        ] {
            let (schema, source) = path_fixture(link(), sorts);
            let cx = Ctx::new(&schema.locale, today());
            let result = indexed_related(&source, &schema, FROM, 1, FAR, &cx)
                .unwrap()
                .unwrap();
            assert_eq!(&*result, &expected, "{sorts:?}");
            assert_eq!(
                result,
                related_by_scan(&source.data, &schema, FROM, 1, FAR, &cx).unwrap(),
                "{sorts:?}"
            );
            // Both 20 and 30 lead to L1. Each is visited once and
            // their common destinations appear only once in the set.
            assert_eq!(&*source.lookups.borrow(), &["A", "B", "L2", "L1", "L1"]);
            assert!(
                source
                    .reads
                    .borrow()
                    .iter()
                    .all(|&(table, record)| table != GRAND || [5, 6, 7, 9].contains(&record)),
                "{sorts:?}"
            );
        }
    }

    #[test]
    fn an_empty_middle_hop_relates_nothing_without_reading_the_last_table() {
        let (schema, mut source) = path_fixture(link(), (false, true));
        let mut parent = RecordValues::default();
        parent.set(1, 1, Value::text("Z"));
        source.data.put_record(PARENT, 1, parent);
        source.candidates.insert("Z".into(), Some(Arc::from([])));
        let cx = Ctx::new(&schema.locale, today());
        let result = indexed_related(&source, &schema, FROM, 1, FAR, &cx)
            .unwrap()
            .unwrap();
        assert!(result.is_empty());
        assert_eq!(
            result,
            related_by_scan(&source.data, &schema, FROM, 1, FAR, &cx).unwrap()
        );
        assert_eq!(&*source.lookups.borrow(), &["Z"]);
        assert_eq!(&*source.reads.borrow(), &[(PARENT, 1)]);
        assert!(!source.listed.borrow().contains(&GRAND));
    }

    #[test]
    fn a_hop_the_index_cannot_answer_leaves_the_whole_path_to_the_scan() {
        let not_equal = JoinPredicate {
            op: JoinOp::NotEqual,
            ..link()
        };
        let (schema, source) = path_fixture(not_equal, (false, false));
        let cx = Ctx::new(&schema.locale, today());
        assert!(indexed_related(&source, &schema, FROM, 1, FAR, &cx)
            .unwrap()
            .is_none());
        // The same for a key the last table's index cannot narrow.
        let (schema, mut source) = path_fixture(link(), (false, false));
        source.candidates.insert("L1".into(), None);
        assert!(indexed_related(&source, &schema, FROM, 1, FAR, &cx)
            .unwrap()
            .is_none());
    }

    #[test]
    fn resolve_related_uses_index_for_earlier_hops_and_scans_only_the_unindexed_hop() {
        let not_equal = JoinPredicate {
            op: JoinOp::NotEqual,
            ..link()
        };
        let (schema, source) = path_fixture(not_equal, (false, false));
        let cx = Ctx::new(&schema.locale, today());
        let actual = resolve_related(&source, &schema, FROM, 1, FAR, &cx).unwrap();
        let expected = related_by_scan(&source.data, &schema, FROM, 1, FAR, &cx).unwrap();
        assert_eq!(actual, expected);
        // Hop 1 (Parent -> Child) used the index: only the matched child rows
        // were read, never the other rows of Child; Hop 2 scanned Grand.
        assert!(source.listed.borrow().contains(&GRAND));
        let mut child_reads: Vec<u64> = source
            .reads
            .borrow()
            .iter()
            .filter(|(table, _)| *table == CHILD)
            .map(|(_, id)| *id)
            .collect();
        child_reads.sort_unstable();
        child_reads.dedup();
        assert_eq!(child_reads, [10, 20, 30]);
    }

    #[test]
    fn a_cartesian_hop_lists_its_destination_without_reading_it() {
        let cartesian = JoinPredicate {
            op: JoinOp::Cartesian,
            ..link()
        };
        let (schema, source) = path_fixture(cartesian, (false, false));
        let cx = Ctx::new(&schema.locale, today());
        let result = indexed_related(&source, &schema, FROM, 1, FAR, &cx)
            .unwrap()
            .unwrap();
        assert_eq!(&result[..4], &[7, 5, 9, 6]);
        assert_eq!(result.len(), 4 + 1900);
        assert_eq!(
            result,
            related_by_scan(&source.data, &schema, FROM, 1, FAR, &cx).unwrap()
        );
        assert!(source
            .reads
            .borrow()
            .iter()
            .all(|&(table, _)| table != GRAND));
    }

    #[test]
    fn a_cartesian_hop_lists_its_destination_once_for_all_incoming_records() {
        let cartesian = JoinPredicate {
            op: JoinOp::Cartesian,
            ..link()
        };
        let (schema, mut source) = path_fixture(cartesian, (false, false));
        // Parent 1 relates 50 more children, each relating every grandchild.
        let mut children = vec![20, 30];
        for id in 3000..3050 {
            let mut row = RecordValues::default();
            row.set(1, 1, Value::text("A"));
            source.data.put_record(CHILD, id, row);
            children.push(id);
        }
        source
            .candidates
            .insert("A".into(), Some(Arc::from(children)));
        let cx = Ctx::new(&schema.locale, today());
        let result = indexed_related(&source, &schema, FROM, 1, FAR, &cx)
            .unwrap()
            .unwrap();
        assert_eq!(result.len(), 4 + 1900);
        assert_eq!(
            result,
            related_by_scan(&source.data, &schema, FROM, 1, FAR, &cx).unwrap()
        );
        // Once for the hop and once for the result's creation order.
        let listed = source.listed.borrow();
        assert_eq!(listed.iter().filter(|&&table| table == GRAND).count(), 2);
    }

    /// An `=` beside a date range (`<=`, `>=`), as a layout's conditional
    /// formats follow to a large related table: the index narrows to the
    /// key's candidates and every predicate decides on them as the scan
    /// does, over repetitions, empty values and the range's bounds. No
    /// other record is read.
    #[test]
    fn an_equal_beside_a_range_reads_its_candidates_and_matches_the_scan() {
        let predicate = |op, left, right| JoinPredicate { op, left, right };
        let (mut schema, mut source) = fixture_with(RelationshipDef::new(
            1,
            FROM,
            TO,
            vec![
                predicate(JoinOp::Equal, 1, 1),
                predicate(JoinOp::LessEqual, 2, 2),
                predicate(JoinOp::GreaterEqual, 3, 2),
            ],
        ));
        schema.add_field(PARENT, FieldDef::data(2, "Start", ValueType::Date));
        schema.add_field(PARENT, FieldDef::data(3, "End", ValueType::Date));
        schema.add_field(
            CHILD,
            FieldDef::data(2, "Due", ValueType::Date).with_repetitions(2),
        );
        let date = |day| Value::Date(Date::from_ymd(2026, 1, day).unwrap());
        let parent = |start: Option<Value>| {
            let mut parent = RecordValues::default();
            parent.set(1, 1, Value::text("A"));
            parent.set(1, 2, Value::text("B"));
            if let Some(start) = start {
                parent.set(2, 1, start);
            }
            parent.set(3, 1, date(10));
            parent
        };
        source.data.put_record(PARENT, 1, parent(Some(date(5))));
        // 30 in range; 10 through its second key and second date; 20
        // without a date; 40 past the range; 50 on its end.
        let mut put = |id: u64, key: &str, dates: &[u32]| {
            let mut row = RecordValues::default();
            row.set(1, 1, Value::text(key));
            if id == 10 {
                row.set(1, 2, Value::text("B"));
            }
            for (repetition, day) in (1..).zip(dates) {
                row.set(2, repetition, date(*day));
            }
            source.data.put_record(CHILD, id, row);
        };
        put(30, "A", &[7]);
        put(10, "wrong", &[2, 9]);
        put(20, "A\rB", &[]);
        put(40, "A", &[12]);
        put(50, "A", &[10]);
        for id in 100..1_000 {
            put(id, "unrelated", &[7]);
        }
        source
            .candidates
            .insert("A".into(), Some(Arc::from([20, 30, 40, 50])));
        let cx = Ctx::new(&schema.locale, today());
        let indexed = indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .unwrap();
        assert_eq!(&*indexed, &[30, 10, 50]);
        assert_eq!(
            indexed,
            related_by_scan(&source.data, &schema, FROM, 1, TO, &cx).unwrap()
        );
        let read: BTreeSet<(u64, u64)> = source.reads.borrow().iter().copied().collect();
        assert_eq!(
            read,
            BTreeSet::from([
                (PARENT, 1),
                (CHILD, 10),
                (CHILD, 20),
                (CHILD, 30),
                (CHILD, 40),
                (CHILD, 50)
            ])
        );
        // An empty Start relates nothing, as in the scan.
        source.data.put_record(PARENT, 1, parent(None));
        let cx = Ctx::new(&schema.locale, today());
        assert!(indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .unwrap()
            .is_empty());
        assert!(related_by_scan(&source.data, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn non_equality_relationships_keep_the_scan() {
        let relation = RelationshipDef::new(
            1,
            FROM,
            TO,
            vec![JoinPredicate {
                op: JoinOp::NotEqual,
                left: 1,
                right: 1,
            }],
        );
        let (schema, source) = fixture_with(relation);
        let cx = Ctx::new(&schema.locale, today());
        assert!(indexed_related(&source, &schema, FROM, 1, TO, &cx)
            .unwrap()
            .is_none());
        assert!(source.reads.borrow().is_empty());
        assert!(source.lookups.borrow().is_empty());
    }

    /// A text is looked up by its index key, find operators and all (#1068);
    /// lines and edge spaces keep the scan.
    #[test]
    fn lookup_text_keeps_find_operators_and_leaves_lines_to_the_scan() {
        let locale = Locale::en_us();
        let cx = Ctx::new(&locale, today());
        for text in ["A\rB", "A\nB", "A\u{2028}B", "A\tB", " A", "A ", ""] {
            assert!(
                lookup_text(&Value::text(text), ValueType::Text, &cx).is_none(),
                "{text:?}"
            );
        }
        assert!(lookup_text(&Value::text("A".repeat(127)), ValueType::Text, &cx).is_none());
        for text in [
            "Job-123 / 4",
            "50#Offset 25.5",
            "A\\B",
            "A*",
            "A...B",
            "\"A\"",
            "=A",
            "#",
        ] {
            assert_eq!(
                lookup_text(&Value::text(text), ValueType::Text, &cx).as_deref(),
                Some(text)
            );
        }
        assert_eq!(
            lookup_text(&Value::Date(today()), ValueType::Date, &cx).as_deref(),
            Some("10/29/2026")
        );
        // An entered short year is display text, not a lookup key: a find
        // must search the already parsed day, independent of today's window.
        assert_eq!(
            lookup_text(
                &Value::DateText(today(), om_data::calc::Text::plain("10/29/26")),
                ValueType::Date,
                &cx
            )
            .as_deref(),
            Some("10/29/2026")
        );
    }
}
