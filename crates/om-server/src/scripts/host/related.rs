//! Related records in a server script session (file-metadata.md 4.3,
//! calc-values.md 8.7): the related sets calculations read (`Rel::Field`,
//! aggregates, `GetNthRecord`) and Go to Related Record shows, through the
//! file's relationship graph as `om_data::host` reads it, on the records
//! as the session sees them (its open record and transaction included).
//! Each hop applies the predicates the client's reads apply: for one
//! two-key relationship whose second target is a constant global, the
//! first equality alone (file-metadata.md 4.3).
//!
//! A hop whose predicates are all `=` (and `×`) is answered from the right
//! field's value index, built on demand and then stored as for a client's
//! join (query-program.md 7.1); other operators, tables the session's
//! transaction changed, and a hop whose read dropped predicates are
//! matched by scanning the right table. A match field on the side
//! travelled from may be an unstored calculation, which is evaluated on
//! each record ([`super::calculated`]); on the other side it never
//! matches, as in FileMaker, where such a relationship is invalid.
//! The related set is in creation order unless the relationship sorts the
//! direction travelled (file-metadata.md 4.3 step 3): then in its sort
//! order, the order of a path being its last relationship's.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use om_calc::{CalcError, Ctx, Value, ValueType};
use om_data::host::{
    join_compare_op, join_matches_in, relationship_missing, CalcSchema, CalcSource, FieldClass,
    FieldDef, Hop, JoinOp, JoinPredicate, RecordValues, TableDef, VALUE_SEPARATORS,
};
use om_hbam::slot::{be_uint, uint_segment};
use om_hbam::{FieldKind, RidList};
use om_query::keys::TextKeys;
use om_scripts::runtime::{ErrorCode, HostError, HostResult, LayoutTarget, RelatedRecords};

use super::{values, FindSource, ServerHost, Window, INDEXES, VALUE_INDEX};
use crate::engine::NO_LIMIT;
use crate::modcount;

/// A stored time or timestamp as its plain value, for a relationship's index
/// keys ([`ServerHost::index_lookup`]); the scan compares it the same way
/// ([`join_matches_in`]). A time stored as `13:30` matches a text or number
/// field by its formatted value (`13:30:00`, `133000`), as it did before
/// values kept their stored text, so an existing file's relationships still
/// select the same related records. Against a time or timestamp field the
/// time itself is compared either way. What FileMaker matches across these
/// types is unmeasured.
fn plain_temporal(value: &Value) -> Cow<'_, Value> {
    match value {
        Value::TimeText(time, _) => Cow::Owned(Value::Time(*time)),
        Value::TimestampText(stamp, _) => Cow::Owned(Value::Timestamp(*stamp)),
        other => Cow::Borrowed(other),
    }
}

/// Whether `value` is text with no nonempty line, only separators (CR, LF,
/// U+2028, U+2029). Such a value shares no line with any key
/// ([`join_matches_in`]), but a Text field's index keys it as the empty
/// text, the key of the records whose field is empty
/// (`om_query::keys::value_keys`).
fn no_line(value: &Value) -> bool {
    matches!(value, Value::Text(text) | Value::InvalidDate(text)
        if text.as_str().split(VALUE_SEPARATORS).all(str::is_empty))
}

/// The error of a hop with a global match field whose stored value the
/// session cannot read ([`ServerHost::session_globals`]): 3, what OpenMaker
/// cannot do, rather than relating by the value as empty. The hop is
/// refused before any record is compared, whatever its other keys hold,
/// even when they would relate nothing: an over-refusal that is OpenMaker's
/// choice; what FileMaker Server does is unmeasured.
fn unreadable_global() -> CalcError {
    CalcError::from_code(3).expect("nonzero")
}

/// Whether the match values of `def` are a global field's, the same on
/// every record of its table ([`SessionSource::hop_globals`]). A global
/// calculation is evaluated on each record instead.
fn shared_global(def: &FieldDef) -> bool {
    def.global && !def.is_unstored_calculation()
}

/// The session's records as calculation data (`om_data::host`).
pub(super) struct SessionSource<'a> {
    pub host: &'a ServerHost,
}

impl SessionSource<'_> {
    /// The match values of each of `fields` (a hop's predicates' fields on
    /// one side, `None` for one compared on no record) that is a global of
    /// `table` ([`shared_global`]), from the session's global values
    /// ([`ServerHost::session_globals`]): the one a step set, else the
    /// file's stored one, of every populated repetition but `?`. Read once
    /// for a hop and shared by all its records on that side, and by every
    /// predicate naming the same field: one copy of a global's values per
    /// hop, however many predicates the file gives it (AGENTS.md rule 6);
    /// `None` for a field read on each record ([`Self::match_values`]). 3
    /// when one of these globals has a stored value the session cannot read
    /// ([`unreadable_global`]), before any record is compared.
    fn hop_globals(
        &self,
        table: &TableDef,
        fields: impl Iterator<Item = Option<u64>>,
    ) -> Result<Vec<Option<Arc<[Value]>>>, CalcError> {
        let mut session: Option<Arc<RecordValues>> = None;
        let mut read: BTreeMap<u64, Arc<[Value]>> = BTreeMap::new();
        fields
            .map(|field| {
                let Some(def) = field.and_then(|f| table.fields.get(&f)) else {
                    return Ok(None);
                };
                if !shared_global(def) {
                    return Ok(None);
                }
                if let Some(values) = read.get(&def.id) {
                    return Ok(Some(Arc::clone(values)));
                }
                let globals = session.get_or_insert_with(|| self.host.session_globals(table.id));
                if globals
                    .unavailable_fields
                    .as_ref()
                    .is_some_and(|fields| fields.contains(&def.id))
                {
                    return Err(unreadable_global());
                }
                let repetitions = (def.id, 1)..=(def.id, def.repetitions.max(1));
                let values: Arc<[Value]> = globals
                    .values
                    .range(repetitions)
                    .map(|(_, value)| value)
                    .filter(|v| !v.is_empty() && !v.is_invalid())
                    .cloned()
                    .collect();
                read.insert(def.id, Arc::clone(&values));
                Ok(Some(values))
            })
            .collect()
    }

    /// The values of `field` of `table` (shown by `occurrence`) on `record`
    /// that can match: every repetition but empty ones and `?`; an unstored
    /// or global calculation evaluated. A global field's are `shared`, the
    /// hop's ([`Self::hop_globals`]), borrowed rather than copied.
    fn match_values<'s>(
        &self,
        table: &TableDef,
        occurrence: u64,
        record: u64,
        field: u64,
        shared: Option<&'s [Value]>,
    ) -> Result<Cow<'s, [Value]>, CalcError> {
        if let Some(values) = shared {
            return Ok(Cow::Borrowed(values));
        }
        let Some(def) = table.fields.get(&field) else {
            return Ok(Cow::Borrowed(&[]));
        };
        let repetitions = 1..=def.repetitions.max(1);
        let values: Vec<Value> = if def.is_unstored_calculation() {
            repetitions
                .filter_map(|rep| self.host.read_field(occurrence, record, field, rep).ok())
                .collect()
        } else {
            let store = self.record(table.id, record)?;
            repetitions
                .filter_map(|rep| store.as_deref()?.get(field, rep).cloned())
                .collect()
        };
        Ok(Cow::Owned(
            values
                .into_iter()
                .filter(|v| !v.is_empty() && !v.is_invalid())
                .collect(),
        ))
    }

    /// The records of `hop.to` related to `sources` of `hop.from` through
    /// the value index of each predicate's right field, when every
    /// predicate is `=` or `×`, the right fields are stored, and the
    /// session has not changed the right table's records; `None` otherwise.
    fn by_index(
        &self,
        schema: &CalcSchema,
        hop: &Hop,
        sources: &[u64],
        cx: &Ctx,
    ) -> Result<Option<Vec<u64>>, CalcError> {
        let (Some(from), Some(to)) = (schema.table_of(hop.from), schema.table_of(hop.to)) else {
            return Err(relationship_missing());
        };
        let host = self.host;
        let changed_here = host.pending_in(to.id).next().is_some()
            || host.record.as_ref().is_some_and(|r| r.table == to.id);
        let indexable = hop.predicates.iter().all(|p| {
            p.op == JoinOp::Cartesian
                || (p.op == JoinOp::Equal
                    && to.fields.get(&p.right).is_some_and(|f| {
                        f.class != FieldClass::Summary
                            && !f.global
                            && !f.is_unstored_calculation()
                            && f.value_type != ValueType::Container
                    }))
        });
        if changed_here || !indexable {
            return Ok(None);
        }
        let compared = hop
            .predicates
            .iter()
            .map(|p| (p.op != JoinOp::Cartesian).then_some(p.left));
        let shared = self.hop_globals(from, compared)?;
        // Into a Text field, text of separators alone matches nothing
        // ([`no_line`]), as the scan finds. A global's values without those
        // are made once per field, like the values themselves, and shared
        // by every such predicate.
        let lines = |field: &u64| {
            to.fields
                .get(field)
                .is_some_and(|f| f.value_type == ValueType::Text)
        };
        let mut lined: BTreeMap<u64, Arc<[Value]>> = BTreeMap::new();
        let shared: Vec<Option<Arc<[Value]>>> = shared
            .into_iter()
            .zip(&hop.predicates)
            .map(|(values, predicate)| {
                let values = values?;
                if !lines(&predicate.right) || !values.iter().any(no_line) {
                    return Some(values);
                }
                Some(Arc::clone(lined.entry(predicate.left).or_insert_with(
                    || values.iter().filter(|v| !no_line(v)).cloned().collect(),
                )))
            })
            .collect();
        let all: RidList = self.records(to.id)?.iter().copied().collect();
        let mut matched = RidList::new();
        'records: for &record in sources {
            // Each predicate's match values first: a predicate with none
            // relates nothing, whatever any index holds, so no index is
            // read (an empty match value never matches, file-metadata.md
            // 4.3).
            let mut lookups = Vec::new();
            for (predicate, shared) in hop.predicates.iter().zip(&shared) {
                if predicate.op == JoinOp::Cartesian {
                    continue;
                }
                let Some(right) = to.fields.get(&predicate.right) else {
                    continue 'records;
                };
                let mut values =
                    self.match_values(from, hop.from, record, predicate.left, shared.as_deref())?;
                if let Cow::Owned(values) = &mut values {
                    if lines(&predicate.right) {
                        values.retain(|value| !no_line(value));
                    }
                }
                if values.is_empty() {
                    continue 'records;
                }
                lookups.push((predicate.right, right.value_type, values));
            }
            let mut these = all.clone();
            for (field, value_type, values) in &lookups {
                let found = host.index_lookup(to.id, *field, *value_type, values, cx)?;
                these = these.and(&found);
            }
            matched = matched.or(&these);
        }
        Ok(Some(matched.iter().collect()))
    }

    /// The records of `hop.to` related to `sources` of `hop.from` by
    /// comparing every record of its table as the session sees it: any
    /// operator, with the field types' comparison (file-metadata.md 4.3,
    /// `om_data::host::related_by_scan` for one hop). The right side reads
    /// stored values only. Each pair of repetitions is compared as the
    /// client's scan compares it ([`join_matches_in`]): Text equality holds
    /// when the two share a nonempty line, the lines the value index of a
    /// Text field keys ([`Self::by_index`]). Lines are equal in the
    /// calculation's collation and in the form the right field's index keys
    /// text in ([`ServerHost::read_text_keys`]), so a Unicode raw index's
    /// code units count. The index can relate more: lines whose keys
    /// collide there, by their flattened weights or their first 219 bytes,
    /// are not equal here.
    fn by_scan(
        &self,
        schema: &CalcSchema,
        hop: &Hop,
        sources: &[u64],
        cx: &Ctx,
    ) -> Result<Vec<u64>, CalcError> {
        let (Some(from), Some(to)) = (schema.table_of(hop.from), schema.table_of(hop.to)) else {
            return Err(relationship_missing());
        };
        // The form a Text target's index keys text in, for its equality.
        let forms: Vec<Option<TextKeys>> = hop
            .predicates
            .iter()
            .map(|p| {
                let text = to
                    .fields
                    .get(&p.right)
                    .is_some_and(|f| f.value_type == ValueType::Text);
                (p.op == JoinOp::Equal && text).then(|| self.host.read_text_keys(to.id, p.right))
            })
            .collect();
        // A `×` predicate compares no values ([`join_compare_op`]), so its
        // fields are not read.
        let compared = |p: &JoinPredicate| p.op != JoinOp::Cartesian;
        let left = hop.predicates.iter().map(|p| compared(p).then_some(p.left));
        let right = hop
            .predicates
            .iter()
            .map(|p| compared(p).then_some(p.right));
        let ours_shared = self.hop_globals(from, left)?;
        let theirs_shared = self.hop_globals(to, right)?;
        let keys = sources
            .iter()
            .map(|&record| {
                hop.predicates
                    .iter()
                    .zip(&ours_shared)
                    .map(|(p, shared)| match p.op {
                        JoinOp::Cartesian => Ok(Cow::Borrowed(&[][..])),
                        _ => self.match_values(from, hop.from, record, p.left, shared.as_deref()),
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::new();
        for &candidate in self.records(to.id)?.iter() {
            let theirs = hop
                .predicates
                .iter()
                .zip(&theirs_shared)
                .map(|(p, shared)| match to.fields.get(&p.right) {
                    _ if p.op == JoinOp::Cartesian => Ok(Cow::Borrowed(&[][..])),
                    Some(def) if def.is_unstored_calculation() => Ok(Cow::Borrowed(&[][..])),
                    _ => self.match_values(to, hop.to, candidate, p.right, shared.as_deref()),
                })
                .collect::<Result<Vec<_>, _>>()?;
            let matches = keys.iter().any(|ours| {
                hop.predicates.iter().enumerate().all(|(i, p)| {
                    let Some(op) = join_compare_op(p.op) else {
                        return true;
                    };
                    ours[i].iter().any(|a| {
                        theirs[i]
                            .iter()
                            .any(|b| join_matches_in(a, op, b, forms[i], cx))
                    })
                })
            });
            if matches {
                out.push(candidate);
            }
        }
        Ok(out)
    }
}

impl CalcSource for SessionSource<'_> {
    fn record(&self, table: u64, record: u64) -> Result<Option<Arc<RecordValues>>, CalcError> {
        Ok(self.host.record_values(table, record).map(Arc::new))
    }

    fn records(&self, table: u64) -> Result<Arc<[u64]>, CalcError> {
        Ok(self.host.all_records(table).into())
    }

    /// The session's global values, as the step's own calculations read
    /// them: those a step set, the file's stored ones otherwise.
    fn globals(&self, table: u64) -> Result<Arc<RecordValues>, CalcError> {
        Ok(self.host.session_globals(table))
    }

    fn related(
        &self,
        schema: &CalcSchema,
        from: u64,
        record: u64,
        to: u64,
        cx: &Ctx,
    ) -> Result<Arc<[u64]>, CalcError> {
        // The client's read predicates, not the stored path's. A hop whose
        // predicates the read dropped is still scanned, as its stored
        // predicates were (their global target has no index): the index
        // would relate keys that collide only there, which the client
        // checks again and `by_index` does not (#2045), and it fails with
        // 3 in a language this server cannot key.
        let path = schema
            .related_read_path(from, to)
            .ok_or_else(relationship_missing)?;
        let stored = schema.path(from, to).unwrap_or_default();
        let mut records = vec![record];
        for (n, hop) in path.iter().enumerate() {
            let found = if stored.get(n) == Some(hop) {
                self.by_index(schema, hop, &records, cx)?
            } else {
                None
            };
            records = match found {
                Some(found) => found,
                None => self.by_scan(schema, hop, &records, cx)?,
            };
            if records.is_empty() {
                break;
            }
        }
        Ok(records.into())
    }

    fn interrupted(&self) -> bool {
        self.host.aborted()
    }
}

impl ServerHost {
    /// How the value index of text field `field` of `table` keys text: the
    /// form its lookups read it in (`Derived::read_text_keys`), from the
    /// same catalog and file language, English when the field's options do
    /// not decode.
    fn read_text_keys(&self, table: u64, field: u64) -> TextKeys {
        self.schema
            .catalog
            .table(table)
            .and_then(|t| t.field(field))
            .and_then(|f| f.decoded_options())
            .map_or(TextKeys::Collated, |options| {
                om_data::rules::read_text_keys(
                    options.index_language(),
                    u32::from(self.locale.language.id()),
                )
            })
    }

    /// The file's calculation schema (occurrences, relationships, custom
    /// functions), when its catalogs could be read.
    pub(super) fn calc_schema(&self) -> Option<&CalcSchema> {
        self.schema.calc().map(|calc| &**calc)
    }

    /// A record's stored values for calculations, typed by its table's
    /// fields; repetition n of field F is the cell `F * 256 + n`.
    pub(super) fn record_values(&self, table: u64, record: u64) -> Option<RecordValues> {
        let definition = self.schema.catalog.table(table)?;
        let cx = self.cx();
        self.with_record(table, record, |node| {
            let node = node?;
            let mut values = RecordValues {
                mod_count: Some(modcount::serial_value(node.child(&[modcount::MOD_COUNT]))),
                ..RecordValues::default()
            };
            for cell in &node.children {
                let Some(id) = be_uint(&cell.segment) else {
                    continue;
                };
                let (field, repetition) = match definition.field(id) {
                    Some(field) => (field, 1),
                    None => match definition.field(id >> 8) {
                        Some(field) if id & 0xff >= 2 => (field, (id & 0xff) as u32),
                        _ => continue,
                    },
                };
                if field.kind == FieldKind::Summary {
                    continue;
                }
                let ty = values::value_type(field.data_type);
                values.set(field.id, repetition, values::decode(ty, Some(cell), &cx));
            }
            Some(values)
        })
    }

    /// The records of `table` whose value index for `field` holds a key of
    /// one of `values` (each keyed as a value of `value_type`: into a date,
    /// time or timestamp field from its [`om_data::found::reader_text`] in
    /// the file's date order, so that a stored time spelled `13` is keyed
    /// as 13:00:00; into another field from its text, which for a stored
    /// time or timestamp is its formatted value, [`plain_temporal`]). Error
    /// 3 when the index is missing and cannot be built (a text field in a
    /// language this server does not key, `Store::index_on_demand`): a scan
    /// would compare in English, which the index would not.
    fn index_lookup(
        &self,
        table: u64,
        field: u64,
        value_type: ValueType,
        values: &[Value],
        cx: &Ctx,
    ) -> Result<RidList, CalcError> {
        let data_type = match value_type {
            ValueType::Number => om_hbam::DataType::Number,
            ValueType::Date => om_hbam::DataType::Date,
            ValueType::Time => om_hbam::DataType::Time,
            ValueType::Timestamp => om_hbam::DataType::Timestamp,
            _ => om_hbam::DataType::Text,
        };
        let (t, f) = (uint_segment(table), uint_segment(field));
        // Through a reading taken for it: each key's entry of the stored
        // index, or of the index built on demand (noted to be stored). A
        // read that fails is 802 ([`ServerHost::read`]).
        let built = crate::engine::Waiting::default();
        let looked_up = self.read_find(|read| {
            let order = read.derived.reading().order;
            let text = |value: &Value| match value_type {
                ValueType::Date | ValueType::Time | ValueType::Timestamp => {
                    om_data::found::reader_text(value, order, cx)
                }
                _ => plain_temporal(value).to_text(cx).into_string(),
            };
            let keys: BTreeSet<Vec<u8>> = values
                .iter()
                .flat_map(|value| read.derived.value_keys(&t, &f, data_type, &text(value)))
                .collect();
            let index: [&[u8]; 4] = [&t, &[INDEXES], &f, &[VALUE_INDEX]];
            let mut found = RidList::new();
            if read.view.node(&index)?.is_some() {
                for key in &keys {
                    let entry: [&[u8]; 5] = [&t, &[INDEXES], &f, &[VALUE_INDEX], key];
                    if let Some(ids) = read
                        .view
                        .subtree(&entry, NO_LIMIT)?
                        .and_then(|n| RidList::from_owned(&n).ok())
                    {
                        found = found.or(&ids);
                    }
                }
                return Ok(Ok(found));
            }
            let source = FindSource::over(read.view, read.derived, &built);
            let built = om_query::Source::index_on_demand(&source, &t, &f, VALUE_INDEX);
            source.failed()?;
            let Ok(on_demand) = built else {
                return Ok(Err(()));
            };
            for key in &keys {
                if let Some(ids) = on_demand
                    .as_ref()
                    .and_then(|i| i.child(key))
                    .and_then(|n| RidList::from_owned(n).ok())
                {
                    found = found.or(&ids);
                }
            }
            Ok(Ok(found))
        });
        let found = looked_up
            .map_err(|_| CalcError::from_code(802).expect("nonzero"))?
            .map_err(|()| CalcError::from_code(3).expect("nonzero"))?;
        self.store_built_indexes(&built);
        Ok(found)
    }

    /// The records of `related` related to `record` of `occurrence`, in
    /// the related set's order (calc-values.md 8.7, file-metadata.md 4.3).
    pub(super) fn related_set(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
    ) -> Result<Vec<u64>, CalcError> {
        let schema = self.calc_schema().ok_or(CalcError::NOT_SUPPORTED)?;
        let cx = self.cx();
        let source = SessionSource { host: self };
        let mut records = source
            .related(schema, occurrence, record, related, &cx)?
            .to_vec();
        // The order of a path is its last relationship's, when that sorts
        // the direction travelled (the shared relationship decode,
        // `om_data::meta`).
        let sort = schema
            .path(occurrence, related)
            .and_then(|path| path.last().and_then(|hop| hop.sort.clone()))
            .filter(|spec| !spec.fields.is_empty());
        if let Some(spec) = sort {
            records = self.sorted(related, records, &spec).map_err(|e| {
                CalcError::from_code(e.0 as u16).unwrap_or(CalcError::NOT_SUPPORTED)
            })?;
        }
        Ok(records)
    }

    /// Go to Related Record (script-steps.md 11.8): the records related to
    /// the current record, or to every record of the found set, on the
    /// layout given (or the first layout of the related table), as the
    /// found set or as the current record of all records. "Show in new
    /// window" opens a window for them, named as the step names it
    /// (13.25's New Window), once the records are found.
    pub(super) fn go_to_related(&mut self, request: &RelatedRecords<'_>) -> HostResult {
        let related = request.occurrence.ok_or(ErrorCode::INVALID)?;
        self.require_view()?;
        if request.new_window {
            // The post-commit relationship can differ from the one visible
            // now (for example, an auto-entered match value). A join or
            // layout failure at that point would already have saved the edit.
            if self.record.is_some() {
                return Err(HostError::Unsupported);
            }
            let name = request.window[0]
                .as_ref()
                .map(|value| value.to_text(&self.cx()).into_string());
            return self.open_window(name.as_deref(), false, |host| {
                host.related_destination(request, related).map(Some)
            });
        }
        self.leave()?;
        let next = self.related_destination(request, related)?;
        self.requests.clear();
        self.window = Some(next);
        Ok(())
    }

    fn related_destination(
        &self,
        request: &RelatedRecords<'_>,
        related: u64,
    ) -> HostResult<Window> {
        let window = self.window()?;
        let from = window.occurrence;
        let sources: Vec<u64> = if request.match_found_set {
            window.found.clone()
        } else {
            window.record().into_iter().collect()
        };
        let mut ids = Vec::new();
        let mut seen = BTreeSet::new();
        for record in sources {
            let found = self
                .related_set(from, record, related)
                .map_err(|e| ErrorCode(e.code()))?;
            ids.extend(found.into_iter().filter(|id| seen.insert(*id)));
        }
        if ids.is_empty() {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        let table = self.schema.table_of(related).ok_or(super::TABLE_MISSING)?;
        let layouts = &self.schema.layouts;
        let index = match &request.layout {
            Some(LayoutTarget::Key(key)) => layouts.iter().position(|l| l.id == *key),
            _ => layouts.iter().position(|l| {
                l.occurrence
                    .and_then(|o| self.schema.table_of(o))
                    .is_some_and(|t| t == table)
            }),
        }
        .ok_or(ErrorCode::LAYOUT_MISSING)?;
        let mut next = self
            .empty_window_on(index)
            .ok_or(ErrorCode::LAYOUT_MISSING)?;
        if next.table != table {
            return Err(super::TABLE_MISSING.into());
        }
        if request.show_only_related {
            next.found = ids;
        } else {
            next.found = self.all_records(table);
            next.current = next.found.iter().position(|id| *id == ids[0]).unwrap_or(0);
        }
        if request.new_window {
            next.found.shrink_to_fit();
        }
        Ok(next)
    }
}
