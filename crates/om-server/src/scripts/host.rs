//! The script engine's session over a hosted file: the [`ScriptHost`] and
//! [`CalcHost`] a Perform Script on Server request runs against
//! (script-runtime.md 11.3, 11.5).
//!
//! Each request gets a fresh session: one window on the file's first
//! layout with all records, and none of the client's layout, found set,
//! record, global field values or variables. Records change as FileMaker Pro
//! changes them, through the server's own write path: a record is locked for
//! the session when a step first changes it, and committed with the file's
//! rules (auto-enter, stored calculations, validation: `om_data::rules`, the
//! desktop client's) and op70's machinery (`writes::commit_records`, which
//! keeps the record list and indexes current), so every client registered
//! on the file is told of the change as for any client's commit
//! (write-path.md 6). The session changes the file and its locks through
//! the engine's operations (`crate::engine`: a commit, a lock and its
//! release, Set Next Serial Value, a reserved record id, a serial number,
//! the indexes a find built, the account steps' edits, the session's end
//! and the save after it) and delivers the notices they raise. Inside Open
//! Transaction the changes wait in an overlay that reads, finds and found
//! sets see, and Commit Transaction
//! writes them all or none. Calculations read the stored values, decoded
//! per field type in the file's formats ([`super::values`], every
//! repetition), related records through the file's relationships
//! ([`related`]), unstored calculations evaluated on the record and summary
//! fields over the found set ([`calculated`]); `Get` selectors that describe
//! the machine describe the server. Sort Records ([`sort`]) and finds with
//! stored requests ([`requests`]) work on the session's found set.
//!
//! The session has the requesting account's privileges: a verified
//! built-in set's ([Full Access], [Data Entry Only], [Read-Only Access],
//! session-identity.md 2.7), and an account in any other set fails closed
//! ([`Privileges::Unknown`]), except in the steps of a script set to run
//! with full access privileges (script-runtime.md 9.1).
//!
//! `ExecuteSQL` and `ExecuteSQLe` query the file as the session sees it
//! ([`SessionSource`] under `om_data::host::sql`): the open record and an
//! open transaction's changes over the file's records, the session's
//! global values, `field = value` through the file's indexes; a session
//! without the privileges to read records gets error 9 for every query.
//!
//! Steps this host does not implement fail with FileMaker's error 3, as a
//! step without a handler does on FileMaker Server (script-runtime.md 10.2).

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use log::{info, warn};
use om_calc::eval::{
    CalcHost, CalcLimits, Context, FieldId, FieldInfo, HostFunction, Storage, VarScope, Variables,
};
use om_calc::{CalcError, Ctx, Date, Locale, Time, TimeStyle, Timestamp, Value, ValueType};
use om_data::found::Findable;
use om_data::host::security::SetAccess;
use om_data::host::sql::FileSql;
use om_data::host::{CalcSchema, CalcSource, FileCalc, RecordValues, SessionInfo, Vars};
use om_data::rules::{self, Entry, RecordEnvironment, RecordPlan, WriteMode};
use om_data::sql::calc::Variant;
use om_data::sql::SqlError;
use om_data::summary::Summary;
use om_data::DataError;
use om_formula::{NameTable, Names};
use om_hbam::slot::uint_segment;
use om_hbam::{
    serial, Catalog, DataType, Field, FieldKind, FieldOptions, KeyTree, OwnedNode, RidList,
    SlotReader,
};
use om_protocol::write::{
    Conflict, CreateRecord, CreateRecordReply, GetSerial, KeyPath, KillAllLocks, SERIAL_INCREMENT,
};
use om_query::keys::TextKeys;
use om_scripts::runtime::serial_text;
use om_scripts::runtime::Fields as FieldSteps;
use om_scripts::runtime::{
    Accounts, Bar, CommitOptions, Dialogs, ErrorCode, ErrorLogEntry, FieldRef, FileId, Files,
    FindKind, FoundSets, HostError, HostResult, InsertTarget, LayoutTarget, Mode, Navigation,
    Network, NewWindow, PauseEnd, Platform, RecordList, RecordMove, Records, RelatedRecords,
    Replacement, ScriptAccess, ScriptHost, StepCall, TransactionOptions, Visibility, WindowId,
    WindowTarget, Windows,
};
use om_scripts::specs::SortSpec;
use om_scripts::{Script, ScriptCatalog, ScriptKind};

use super::find::{self, FindError, Request};
use super::{values, Control};
use crate::config::{Privileges, SCRIPT_CALC_LIMITS};
use crate::connection::Shared;
use crate::derived::CalcCatalogs;
use crate::engine::{
    AccountStamp, AdvanceSerial, ChangePassword, CommitScriptRecords, Cover, Credentials,
    DeleteAccount, Direction, Draft, EnableAccount, FileNotSaved, Operation, Overlay, Password,
    Read, ReadError, ReleaseLocks, ReleaseScriptLock, ReleaseSessionLocks, Reply, ReserveRecordIds,
    ResetPassword, SetNextSerial, TakeScriptLock, Version, NO_LIMIT,
};
use crate::hosting::Hosted;
use crate::locks::LockUser;
use crate::modcount;
use crate::writes::{self, RecordWrite};

mod calculated;
mod containers;
mod design;
mod files;
mod get;
mod mail;
mod portals;
mod related;
mod requests;
mod sort;
mod transfer;
mod url;

/// Keys under a base table `T` (write-path.md 5, query-program.md 7.1;
/// the global values, calc-values.md 13).
const INDEXES: u8 = 0x01;
const RECORDS: u8 = 0x05;
const GLOBALS: u8 = 0x08;
const RECORD_IDS: u8 = 0x0d;
/// The value index under `[T, 01, F]`.
const VALUE_INDEX: u8 = 0x00;

/// The script catalog (scripts.md).
const SCRIPTS: u8 = 17;

/// Field option bit: global storage (schema-path.md 5.5).
const GLOBAL_STORAGE: u32 = 0x1_0000;

/// FileMaker errors this host reports.
const RECORD_IN_USE: ErrorCode = ErrorCode(301);
/// "Unable to open file": a read of the file that failed
/// (docs/server-storage.md 5, "A script session's reads"), as a login and
/// Describe Security answer one.
const UNREADABLE: ErrorCode = ErrorCode(UNREADABLE_CODE as i32);
const UNREADABLE_CODE: u16 = 802;
const FIELD_LOCKED: ErrorCode = ErrorCode(201);
/// "Record access is denied".
const RECORD_ACCESS_DENIED: ErrorCode = ErrorCode(200);
const REPETITION_INVALID: ErrorCode = ErrorCode(111);
const TABLE_MISSING: ErrorCode = ErrorCode(106);
const NO_CRITERIA: ErrorCode = ErrorCode(400);
const NO_RECORDS_MATCH: ErrorCode = ErrorCode(401);
const NOT_UNIQUE: ErrorCode = ErrorCode(rules::error::NOT_UNIQUE);
const NOT_EXISTING: ErrorCode = ErrorCode(rules::error::NOT_EXISTING);
const NOT_IN_LIST: ErrorCode = ErrorCode(rules::error::NOT_IN_LIST);
/// Error 9, insufficient privileges, as a calculation's error.
const NO_PRIVILEGES: u16 = 9;

/// The step errors a session keeps for inspection, and the lines it writes
/// to the server's log; past these it only counts (`LogOrCountError`,
/// script-runtime.md 4.9).
const ERROR_LOG_KEPT: usize = 64;
const ERROR_LOG_LINES: u64 = 100;
/// How long a pause sleeps between checks of the script's abort flag
/// (`SMScriptRuntime::OnIdle` sleeps at most 100 ms at a time, 6.2).
const PAUSE_SLICE: Duration = Duration::from_millis(100);
/// How many records a scan or sort inside one step visits between checks
/// of the script's abort flag and time limit.
const ABORT_CHECK: usize = 256;
/// How many finders of one find request a query runs at a time. A
/// criterion becomes a finder per word, so a request can have thousands;
/// between batches the script's abort flag and time limit are checked, and
/// the file's store is not held for the whole find.
const FINDER_BATCH: usize = 64;

/// The record a window's calculations are evaluated on when it has no
/// current record (in Find mode, with an empty found set): field
/// references read the current find request's criteria or empty values
/// there and global fields their values, as FileMaker Server's engine
/// reads them (script oracle s18-find, script-runtime.md 13.21), where a
/// context without a record ends a field reference with 1224
/// (calc-values.md 13). No record has this id.
const NO_RECORD: u64 = u64::MAX;

/// The shared script runtime's handle for the current window.
const WINDOW: WindowId = 1;
/// The session's only file.
const FILE: FileId = 0;

/// `Get` selectors this host answers (catalogs/get-selectors.csv).
mod selector {
    pub const APPLICATION_VERSION: u8 = 1;
    pub const CURRENT_DATE: u8 = 2;
    pub const FILE_NAME: u8 = 5;
    pub const FILE_SIZE: u8 = 6;
    pub const FOUND_COUNT: u8 = 7;
    pub const HOST_NAME: u8 = 8;
    pub const LAYOUT_COUNT: u8 = 9;
    pub const LAYOUT_NAME: u8 = 10;
    pub const LAYOUT_NUMBER: u8 = 11;
    pub const SYSTEM_LANGUAGE: u8 = 12;
    pub const WINDOW_MODE: u8 = 13;
    pub const SYSTEM_PLATFORM: u8 = 16;
    pub const TOTAL_RECORD_COUNT: u8 = 19;
    pub const RECORD_NUMBER: u8 = 20;
    pub const REQUEST_COUNT: u8 = 22;
    pub const SORT_STATE: u8 = 27;
    pub const CURRENT_TIME: u8 = 29;
    pub const USER_NAME: u8 = 31;
    pub const ACCOUNT_NAME: u8 = 32;
    pub const RECORD_ID: u8 = 37;
    pub const RECORD_MODIFICATION_COUNT: u8 = 38;
    pub const FILE_PATH: u8 = 40;
    pub const APPLICATION_LANGUAGE: u8 = 59;
    pub const CURRENT_HOST_TIMESTAMP: u8 = 60;
    pub const LAYOUT_TABLE_NAME: u8 = 61;
    pub const CURRENT_TIMESTAMP: u8 = 63;
    pub const RECORD_OPEN_COUNT: u8 = 78;
    pub const RECORD_OPEN_STATE: u8 = 79;
    pub const UUID: u8 = 101;
    pub const PERSISTENT_ID: u8 = 102;
    pub const CURRENT_TIME_UTC_MILLISECONDS: u8 = 104;
    pub const DEVICE: u8 = 105;
    pub const MODIFIED_FIELDS: u8 = 110;
    pub const APPLICATION_ARCHITECTURE: u8 = 115;
    pub const FILE_LOCALE_ELEMENTS: u8 = 127;
    pub const CURRENT_TIME_UTC_MICROSECONDS: u8 = 133;
}

/// Microseconds from 1/1/0001 to the Unix epoch (FileMaker counts its UTC
/// clock from the former).
const EPOCH_MICROS: i128 = 62_135_596_800_000_000;

/// A layout as the session sees it.
#[derive(Clone, Debug)]
struct LayoutEntry {
    id: u64,
    name: String,
    /// The table occurrence it shows, when the occurrence exists.
    occurrence: Option<u64>,
}

/// The file's schema, read when the session starts and again after each
/// change ([`ServerHost::refresh_schema`]).
struct Schema {
    /// The version of the derived state it was read from: read again when
    /// the engine's derived state is another.
    version: Version,
    catalog: Arc<Catalog>,
    names: NameTable,
    /// Table occurrence -> base table.
    occurrences: HashMap<u64, u64>,
    layouts: Vec<LayoutEntry>,
    scripts: Vec<Arc<Script>>,
    /// The scripts set to run with full access privileges.
    full_access: BTreeSet<u64>,
    /// The catalogs record rules read, as a slot list, and the file's
    /// calculation schema from them, the derived state's
    /// ([`crate::derived::CalcCatalogs`]); `None` when they could not be
    /// read (every write is then refused).
    rules: Option<Arc<CalcCatalogs>>,
    /// The definitions of summary fields, by (table, field).
    summaries: HashMap<(u64, u64), Summary>,
    /// The schema with layouts and scripts for the Design functions, read
    /// when a calculation first asks, and the version of the derived state
    /// it was read at ([`design`]).
    design: std::cell::RefCell<Option<(Version, Option<Arc<CalcSchema>>)>>,
}

/// What a session's schema is read from, all of one version
/// ([`SchemaParts::read`]): the derived state's catalog and calculation
/// schema, the script catalog `[17]`, the summary fields' definitions, the
/// file's locale and language, and the layout the file opens on.
#[derive(Debug, PartialEq)]
struct SchemaParts {
    catalog: Arc<Catalog>,
    rules: Option<Arc<CalcCatalogs>>,
    scripts: Option<OwnedNode>,
    /// Each summary field's definition `[T, 3, 5, F, 09]`, assembled.
    summaries: Vec<calculated::StoredSummary>,
    locale: Locale,
    file_language: Option<u32>,
    opening: Option<u64>,
}

impl SchemaParts {
    fn read(read: Read<'_>) -> Result<SchemaParts, ReadError> {
        let derived = read.derived;
        let catalog = derived.shared_catalog();
        let scripts = read
            .view
            .subtree(&[&[SCRIPTS]], NO_LIMIT)?
            .map(Cow::into_owned);
        Ok(SchemaParts {
            summaries: calculated::summaries(read.view, &catalog)?,
            opening: design::opening_layout(read.view)?,
            rules: derived.calc_catalogs().cloned(),
            locale: derived.locale(),
            file_language: derived.file_language(),
            catalog,
            scripts,
        })
    }

    /// The parts the engine's derived state holds now, and its version: a
    /// reading taken for this read alone, counted in `reads`.
    fn read_now(
        shared: &Shared,
        hosted: &Hosted,
        reads: &SessionReads,
    ) -> Result<(Version, SchemaParts), ReadError> {
        reads.begin(hosted)?;
        let reading = shared.engine.read(hosted);
        let version = reading.read().derived.version();
        let parts = reading.serve(SchemaParts::read)?;
        Ok((version, parts))
    }
}

impl Schema {
    /// A schema with nothing in it, for a session that could not read the
    /// file's (it runs no script).
    fn unread() -> Schema {
        Schema {
            version: Version::default(),
            catalog: Arc::default(),
            names: NameTable::default(),
            occurrences: HashMap::new(),
            layouts: Vec::new(),
            scripts: Vec::new(),
            full_access: BTreeSet::new(),
            rules: None,
            summaries: HashMap::new(),
            design: Default::default(),
        }
    }

    fn load(version: Version, parts: SchemaParts, file: &str) -> Schema {
        let SchemaParts {
            catalog,
            rules,
            scripts,
            summaries,
            ..
        } = parts;
        let mut names = NameTable::default();
        // FileMaker Server's engine compiles no location function (s48):
        // `Evaluate` text naming one fails with 1208, also in a branch it
        // never takes. The rules', Design and privilege schemas withhold
        // them too.
        om_data::host::device::withhold_server_lacks(&mut names);
        let mut occurrences = HashMap::new();
        for occurrence in &catalog.table_occurrences {
            if let Some(table) = occurrence.base_table() {
                names.add_occurrence(occurrence.id, &occurrence.name, table);
                occurrences.insert(occurrence.id, table);
            }
        }
        for table in &catalog.tables {
            for field in &table.fields {
                names.add_field(table.id, field.id, &field.name);
                names.set_summary_field(table.id, field.id, field.kind == FieldKind::Summary);
            }
        }
        let layouts = catalog
            .layouts
            .iter()
            .map(|layout| LayoutEntry {
                id: layout.id,
                name: layout.name.clone(),
                occurrence: layout
                    .layout_def
                    .as_deref()
                    .and_then(|def| om_layout::LayoutDef::decode(def).ok())
                    .and_then(|def| om_layout::occurrence_id(def.table_alias_key))
                    .filter(|o| occurrences.contains_key(o)),
            })
            .collect();
        let scripts = scripts
            .map(|node| scripts_of(&node, file))
            .unwrap_or_default();
        let full_access = scripts
            .iter()
            .filter(|s| s.runs_with_full_access())
            .map(|s| s.id)
            .collect();
        Schema {
            version,
            catalog,
            names,
            occurrences,
            layouts,
            scripts,
            full_access,
            rules,
            summaries: summaries
                .into_iter()
                .map(|(field, bytes)| (field, Summary::decode(&bytes)))
                .collect(),
            design: Default::default(),
        }
    }

    /// The file's calculation schema, when its catalogs could be read.
    fn calc(&self) -> Option<&Arc<CalcSchema>> {
        self.rules.as_ref().map(|rules| &rules.schema)
    }

    /// The record rules of `table` (`om_data::rules`): an error when the
    /// server cannot enforce one of them.
    fn plan(&self, table: u64) -> Result<RecordPlan, DataError> {
        let rules = self
            .rules
            .as_ref()
            .ok_or_else(|| DataError::new("The file's field catalogs could not be read."))?;
        let calc = &rules.schema;
        let tree = KeyTree::from_slots(SlotReader::new(&rules.wire))
            .map_err(|e| DataError::new(format!("The file's field catalogs: {e}")))?;
        let definition = self
            .catalog
            .table(table)
            .ok_or_else(|| DataError::with_code(106, "The table is missing."))?;
        RecordPlan::from_file_schema(definition, &tree, calc)
    }

    fn table_of(&self, occurrence: u64) -> Option<u64> {
        self.occurrences.get(&occurrence).copied()
    }

    /// The definition of a field of the table `occurrence` shows.
    fn field(&self, occurrence: u64, field: u64) -> Option<(u64, &Field)> {
        let table = self.table_of(occurrence)?;
        Some((table, self.catalog.table(table)?.field(field)?))
    }
}

/// The scripts of a script catalog node `[17]`.
fn scripts_of(node: &OwnedNode, file: &str) -> Vec<Arc<Script>> {
    let decoded = OwnedNode::list(Vec::new(), vec![node.clone()])
        .to_wire()
        .ok_or_else(|| "a key too long for a slot".to_string())
        .and_then(|wire| {
            let tree = KeyTree::from_slots(SlotReader::new(&wire)).map_err(|e| e.to_string())?;
            ScriptCatalog::decode(&tree).map_err(|e| e.to_string())
        });
    match decoded {
        Ok(catalog) => catalog.scripts.into_iter().map(Arc::new).collect(),
        Err(e) => {
            warn!("{file:?}: reading the script catalog: {e}");
            Vec::new()
        }
    }
}

/// The session's window: its layout, found set, current record and mode.
#[derive(Clone, Debug)]
struct Window {
    /// Index into the schema's layouts.
    layout: usize,
    occurrence: u64,
    table: u64,
    /// Record ids in found-set order.
    found: Vec<u64>,
    current: usize,
    mode: Mode,
    /// The current record when Find mode was entered, which a find
    /// without criteria returns to.
    browse_current: usize,
    /// The sort order of the found set (Sort Records) and the occurrence
    /// it was sorted on, until the found set is replaced.
    sort: Option<sort::WindowSort>,
    /// The active portal row ([`portals`]).
    portal: Option<portals::ActiveRow>,
}

impl Window {
    fn record(&self) -> Option<u64> {
        self.found.get(self.current).copied()
    }
}

/// A window of the session other than the current one, with what each
/// window keeps of its own: its layout, found set, record and mode, and
/// Find mode's requests (script-runtime.md 13.25).
struct Parked {
    name: Option<String>,
    serial: u32,
    window: Option<Window>,
    requests: Vec<Request>,
    last_find: Vec<Request>,
    request_count: usize,
    focus: Option<get::Focus>,
    request_open: bool,
}

/// Heap allocations retained by a window's found set, sort, portal state
/// and Find state.
fn window_data_bytes(window: Option<&Window>, requests: [&Vec<Request>; 2]) -> usize {
    let window_bytes = window.map_or(0, |window| {
        let sort = window.sort.as_ref().map_or(0, |sort| {
            sort.spec.fields.capacity() * size_of::<om_scripts::specs::SortEntry>()
        });
        let portal = window.portal.as_ref().map_or(0, |row| row.name.capacity());
        (window.found.capacity() * size_of::<u64>())
            .saturating_add(sort)
            .saturating_add(portal)
    });
    requests.into_iter().fold(window_bytes, |total, requests| {
        let bytes = requests.iter().fold(
            requests.capacity() * size_of::<Request>(),
            |total, request| {
                request.criteria.iter().fold(
                    total.saturating_add(request.criteria.capacity() * size_of::<(u64, String)>()),
                    |total, (_, text)| total.saturating_add(text.capacity()),
                )
            },
        );
        total.saturating_add(bytes)
    })
}

/// A record being edited: locked for the session, its contents changed
/// here until it is committed (FileMaker's open record).
#[derive(Clone, Debug)]
struct OpenRecord {
    table: u64,
    id: u64,
    /// The whole record as it will be written.
    node: OwnedNode,
    /// Created by New Record and never committed.
    new: bool,
    /// The cells steps set and where each staged value came from.
    changed: BTreeMap<u64, CellSource>,
    /// Set when the rules already ran on the record (an imported row,
    /// with the import's own entry options): a commit writes what they
    /// left and applies its rules only to the cells changed since.
    ruled: Option<Box<Ruled>>,
    /// The serial numbers generated on creation that a new record took
    /// when New Record created it, by field: in `node` from then on, and
    /// entered again by its rules at the commit.
    serials: BTreeMap<u64, String>,
    /// The window's layout number and the current privilege set when a
    /// step last opened or changed the record ([`ServerHost::step_context`]):
    /// what its formulas read at the commit, which may come after the
    /// script went to another layout or left a step running with full
    /// access (Commit Transaction, #187). A new record's also keeps, from
    /// its creation, its place in the found set and the values New Record
    /// gave auto-entries that do not replace an existing value
    /// ([`ServerHost::preview_new_record`]).
    /// Boxed: an open record is held in a transaction's [`Change`].
    context: Box<rules::WriteContext>,
    /// Staged by Relookup Field Contents with no edit of its own (any
    /// later edit clears it): Commit Transaction writes it only when its
    /// rules change a cell.
    relooked: bool,
    /// Relookup Field Contents staged the record in the transaction, its
    /// lookup left for Commit Transaction's rules: an import does not
    /// update it.
    relookup: bool,
    /// A new record's creation clock (#474): the date, time, timestamp and
    /// UUID its rules read, at New Record for what a script reads of it
    /// before the commit, and again at the commit, which so stores what
    /// was read. `None` for an existing record or an imported row.
    created: Option<Box<CreatedClock>>,
    /// A new record's values as its rules would compute them now
    /// ([`ServerHost::preview_new_record`]), by cell: what a script reads of
    /// the open record over `node`, and only that. They are not the
    /// record's: its commit computes them again (keeping what its creation
    /// gave a non-replacing auto-entry), and nothing else reads them (a
    /// duplicate, a transaction's other records, its unique values), so
    /// `node` holds only what the steps set.
    preview: BTreeMap<u64, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellSource {
    Entered,
    /// Rules can clear a copy even when the new record's base is empty.
    Copied,
}

/// A row's write mode, the values it holds, the changes made to it and how
/// they were entered: what its lookups and rules are read from.
type RowInputs<'a> = (
    WriteMode,
    &'a BTreeMap<u64, String>,
    &'a BTreeMap<u64, Option<String>>,
    Entry<'a>,
);

/// What a new record's rules read of the clock (#474).
#[derive(Clone, Debug)]
struct CreatedClock {
    date: String,
    time: String,
    timestamp: String,
    uuid: String,
}

/// The record rules' state of an [`OpenRecord`] they already ran on.
#[derive(Clone, Debug, Default)]
struct Ruled {
    /// Every cell the rules wrote (auto-entered and computed values with
    /// the entered ones): what a rebase on the file keeps.
    written: BTreeSet<u64>,
    /// The record's text as the rules left it, kept when a cell first
    /// changes after them: the base the next rules run starts from.
    base: Option<BTreeMap<u64, String>>,
    /// The cells changed since the rules ran.
    since: BTreeSet<u64>,
}

impl OpenRecord {
    /// Before a step changes a cell: keep the record as the rules left it.
    fn before_change(&mut self) {
        if let Some(ruled) = &mut self.ruled {
            if ruled.base.is_none() {
                ruled.base = Some(texts(&self.node));
            }
        }
    }

    /// A step changed `cell`.
    fn changed_cell(&mut self, cell: u64) {
        self.relooked = false;
        self.changed.insert(cell, CellSource::Entered);
        if let Some(ruled) = &mut self.ruled {
            ruled.since.insert(cell);
        }
    }
}

/// What an open transaction holds for one record.
#[derive(Clone, Debug)]
enum Change {
    /// The record as it will be written: every edit since Open Transaction
    /// merged, the fields they changed, created in the transaction or not.
    Write(OpenRecord),
    /// A record of the file deleted in the transaction.
    Delete,
}

/// Open Transaction: its options and the changes Commit Transaction writes,
/// by (table, record). Reads, finds and found sets go through it; the
/// records it holds stay locked until the transaction ends.
#[derive(Debug)]
struct Transaction {
    options: TransactionOptions,
    changes: BTreeMap<(u64, u64), Change>,
    /// The text index keys the changed records hold in fields whose values
    /// must be unique or existing, by (table, field), built when a write
    /// first checks one and kept current by every change: checking a value
    /// against the transaction's records costs a lookup, not a pass over
    /// them (an import stages every row here).
    values: std::cell::RefCell<HashMap<(u64, u64), FieldValues>>,
}

/// The records of a transaction holding each text index key in one field.
#[derive(Debug)]
struct FieldValues {
    /// The field's cells (its repetitions).
    cells: Vec<u64>,
    /// How the field's index keys text.
    keys: TextKeys,
    holders: HashMap<Vec<u8>, BTreeSet<u64>>,
}

impl FieldValues {
    /// The keys `node` holds in the field.
    fn keys_of(&self, node: &OwnedNode) -> BTreeSet<Vec<u8>> {
        self.cells
            .iter()
            .filter_map(|cell| node.child(&uint_segment(*cell)).and_then(values::cell_text))
            .filter(|text| !text.is_empty())
            .filter_map(|text| self.keys.key(&text))
            .collect()
    }

    fn add(&mut self, id: u64, change: &Change) {
        if let Change::Write(record) = change {
            for key in self.keys_of(&record.node) {
                self.holders.entry(key).or_default().insert(id);
            }
        }
    }

    fn take(&mut self, id: u64, change: &Change) {
        if let Change::Write(record) = change {
            for key in self.keys_of(&record.node) {
                if let Some(ids) = self.holders.get_mut(&key) {
                    ids.remove(&id);
                    if ids.is_empty() {
                        self.holders.remove(&key);
                    }
                }
            }
        }
    }
}

impl Transaction {
    fn new(options: TransactionOptions) -> Self {
        Transaction {
            options,
            changes: BTreeMap::new(),
            values: Default::default(),
        }
    }

    /// Set the change of record `key`, returning the one it replaces.
    fn insert(&mut self, key: (u64, u64), change: Change) -> Option<Change> {
        let old = self.changes.remove(&key);
        for ((table, _), values) in self.values.get_mut().iter_mut() {
            if *table == key.0 {
                if let Some(old) = &old {
                    values.take(key.1, old);
                }
                values.add(key.1, &change);
            }
        }
        self.changes.insert(key, change);
        old
    }

    fn remove(&mut self, key: &(u64, u64)) -> Option<Change> {
        let old = self.changes.remove(key)?;
        for ((table, _), values) in self.values.get_mut().iter_mut() {
            if *table == key.0 {
                values.take(key.1, &old);
            }
        }
        Some(old)
    }

    /// Change every held record in place (a rebase on the file); the value
    /// index is built again when next needed.
    fn rebase_each(&mut self, mut rebase: impl FnMut(&mut OpenRecord)) {
        for change in self.changes.values_mut() {
            if let Change::Write(record) = change {
                rebase(record);
            }
        }
        self.values.get_mut().clear();
    }

    /// The records of `table` the transaction changed that hold text index
    /// key `key` (keyed as `keys`) in one of `cells`, the repetitions of
    /// `field`.
    fn holders(
        &self,
        table: u64,
        field: u64,
        cells: &[u64],
        (keys, key): (TextKeys, &[u8]),
    ) -> BTreeSet<u64> {
        let mut values = self.values.borrow_mut();
        let field_values = values.entry((table, field)).or_insert_with(|| {
            let mut built = FieldValues {
                cells: cells.to_vec(),
                keys,
                holders: HashMap::new(),
            };
            for ((_, id), change) in self.changes.range((table, 0)..=(table, u64::MAX)) {
                built.add(*id, change);
            }
            built
        });
        field_values.holders.get(key).cloned().unwrap_or_default()
    }
}

/// The step errors of a session, as the server's event log has them
/// (script-runtime.md 4.9): the last [`ERROR_LOG_KEPT`] kept, the first
/// [`ERROR_LOG_LINES`] logged, a run of the same error at the same step
/// logged once with its count.
#[derive(Debug, Default)]
pub(crate) struct ErrorLog {
    recent: VecDeque<ErrorLogEntry>,
    total: u64,
    lines: u64,
    /// The last error's place and how often it repeated since it was
    /// logged.
    repeated: Option<(String, u64)>,
}

impl ErrorLog {
    fn push(&mut self, file: &str, entry: &ErrorLogEntry) {
        self.total += 1;
        if self.recent.len() == ERROR_LOG_KEPT {
            self.recent.pop_front();
        }
        self.recent.push_back(entry.clone());
        // Names as `Debug` quotes them, so that a quote in one is escaped
        // (error reports withhold quoted text: `crate::reporting`).
        let line = format!(
            "{file:?}: script {:?} - step {:?} (line {}): {}",
            entry.script, entry.step_name, entry.line, entry.code
        );
        match &mut self.repeated {
            Some((last, count)) if *last == line => *count += 1,
            _ => {
                self.flush();
                if self.lines < ERROR_LOG_LINES {
                    self.lines += 1;
                    info!("{line}");
                }
                self.repeated = Some((line, 0));
            }
        }
    }

    /// Log how often the last error repeated.
    fn flush(&mut self) {
        if let Some((line, count)) = self.repeated.take() {
            if count > 0 && self.lines < ERROR_LOG_LINES {
                self.lines += 1;
                info!("{line} (repeated {count} more times)");
            }
        }
    }

    /// The step errors kept, oldest first.
    #[cfg(test)]
    pub fn entries(&self) -> impl Iterator<Item = &ErrorLogEntry> {
        self.recent.iter()
    }

    /// How many step errors there were.
    pub fn total(&self) -> u64 {
        self.total
    }
}

/// `[T, 05, R]`.
fn record_path(table: u64, id: u64) -> KeyPath {
    vec![uint_segment(table), vec![RECORDS], serial::encode(id)]
}

fn segments(path: &KeyPath) -> Vec<&[u8]> {
    path.iter().map(Vec::as_slice).collect()
}

/// The cell of repetition `repetition` of `field` in a record: the field's
/// own key for the first, `F * 256 + n` for repetitions 2 to 255
/// (execute-sql.md, reading `.fmp12` files); `None` beyond, whose storage
/// is not specified.
fn cell_id(field: u64, repetition: u32) -> Option<u64> {
    match repetition {
        0 | 1 => Some(field),
        2..=255 => field.checked_mul(256).map(|f| f + u64::from(repetition)),
        _ => None,
    }
}

/// A script find's failed query as the step's error: what OpenMaker cannot
/// do (an index it cannot key, #572) is 3, as FileMaker reports a criterion
/// it cannot use; another failure is the query's own code.
fn find_failure(error: om_query::QueryError) -> FindError {
    match error {
        om_query::QueryError::Unimplemented(_)
        | om_query::QueryError::Unsupported(..)
        | om_query::QueryError::UnkeyedIndex => FindError::Unsupported,
        error => FindError::Query(error.code()),
    }
}

/// What a session knows of its reads of its file ([`ServerHost::read`]),
/// shared with its record rules' container reader.
#[derive(Debug, Default)]
pub(super) struct SessionReads {
    /// A read failed: the run ends after the step it failed in, and the
    /// session has no effect outside itself but releasing what it holds
    /// (docs/server-storage.md 5, "A read that fails ends the run").
    failed: AtomicBool,
}

impl SessionReads {
    /// A reading of `hosted` is about to be taken: in a test that asked for
    /// it, counted and failed (`Hosted::read_fault`).
    fn begin(&self, hosted: &Hosted) -> Result<(), ReadError> {
        #[cfg(test)]
        hosted.script_read()?;
        #[cfg(not(test))]
        let _ = hosted;
        Ok(())
    }

    /// A read of `hosted` that failed: logged and kept.
    fn failed(&self, hosted: &Hosted, error: &ReadError) {
        warn!(
            "{:?}: a script session's read of the file failed: {error}",
            hosted.name
        );
        self.failed.store(true, Ordering::Relaxed);
    }

    fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }
}

/// `read` of `hosted` as the engine holds it now, through a reading taken
/// for this read alone ([`ServerHost::read`]); a read that fails is logged
/// and kept in `reads`.
fn read_file<T: PartialEq + std::fmt::Debug>(
    shared: &Shared,
    hosted: &Hosted,
    reads: &SessionReads,
    read: impl FnMut(Read<'_>) -> Result<T, ReadError>,
) -> Result<T, ReadError> {
    let result = reads
        .begin(hosted)
        .and_then(|()| shared.engine.read(hosted).serve(read));
    if let Err(error) = &result {
        reads.failed(hosted, error);
    }
    result
}

/// What an overlay lays over a version for a find inside a transaction
/// (`engine::Overlay`): table `table`'s records as the transaction wrote
/// them, `records`, alone, its record-id list holding theirs, and no
/// stored index, so that a find builds each index it reads from those
/// records alone (docs/server-storage.md 5, "The overlay view"). The rest
/// of the table, its field definitions included, is the version's.
pub(super) fn transaction_cover(table: u64, records: &[(u64, &OwnedNode)]) -> Vec<Cover> {
    let t = uint_segment(table);
    let mut list = OwnedNode::list(vec![RECORDS], Vec::new());
    let mut ids = RidList::new();
    for (id, record) in records {
        list.put(&[&serial::encode(*id)], (*record).clone());
        ids.insert(*id);
    }
    vec![
        (vec![t.clone(), vec![INDEXES]], None),
        (vec![t.clone(), vec![RECORDS]], Some(list)),
        (
            vec![t, vec![RECORD_IDS]],
            Some(ids.to_node(vec![RECORD_IDS])),
        ),
    ]
}

/// A hosted file as a script find's query source ([`om_query::Source`]),
/// read through a reading: its schema from the derived state, its nodes
/// through a view that keeps the first read that failed
/// ([`FindSource::failed`], which a find answers with 802), and each index
/// a find reads that the file lacks built on demand from the view's
/// records, noted in `waiting` (`derived::index_on_demand`): the find's own,
/// added to the file's only once the find ended without a failed read
/// ([`ServerHost::store_built_indexes`]).
pub(super) struct FindSource<'r> {
    view: crate::engine::Noted<'r>,
    derived: &'r crate::derived::Derived,
    waiting: &'r crate::engine::Waiting,
}

impl<'r> FindSource<'r> {
    /// The source reading `view`, with `derived`'s schema, noting the
    /// indexes it builds in `waiting`.
    pub(super) fn over(
        view: &'r dyn crate::engine::View,
        derived: &'r crate::derived::Derived,
        waiting: &'r crate::engine::Waiting,
    ) -> Self {
        FindSource {
            view: crate::engine::Noted::new(view),
            derived,
            waiting,
        }
    }

    /// The first read that failed, if one did.
    pub(super) fn failed(&self) -> Result<(), ReadError> {
        self.view.failed()
    }
}

impl om_query::Source for FindSource<'_> {
    fn catalog(&self) -> om_hbam::Result<Catalog> {
        Ok(self.derived.catalog().clone())
    }

    fn node(&self, path: &[&[u8]]) -> om_hbam::Result<Option<Cow<'_, OwnedNode>>> {
        Ok(crate::engine::View::subtree(&self.view, path, NO_LIMIT)?)
    }

    /// The node alone, read through the view.
    fn head(&self, path: &[&[u8]]) -> om_hbam::Result<Option<om_query::Head>> {
        Ok(
            crate::engine::View::node(&self.view, path)?.map(|head| om_query::Head {
                list: head.list,
                value: head.value.map(Cow::into_owned),
            }),
        )
    }

    /// Listed through the view a page at a time (a field's index, which a
    /// find reads an entry at a time).
    fn children(&self, path: &[&[u8]]) -> om_hbam::Result<Option<om_query::Children<'_>>> {
        crate::connection::ViewListing::of(&self.view, path)
    }

    /// The record list's entries as the view lists them, never held as a
    /// tree.
    fn record_ids(&self, table: &[u8]) -> om_hbam::Result<om_hbam::RidList> {
        crate::connection::listed_record_ids(&self.view, table)
    }

    fn index_on_demand(
        &self,
        table: &[u8],
        field: &[u8],
        kind: u8,
    ) -> Result<Option<OwnedNode>, om_query::QueryError> {
        crate::derived::index_on_demand(&self.view, self.derived, self.waiting, table, field, kind)
    }
}

/// A server script session.
pub(crate) struct ServerHost {
    shared: Arc<Shared>,
    hosted: Arc<Hosted>,
    /// The session's lock user; its connection id is the session's own, so
    /// its changes notify every client, the requester included.
    user: LockUser,
    /// What other users see as the holder of the session's locks.
    holder: String,
    account: String,
    /// The record key of the account the session logged in with, when it
    /// did: Change Password changes that account's password, whatever its
    /// name is by then. A session without one changes none.
    account_key: Option<Vec<u8>>,
    locale: Locale,
    /// The file's own language, `None` when its locale record does not
    /// decode ([`Store::file_language`]).
    file_language: Option<u32>,
    today: Date,
    schema: Schema,
    window: Option<Window>,
    /// The current window's name; `None` for the file's name, which names
    /// a session's first window.
    window_name: Option<String>,
    /// Which window of the session the current one is (0 the first), for
    /// its `Get ( WindowUUID )`.
    window_serial: u32,
    /// The session's other windows, the most recently current last
    /// (script-runtime.md 13.25).
    others: Vec<Parked>,
    /// How many windows the session has opened after its first.
    windows_opened: u32,
    /// A step closed the session's last window: the script stops.
    windows_closed: bool,
    record: Option<OpenRecord>,
    /// Open Transaction and the changes since.
    transaction: Option<Transaction>,
    /// Global field values of this session (no client's are passed).
    globals: HashMap<(u64, u64, u32), Value>,
    locals: Variables,
    global_vars: Variables,
    /// The requests of Find mode.
    requests: Vec<Request>,
    last_find: Vec<Request>,
    /// How many requests the last Perform Find ran with, found or not, or
    /// Find mode had when the window left it: `Get ( RequestCount )`
    /// outside Find mode (script oracle s18-find, s31, s33).
    request_count: usize,
    /// The field with the focus ([`get`]).
    focus: Option<get::Focus>,
    /// Find mode's New Request made the current request, which counts as
    /// an open record (`Get ( RecordOpenState )` 1, s31, s33).
    request_open: bool,
    /// Step errors, as the server's event log has them (script-runtime.md
    /// 4.9).
    pub log: ErrorLog,
    /// What the account may do.
    privileges: Privileges,
    /// The account's privilege set as its login verified it, for the
    /// scripts it may run (session-identity.md 2.2); `None`: as
    /// [`Self::privileges`] says.
    access: Option<SetAccess>,
    /// A step of a script set to run with full access privileges is
    /// executing (script-runtime.md 9.1).
    elevated: bool,
    /// The script's abort flag and time limit.
    control: Control,
    /// What one calculation of the script may build.
    calc_limits: CalcLimits,
    /// The data files the session has open ([`files`]), closed when it
    /// ends.
    data_files: files::DataFiles,
    #[cfg(windows)]
    temporary: files::Temporary,
    /// Each table's record rules, read when the session first writes to it.
    plans: HashMap<u64, Result<Arc<RecordPlan>, DataError>>,
    /// How deep unstored calculations and summaries are being read inside
    /// one another ([`calculated`]).
    reading: Cell<u32>,
    /// A calculation of the current step read a stored cell whose text
    /// the server cannot read, as empty ([`Self::note_unread`]): the step
    /// writes no field ([`Self::store_value`]).
    read_unreadable: Cell<bool>,
    /// Container data steps set that no commit stored yet ([`containers`]).
    pending: containers::Pending,
    /// Whether a read of the file failed, which ends the run and stops the
    /// session's writes, and how many readings the current call into the
    /// host took ([`SessionReads`]). Shared with the record rules'
    /// container reader.
    reads: Arc<SessionReads>,
    /// Why the session could not read the file's schema when it started,
    /// if it could not: it runs no script (802, `scripts::execute`).
    unread: Option<ReadError>,
}

impl ServerHost {
    /// A session of `account` with `privileges` on `hosted`, with lock user
    /// connection `session` (an id no client connection uses).
    pub fn new(
        shared: Arc<Shared>,
        hosted: Arc<Hosted>,
        session: u32,
        account: &str,
        privileges: Privileges,
    ) -> Self {
        // The file's formats (file-metadata.md 2): FileMaker Server
        // evaluates with the file's locale record.
        let reads = Arc::new(SessionReads::default());
        let (schema, locale, file_language, opening, unread) =
            match SchemaParts::read_now(&shared, &hosted, &reads) {
                Ok((version, parts)) => {
                    let (locale, language) = (parts.locale.clone(), parts.file_language);
                    let opening = parts.opening;
                    let schema = Schema::load(version, parts, &hosted.name);
                    (schema, locale, language, opening, None)
                }
                Err(error) => {
                    reads.failed(&hosted, &error);
                    (Schema::unread(), Locale::en_us(), None, None, Some(error))
                }
            };
        let mut host = ServerHost {
            holder: format!("{} (script engine, {account})", shared.identity.name),
            shared,
            hosted,
            user: LockUser {
                connection: session,
                txn: 1,
            },
            account: account.to_string(),
            account_key: None,
            locale,
            file_language,
            today: today(),
            schema,
            window: None,
            window_name: None,
            window_serial: 0,
            others: Vec::new(),
            windows_opened: 0,
            windows_closed: false,
            record: None,
            transaction: None,
            globals: HashMap::new(),
            locals: Variables::new(),
            global_vars: Variables::new(),
            requests: Vec::new(),
            last_find: Vec::new(),
            request_count: 0,
            focus: None,
            request_open: false,
            log: ErrorLog::default(),
            privileges,
            access: None,
            elevated: false,
            control: Control::unlimited(),
            calc_limits: SCRIPT_CALC_LIMITS,
            data_files: files::DataFiles::default(),
            #[cfg(windows)]
            temporary: files::Temporary::default(),
            plans: HashMap::new(),
            reading: Cell::new(0),
            read_unreadable: Cell::new(false),
            pending: containers::Pending::default(),
            reads,
            unread,
        };
        // The file's "switch to layout" layout, else its first layout,
        // with all records (script-runtime.md 9.2).
        if let Some(index) = opening
            .and_then(|id| {
                host.schema
                    .layouts
                    .iter()
                    .position(|l| l.id == id && l.occurrence.is_some())
            })
            .or_else(|| {
                host.schema
                    .layouts
                    .iter()
                    .position(|l| l.occurrence.is_some())
            })
        {
            host.window = host.window_on(index);
        }
        host
    }

    #[cfg(test)]
    pub fn calc_context_for_test(&mut self) -> Context {
        ScriptHost::calc_context(self)
    }

    /// Whether the session has a window: FileMaker's error 112 otherwise
    /// (`SMScriptRuntime::ExecuteScript`, 11.3).
    pub fn has_window(&self) -> bool {
        self.window.is_some()
    }

    /// Whether the session could not read the file's schema when it
    /// started: it runs no script, which ends with 802
    /// (docs/server-storage.md 5, "A script session's reads").
    pub fn unread(&self) -> bool {
        self.unread.is_some()
    }

    /// `read` of the file as the engine holds it now, through a reading of
    /// the session's own, taken for this read and let go when it returns
    /// (docs/server-storage.md 5, "A script session's reads"): never held
    /// across a write the session submits, so each read sees the session's
    /// own commits, and never taken while another is held on this thread
    /// (`read` reads only through the [`Read`] it is given). A call into
    /// the host takes at most one ([`Self::call`]). A read that fails is
    /// logged and kept ([`SessionReads`]): the run ends after the step.
    fn read<T: PartialEq + std::fmt::Debug>(
        &self,
        read: impl FnMut(Read<'_>) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        read_file(&self.shared, &self.hosted, &self.reads, read)
    }

    /// [`Self::read`] for a read of the file's accounts
    /// (`Reading::serve_with_accounts`).
    fn read_accounts<T: PartialEq + std::fmt::Debug>(
        &self,
        read: impl FnMut(Read<'_>) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        let result = self.reads.begin(&self.hosted).and_then(|()| {
            self.shared
                .engine
                .read(&self.hosted)
                .serve_with_accounts(read)
        });
        if let Err(error) = &result {
            self.note_failed_read(error);
        }
        result
    }

    /// [`Self::read`] for a find (`Reading::serve_find`).
    pub(super) fn read_find<T: PartialEq + std::fmt::Debug>(
        &self,
        read: impl FnMut(Read<'_>) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        let result = self
            .reads
            .begin(&self.hosted)
            .and_then(|()| self.shared.engine.read(&self.hosted).serve_find(read));
        if let Err(error) = &result {
            self.note_failed_read(error);
        }
        result
    }

    /// [`Self::read_find`], with the engine's derived state of the same
    /// reading, for work done once the reading is let go.
    fn read_find_with_derived<T: PartialEq + std::fmt::Debug>(
        &self,
        read: impl FnMut(Read<'_>) -> Result<T, ReadError>,
    ) -> Result<(T, crate::derived::Derived), ReadError> {
        let result = self.reads.begin(&self.hosted).and_then(|()| {
            let reading = self.shared.engine.read(&self.hosted);
            let derived = reading.read().derived.clone();
            Ok((reading.serve_find(read)?, derived))
        });
        if let Err(error) = &result {
            self.note_failed_read(error);
        }
        result
    }

    /// A read of the file failed: the run ends after the step, and the
    /// session writes nothing more.
    fn note_failed_read(&self, error: &ReadError) {
        self.reads.failed(&self.hosted, error);
    }

    /// Whether a read of the file failed in this session.
    fn read_failed(&self) -> bool {
        self.reads.has_failed()
    }

    /// 802 when a read of the file failed in this session: no change to
    /// the file, by any path, until the session ends, so that nothing read
    /// as missing is written.
    fn refuse_after_failed_read(&self) -> HostResult {
        match self.read_failed() {
            true => Err(UNREADABLE.into()),
            false => Ok(()),
        }
    }

    /// 802 when a read of the file failed in this session, for a step whose
    /// effect is outside the session and the file engine: a file written,
    /// made, renamed or deleted, mail sent, a request made. Each such method
    /// of the host calls it before its effect (the `Files` and `Network`
    /// impls, Export Field Contents), and
    /// `scripts::tests::a_failed_read_stops_every_effect_outside_the_file`
    /// lists them (docs/server-storage.md 5, "A read that fails ends the
    /// run").
    fn refuse_outside_effect(&self) -> HostResult {
        self.refuse_after_failed_read()
    }

    /// A step closed the session's last window (13.25: the script stops,
    /// and FileMaker Server's run ends with 0 and no result).
    pub fn closed_last_window(&self) -> bool {
        self.windows_closed
    }

    /// The record key of the account the session logged in with.
    pub fn set_account_key(&mut self, key: &[u8]) {
        self.account_key = Some(key.to_vec());
    }

    /// The script's abort flag and time limit.
    pub fn set_control(&mut self, control: Control) {
        self.control = control;
    }

    /// What one calculation of the script may build.
    pub fn set_calc_limits(&mut self, limits: CalcLimits) {
        self.calc_limits = limits;
    }

    /// The account's privilege set, which decides the scripts it may run.
    pub fn set_access(&mut self, access: Option<SetAccess>) {
        self.access = access;
    }

    /// End the session: revert an unfinished transaction, commit the open
    /// record as closing the window does (revert it when the script was
    /// aborted or the commit fails), release every lock and save what the
    /// session left unsaved. Returns the error the script's result reports
    /// (`scripts::run`): 802 when a read of the file failed (then nothing
    /// is committed or saved); else the open record's commit's error when
    /// it failed, as its edit is lost; else the save's FileMaker error
    /// (800, 809 or 810) when that save did not confirm that the file on
    /// disk holds it.
    pub fn close(&mut self) -> Option<u16> {
        self.refresh_schema();
        if self.transaction.is_some() {
            let _ = Records::revert_transaction(self);
        }
        // After a read that failed, what the session has not committed is
        // reverted, its open record too: nothing read as missing reaches
        // the file (docs/server-storage.md 5, "A script session's reads").
        let mut not_committed = None;
        if self.control.aborted().is_some() || self.read_failed() {
            self.drop_open();
        } else if let Err(e) = self.commit_open(Entry::script(false, false)) {
            warn!(
                "{:?}: the script's last record was not committed: {e:?}",
                self.hosted.name
            );
            self.drop_open();
            not_committed = Some(match e {
                HostError::Error(code) => code.0 as u16,
                HostError::Unsupported | HostError::Pending => ErrorCode::UNAVAILABLE.0 as u16,
            });
        }
        self.release_locks();
        // The record ids the session reserved for records it did not
        // commit wait unsaved for a commit; with none left to come they are
        // saved now, with anything else the file holds unsaved, as op240's
        // Save saves them (`engine::Save::Requested`). Not after a read
        // that failed: the session writes nothing more.
        let save = (!self.read_failed()).then(|| {
            self.shared
                .engine
                .submit(&self.hosted, Operation::SaveFile)
                .reply
        });
        let saved = match save.unwrap_or(Reply::SaveFile(Ok(()))) {
            Reply::SaveFile(Err(FileNotSaved::Failed(error) | FileNotSaved::Unknown(error))) => {
                warn!(
                    "{:?}: the save at the script's end failed: {error}",
                    self.hosted.name
                );
                Some(error.code)
            }
            _ => None,
        };
        self.data_files.close_all();
        self.remove_temporary_folder();
        self.log.flush();
        if self.log.total() > ERROR_LOG_LINES {
            info!(
                "{:?}: the script had {} step errors",
                self.hosted.name,
                self.log.total()
            );
        }
        // A read that failed, also one at the end, is the run's error.
        if self.read_failed() {
            return Some(UNREADABLE_CODE);
        }
        not_committed.or(saved)
    }

    /// Release every lock of the session (also those of a transaction or
    /// record it did not end): its end, as a client session's.
    fn release_locks(&self) {
        let release = ReleaseSessionLocks {
            connection: self.user.connection,
        };
        self.shared
            .engine
            .submit(&self.hosted, Operation::ReleaseSessionLocks(release));
    }

    /// op65 for the session's transaction: release its locks.
    fn release_transaction_locks(&self) {
        let release = ReleaseLocks {
            connection: self.user.connection,
            request: KillAllLocks {
                host_file: 0,
                txn: self.user.txn,
                all: false,
            },
        };
        self.shared
            .engine
            .submit(&self.hosted, Operation::ReleaseLocks(release));
    }

    /// op71 for the session: reserve one record id of `table` and lock it
    /// for the session's transaction ([`writes::create_record`]). The file
    /// is saved with the script's commit.
    /// None, 802, after a read of the file failed in the step
    /// ([`Self::read`]).
    fn reserve_record_id(&self, table: u64) -> CreateRecordReply {
        if self.read_failed() {
            return CreateRecordReply {
                conflict: None,
                status: u32::from(UNREADABLE_CODE),
                record: vec![vec![0]],
            };
        }
        let reserve = ReserveRecordIds {
            user: self.user,
            holder: self.holder.clone(),
            request: CreateRecord {
                table: vec![uint_segment(table)],
                count: 1,
                txn: self.user.txn,
            },
            room: writes::UNCAPPED,
            durable: false,
        };
        let operation = Operation::ReserveRecordIds(reserve);
        match self.shared.engine.submit(&self.hosted, operation).reply {
            Reply::ReserveRecordIds(reply) => reply,
            other => {
                warn!(
                    "{:?}: the engine answered op71 with {other:?}",
                    self.hosted.name
                );
                writes::refused_ids(writes::UNAVAILABLE)
            }
        }
    }

    /// Whether the session has full access: an account with [Full
    /// Access], or any account in a step of a script set to run with full
    /// access privileges.
    fn privileged(&self) -> bool {
        self.privileges == Privileges::FullAccess || self.elevated
    }

    /// Whether the session may read every record: an account in a
    /// verified built-in set, or a step with full access.
    fn may_view(&self) -> bool {
        self.elevated || self.privileges.views_records()
    }

    /// Whether the session may create, edit and delete every record:
    /// [Full Access] and [Data Entry Only], or a step with full access.
    fn may_edit(&self) -> bool {
        self.elevated || self.privileges.edits_records()
    }

    /// FileMaker's error 9 unless [`Self::privileged`], for what only
    /// [Full Access] may do.
    fn require_full_access(&self) -> HostResult {
        if self.privileged() {
            Ok(())
        } else {
            Err(ErrorCode::INSUFFICIENT_PRIVILEGES.into())
        }
    }

    /// FileMaker's error 9 unless [`Self::may_view`]: a custom set's
    /// limits are not applied here, so nothing is allowed (fail closed).
    fn require_view(&self) -> HostResult {
        if self.may_view() {
            Ok(())
        } else {
            Err(ErrorCode::INSUFFICIENT_PRIVILEGES.into())
        }
    }

    /// [`Self::require_edit_access`], and on a file hosted read-only, on
    /// either engine, 6, "File is read-only", before anything else: no
    /// record is opened for editing, created or deleted, so that a step
    /// that would change one fails where the script sees it, rather than at
    /// a commit that comes later or at the session's end. FileMaker Server
    /// answers 6 for Set Field, New Record and Delete Record there, and a
    /// Commit Records after them has nothing to commit and answers 0
    /// (script-runtime.md 13.28); the other steps that would change a
    /// record answer 6 too (inferred). A step calls it before it holds
    /// anything for the edit (a container's data, a record's lock).
    fn require_edit(&self) -> HostResult {
        self.require_writable_file()?;
        self.require_edit_access()
    }

    /// 6 on a file hosted read-only ([`Self::require_edit`]).
    fn require_writable_file(&self) -> HostResult {
        match self.shared.engine.read_only(&self.hosted) {
            Some(_) => Err(ErrorCode::FILE_READ_ONLY.into()),
            None => Ok(()),
        }
    }

    /// Unless [`Self::may_edit`]: 200 for an account whose records are
    /// view only ([Read-Only Access]), as a client's own write is refused
    /// (inferred for a server script: FileMaker Server's code there is
    /// unmeasured), else 9 as [`Self::require_view`]. The account's check
    /// alone, for what changes no record: a global's value, which is the
    /// session's, on a file hosted read-only too.
    fn require_edit_access(&self) -> HostResult {
        if self.may_edit() {
            Ok(())
        } else if self.may_view() {
            Err(RECORD_ACCESS_DENIED.into())
        } else {
            Err(ErrorCode::INSUFFICIENT_PRIVILEGES.into())
        }
    }

    /// The record rules of `table`; a table whose rules the server cannot
    /// enforce refuses writes (3, or the rule's own error).
    fn plan(&mut self, table: u64) -> HostResult<Arc<RecordPlan>> {
        let plan = self.plans.entry(table).or_insert_with(|| {
            let plan = self.schema.plan(table).map(Arc::new);
            if let Err(e) = &plan {
                warn!(
                    "{:?}: script writes to table {table:#x} are refused: {e}",
                    self.hosted.name
                );
            }
            plan
        });
        match plan {
            Ok(plan) => Ok(plan.clone()),
            Err(e) => Err(rule_error(e)),
        }
    }

    /// Read the schema again when it changed since the session read it
    /// (the engine's derived state is another: Manage Database saved
    /// catalogs, an upload changed one, or a roll-back put one back): the
    /// record rules, the calculation and SQL
    /// schema, summaries, layouts and scripts are then the file's current
    /// ones. The window stays on its layout. The records the session holds
    /// (its open record, its transaction's) keep the cells the script
    /// changed over what the file now stores: op73 may have recomputed
    /// their stored calculations or dropped a deleted field's values.
    pub fn refresh_schema(&mut self) {
        if self.read_failed() {
            // The run is ending: its schema is not read again.
            return;
        }
        let (schema, locale, file_language) = {
            if let Err(error) = self.reads.begin(&self.hosted) {
                self.note_failed_read(&error);
                return;
            }
            let reading = self.shared.engine.read(&self.hosted);
            let version = reading.read().derived.version();
            if version == self.schema.version {
                return;
            }
            match reading.serve(SchemaParts::read) {
                Ok(parts) => {
                    let (locale, language) = (parts.locale.clone(), parts.file_language);
                    (
                        Schema::load(version, parts, &self.hosted.name),
                        locale,
                        language,
                    )
                }
                Err(error) => {
                    drop(reading);
                    // The session keeps the schema it read, and the step
                    // fails with 802 changing nothing.
                    self.note_failed_read(&error);
                    return;
                }
            }
        };
        info!(
            "{:?}: script session reads the file's changed schema",
            self.hosted.name
        );
        let layout_of = |window: &Option<Window>, schema: &Schema| {
            window
                .as_ref()
                .and_then(|w| schema.layouts.get(w.layout))
                .map(|l| l.id)
        };
        let layout = layout_of(&self.window, &self.schema);
        let parked: Vec<Option<u64>> = self
            .others
            .iter()
            .map(|p| layout_of(&p.window, &self.schema))
            .collect();
        self.schema = schema;
        self.locale = locale;
        self.file_language = file_language;
        self.plans.clear();
        self.place_window(layout);
        // Each other window goes back on its own layout the same way, but
        // one that must move to another table's layout shows none of its
        // records rather than all of them: parked windows are not checked
        // against the windows' budget again, and a schema change must not
        // fill them past it (OpenMaker's choice).
        for (index, id) in parked.into_iter().enumerate() {
            let table = self.others[index].window.as_ref().map(|w| w.table);
            let current = std::mem::replace(&mut self.window, self.others[index].window.take());
            self.place_window(id);
            if let Some(window) = self.window.as_mut() {
                if Some(window.table) != table {
                    window.found = Vec::new();
                    window.current = 0;
                    window.browse_current = 0;
                    window.sort = None;
                }
            }
            self.others[index].window = std::mem::replace(&mut self.window, current);
        }
        if let Some(mut record) = self.record.take() {
            self.rebase(&mut record);
            self.record = Some(record);
            self.preview_new_record(false);
        }
        if let Some(mut transaction) = self.transaction.take() {
            transaction.rebase_each(|record| self.rebase(record));
            self.transaction = Some(transaction);
        }
    }

    /// Put the window back on layout `id` in the schema just read. When the
    /// layout is gone, or no longer shows the window's table, the window
    /// moves to the first layout of its table (keeping its found set), else
    /// to the file's first layout with a table occurrence, with all of that
    /// table's records; without one it shows no layout (OpenMaker's choice:
    /// what FileMaker Server does when a running script's layout is deleted
    /// is not observed).
    fn place_window(&mut self, id: Option<u64>) {
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let table = window.table;
        let shows_table = |l: &LayoutEntry| {
            l.occurrence
                .is_some_and(|o| self.schema.table_of(o) == Some(table))
        };
        let layouts = &self.schema.layouts;
        let same = id
            .and_then(|id| layouts.iter().position(|l| l.id == id))
            .filter(|&i| shows_table(&layouts[i]));
        let index = same.or_else(|| layouts.iter().position(shows_table));
        match index {
            Some(index) => {
                let occurrence = layouts[index].occurrence.expect("shows the table");
                let window = self.window.as_mut().expect("checked");
                if same.is_none() || window.occurrence != occurrence {
                    window.portal = None;
                }
                window.layout = index;
                window.occurrence = occurrence;
            }
            None => {
                let other = layouts.iter().position(|l| l.occurrence.is_some());
                match other.and_then(|index| self.window_on(index)) {
                    Some(window) => self.window = Some(window),
                    None => {
                        let window = self.window.as_mut().expect("checked");
                        window.layout = usize::MAX;
                        window.portal = None;
                    }
                }
            }
        }
    }

    /// A held record as the file stores it now with the cells the script
    /// changed over it (and, for a record the rules already ran on, the
    /// cells they wrote).
    fn rebase(&self, record: &mut OpenRecord) {
        if record.new {
            return;
        }
        let Some(mut current) = self.committed_node(record.table, record.id) else {
            return;
        };
        let mut kept: BTreeSet<_> = record.changed.keys().copied().collect();
        if let Some(ruled) = &record.ruled {
            kept.extend(&ruled.written);
        }
        for field in &kept {
            let key = uint_segment(*field);
            match record.node.child(&key) {
                Some(cell) => current.set_child(cell.clone()),
                None => {
                    current.remove(&[&key]);
                }
            }
        }
        if let Some(base) = record.ruled.as_mut().and_then(|r| r.base.as_mut()) {
            let mut rebased = texts(&current);
            for cell in &kept {
                match base.get(cell) {
                    Some(text) => rebased.insert(*cell, text.clone()),
                    None => rebased.remove(cell),
                };
            }
            *base = rebased;
        }
        record.node = current;
    }

    fn cx(&self) -> Ctx<'_> {
        Ctx::new(&self.locale, self.today)
    }

    /// A window on layout `index`, before its found set is filled.
    fn empty_window_on(&self, index: usize) -> Option<Window> {
        let occurrence = self.schema.layouts.get(index)?.occurrence?;
        let table = self.schema.table_of(occurrence)?;
        Some(Window {
            layout: index,
            occurrence,
            table,
            found: Vec::new(),
            current: 0,
            mode: Mode::Browse,
            browse_current: 0,
            sort: None,
            portal: None,
        })
    }

    /// A window on layout `index`, with every record of its table.
    fn window_on(&self, index: usize) -> Option<Window> {
        let mut window = self.empty_window_on(index)?;
        window.found = self.all_records(window.table);
        Some(window)
    }

    fn window(&self) -> HostResult<&Window> {
        self.window.as_ref().ok_or(ErrorCode::WINDOW_MISSING.into())
    }

    fn window_mut(&mut self) -> HostResult<&mut Window> {
        self.window.as_mut().ok_or(ErrorCode::WINDOW_MISSING.into())
    }

    /// Every record of `table` in creation order (`[T, 0d]`), as the
    /// session sees them: with the records its transaction created and
    /// without those it deleted.
    fn all_records(&self, table: u64) -> Vec<u64> {
        let open_new = self
            .record
            .as_ref()
            .is_some_and(|r| r.new && r.table == table);
        if !open_new && self.pending_in(table).next().is_none() {
            return self.committed_records(table);
        }
        let mut ids: BTreeSet<u64> = self.committed_records(table).into_iter().collect();
        for ((_, id), change) in self.pending_in(table) {
            match change {
                Change::Write(record) if record.new => {
                    ids.insert(*id);
                }
                Change::Write(_) => {}
                Change::Delete => {
                    ids.remove(id);
                }
            }
        }
        if let Some(open) = self.record.as_ref().filter(|r| r.new && r.table == table) {
            ids.insert(open.id);
        }
        ids.into_iter().collect()
    }

    /// Every record of `table` in the file: its record-id list `[T, 0d]`,
    /// else the keys of its record list `[T, 05]`. None when the read fails
    /// ([`Self::read`]).
    fn committed_records(&self, table: u64) -> Vec<u64> {
        let t = uint_segment(table);
        self.read(|read| {
            let ids = read.view.subtree(&[&t, &[RECORD_IDS]], NO_LIMIT)?;
            if let Some(ids) = ids.and_then(|n| RidList::from_owned(&n).ok()) {
                return Ok(ids.iter().collect());
            }
            let records: [&[u8]; 2] = [&t, &[RECORDS]];
            let mut ids = Vec::new();
            for record in read
                .view
                .children(&records, Bound::Unbounded, Direction::Forward)
            {
                ids.extend(serial::decode(&record?.segment));
            }
            Ok(ids)
        })
        .unwrap_or_default()
    }

    /// The transaction's changes to records of `table`.
    fn pending_in(&self, table: u64) -> impl Iterator<Item = (&(u64, u64), &Change)> {
        self.transaction
            .iter()
            .flat_map(move |t| t.changes.range((table, 0)..=(table, u64::MAX)))
    }

    /// The transaction's change to a record, if any.
    fn pending(&self, table: u64, id: u64) -> Option<&Change> {
        self.transaction.as_ref()?.changes.get(&(table, id))
    }

    /// A record as the session sees it: the open record, else the
    /// transaction's version, else the file's; `None` when it does not
    /// exist (or the transaction deleted it).
    fn record_node(&self, table: u64, id: u64) -> Option<OwnedNode> {
        self.with_record(table, id, |node| node.cloned())
    }

    fn cell(&self, table: u64, id: u64, field: u64) -> Option<OwnedNode> {
        let field = uint_segment(field);
        if !self.holds_record(table, id) {
            // The file's: the cell alone.
            let path = record_path(table, id);
            let mut path = segments(&path);
            path.push(&field);
            return self
                .read(|read| Ok(read.view.subtree(&path, NO_LIMIT)?.map(Cow::into_owned)))
                .unwrap_or_default();
        }
        self.with_record(table, id, |node| node?.child(&field).cloned())
    }

    /// Whether the session holds its own version of the record: it is open,
    /// or its transaction changed it.
    fn holds_record(&self, table: u64, id: u64) -> bool {
        self.record
            .as_ref()
            .is_some_and(|r| r.table == table && r.id == id)
            || self.pending(table, id).is_some()
    }

    /// `read` of the record as [`Self::record_node`] finds it: the
    /// session's own without a copy, the file's read through a reading
    /// that is let go before `read` runs ([`Self::committed_node`]), so
    /// that `read` may read the file again (a calculation's container
    /// names) without a second reading on this thread.
    fn with_record<T>(&self, table: u64, id: u64, read: impl FnOnce(Option<&OwnedNode>) -> T) -> T {
        if let Some(open) = self
            .record
            .as_ref()
            .filter(|r| r.table == table && r.id == id)
        {
            if open.preview.is_empty() {
                return read(Some(&open.node));
            }
            let mut view = open.node.clone();
            for (cell, text) in &open.preview {
                let key = uint_segment(*cell);
                if text.is_empty() {
                    view.remove(&[&key]);
                } else {
                    view.set_child(values::cell(&key, text));
                }
            }
            return read(Some(&view));
        }
        match self.pending(table, id) {
            Some(Change::Write(record)) => return read(Some(&record.node)),
            Some(Change::Delete) => return read(None),
            None => {}
        }
        read(self.committed_node(table, id).as_ref())
    }

    /// The record as the file holds it; none when the read fails
    /// ([`Self::read`]).
    fn committed_node(&self, table: u64, id: u64) -> Option<OwnedNode> {
        let path = record_path(table, id);
        self.read(|read| {
            Ok(read
                .view
                .subtree(&segments(&path), NO_LIMIT)?
                .map(Cow::into_owned))
        })
        .unwrap_or_default()
    }

    /// The session's lock on a record, which it takes to open it: not
    /// after a read that failed, when the session has no effect outside
    /// itself but releasing what it holds (docs/server-storage.md 5).
    fn lock_record(&self, table: u64, id: u64) -> HostResult {
        self.refuse_after_failed_read()?;
        self.lock_path(record_path(table, id)).map_err(|conflict| {
            info!(
                "{:?}: script session refused record {id}: in use by {}",
                self.hosted.name, conflict.users
            );
            HostError::Error(RECORD_IN_USE)
        })
    }

    fn unlock_record(&self, table: u64, id: u64) {
        self.unlock_path(record_path(table, id), Vec::new());
    }

    /// The session's write lock on `path`, or the holders that keep it
    /// from it ([`TakeScriptLock`]).
    fn lock_path(&self, path: KeyPath) -> Result<(), Conflict> {
        let lock = TakeScriptLock {
            user: self.user,
            holder: self.holder.clone(),
            path,
        };
        let operation = Operation::TakeScriptLock(lock);
        match self.shared.engine.submit(&self.hosted, operation).reply {
            Reply::TakeScriptLock(result) => result,
            other => {
                warn!(
                    "{:?}: the engine answered a script's lock with {other:?}",
                    self.hosted.name
                );
                Err(Conflict {
                    self_conflict: false,
                    users: String::new(),
                })
            }
        }
    }

    /// Release the session's locks on `path`, then tell the clients
    /// registered on the file of `changes` ([`ReleaseScriptLock`]).
    fn unlock_path(&self, path: KeyPath, changes: Vec<writes::Change>) {
        let release = ReleaseScriptLock {
            user: self.user,
            path,
            changes,
        };
        let outcome = self
            .shared
            .engine
            .submit(&self.hosted, Operation::ReleaseScriptLock(release));
        outcome
            .notices
            .deliver(&self.hosted, &self.shared.mailboxes);
    }

    /// The current record, opened for editing: locked for the session.
    /// Its table's rules must be ones the server enforces. Every call is an
    /// edit by the step that makes it, checked against that step's
    /// privileges, also when an earlier step (a caller set to run with full
    /// access privileges) opened the record.
    fn open_current(&mut self) -> HostResult<&mut OpenRecord> {
        self.require_edit()?;
        let window = self.window()?;
        let (table, id) = (
            window.table,
            window.record().ok_or(ErrorCode::RECORD_MISSING)?,
        );
        if self
            .record
            .as_ref()
            .is_some_and(|r| r.table == table && r.id == id)
        {
            return Ok(self.record.as_mut().expect("checked"));
        }
        self.plan(table)?;
        self.commit_open(Entry::script(false, false))?;
        // A record the transaction already changed reopens with its
        // changes (the transaction keeps its own copy for Revert Record);
        // its lock is held.
        match self.pending(table, id) {
            Some(Change::Write(record)) => {
                let record = record.clone();
                let new = record.new;
                self.record = Some(record);
                // Its preview is computed again, with what it reads now.
                if new {
                    self.preview_new_record(false);
                }
                return Ok(self.record.as_mut().expect("reopened"));
            }
            Some(Change::Delete) => return Err(ErrorCode::RECORD_MISSING.into()),
            None => {}
        }
        self.lock_record(table, id)?;
        let Some(node) = self.committed_node(table, id) else {
            self.unlock_record(table, id);
            return Err(ErrorCode::RECORD_MISSING.into());
        };
        let context = Box::new(self.step_context());
        Ok(self.record.insert(OpenRecord {
            table,
            id,
            node,
            new: false,
            changed: BTreeMap::new(),
            ruled: None,
            serials: BTreeMap::new(),
            context,
            relooked: false,
            relookup: false,
            created: None,
            preview: BTreeMap::new(),
        }))
    }

    /// Commit the record Relookup opened with its match field marked set.
    /// Outside a transaction, write it only if the rules change a cell.
    /// Inside a transaction, defer the rules to Commit Transaction. If
    /// the transaction skips auto-entry, release the record without staging it.
    fn commit_open_relooked(&mut self) -> HostResult {
        let Some(mut record) = self.record.take() else {
            return Ok(());
        };
        let key = (record.table, record.id);
        if let Some(transaction) = self.transaction.as_mut() {
            if transaction.options.skip_auto_enter {
                self.unlock_record(record.table, record.id);
                return Ok(());
            }
            record.relooked = true;
            record.relookup = true;
            transaction.insert(key, Change::Write(record));
            return Ok(());
        }
        let mut ready = record.clone();
        if let Err(error) = self.apply_rules(&mut ready, Entry::script(false, false)) {
            self.record = Some(record);
            return Err(error);
        }
        if texts(&ready.node) == texts(&record.node) {
            self.unlock_record(record.table, record.id);
            return Ok(());
        }
        let committed = self.write(vec![(key, Change::Write(ready))]);
        if committed.is_err() {
            self.record = Some(record);
        }
        committed
    }

    /// Commit the open record when leaving it, changing layouts or running
    /// Commit Records. Inside a transaction, defer its rules to the commit.
    /// A record the rules refuse stays open and the step returns their error.
    fn commit_open(&mut self, entry: Entry) -> HostResult {
        let Some(record) = self.record.take() else {
            return Ok(());
        };
        let changed = record.new || !record.changed.is_empty();
        if let Some(transaction) = self.transaction.as_mut() {
            if changed {
                transaction.insert((record.table, record.id), Change::Write(record));
            } else {
                self.unlock_record(record.table, record.id);
            }
            return Ok(());
        }
        if !changed {
            self.unlock_record(record.table, record.id);
            return Ok(());
        }
        // The rules and the write work on a copy: a commit the rules
        // refuse, or one the file cannot be saved with, leaves the record
        // open as the script changed it (and committing it again applies
        // the rules to those changes again).
        let mut ready = record.clone();
        let committed = self.apply_rules(&mut ready, entry).and_then(|_| {
            let key = (ready.table, ready.id);
            self.write(vec![(key, Change::Write(ready))])
        });
        if committed.is_err() {
            self.record = Some(record);
        }
        committed
    }

    /// Drop the open record's changes: a new record is gone, an edited one
    /// keeps its stored values.
    fn drop_open(&mut self) {
        self.focus = None;
        if let Some(record) = self.record.take() {
            self.unlock_record(record.table, record.id);
            if record.new {
                if let Some(window) = self.window.as_mut() {
                    window.found.retain(|r| *r != record.id);
                    window.current = window.current.min(window.found.len().saturating_sub(1));
                }
            }
        }
    }

    /// What `Get` answers while record rules compute values: the account
    /// (also the user name on the server), the server's clock in the
    /// storage forms the rules read (en-US, as the client's), a new UUID.
    /// The rules' calculations stop with the script, refusing the write,
    /// and have the script's limits.
    fn record_environment(&self) -> RecordEnvironment {
        let control = self.control.clone();
        let environment = crate::recalc::record_environment(&self.account, self.uuid());
        RecordEnvironment {
            containers: Some(self.container_reader()),
            interrupted: Some(Arc::new(move || control.aborted().is_some())),
            limits: self.calc_limits,
            context: self.write_context(&environment.timestamp),
            ..environment
        }
    }

    /// What the session answers for the record rules' context selectors
    /// ([`rules::WriteContext`]), as its own calculations read them
    /// (`get_answer`, `get_value`): its window's layout number (none without
    /// a window), its current privilege set ([Full Access] in a step running
    /// with full access; a set it cannot name is not answered), and the
    /// server's clock, `clock`, as the host's.
    fn write_context(&self, clock: &str) -> rules::WriteContext {
        rules::WriteContext {
            host_timestamp: Some(clock.to_owned()),
            ..self.step_context()
        }
    }

    /// [`Self::write_context`] without the clock: what the current step
    /// answers for the layout number and the privilege set, as an
    /// [`OpenRecord`] keeps it.
    fn step_context(&self) -> rules::WriteContext {
        let cx = self.cx();
        let answer = |selector| {
            self.get_answer(selector)
                .unwrap_or_else(|| Ok(self.get_value(selector)))
                .ok()
                .map(|value| value.to_text(&cx).into_string())
        };
        let layout = match answer(selector::LAYOUT_NUMBER) {
            Some(text) if text.is_empty() => rules::WriteLayout::NoWindow,
            Some(text) => text
                .parse()
                .map_or(rules::WriteLayout::Unknown, rules::WriteLayout::Number),
            None => rules::WriteLayout::Unknown,
        };
        rules::WriteContext {
            layout,
            privilege_set: answer(om_data::host::session::selector::CURRENT_PRIVILEGE_SET_NAME)
                .filter(|name| !name.is_empty()),
            host_timestamp: None,
            // A record a script makes is given its position by New Record
            // (#298); other writes' record number is unmeasured.
            record_number: None,
            creation_utc_clock: None,
            sequence: om_data::rules::WriteSequence::Unmeasured,
            assignments: None,
            assigned_history: None,
            commit_locals: None,
            creation_defaults: None,
            file_variables: None,
            other_globals: None,
            stored_formatting: None,
            styled: Default::default(),
        }
    }

    /// The rules' environment for `record`: the session's, with the context
    /// of the step that last changed the record (not the one committing it),
    /// the session's global values when a formula reads one (schema-path.md
    /// 5.17), the serial numbers the record took, and for a new record the
    /// clock it was created with (#474).
    fn rules_environment(&self, record: &OpenRecord, plan: &RecordPlan) -> RecordEnvironment {
        let mut environment = self.record_environment();
        // The session sees pending writes and deletes. A new record's
        // self-join needs committed membership (s47), so both preview and
        // commit refuse a read that could depend on these peers.
        if record.new
            && self
                .pending_in(record.table)
                .any(|((_, id), _)| *id != record.id)
        {
            environment.others_held.insert(record.table);
        }
        environment.context = rules::WriteContext {
            host_timestamp: environment.context.host_timestamp.take(),
            ..(*record.context).clone()
        };
        if let Some(clock) = record.created.as_deref() {
            environment.date.clone_from(&clock.date);
            environment.time.clone_from(&clock.time);
            environment.timestamp.clone_from(&clock.timestamp);
            environment.uuid.clone_from(&clock.uuid);
            environment.context.host_timestamp = Some(clock.timestamp.clone());
        }
        if plan.reads_globals() {
            environment.globals = Some(self.session_globals(record.table));
        }
        environment.serials = record.serials.clone();
        environment
    }

    /// `compute` (the rules over `record`'s cells) once the write's lookups,
    /// read from the session's records as the script's calculations read
    /// them, are in `environment`. Calculated lookup keys are read only once
    /// their dependencies have settled: the provider's bounded demand
    /// protocol, where an exhausted or unsupported demand keeps the
    /// evaluator's explicit error.
    fn with_lookups<T>(
        &self,
        plan: &RecordPlan,
        record: &OpenRecord,
        (mode, existing, changes, entry): RowInputs<'_>,
        environment: &mut RecordEnvironment,
        compute: impl Fn(&RecordEnvironment) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let needs = Arc::new(rules::RelatedNeeds::default());
        environment.related_needs = Some(Arc::clone(&needs));
        let mut keyed = BTreeMap::new();
        let mut rounds = 4;
        loop {
            environment.lookups = plan.read_lookups_with(
                mode,
                existing,
                changes,
                entry,
                &related::SessionSource { host: self },
                // Its own row is left out of its table's self-joins (#1035).
                // An imported row's rules see what the import left, not its
                // stored row: it names no record, and answers no self-join.
                (
                    &keyed,
                    match record.ruled {
                        Some(_) => rules::Written::Unknown,
                        None => rules::Written::held(mode, record.id),
                    },
                ),
            )?;
            let computed = compute(environment);
            let more = needs.take();
            if more.is_empty() || rounds == 0 {
                return computed;
            }
            rounds -= 1;
            keyed.extend(more);
        }
    }

    /// A new record's values as its rules compute them now (#474): its
    /// auto-entered values and stored calculations over the cells the steps
    /// set, kept as the open record's [`OpenRecord::preview`] so that a
    /// script reads them before the commit, as FileMaker Server's engine
    /// gives an auto-entered value right after New Record (script oracle
    /// s46). With the record's creation clock, which its commit keeps.
    /// Validation is left to the commit, and a value the preview cannot know
    /// (a serial number not taken yet, a formula it cannot answer) is left
    /// out. Run after New Record, after a change of a cell the rules compute
    /// from, and when the record is opened again.
    ///
    /// `at_creation`: run by New Record or Duplicate Record, as the record
    /// is created. The nonempty values it gives calculated auto-entries
    /// that do not replace an existing value are then kept in the record's
    /// context (`RecordPlan::keep_entered_at_creation`, the desktop's rule
    /// for a held new record): later previews and the commit keep them
    /// when a step changes an input, unless one sets the field itself, as
    /// FileMaker Pro does in a local file (auto-entry.md, "A changed input
    /// before the first commit"). FileMaker Server's engine is unmeasured
    /// here. A value with character formatting is kept as text alone, so
    /// the commit refuses it (3), as it refuses one the commit computes.
    fn preview_new_record(&mut self, at_creation: bool) {
        let Some(record) = self.record.as_mut() else {
            return;
        };
        // Duplicate Record previews its record again once it is copied:
        // what the creation gave is what this run gives, not New Record's
        // empty record. The server keeps nothing else in these defaults.
        if at_creation {
            record.context.creation_defaults = None;
        }
        // An existing record, or one an import's rules already ran on (its
        // node holds their values), has no preview.
        if !record.new || record.ruled.is_some() {
            record.preview.clear();
            return;
        }
        let table = record.table;
        let Ok(plan) = self.plan(table) else {
            if let Some(record) = self.record.as_mut() {
                record.preview.clear();
            }
            return;
        };
        let record = self.record.as_ref().expect("the new record");
        let options = self.transaction.as_ref().map(|t| t.options);
        let entry = Entry::script(
            options.is_some_and(|o| o.skip_validation),
            options.is_some_and(|o| o.skip_auto_enter),
        );
        let existing = BTreeMap::new();
        let changes: BTreeMap<u64, Option<String>> = record
            .changed
            .keys()
            .map(|cell| {
                let text = record
                    .node
                    .child(&uint_segment(*cell))
                    .and_then(values::cell_text);
                (*cell, text)
            })
            .collect();
        let mut environment = self.rules_environment(record, &plan);
        let unknown: rules::UnknownValue<'_> = &|_, _, _| false;
        let preview = self.with_lookups(
            &plan,
            record,
            (WriteMode::Create, &existing, &changes, entry),
            &mut environment,
            |environment| {
                plan.pending_row_formatted(
                    WriteMode::Create,
                    &existing,
                    &changes,
                    environment,
                    (entry, (true, true), unknown),
                )
            },
        );
        let fields = self.schema.catalog.table(table).cloned();
        let record = self.record.as_mut().expect("the new record");
        record.preview.clear();
        let Ok((row, unknown, formatted, evaluated)) = preview else {
            return;
        };
        let field_of = |cell: u64| match fields.as_ref().and_then(|t| t.field(cell)) {
            Some(_) => cell,
            None => cell >> 8,
        };
        for (cell, text) in row {
            if record.serials.contains_key(&cell) || unknown.contains(&field_of(cell)) {
                continue;
            }
            // Match the commit: an empty result clears a copied cell.
            // An entered cell on a new record keeps its value when the
            // result is already empty in the base.
            if let Some(source) = record.changed.get(&cell) {
                let entered = record
                    .node
                    .child(&uint_segment(cell))
                    .and_then(values::cell_text);
                if !plan.has_rules(cell)
                    || (text.is_empty() && *source == CellSource::Entered)
                    || entered.as_deref().unwrap_or_default() == text
                {
                    continue;
                }
            }
            record.preview.insert(cell, text);
        }
        // What the preview shows, a value it cannot know left out, is what
        // New Record entered; the cells the steps set are given.
        if at_creation {
            let entered: BTreeMap<u64, Option<String>> = record
                .preview
                .iter()
                .map(|(cell, text)| (*cell, Some(text.clone())))
                .collect();
            plan.keep_entered_at_creation(&mut record.context, (&entered, &formatted), &changes);
            // A copied value its formula does not replace was not computed
            // from that formula's inputs, nor what was computed from it.
            plan.keep_given_at_creation(&mut record.context, &changes, &evaluated);
            // The preview read a copied cell it cannot read as empty: what
            // it computed from one is computed again at the commit, which
            // refuses it (3, `unread_cells`). It also read as empty a
            // copied cell of a data field that it was not given, or given
            // without text: Duplicate Record gives the rules only a field's
            // first repetition, and no container, and a cell with character
            // formatting has no text for them
            // (https://github.com/OpenMaker-Dev/openmaker/issues/1428). What
            // it computed from one is computed again too, so the commit
            // judges it over its own inputs.
            let data = |cell: u64| {
                fields
                    .as_ref()
                    .and_then(|t| t.field(field_of(cell)))
                    .is_some_and(|f| f.kind == FieldKind::Normal)
            };
            let omitted = record
                .node
                .children
                .iter()
                .filter(|cell| cell.segment != [modcount::MOD_COUNT])
                .filter_map(|cell| om_hbam::slot::be_uint(&cell.segment))
                .filter(|cell| {
                    !matches!(changes.get(cell), Some(Some(_)))
                        && !record.serials.contains_key(cell)
                        && data(*cell)
                });
            let unread = crate::recalc::unread_cells(&record.node);
            plan.forget_entered_from_cells(&mut record.context, unread.chain(omitted));
        }
    }

    /// Apply the table's rules to a record about to be written: auto-enter
    /// values, stored calculations, validation and unique values
    /// (`om_data::rules`, auto-entry.md); the computed cells go into the
    /// record. A record the rules already ran on ([`Ruled`]) gets them only
    /// for the cells changed since, over what they left (nothing to do when
    /// none changed): an imported row keeps what the import's own options
    /// gave it. Returns the cells the rules wrote.
    fn apply_rules(&mut self, record: &mut OpenRecord, entry: Entry) -> HostResult<BTreeSet<u64>> {
        // The place New Record gave a new record is its number only while
        // it is still there, in the window's unsorted found set of its own
        // table: its creation and its commit then read the same place.
        // If the record moved, the set was sorted, or the window shows
        // another table, what FileMaker stores is unmeasured (#298).
        if let Some(number) = record.context.record_number {
            let at = usize::try_from(number.value())
                .ok()
                .and_then(|n| n.checked_sub(1));
            let there = self.window().is_ok_and(|w| {
                w.table == record.table
                    && w.sort.is_none()
                    && at.and_then(|at| w.found.get(at)) == Some(&record.id)
            });
            if !there {
                record.context.record_number = None;
            }
        }
        let plan = self.plan(record.table)?;
        // A value New Record gave that read the record's place, which it
        // no longer has here or in a transaction of several new records,
        // is computed again, so the commit refuses it (3) as it refuses a
        // replacing one.
        if record.context.record_number.is_none() {
            plan.forget_entered_reading(&mut record.context, selector::RECORD_NUMBER);
        }
        if record
            .ruled
            .as_ref()
            .is_some_and(|ruled| ruled.since.is_empty())
        {
            return Ok(BTreeSet::new());
        }
        let stored = match record.new {
            true => None,
            false => self.committed_node(record.table, record.id),
        };
        let (mode, existing, cells): (_, _, BTreeSet<_>) = match &record.ruled {
            Some(ruled) => (
                WriteMode::Update,
                ruled.base.clone().unwrap_or_else(|| texts(&record.node)),
                ruled.since.clone(),
            ),
            None if record.new => (
                WriteMode::Create,
                BTreeMap::new(),
                record.changed.keys().copied().collect(),
            ),
            None => (
                WriteMode::Update,
                stored.as_ref().map(texts).unwrap_or_default(),
                record.changed.keys().copied().collect(),
            ),
        };
        let changes: BTreeMap<u64, Option<String>> = cells
            .iter()
            .map(|field| {
                let text = record
                    .node
                    .child(&uint_segment(*field))
                    .and_then(values::cell_text);
                (*field, text)
            })
            .collect();
        let mut environment = self.rules_environment(record, &plan);
        environment.context.stored_formatting = unread_cells(stored.iter().chain([&record.node]));
        // Serials not taken yet: a new record's on creation were taken by
        // New Record.
        let missing: Vec<_> = plan
            .serials_for(mode, entry)
            .into_iter()
            .filter(|serial| !record.serials.contains_key(&serial.field))
            .collect();
        environment
            .serials
            .extend(self.reserve_serials(record.table, missing)?);
        let computed = self
            .with_lookups(
                &plan,
                record,
                (mode, &existing, &changes, entry),
                &mut environment,
                |environment| {
                    plan.compute_with_staged_cells(
                        mode,
                        &existing,
                        &changes,
                        environment,
                        entry,
                        |cell| record.changed.get(&cell) == Some(&CellSource::Copied),
                    )
                },
            )
            .map_err(|e| {
                info!(
                    "{:?}: record {} of table {:#x} refused: {e}",
                    self.hosted.name, record.id, record.table
                );
                rule_error(&e)
            })?;
        for (field, text) in &computed {
            let key = uint_segment(*field);
            match text {
                Some(text) => record.node.set_child(values::cell(&key, text)),
                None => {
                    record.node.remove(&[&key]);
                }
            }
        }
        // Rule output supersedes staged input for the same cell, including
        // a rule that clears a copied or previously staged value.
        let effective_changes = || {
            computed.iter().chain(
                changes
                    .iter()
                    .filter(|(cell, _)| !computed.contains_key(*cell)),
            )
        };
        // A related-values list is computed for the written record only by
        // the desktop's provider (om-provider `related_lists.rs`): a value
        // the rules check against one refuses the write here (3).
        for (cell, text) in effective_changes() {
            if text.as_deref().is_some_and(|t| !t.is_empty())
                && plan.related_value_list(*cell, entry).is_some()
            {
                return Err(related_list_refused());
            }
        }
        // Set Field checks field-backed lists at entry. An import checks
        // them here, using both its mapped inputs and any rule output.
        if entry.keep_written {
            for (cell, text) in effective_changes() {
                let Some(text) = text.as_deref().filter(|t| !t.is_empty()) else {
                    continue;
                };
                if let Some((occurrence, source)) = plan.value_list_field(*cell, entry) {
                    let holds = self
                        .field_holds(occurrence, source, text)?
                        .ok_or_else(unkeyed_list_refused)?;
                    if !holds {
                        let is_field = self
                            .schema
                            .catalog
                            .table(record.table)
                            .is_some_and(|t| t.field(*cell).is_some());
                        let field = if is_field { *cell } else { *cell >> 8 };
                        return Err(rule_error(&plan.refusal(field, NOT_IN_LIST.0)));
                    }
                }
            }
        }
        // Each repetition the write changed is checked against every
        // repetition of the other records; one record may repeat a value
        // (script oracle).
        for field in plan.unique_fields_for(entry) {
            let cells: Vec<u64> = plan.cells(field).collect();
            for cell in &cells {
                let changed = computed.contains_key(cell) || changes.contains_key(cell);
                let text = record
                    .node
                    .child(&uint_segment(*cell))
                    .and_then(values::cell_text);
                if let Some(text) = text.filter(|t| changed && !t.is_empty()) {
                    if self.value_held_elsewhere(record, field, &cells, &text)? {
                        info!(
                            "{:?}: record {} of table {:#x} refused: field {field} must be unique",
                            self.hosted.name, record.id, record.table
                        );
                        return Err(NOT_UNIQUE.into());
                    }
                }
            }
        }
        // An existing value: each changed, non-empty repetition must be in
        // some repetition of another record (script oracle s18: 505 from
        // the commit, also for a field validated only during data entry).
        for field in plan.existing_fields_for(entry) {
            let cells: Vec<u64> = plan.cells(field).collect();
            for cell in &cells {
                let changed = computed.contains_key(cell) || changes.contains_key(cell);
                let text = record
                    .node
                    .child(&uint_segment(*cell))
                    .and_then(values::cell_text);
                if let Some(text) = text.filter(|t| changed && !t.is_empty()) {
                    if !self.value_held_elsewhere(record, field, &cells, &text)? {
                        info!(
                            "{:?}: record {} of table {:#x} refused: field {field} needs an \
                             existing value",
                            self.hosted.name, record.id, record.table
                        );
                        return Err(NOT_EXISTING.into());
                    }
                }
            }
        }
        let written: BTreeSet<u64> = computed.keys().chain(changes.keys()).copied().collect();
        if let Some(ruled) = &mut record.ruled {
            ruled.written.extend(&written);
            ruled.base = None;
            ruled.since.clear();
        }
        Ok(written)
    }

    /// A value for each of `serials` of a new record of `table`
    /// (`RecordPlan::serials_for`), each reserved as a client's op72
    /// reserves it (write-path.md 3.2): the field's next value advanced by
    /// its increment and the file saved, outside the commit, so a commit
    /// that fails or a transaction reverted does not give it back
    /// (`revert-transaction.html`) and no other session or client gets it.
    fn reserve_serials(
        &self,
        table: u64,
        serials: impl IntoIterator<Item = rules::Serial>,
    ) -> HostResult<BTreeMap<u64, String>> {
        self.refuse_after_failed_read()?;
        let mut reserved = BTreeMap::new();
        for rules::Serial {
            field, increment, ..
        } in serials
        {
            let request = GetSerial {
                table: vec![uint_segment(table)],
                field: vec![uint_segment(field)],
                value: String::new(),
                increment,
                flags: SERIAL_INCREMENT,
            };
            let operation = Operation::AdvanceSerial(AdvanceSerial { request });
            let reply = match self.shared.engine.submit(&self.hosted, operation).reply {
                Reply::AdvanceSerial(reply) => reply,
                other => {
                    warn!(
                        "{:?}: the engine answered op72 with {other:?}",
                        self.hosted.name
                    );
                    return Err(ErrorCode::UNAVAILABLE.into());
                }
            };
            if reply.status != 0 {
                info!(
                    "{:?}: no serial number for field {field} of table {table:#x}: error {}",
                    self.hosted.name, reply.status
                );
                // A serial that could not be saved fails the step with the
                // save's error, as the record's own commit would.
                let saved = u16::try_from(reply.status)
                    .ok()
                    .filter(|code| om_protocol::authoring::status::SAVE_FAILED.contains(code));
                return Err(saved
                    .map_or(ErrorCode::UNAVAILABLE, |code| ErrorCode(i32::from(code)))
                    .into());
            }
            reserved.insert(field, reply.value);
        }
        Ok(reserved)
    }

    /// The file's own language (`Locale::Type`), which an index in language
    /// 0 keys text in (query-program.md 7.2): `None` when the file's locale
    /// record does not decode, so that a check in language 0 is refused.
    fn file_language(&self) -> Option<u32> {
        self.file_language
    }

    /// Whether field `field` of `occurrence`'s table holds `text` in some
    /// record and repetition (a value list of the field's values): its
    /// value index when it has one, else its stored values, as committed.
    /// Text compares as index keys, so case does not matter in English
    /// (script oracle s18); keyed as the field's index keys it. `None` when
    /// a text field's index language has no key form OpenMaker builds (the
    /// tailored ones, #299): the check is then refused (3) rather than
    /// keyed in English, which can both miss the index's key and match
    /// another value (#571). A number, date, time or timestamp field keys
    /// `text` as its type, whatever its language (query-program.md 7.3,
    /// dates in the file's order), and its stored values the same (#591);
    /// a value its type does not read as one OpenMaker keys (a decimal
    /// comma, digits among other characters, until #415) is looked up as
    /// text, as before.
    ///
    /// A read of the file that fails is 802 ([`Self::read`]).
    fn field_holds(&self, occurrence: u64, field: u64, text: &str) -> HostResult<Option<bool>> {
        let Some((table, def)) = self.schema.field(occurrence, field) else {
            return Ok(Some(false));
        };
        let order = self.locale.date_order;
        // A number in a file whose decimal separator is not a point is not
        // keyed as the file reads it, neither here nor by the index builder
        // (`1.000` is 1000 in German, keyed as 1), until #415: it is looked
        // up as text, as before #591.
        let typed = match def.data_type {
            DataType::Number => self.locale.decimal_separator == '.',
            DataType::Date | DataType::Time | DataType::Timestamp => true,
            _ => false,
        };
        let typed_keys = |value: &str| {
            om_query::keys::value_keys(def.data_type, value, order, TextKeys::Collated)
        };
        let typed_key = |value: &str| {
            if !typed {
                return None;
            }
            typed_keys(value).into_iter().find(|key| {
                key != om_query::keys::EMPTY_TEXT_KEY && key != om_query::keys::INVALID_KEY
            })
        };
        let text_form = FieldOptions::decode(&def.options)
            .and_then(|o| rules::value_text_keys(o.index_language(), self.file_language()));
        let (key, text_keys) = match typed_key(text) {
            Some(key) => (key, None),
            None => {
                let keys = match def.data_type {
                    DataType::Text => match text_form {
                        Some(form) => form,
                        None => return Ok(None),
                    },
                    _ => text_form.unwrap_or(TextKeys::Collated),
                };
                (keys.key(text).unwrap_or_default(), Some(keys))
            }
        };
        let (t, f) = (uint_segment(table), uint_segment(field));
        let cells: Vec<u64> = (1..=Self::repetitions(def))
            .filter_map(|rep| cell_id(field, rep))
            .collect();
        // A stored value its type gives no key OpenMaker builds compares as
        // text with the checked value, as before #591: a stored `5` and a
        // zero-width space holds `5`.
        let as_text = TextKeys::Collated.key(text);
        let holds = |value: &str| match text_keys {
            Some(keys) => keys.key(value).as_ref() == Some(&key),
            None => match typed_key(value) {
                Some(_) => typed_keys(value).contains(&key),
                None => as_text.is_some() && TextKeys::Collated.key(value) == as_text,
            },
        };
        let held = self.read(|read| {
            let index: [&[u8]; 4] = [&t, &[INDEXES], &f, &[VALUE_INDEX]];
            if read.view.node(&index)?.is_some() {
                let entry: [&[u8]; 5] = [&t, &[INDEXES], &f, &[VALUE_INDEX], &key];
                return Ok(read.view.node(&entry)?.is_some());
            }
            let records: [&[u8]; 2] = [&t, &[RECORDS]];
            for record in
                read.view
                    .subtrees(&records, Bound::Unbounded, Direction::Forward, NO_LIMIT)
            {
                let record = record?;
                let held = cells.iter().any(|cell| {
                    record
                        .child(&uint_segment(*cell))
                        .and_then(values::cell_text)
                        .is_some_and(|v| holds(&v))
                });
                if held {
                    return Ok(true);
                }
            }
            Ok(false)
        });
        held.map(Some).map_err(|_| UNREADABLE.into())
    }

    /// Whether a record other than `record` holds `text` in a repetition
    /// (`cells`) of `field` (a unique or existing-value text field, keyed
    /// in its index language, query-program.md 7.2): in the file's value
    /// index, which holds every repetition's keys, or among the records
    /// this session changed.
    ///
    /// A read of the file that fails is 802 ([`Self::read`]).
    fn value_held_elsewhere(
        &self,
        record: &OpenRecord,
        field: u64,
        cells: &[u64],
        text: &str,
    ) -> HostResult<bool> {
        let table = record.table;
        // The record rules plan such a field only in a language whose value
        // keys `value_text_keys` builds.
        let keys = self
            .schema
            .catalog
            .table(table)
            .and_then(|t| t.field(field))
            .and_then(|f| f.decoded_options())
            .and_then(|o| rules::value_text_keys(o.index_language(), self.file_language()))
            .unwrap_or(TextKeys::Collated);
        let key = keys.key(text).unwrap_or_default();
        let holds = |node: &OwnedNode| {
            cells.iter().any(|cell| {
                node.child(&uint_segment(*cell))
                    .and_then(values::cell_text)
                    .is_some_and(|v| keys.key(&v).as_ref() == Some(&key))
            })
        };
        let (t, f) = (uint_segment(table), uint_segment(field));
        let held = self
            .read(|read| {
                let index: [&[u8]; 4] = [&t, &[INDEXES], &f, &[VALUE_INDEX]];
                if read.view.node(&index)?.is_none() {
                    return Ok(None);
                }
                let entry: [&[u8]; 5] = [&t, &[INDEXES], &f, &[VALUE_INDEX], &key];
                Ok(Some(
                    read.view
                        .subtree(&entry, NO_LIMIT)?
                        .and_then(|ids| RidList::from_owned(&ids).ok())
                        .map(|ids| ids.iter().collect::<Vec<u64>>())
                        .unwrap_or_default(),
                ))
            })
            .map_err(|_| UNREADABLE)?;
        let mut holders: BTreeSet<u64> = match held {
            Some(ids) => ids.into_iter().collect(),
            None => {
                let ids = self.committed_records(table);
                let mut holders = BTreeSet::new();
                for id in ids {
                    if self.committed_node(table, id).is_some_and(|n| holds(&n)) {
                        holders.insert(id);
                    }
                }
                self.refuse_after_failed_read()?;
                holders
            }
        };
        // The records the transaction changed, as it holds them: through
        // its index of their values, not one by one.
        if let Some(transaction) = &self.transaction {
            holders.retain(|id| !transaction.changes.contains_key(&(table, *id)));
            holders.extend(transaction.holders(table, field, cells, (keys, &key)));
        }
        if let Some(open) = self.record.as_ref().filter(|r| r.table == table) {
            holders.remove(&open.id);
            if holds(&open.node) {
                holders.insert(open.id);
            }
        }
        holders.remove(&record.id);
        Ok(!holders.is_empty())
    }

    /// Write `changes` into the file as one commit (write-path.md 3.4, 5):
    /// all or nothing, saved to disk before it counts; then tell the
    /// clients registered on the file (6.2-6.4).
    fn write(&mut self, changes: Vec<((u64, u64), Change)>) -> HostResult {
        self.write_with(changes, false)
    }

    /// [`ServerHost::write`] of Delete All Records or Truncate Table
    /// (`bulk_delete`): a table they leave empty loses its library.
    fn write_with(&mut self, changes: Vec<((u64, u64), Change)>, bulk_delete: bool) -> HostResult {
        self.refuse_after_failed_read()?;
        let mut exhausted = None;
        let records = changes
            .into_iter()
            .map(|((table, id), change)| match change {
                Change::Write(mut record) => {
                    if !record.new {
                        // An edit uploads the whole record with its
                        // modification count one higher (record-writes.md).
                        if modcount::bump(&mut record.node, 1).is_none() {
                            exhausted.get_or_insert(id);
                        }
                    }
                    RecordWrite {
                        table,
                        id,
                        new: record.new,
                        uploads: self.uploads(table, &record.node),
                        record: Some(record.node),
                    }
                }
                Change::Delete => RecordWrite {
                    table,
                    id,
                    new: false,
                    record: None,
                    uploads: Vec::new(),
                },
            })
            .collect();
        // A count that cannot advance refuses the whole commit before
        // anything is written: changed without a new count, a client's copy
        // of the record would not show as stale (#361).
        if let Some(id) = exhausted {
            warn!(
                "{:?}: script commit refused: record {id}'s modification count is the largest \
                 a serial key holds",
                self.hosted.name
            );
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        let commit = CommitScriptRecords {
            user: self.user,
            records,
            bulk_delete,
        };
        crate::connection::before_engine_write(&self.shared, &self.hosted);
        let outcome = self
            .shared
            .engine
            .submit(&self.hosted, Operation::CommitScriptRecords(commit));
        match outcome.reply {
            Reply::CommitScriptRecords(Ok(())) => {
                outcome
                    .notices
                    .deliver(&self.hosted, &self.shared.mailboxes);
                Ok(())
            }
            Reply::CommitScriptRecords(Err((code, reason))) => {
                warn!("{:?}: script commit refused: {reason}", self.hosted.name);
                Err(ErrorCode(code as i32).into())
            }
            other => {
                warn!(
                    "{:?}: the engine answered a script's commit with {other:?}",
                    self.hosted.name
                );
                Err(ErrorCode::UNAVAILABLE.into())
            }
        }
    }

    /// End the open transaction without writing it: records it created are
    /// gone, those it deleted are back, its locks are released.
    fn discard_transaction(&mut self) {
        let changes: Vec<((u64, u64), Change)> = self
            .transaction
            .take()
            .map(|t| t.changes.into_iter().collect())
            .unwrap_or_default();
        let (mut created, deleted) = created_and_deleted(&changes);
        if let Some(record) = self.record.take() {
            if record.new {
                created.push((record.table, record.id));
            }
        }
        self.undo(created, deleted);
    }

    /// The window after a transaction that was not written: `created`
    /// records leave its found set, `deleted` ones return; the
    /// transaction's locks are released.
    fn undo(&mut self, created: Vec<(u64, u64)>, deleted: Vec<(u64, u64)>) {
        self.release_transaction_locks();
        if let Some(window) = self.window.as_mut() {
            // The restored records go back in creation order (a sorted
            // found set is then partly sorted, which is not tracked).
            let table = window.table;
            window.found.retain(|r| !created.contains(&(table, *r)));
            let restored: Vec<u64> = deleted
                .into_iter()
                .filter(|(t, _)| *t == table)
                .map(|(_, id)| id)
                .collect();
            if !restored.is_empty() {
                window.found.extend(restored);
                window.found.sort_unstable();
                window.found.dedup();
            }
            window.current = window.current.min(window.found.len().saturating_sub(1));
        }
    }

    /// Leave the record (and its field): commit it.
    fn leave(&mut self) -> HostResult {
        self.focus = None;
        self.request_open = false;
        self.commit_open(Entry::script(false, false))
    }

    /// The field a step targets, checked: its table and definition.
    fn target(&self, field: FieldRef) -> HostResult<(u64, Field)> {
        let (table, def) = self
            .schema
            .field(field.occurrence, field.field)
            .ok_or(ErrorCode::FIELD_MISSING)?;
        Ok((table, def.clone()))
    }

    fn is_global(def: &Field) -> bool {
        FieldOptions::decode(&def.options).is_some_and(|o| o.options & GLOBAL_STORAGE != 0)
    }

    fn repetitions(def: &Field) -> u32 {
        FieldOptions::decode(&def.options).map_or(1, |o| u32::from(o.max_repetitions.max(1)))
    }

    /// Store `value` in `field` of the current record, or as a find
    /// criterion in Find mode.
    fn store_value(&mut self, field: FieldRef, value: Value) -> HostResult {
        let (table, def) = self.target(field)?;
        if field.repetition > Self::repetitions(&def) {
            return Err(REPETITION_INVALID.into());
        }
        // Find mode takes a criterion in a calculation field too, never in
        // a summary field (script-runtime.md 13.19).
        let find_mode = self.window.as_ref().is_some_and(|w| w.mode == Mode::Find);
        let settable = match def.kind {
            FieldKind::Normal => true,
            FieldKind::Calculation => find_mode && !Self::is_global(&def),
            _ => false,
        };
        if !settable {
            return Err(FIELD_LOCKED.into());
        }
        // Since the step began, its calculations (Insert's read of the
        // text it appends to included) read a stored cell whose text the
        // server cannot read, as empty: the value may be computed from
        // that, so nothing is written (OpenMaker's choice; FileMaker reads
        // the text).
        if self.read_unreadable.get() {
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        let ty = values::value_type(def.data_type);
        // A stored time or timestamp keeps its spelling only in a field of
        // its own type or text.
        let value = value.parsed_for_field(ty).unwrap_or(value);
        // A global's value is the session's, but it is set as a record's
        // field is (inferred: FileMaker's answer for a set whose records
        // are view only is unmeasured). It needs no record, lock or save,
        // so a file hosted read-only takes it.
        if Self::is_global(&def) {
            self.require_edit_access()?;
            self.globals
                .insert((table, field.field, field.repetition), value);
            return Ok(());
        }
        let window = self.window()?;
        if window.occurrence != field.occurrence {
            // A related record: relationships are not followed yet.
            return Err(HostError::Unsupported);
        }
        if window.mode == Mode::Find {
            let text = value.to_text(&self.cx()).into_string();
            let current = window.current;
            let request = self
                .requests
                .get_mut(current)
                .ok_or(ErrorCode::RECORD_MISSING)?;
            request.set(field.field, text);
            return Ok(());
        }
        let cell = cell_id(field.field, field.repetition).ok_or(HostError::Unsupported)?;
        let container = def.data_type == DataType::Container;
        // The server's record writes store text alone, so text with
        // character styles is refused before anything changes rather than
        // stored plain, in a container field too, whose data it would
        // replace (#1990). A global above keeps the styled value.
        if !matches!(value, Value::Container(_)) && !value.to_text(&self.cx()).is_plain() {
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        // Checked before a container's data is held for the edit: a
        // refused step leaves nothing in the session (`open_current`
        // checks again).
        self.require_edit()?;
        let mut stored = if container {
            // Data, a reference or text ([`containers`]).
            self.container_text(table, &value)
        } else {
            values::to_stored(ty, &value, &self.cx())
        };
        // The value as Set Field gives it, which its checks read (a
        // two-digit year is not a four-digit one once stored as a date).
        let entered = value.to_text(&self.cx()).into_string();
        self.open_current()?;
        if stored.is_some() && !container {
            // The rules checked as a value is entered (maximum characters,
            // strict data types, range, value list) are Set Field's own
            // errors, the field keeping its value, for a field validated
            // Always (script oracle s17, s18).
            let at = (table, field.field, cell);
            let mut refused = self.entry_refusal(at, &entered)?;
            // A date, time or timestamp is stored in the file's format,
            // which the commit checks again, so Set Field checks that
            // spelling too. When the rules refuse only it (`13:30:00` past
            // five characters, or not the spelling a field's value list
            // holds), the field keeps the given text, but only when that
            // text is the same value under the same index key, as the
            // desktop decides it (`rules::same_typed_value`, read in the
            // file's locale on the day the script's calculations use):
            // else the stored spelling's refusal is Set Field's. A number
            // set into a time is seconds, its text hours (calc-values.md
            // 4.4, 4.6); `1/2/26` is no date to the value index, so Find
            // would miss it. Inferred: FileMaker is unmeasured here
            // (script-runtime.md 13.21,
            // [#2002](https://github.com/OpenMaker-Dev/openmaker/issues/2002)).
            if refused.is_none() {
                if let Some(text) = stored.clone().filter(|text| *text != entered) {
                    refused = self.entry_refusal(at, &text)?;
                    if refused.is_some()
                        && rules::same_typed_value(ty, &entered, &text, &self.locale, self.today)
                    {
                        refused = None;
                        stored = Some(entered);
                    }
                }
            }
            if let Some(refused) = refused {
                if refused.code == Some(NOT_IN_LIST.0) {
                    info!(
                        "{:?}: Set Field refused: field {} must hold a value of its value list",
                        self.hosted.name, field.field
                    );
                }
                return Err(rule_error(&refused));
            }
        }
        // Setting a lookup's match field performs the lookup also when the
        // value stays (auto-entry.md, Lookups, battery s41): the commit
        // gives it to the rules as set. Open Transaction's "Skip auto-enter
        // options" performs no lookup, so then nothing changes.
        let skip_auto_enter = self
            .transaction
            .as_ref()
            .is_some_and(|t| t.options.skip_auto_enter);
        let lookup_match = !skip_auto_enter
            && self
                .plan(table)
                .is_ok_and(|plan| plan.is_lookup_match(cell));
        let context = self.step_context();
        let record = self.record.as_mut().expect("opened");
        let key = uint_segment(cell);
        let before = record.node.child(&key).cloned();
        record.before_change();
        // The place New Record gave the record stays its own, and so do
        // the values it entered that the record keeps (`preview_new_record`).
        let context = rules::WriteContext {
            record_number: record.context.record_number,
            creation_defaults: record.context.creation_defaults.clone(),
            ..context
        };
        let context_changed = *record.context != context;
        *record.context = context;
        match stored {
            Some(text) => record.node.set_child(values::cell(&key, &text)),
            None => {
                record.node.remove(&[&key]);
            }
        }
        // A value written over the preview is entered, also one the preview
        // shows (#474): clearing a previewed lookup clears it. Writing a
        // copied value again makes it an explicit entry.
        let changed = record.node.child(&key) != before.as_ref()
            || lookup_match
            || record.preview.contains_key(&cell)
            || record.changed.get(&cell) == Some(&CellSource::Copied);
        if changed {
            record.changed_cell(cell);
        }
        // A new record's values computed from the cell, or from the step's
        // layout or privilege set, are computed again.
        let new = record.new;
        let again = self.plan(table).map_or(true, |plan| {
            changed && plan.computes_from(cell)
                || context_changed && !plan.context_reads().is_empty()
        });
        if new && again {
            self.preview_new_record(false);
        }
        Ok(())
    }

    /// The refusal of `text` by an entry rule of `cell`, a repetition of
    /// `field` in `table`, as Set Field checks it: maximum characters,
    /// strict data types, range or a value list, with its error code;
    /// `None` when none refuses it. A script's entry is checked only in a
    /// field validated Always, which a transaction's "Skip data entry
    /// validation" does not turn off (`Entry::script`). A check that cannot
    /// be made, such as a failed read of a value list's field, is an error.
    fn entry_refusal(
        &mut self,
        (table, field, cell): (u64, u64, u64),
        text: &str,
    ) -> HostResult<Option<DataError>> {
        use rules::error::{DATE, NOT_IN_LIST as LISTED, NUMBER, RANGE, TIME, TOO_LONG};
        let skip = self
            .transaction
            .as_ref()
            .is_some_and(|t| t.options.skip_validation);
        let entry = Entry::script(skip, false);
        let plan = self.plan(table)?;
        if let Err(e) = plan.check_entry(cell, text, entry) {
            let refusal = matches!(
                e.code,
                Some(DATE | TIME | NUMBER | RANGE | LISTED | TOO_LONG)
            );
            return if refusal {
                Ok(Some(e))
            } else {
                Err(rule_error(&e))
            };
        }
        if plan.related_value_list(cell, entry).is_some() {
            return Err(related_list_refused());
        }
        if let Some((occurrence, source)) = plan.value_list_field(cell, entry) {
            let holds = self
                .field_holds(occurrence, source, text)?
                .ok_or_else(unkeyed_list_refused)?;
            if !holds {
                return Ok(Some(plan.refusal(field, NOT_IN_LIST.0)));
            }
        }
        Ok(None)
    }

    /// `field` on the current record; in Find mode the current request's
    /// criterion, as a calculation reads it ([`ScriptHost::calc_context`]):
    /// the window's current index then counts requests, not records.
    fn value_of(&self, field: FieldRef) -> HostResult<Value> {
        let window = self.window()?;
        let record = if window.mode == Mode::Find {
            NO_RECORD
        } else {
            window.record().ok_or(ErrorCode::RECORD_MISSING)?
        };
        self.read_field(field.occurrence, record, field.field, field.repetition)
            .map_err(|e| HostError::Error(ErrorCode(e.code())))
    }

    /// Delete records of the window's table, from the found set too.
    /// Inside a transaction the deletions wait for Commit Transaction.
    /// Deletions the file cannot be saved with fail: the records stay (an
    /// open one open), only records never committed are gone.
    fn delete(&mut self, ids: &[u64], bulk: bool) -> HostResult {
        self.require_edit()?;
        let table = self.window()?.table;
        let mut deleted = Vec::new();
        let mut created = Vec::new();
        let mut locked_here = Vec::new();
        // The open record among them, when it is in the file.
        let mut reopen = None;
        for &id in ids {
            let open = self.record.take_if(|r| r.table == table && r.id == id);
            let pending = self.pending(table, id);
            if matches!(pending, Some(Change::Delete)) {
                continue;
            }
            let held = matches!(pending, Some(Change::Write(_)));
            if open.as_ref().is_some_and(|r| r.new)
                || matches!(pending, Some(Change::Write(r)) if r.new)
            {
                // Never committed: nothing to delete in the file. A record
                // created in a transaction keeps its id's lock until the
                // transaction ends.
                match self.transaction.as_mut() {
                    Some(transaction) => {
                        transaction.remove(&(table, id));
                    }
                    None => self.unlock_record(table, id),
                }
                created.push(id);
                continue;
            }
            if open.is_none() && !held {
                if let Err(e) = self.lock_record(table, id) {
                    self.keep_undeleted(table, &created, &locked_here, reopen);
                    return Err(e);
                }
                locked_here.push(id);
            }
            reopen = reopen.or(open);
            deleted.push(id);
        }
        if self.transaction.is_none() && !deleted.is_empty() {
            let changes = deleted.iter().map(|id| ((table, *id), Change::Delete));
            if let Err(e) = self.write_with(changes.collect(), bulk) {
                self.keep_undeleted(table, &created, &locked_here, reopen);
                return Err(e);
            }
        }
        let window = self.window_mut()?;
        window.found.retain(|r| !ids.contains(r));
        window.current = window.current.min(window.found.len().saturating_sub(1));
        if let Some(transaction) = &mut self.transaction {
            for id in deleted {
                transaction.insert((table, id), Change::Delete);
            }
        }
        Ok(())
    }

    /// After a deletion that failed: the records `created` here (never
    /// committed, now gone) leave the found set, the locks it took are
    /// released and the open record it would have deleted is open again.
    fn keep_undeleted(
        &mut self,
        table: u64,
        created: &[u64],
        locked_here: &[u64],
        reopen: Option<OpenRecord>,
    ) {
        for id in locked_here {
            self.unlock_record(table, *id);
        }
        if reopen.is_some() {
            self.record = reopen;
        }
        if let Some(window) = self.window.as_mut() {
            window.found.retain(|r| !created.contains(r));
            window.current = window.current.min(window.found.len().saturating_sub(1));
        }
    }

    /// The records of the window's table one find request matches
    /// (query-program.md 6): every criterion holds (AND). Each criterion's
    /// finders run as one SimpleFind (`om_query::find::plan`); where they
    /// only select candidates (wildcards, phrases, `?`, `~`, partial dates),
    /// the candidates' stored values are tested with the criterion, as the
    /// desktop client does. A criterion on an unstored calculation has no
    /// index: the calculation is computed on each candidate and tested
    /// (script-runtime.md 13.19).
    fn matches(&mut self, request: &Request) -> Result<RidList, FindError> {
        let window = self.window.as_ref().ok_or(FindError::Unsupported)?;
        let (table, occurrence) = (window.table, window.occurrence);
        let order = self.locale.date_order;
        let (year, month, day) = self.today.ymd();
        let context = find::FindContext::new(order, Some((year as i32, month, day)));
        let mut keep = Vec::new();
        let mut remove = Vec::new();
        let mut filters = Vec::new();
        let mut evaluated: Vec<(u64, find::Criterion)> = Vec::new();
        for (field, text) in &request.criteria {
            let (_, def) = self
                .schema
                .field(occurrence, *field)
                .ok_or(FindError::Unsupported)?;
            // Text keyed as the field's index keys it (query-program.md 7.2).
            let form = match def.decoded_options() {
                Some(options) if def.data_type == DataType::Text => rules::read_text_keys(
                    options.index_language(),
                    u32::from(self.locale.language.id()),
                ),
                _ => TextKeys::Collated,
            };
            let criterion =
                find::Criterion::parse(text, def.data_type, &context.with_text_keys(form))
                    .map_err(|_| FindError::Unsupported)?;
            let Some(criterion) = criterion else {
                continue;
            };
            if om_data::found::findable(def) == Findable::Evaluated {
                evaluated.push((*field, criterion));
                continue;
            }
            let plan = find::plan(table, *field, &criterion);
            for finder in plan.finders {
                if finder.keep {
                    keep.push(finder.bytes);
                } else {
                    remove.push(finder.bytes);
                }
            }
            if !plan.exact {
                filters.push((*field, criterion));
            }
        }
        let canceled = || FindError::Query(ErrorCode::CANCELED.0 as u16);
        // The finders are ANDed, so they can run a batch at a time.
        let mut found: Option<RidList> = None;
        for batch in keep.chunks(FINDER_BATCH) {
            if self.aborted() {
                return Err(canceled());
            }
            let batch = self.query(table, batch)?;
            found = Some(match found {
                Some(found) => found.and(&batch),
                None => batch,
            });
        }
        let mut matched = match found {
            Some(found) => found,
            None => self.all_records(table).into_iter().collect(),
        };
        for finder in remove {
            matched = matched.and_not(&self.query(table, &[finder])?);
        }
        if !filters.is_empty() {
            // A duplicates criterion among them already has the host's
            // FindDuplicates finder applied.
            let mut kept = RidList::new();
            for id in matched.iter() {
                // Testing one record can cost a criterion's length times
                // the value's (a wildcard pattern), so every record checks.
                if self.aborted() {
                    return Err(canceled());
                }
                let holds = filters.iter().all(|(field, criterion)| {
                    let value = self.stored_text(table, id, *field);
                    criterion.matches(&value, order, &|_| true)
                });
                if holds {
                    kept.insert(id);
                }
            }
            matched = kept;
        }
        if !evaluated.is_empty() {
            let all = if evaluated.iter().any(|(_, c)| c.finds_duplicates()) {
                self.all_records(table)
            } else {
                Vec::new()
            };
            let criteria: Vec<find::Criterion> = evaluated.iter().map(|(_, c)| c.clone()).collect();
            let cx = self.cx();
            let kept = om_data::found::filter_evaluated(
                &criteria,
                matched.iter(),
                &all,
                order,
                &cx,
                |record, i| -> Result<Value, FindError> {
                    // Each value is a calculation computed on the record.
                    if self.aborted() {
                        return Err(canceled());
                    }
                    // A stop inside the calculation ends the find; any
                    // other error tests `?`.
                    match self.read_field(occurrence, record, evaluated[i].0, 1) {
                        Err(e) if e == CalcError::CANCELED => Err(canceled()),
                        read => Ok(read.unwrap_or_else(|_| Value::invalid())),
                    }
                },
            )?;
            matched = kept.into_iter().collect();
        }
        Ok(matched)
    }

    /// Whether the script was aborted or ran out of time: long work inside
    /// a step stops then with error 1, a scan or sort every
    /// [`ABORT_CHECK`] records, a find at every [`FINDER_BATCH`] and every
    /// record it tests, a calculation as `CalcHost::interrupted` says.
    fn aborted(&self) -> bool {
        self.control.aborted().is_some()
    }

    /// The value of field `def` of `table` the file stores at `path` (a
    /// record's cell or a global's), and for a container field the library
    /// member its text names, through one reading; one that fails reads as
    /// empty, and ends the run ([`Self::read`]). A cell whose text cannot
    /// be read is noted ([`Self::read_cell`]).
    fn committed_value(&self, table: u64, def: &Field, path: &[Vec<u8>]) -> Value {
        let container = def.data_type == DataType::Container;
        let path: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        let read = self.read(|read| {
            let Some(cell) = read.view.subtree(&path, NO_LIMIT)?.map(Cow::into_owned) else {
                return Ok((None, false, None));
            };
            let (text, unread) = decoded(Some(&cell));
            let named = match text.as_deref().filter(|t| !t.is_empty()) {
                Some(text) if container && om_data::containers::reference(text).is_some() => {
                    Some(containers::stored_container(read.view, table, text)?)
                }
                _ => None,
            };
            Ok((text, unread, named))
        });
        match read {
            Ok((_, _, Some(named))) => Value::Container(named),
            Ok((text, unread, None)) => {
                self.note_unread(unread);
                self.text_value(table, def, text)
            }
            Err(_) => Value::empty(values::value_type(def.data_type)),
        }
    }

    /// `cell`, a stored cell of `def`, as a step's calculation reads it
    /// ([`Self::text_value`]), noting it when its text cannot be read.
    fn read_cell(&self, table: u64, def: &Field, cell: Option<&OwnedNode>) -> Value {
        let (text, unread) = decoded(cell);
        self.note_unread(unread);
        self.text_value(table, def, text)
    }

    /// Note that a calculation read a stored cell whose text cannot be
    /// read ([`crate::recalc::unread`]), which it reads as empty. The step
    /// then writes no field: its value may be computed from that empty
    /// text, and writing it back would replace the stored bytes
    /// (<https://github.com/OpenMaker-Dev/openmaker/issues/2235>).
    fn note_unread(&self, unread: bool) {
        if unread {
            self.read_unreadable.set(true);
        }
    }

    /// `read`, which no step's value is computed from (counting the active
    /// portal's rows, the keys of a sort whose order decides nothing): a
    /// cell it reads that cannot be read is not noted
    /// ([`Self::note_unread`]), and one a calculation of the step read
    /// before stays noted. Other sorts' keys are noted: a relationship's
    /// order picks the related record a calculation reads.
    fn unnoted<T>(&self, read: impl FnOnce() -> T) -> T {
        let noted = self.read_unreadable.get();
        let out = read();
        self.read_unreadable.set(noted);
        out
    }

    fn stored_value(&self, table: u64, def: &Field, cell: Option<&OwnedNode>) -> Value {
        self.text_value(table, def, cell.and_then(values::cell_text))
    }

    /// A stored cell of `def`, a field of `table`, whose text is `text`
    /// (`None`: no cell, or text that cannot be read), as calculations
    /// read it: converted to the field's type in the file's formats
    /// ([`values::from_text`]); for a container field the data of the
    /// library member it names (containers.md 1.4, [`Store::container`]):
    /// its file name as the text, its streams and whether they are intact.
    fn text_value(&self, table: u64, def: &Field, text: Option<String>) -> Value {
        let ty = values::value_type(def.data_type);
        match text {
            Some(text) if def.data_type == DataType::Container && !text.is_empty() => {
                self.container_value(table, &text)
            }
            Some(text) if def.data_type != DataType::Container => {
                values::from_text(ty, &text, &self.cx())
            }
            _ => Value::empty(ty),
        }
    }

    /// A global field's value in this session: the one a step set, else
    /// the file's stored value `[T, 08, F]` (calc-values.md 13, "Global
    /// values"), which every session starts from, as on FileMaker Server
    /// (no other session's changes are seen).
    /// The session's values of `table`'s global fields, laid out like a
    /// record: those a step set, the file's stored ones otherwise (above
    /// repetition 255, where the server knows no cell id, #2260, only when
    /// a step set it). A container global carries its text only. A stored
    /// value that does not read as text (it does not decode, or has
    /// character styles) reads as empty, and its field is listed
    /// unavailable, so that a relationship refuses it rather than match by
    /// it as empty ([`related`]).
    fn session_globals(&self, table: u64) -> Arc<RecordValues> {
        let mut values = RecordValues::default();
        let Some(def) = self.schema.catalog.table(table) else {
            return Arc::new(values);
        };
        // The file's stored global values `[T, 08]` and the members their
        // containers name, through one reading; one that fails reads as
        // none, and ends the run ([`Self::read`]).
        let t = uint_segment(table);
        let stored = self
            .read(|read| {
                let Some(globals) = read
                    .view
                    .subtree(&[&t, &[GLOBALS]], NO_LIMIT)?
                    .map(Cow::into_owned)
                else {
                    return Ok((None, Vec::new()));
                };
                let mut named = Vec::new();
                for cell in &globals.children {
                    let text = values::cell_text(cell).filter(|t| !t.is_empty());
                    if let Some(text) = text.filter(|t| om_data::containers::reference(t).is_some())
                    {
                        let container = containers::stored_container(read.view, table, &text)?;
                        named.push((text, container));
                    }
                }
                Ok((Some(globals), named))
            })
            .unwrap_or_default();
        let (globals, named) = stored;
        let mut unreadable = BTreeSet::new();
        let mut set = |f: &Field, rep: u32, value: Value| {
            if f.data_type != DataType::Container {
                values.set(f.id, rep, value);
            } else if let Value::Container(c) = value {
                let text = om_calc::Container {
                    text: c.text,
                    ..Default::default()
                };
                values.set(f.id, rep, Value::Container(text));
            }
        };
        for f in def.fields.iter().filter(|f| ServerHost::is_global(f)) {
            let repetitions = ServerHost::repetitions(f);
            for rep in 1..=repetitions.min(255) {
                let cell = cell_id(f.id, rep)
                    .and_then(|cell| globals.as_ref()?.child(&uint_segment(cell)));
                if !self.globals.contains_key(&(table, f.id, rep))
                    && cell.is_some_and(|c| {
                        !matches!(om_hbam::Cell::from_owned(c).text(), Some(Ok(_)))
                    })
                {
                    unreadable.insert(f.id);
                }
                set(
                    f,
                    rep,
                    self.session_global(table, f, rep, globals.as_ref(), &named),
                );
            }
        }
        // Above repetition 255 the server knows no cell id for a stored value
        // ([`cell_id`], #2260): only the values a step set, in one pass over
        // the session's.
        for (&(t, id, rep), value) in &self.globals {
            if t != table || rep <= 255 {
                continue;
            }
            let field = def.field(id).filter(|f| ServerHost::is_global(f));
            if let Some(f) = field.filter(|f| rep <= ServerHost::repetitions(f)) {
                set(f, rep, value.clone());
            }
        }
        if !unreadable.is_empty() {
            values.unavailable_fields = Some(Arc::new(unreadable));
        }
        Arc::new(values)
    }

    fn global_value(&self, table: u64, def: &Field, repetition: u32) -> Value {
        if let Some(value) = self.globals.get(&(table, def.id, repetition)) {
            return value.clone();
        }
        let Some(cell) = cell_id(def.id, repetition) else {
            return Value::empty(values::value_type(def.data_type));
        };
        // The stored cell and the container it names, through one reading;
        // one that fails reads as no stored value, and ends the run
        // ([`Self::read`]).
        let path = vec![uint_segment(table), vec![GLOBALS], uint_segment(cell)];
        self.committed_value(table, def, &path)
    }

    /// A global field's value in this session from `globals`, the file's
    /// stored global values, and `named`, the containers their texts name,
    /// read together ([`Self::session_globals`]).
    fn session_global(
        &self,
        table: u64,
        def: &Field,
        repetition: u32,
        globals: Option<&OwnedNode>,
        named: &[(String, om_calc::Container)],
    ) -> Value {
        if let Some(value) = self.globals.get(&(table, def.id, repetition)) {
            return value.clone();
        }
        let Some(cell) = cell_id(def.id, repetition) else {
            return Value::empty(values::value_type(def.data_type));
        };
        let cell = globals.and_then(|g| g.child(&uint_segment(cell)));
        if def.data_type == DataType::Container {
            let text = cell.and_then(values::cell_text).filter(|t| !t.is_empty());
            if let Some((_, container)) = text.and_then(|t| named.iter().find(|(n, _)| *n == t)) {
                return Value::Container(container.clone());
            }
        }
        self.stored_value(table, def, cell)
    }

    /// What a field reads on [`NO_RECORD`]: in Find mode the current
    /// request's criterion for a field of the window's occurrence, as text
    /// (script oracle s18-find: `b` after Set Field of `b`), else the
    /// field's empty value.
    fn request_value(&self, occurrence: u64, field: u64, repetition: u32, ty: ValueType) -> Value {
        let criterion = self
            .window
            .as_ref()
            .filter(|w| w.mode == Mode::Find && w.occurrence == occurrence && repetition <= 1)
            .and_then(|w| self.requests.get(w.current))
            .and_then(|r| r.criteria.iter().find(|(f, _)| *f == field))
            .map(|(_, text)| text.as_str())
            .filter(|text| !text.is_empty());
        match criterion {
            Some(text) => Value::text(text),
            None => Value::empty(ty),
        }
    }

    /// A record's stored text of `field` (repetition 1) as the session
    /// sees it; empty when it has none.
    fn stored_text(&self, table: u64, id: u64, field: u64) -> String {
        self.cell(table, id, field)
            .and_then(|cell| om_hbam::Cell::from_owned(&cell).text())
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    /// One SimpleFind through `om-query`, as the op86 handler runs it, on
    /// the records as the session sees them: the file's indexes answer for
    /// records the transaction did not change; those it changed are matched
    /// on their own, through an overlay of the version that holds them
    /// alone ([`transaction_cover`]).
    fn query(&self, table: u64, finders: &[Vec<u8>]) -> Result<RidList, FindError> {
        let changed: Vec<(u64, Option<&OwnedNode>)> = self
            .pending_in(table)
            .map(|((_, id), change)| match change {
                Change::Write(r) => (*id, Some(&r.node)),
                Change::Delete => (*id, None),
            })
            .collect();
        let written: Vec<(u64, &OwnedNode)> = changed
            .iter()
            .filter_map(|(id, node)| Some((*id, (*node)?)))
            .collect();
        let program = find::program(self.hosted.id, table, finders, None);
        let context = om_query::Context {
            file_id: self.hosted.id,
            connection_key: None,
        };
        // One reading: the version's find, and what the find over the
        // transaction's records needs of the version, the table's field
        // catalog `[T, 03]` and its derived state.
        let t = uint_segment(table);
        let built = crate::engine::Waiting::default();
        let ran = self.read_find_with_derived(|read| {
            let source = FindSource::over(read.view, read.derived, &built);
            let outcome = om_query::execute(&source, &program, &context);
            source.failed()?;
            let fields = match written.is_empty() {
                true => None,
                false => read
                    .view
                    .subtree(&[&t, &[3]], NO_LIMIT)?
                    .map(Cow::into_owned),
            };
            Ok((self.found(outcome), fields))
        });
        let ((found, fields), derived) = ran.map_err(|_| FindError::Query(UNREADABLE_CODE))?;
        self.store_built_indexes(&built);
        let mut found = found?;
        if changed.is_empty() {
            return Ok(found);
        }
        found = found.and_not(&changed.iter().map(|(id, _)| *id).collect());
        if written.is_empty() {
            return Ok(found);
        }
        // The records the transaction wrote, found with no reading held, in
        // an overlay of a tree that holds the table's field catalog alone,
        // as the store that held them did (`Store::scratch`): what the find
        // reads is the covers, that catalog and the derived state.
        crate::engine::assert_no_reading_held("a transaction's find");
        let base = OwnedNode::list(
            Vec::new(),
            vec![OwnedNode::list(t.clone(), fields.into_iter().collect())],
        );
        let base = crate::engine::TreeView::new(&base, Version::default());
        let covered = transaction_cover(table, &written);
        let overlay = Overlay::new(&base, &covered);
        // The indexes it builds from the transaction's records are the
        // find's alone: none of them is stored.
        let waiting = crate::engine::Waiting::default();
        let source = FindSource::over(&overlay, &derived, &waiting);
        let outcome = om_query::execute(&source, &program, &context);
        let matched = self.found(outcome)?;
        Ok(found.or(&matched))
    }

    /// [`Self::query`], for a test.
    #[cfg(test)]
    pub(super) fn find_for_tests(
        &self,
        table: u64,
        finders: &[Vec<u8>],
    ) -> Result<RidList, FindError> {
        self.query(table, finders)
    }

    /// [`Self::query`] as it was before the overlay view, the reference a
    /// test compares it with: the records the transaction changed matched
    /// in a store that holds them alone (`Store::scratch`), read under the
    /// store's own lock.
    #[cfg(test)]
    pub(super) fn query_by_scratch(
        &self,
        table: u64,
        finders: &[Vec<u8>],
    ) -> Result<RidList, FindError> {
        let mut found = self.query_store(table, finders)?;
        let changed: Vec<(u64, Option<&OwnedNode>)> = self
            .pending_in(table)
            .map(|((_, id), change)| match change {
                Change::Write(r) => (*id, Some(&r.node)),
                Change::Delete => (*id, None),
            })
            .collect();
        if changed.is_empty() {
            return Ok(found);
        }
        found = found.and_not(&changed.iter().map(|(id, _)| *id).collect());
        let records: Vec<(u64, &OwnedNode)> = changed
            .iter()
            .filter_map(|(id, node)| Some((*id, (*node)?)))
            .collect();
        if records.is_empty() {
            return Ok(found);
        }
        let scratch = self
            .hosted
            .read_store()
            .scratch(&uint_segment(table), &records);
        let program = find::program(self.hosted.id, table, finders, None);
        let context = om_query::Context {
            file_id: self.hosted.id,
            connection_key: None,
        };
        let outcome = om_query::execute(&scratch, &program, &context);
        let matched = self.found(outcome)?;
        Ok(found.or(&matched))
    }

    /// One SimpleFind on the file's own records and indexes, through a
    /// reading taken for it ([`FindSource`]); a read that fails is 802. The
    /// reference's ([`Self::query_by_scratch`]).
    #[cfg(test)]
    fn query_store(&self, table: u64, finders: &[Vec<u8>]) -> Result<RidList, FindError> {
        let program = find::program(self.hosted.id, table, finders, None);
        let context = om_query::Context {
            file_id: self.hosted.id,
            connection_key: None,
        };
        let built = crate::engine::Waiting::default();
        let ran = self.read_find(|read| {
            let source = FindSource::over(read.view, read.derived, &built);
            let outcome = om_query::execute(&source, &program, &context);
            source.failed()?;
            Ok(self.found(outcome))
        });
        let found = ran.map_err(|_| FindError::Query(UNREADABLE_CODE))?;
        self.store_built_indexes(&built);
        found
    }

    /// The indexes a find of the session built on demand, in `built`, its
    /// own waiting set: added to the file's and stored by a draft
    /// (query-program.md 7.1), as for a client's find, once the find ended
    /// without a failed read. The stored index is built again from the
    /// records then (`engine::schema::store_indexes`). After a read that failed
    /// the session has no effect outside itself, so none is added, and
    /// an index added before the failure stays (docs/server-storage.md 5).
    pub(super) fn store_built_indexes(&self, built: &crate::engine::Waiting) {
        if !built.has_indexes() || self.read_failed() {
            return;
        }
        {
            let reading = self.shared.engine.read(&self.hosted);
            let waiting = reading.read().waiting;
            for index in built.indexes() {
                waiting.note_index(index);
            }
        }
        self.shared
            .engine
            .submit_draft(&self.hosted, Draft::StoreIndexes);
    }

    /// The records a find's `outcome` found, or why it failed.
    fn found(&self, outcome: om_query::Outcome) -> Result<RidList, FindError> {
        if let Some(error) = outcome.error {
            info!("{:?}: script find failed: {error}", self.hosted.name);
            return Err(find_failure(error));
        }
        find::found(&outcome.slots).ok_or(FindError::Query(0xffff))
    }

    /// The window's layout's Quick Find fields (`om_data::quick_find`); none
    /// when the layout cannot be read or has Quick Find turned off.
    fn quick_find_fields(&self) -> Vec<om_data::quick_find::QuickFindField> {
        let Some(schema) = self.design() else {
            return Vec::new();
        };
        self.window_layout(&schema)
            .and_then(|entry| entry.layout)
            .and_then(|layout| om_data::quick_find::fields(&layout, &schema))
            .unwrap_or_default()
    }

    /// A field by `Table::Field` name, or a field of the window's table.
    fn field_named(&self, name: &str) -> Option<(u64, u64)> {
        let (occurrence, field) = match name.split_once("::") {
            Some((table, field)) => (self.schema.names.find_occurrence(table)?, field),
            None => (self.window.as_ref()?.occurrence, name),
        };
        Some((occurrence, self.schema.names.find_field(occurrence, field)?))
    }

    fn uuid(&self) -> String {
        crate::recalc::uuid_text(self.shared.random())
    }
}

/// The records a transaction's changes create and delete.
type Keys = Vec<(u64, u64)>;

fn created_and_deleted(changes: &[((u64, u64), Change)]) -> (Keys, Keys) {
    let mut created = Vec::new();
    let mut deleted = Vec::new();
    for (key, change) in changes {
        match change {
            Change::Write(record) if record.new => created.push(*key),
            Change::Write(_) => {}
            Change::Delete => deleted.push(*key),
        }
    }
    (created, deleted)
}

/// The text of every stored field of a record but its modification count:
/// the rules' view of it (the provider's `text_values`).
fn texts(node: &OwnedNode) -> BTreeMap<u64, String> {
    node.children
        .iter()
        .filter(|cell| cell.segment != [modcount::MOD_COUNT])
        .filter_map(|cell| {
            let id = om_hbam::slot::be_uint(&cell.segment)?;
            Some((id, values::cell_text(cell)?))
        })
        .collect()
}

/// The text of a stored cell, decoded once (`None` without a cell or
/// readable text), and whether the cell is one [`crate::recalc::unread`]
/// counts.
fn decoded(cell: Option<&OwnedNode>) -> (Option<String>, bool) {
    let Some(cell) = cell else {
        return (None, false);
    };
    let text = om_hbam::Cell::from_owned(cell).text();
    let unread = crate::recalc::unread_text(cell, text.as_ref());
    (text.and_then(Result::ok), unread)
}

/// The cells of `records`, a record as the file stores it and as the steps
/// left it, whose text the rules are not given ([`texts`] cannot read it),
/// for the rules to refuse with error 3 a calculation that reads or
/// replaces one, rather than read it as empty and write over its bytes
/// (<https://github.com/OpenMaker-Dev/openmaker/issues/2041>). The stored record's are marked as the desktop client
/// marks them, even where a step gave the cell a value since: the rules
/// read a cell as the write's value only for a user's typed entry
/// (<https://github.com/OpenMaker-Dev/openmaker/issues/2042>), and a step's
/// expression may have read the cell as empty
/// (<https://github.com/OpenMaker-Dev/openmaker/issues/2235>). The open record's add a cell Duplicate Record copied.
/// `None` when there is no such cell.
fn unread_cells<'a>(
    records: impl IntoIterator<Item = &'a OwnedNode>,
) -> Option<rules::StoredFormatting> {
    let cells: BTreeMap<u64, rules::StoredCell> = records
        .into_iter()
        .flat_map(crate::recalc::unread_cells)
        .map(|cell| (cell, rules::StoredCell::Unknown))
        .collect();
    // No runs: the server writes no character formatting, so a calculated
    // value with formatting stays refused, as without these cells.
    (!cells.is_empty()).then(|| rules::StoredFormatting::new(cells, 0))
}

/// The step error of a refused write: the rule's FileMaker error, or 3 for
/// a rule the server cannot enforce.
fn rule_error(error: &DataError) -> HostError {
    HostError::Error(ErrorCode(error.code.unwrap_or(rules::error::UNAVAILABLE)))
}

/// Error 3 for a value checked against a related-values list, which
/// OpenMaker Server does not compute for a written record.
fn related_list_refused() -> HostError {
    HostError::Error(ErrorCode(rules::error::UNAVAILABLE))
}

/// A value list of a field's values whose field is indexed in a language
/// OpenMaker does not key (#571): the value is not looked up. Set Field
/// reports it as error 3; an import ends at its row rather than skipping
/// it (`transfer_error`), unlike a row's ordinary error 3.
fn unkeyed_list_refused() -> HostError {
    HostError::Unsupported
}

/// `value` as Find Matching Records writes it for the server's finds, as
/// exactly as they read: a number written out in full with `.` as its
/// decimal separator, as the server's criteria read numbers (not
/// `1.0E+9`); a time or timestamp with its seconds even when they are
/// zero, since the display form drops them and would read as the whole
/// minute. `None` for a time with a fraction of a second: the server's
/// criteria compare whole seconds, so no criterion holds it (and a whole
/// second's criterion also finds the fractions within it). A time past 24
/// hours is no time of day and fails as a criterion (3).
fn matching_text(value: &Value, cx: &Ctx) -> Option<String> {
    let clock = |micros: i128| {
        let seconds = micros.div_euclid(1_000_000);
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    };
    let whole = |micros: i128| micros.rem_euclid(1_000_000) == 0;
    Some(match value {
        Value::Number(n) | Value::NumberText(n, _) => n.to_plain_text_with('.'),
        Value::Time(t) | Value::TimeText(t, _) if whole(t.micros()) => clock(t.micros()),
        Value::Timestamp(t) | Value::TimestampText(t, _) if whole(t.time_of_day().micros()) => {
            format!(
                "{} {}",
                t.date().format(cx.locale),
                clock(t.time_of_day().micros())
            )
        }
        Value::Time(_) | Value::TimeText(..) | Value::Timestamp(_) | Value::TimestampText(..) => {
            return None
        }
        other => other.to_text(cx).into_string(),
    })
}

/// Today in the server's time zone.
fn today() -> Date {
    let now = jiff::Zoned::now();
    Date::from_ymd(i64::from(now.year()), now.month() as u32, now.day() as u32)
        .expect("a valid date")
}

/// The time of day in the server's time zone, in whole seconds.
fn now_time() -> Time {
    let now = jiff::Zoned::now();
    let seconds =
        i128::from(now.hour()) * 3600 + i128::from(now.minute()) * 60 + i128::from(now.second());
    Time::from_micros(seconds * 1_000_000, TimeStyle::Elapsed)
}

/// Microseconds since 1/1/0001 UTC.
fn utc_micros() -> i128 {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as i128);
    EPOCH_MICROS + since_epoch
}

impl ServerHost {
    /// Facts about the session's account, the file's own, whose password
    /// authenticated it.
    ///
    /// The account is looked up in the derived state of a reading taken for
    /// it ([`Self::read_accounts`]) and its facts worked out once the
    /// reading is let go (they check a password, which is no read). An
    /// account that was read but does not decode gives none, as before; a
    /// security catalog that could not be read is a read that failed, which
    /// ends the run ([`Self::read`]), and gives none meanwhile.
    fn authenticated_account_info(&self) -> om_data::host::AccountInfo {
        let account = self
            .read_accounts(|read| read.derived.account(&self.account))
            .ok()
            .flatten();
        account
            .map(|account| account.authenticated_info())
            .unwrap_or_default()
    }

    fn file_stem(&self) -> &str {
        self.hosted
            .name
            .rsplit_once('.')
            .map_or(self.hosted.name.as_str(), |(stem, _)| stem)
    }

    /// What calculations a query computes are told by `Get`: the session's
    /// account and file, the server's clock.
    fn session_info(&self) -> SessionInfo {
        self.session_info_with(self.authenticated_account_info())
    }

    /// [`Self::session_info`] with the account's facts `account_info`, read
    /// already in the call's reading.
    fn session_info_with(&self, account_info: om_data::host::AccountInfo) -> SessionInfo {
        SessionInfo {
            application_version: format!("Server {}", env!("CARGO_PKG_VERSION")),
            account_name: self.account.clone(),
            account_info,
            user_name: self.account.clone(),
            file_name: self.file_stem().to_owned(),
            file_path: format!("file:{}", self.hosted.path.display()),
            host_name: self.shared.identity.name.clone(),
            utc_offset: i64::from(jiff::Zoned::now().offset().seconds()),
            now: Timestamp::from_date_time(today(), now_time()),
            ..SessionInfo::for_this_machine()
        }
    }

    /// `ExecuteSQL` or `ExecuteSQLe` over the file as the session sees it.
    /// Field and record access are not decoded, so an account without
    /// [Full Access] reads nothing: error 9 before the statement is read.
    fn execute_sql(&mut self, variant: Variant, args: &[Value]) -> (Value, Option<CalcError>) {
        let mut locals = std::mem::take(&mut self.locals);
        let mut globals = std::mem::take(&mut self.global_vars);
        let vars = Vars::Scoped {
            locals: &mut locals,
            globals: &mut globals,
        };
        let result = self.execute_sql_with(variant, args, vars);
        self.locals = locals;
        self.global_vars = globals;
        result
    }

    /// [`Self::execute_sql`] with the variable maps `vars`.
    fn execute_sql_with(
        &self,
        variant: Variant,
        args: &[Value],
        vars: Vars<'_>,
    ) -> (Value, Option<CalcError>) {
        if !self.may_view() {
            return om_data::sql::calc::error_result(
                variant,
                &SqlError::Engine(NO_PRIVILEGES.into()),
            );
        }
        let Some(schema) = self.schema.calc().cloned() else {
            return om_data::sql::calc::error_result(variant, &SqlError::Engine(3));
        };
        let session = self.session_info();
        let source = SessionSource::new(self, &schema);
        let file = FileCalc::new(&schema, &source, self.today);
        let mut sql = FileSql::new(file, &session, vars);
        om_data::sql::calc::execute_sql(&mut sql, variant, args)
    }

    /// A committed row as ExecuteSQL reads it, with its containers' file
    /// names ([`SessionSource::record_values`]), for a test.
    #[cfg(test)]
    pub(super) fn sql_row_for_tests(&self, table: u64, record: u64) -> Option<Arc<RecordValues>> {
        let schema = self.schema.calc().cloned()?;
        let source = SessionSource::new(self, &schema);
        source.record_values(table, record).ok().flatten()
    }
}

impl ServerHost {
    /// `GetRecordIDsFromFoundSet` over the session's window's found set, as
    /// FileMaker Server's script engine answers it (calc-functions.md,
    /// "GetRecordIDsFromFoundSet on FileMaker Server").
    pub(super) fn record_ids_from_found_set(
        &self,
        args: &[Value],
        context: &Context,
    ) -> Result<Value, CalcError> {
        let Some(schema) = self.schema.calc().cloned() else {
            return Err(CalcError::from_code(3).expect("nonzero"));
        };
        let source = SessionSource::new(self, &schema);
        let limit = om_calc::eval::CalcHost::limits(self).text;
        FileCalc::new(&schema, &source, self.today).record_ids_from_found_set(args, context, limit)
    }
}

/// The records a server session's query reads: the open record, then an
/// open transaction's version, then the file's ([`ServerHost::with_record`]),
/// decoded by field type once per query; the session's global values;
/// `field = value` as a SimpleFind on the file's indexes, which sees the
/// transaction's changes ([`ServerHost::query`]).
struct SessionSource<'h> {
    host: &'h ServerHost,
    schema: &'h CalcSchema,
    /// Records decoded by (table, record); `None`: no such record.
    records: std::cell::RefCell<DecodedRecords>,
    tables: std::cell::RefCell<HashMap<u64, Arc<[u64]>>>,
}

type DecodedRecords = HashMap<(u64, u64), Option<Arc<RecordValues>>>;

impl<'h> SessionSource<'h> {
    fn new(host: &'h ServerHost, schema: &'h CalcSchema) -> Self {
        SessionSource {
            host,
            schema,
            records: Default::default(),
            tables: Default::default(),
        }
    }

    /// The texts of `node`'s container cells that name a library member, a
    /// record of `table`, whose file names its values show.
    fn container_texts(&self, table: u64, node: &OwnedNode) -> Vec<String> {
        let Some(def) = self.schema.table(table) else {
            return Vec::new();
        };
        let mut texts = Vec::new();
        for f in def.fields.values() {
            if f.value_type != ValueType::Container || f.global {
                continue;
            }
            for rep in 1..=f.repetitions.min(255) {
                let text = cell_id(f.id, rep)
                    .and_then(|key| node.child(&uint_segment(key)))
                    .and_then(values::cell_text)
                    .filter(|t| om_data::containers::reference(t).is_some());
                texts.extend(text);
            }
        }
        texts
    }

    fn values(
        &self,
        table: u64,
        node: &OwnedNode,
        names: &HashMap<String, String>,
    ) -> RecordValues {
        let cx = self.host.cx();
        let mut values = RecordValues {
            mod_count: Some(modcount::serial_value(node.child(&[modcount::MOD_COUNT]))),
            ..RecordValues::default()
        };
        let Some(def) = self.schema.table(table) else {
            return values;
        };
        for f in def.fields.values() {
            if f.global
                || f.class == om_data::host::FieldClass::Summary
                || f.is_unstored_calculation()
            {
                continue;
            }
            for rep in 1..=f.repetitions.min(255) {
                // No cell can have a key past `u64::MAX` (#361).
                let Some(key) = cell_id(f.id, rep) else {
                    continue;
                };
                if let Some(cell) = node.child(&uint_segment(key)) {
                    values.set(f.id, rep, self.decode(f, cell, &cx, names));
                }
            }
        }
        values
    }
}

impl SessionSource<'_> {
    /// A stored cell of field `f` as a query reads it: a container field as
    /// its file name alone (execute-sql.md 8.1, what the column shows),
    /// without loading its data for every row: from `names`, read with the
    /// row ([`CalcSource::record`]), or the text itself.
    fn decode(
        &self,
        f: &om_data::host::FieldDef,
        cell: &OwnedNode,
        cx: &Ctx,
        names: &HashMap<String, String>,
    ) -> Value {
        if f.value_type != ValueType::Container {
            return values::decode(f.value_type, Some(cell), cx);
        }
        match values::cell_text(cell).filter(|t| !t.is_empty()) {
            Some(text) => {
                let name = names.get(&text).cloned().unwrap_or(text);
                Value::Container(om_calc::Container {
                    text: om_calc::Text::plain(name),
                    ..Default::default()
                })
            }
            None => Value::empty(ValueType::Container),
        }
    }
}

impl CalcSource for SessionSource<'_> {
    fn record(&self, table: u64, record: u64) -> Result<Option<Arc<RecordValues>>, CalcError> {
        self.record_values(table, record)
    }

    fn records(&self, table: u64) -> Result<Arc<[u64]>, CalcError> {
        self.record_ids(table)
    }

    /// The session's global values (those a step set, the file's stored
    /// ones otherwise).
    fn globals(&self, table: u64) -> Result<Arc<RecordValues>, CalcError> {
        Ok(self.host.session_globals(table))
    }

    fn found_set(&self, occurrence: u64, table: u64) -> Result<Arc<[u64]>, CalcError> {
        self.found_ids(occurrence, table)
    }

    fn lookup(&self, table: u64, field: u64, text: &str) -> Result<Option<Arc<[u64]>>, CalcError> {
        self.lookup_ids(table, field, text)
    }

    /// A query stops when its script is aborted or runs out of time.
    fn interrupted(&self) -> bool {
        self.host.aborted()
    }
}

/// [`CalcSource`]'s reads.
impl SessionSource<'_> {
    fn record_values(
        &self,
        table: u64,
        record: u64,
    ) -> Result<Option<Arc<RecordValues>>, CalcError> {
        if let Some(values) = self.records.borrow().get(&(table, record)) {
            return Ok(values.clone());
        }
        let values = if self.host.holds_record(table, record) {
            // The session's own: its containers' names through one reading.
            self.host.with_record(table, record, |node| {
                node.map(|node| {
                    let texts = self.container_texts(table, node);
                    let names = self.host.container_names(table, &texts);
                    self.values(table, node, &names)
                })
            })
        } else {
            // The file's: the record and its containers' names through one
            // reading, so that they are of one version.
            let path = record_path(table, record);
            let read = self.host.read(|read| {
                let Some(node) = read
                    .view
                    .subtree(&segments(&path), NO_LIMIT)?
                    .map(Cow::into_owned)
                else {
                    return Ok(None);
                };
                let texts = self.container_texts(table, &node);
                let names = containers::container_names(read.view, table, &texts)?;
                Ok(Some((node, texts, names)))
            });
            match read {
                Ok(Some((node, texts, names))) => {
                    let names = texts.into_iter().zip(names).collect();
                    Some(self.values(table, &node, &names))
                }
                Ok(None) => None,
                Err(_) => return Err(CalcError::from_code(802).expect("nonzero")),
            }
        }
        .map(Arc::new);
        self.records
            .borrow_mut()
            .insert((table, record), values.clone());
        Ok(values)
    }

    fn record_ids(&self, table: u64) -> Result<Arc<[u64]>, CalcError> {
        if let Some(ids) = self.tables.borrow().get(&table) {
            return Ok(Arc::clone(ids));
        }
        let ids: Arc<[u64]> = self.host.all_records(table).into();
        self.tables.borrow_mut().insert(table, Arc::clone(&ids));
        Ok(ids)
    }

    fn found_ids(&self, _occurrence: u64, table: u64) -> Result<Arc<[u64]>, CalcError> {
        match &self.host.window {
            Some(w) if w.table == table => Ok(w.found.iter().copied().collect()),
            _ => self.record_ids(table),
        }
    }

    /// The finds of Find mode for the whole value, with the open record,
    /// whose edits the file's indexes do not hold yet.
    fn lookup_ids(
        &self,
        table: u64,
        field: u64,
        text: &str,
    ) -> Result<Option<Arc<[u64]>>, CalcError> {
        let Some((_, def)) = self
            .host
            .schema
            .catalog
            .table(table)
            .and_then(|t| Some((t.id, t.field(field)?)))
        else {
            return Ok(None);
        };
        if !matches!(def.data_type, DataType::Text | DataType::Date) {
            return Ok(None);
        }
        let criterion = format!("=={text}");
        let Ok(built) = find::finders(
            table,
            field,
            def.data_type,
            &criterion,
            self.host.locale.date_order,
        ) else {
            return Ok(None);
        };
        let finders: Vec<Vec<u8>> = built
            .into_iter()
            .filter(|f| f.keep)
            .map(|f| f.bytes)
            .collect();
        if finders.is_empty() {
            return Ok(None);
        }
        let Ok(found) = self.host.query(table, &finders) else {
            return Ok(None);
        };
        let mut ids: Vec<u64> = found.iter().collect();
        if let Some(open) = self.host.record.as_ref().filter(|r| r.table == table) {
            if !ids.contains(&open.id) {
                ids.push(open.id);
                ids.sort_unstable();
            }
        }
        Ok(Some(ids.into()))
    }
}

impl CalcHost for ServerHost {
    fn locale(&self) -> &Locale {
        &self.locale
    }

    /// A calculation stops when its script is aborted or runs out of time,
    /// as a query does.
    fn interrupted(&self) -> bool {
        self.aborted()
    }

    fn limits(&self) -> CalcLimits {
        self.calc_limits
    }

    fn container_data(
        &mut self,
        container: &om_calc::Container,
        _context: &Context,
    ) -> Result<om_calc::eval::StoredContainer, CalcError> {
        self.load_container(container)
    }

    fn today(&self) -> Date {
        self.today
    }

    fn names(&self) -> &dyn Names {
        &self.schema.names
    }

    /// Unstored and global calculations with their formulas, which the
    /// evaluator computes on the record ([`calculated`]).
    fn field(&self, occurrence: u64, field: u64) -> Option<FieldInfo> {
        self.field_info(occurrence, field)
    }

    /// An unstored calculation whose referenced fields are all empty reads
    /// empty unless it evaluates always (calc-values.md 8.8), so `=` and
    /// `#` finds on it match FileMaker's (script-runtime.md 13.19).
    fn evaluate_always(&self, occurrence: u64, field: u64) -> bool {
        self.evaluates_always(occurrence, field)
    }

    fn field_value(
        &self,
        occurrence: u64,
        record: u64,
        field: u64,
        repetition: u32,
    ) -> Result<Value, CalcError> {
        self.stored_field_value(occurrence, record, field, repetition)
    }

    /// Through the file's relationships (file-metadata.md 4.3); nothing
    /// is related to [`NO_RECORD`].
    fn relationship_origin(&self, context: &Context, related: u64) -> Option<(u64, u64)> {
        self.schema.calc().map_or_else(
            || context.occurrence.zip(context.record),
            |schema| schema.relationship_origin(context, related),
        )
    }

    /// A direct reference to a related field in a step's calculation reads
    /// the active portal row's record when that row is one of the related
    /// records (the creation row: no record), else the first related
    /// record ([`portals`]). `GetNthRecord` keeps reading the related set
    /// from the parent (calc-values.md, portal rows).
    fn referenced_record(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
    ) -> Result<Option<u64>, CalcError> {
        if !self.may_view() {
            return Err(CalcError::from_code(NO_PRIVILEGES).expect("nonzero"));
        }
        if let Some(row) = self.active_row_record(occurrence, record, related)? {
            return Ok(row);
        }
        Ok(self
            .related_records(occurrence, record, related)?
            .first()
            .copied())
    }

    fn related_records(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
    ) -> Result<Vec<u64>, CalcError> {
        self.related_records_for(occurrence, record, related, true)
    }

    fn unordered_records(
        &mut self,
        occurrence: u64,
        record: u64,
        related: u64,
        field: u64,
        _variables: Option<(&Variables, &Variables)>,
    ) -> Result<Vec<u64>, CalcError> {
        self.unordered_set(occurrence, record, related, field)
    }

    fn custom_function(&self, id: u64) -> Option<Arc<om_calc::eval::CustomFunction>> {
        self.schema.calc()?.custom_function(id)
    }

    fn found_record(&self, occurrence: u64, index: usize) -> Result<Option<u64>, CalcError> {
        let Some(table) = self.schema.table_of(occurrence) else {
            return Ok(None);
        };
        match &self.window {
            Some(w) if w.table == table => Ok(w.found.get(index).copied()),
            _ => Ok(self.all_records(table).get(index).copied()),
        }
    }

    /// Over the window's found set and its sort (file-metadata.md 5.3).
    fn summary(
        &self,
        context: &Context,
        summary: FieldId,
        break_field: FieldId,
    ) -> Result<Value, CalcError> {
        if !self.may_view() {
            return Err(CalcError::from_code(NO_PRIVILEGES).expect("nonzero"));
        }
        self.get_summary(context, summary, Some(break_field))
    }

    fn base_table_name(&self, occurrence: u64) -> Option<&str> {
        let table = self.schema.table_of(occurrence)?;
        self.schema.catalog.table(table).map(|t| t.name.as_str())
    }

    /// The session's `Get` answers ([`get`]), as FileMaker Server's script
    /// engine gives them.
    fn get(&mut self, selector: u8, _context: &Context) -> Result<Value, CalcError> {
        self.get_answer(selector)
            .unwrap_or_else(|| Ok(self.get_value(selector)))
    }

    fn variables(&mut self, scope: VarScope) -> &mut Variables {
        match scope {
            VarScope::Local => &mut self.locals,
            VarScope::Global => &mut self.global_vars,
        }
    }

    /// The Design functions and layout objects ([`design`]).
    fn call(
        &mut self,
        function: HostFunction<'_>,
        args: &[Value],
        context: &Context,
    ) -> Result<Value, CalcError> {
        self.host_call(function, args, context)
    }

    fn call_reporting(
        &mut self,
        function: HostFunction<'_>,
        args: &[Value],
        context: &Context,
    ) -> (Value, Option<CalcError>) {
        if let Some(variant) = Variant::of(&function) {
            return self.execute_sql(variant, args);
        }
        match self.call(function, args, context) {
            Ok(v) => (v, None),
            Err(e) => (Value::invalid(), Some(e)),
        }
    }
}

impl ServerHost {
    /// The records of `related` related to `record` of `occurrence` whose
    /// `field` an aggregate no order changes reads
    /// ([`CalcHost::unordered_records`]). Their order decides nothing, and
    /// a key the relationship's sort reads is not noted, only when `field`
    /// holds its value ([`Self::holds_its_value`]); otherwise the set is
    /// read in its order.
    fn unordered_set(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
        field: u64,
    ) -> Result<Vec<u64>, CalcError> {
        let ordered = !self.holds_its_value(related, field);
        self.related_records_for(occurrence, record, related, ordered)
    }

    /// Whether the definition of `field` of `occurrence` is known to hold
    /// its value rather than compute it when read: a data field, stored or
    /// global, or a stored calculation. Not a summary, nor a field the
    /// calculation schema lacks, nor an unstored or global calculation,
    /// even one whose formula did not decode, which [`Self::field_info`]
    /// then reads as stored: the schema still says it is evaluated.
    fn holds_its_value(&self, occurrence: u64, field: u64) -> bool {
        let def = self
            .schema
            .calc()
            .and_then(|calc| calc.field(occurrence, field));
        def.is_some_and(|def| match def.class {
            om_data::host::FieldClass::Data => true,
            om_data::host::FieldClass::Calculation => !def.is_unstored_calculation(),
            om_data::host::FieldClass::Summary => false,
        })
    }

    /// The records of `related` related to `record` of `occurrence` that a
    /// step's calculation reads, its order used only when `ordered`
    /// ([`Self::related_set_for`]); none for [`NO_RECORD`].
    fn related_records_for(
        &self,
        occurrence: u64,
        record: u64,
        related: u64,
        ordered: bool,
    ) -> Result<Vec<u64>, CalcError> {
        if !self.may_view() {
            return Err(CalcError::from_code(NO_PRIVILEGES).expect("nonzero"));
        }
        if record == NO_RECORD {
            return Ok(Vec::new());
        }
        self.related_set_for(occurrence, record, related, ordered)
    }

    /// `Get ( selector )`: the session, its window and the server.
    fn get_value(&self, selector: u8) -> Value {
        use selector::*;
        let window = self.window.as_ref();
        let layout = window.and_then(|w| self.schema.layouts.get(w.layout));
        let record = window.and_then(Window::record);
        let open = self
            .record
            .as_ref()
            .filter(|r| window.is_some_and(|w| w.table == r.table) && Some(r.id) == record);
        let number = |n: usize| Value::number(n as i64);
        match selector {
            APPLICATION_VERSION => Value::text(format!("Server {}", env!("CARGO_PKG_VERSION"))),
            CURRENT_DATE => Value::Date(today()),
            CURRENT_TIME => Value::Time(now_time()),
            CURRENT_TIMESTAMP | CURRENT_HOST_TIMESTAMP => {
                match Timestamp::from_date_time(today(), now_time()) {
                    Some(stamp) => Value::Timestamp(stamp),
                    None => Value::invalid(),
                }
            }
            CURRENT_TIME_UTC_MILLISECONDS => Value::number((utc_micros() / 1000) as i64),
            // Get ( DocumentsPath ), Get ( TemporaryPath ) ([`transfer`]).
            73 | 89 => self.folder_path(selector),
            // Get ( OpenDataFileInfo ).
            123 => self.data_file_info(),
            CURRENT_TIME_UTC_MICROSECONDS => Value::number(utc_micros() as i64),
            FILE_NAME => Value::text(
                self.hosted
                    .name
                    .rsplit_once('.')
                    .map_or(self.hosted.name.as_str(), |(stem, _)| stem),
            ),
            FILE_PATH => Value::text(format!(
                "file:{}",
                std::fs::canonicalize(&self.hosted.path)
                    .unwrap_or_else(|_| self.hosted.path.clone())
                    .display()
            )),
            FILE_SIZE => {
                number(std::fs::metadata(&self.hosted.path).map_or(0, |m| m.len() as usize))
            }
            HOST_NAME => Value::text(&self.shared.identity.name),
            PERSISTENT_ID => Value::text(&self.shared.identity.server_id),
            USER_NAME | ACCOUNT_NAME => Value::text(&self.account),
            om_data::host::session::selector::ACCOUNT_TYPE
            | om_data::host::session::selector::ACCOUNT_PASSWORD_DAYS_REMAINING => self
                .authenticated_account_info()
                .answer(selector, today())
                .unwrap_or_else(Value::empty_text),
            SYSTEM_LANGUAGE | APPLICATION_LANGUAGE => Value::text("English"),
            // The file's locale record (file-metadata.md 2.4), as FileMaker
            // Server answers it.
            FILE_LOCALE_ELEMENTS => Value::text(self.locale.elements_json(true)),
            SYSTEM_PLATFORM => match std::env::consts::OS {
                "macos" => Value::number(1),
                "windows" => Value::number(-2),
                "linux" => Value::number(8),
                _ => Value::empty_text(),
            },
            DEVICE => match std::env::consts::OS {
                "macos" => Value::number(1),
                "windows" => Value::number(2),
                "linux" => Value::number(6),
                _ => Value::number(0),
            },
            APPLICATION_ARCHITECTURE => Value::text(match std::env::consts::ARCH {
                "aarch64" => "arm64",
                other => other,
            }),
            UUID => Value::text(self.uuid()),
            LAYOUT_COUNT => number(self.schema.layouts.len()),
            LAYOUT_NAME => Value::text(layout.map(|l| l.name.clone()).unwrap_or_default()),
            LAYOUT_NUMBER => match window.filter(|w| w.layout < self.schema.layouts.len()) {
                Some(w) => number(w.layout + 1),
                None => Value::empty_text(),
            },
            LAYOUT_TABLE_NAME => Value::text(
                window
                    .as_ref()
                    .and_then(|w| self.schema.names.occurrence_name(w.occurrence))
                    .unwrap_or_default(),
            ),
            WINDOW_MODE => match window.map(|w| w.mode) {
                Some(Mode::Find) => Value::number(1),
                Some(Mode::Preview) => Value::number(2),
                Some(Mode::Layout) => Value::number(4),
                _ => Value::number(0),
            },
            FOUND_COUNT => number(window.map_or(0, |w| w.found.len())),
            TOTAL_RECORD_COUNT => number(
                window
                    .as_ref()
                    .map_or(0, |w| self.all_records(w.table).len()),
            ),
            RECORD_NUMBER => match window {
                Some(w) if record.is_some() => number(w.current + 1),
                _ => Value::number(0),
            },
            RECORD_ID => record.map_or_else(Value::empty_text, |id| Value::number(id as i64)),
            RECORD_MODIFICATION_COUNT => match (window, record) {
                (Some(w), Some(id)) => {
                    let node = self.record_node(w.table, id);
                    number(modcount::serial_value(
                        node.as_ref().and_then(|n| n.child(&[modcount::MOD_COUNT])),
                    ) as usize)
                }
                _ => Value::empty_text(),
            },
            RECORD_OPEN_COUNT => number(usize::from(
                self.record.is_some() || self.find_request_open(),
            )),
            RECORD_OPEN_STATE => Value::number(match open {
                None if self.find_request_open() => 1,
                None => 0,
                Some(r) if r.new => 1,
                Some(_) => 2,
            }),
            MODIFIED_FIELDS => Value::text(
                open.map(|r| {
                    // The field being typed into counts once it is left.
                    let typed = self.focus.as_ref().filter(|f| f.typed).map(|f| f.field);
                    let changed: BTreeSet<u64> = r
                        .changed
                        .keys()
                        .copied()
                        .filter(|c| Some(*c) != typed)
                        .collect();
                    self.modified_fields(r.table, &changed, r.new).join("\r")
                })
                .unwrap_or_default(),
            ),
            SORT_STATE => number(window.map_or(0, |w| usize::from(w.sort.is_some()))),
            REQUEST_COUNT => match window.map(|w| w.mode) {
                Some(Mode::Find) => number(self.requests.len()),
                _ => number(self.request_count),
            },
            _ => Value::empty_text(),
        }
    }
}

impl ServerHost {
    /// [`CalcHost::field_value`], one call into the host.
    fn stored_field_value(
        &self,
        occurrence: u64,
        record: u64,
        field: u64,
        repetition: u32,
    ) -> Result<Value, CalcError> {
        let (table, def) = self
            .schema
            .field(occurrence, field)
            .ok_or(CalcError::FIELD_MISSING)?;
        if !self.may_view() {
            // A custom set's field access is not applied: no field is
            // readable (fail closed), not even as FileMaker's "<No
            // Access>".
            return Err(CalcError::from_code(NO_PRIVILEGES).expect("nonzero"));
        }
        let ty = values::value_type(def.data_type);
        if def.kind == FieldKind::Calculation
            && matches!(
                self.field_info(occurrence, field).map(|i| i.storage),
                Some(Storage::Unstored(_))
            )
        {
            return self.read_field(occurrence, record, field, repetition);
        }
        if Self::is_global(def) {
            return Ok(self.global_value(table, def, repetition));
        }
        if def.kind == FieldKind::Summary {
            return self.summary_value(occurrence, table, def, record, repetition);
        }
        if record == NO_RECORD {
            return Ok(self.request_value(occurrence, field, repetition, ty));
        }
        let Some(id) = cell_id(field, repetition) else {
            return Ok(Value::empty(ty));
        };
        if self.holds_record(table, record) {
            let cell = self.cell(table, record, id);
            return Ok(self.read_cell(table, def, cell.as_ref()));
        }
        // The file's record: its cell and the member a container names,
        // through one reading.
        let mut path = record_path(table, record);
        path.push(uint_segment(id));
        Ok(self.committed_value(table, def, &path))
    }
}

impl ScriptHost for ServerHost {
    /// The window's current record; in Find mode, or without a current
    /// record, [`NO_RECORD`].
    fn calc_context(&mut self) -> Context {
        match &self.window {
            Some(w) => match w.record().filter(|_| w.mode != Mode::Find) {
                Some(record) => Context::record(w.occurrence, record),
                None => Context::record(w.occurrence, NO_RECORD),
            },
            None => Context::new(),
        }
    }

    fn current_file(&mut self) -> FileId {
        FILE
    }

    fn current_window(&mut self) -> Option<WindowId> {
        self.window.as_ref().map(|_| WINDOW)
    }

    fn script(&mut self, file: FileId, id: u64) -> Option<Arc<Script>> {
        if file != FILE {
            return None;
        }
        self.schema
            .scripts
            .iter()
            .find(|s| s.id == id && s.kind == ScriptKind::Script)
            .cloned()
    }

    fn script_named(&mut self, file: FileId, name: &str) -> Option<u64> {
        if file != FILE {
            return None;
        }
        let name = name.to_lowercase();
        self.schema
            .scripts
            .iter()
            .find(|s| s.kind == ScriptKind::Script && s.name.to_lowercase() == name)
            .map(|s| s.id)
    }

    /// The data source name of the file: its name without the extension
    /// (compared with case, as `source::script` is).
    fn file_named(&mut self, name: &str) -> Option<FileId> {
        let stem = self
            .hosted
            .name
            .rsplit_once('.')
            .map_or(self.hosted.name.as_str(), |(stem, _)| stem);
        (name == stem || name == self.hosted.name).then_some(FILE)
    }

    fn window_for_file(&mut self, file: FileId) -> HostResult<Option<WindowId>> {
        match (file, &self.window) {
            (FILE, Some(_)) => Ok(Some(WINDOW)),
            _ => Err(ErrorCode::INVALID.into()),
        }
    }

    fn window_mode(&mut self) -> Mode {
        self.window.as_ref().map_or(Mode::Browse, |w| w.mode)
    }

    /// The server's event log (script-runtime.md 4.9).
    fn log_error(&mut self, entry: &ErrorLogEntry) {
        self.log.push(&self.hosted.name, entry);
    }

    /// Pause/Resume Script waits out its duration on the server (an
    /// indefinite pause is 0.1 s there, which the runtime applies), in
    /// slices, ending early when the script is aborted
    /// (`SMScriptRuntime::OnIdle`, script-runtime.md 6.2).
    fn pause(&mut self, seconds: Option<f64>) -> HostResult<PauseEnd> {
        let seconds = seconds.unwrap_or(0.1);
        if !(seconds.is_finite() && seconds > 0.0) {
            return Ok(PauseEnd::Resumed);
        }
        let end = Instant::now() + Duration::from_secs_f64(seconds.min(1e9));
        loop {
            if self.control.aborted().is_some() {
                return Ok(PauseEnd::Canceled);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(PauseEnd::Resumed);
            }
            std::thread::sleep(left.min(PAUSE_SLICE));
        }
    }

    /// The administrator, a file close, the server's shutdown or a limit
    /// aborted the script (`IsServerAbort`, script-runtime.md 2.3, 6.1),
    /// or a step closed its last window (13.25).
    fn abort_requested(&mut self) -> bool {
        self.control.aborted().is_some() || self.windows_closed
    }

    /// Each step sees the schema as it is when the step starts.
    fn before_step(&mut self) {
        #[cfg(test)]
        self.hosted.read_fault.note(|| "step".into());
        self.refresh_schema();
        self.read_unreadable.set(false);
    }

    /// 802 once a read of the file failed ([`ServerHost::read`]): the run
    /// ends after the step it failed in, or before the step whose schema it
    /// could not read again (docs/server-storage.md 5).
    fn take_step_error(&mut self) -> Option<ErrorCode> {
        self.read_failed().then_some(UNREADABLE)
    }

    /// The scripts the account's set lets it run (session-identity.md
    /// 2.2): every script under a verified built-in set, and under a custom
    /// set those it makes executable. A script the set gives no access is
    /// not executable, and being set to run with full access privileges
    /// does not make it so: only a caller running with full access lets it
    /// run, and then with the account's own privileges (script-runtime.md
    /// 3.7, 9.1). The runtime admits a script with either flag, so the flag
    /// is given only for a script the account may run.
    fn script_access(&mut self, file: FileId, script: u64) -> ScriptAccess {
        let executable = match &self.access {
            Some(access) => access.runs_script(script),
            None => self.privileges.runs_scripts(),
        };
        ScriptAccess {
            executable,
            full_access: executable && file == FILE && self.schema.full_access.contains(&script),
        }
    }

    fn set_full_access(&mut self, _file: FileId, on: bool) {
        self.elevated = on;
    }

    /// Print Setup (42), which FileMaker Server runs in its own step
    /// handler (script-runtime.md 10.2); every other step without a method
    /// is 3.
    fn other_step(&mut self, call: &StepCall<'_>) -> HostResult<Option<Value>> {
        match call.id {
            42 => print_setup(call).map(|()| None),
            _ => Err(HostError::Unsupported),
        }
    }
}

/// Print Setup (42) in a server script. With neither Restore nor its
/// dialog it sets nothing and gives 0, as on the desktop. A restored setup
/// configures later PDF output (Claris, Print Setup), which OpenMaker Server
/// cannot make yet (Save Records as PDF is 3 here, #104), so it gives 3
/// rather than claim a setup nothing would apply. With its dialog on it
/// gives 3 too: a server shows no dialog, and what FileMaker Server answers
/// then is unmeasured.
fn print_setup(call: &StepCall<'_>) -> HostResult {
    if !call.step.has_flag(om_data::flag::RESTORE) && call.step.has_flag(om_data::flag::NO_INTERACT)
    {
        return Ok(());
    }
    Err(HostError::Unsupported)
}

impl Navigation for ServerHost {
    fn go_to_layout(&mut self, layout: &LayoutTarget, _animation: Option<u32>) -> HostResult {
        let Some(index) = self.layout_index(layout)? else {
            return Ok(());
        };
        let focus = self.focus.clone();
        self.leave()?;
        let mut next = self.window_on(index).ok_or(ErrorCode::LAYOUT_MISSING)?;
        let mut kept_focus = None;
        if let Some(old) = &self.window {
            next.mode = old.mode;
            // The current layout again keeps the active portal row and the
            // field entered in it (s35).
            if old.layout == index && old.portal.is_some() {
                next.portal.clone_from(&old.portal);
                kept_focus = focus;
            }
            if old.table == next.table {
                // The same table keeps its found set, sort and record.
                next.found.clone_from(&old.found);
                next.current = old.current;
                next.sort.clone_from(&old.sort);
            }
        }
        self.window = Some(next);
        if kept_focus.is_some() {
            self.focus = kept_focus;
        }
        Ok(())
    }

    fn go_to_record(&mut self, movement: RecordMove, _with_dialog: bool) -> HostResult<bool> {
        let focus = self.focus.clone();
        self.leave()?;
        let count = match self.window()?.mode {
            Mode::Find => self.requests.len(),
            _ => self.window()?.found.len(),
        };
        let window = self.window_mut()?;
        if count == 0 {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        let last = count - 1;
        window.current = match movement {
            RecordMove::First => 0,
            RecordMove::Last => last,
            RecordMove::Previous if window.current == 0 => return Ok(false),
            RecordMove::Previous => window.current - 1,
            RecordMove::Next if window.current >= last => return Ok(false),
            RecordMove::Next => window.current + 1,
            RecordMove::Number(n) if n < 1 => return Err(ErrorCode::RECORD_MISSING.into()),
            RecordMove::Number(n) => (n as usize - 1).min(last),
        };
        self.keep_portal_row(focus)?;
        Ok(true)
    }

    /// Go to Portal Row ([`portals`]).
    fn go_to_portal_row(
        &mut self,
        movement: RecordMove,
        select: bool,
        _with_dialog: bool,
    ) -> HostResult<bool> {
        ServerHost::go_to_portal_row(self, movement, select)
    }

    /// Go to Next Field and Go to Previous Field: 0, as on FileMaker
    /// Server (13.24); the focus stays where it is.
    fn go_to_next_field(&mut self, _forward: bool) -> HostResult {
        Ok(())
    }

    /// Go to Object ([`portals`]).
    fn go_to_object(&mut self, name: &str, repetition: u32) -> HostResult {
        self.go_to_named_object(name, repetition)
    }

    /// Go to Field: the field gets the focus; with none the field is left,
    /// which commits the record (s33).
    fn go_to_field(&mut self, field: Option<FieldRef>, _select_or_perform: bool) -> HostResult {
        match field {
            Some(field) => {
                self.target(field)?;
                // A field in a portal is entered in its active row, else
                // row 1 (s35); any other leaves the portal.
                if self.go_to_portal_field(field)? {
                    return Ok(());
                }
                // Preserve the existing repetition 1 fallback for a field
                // with no layout object (#575). Untargeted Insert uses it.
                self.focus = Some(get::Focus {
                    occurrence: field.occurrence,
                    field: field.field,
                    object: String::new(),
                    object_id: None,
                    repetition: 1,
                    typed: false,
                });
                Ok(())
            }
            None => {
                self.clear_portal();
                if self.focus.is_some() {
                    self.leave()
                } else {
                    Ok(())
                }
            }
        }
    }

    fn go_to_related_record(&mut self, request: &RelatedRecords<'_>) -> HostResult {
        self.go_to_related(request)
    }

    fn go_to_list_of_records(&mut self, request: &RecordList) -> HostResult {
        let layout = match &request.layout {
            Some(target) => self.layout_index(target)?,
            None => None,
        };
        let prepare = |host: &Self| -> HostResult<Window> {
            let mut next = match layout {
                Some(index) => host
                    .empty_window_on(index)
                    .ok_or(ErrorCode::LAYOUT_MISSING)?,
                None => {
                    let current = host.window()?;
                    Window {
                        layout: current.layout,
                        occurrence: current.occurrence,
                        table: current.table,
                        found: Vec::new(),
                        current: 0,
                        mode: Mode::Browse,
                        browse_current: current.browse_current,
                        sort: None,
                        portal: None,
                    }
                }
            };
            let existing: BTreeSet<u64> = host.all_records(next.table).into_iter().collect();
            next.found = request
                .ids
                .split(['\r', '\n'])
                .filter_map(|id| id.trim().parse().ok())
                .filter(|id| existing.contains(id))
                .collect();
            Ok(next)
        };
        if let Some(window) = &request.new_window {
            return self.open_window(window.name.as_deref(), true, |host| {
                let mut next = prepare(host)?;
                if next.found.is_empty() {
                    return Err(ErrorCode::RECORD_MISSING.into());
                }
                next.found.shrink_to_fit();
                Ok(Some(next))
            });
        }
        let next = prepare(self)?;
        self.leave()?;
        let empty = next.found.is_empty();
        // Same-window navigation replaces the found set even when no IDs match.
        self.window = Some(next);
        if empty {
            Err(ErrorCode::RECORD_MISSING.into())
        } else {
            Ok(())
        }
    }

    fn enter_mode(&mut self, mode: Mode, _pause: bool, requests: Option<&OwnedNode>) -> HostResult {
        // Enter Find Mode [Restore] starts with its stored requests
        // (script-steps.md 11.2).
        let stored = match requests {
            Some(node) if mode == Mode::Find => Some(self.stored_requests(node)?),
            _ => None,
        };
        self.leave()?;
        // A mode change leaves the portal (as on the desktop).
        self.clear_portal();
        match mode {
            Mode::Browse => {
                let window = self.window_mut()?;
                let was_find = window.mode == Mode::Find;
                if was_find {
                    window.current = 0;
                }
                window.mode = Mode::Browse;
                // `Get ( RequestCount )` keeps Find mode's requests (s31,
                // s33).
                if was_find {
                    self.request_count = self.requests.len();
                }
                self.requests.clear();
            }
            Mode::Find => {
                self.requests = stored.unwrap_or_else(|| vec![Request::default()]);
                let window = self.window_mut()?;
                if window.mode != Mode::Find {
                    window.browse_current = window.current;
                }
                window.mode = Mode::Find;
                window.current = 0;
                self.focus_first_field();
            }
            Mode::Preview | Mode::Layout => return Err(HostError::Unsupported),
        }
        Ok(())
    }
}

impl Records for ServerHost {
    fn new_record(&mut self) -> HostResult {
        if self.window()?.mode == Mode::Find {
            self.requests.push(Request::default());
            let last = self.requests.len() - 1;
            self.window_mut()?.current = last;
            self.request_open = true;
            if self.focus.is_none() {
                self.focus_first_field();
            }
            return Ok(());
        }
        self.leave()?;
        let table = self.window()?.table;
        self.require_edit()?;
        // Rules the server cannot enforce refuse the record before an id
        // is reserved.
        let plan = self.plan(table)?;
        let reply = self.reserve_record_id(table);
        let id = match reply.status {
            0 => reply
                .record
                .first()
                .and_then(|key| serial::decode(key))
                .ok_or(ErrorCode::UNKNOWN)?,
            106 => return Err(TABLE_MISSING.into()),
            // The file takes no more changes (docs/server-storage.md 5).
            code @ (800 | 809 | 810) => return Err(ErrorCode(code as i32).into()),
            _ => return Err(RECORD_IN_USE.into()),
        };
        // Its serial numbers generated on creation are taken now, as
        // FileMaker Pro takes them right after op71 (write-path.md 1.1): the
        // script reads them before the commit.
        let skip_auto_enter = self
            .transaction
            .as_ref()
            .is_some_and(|t| t.options.skip_auto_enter);
        let on_creation = plan
            .serials_for(WriteMode::Create, Entry::script(false, skip_auto_enter))
            .into_iter()
            .filter(|serial| !serial.on_commit);
        let serials = self.reserve_serials(table, on_creation)?;
        let mut node = OwnedNode::list(serial::encode(id), Vec::new());
        for (field, text) in &serials {
            node.set_child(values::cell(&uint_segment(*field), text));
        }
        // The clock its rules read now and at its commit (#474).
        let clock = crate::recalc::record_environment(&self.account, self.uuid());
        self.record = Some(OpenRecord {
            table,
            id,
            node,
            new: true,
            changed: BTreeMap::new(),
            ruled: None,
            serials,
            context: Box::new(self.step_context()),
            relooked: false,
            relookup: false,
            created: Some(Box::new(CreatedClock {
                date: clock.date,
                time: clock.time,
                timestamp: clock.timestamp,
                uuid: clock.uuid,
            })),
            preview: BTreeMap::new(),
        });
        let window = self.window_mut()?;
        window.found.push(id);
        window.current = window.found.len() - 1;
        // The record joins the end of the found set, and an unsorted found
        // set's position is what its auto-entry reads as Get (
        // RecordNumber ): n + 1 over the n records found before, wherever
        // the current record was, also when none were and for a duplicate
        // (s46, FileMaker Server's engine). A sorted found set's is
        // unmeasured and stays unanswered (#298).
        let number = (window.sort.is_none()).then_some(window.found.len() as u64);
        if let Some(record) = &mut self.record {
            record.context.record_number = number.map(rules::RecordNumber::Window);
        }
        // The first field of the tab order gets the focus (s31, s33).
        self.focus_first_field();
        self.preview_new_record(true);
        Ok(())
    }

    fn duplicate_record(&mut self) -> HostResult {
        let window = self.window()?;
        if window.mode == Mode::Find {
            let copy = self
                .requests
                .get(window.current)
                .cloned()
                .ok_or(ErrorCode::RECORD_MISSING)?;
            self.requests.push(copy);
            let last = self.requests.len() - 1;
            self.window_mut()?.current = last;
            return Ok(());
        }
        let (table, id) = (
            window.table,
            window.record().ok_or(ErrorCode::RECORD_MISSING)?,
        );
        // An open new record's preview is not its own (it is computed again
        // at its commit), so not the copy's either: the copy's own preview
        // and commit compute those values for it.
        let source = match self
            .record
            .as_ref()
            .filter(|r| r.table == table && r.id == id)
        {
            Some(open) => open.node.clone(),
            None => self
                .record_node(table, id)
                .ok_or(ErrorCode::RECORD_MISSING)?,
        };
        self.new_record()?;
        // The copied values of normal fields are the new record's entries.
        // Its effective write rules decide which values to replace: an
        // import can stage the copy with auto-entry disabled. A serial
        // number is not copied: the copy takes the next one
        // (`duplicate-record-request.html`).
        let fields = self.schema.catalog.table(table);
        let normal = |kind: &dyn Fn(&Field) -> bool| {
            fields.map_or_else(BTreeSet::new, |t| {
                t.fields
                    .iter()
                    .filter(|f| f.kind == FieldKind::Normal && kind(f))
                    .map(|f| f.id)
                    .collect::<BTreeSet<u64>>()
            })
        };
        let entered = normal(&|f: &Field| f.data_type != DataType::Container);
        let serials =
            normal(&|f: &Field| f.decoded_options().is_some_and(|o| o.auto_entry_serial()));
        let record = self.record.as_mut().expect("the new record");
        for cell in source.children {
            if cell.segment == [modcount::MOD_COUNT] {
                continue;
            }
            if let Some(field) = om_hbam::slot::be_uint(&cell.segment) {
                if serials.contains(&field) {
                    continue;
                }
                if entered.contains(&field) {
                    record.changed.insert(field, CellSource::Copied);
                }
            }
            record.node.set_child(cell);
        }
        self.preview_new_record(true);
        Ok(())
    }

    fn delete_record(&mut self, _with_dialog: bool) -> HostResult {
        let window = self.window()?;
        if window.mode == Mode::Find {
            let current = window.current;
            if self.requests.len() <= 1 {
                return Err(HostError::Unsupported);
            }
            self.requests.remove(current);
            let last = self.requests.len() - 1;
            self.window_mut()?.current = current.min(last);
            return Ok(());
        }
        let id = window.record().ok_or(ErrorCode::RECORD_MISSING)?;
        // The portal's rows, and the field entered, were the deleted
        // record's (as on the desktop).
        self.delete(&[id], false)?;
        self.focus = None;
        self.clear_portal();
        Ok(())
    }

    fn delete_all_records(&mut self, _with_dialog: bool) -> HostResult {
        let found = self.window()?.found.clone();
        self.delete(&found, true)?;
        self.focus = None;
        self.clear_portal();
        Ok(())
    }

    /// Revert Record: the open record's changes are dropped. Inside a
    /// transaction they go back to what the transaction had (an edit made
    /// before the record was reopened stays).
    fn revert_record(&mut self, _with_dialog: bool) -> HostResult {
        self.focus = None;
        // A new record reverted is gone, and with it its portal rows.
        if self.record.as_ref().is_some_and(|r| r.new) {
            self.clear_portal();
        }
        let Some(transaction) = &self.transaction else {
            self.drop_open();
            return Ok(());
        };
        if let Some(record) = self.record.take() {
            // The record is again what the transaction holds; a new one the
            // transaction does not hold is gone. Locks last until the
            // transaction ends.
            let held = transaction.changes.contains_key(&(record.table, record.id));
            if record.new && !held {
                if let Some(window) = self.window.as_mut() {
                    window.found.retain(|r| *r != record.id);
                    window.current = window.current.min(window.found.len().saturating_sub(1));
                }
            }
        }
        Ok(())
    }

    /// Commit Records also leaves the portal (13.24).
    fn commit_records(&mut self, options: CommitOptions) -> HostResult {
        self.focus = None;
        if let Some(window) = self.window.as_mut() {
            window.portal = None;
        }
        self.commit_open(Entry::script(options.skip_validation, false))
    }

    fn open_record(&mut self) -> HostResult {
        self.open_current().map(|_| ())
    }

    fn truncate_table(&mut self, table: Option<u64>, _with_dialog: bool) -> HostResult {
        // The step needs the [Full Access] set, whatever the account may
        // delete (Claris's Truncate Table help); elevation counts.
        self.require_full_access()?;
        if table.is_some_and(|t| Some(t) != self.window.as_ref().map(|w| w.table)) {
            // Another table than the window's: not supported yet.
            return Err(HostError::Unsupported);
        }
        let all = self.all_records(self.window()?.table);
        self.delete(&all, true)
    }

    fn begin_transaction(&mut self, options: TransactionOptions) -> HostResult {
        self.leave()?;
        self.transaction = Some(Transaction::new(options));
        Ok(())
    }

    /// Commit Transaction: the open record joins the transaction; every
    /// record it changed gets its table's rules (auto-enter at commit,
    /// `open-transaction.html`), then all are written as one commit. A
    /// record the rules refuse reverts the whole transaction and the step
    /// fails with their error.
    fn commit_transaction(&mut self, skip_validation: bool) -> HostResult {
        if let Some(record) = self.record.take() {
            let changed = record.new || !record.changed.is_empty();
            match self.transaction.as_mut() {
                Some(transaction) if changed => {
                    transaction.insert((record.table, record.id), Change::Write(record));
                }
                _ => self.unlock_record(record.table, record.id),
            }
        }
        let Some(transaction) = self.transaction.as_ref() else {
            return Ok(());
        };
        let options = transaction.options;
        let entry = Entry::script(
            skip_validation || options.skip_validation,
            options.skip_auto_enter,
        );
        // The open row has joined the transaction. Count new writes in
        // every table, including imported rows: s46 measured commits
        // with one new record.
        let multiple_creates = transaction
            .changes
            .values()
            .filter(|change| matches!(change, Change::Write(record) if record.new))
            .take(2)
            .count()
            > 1;
        let keys: Vec<(u64, u64)> = transaction.changes.keys().copied().collect();
        let mut unchanged_relookups = BTreeSet::new();
        for key in keys {
            let Some(transaction) = self.transaction.as_mut() else {
                break;
            };
            if !matches!(transaction.changes.get(&key), Some(Change::Write(_))) {
                continue;
            }
            let Some(Change::Write(mut record)) = transaction.remove(&key) else {
                continue;
            };
            if multiple_creates {
                record.context.record_number = None;
            }
            let result = self.apply_rules(&mut record, entry);
            // Keep an unchanged relookup held while the other records run
            // their rules, including the new-record self-join check (#490).
            // Omit it from the write and release its lock with the others.
            if result.is_ok()
                && record.relooked
                && self
                    .committed_node(record.table, record.id)
                    .is_some_and(|stored| texts(&stored) == texts(&record.node))
            {
                unchanged_relookups.insert(key);
            }
            if let Some(transaction) = self.transaction.as_mut() {
                transaction.insert(key, Change::Write(record));
            }
            if let Err(e) = result {
                self.discard_transaction();
                return Err(e);
            }
        }
        let changes: Vec<((u64, u64), Change)> = self
            .transaction
            .take()
            .map(|t| {
                t.changes
                    .into_iter()
                    .filter(|(key, _)| !unchanged_relookups.contains(key))
                    .collect()
            })
            .unwrap_or_default();
        let (created, deleted) = created_and_deleted(&changes);
        let result = if changes.is_empty() {
            Ok(())
        } else {
            self.write(changes)
        };
        if result.is_err() {
            self.undo(created, deleted);
            return result;
        }
        self.release_transaction_locks();
        Ok(())
    }

    fn revert_transaction(&mut self) -> HostResult {
        self.discard_transaction();
        Ok(())
    }
}

impl FieldSteps for ServerHost {
    /// Relookup Field Contents (40), as the desktop's provider operation
    /// does it (`DataProvider::relookup`): in each record of the found set,
    /// by id as the step began, the match field is marked set with its
    /// stored value unchanged, which performs the lookups through it
    /// (auto-entry.md, Lookups, battery s41), and the record is committed;
    /// a transaction holds it. Before any record changes: the target is a
    /// field of the window's own occurrence that `RecordPlan::
    /// relookup_target` takes, and no record stores it with character
    /// styles (a plain write would drop them) or is held in the open
    /// transaction (whose held value the stored one would replace). A
    /// record refused ends the step, that record left as it was; the
    /// window keeps its record. The server shows no dialog.
    fn relookup(&mut self, field: Option<FieldRef>, _with_dialog: bool) -> HostResult {
        let field = match field {
            Some(field) => field,
            None => {
                let focus = self.focus.as_ref().ok_or(ErrorCode::FIELD_MISSING)?;
                FieldRef {
                    occurrence: focus.occurrence,
                    field: focus.field,
                    repetition: 1,
                }
            }
        };
        let window = self.window()?;
        if window.mode == Mode::Find {
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        if window.occurrence != field.occurrence || field.repetition > 1 {
            // A related record's field (relationships are not followed), or
            // a later repetition, which the target check does not name.
            return Err(HostError::Unsupported);
        }
        let (table, def) = self.target(field)?;
        let cell = self
            .plan(table)?
            .relookup_target(&def.name)
            .map_err(|e| rule_error(&e))?;
        self.leave()?;
        let (mut ids, original) = {
            let window = self.window()?;
            (window.found.clone(), window.record())
        };
        // Each record once: a list Go to List of Records made can name one
        // twice, and a second pass would reopen the first's staged write.
        let mut seen = BTreeSet::new();
        ids.retain(|id| seen.insert(*id));
        let key = uint_segment(cell);
        for &id in &ids {
            if self.pending(table, id).is_some() {
                return Err(ErrorCode::UNAVAILABLE.into());
            }
            // A value with character styles reads as nested, and one whose
            // text does not decode would match as empty; a plain one
            // stored in chunks assembles into a value and is relooked up.
            let unreadable = self.committed_node(table, id).is_some_and(|node| {
                node.child(&key)
                    .is_some_and(|c| !matches!(om_hbam::Cell::from_owned(c).text(), Some(Ok(_))))
            });
            if unreadable {
                return Err(ErrorCode::UNAVAILABLE.into());
            }
        }
        let mut result = Ok(());
        for &id in &ids {
            let Some(index) = self.window()?.found.iter().position(|r| *r == id) else {
                continue;
            };
            self.window_mut()?.current = index;
            let context = self.step_context();
            match self.open_current() {
                Ok(record) => {
                    record.before_change();
                    *record.context = context;
                    record.changed_cell(cell);
                }
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
            if let Err(error) = self.commit_open_relooked() {
                // The refused record goes back to what it was: no write of
                // it stays pending for a later commit.
                self.drop_open();
                result = Err(error);
                break;
            }
        }
        if let Some(window) = self.window.as_mut() {
            if let Some(index) = original.and_then(|id| window.found.iter().position(|r| *r == id))
            {
                window.current = index;
            }
        }
        result
    }

    fn export_field_contents(
        &mut self,
        field: Option<FieldRef>,
        paths: &[String],
        create_folders: bool,
    ) -> HostResult {
        self.refuse_outside_effect()?;
        self.export_contents(field, paths, create_folders)
    }

    fn set_field(&mut self, field: FieldRef, value: Value) -> HostResult {
        self.store_value(field, value)
    }

    fn set_field_by_name(&mut self, name: &str, value: Value) -> HostResult {
        let field = self.field_by_name(name)?;
        self.store_value(field, value)
    }

    fn field_by_name(&mut self, name: &str) -> HostResult<FieldRef> {
        let (occurrence, field) = self.field_named(name).ok_or(ErrorCode::FIELD_MISSING)?;
        Ok(FieldRef {
            occurrence,
            field,
            repetition: 1,
        })
    }

    fn field_value_of(&mut self, field: FieldRef) -> HostResult<Value> {
        self.value_of(field)
    }

    /// Insert steps: into their target field, else the field with the
    /// focus.
    fn insert(&mut self, target: InsertTarget, value: Value) -> HostResult {
        let focused = self.focus.as_ref().map(|f| FieldRef {
            occurrence: f.occurrence,
            field: f.field,
            repetition: f.repetition.max(1),
        });
        let field = target.field.or(focused).ok_or(HostError::Unsupported)?;
        // Container data in a container field is not text to insert
        // into: it replaces the contents, as Set Field puts it
        // ([`containers`]).
        let into_container = matches!(value, Value::Container(_))
            && self.target(field)?.1.data_type == DataType::Container;
        let value = if target.select_all || into_container {
            value
        } else {
            let cx = self.cx();
            let inserted = value.to_text(&cx);
            if inserted.is_plain() {
                let old = self.value_of(field).unwrap_or_else(|_| Value::empty_text());
                let mut text = old.to_text(&cx).into_string();
                text.push_str(inserted.as_str());
                Value::text(text)
            } else {
                // Text with character styles keeps them after the field's
                // own styled text: a record's field refuses it (3,
                // [`Self::store_value`]) rather than store the text alone,
                // and a global keeps it (#2389). A global has its value
                // without a current record too, read as a calculation
                // reads it; a failed read is the step's error, before
                // anything is stored.
                let old = match self.value_of(field) {
                    Err(HostError::Error(ErrorCode::RECORD_MISSING)) => self
                        .read_field(field.occurrence, NO_RECORD, field.field, field.repetition)
                        .map_err(|e| HostError::Error(ErrorCode(e.code())))?,
                    old => old?,
                };
                // A file read that failed reads as empty: 802 before a
                // global keeps the inserted text alone.
                self.refuse_after_failed_read()?;
                let mut text = old.to_text(&cx);
                text.push(&inserted);
                Value::Text(text)
            }
        };
        self.store_value(field, value)?;
        // Into the focused field this is typing (s33); a refused insert
        // changed nothing there.
        if let Some(focus) = self
            .focus
            .as_mut()
            .filter(|f| f.occurrence == field.occurrence && f.field == field.field)
        {
            focus.typed = true;
        }
        Ok(())
    }

    /// Set Next Serial Value: written to disk before it counts, as a
    /// record commit is. Not once the script is aborted: the step's
    /// calculation may have been stopped, leaving `?`.
    fn set_next_serial_value(&mut self, field: FieldRef, value: Value) -> HostResult {
        // On a file hosted read-only, 6 first, as the steps that would
        // change a record answer ([`Self::require_edit`]; inferred for this
        // step): nothing is journaled or saved.
        self.require_writable_file()?;
        // It changes the field's definition: only [Full Access] (inferred;
        // FileMaker Server's answer for the other sets is unmeasured).
        self.require_full_access()?;
        if self.aborted() {
            return Err(ErrorCode::CANCELED.into());
        }
        let (table, _) = self.target(field)?;
        self.refuse_after_failed_read()?;
        // As for a field's value ([`Self::store_value`]): the next serial
        // may be computed from a cell read as empty.
        if self.read_unreadable.get() {
            return Err(ErrorCode::UNAVAILABLE.into());
        }
        let text = value.to_text(&self.cx()).into_string();
        let set = SetNextSerial {
            table: uint_segment(table),
            field: uint_segment(field.field),
            value: text,
        };
        crate::connection::before_engine_write(&self.shared, &self.hosted);
        match self
            .shared
            .engine
            .submit(&self.hosted, Operation::SetNextSerial(set))
            .reply
        {
            Reply::SetNextSerial(result) => {
                result.map_err(|code| HostError::Error(ErrorCode(code as i32)))
            }
            other => {
                warn!(
                    "{:?}: the engine answered Set Next Serial Value with {other:?}",
                    self.hosted.name
                );
                Err(ErrorCode::UNAVAILABLE.into())
            }
        }
    }

    /// Replace Field Contents (91) in a server script
    /// (script-runtime.md, "Steps"): each distinct record in found-set order
    /// is made current and opened (locked, so the value is computed from
    /// what it holds now), takes the current record's value, a serial
    /// number or the calculation evaluated on it through Set Field's checks,
    /// and is committed. The first failure stops the step: the records
    /// before it stay replaced, the failed one's draft is reverted, and the
    /// record current before is current again. A transaction keeps its
    /// staged changes and locks until it ends. Outside a transaction, a
    /// failed record's lock is released. An abort or the script's time
    /// limit stops it before the next record is written.
    ///
    /// Refused before any record changes: no field and no focus (102); a
    /// container, global or related field, Find mode, or a serial run
    /// outside 0 through `i128::MAX` (3); a calculation or summary field
    /// (201).
    /// FileMaker does not commit the active record ("Replace Field Contents
    /// ... do not commit the active record"), which the server, holding one
    /// open record, cannot do while it commits the others: a record with
    /// uncommitted changes when the step starts is refused (3), its draft
    /// kept for Commit or Revert Record
    /// ([#513](https://github.com/OpenMaker-Dev/openmaker/issues/513)). The
    /// dialog option is not shown on the server (Claris: as if With dialog
    /// were off).
    fn replace_field_contents(
        &mut self,
        field: Option<FieldRef>,
        with: &mut Replacement<'_>,
        _with_dialog: bool,
    ) -> HostResult {
        let focused = self.focus.as_ref().map(|f| FieldRef {
            occurrence: f.occurrence,
            field: f.field,
            repetition: 1,
        });
        let field = field.or(focused).ok_or(ErrorCode::FIELD_MISSING)?;
        let (_, def) = self.target(field)?;
        let window = self.window()?;
        if def.data_type == DataType::Container
            || Self::is_global(&def)
            || window.mode == Mode::Find
            || window.occurrence != field.occurrence
        {
            return Err(HostError::Unsupported);
        }
        if def.kind != FieldKind::Normal {
            return Err(FIELD_LOCKED.into());
        }
        // Go to List of Records can repeat an ID. Keep the window's found
        // set intact and use only the first position of each record here.
        let mut seen = BTreeSet::new();
        let positions: Vec<usize> = window
            .found
            .iter()
            .enumerate()
            .filter_map(|(index, id)| seen.insert(*id).then_some(index))
            .collect();
        if let Replacement::Serial {
            initial, increment, ..
        } = with
        {
            let last = positions.len().saturating_sub(1) as u64;
            if serial_text(initial, *increment, 0).is_none()
                || serial_text(initial, *increment, last).is_none()
            {
                return Err(HostError::Unsupported);
            }
        }
        if self
            .record
            .as_ref()
            .is_some_and(|r| r.new || !r.changed.is_empty())
        {
            return Err(HostError::Unsupported);
        }
        self.require_edit()?;
        self.leave()?;
        let current = match with {
            Replacement::CurrentContents => Some(self.value_of(field)?),
            _ => None,
        };
        let window = self.window()?;
        let original = window.current;
        let portal = window.portal.clone();
        let mut result = Ok(());
        for (serial_index, position) in positions.into_iter().enumerate() {
            let window = self.window_mut()?;
            window.current = position;
            // Recheck the starting row independently on each record.
            window.portal.clone_from(&portal);
            result = self.replace_one(field, with, current.as_ref(), serial_index);
            if result.is_err() {
                // Drop the failed draft. An open transaction keeps its
                // earlier staged version and releases locks when it ends.
                if self.record.is_some() {
                    let _ = self.revert_record(false);
                }
                break;
            }
        }
        if let Some(window) = self.window.as_mut() {
            window.current = original.min(window.found.len().saturating_sub(1));
            window.portal = portal;
        }
        // A write may have changed the original record's join key, even
        // if a later write failed.
        let _ = self.revalidate_portal();
        result
    }
}

impl ServerHost {
    /// Open the current record, compute its replacement, set and commit
    /// it. `serial_index` counts the distinct records visited so far.
    fn replace_one(
        &mut self,
        field: FieldRef,
        with: &mut Replacement<'_>,
        current: Option<&Value>,
        serial_index: usize,
    ) -> HostResult {
        if self.aborted() {
            return Err(ErrorCode::CANCELED.into());
        }
        self.open_current()?;
        let _ = self.revalidate_portal();
        let value = match with {
            Replacement::CurrentContents => current.cloned().unwrap_or_else(Value::empty_text),
            Replacement::Serial {
                initial, increment, ..
            } => {
                let text = serial_text(initial, *increment, serial_index as u64)
                    .ok_or(HostError::Unsupported)?;
                Value::text(text)
            }
            Replacement::Calculation(evaluate) => evaluate(self),
        };
        // A calculation stopped by the abort gives `?`: nothing is written.
        if self.aborted() {
            return Err(ErrorCode::CANCELED.into());
        }
        self.store_value(field, value)?;
        self.leave()
    }

    /// Run `requests` as Perform Find, Constrain or Extend Found Set
    /// (`kind`), from Find mode when `in_find_mode`: see
    /// [`FoundSets::perform_find`].
    fn find_with(
        &mut self,
        kind: FindKind,
        requests: Vec<Request>,
        in_find_mode: bool,
    ) -> HostResult {
        self.request_count = requests.len();
        let window = self.window()?;
        let current: RidList = window.found.iter().copied().collect();
        let all: RidList = self.all_records(window.table).into_iter().collect();
        let master = if kind == FindKind::Constrain {
            &current
        } else {
            &all
        };
        let matched = match self.find_within(&requests, master) {
            Ok(found) => found,
            Err(e) if e.code() == NO_CRITERIA.0 => {
                // Without criteria FileMaker's engine is back in Browse
                // mode, the found set and current record as they were
                // (script-runtime.md 13.19, 13.21).
                self.requests.clear();
                let window = self.window_mut()?;
                if window.mode == Mode::Find {
                    window.current = window
                        .browse_current
                        .min(window.found.len().saturating_sub(1));
                }
                window.mode = Mode::Browse;
                return Err(NO_CRITERIA.into());
            }
            Err(e) => {
                if in_find_mode && self.requests.is_empty() {
                    self.requests = requests;
                }
                return Err(ErrorCode(e.code()).into());
            }
        };
        self.last_find = requests;
        self.requests.clear();
        let window = self.window_mut()?;
        let found = match kind {
            FindKind::Replace | FindKind::Constrain => matched,
            FindKind::Extend => current.or(&matched),
        };
        window.found = found.iter().collect();
        window.current = 0;
        window.mode = Mode::Browse;
        window.sort = None;
        if window.found.is_empty() {
            return Err(NO_RECORDS_MATCH.into());
        }
        Ok(())
    }
}

impl FoundSets for ServerHost {
    fn show_all_records(&mut self) -> HostResult {
        self.leave()?;
        let table = self.window()?.table;
        let all = self.all_records(table);
        let window = self.window_mut()?;
        window.mode = Mode::Browse;
        window.found = all;
        window.current = 0;
        window.sort = None;
        self.requests.clear();
        Ok(())
    }

    fn show_omitted_only(&mut self) -> HostResult {
        self.leave()?;
        let table = self.window()?.table;
        let all = self.all_records(table);
        let window = self.window_mut()?;
        let found: BTreeSet<u64> = window.found.iter().copied().collect();
        window.found = all.into_iter().filter(|r| !found.contains(r)).collect();
        window.current = 0;
        window.sort = None;
        Ok(())
    }

    fn omit_records(&mut self, count: i64, _with_dialog: bool) -> HostResult {
        if self.window()?.mode == Mode::Find {
            // Omit in Find mode marks the request as an omit request.
            let current = self.window()?.current;
            let request = self
                .requests
                .get_mut(current)
                .ok_or(ErrorCode::RECORD_MISSING)?;
            request.omit = !request.omit;
            return Ok(());
        }
        self.leave()?;
        let window = self.window_mut()?;
        if window.found.is_empty() {
            return Err(ErrorCode::RECORD_MISSING.into());
        }
        let start = window.current.min(window.found.len());
        let end = (start + count.max(1) as usize).min(window.found.len());
        window.found.drain(start..end);
        window.current = window.current.min(window.found.len().saturating_sub(1));
        Ok(())
    }

    /// The found set back in creation order.
    fn unsort_records(&mut self) -> HostResult {
        self.leave()?;
        let window = self.window_mut()?;
        let current = window.record();
        window.found.sort_unstable();
        window.current = current
            .and_then(|id| window.found.iter().position(|r| *r == id))
            .unwrap_or(0);
        window.sort = None;
        Ok(())
    }

    fn modify_last_find(&mut self) -> HostResult {
        self.leave()?;
        self.requests = if self.last_find.is_empty() {
            vec![Request::default()]
        } else {
            self.last_find.clone()
        };
        let window = self.window_mut()?;
        if window.mode != Mode::Find {
            window.browse_current = window.current;
        }
        window.mode = Mode::Find;
        window.current = 0;
        Ok(())
    }

    /// Perform Quick Find (query-program.md 6.6), by the desktop's rules
    /// (`om_data::quick_find`): the window's layout's Quick Find fields;
    /// each word or quoted phrase finds the records one of them matches,
    /// among all the table's records, and the words narrow one another.
    /// The current record stays current when it is found, the first found
    /// record is current otherwise, and the found set is unsorted. A text
    /// with no word is 400; no match is 401 and keeps the found set, its
    /// sort and the current record (6.6, reported). A layout with Quick
    /// Find turned off searches no field (401). A word a field of another
    /// occurrence would be searched for is a related criterion, which
    /// server finds do not support (3, script-steps.md 11.2.5); a related
    /// field whose type cannot read the word is not searched for it, as on
    /// the desktop, and needs no join.
    fn perform_quick_find(&mut self, text: &str) -> HostResult {
        // A find reads field values.
        self.require_view()?;
        let fields = self.quick_find_fields();
        let (year, month, day) = self.today.ymd();
        let today = (year as i32, month, day);
        let change = om_data::quick_find::change_in(text, &fields, today, self.locale.date_order)
            .map_err(|e| ErrorCode(e.code.unwrap_or(3)))?;
        let om_data::found::FoundSetChange::QuickFind(terms) = change else {
            return Err(HostError::Unsupported);
        };
        let own = self.window()?.occurrence;
        let mut words = Vec::with_capacity(terms.len());
        for term in terms {
            let mut requests = Vec::with_capacity(term.len());
            for found in term {
                let mut request = Request::default();
                for (name, criterion) in found.criteria {
                    let (occurrence, field) =
                        self.field_named(&name).ok_or(ErrorCode::FIELD_MISSING)?;
                    if occurrence != own {
                        return Err(ErrorCode(3).into());
                    }
                    request.set(field, criterion);
                }
                requests.push(request);
            }
            words.push(requests);
        }
        self.leave()?;
        let window = self.window()?;
        let all: RidList = self.all_records(window.table).into_iter().collect();
        let mut found = all.clone();
        for requests in &words {
            // A word no field can read finds nothing.
            if requests.is_empty() {
                found = RidList::new();
                break;
            }
            let matched = self
                .find_within(requests, &all)
                .map_err(|e| ErrorCode(e.code()))?;
            found = found.and(&matched);
        }
        if found.is_empty() {
            return Err(NO_RECORDS_MATCH.into());
        }
        // Leaving Find mode, `Get ( RequestCount )` keeps its requests'
        // count, as Enter Browse Mode does (s31, s33).
        if self.window()?.mode == Mode::Find {
            self.request_count = self.requests.len();
        }
        self.requests.clear();
        let window = self.window_mut()?;
        let at = if window.mode == Mode::Find {
            window.browse_current
        } else {
            window.current
        };
        let current = window.found.get(at).copied();
        window.found = found.iter().collect();
        window.current = current
            .and_then(|record| window.found.iter().position(|&id| id == record))
            .unwrap_or(0);
        window.mode = Mode::Browse;
        window.sort = None;
        Ok(())
    }

    /// Perform Find, Constrain and Extend Found Set, with the stored
    /// requests or the window's (script-steps.md 11.2.4): Constrain finds
    /// within the found set, Perform Find and Extend within all records,
    /// Extend adding what it finds to the found set.
    fn perform_find(&mut self, kind: FindKind, requests: Option<&OwnedNode>) -> HostResult {
        // A find reads field values.
        self.require_view()?;
        let stored = requests
            .map(|node| self.stored_requests(node))
            .transpose()?;
        self.leave()?;
        let in_find_mode = self.window()?.mode == Mode::Find;
        let requests = match stored {
            Some(stored) => stored,
            None if in_find_mode => std::mem::take(&mut self.requests),
            None => self.last_find.clone(),
        };
        self.find_with(kind, requests, in_find_mode)
    }

    /// Find Matching Records (155): the records whose `field`, or the
    /// field with the focus, holds the current record's value, by the
    /// desktop's request (`om_data::found::matching_criterion`, the value
    /// written by [`matching_text`]), found, constrained or extended as
    /// Perform Find does with that one request. Without a field it is 102,
    /// as on the desktop. The step runs in Browse mode: from Find mode it
    /// switches first, as Enter Browse Mode does (Claris, "Find Matching
    /// Records"), and takes the value of the record current when Find mode
    /// was entered. That is inferred: this server's Enter Browse Mode
    /// returns to the first record, and FileMaker's record after Find mode
    /// is not measured. A field of another occurrence is a related criterion,
    /// which server finds do not support (3); a global or summary field is
    /// no criterion at all (3; FileMaker's answer is not measured).
    fn find_matching(&mut self, field: Option<FieldRef>, kind: FindKind) -> HostResult {
        // A find reads field values.
        self.require_view()?;
        let focused = self.focus.as_ref().map(|f| FieldRef {
            occurrence: f.occurrence,
            field: f.field,
            repetition: 1,
        });
        let field = field.or(focused).ok_or(ErrorCode::FIELD_MISSING)?;
        let (_, def) = self.target(field)?;
        let window = self.window()?;
        if field.occurrence != window.occurrence
            || om_data::found::findable(&def) == Findable::Ignored
        {
            return Err(HostError::Unsupported);
        }
        if window.mode == Mode::Find {
            let before = window.browse_current;
            self.enter_mode(Mode::Browse, false, None)?;
            let window = self.window_mut()?;
            window.current = before.min(window.found.len().saturating_sub(1));
        }
        let value = self.value_of(field)?;
        let field_kind = match value.value_type() {
            ValueType::Text => om_data::FieldKind::Text,
            ValueType::Number => om_data::FieldKind::Number,
            ValueType::Date => om_data::FieldKind::Date,
            ValueType::Time => om_data::FieldKind::Time,
            ValueType::Timestamp => om_data::FieldKind::Timestamp,
            ValueType::Container => om_data::FieldKind::Container,
        };
        let text = matching_text(&value, &self.cx()).ok_or(HostError::Unsupported)?;
        let mut request = Request::default();
        request.set(
            field.field,
            om_data::found::matching_criterion(&text, Some(field_kind)),
        );
        self.leave()?;
        self.find_with(kind, vec![request], false)
    }

    /// Sort Records with its stored order (script-steps.md 11.1); without
    /// one the server has no dialog to ask with (3).
    fn sort_records(&mut self, order: Option<&OwnedNode>, _with_dialog: bool) -> HostResult {
        let node = order.ok_or(HostError::Unsupported)?;
        let spec = SortSpec::from_node(node).ok_or(ErrorCode::INVALID)?;
        self.sort_window(&spec)
    }

    fn sort_by_field(&mut self, field: Option<FieldRef>, direction: u16) -> HostResult {
        let field = field.ok_or(ErrorCode::FIELD_MISSING)?;
        self.sort_window_by_field(field, direction)
    }
}

impl ServerHost {
    /// The current window's name: the file's name until a step names it.
    pub(super) fn window_name(&self) -> String {
        self.window_name
            .clone()
            .unwrap_or_else(|| self.file_stem().to_owned())
    }

    /// The session's windows' names, front to back (`WindowNames`): the
    /// current one, then the others from the most recently current.
    pub(super) fn window_names(&self) -> Vec<String> {
        let file = self.file_stem();
        std::iter::once(self.window_name())
            .chain(
                self.others
                    .iter()
                    .rev()
                    .map(|w| w.name.clone().unwrap_or_else(|| file.to_owned())),
            )
            .collect()
    }

    /// The window `target` names: `None` the current one, else its place
    /// among the others. Names are matched front to back ignoring case,
    /// then window UUIDs, as Claris documents Select Window's lookup; 112
    /// when no window matches.
    fn window_target(&self, target: &WindowTarget) -> HostResult<Option<usize>> {
        let WindowTarget::Named(name) = target else {
            return Ok(None);
        };
        let wanted = name.to_lowercase();
        let file = self.file_stem();
        let named = |n: &str| n.to_lowercase() == wanted;
        if named(self.window_name.as_deref().unwrap_or(file)) {
            return Ok(None);
        }
        if let Some(index) = self
            .others
            .iter()
            .rposition(|w| named(w.name.as_deref().unwrap_or(file)))
        {
            return Ok(Some(index));
        }
        if named(&self.window_uuid_of(self.window_serial)) {
            return Ok(None);
        }
        self.others
            .iter()
            .rposition(|w| named(&self.window_uuid_of(w.serial)))
            .map(Some)
            .ok_or(ErrorCode::WINDOW_MISSING.into())
    }

    /// Windows cannot change while a transaction is open: a record a
    /// step commits in another window is not part of the transaction in
    /// FileMaker (script-runtime.md 8.5), and this session keeps one
    /// transaction for all its windows, so a revert would take it back.
    /// 3 until windows keep transactions of their own.
    fn windows_may_change(&self) -> HostResult {
        if self.transaction.is_some() {
            info!(
                "{:?}: a window step refused: a transaction is open",
                self.hosted.name
            );
            return Err(HostError::Unsupported);
        }
        Ok(())
    }

    /// What the current window holds: its found set, sort and Find state,
    /// and its name.
    fn current_window_data_bytes(&self) -> usize {
        window_data_bytes(self.window.as_ref(), [&self.requests, &self.last_find])
            .saturating_add(self.window_name.as_ref().map_or(0, String::capacity))
    }

    /// Data already parked, excluding the window becoming current.
    fn parked_window_data_bytes(&self, selected: Option<usize>) -> usize {
        self.others
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != selected)
            .fold(0usize, |total, (_, window)| {
                total
                    .saturating_add(window_data_bytes(
                        window.window.as_ref(),
                        [&window.requests, &window.last_find],
                    ))
                    .saturating_add(window.name.as_ref().map_or(0, String::capacity))
            })
    }

    /// Prepare the exact next window before leaving the opener. Count the
    /// capacities of the allocations we will install, and do no fallible
    /// navigation after the opener's record is committed.
    fn open_window(
        &mut self,
        name: Option<&str>,
        copy_requests: bool,
        prepare: impl FnOnce(&Self) -> HostResult<Option<Window>>,
    ) -> HostResult {
        self.windows_may_change()?;
        let budget_error = ErrorCode(2);
        if self.others.len() + 2 > MAX_WINDOWS {
            return Err(budget_error.into());
        }
        let available = MAX_WINDOW_DATA_BYTES
            .checked_sub(
                self.parked_window_data_bytes(None)
                    .saturating_add(self.current_window_data_bytes()),
            )
            .ok_or(budget_error)?;
        let name = match name.filter(|name| !name.is_empty()) {
            Some(name) if name.len() <= available => name.to_owned(),
            Some(_) => return Err(budget_error.into()),
            None => self.default_window_name(available)?,
        };
        let window = prepare(self)?;
        let requests = if copy_requests {
            self.requests.clone()
        } else {
            Vec::new()
        };
        let last_find = self.last_find.clone();
        let needed = window_data_bytes(window.as_ref(), [&requests, &last_find])
            .saturating_add(name.capacity());
        if needed > available {
            return Err(budget_error.into());
        }
        self.leave()?;
        self.windows_opened += 1;
        let copy = Parked {
            name: Some(name),
            serial: self.windows_opened,
            window,
            requests,
            last_find,
            request_count: self.request_count,
            focus: None,
            request_open: false,
        };
        let previous = self.park();
        self.others.push(previous);
        self.unpark(copy);
        Ok(())
    }

    /// Choose the default suffix by borrowing names. A renamed opener can
    /// have a large title, so only allocate the selected name once it fits.
    fn default_window_name(&self, available: usize) -> HostResult<String> {
        let file = self.file_stem();
        let base = self.window_name.as_deref().unwrap_or(file);
        for number in 2..=MAX_WINDOWS {
            let suffix = format!(" - {number}");
            let len = base.len().saturating_add(suffix.len());
            if len > available {
                break;
            }
            let taken = self.others.iter().any(|window| {
                window.name.as_deref().unwrap_or(file).strip_prefix(base) == Some(suffix.as_str())
            });
            if !taken {
                let mut name = String::with_capacity(len);
                name.push_str(base);
                name.push_str(&suffix);
                return Ok(name);
            }
        }
        Err(ErrorCode(2).into())
    }

    /// The current window's found set without the records that are gone
    /// (deleted while another window was current), its record kept when
    /// it still exists.
    fn prune_found_set(&mut self) {
        let Some(table) = self.window.as_ref().map(|w| w.table) else {
            return;
        };
        let existing: BTreeSet<u64> = self.all_records(table).into_iter().collect();
        let Some(window) = self.window.as_mut() else {
            return;
        };
        if window.found.iter().all(|id| existing.contains(id)) {
            return;
        }
        // In Find mode `current` is the active request; the record to come
        // back to is `browse_current`.
        let place = if window.mode == Mode::Find {
            window.browse_current
        } else {
            window.current
        };
        let record = window.found.get(place).copied();
        if record.is_some_and(|id| !existing.contains(&id)) {
            window.portal = None;
        }
        window.found.retain(|id| existing.contains(id));
        let place = record
            .and_then(|id| window.found.iter().position(|f| *f == id))
            .unwrap_or_else(|| place.min(window.found.len().saturating_sub(1)));
        if window.mode == Mode::Find {
            window.browse_current = place;
        } else {
            window.current = place;
        }
    }

    /// The index of the layout `layout` names, `None` for the original
    /// layout; 105 for one that is missing or shows no table.
    fn layout_index(&self, layout: &LayoutTarget) -> HostResult<Option<usize>> {
        let layouts = &self.schema.layouts;
        let index = match layout {
            LayoutTarget::Original => return Ok(None),
            LayoutTarget::Key(id) => layouts.iter().position(|l| l.id == *id),
            LayoutTarget::Name(name) => {
                layouts.iter().position(|l| l.name == *name).or_else(|| {
                    let name = name.to_lowercase();
                    layouts.iter().position(|l| l.name.to_lowercase() == name)
                })
            }
            LayoutTarget::Number(n) => usize::try_from(*n - 1).ok().filter(|i| *i < layouts.len()),
        }
        .filter(|i| layouts[*i].occurrence.is_some())
        .ok_or(ErrorCode::LAYOUT_MISSING)?;
        Ok(Some(index))
    }

    /// The current window, taken out with what is its own.
    fn park(&mut self) -> Parked {
        Parked {
            name: self.window_name.take(),
            serial: self.window_serial,
            window: self.window.take(),
            requests: std::mem::take(&mut self.requests),
            last_find: std::mem::take(&mut self.last_find),
            request_count: std::mem::take(&mut self.request_count),
            focus: self.focus.take(),
            request_open: std::mem::take(&mut self.request_open),
        }
    }

    /// Make `window` the current one.
    fn unpark(&mut self, window: Parked) {
        self.window_name = window.name;
        self.window_serial = window.serial;
        self.window = window.window;
        self.requests = window.requests;
        self.last_find = window.last_find;
        self.request_count = window.request_count;
        self.focus = window.focus;
        self.request_open = window.request_open;
    }

    /// Resume a parked window against the records as they are now.
    fn resume_window(&mut self, window: Parked) {
        self.unpark(window);
        self.prune_found_set();
        let _ = self.revalidate_portal();
    }
}

/// A session's window count and memory budget for copies of window state.
/// The active window may grow as in a session
/// with one window; it must fit the budget before it is parked or copied.
const MAX_WINDOWS: usize = 256;
const MAX_WINDOW_DATA_BYTES: usize = 128 << 20;

/// The server's windows (script-runtime.md 13.25, s35-windows): each has
/// its own layout, found set, record, mode, Find requests and portal row;
/// a step works on the current one. The record a step opened (and a
/// transaction) belong to the session: a window that stops being current
/// commits it first, as New Window and Close Window commit
/// (OpenMaker's choice for Select Window, which FileMaker Server's runs
/// do not show). Nothing is drawn, so bounds are not kept: every window
/// answers 640 x 480 at 0, 0.
impl Windows for ServerHost {
    /// New Window (122): a window showing what the current one shows, its
    /// layout, found set, record and mode, named as given, else after the
    /// current one with " - 2" (" - 3", ... when taken); it becomes
    /// current, goes to the layout given and starts with no portal row.
    fn new_window(&mut self, window: &NewWindow) -> HostResult {
        self.open_window(window.name.as_deref(), true, |host| {
            let Some(layout) = window.layout else {
                return Ok(host.window.as_ref().map(|old| Window {
                    portal: None,
                    ..old.clone()
                }));
            };
            let index = host
                .layout_index(&LayoutTarget::Key(layout))?
                .ok_or(ErrorCode::LAYOUT_MISSING)?;
            let mut next = host
                .empty_window_on(index)
                .ok_or(ErrorCode::LAYOUT_MISSING)?;
            if let Some(old) = &host.window {
                next.mode = old.mode;
                if next.table == old.table {
                    next.found = old.found.clone();
                    next.current = old.current;
                    next.sort = old.sort.clone();
                    return Ok(Some(next));
                }
            }
            next.found = host.all_records(next.table);
            next.found.shrink_to_fit();
            Ok(Some(next))
        })
    }

    /// Select Window (123): the window named becomes current (112 when no
    /// window has the name).
    fn select_window(&mut self, target: &WindowTarget, _current_file_only: bool) -> HostResult {
        let Some(index) = self.window_target(target)? else {
            return Ok(());
        };
        self.windows_may_change()?;
        let bytes = self
            .parked_window_data_bytes(Some(index))
            .saturating_add(self.current_window_data_bytes());
        if bytes > MAX_WINDOW_DATA_BYTES {
            return Err(ErrorCode(2).into());
        }
        self.leave()?;
        let selected = self.others.remove(index);
        let previous = self.park();
        self.others.push(previous);
        self.resume_window(selected);
        Ok(())
    }

    /// Close Window (121): the window's record is committed and the
    /// window closed. Closing the current one makes the window current
    /// before it current; closing the session's last window is 13 and
    /// stops the script, as on FileMaker Server.
    fn close_window(&mut self, target: &WindowTarget, _current_file_only: bool) -> HostResult {
        let target = self.window_target(target)?;
        self.windows_may_change()?;
        match target {
            Some(index) => {
                self.others.remove(index);
                Ok(())
            }
            None => {
                self.leave()?;
                let Some(previous) = self.others.pop() else {
                    // 13 on FileMaker Server, and the script stops
                    // ([`Self::abort_requested`]).
                    self.window = None;
                    self.windows_closed = true;
                    return Err(ErrorCode(13).into());
                };
                self.resume_window(previous);
                Ok(())
            }
        }
    }

    /// Set Window Title (124).
    fn set_window_title(
        &mut self,
        target: &WindowTarget,
        title: &str,
        _current_file_only: bool,
    ) -> HostResult {
        let target = self.window_target(target)?;
        // A name is held as long as its window: it counts in the windows'
        // budget (2 past it, the name unchanged).
        let old = match target {
            None => self.window_name.as_ref(),
            Some(index) => self.others[index].name.as_ref(),
        }
        .map_or(0, String::capacity);
        let bytes = self
            .parked_window_data_bytes(None)
            .saturating_add(self.current_window_data_bytes())
            .saturating_sub(old)
            .saturating_add(title.len());
        if bytes > MAX_WINDOW_DATA_BYTES {
            return Err(ErrorCode(2).into());
        }
        match target {
            None => self.window_name = Some(title.to_owned()),
            Some(index) => self.others[index].name = Some(title.to_owned()),
        }
        Ok(())
    }

    /// Nothing is drawn on the server.
    fn refresh_window(&mut self, _flush_joins: bool, _flush_external: bool) -> HostResult {
        Ok(())
    }

    /// View As (30): no window is drawn on the server, so the step does
    /// nothing (FileMaker Server runs it, script-step-compat.csv).
    fn view_as(&mut self, _choice: u16) -> HostResult {
        Ok(())
    }

    /// Show/Hide Toolbars (29) does nothing on the server, which draws no
    /// toolbar; the other bars stay unsupported.
    fn show_hide(&mut self, what: Bar, _visibility: Visibility, _lock: bool) -> HostResult {
        match what {
            Bar::Toolbars { .. } => Ok(()),
            _ => Err(HostError::Unsupported),
        }
    }
}

/// A session dropped without [`ServerHost::close`] (its thread unwinds from
/// a panic) still gives up its locks: nothing of it was committed, and
/// other users must not find its records held until the server restarts.
/// Its temporary folder goes too, with the files its steps wrote there.
impl Drop for ServerHost {
    fn drop(&mut self) {
        self.release_locks();
        self.data_files.close_all();
        self.remove_temporary_folder();
    }
}

impl Dialogs for ServerHost {}
impl Files for ServerHost {
    fn import_records(&mut self, call: &om_scripts::runtime::TransferCall<'_>) -> HostResult {
        self.import_step(call)
    }

    // A method here with an effect outside the session and the file engine
    // calls `refuse_outside_effect` first.

    fn export_records(&mut self, call: &om_scripts::runtime::TransferCall<'_>) -> HostResult {
        self.refuse_outside_effect()?;
        self.export_step(call)
    }

    // The data file steps, beneath the Documents and temporary folders
    // ([`files`]).

    fn file_exists(&mut self, paths: &[String]) -> HostResult<bool> {
        Ok(self.data_file_exists(paths))
    }

    fn file_size(&mut self, paths: &[String]) -> HostResult<i64> {
        Ok(self.data_file_size(paths)?)
    }

    fn create_data_file(&mut self, paths: &[String], create_folders: bool) -> HostResult {
        self.refuse_outside_effect()?;
        Ok(self.create_data_file_at(paths, create_folders)?)
    }

    fn open_data_file(&mut self, paths: &[String]) -> HostResult<i64> {
        Ok(self.open_data_file_at(paths)?)
    }

    fn write_data_file(
        &mut self,
        id: i64,
        data: &Value,
        encoding: om_scripts::runtime::Encoding,
        line_feed: bool,
    ) -> HostResult {
        self.refuse_outside_effect()?;
        Ok(self.write_data_file_at(id, data, encoding, line_feed)?)
    }

    fn read_data_file(
        &mut self,
        id: i64,
        amount: Option<i64>,
        encoding: om_scripts::runtime::Encoding,
    ) -> HostResult<Value> {
        Ok(self.data_files.read(id, amount, encoding)?)
    }

    fn data_file_position(&mut self, id: i64) -> HostResult<i64> {
        Ok(self.data_files.position(id)?)
    }

    fn set_data_file_position(&mut self, id: i64, position: i64) -> HostResult {
        Ok(self.data_files.set_position(id, position)?)
    }

    fn close_data_file(&mut self, id: i64) -> HostResult {
        Ok(self.data_files.close(id)?)
    }

    fn delete_file(&mut self, paths: &[String]) -> HostResult {
        self.refuse_outside_effect()?;
        Ok(self.delete_data_file(paths)?)
    }

    fn rename_file(&mut self, paths: &[String], new_name: &str) -> HostResult {
        self.refuse_outside_effect()?;
        Ok(self.rename_data_file(paths, new_name)?)
    }
}
/// Both make a request outside the session: each calls
/// `refuse_outside_effect` first.
impl Network for ServerHost {
    fn fetch_url(
        &mut self,
        request: &om_scripts::runtime::UrlRequest,
    ) -> HostResult<om_scripts::runtime::UrlResponse> {
        self.refuse_outside_effect()?;
        self.fetch_url_step(request)
    }

    fn send_mail(&mut self, mail: &om_scripts::runtime::Mail) -> HostResult {
        self.refuse_outside_effect()?;
        self.send_mail_step(mail)
    }
}
/// FileMaker's error 310, "Cannot modify items because another user is
/// modifying them": Reset Account Password's code when the account catalog
/// is locked (script-runtime.md 2.3, its 8003).
const ACCOUNTS_IN_USE: i32 = 310;

/// The attention code of a catalog change (`kDBAttnCatalog`,
/// schema-path.md 9).
const ATTENTION_CATALOG: u32 = 2;

/// `text` cut to at most `units` UTF-16 code units, as Change Password cuts
/// its passwords (local-files.md 2.4); a character that would be split
/// goes whole.
fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut counted = 0;
    for (at, c) in text.char_indices() {
        counted += c.len_utf16();
        if counted > units {
            return &text[..at];
        }
    }
    text
}

impl ServerHost {
    /// Submit the account edit `edit` makes for the session's stamp, with
    /// the passwords it was given beside it, while the session holds the
    /// write lock FileMaker Pro's Manage Security takes on the account
    /// catalog `[23, 1]` (local-files.md 2.4), so that a client saving
    /// accounts and a script do not change them at once: 310 while another
    /// user holds it (FileMaker's code for Reset Account Password, inferred
    /// for the other account steps). The edit's reply, once the lock is
    /// released and, when the edit wrote, the other clients are told the
    /// catalog changed, as a client's commit tells them: the release
    /// carries the two notices ([`ReleaseScriptLock`]), the edit none. A
    /// file the server hosts read-only changes nothing: 6, "File is
    /// read-only", as the steps that would change a record answer there
    /// (inferred for the account steps: FileMaker Server's answer is
    /// unmeasured).
    fn edit_accounts(
        &self,
        step: &str,
        edit: impl FnOnce(AccountStamp) -> (Operation, Credentials),
    ) -> HostResult<Reply> {
        if self.shared.engine.read_only(&self.hosted).is_some() {
            info!(
                "{:?}: {step} changed nothing: the file is hosted read-only",
                self.hosted.name
            );
            return Err(ErrorCode::FILE_READ_ONLY.into());
        }
        // Nothing read as missing for the step reaches an account
        // (`ServerHost::read`).
        self.refuse_after_failed_read()?;
        let catalog = vec![vec![23], vec![1]];
        // What the release tells the other clients once the edit wrote,
        // and the edit itself, made before the catalog is locked so that
        // the lock is held for the edit alone: another account step that
        // asks for it meanwhile is refused with 310.
        let mut changed = vec![
            writes::Change {
                path: catalog.clone(),
                code: ATTENTION_CATALOG,
            },
            writes::Change {
                path: vec![vec![23], vec![1], vec![1]],
                code: ATTENTION_CATALOG,
            },
        ];
        // `Get ( UserName )` of a server script is its account's name.
        let stamp = AccountStamp {
            user: self.account.clone(),
            account: self.account.clone(),
        };
        let (operation, credentials) = edit(stamp);
        self.lock_path(catalog.clone()).map_err(|conflict| {
            info!(
                "{:?}: {step} refused: the accounts are in use by {}",
                self.hosted.name, conflict.users
            );
            HostError::Error(ErrorCode(ACCOUNTS_IN_USE))
        })?;
        let reply = self
            .shared
            .engine
            .submit_with(&self.hosted, operation, credentials)
            .reply;
        let changes = if wrote(&reply) {
            std::mem::take(&mut changed)
        } else {
            Vec::new()
        };
        self.unlock_path(catalog, changes);
        Ok(reply)
    }
}

/// Whether an account edit's reply says it changed the account catalog:
/// what the other clients are told of ([`ServerHost::edit_accounts`]).
fn wrote(reply: &Reply) -> bool {
    matches!(
        reply,
        Reply::ChangePassword(Ok(()))
            | Reply::ResetPassword(Ok(()))
            | Reply::EnableAccount(Ok(true))
            | Reply::DeleteAccount(Ok(()))
    )
}

impl Accounts for ServerHost {
    /// Change Password (83), as FileMaker's `DoChangePassword` runs it
    /// (local-files.md 2.4): the password of the account the session
    /// logged in with, found by its record key so that a rename since
    /// cannot redirect it, both passwords cut to 100 UTF-16 code units,
    /// and 3 for [Guest] or an account of another kind. Then
    /// [`Operation::ChangePassword`] sets it with `SetPassword`'s errors
    /// (212 a wrong old password, 206 a set that does not allow it, 208
    /// shorter than the set's minimum, 209 the same password, 210 an
    /// inactive account), skipping the set's checks for a step with full
    /// access, and saves it before the step ends. With its dialog the step
    /// is refused with 3: FileMaker Server's handling of that dialog is not
    /// measured.
    fn change_password(&mut self, old: &str, new: &str, with_dialog: bool) -> HostResult {
        if with_dialog {
            return Err(HostError::Unsupported);
        }
        let Some(key) = self.account_key.clone() else {
            return Err(HostError::Unsupported);
        };
        // The file's accounts as the engine holds them now (the derived
        // state of a reading taken for it). An account that was read but
        // does not decode is not one, as before (3); a security catalog that
        // could not be read is a read that failed, which ends the run
        // ([`Self::read`]), the step refused meanwhile as before.
        let is_file_account = self
            .read_accounts(|read| {
                let accounts = read.derived.accounts().as_ref().map_err(ReadError::clone)?;
                Ok(accounts.iter().any(|a| {
                    a.key == key && a.kind == Some(crate::accounts::AccountKind::FileMakerFile)
                }))
            })
            .unwrap_or(false);
        if key == [1] || !is_file_account {
            return Err(HostError::Unsupported);
        }
        let (old, new) = (utf16_prefix(old, 100), utf16_prefix(new, 100));
        let manager = self.privileged();
        let reply = self.edit_accounts("Change Password", |stamp| {
            let change = ChangePassword {
                account: crate::hosting::AccountRef::Key(key),
                manager,
                stamp: Some(stamp),
            };
            let passwords = Credentials::Change {
                old: Password::new(old),
                new: Password::new(new),
            };
            (Operation::ChangePassword(change), passwords)
        })?;
        match reply {
            Reply::ChangePassword(Ok(())) => Ok(()),
            Reply::ChangePassword(Err(e)) => {
                match &e {
                    crate::hosting::PasswordChangeError::Unwritten(reason) => warn!(
                        "{:?}: Change Password changed nothing: {reason}",
                        self.hosted.name
                    ),
                    crate::hosting::PasswordChangeError::OutcomeUnknown(reason) => warn!(
                        "{:?}: Change Password may or may not have changed the password: \
                         {reason}",
                        self.hosted.name
                    ),
                    _ => {}
                }
                Err(ErrorCode(e.code().unwrap_or(ErrorCode::UNAVAILABLE.0)).into())
            }
            other => Err(self.unexpected_reply("Change Password", &other)),
        }
    }

    /// Reset Account Password (136): only a session with full access
    /// privileges (9), as FileMaker's `DoResetAccount`;
    /// [`Operation::ResetPassword`] writes it. With "Expire password" it is
    /// refused (3) before anything changes: the account could then sign in
    /// to a hosted file only with a new password, which this server does
    /// not take at login yet
    /// ([#248](https://github.com/OpenMaker-Dev/openmaker/issues/248)).
    fn reset_account_password(&mut self, name: &str, password: &str, expire: bool) -> HostResult {
        self.require_full_access()?;
        if expire {
            info!(
                "{:?}: Reset Account Password with Expire password is not supported yet",
                self.hosted.name
            );
            return Err(HostError::Unsupported);
        }
        let reply = self.edit_accounts("Reset Account Password", |stamp| {
            let reset = ResetPassword {
                account: name.to_owned(),
                expire: false,
                stamp: Some(stamp),
            };
            let new = Password::new(password);
            (Operation::ResetPassword(reset), Credentials::Reset { new })
        })?;
        match reply {
            Reply::ResetPassword(result) => {
                result.map_err(|e| self.account_edit_error("Reset Account Password", &e))
            }
            other => Err(self.unexpected_reply("Reset Account Password", &other)),
        }
    }

    /// Delete Account (135): only a session with full access privileges
    /// (9), as FileMaker's `DoDeleteAccount`; [`Operation::DeleteAccount`]
    /// removes it.
    fn delete_account(&mut self, name: &str) -> HostResult {
        self.require_full_access()?;
        let reply = self.edit_accounts("Delete Account", |stamp| {
            let delete = DeleteAccount {
                account: name.to_owned(),
                stamp: Some(stamp),
            };
            (Operation::DeleteAccount(delete), Credentials::None)
        })?;
        match reply {
            Reply::DeleteAccount(result) => {
                result.map_err(|e| self.account_edit_error("Delete Account", &e))
            }
            other => Err(self.unexpected_reply("Delete Account", &other)),
        }
    }

    /// Enable Account (137): only a session with full access privileges
    /// (9), as FileMaker's `DoEnableAccount`; [`Operation::EnableAccount`]
    /// writes it.
    fn enable_account(&mut self, name: &str, active: bool) -> HostResult {
        self.require_full_access()?;
        let reply = self.edit_accounts("Enable Account", |stamp| {
            let enable = EnableAccount {
                account: name.to_owned(),
                active,
                stamp: Some(stamp),
            };
            (Operation::EnableAccount(enable), Credentials::None)
        })?;
        match reply {
            Reply::EnableAccount(result) => result
                .map(|_| ())
                .map_err(|e| self.account_edit_error("Enable Account", &e)),
            other => Err(self.unexpected_reply("Enable Account", &other)),
        }
    }
}

impl ServerHost {
    /// The step error for Reset Account Password's or Enable Account's
    /// `e`: its FileMaker code, or 3 for an account or file that could not
    /// be written or whose save could not be confirmed, each logged as what
    /// it is.
    fn account_edit_error(&self, step: &str, e: &crate::hosting::AccountEditError) -> HostError {
        match e {
            crate::hosting::AccountEditError::Unwritten(reason) => {
                warn!("{:?}: {step} changed nothing: {reason}", self.hosted.name)
            }
            crate::hosting::AccountEditError::OutcomeUnknown(reason) => warn!(
                "{:?}: {step} may or may not have changed the account: {reason}",
                self.hosted.name
            ),
            _ => {}
        }
        ErrorCode(e.code().unwrap_or(ErrorCode::UNAVAILABLE.0)).into()
    }

    /// The step error for an engine's reply of another operation's shape:
    /// a mistake, 3 and logged.
    fn unexpected_reply(&self, step: &str, reply: &Reply) -> HostError {
        warn!(
            "{:?}: {step} changed nothing: the engine answered {reply:?}",
            self.hosted.name
        );
        ErrorCode::UNAVAILABLE.into()
    }
}
impl Platform for ServerHost {}
