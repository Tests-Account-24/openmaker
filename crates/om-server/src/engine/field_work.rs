//! op73's field work (`Operation::UpdateTable`) and the deferred field work
//! a file is opened with (`Operation::FinishDeferredWork`), through the
//! operations' transaction (docs/server-storage.md 5, "Moving the other
//! readers", item 5; schema-path.md 7.2): the work list read and taken out,
//! values of deleted or retyped fields dropped, values converted to dates or
//! timestamps, container data released, stored calculations recomputed
//! record by record, their container results stored, and field indexes
//! dropped and built.
//!
//! Everything is read through the transaction and changed with its writes,
//! all of them in its upkeep scope (`Transaction::upkeep`): made as the
//! store's own work always made them, in place, asking only the questions
//! it asked, at the points it asked them, of the tree as it stood then
//! (named at each write below). The records are read in pages of a listing
//! of the table's records, each whole, and each record that changes is
//! written whole. While the stored calculations are recomputed, they read
//! container data from the table's library lent to them
//! (`Transaction::lend`), as it stood before any of this recomputation's
//! stores; the results are stored after every record was recomputed, record
//! by record, each from a savepoint (`Transaction::savepoint`) that a
//! refusal of the library's takes that record's stores back to. Draws of
//! the environment, log lines and writes come in the order the store's own
//! work made them.
//!
//! A read that fails is returned, for the operation to answer (a read of the
//! file engine's tree never fails).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use log::{error, warn};
use om_calc::Locale;
use om_data::containers::{self, MemberInfo};
use om_data::rules::recalc::{ContainerResult, Recalculation};
use om_data::rules::RecordEnvironment;
use om_hbam::slot::{be_uint, uint_segment};
use om_hbam::writer::{holds_value, unwritable, Unwritable};
use om_hbam::{DataType, OwnedNode, RidList};
use om_query::keys::TextKeys;

use super::transaction::{Lent, Transaction, WriteError};
use super::view::{Direction, ReadError, View, NO_LIMIT};
use crate::derived::{self, cell_text, counts_key, Derived};
use crate::library::{self, BinaryData, LIBRARY};
use crate::modcount;
use crate::recalc::{self, Outcome, TableBasis, CONTAINER_BUDGET};
use crate::store::{
    deferred, describe, keys, member_key, NotUpdated, WorkKept, VALUE_INDEX_OPTION,
    WORD_INDEX_OPTION,
};

/// A read of the field work, failed.
pub(crate) type Read<T> = Result<T, ReadError>;

/// How many records a page of the table's records holds: FileMaker
/// Server's own walk commits every 512 records (schema-path.md 7.2).
const PAGE: usize = 512;

/// The work list and its fields' cells: the deferred work, and the cell
/// keys every field the work names keeps as its own.
type Work<'a> = (&'a [(Vec<u8>, u32)], &'a BTreeSet<Vec<u8>>);

/// A table's work list: each field it names and its bits.
type WorkList = Vec<(Vec<u8>, u32)>;

/// What op73 is to do for a table: its work list, the basis the work
/// leaves, and the fields whose stored values a container calculation
/// replaces.
type Planned = (WorkList, TableBasis, BTreeSet<u64>);

/// A member a recomputed container value is stored as, and whether the
/// store counted its reference: or why the library refused it.
type Member = Result<(Vec<u8>, bool), String>;

/// A member a recomputed container value names or is stored as, as
/// [`Member`]; `None` when the value holds no data to store.
type NamedMember = Result<Option<(Vec<u8>, bool)>, String>;

/// What a recalculation draws: each record's environment, and the unique ids
/// of the container data it stores.
type Draws<'a> = (
    &'a mut dyn FnMut() -> RecordEnvironment,
    &'a mut dyn FnMut() -> [u8; 16],
);

/// `[T, 03, 01, fd]`: a table's deferred field work (schema-path.md 7.2).
fn deferred_path(table: &[u8]) -> Vec<Vec<u8>> {
    vec![
        table.to_vec(),
        vec![keys::FIELDS],
        vec![keys::FIELD_CATALOG_INDEX],
        vec![keys::DEFERRED],
    ]
}

fn segments(path: &[Vec<u8>]) -> Vec<&[u8]> {
    path.iter().map(Vec::as_slice).collect()
}

/// `line` about the file `derived` names, logged once the change is stored.
fn note(tx: &mut Transaction<'_>, derived: &Derived, line: String) {
    tx.once_stored(format!("{}: {line}", derived.name()));
}

/// Finish deferred field work the file was saved with (the store's
/// `recover`): a server that stopped during or before a client's op73 left
/// the work list in the file, so it runs now, before the file is served, as
/// op73 would have. Whether anything changed, or the work of the first table
/// that cannot be done ([`WorkKept`]), decided for every pending table
/// before any change, so that nothing changes then.
pub(crate) fn recover(
    tx: &mut Transaction<'_>,
    environment: &mut dyn FnMut() -> RecordEnvironment,
    unique_id: &mut dyn FnMut() -> [u8; 16],
) -> Read<Result<bool, WorkKept>> {
    if tx.is_read_only() {
        return Ok(Ok(false));
    }
    let derived = tx.derived();
    let mut pending = Vec::new();
    for definition in &derived.catalog().tables {
        let table = uint_segment(definition.id);
        if tx.node(&segments(&deferred_path(&table)))?.is_none() {
            continue;
        }
        if let Err(reason) = planned_work(tx, &derived, &table, definition)? {
            warn!(
                "{}: table {table:02x?}: deferred work kept, hosting read-only: {reason}",
                derived.name()
            );
            return Ok(Err(WorkKept(reason)));
        }
        pending.push(table);
    }
    let mut changed = false;
    for table in pending {
        note(
            tx,
            &derived,
            format!("finished the deferred field work of table {table:02x?}"),
        );
        // Planned above for every pending table before any changed.
        changed |= update_table(tx, &table, environment, unique_id)?.unwrap_or(false);
    }
    Ok(Ok(changed))
}

/// What op73 is to do for `table`, whose definition is `definition`, read
/// from the version alone: the deferred work list, the basis the work
/// leaves, and the fields whose stored values a container calculation
/// replaces; or why the work cannot be done.
fn planned_work(
    tx: &Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    definition: &om_hbam::catalog::Table,
) -> Read<Result<Planned, &'static str>> {
    let work = match deferred_work(tx, derived, table)? {
        Ok(work) => work,
        Err(reason) => return Ok(Err(reason)),
    };
    let view: &dyn View = tx;
    let mut basis = TableBasis::new();
    for field in &definition.fields {
        basis.insert(field.id, recalc::field_basis(view, definition.id, field)?);
    }
    let retyped = recalc::retyped_to_container(tx.basis(table), &basis);
    Ok(retyped.map(|retyped| (work, basis, retyped)))
}

/// The work list of `table`, read whole (it holds one entry per field the
/// change named, as op13 uploaded it): each field and its bits, or why the
/// work cannot be done.
fn deferred_work(
    tx: &Transaction<'_>,
    derived: &Derived,
    table: &[u8],
) -> Read<Result<WorkList, &'static str>> {
    let Some(list) = tx.subtree(&segments(&deferred_path(table)), NO_LIMIT)? else {
        return Ok(Ok(Vec::new()));
    };
    if holds_value(&list) {
        return Ok(Err("the deferred work list is not a list"));
    }
    Ok(list
        .children
        .iter()
        .map(|entry| {
            let field = be_uint(&entry.segment)
                .filter(|id| *id != 0 && uint_segment(*id) == entry.segment)
                .ok_or("a deferred field key does not decode")?;
            let bits = entry
                .value
                .as_deref()
                .filter(|_| entry.children.is_empty())
                .and_then(|bytes| bytes.try_into().ok())
                .map(u32::from_be_bytes)
                .filter(|bits| bits & !deferred::KNOWN == 0)
                .ok_or("the deferred work uses unknown metadata")?;
            if bits & (deferred::REMOVES_VALUES | deferred::TO_DATE | deferred::TO_TIMESTAMP) != 0 {
                let old = tx.basis(table).and_then(|basis| basis.get(&field));
                let (container, global) = old
                    .and_then(recalc::FieldBasis::known_storage)
                    .ok_or("deferred value removal or conversion has no known old field type")?;
                if bits & deferred::REMOVES_VALUES != 0
                    && (container != (bits & deferred::CONTAINER != 0)
                        || global != (bits & deferred::GLOBAL != 0))
                {
                    return Err(
                        "deferred value removal disagrees with the old field type or storage",
                    );
                }
                if bits & deferred::FEWER != 0
                    && !derived
                        .defined_repetitions(table, &entry.segment)
                        .is_some_and(|n| n >= 1)
                {
                    return Err("deferred repetition removal has no known new repetition count");
                }
            }
            Ok((entry.segment.clone(), bits))
        })
        .collect())
}

/// op73: do the field work the client listed in `[T, 03, 01, fd]` and clear
/// the list (schema-path.md 7.2): drop the values of deleted fields
/// (releasing container data), recompute the stored calculations the change
/// made stale (`environment` gives what `Get` answers, `unique_id` the
/// unique ids of container data a calculation made), and delete or build
/// field indexes. A field defined as indexed that has no index yet gets one
/// too: how FileMaker Pro has a new table's indexes built is not
/// established (schema-path.md 12.1). Every write is the transaction's, in
/// its upkeep scope, so a save that fails takes it all back: each record as
/// it was before its first change, the work list, global values, indexes and
/// library entries, and the table's basis; the log lines that say what
/// changed wait for the change to be stored. Returns whether anything
/// changed; or why nothing was done ([`NotUpdated`]): on a file hosted
/// read-only, or work that cannot be done, which is kept, and which the
/// engine then holds the file read-only for ([`WorkKept`]).
pub(crate) fn update_table(
    tx: &mut Transaction<'_>,
    table: &[u8],
    environment: &mut dyn FnMut() -> RecordEnvironment,
    unique_id: &mut dyn FnMut() -> [u8; 16],
) -> Read<Result<bool, NotUpdated>> {
    tx.upkeep(|tx| update_in_upkeep(tx, table, environment, unique_id))
}

fn update_in_upkeep(
    tx: &mut Transaction<'_>,
    table: &[u8],
    environment: &mut dyn FnMut() -> RecordEnvironment,
    unique_id: &mut dyn FnMut() -> [u8; 16],
) -> Read<Result<bool, NotUpdated>> {
    if tx.is_read_only() {
        return Ok(Err(NotUpdated::ReadOnly));
    }
    let derived = tx.derived();
    let Some(definition) = be_uint(table)
        .and_then(|t| derived.catalog().table(t))
        .cloned()
    else {
        return Ok(Ok(false));
    };
    let (work, basis, retyped) = match planned_work(tx, &derived, table, &definition)? {
        Ok(planned) => planned,
        Err(reason) => {
            warn!(
                "{}: table {table:02x?}: deferred work kept, hosting read-only: {reason}",
                derived.name()
            );
            return Ok(Err(NotUpdated::Kept(WorkKept(reason))));
        }
    };
    let stale = recalc::changed_fields(tx.basis(table), &basis, &work);
    // The work list taken out, whatever it holds. No question: the store's
    // work took it out of the tree as it was.
    let list = deferred_path(table);
    let mut changed = tx.node(&segments(&list))?.is_some();
    removed_in_upkeep(tx, list)?;
    // Every field the work names keeps its own cells: a field deleted in
    // the same edit is no longer in the catalog, and its key may read as
    // another's repetition (`Derived::repetition_cells`).
    let mut named: BTreeSet<Vec<u8>> = work.iter().map(|(field, _)| field.clone()).collect();
    if let Some(old) = tx.basis(table) {
        named.extend(old.keys().map(|id| uint_segment(*id)));
    }
    let mut removed = BTreeMap::new();
    for (field, bits) in &work {
        if bits & deferred::REMOVES_VALUES != 0 {
            // For a repetition cut, the preflight checked the new maximum.
            // A delete or type change removes all repetitions.
            let from = if bits & deferred::FEWER != 0 && bits & deferred::DELETE == 0 {
                derived.repetitions(table, field).saturating_add(1)
            } else {
                1
            };
            let values = (from, bits & deferred::CONTAINER != 0);
            if bits & deferred::GLOBAL != 0 {
                drop_global_value(tx, &derived, table, field, values, &named, &mut removed)?;
            } else {
                drop_field_values(tx, &derived, table, field, values, &named, &mut removed)?;
            }
            changed = true;
        }
        // The values left are rewritten as dates or timestamps, after the
        // repetitions above a reduced maximum went (7.2, step 3; 7.2.1): no
        // deleted value, no container's, and not a global's, which is not in
        // the records the rewrite walks.
        let kept = bits & (deferred::DELETE | deferred::CONTAINER | deferred::GLOBAL) == 0;
        if kept && bits & (deferred::TO_DATE | deferred::TO_TIMESTAMP) != 0 {
            let timestamp = bits & deferred::TO_TIMESTAMP != 0;
            changed |=
                convert_field_values(tx, &derived, table, field, timestamp, &named, environment)?;
        }
        if bits & (deferred::DELETE | deferred::DROP_INDEX) != 0 {
            let index = vec![table.to_vec(), vec![keys::INDEXES], field.clone()];
            changed |= tx.node(&segments(&index))?.is_some();
            removed_in_upkeep(tx, index)?;
        }
    }
    // A basis is only ever of a table the version holds: a table the catalog
    // names without its tree `[T]` has none (`Store::load`).
    let basis = tx.node(&[table])?.is_some().then_some(basis);
    tx.set_basis(table, basis);
    for field in &retyped {
        changed |= drop_retyped_cells(tx, &derived, table, *field, &named)?;
    }
    if !removed.is_empty() {
        let naming = naming_cells(tx, &derived, table, &work, &named)?;
        release_containers(tx, &derived, table, removed, &naming)?;
    }
    let recomputed = if stale.is_empty() {
        Vec::new()
    } else {
        recalculate(
            tx,
            &derived,
            table,
            &definition,
            &stale,
            (&work, &named),
            (environment, unique_id),
        )?
    };
    changed |= !recomputed.is_empty();
    let has_index = |tx: &Transaction<'_>, field: &[u8]| -> Read<bool> {
        Ok(tx.node(&[table, &[keys::INDEXES], field])?.is_some())
    };
    let mut rebuild: BTreeSet<Vec<u8>> = work
        .iter()
        .filter(|(_, bits)| bits & deferred::BUILD_INDEX != 0 && bits & deferred::DELETE == 0)
        .map(|(field, _)| field.clone())
        .collect();
    // A field whose type changed is keyed anew in every index it has.
    // `0x10` names an index the definition asks for; one a query built on
    // demand (`store_indexes`) sets no option bit, so it would keep the old
    // type's keys (#441).
    for (field, bits) in &work {
        if bits & deferred::CONVERT != 0 && bits & deferred::DELETE == 0 && has_index(tx, field)? {
            rebuild.insert(field.clone());
        }
    }
    // A recomputed field's index follows its new values.
    for field in recomputed.iter().map(|f| uint_segment(*f)) {
        if has_index(tx, &field)? {
            rebuild.insert(field);
        }
    }
    let definitions: [&[u8]; 3] = [table, &[keys::FIELDS], &[keys::FIELD_DEFINITIONS]];
    let mut fields: Vec<(Vec<u8>, DataType, u32)> = Vec::new();
    let view: &dyn View = tx;
    for member in view.children(&definitions, Bound::Unbounded, Direction::Forward) {
        let member = member?;
        let field = be_uint(&member.segment).and_then(|id| definition.field(id));
        let Some(field) = field else {
            continue;
        };
        let Some(options) = field.options.get(8..12).and_then(|o| o.try_into().ok()) else {
            continue;
        };
        fields.push((
            member.segment.to_vec(),
            field.data_type,
            u32::from_be_bytes(options),
        ));
    }
    for (field, data_type, options) in fields {
        let index: [&[u8]; 3] = [table, &[keys::INDEXES], &field];
        // The indexes the field is defined with, and those it has (a query
        // may have built one on demand).
        let missing = tx.node(&index)?.is_none();
        let has = |tx: &Transaction<'_>, a: u8, b: u8| -> Read<bool> {
            if missing {
                return Ok(false);
            }
            Ok(tx.node(&[table, &[keys::INDEXES], &field, &[a]])?.is_some()
                || tx.node(&[table, &[keys::INDEXES], &field, &[b]])?.is_some())
        };
        let value =
            options & VALUE_INDEX_OPTION != 0 || has(tx, keys::VALUE_INDEX, keys::VALUE_COUNTS)?;
        let word =
            options & WORD_INDEX_OPTION != 0 || has(tx, keys::WORD_INDEX, keys::WORD_COUNTS)?;
        if rebuild.contains(&field) || (missing && (value || word)) {
            build_index(tx, &derived, table, &field, data_type, (value, word))?;
            changed = true;
        }
    }
    if changed {
        tx.count_as_changed();
        tx.forget_marks();
    }
    Ok(Ok(changed))
}

/// Remove the node at `path` within the upkeep, where a removal is refused
/// only at the root, and nothing here removes the root. On the store
/// engine's backing the removal's own read of the node can fail: that is a
/// read that failed, which ends the work.
fn removed_in_upkeep(tx: &mut Transaction<'_>, path: Vec<Vec<u8>>) -> Read<()> {
    match tx.remove(path) {
        Ok(()) => Ok(()),
        // A read the removal needed failed (the store engine's): the work
        // ends there, as at any read that fails, never taken for a
        // refusal ([#1833](https://github.com/OpenMaker-Dev/openmaker/issues/1833)).
        Err(WriteError::Unread(_)) => Err(behind("a removal")),
        Err(WriteError::Refused(reason)) => {
            unreachable!("a removal in the upkeep was refused: {reason}")
        }
    }
}

/// The read that failed behind `what`, a write of the upkeep, as the work
/// answers it: that much and no more. The backing's own error names the
/// path read in full (a library member's key, an index's key, which is the
/// text indexed) and the storage's own reason, and the operation's answer
/// and the log print a read error as it is.
fn behind(what: &str) -> ReadError {
    ReadError::Unreadable {
        path: Vec::new(),
        why: format!("a read behind {what} of the field work failed"),
    }
}

/// One more modification of `record` counted ([`modcount::bump`]), with
/// where the count went when the record held none: a record without a
/// modification count gets one, put among its children in key order, and
/// every child whose key follows it then lies one place further than
/// before. `None`, the record as it was, when the count is the largest a
/// serial key holds.
fn bump_noting_place(record: &mut OwnedNode) -> Option<Option<usize>> {
    let children = record.children.len();
    modcount::bump(record, 1)?;
    if record.children.len() == children {
        return Some(None);
    }
    Some(
        record
            .children
            .iter()
            .position(|child| child.segment == [modcount::MOD_COUNT]),
    )
}

/// Where the child of a record that lay at `at` before its count was
/// bumped lies after it, `inserted` being where the bump put a count the
/// record did not hold ([`bump_noting_place`]). A rewrite noted by its
/// place before the bump and made at that place after it wrote over
/// another cell when the count went in before it (a record without a
/// count whose cells' keys follow the count's; the review of #1513).
fn after_bump(at: usize, inserted: Option<usize>) -> usize {
    at + usize::from(inserted.is_some_and(|count| at >= count))
}

/// Put `node` at `path` within the upkeep, where a put is not asked what
/// the file can hold (its question was asked before, where the store's work
/// asked it).
fn put_in_upkeep(tx: &mut Transaction<'_>, path: Vec<Vec<u8>>, node: OwnedNode) -> Read<()> {
    match tx.replace(path, node) {
        Ok(()) => Ok(()),
        // A read the put needed failed (the store engine's): the work ends
        // there, as at any read that fails, never taken for a refusal
        // ([#1833](https://github.com/OpenMaker-Dev/openmaker/issues/1833)).
        Err(WriteError::Unread(_)) => Err(behind("a put")),
        Err(WriteError::Refused(reason)) => {
            unreachable!("a put in the upkeep was refused: {reason}")
        }
    }
}

/// Each record of `table`, read in pages of its records' listing, each
/// whole, given to `change`, which answers the record to write in its place,
/// if any; the page's changed records are written once `change` saw the
/// page, before the next is read. Records are only replaced, so the listing
/// goes on from the last key of each page.
fn each_record(
    tx: &mut Transaction<'_>,
    table: &[u8],
    mut change: impl FnMut(&OwnedNode) -> Read<Option<OwnedNode>>,
) -> Read<()> {
    let records: [&[u8]; 2] = [table, &[keys::RECORDS]];
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut page = Vec::new();
        let from = after.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let more = tx.subtrees_page(
            &records,
            from,
            Direction::Forward,
            PAGE,
            NO_LIMIT,
            &mut page,
        )?;
        let mut writes = Vec::new();
        for record in &page {
            if let Some(new) = change(record)? {
                writes.push(new);
            }
        }
        after = page.last().map(|record| record.segment.clone());
        drop(page);
        for record in writes {
            let path = vec![table.to_vec(), vec![keys::RECORDS], record.segment.clone()];
            put_in_upkeep(tx, path, record)?;
        }
        if !more || after.is_none() {
            return Ok(());
        }
    }
}

/// The cells holding `field`'s repetitions `from` and above: the field's own
/// cell (repetition 1) from 1, and those of `Derived::repetition_cells`
/// whose repetition byte is at least `from`.
fn cells_from(
    derived: &Derived,
    table: &[u8],
    field: &[u8],
    from: u16,
    others: &BTreeSet<Vec<u8>>,
) -> BTreeSet<Vec<u8>> {
    let mut cells = derived.repetition_cells(table, field, others);
    cells.retain(|cell| cell.last().is_some_and(|n| u16::from(*n) >= from));
    if from <= 1 {
        cells.insert(field.to_vec());
    }
    cells
}

fn collect_removed_references(values: &[OwnedNode], removed: &mut BTreeMap<Vec<u8>, i32>) {
    for member in values.iter().filter_map(member_key) {
        let count = removed.entry(member).or_default();
        *count = count.saturating_add(1);
    }
}

/// Delete global field `field`'s repetitions `from` and above (every one
/// from 1) from `table`'s global values `[T, 08, F]` (calc-values.md,
/// "Global values"), collecting a container's library members to release.
/// No question: the store's work changed the global values in place.
#[allow(clippy::too_many_arguments)]
fn drop_global_value(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    field: &[u8],
    (from, container): (u16, bool),
    others: &BTreeSet<Vec<u8>>,
    removed: &mut BTreeMap<Vec<u8>, i32>,
) -> Read<()> {
    let cells = cells_from(derived, table, field, from, others);
    let globals: [&[u8]; 2] = [table, &[keys::GLOBALS]];
    let Some(values) = tx.subtree(&globals, NO_LIMIT)? else {
        return Ok(());
    };
    if !values.children.iter().any(|c| cells.contains(&c.segment)) {
        return Ok(());
    }
    let mut kept = values.into_owned();
    let (gone, others): (Vec<OwnedNode>, Vec<OwnedNode>) = std::mem::take(&mut kept.children)
        .into_iter()
        .partition(|c| cells.contains(&c.segment));
    kept.children = others;
    put_in_upkeep(tx, vec![table.to_vec(), vec![keys::GLOBALS]], kept)?;
    if container {
        collect_removed_references(&gone, removed);
    }
    Ok(())
}

/// Remove a field's repetitions `from` and above (every one from 1) from
/// every record of `table`, counting a modification on each record that had
/// one (schema-path.md 7.3), and collect the container data the values
/// named. A record whose modification count is the largest a serial key
/// holds keeps the values and their container references: removed without
/// a new count, a client's copy would not show as stale (#361). No
/// question: the store's work rewrote the records in place.
#[allow(clippy::too_many_arguments)]
fn drop_field_values(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    field: &[u8],
    (from, container): (u16, bool),
    others: &BTreeSet<Vec<u8>>,
    removed: &mut BTreeMap<Vec<u8>, i32>,
) -> Read<()> {
    let cells = cells_from(derived, table, field, from, others);
    let is_value = |c: &OwnedNode| cells.contains(&c.segment);
    let mut kept = 0usize;
    each_record(tx, table, |record| {
        if !record.children.iter().any(is_value) {
            return Ok(None);
        }
        let mut record = record.clone();
        if modcount::bump(&mut record, 1).is_none() {
            kept += 1;
            return Ok(None);
        }
        let (gone, others): (Vec<OwnedNode>, Vec<OwnedNode>) = std::mem::take(&mut record.children)
            .into_iter()
            .partition(is_value);
        record.children = others;
        if container {
            collect_removed_references(&gone, removed);
        }
        Ok(Some(record))
    })?;
    if kept > 0 {
        warn!(
            "{}: {kept} record(s) of table {table:02x?} keep the deleted values of field \
             {field:02x?}: their modification count is the largest a serial key holds",
            derived.name()
        );
    }
    Ok(())
}

/// Rewrite `field`'s stored values as dates (or, with `timestamp`, as
/// timestamps) after its type changed to one (schema-path.md 7.2.1;
/// `om_calc::datetime::type_change_text`): every record and every
/// repetition it stores, read in the file's locale with the host's current
/// year, a value written only when its length changed. A record whose values
/// change counts one more modification, as a deleted field's do; one whose
/// count is the largest keeps its values. A styled (nested) value stays as
/// stored. Whether any changed. No question: the store's work rewrote the
/// records in place.
#[allow(clippy::too_many_arguments)]
fn convert_field_values(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    field: &[u8],
    timestamp: bool,
    others: &BTreeSet<Vec<u8>>,
    environment: &mut dyn FnMut() -> RecordEnvironment,
) -> Read<bool> {
    let locale = derived.locale();
    let clock = environment().date;
    let Ok(Some(today)) = om_calc::Date::parse(
        &clock,
        &Locale::en_us(),
        om_calc::Date::from_ymd(2000, 1, 1).expect("a date"),
    ) else {
        warn!(
            "{}: table {table:02x?} field {field:02x?}: stored values not converted: the host's \
             date {clock:?} does not read",
            derived.name()
        );
        return Ok(false);
    };
    let cells = derived.repetition_cells(table, field, others);
    let is_value = |c: &OwnedNode| c.segment == field || cells.contains(&c.segment);
    let (mut converted, mut kept) = (0usize, 0usize);
    each_record(tx, table, |record| {
        let rewrites: Vec<(usize, String)> = record
            .children
            .iter()
            .enumerate()
            .filter(|(_, cell)| is_value(cell))
            .filter_map(|(at, cell)| {
                let stored = cell_text(cell)?;
                let new = om_calc::datetime::type_change_text(&stored, timestamp, &locale, today)?;
                Some((at, new))
            })
            .collect();
        if rewrites.is_empty() {
            return Ok(None);
        }
        let mut record = record.clone();
        let Some(inserted) = bump_noting_place(&mut record) else {
            kept += 1;
            return Ok(None);
        };
        for (at, new) in rewrites {
            let at = after_bump(at, inserted);
            let segment = record.children[at].segment.clone();
            record.children[at] = OwnedNode::leaf(segment, om_scsu::encode_scsu(&new));
        }
        converted += 1;
        Ok(Some(record))
    })?;
    if kept > 0 {
        warn!(
            "{}: {kept} record(s) of table {table:02x?} keep field {field:02x?}'s values as \
             stored: their modification count is the largest a serial key holds",
            derived.name()
        );
    }
    if converted > 0 {
        note(
            tx,
            derived,
            format!(
                "{converted} record(s) of table {table:02x?}: field {field:02x?}'s values \
                 rewritten as {}",
                if timestamp { "timestamps" } else { "dates" }
            ),
        );
    }
    Ok(converted > 0)
}

/// Drop, in every record of `table`, the cells of `field`, whose type
/// changed to container in this change: they hold values of the old type,
/// which name no member they counted, so they are not counted as references
/// either (`recalc::retyped_to_container`). A record that lost one counts
/// one more modification; one whose count cannot advance loses it too (it
/// is not a container value), logged. Whether a record changed. No
/// question: the store's work rewrote the records in place.
fn drop_retyped_cells(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    field: u64,
    named: &BTreeSet<Vec<u8>>,
) -> Read<bool> {
    let key = uint_segment(field);
    let mut cells = derived.repetition_cells(table, &key, named);
    cells.insert(key);
    let mut changed = false;
    let mut exhausted = 0usize;
    each_record(tx, table, |record| {
        if !record.children.iter().any(|c| cells.contains(&c.segment)) {
            return Ok(None);
        }
        let mut record = record.clone();
        let before = record.children.len();
        record
            .children
            .retain(|cell| !cells.contains(&cell.segment));
        if record.children.len() == before {
            return Ok(None);
        }
        changed = true;
        if modcount::bump(&mut record, 1).is_none() {
            exhausted += 1;
        }
        Ok(Some(record))
    })?;
    if exhausted > 0 {
        warn!(
            "{}: table {table:02x?} field {field}: {exhausted} record(s) lost the old values of \
             a field changed to container without counting the change: their modification \
             count is the largest a serial key holds",
            derived.name()
        );
    }
    Ok(changed)
}

/// References that remain after deferred value removal, including globals
/// and cells kept when an old field's record cannot advance: per member, how
/// many cells of `table`'s records and global values name it.
fn naming_cells(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    work: &[(Vec<u8>, u32)],
    named: &BTreeSet<Vec<u8>>,
) -> Read<BTreeMap<Vec<u8>, i64>> {
    let mut naming = BTreeMap::new();
    for storage in [keys::RECORDS, keys::GLOBALS] {
        let old: BTreeSet<_> = work
            .iter()
            .filter(|(_, bits)| {
                bits & deferred::CONTAINER != 0
                    && (bits & deferred::GLOBAL != 0) == (storage == keys::GLOBALS)
            })
            .flat_map(|(field, _)| cells_from(derived, table, field, 1, named))
            .collect();
        let mut count = |cell: &OwnedNode| {
            if old.contains(&cell.segment)
                || (derived.container_cell(table, &cell.segment)
                    && (!named.contains(&cell.segment)
                        || derived.field_type(table, &cell.segment) == Some(DataType::Container)))
            {
                if let Some(member) = member_key(cell) {
                    *naming.entry(member).or_default() += 1;
                }
            }
        };
        if storage == keys::GLOBALS {
            if let Some(values) = tx.subtree(&[table, &[storage]], NO_LIMIT)? {
                values.children.iter().for_each(&mut count);
            }
        } else {
            each_record(tx, table, |record| {
                record.children.iter().for_each(&mut count);
                Ok(None)
            })?;
        }
    }
    Ok(naming)
}

/// How many of `removed` references to `member` a release may spend: only
/// those the member holds beyond the ones names still in the table need
/// (`surviving`), and beyond those this change itself counted (`counted`).
fn guarded_container_release(
    tx: &Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    member: &[u8],
    counted: i32,
    surviving: i64,
    removed: i32,
) -> Read<i32> {
    let path: [&[u8]; 2] = [table, &[LIBRARY]];
    let view: &dyn View = tx;
    let stored = library::reference_count_at(&library::At { view, path: &path }, member)?;
    let available = i64::from(stored) - i64::from(counted) - surviving.max(0);
    let release = available.clamp(0, i64::from(removed)) as i32;
    if release < removed {
        warn!(
            "{}: table {table:02x?} member {member:02x?}: held {} container release(s)",
            derived.name(),
            removed - release
        );
    }
    Ok(release)
}

/// A library's `changes`, below the library at `path`, written as the
/// store's work always made them, in place: the library's own rules decided
/// them and refused what they refuse (`library::refusal`); nothing else is
/// asked of them (the upkeep).
fn write_library(
    tx: &mut Transaction<'_>,
    path: &[&[u8]],
    changes: Vec<library::Change>,
) -> Read<()> {
    for (rest, node) in changes {
        let at: Vec<Vec<u8>> = path.iter().map(|s| s.to_vec()).chain(rest).collect();
        match node {
            Some(node) => put_in_upkeep(tx, at, node)?,
            None => removed_in_upkeep(tx, at)?,
        }
    }
    Ok(())
}

/// Release the names removed by deferred work, after protecting the names
/// that still appear in records and globals. The question before each
/// release: the library's (`library::refusal`); a release it refuses is
/// logged and not made.
fn release_containers(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    removed: BTreeMap<Vec<u8>, i32>,
    naming: &BTreeMap<Vec<u8>, i64>,
) -> Read<()> {
    let path: [&[u8]; 2] = [table, &[LIBRARY]];
    for (member, removed) in removed {
        let surviving = naming.get(&member).copied().unwrap_or_default();
        let release =
            guarded_container_release(tx, derived, table, &member, 0, surviving, removed)?;
        if release == 0 {
            continue;
        }
        let decided = {
            let view: &dyn View = tx;
            match library::refusal(view, &path, None, Some((&member, -release)))? {
                Some(reason) => Err(reason),
                None => Ok(library::adjust_changes(
                    &library::At { view, path: &path },
                    &member,
                    -release,
                )?),
            }
        };
        match decided {
            Err(reason) => warn!(
                "{}: container data {member:02x?} of table {table:02x?} not released: {reason}",
                derived.name()
            ),
            Ok(Some((_, changes))) => write_library(tx, &path, changes)?,
            Ok(None) => {}
        }
    }
    Ok(())
}

/// A table's library lent to the calculations of a recomputation
/// ([`Transaction::lend`]): it answers for any member of that table's
/// library by its key, and for no other table's.
struct LibraryContainers {
    table: u64,
    library: Lent,
}

impl LibraryContainers {
    fn member(&self, table: u64, member: &[u8]) -> Option<Cow<'_, OwnedNode>> {
        (table == self.table)
            .then(|| self.library.at(&[&[library::MEMBERS], member]))
            .flatten()
    }
}

impl om_data::rules::ContainerReader for LibraryContainers {
    fn value(&self, table: u64, text: &str) -> Option<om_calc::Container> {
        let member = containers::reference(text)?;
        let node = self.member(table, &member)?;
        let info = MemberInfo::read(&node)?;
        Some(info.value(table, &member))
    }

    fn data(&self, table: u64, member: &[u8]) -> Option<om_calc::eval::StoredContainer> {
        let node = self.member(table, member)?;
        containers::read(&node)
    }
}

/// Recompute the stored calculations of `table` that the fields in `stale`
/// make stale, on every record (schema-path.md "Implementation notes
/// (recalculation)"). A calculation this server cannot evaluate, and a
/// record on which one fails, keep their values; both are logged. Returns
/// the calculations recomputed.
#[allow(clippy::too_many_arguments)]
fn recalculate(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    definition: &om_hbam::Table,
    stale: &BTreeSet<u64>,
    work: Work<'_>,
    (environment, unique_id): Draws<'_>,
) -> Read<Vec<u64>> {
    let plan = derived::with_calc_inputs(&*tx, derived, table, |tree, calc| {
        Recalculation::plan(definition, tree, calc, stale)
    })?;
    let Some(plan) = plan else {
        warn!(
            "{}: table {table:02x?}: the field catalog could not be read; stored calculations \
             were not recomputed",
            derived.name()
        );
        return Ok(Vec::new());
    };
    for skipped in plan.skipped() {
        warn!(
            "{}: table {:?}: stored calculation {:?} was not recomputed, its values are left as \
             they were: {}",
            derived.name(),
            definition.name,
            skipped.name,
            skipped.reason
        );
    }
    if plan.is_empty() {
        return Ok(Vec::new());
    }
    let fields = plan.fields();
    // Calculations read container data from the table's library, lent to
    // them (not copied) while the records are rewritten, and taken back
    // whatever happens; what they read is the library as it stands before
    // any store of this recomputation's.
    let library = vec![table.to_vec(), vec![LIBRARY]];
    let outcome = tx.lend(&library, |tx, lent| {
        let reader = lent.map(|library| {
            Arc::new(LibraryContainers {
                table: be_uint(table).unwrap_or(0),
                library,
            })
        });
        let mut with_containers = || {
            let mut environment = environment();
            if let Some(reader) = &reader {
                environment.containers = Some(reader.clone());
            }
            environment
        };
        recompute_records(tx, table, &plan, &mut with_containers)
    })?;
    // The library is back: container results go into it, each release held
    // to the references the table's cells make ([`naming_cells`]).
    if !outcome.containers.is_empty() {
        let mut naming = naming_cells(tx, derived, table, work.0, work.1)?;
        for (record, cells) in &outcome.containers {
            store_recomputed_containers(
                tx,
                derived,
                table,
                record,
                cells,
                &definition.name,
                &mut naming,
                unique_id,
            )?;
        }
    }
    for (field, (records, first)) in &outcome.failed {
        let name = definition.field(*field).map_or("", |f| f.name.as_str());
        warn!(
            "{}: table {:?}: stored calculation {name:?} failed on {records} record(s), whose \
             values are left as they were: {first}",
            derived.name(),
            definition.name
        );
    }
    if outcome.exhausted > 0 {
        warn!(
            "{}: table {:?}: {} record(s) keep their old stored calculation values: their \
             modification count is the largest a serial key holds",
            derived.name(),
            definition.name,
            outcome.exhausted
        );
    }
    let names: Vec<&str> = fields
        .iter()
        .filter_map(|f| definition.field(*f).map(|f| f.name.as_str()))
        .collect();
    note(
        tx,
        derived,
        format!(
            "table {:?}: recomputed {names:?} on {} record(s), {} changed",
            definition.name, outcome.records, outcome.changed
        ),
    );
    Ok(fields)
}

/// Recompute `recalc`'s calculations on every record of `table`, one record
/// at a time, page by page: a record whose values change gets them and its
/// modification count one higher (as op73's other record work,
/// schema-path.md 7.3), written once its page was recomputed. A calculation
/// that fails on a record leaves that record's value as it was.
/// `environment` gives what `Get` answers; it is asked once, or per record
/// when a calculation reads `Get ( UUID )`, for the record's own UUID and
/// clock reading. The first one's sources (`rules::WriteSources`: `Random`'s
/// generator, the conversion date, the stopwatch) serve the whole
/// recalculation, so that it draws one `Random` sequence, as one operation
/// does. A record node that holds a value is not a record FileMaker writes
/// and is left as it is: setting a cell would make a list of the value
/// (`om_hbam::writer::holds_value`): the one question asked before a record
/// is written. A calculation reads its own record's cells and the lent
/// library, never another record, so what a record reads does not depend on
/// the records written before it.
fn recompute_records(
    tx: &mut Transaction<'_>,
    table: &[u8],
    recalc: &Recalculation,
    environment: &mut dyn FnMut() -> RecordEnvironment,
) -> Read<Outcome> {
    // A table without its records node draws nothing, as the store's work
    // never walked one.
    if tx.node(&[table, &[keys::RECORDS]])?.is_none() {
        return Ok(Outcome::default());
    }
    let per_record = recalc.uses_uuid();
    let mut shared = environment();
    let mut outcome = Outcome::default();
    let mut budget = CONTAINER_BUDGET;
    each_record(tx, table, |record| {
        if holds_value(record) {
            return Ok(None);
        }
        outcome.records += 1;
        if per_record {
            let sources = shared.sources.take();
            shared = RecordEnvironment {
                sources,
                ..environment()
            };
        }
        let queue = &mut outcome.containers;
        let growth = if queue.len() == queue.capacity() {
            queue.capacity().max(1)
        } else {
            0
        };
        let overhead = growth * std::mem::size_of::<(Vec<u8>, BTreeMap<u64, ContainerResult>)>()
            + record.segment.len();
        let mut available = budget.saturating_sub(overhead);
        let result = recalc.recompute(&recalc::texts(record), &shared, &mut available);
        // A calculation failing in several repetitions of the record is one
        // record it failed on.
        let mut seen = BTreeSet::new();
        for (field, error) in result.failed {
            if !seen.insert(field) {
                continue;
            }
            let entry = outcome
                .failed
                .entry(field)
                .or_insert_with(|| (0, error.to_string()));
            entry.0 += 1;
        }
        if result.values.is_empty() && result.containers.is_empty() {
            return Ok(None);
        }
        let mut record = record.clone();
        // Changed without a new count, a client's copy would not show as
        // stale: a record whose count cannot advance keeps its values (#361).
        if modcount::bump(&mut record, 1).is_none() {
            outcome.exhausted += 1;
            return Ok(None);
        }
        if !result.containers.is_empty() {
            // A result costs at least one node, so a nonempty map means its
            // costs and the record's queue allocation both fit.
            budget = available;
            if growth != 0 {
                queue.reserve_exact(growth);
            }
            queue.push((record.segment.clone(), result.containers));
        }
        for (field, text) in &result.values {
            let key = uint_segment(*field);
            match text {
                Some(text) => record.set_child(om_scripts::text_node(&key, text)),
                None => {
                    record.remove(&[&key]);
                }
            }
        }
        outcome.changed += 1;
        Ok(Some(record))
    })?;
    Ok(outcome)
}

/// Why a record's container stores were taken back to their savepoint: a
/// refusal, logged and the work going on, or a read that failed, which the
/// operation answers.
enum Taken {
    Refused(String),
    Unread(ReadError),
}

impl From<ReadError> for Taken {
    fn from(error: ReadError) -> Self {
        Taken::Unread(error)
    }
}

/// Store the container results `cells` the recomputation computed for
/// record `record` of `table` (its key under `[T, 05]`), as a server
/// script's commit stores container data (containers.md, "Implementation
/// notes (OpenMaker Server scripts)"): a member of the table's library the
/// value names takes one more reference, data (another table's member's, or
/// data a calculation made) is stored as a member, or counts one more
/// reference to a member with the same data, and text is the cell's text; a
/// member a cell no longer names is released (deleted at 0). The questions,
/// before each store and each count: the library's (`library::refusal`), and
/// whether the value holds data to store. Any refusal takes this record's
/// stores back to the savepoint they began at, and the record keeps its
/// container values, logged; the work goes on.
///
/// `naming` tracks surviving cells, including retained text in the form of a
/// member reference. Releases cannot spend the references reserved for
/// those cells or for this record's new results. `naming` follows the
/// record's change only once its stores stand.
#[allow(clippy::too_many_arguments)]
fn store_recomputed_containers(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    record: &[u8],
    cells: &BTreeMap<u64, ContainerResult>,
    name: &str,
    naming: &mut BTreeMap<Vec<u8>, i64>,
    unique_id: &mut dyn FnMut() -> [u8; 16],
) -> Read<()> {
    let path: [&[u8]; 3] = [table, &[keys::RECORDS], record];
    let Some(old) = tx.subtree(&path, NO_LIMIT)?.map(Cow::into_owned) else {
        return Ok(());
    };
    let mut new = old.clone();
    // Added cells, removed names, and additions already counted by storage.
    let mut references: BTreeMap<Vec<u8>, (i32, i32, i32)> = BTreeMap::new();
    let stored = tx.savepoint(|tx| -> Result<(), Taken> {
        let mut refused: Option<String> = None;
        for (cell, result) in cells {
            let key = uint_segment(*cell);
            if let Some(member) = old.child(&key).and_then(member_key) {
                references.entry(member).or_default().1 += 1;
            }
            let text = match result {
                ContainerResult::Empty => None,
                ContainerResult::Text(text) => Some(text.clone()),
                ContainerResult::Data(value) => {
                    let member = match recomputed_member(tx, table, value, unique_id)? {
                        Ok(Some(member)) => member,
                        Ok(None) => {
                            refused = Some("the container value has no data to store".into());
                            break;
                        }
                        Err(reason) => {
                            refused = Some(reason);
                            break;
                        }
                    };
                    let (member, counted) = member;
                    let (added, _, stored) = references.entry(member.clone()).or_default();
                    *added += 1;
                    if counted {
                        *stored += 1;
                    }
                    Some(containers::reference_text(&member))
                }
            };
            match text {
                Some(text) => new.set_child(om_scripts::text_node(&key, &text)),
                None => {
                    new.remove(&[&key]);
                }
            }
        }
        if let Some(reason) = refused {
            return Err(Taken::Refused(reason));
        }
        let mut deltas = BTreeMap::new();
        for (member, &(added, removed, counted)) in &references {
            let surviving = naming.get(member).copied().unwrap_or_default() - i64::from(removed);
            let release =
                guarded_container_release(tx, derived, table, member, counted, surviving, removed)?;
            deltas.insert(member.clone(), added - counted - release);
        }
        adjust_container_counts(tx, table, deltas)?.map_err(Taken::Refused)
    });
    match stored {
        Err(Taken::Unread(error)) => return Err(error),
        Err(Taken::Refused(reason)) => {
            warn!(
                "{}: table {name:?}: record {record:02x?} keeps its container calculation \
                 values: {reason}",
                derived.name()
            );
            return Ok(());
        }
        Ok(()) => {}
    }
    for (member, (added, removed, _)) in references {
        *naming.entry(member).or_default() += i64::from(added - removed);
    }
    put_in_upkeep(tx, path.iter().map(|s| s.to_vec()).collect(), new)?;
    Ok(())
}

/// The member of `table`'s library a recomputed container value names when
/// it is one of that library's, with `false`; else the member a store of its
/// data uses, counted, with `true`: another table's member's tree as stored
/// there, or the tree the field stores for data a calculation made
/// (`om_data::containers::tree`). `None` without data to store; the
/// library's refusal of the store, for the log.
fn recomputed_member(
    tx: &mut Transaction<'_>,
    table: &[u8],
    value: &om_calc::Container,
    unique_id: &mut dyn FnMut() -> [u8; 16],
) -> Read<NamedMember> {
    let mut data = None;
    if let Some(r) = &value.library {
        let other = uint_segment(r.table);
        let path: [&[u8]; 4] = [&other, &[LIBRARY], &[library::MEMBERS], &r.member];
        let member = tx
            .subtree(&path, NO_LIMIT)?
            .filter(|m| MemberInfo::read(m).is_some_and(|i| i.md5 == r.md5));
        if let Some(member) = member {
            if other == table {
                return Ok(Ok(Some((r.member.clone(), false))));
            }
            data = library::member_tree(&member);
        }
    }
    let data = match data {
        Some(data) => data,
        None if value.streams.is_empty() => return Ok(Ok(None)),
        None => {
            let Some((keys, md5)) = containers::tree(value) else {
                return Ok(Ok(None));
            };
            BinaryData::from_tree(keys, md5)
        }
    };
    store_container(tx, table, data, unique_id).map(|stored| stored.map(Some))
}

/// Store container data op73's recalculation made into a field of a record
/// of `table` in the table's library (containers.md 3.4, as op88 stores a
/// client's upload): a member that already holds the data counts one more
/// reference, otherwise a new member holds it with count 1, the library
/// made on first use. Returns the member and that it counted it. The
/// question first: the library's (`library::refusal`); a new member's unique
/// id comes from `unique_id`.
fn store_container(
    tx: &mut Transaction<'_>,
    table: &[u8],
    data: BinaryData,
    unique_id: &mut dyn FnMut() -> [u8; 16],
) -> Read<Member> {
    let path: [&[u8]; 2] = [table, &[LIBRARY]];
    let decided = {
        let view: &dyn View = tx;
        if let Some(reason) = library::refusal(view, &path, Some(&data), None)? {
            return Ok(Err(reason));
        }
        let library = library::At { view, path: &path };
        let plan = library::plan(&library, &data.md5)?;
        library::store_changes(&library, data, &plan, unique_id)?
    };
    // Not reached: `library::refusal` checked the same counters.
    let Some((stored, changes)) = decided else {
        return Ok(Err("a library counter cannot advance".into()));
    };
    write_library(tx, &path, changes)?;
    Ok(Ok(match stored {
        library::Stored::New(member) | library::Stored::Existing(member) => (member, true),
    }))
}

/// Adjust the counts of the members of `table`'s library by `deltas` (a
/// member at 0 deleted), each asked first of the library's rules
/// (`library::refusal`); a member the library does not hold is passed over.
/// The first refusal's reason, the other adjustments made all the same, as
/// the store's work made them: a refusal takes the record's stores back.
fn adjust_container_counts(
    tx: &mut Transaction<'_>,
    table: &[u8],
    deltas: BTreeMap<Vec<u8>, i32>,
) -> Read<Result<(), String>> {
    let path: [&[u8]; 2] = [table, &[LIBRARY]];
    let mut refused = None;
    for (member, delta) in deltas.into_iter().filter(|(_, d)| *d != 0) {
        let decided = {
            let view: &dyn View = tx;
            match library::refusal(view, &path, None, Some((&member, delta)))? {
                Some(reason) => Err(reason),
                None => Ok(library::adjust_changes(
                    &library::At { view, path: &path },
                    &member,
                    delta,
                )?),
            }
        };
        match decided {
            Err(reason) => {
                refused.get_or_insert(reason);
            }
            Ok(Some((_, changes))) => write_library(tx, &path, changes)?,
            Ok(None) => {}
        }
    }
    Ok(refused.map_or(Ok(()), Err))
}

/// Build `field`'s value and word indexes from every record of `table`
/// (query-program.md 7.2, 7.3), replacing any it had. With neither, the
/// field is left without an index.
fn build_index(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    field: &[u8],
    data_type: DataType,
    (value, word): (bool, bool),
) -> Read<()> {
    let word = word && data_type == DataType::Text;
    removed_in_upkeep(
        tx,
        vec![table.to_vec(), vec![keys::INDEXES], field.to_vec()],
    )?;
    // An index language whose keys this server does not build leaves the
    // field without an index rather than with English keys (#159): the one
    // it had no longer matches what changed.
    let Some(form) = derived::written_form(&*tx, derived, table, field, data_type)? else {
        warn!(
            "{}: table {table:02x?} field {field:02x?} left without an index: its records hold \
             text, and OpenMaker does not build the keys of its index language (#1279)",
            derived.name()
        );
        return Ok(());
    };
    if value {
        let index = index_keys(
            tx,
            derived,
            table,
            field,
            data_type,
            keys::VALUE_INDEX,
            form,
        )?;
        put_index(tx, derived, table, field, keys::VALUE_INDEX, index)?;
    }
    if word {
        let index = index_keys(tx, derived, table, field, data_type, keys::WORD_INDEX, form)?;
        put_index(tx, derived, table, field, keys::WORD_INDEX, index)?;
    }
    note(
        tx,
        derived,
        format!(
            "built the indexes of table {table:02x?} field {field:02x?} (value {value}, word \
             {word})"
        ),
    );
    Ok(())
}

/// The keys of `field`'s value or word index over every record of `table`,
/// each with the records holding it (query-program.md 7.2, 7.3), built
/// whole in memory, as a find's index built on demand is.
fn index_keys(
    tx: &Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    field: &[u8],
    data_type: DataType,
    kind: u8,
    form: TextKeys,
) -> Read<BTreeMap<Vec<u8>, RidList>> {
    Ok(
        derived::index_entries(tx, derived, table, field, data_type, kind, form, false)?
            .unwrap_or_default(),
    )
}

/// Why putting `placed` beneath `parents` would change a value it does not
/// name or leave what the file cannot hold, in the tree as it is: the
/// question the store's work asked before it wrote an index
/// (`om_hbam::writer::put_refusals`), read through the transaction.
fn put_refusal(
    tx: &Transaction<'_>,
    parents: &[&[u8]],
    placed: &OwnedNode,
) -> Read<Option<String>> {
    if let Some(path) = derived::value_on_path(tx, parents)? {
        return Ok(Some(describe(&[Unwritable {
            path,
            reason: "a value cannot become a list",
        }])));
    }
    let refused = unwritable(parents, placed, 3);
    Ok((!refused.is_empty()).then(|| describe(&refused)))
}

/// Write one index and its counts; an index without keys is its counts
/// alone. The questions first, as the store's work asked them: whether the
/// counts leaf, then (with keys) the index node, can go beneath the field's
/// node as the tree is (the field's old index removed); an index the file
/// cannot hold is not stored (its keys are cut to fit, so this does not
/// happen; logged if it does), and a find that reads it is answered from one
/// built for that find. Returns whether it was stored.
fn put_index(
    tx: &mut Transaction<'_>,
    derived: &Derived,
    table: &[u8],
    field: &[u8],
    index: u8,
    keys_of: BTreeMap<Vec<u8>, RidList>,
) -> Read<bool> {
    let counts = counts_key(index);
    let entries: usize = keys_of.values().map(RidList::len).sum();
    let distinct = keys_of.len();
    let parents: [&[u8]; 3] = [table, &[keys::INDEXES], field];
    let cannot = |reason: String| {
        error!(
            "{}: index {index} of table {table:02x?} field {field:02x?} cannot be stored: \
             {reason}",
            derived.name()
        );
    };
    if let Some(reason) = put_refusal(tx, &parents, &OwnedNode::leaf(vec![counts], vec![0; 16]))? {
        cannot(reason);
        return Ok(false);
    }
    let path = |key: u8| {
        vec![
            table.to_vec(),
            vec![keys::INDEXES],
            field.to_vec(),
            vec![key],
        ]
    };
    if !keys_of.is_empty() {
        let nodes = keys_of
            .into_iter()
            .map(|(key, ids)| ids.to_node(key))
            .collect();
        let node = OwnedNode::list(vec![index], nodes);
        if let Some(reason) = put_refusal(tx, &parents, &node)? {
            cannot(reason);
            return Ok(false);
        }
        put_in_upkeep(tx, path(index), node)?;
    }
    let mut value = (entries as u64).to_be_bytes().to_vec();
    value.extend((distinct as u64).to_be_bytes());
    put_in_upkeep(tx, path(counts), OwnedNode::leaf(Vec::new(), value))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use om_hbam::{serial, OwnedNode};

    use super::{after_bump, bump_noting_place};
    use crate::library::{self, BinaryData, LIBRARY};
    use crate::modcount;
    use crate::store::tests::store_of;
    use crate::store::{deferred, keys, Store};

    /// Container data of one `FILE` stream holding `bytes`.
    fn file_data(bytes: &[u8]) -> BinaryData {
        use om_data::containers::{md5, stream_node};
        let mut directory = 1u16.to_be_bytes().to_vec();
        directory.extend(b"FILE");
        directory.extend((bytes.len() as u32).to_be_bytes());
        let md5 = md5([(&b"FILE"[..], bytes)]);
        let keys = vec![
            OwnedNode::leaf(vec![2], directory),
            OwnedNode::leaf(vec![4], md5.to_vec()),
            stream_node(b"FILE", bytes),
        ];
        BinaryData::from_tree(keys, md5)
    }

    /// A container's repetitions cut (`0x4 | 0x8`, schema-path.md 7.2):
    /// the repetitions above the new maximum go and release their library
    /// references, while the first keeps its cell and the member it shares
    /// with them keeps its one reference.
    #[test]
    fn a_cut_container_releases_only_the_repetitions_it_drops() {
        let table: &[u8] = &[0x80, 0x01];
        let path: [&[u8]; 2] = [table, &[LIBRARY]];
        let mut store = store_of(OwnedNode::default());
        for _ in 0..2 {
            crate::engine::written(&mut store, |tx| {
                crate::containers::store_binary(tx, "", &path, file_data(b"a"), || [1; 16])
            });
        }
        let count =
            |store: &Store| library::reference_count(store.library_member(&path, &[1]).unwrap());
        assert_eq!(count(&store), 2);
        let reference = om_scripts::text_node(
            &[],
            &om_data::containers::reference_text(&serial::encode(1)),
        );
        let record = serial::encode(1);
        let (first, second) = (vec![2u8], vec![2u8, 2]);
        let mut root = store.node(&[]).unwrap().clone();
        for cell in [&first, &second] {
            root.put(&[table, &[keys::RECORDS], &record, cell], reference.clone());
        }
        let mut store = store_of(root);
        // Cut to one repetition: from repetition 2 up.
        crate::engine::written(&mut store, |tx| {
            let derived = tx.derived();
            let mut removed = BTreeMap::new();
            tx.upkeep(|tx| {
                super::drop_field_values(
                    tx,
                    &derived,
                    table,
                    &first,
                    (2, true),
                    &BTreeSet::new(),
                    &mut removed,
                )
                .unwrap();
                let naming = super::naming_cells(
                    tx,
                    &derived,
                    table,
                    &[(first.clone(), deferred::FEWER | deferred::CONTAINER)],
                    &BTreeSet::new(),
                )
                .unwrap();
                super::release_containers(tx, &derived, table, removed, &naming).unwrap();
            });
        });
        let cell = |cell: &[u8]| {
            store
                .node(&[table, &[keys::RECORDS], &record, cell])
                .is_some()
        };
        assert!(cell(&first) && !cell(&second));
        assert_eq!(count(&store), 1);
    }

    /// A rewrite noted by its place before a record's count is bumped is
    /// made where that cell lies afterwards (the review of #1513): a record
    /// without a modification count whose cells' keys follow the count's
    /// (`fc 00 .. 00`, `fc 00 .. 01`) gets its count before them, and the
    /// second cell, noted at place 1, is then at place 2. Written at place
    /// 1, the rewrite replaced the first cell and left the second as it
    /// was. A record that holds a count, or whose cells come before it, is
    /// written where it was noted.
    #[test]
    fn a_rewrite_noted_before_the_bump_is_made_where_its_cell_lies_after_it() {
        let cell = |key: &[u8], text: &str| OwnedNode::leaf(key.to_vec(), text.as_bytes().to_vec());
        let first = [0xfc, 0, 0, 0, 0, 0, 0];
        let second = [0xfc, 0, 0, 0, 0, 0, 1];
        let rewrite = |record: &mut OwnedNode, at: usize, text: &str| {
            let inserted = bump_noting_place(record).expect("a count that can advance");
            let at = after_bump(at, inserted);
            let segment = record.children[at].segment.clone();
            record.children[at] = OwnedNode::leaf(segment, text.as_bytes().to_vec());
            inserted
        };

        // No count yet: it goes in before both cells.
        let mut record = OwnedNode::list(
            vec![1],
            vec![cell(&first, "unrelated"), cell(&second, "1/2/2003 13:00")],
        );
        assert_eq!(rewrite(&mut record, 1, "1/2/2003"), Some(0));
        assert_eq!(
            record.children,
            vec![
                modcount::serial_leaf(modcount::MOD_COUNT, 1),
                cell(&first, "unrelated"),
                cell(&second, "1/2/2003"),
            ]
        );

        // A count held already: nothing moves.
        let mut counted = record.clone();
        assert_eq!(rewrite(&mut counted, 2, "again"), None);
        assert_eq!(counted.children[2], cell(&second, "again"));
        assert_eq!(counted.children[1], cell(&first, "unrelated"));
        assert_eq!(
            counted.children[0],
            modcount::serial_leaf(modcount::MOD_COUNT, 2)
        );

        // No count, and a cell whose key comes before the count's: it stays
        // where it was noted; one after it moves on.
        let mut mixed = OwnedNode::list(
            vec![2],
            vec![cell(&[0x07], "before"), cell(&second, "after")],
        );
        assert_eq!(bump_noting_place(&mut mixed), Some(Some(1)));
        assert_eq!(after_bump(0, Some(1)), 0);
        assert_eq!(after_bump(1, Some(1)), 2);
        assert_eq!(mixed.children[2], cell(&second, "after"));

        // A count at the largest a serial key holds: the record is left as
        // it was, and nothing is rewritten.
        let mut full = OwnedNode::list(
            vec![3],
            vec![
                modcount::serial_leaf(modcount::MOD_COUNT, u64::MAX),
                cell(&second, "kept"),
            ],
        );
        let before = full.clone();
        assert_eq!(bump_noting_place(&mut full), None);
        assert_eq!(full, before);
    }

    /// A recomputed container value that needs a new member, in a library
    /// whose last issued id is behind its members (the review of #1513):
    /// field work's store is refused by the library's rules, and from a
    /// savepoint, as a record's stores run, nothing of it stays. The member
    /// the new one would have replaced keeps its data and its count, and
    /// the cell that names it is as it was.
    #[test]
    fn a_store_that_would_take_a_members_key_is_refused_and_taken_back() {
        let table: &[u8] = &[0x80, 0x01];
        let path: [&[u8]; 2] = [table, &[LIBRARY]];
        let mut store = store_of(OwnedNode::default());
        for bytes in [&b"a"[..], b"b"] {
            crate::engine::written(&mut store, |tx| {
                crate::containers::store_binary(tx, "", &path, file_data(bytes), || [1; 16])
            });
        }
        let mut root = store.node(&[]).unwrap().clone();
        let second = serial::encode(2);
        let reference = om_scripts::text_node(&[2], &om_data::containers::reference_text(&second));
        root.put(
            &[table, &[keys::RECORDS], &serial::encode(1), &[2]],
            reference,
        );
        // The header's last issued id (`[T, 1f, 01, 00]`, containers.md 3.4)
        // says 1, with members 1 and 2 there.
        root.put(
            &[table, &[LIBRARY], &[0x01], &[0x00]],
            modcount::serial_leaf(0x00, 1),
        );
        let before = root.clone();
        let mut store = store_of(root);
        let stored = crate::engine::written(&mut store, |tx| {
            tx.upkeep(|tx| {
                tx.savepoint(|tx| {
                    match super::store_container(tx, table, file_data(b"c"), &mut || [9; 16]) {
                        Ok(Ok(member)) => Ok(member),
                        Ok(Err(reason)) => Err(reason),
                        Err(error) => Err(format!("{error:?}")),
                    }
                })
            })
        });
        let reason = stored.expect_err("a store over member 2");
        assert!(reason.contains("names a member it holds"), "{reason}");
        assert_eq!(store.node(&[]), Some(&before));
        assert_eq!(
            library::reference_count(store.library_member(&path, &second).unwrap()),
            1
        );
        // Data the library holds is still counted once more.
        let again = crate::engine::written(&mut store, |tx| {
            tx.upkeep(|tx| super::store_container(tx, table, file_data(b"b"), &mut || [9; 16]))
        });
        assert_eq!(again.unwrap(), Ok((second.clone(), true)));
        assert_eq!(
            library::reference_count(store.library_member(&path, &second).unwrap()),
            2
        );
    }

    /// The review's record through the conversion itself (#1623): a record
    /// without a modification count whose two cells' keys follow the
    /// count's, the second cell's field changed to a date. The value is
    /// rewritten in its own cell, the other cell is as it was, and the
    /// record counts one change. With the place noted before the bump used
    /// as it stood (`after_bump` left out at the call), the first cell
    /// took the date and the second kept its text.
    #[test]
    fn a_date_conversion_rewrites_its_own_cell_in_a_record_without_a_count() {
        let table: &[u8] = &[0x80, 0x01];
        let first = [0xfc, 0, 0, 0, 0, 0, 0];
        let second = [0xfc, 0, 0, 0, 0, 0, 1];
        let record = serial::encode(1);
        let mut root = OwnedNode::default();
        for (cell, text) in [(&first, "unrelated"), (&second, "1/2/2003 13:00")] {
            root.put(
                &[table, &[keys::RECORDS], &record, cell],
                om_scripts::text_node(&[], text),
            );
        }
        let mut store = store_of(root);
        let converted = crate::engine::written(&mut store, |tx| {
            let derived = tx.derived();
            tx.upkeep(|tx| {
                super::convert_field_values(
                    tx,
                    &derived,
                    table,
                    &second,
                    false,
                    &BTreeSet::new(),
                    &mut || crate::recalc::record_environment("", String::new()),
                )
            })
        });
        assert!(converted.unwrap(), "a value was rewritten");
        let text = |cell: &[u8]| {
            store
                .node(&[table, &[keys::RECORDS], &record, cell])
                .and_then(crate::derived::cell_text)
        };
        assert_eq!(text(&first).as_deref(), Some("unrelated"));
        assert_eq!(text(&second).as_deref(), Some("1/2/2003"));
        assert_eq!(
            store.node(&[table, &[keys::RECORDS], &record, &[modcount::MOD_COUNT]]),
            Some(&modcount::serial_leaf(modcount::MOD_COUNT, 1))
        );
    }

    /// A record with two recomputed container values in a library whose
    /// last issued id is behind its members (#1623): the first value's
    /// data is member 1's, which counts one more reference; the second is
    /// new data, whose member id names member 2, and the library refuses
    /// it. The record's stores are taken back to their savepoint: member
    /// 1's count, the record's cells and the library are as they were, and
    /// the work goes on. With the header's id put right the same call
    /// stores both, so the first store was made before the refusal.
    #[test]
    fn a_refused_store_takes_back_the_records_earlier_store() {
        use om_data::calc::{Container, StreamType, Text};
        use om_data::rules::recalc::ContainerResult;
        let table: &[u8] = &[0x80, 0x01];
        let path: [&[u8]; 2] = [table, &[LIBRARY]];
        let value = |name: &str, bytes: &[u8]| Container {
            text: Text::plain(name),
            streams: vec![(StreamType(*b"FILE"), bytes.to_vec())],
            ..Default::default()
        };
        let data = |value: &Container| {
            let (keys, md5) = om_data::containers::tree(value).expect("data to store");
            BinaryData::from_tree(keys, md5)
        };
        let (held, new) = (value("a.txt", b"a"), value("c.txt", b"c"));
        let mut store = store_of(OwnedNode::default());
        for stored in [data(&held), file_data(b"b")] {
            crate::engine::written(&mut store, |tx| {
                crate::containers::store_binary(tx, "", &path, stored, || [1; 16])
            });
        }
        let record = serial::encode(1);
        let mut root = store.node(&[]).unwrap().clone();
        root.put(
            &[table, &[keys::RECORDS], &record, &[2]],
            om_scripts::text_node(&[], "old text"),
        );
        root.put(
            &[table, &[keys::RECORDS], &record, &[4]],
            om_scripts::text_node(
                &[],
                &om_data::containers::reference_text(&serial::encode(2)),
            ),
        );
        let cells = BTreeMap::from([
            (2u64, ContainerResult::Data(held)),
            (3u64, ContainerResult::Data(new)),
        ]);
        let recomputed = |root: OwnedNode| {
            let mut store = store_of(root);
            let done = crate::engine::written(&mut store, |tx| {
                let derived = tx.derived();
                let mut naming = BTreeMap::from([(serial::encode(2), 1i64)]);
                tx.upkeep(|tx| {
                    super::store_recomputed_containers(
                        tx,
                        &derived,
                        table,
                        &record,
                        &cells,
                        "Tasks",
                        &mut naming,
                        &mut || [9; 16],
                    )
                })
            });
            done.expect("no read fails");
            store
        };
        let count = |store: &Store, member: u64| {
            library::reference_count(
                store
                    .library_member(&path, &serial::encode(member))
                    .unwrap(),
            )
        };

        // The header's last issued id (`[T, 1f, 01, 00]`) says 1, with
        // members 1 and 2 there: the new data's member would be 2.
        let mut stale = root.clone();
        stale.put(
            &[table, &[LIBRARY], &[0x01], &[0x00]],
            modcount::serial_leaf(0x00, 1),
        );
        let store = recomputed(stale.clone());
        assert_eq!(store.node(&[]), Some(&stale));
        assert_eq!((count(&store, 1), count(&store, 2)), (1, 1));

        // The id as the stores left it: both values are stored.
        let store = recomputed(root);
        assert_eq!((count(&store, 1), count(&store, 2)), (2, 1));
        assert!(store.library_member(&path, &serial::encode(3)).is_some());
        for cell in [2u8, 3] {
            assert!(
                store
                    .node(&[table, &[keys::RECORDS], &record, &[cell]])
                    .and_then(super::member_key)
                    .is_some(),
                "cell {cell} names a member"
            );
        }
    }

    /// A read beneath the store engine's draft that fails as field work
    /// writes in its upkeep ends the work with that failed read: whichever
    /// read the put or the removal makes fails, once, it answers the
    /// failed read, never takes it for a refusal
    /// ([#1833](https://github.com/OpenMaker-Dev/openmaker/issues/1833)) and never lets it
    /// go.
    #[test]
    fn a_failed_read_in_an_upkeep_write_ends_the_work() {
        use std::sync::Arc;

        use om_store::page::{MemStore, Numbering, TreeName};

        use super::{put_in_upkeep, removed_in_upkeep};
        use crate::engine::backing::store::{put_tree, Beneath, State, StoreBacking};
        use crate::engine::backing::Backing;
        use crate::engine::transaction::Transaction;
        use crate::engine::view::ReadError;

        let mut root = OwnedNode::list(Vec::new(), Vec::new());
        for record in 1..=40u8 {
            root.put(
                &[&[1], &[record]],
                OwnedNode::leaf(Vec::new(), vec![record; 300]),
            );
        }
        let file = store_of(root.clone());
        let pages = Arc::new(MemStore::new(Numbering::Sequential));
        let name = TreeName::new(b"t".to_vec()).unwrap();
        let (made, entry) = put_tree(&*pages, &name, &root, 7).unwrap();
        let backing = || {
            let state = State {
                derived: file.derived().clone(),
                bases: file.bases().clone(),
                generation: 0,
                accounts_at: 0,
            };
            let beneath = Arc::new(Beneath::new(Arc::clone(&pages)));
            StoreBacking::over(beneath, made, entry, file.version(), state, false).unwrap()
        };
        for remove in [false, true] {
            for n in 0.. {
                let mut tx = Transaction::over(Backing::store(backing()));
                let before = pages.calls();
                pages.fail_call(Some(n));
                let at = vec![vec![1], vec![20]];
                let written = match remove {
                    true => removed_in_upkeep(&mut tx, at),
                    false => put_in_upkeep(&mut tx, at, OwnedNode::leaf(Vec::new(), b"x".to_vec())),
                };
                pages.fail_call(None);
                if pages.calls() - before <= n {
                    assert_eq!(written, Ok(()), "removal {remove}");
                    assert!(n > 0, "removal {remove}: the write read nothing");
                    break;
                }
                assert!(
                    matches!(written, Err(ReadError::Unreadable { .. })),
                    "removal {remove}, read {n} failing: answered {}",
                    if written.is_ok() {
                        "done"
                    } else {
                        "another error"
                    }
                );
                assert!(
                    tx.failed_read().is_some(),
                    "removal {remove}, read {n} failing"
                );
            }
        }
    }
}
