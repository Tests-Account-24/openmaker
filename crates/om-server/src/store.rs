//! A hosted file's contents while it is hosted: its whole key tree in memory,
//! the source of every download and query and the target of every write
//! (spec `docs/re/write-path.md` 5).
//!
//! Record writes keep the table's bookkeeping current as FileMaker Server
//! does: the record-id list `[T, 0d]`, the last issued record id `[T, 00]`,
//! and every value and word index `[T, 01, F, ...]`, whose keys are computed
//! from the stored values with `om-collate`, cut as FileMaker cuts them
//! (query-program.md 7.1). Schema writes (`docs/re/
//! schema-path.md`) store what the client uploads and re-read the schema;
//! op73 then does the field work the client listed and recomputes the
//! stored calculations the change made stale ([`crate::recalc`]).
//!
//! The tree only takes what the file can hold (`om_hbam::writer`'s limits),
//! checked against the tree as it is: a write that would go beneath a node
//! holding a value (making a list of the value) or leave a key or path the
//! file cannot hold is refused before it changes anything, with the refusal
//! its operation reports, and a commit with such a write is taken back
//! whole. After a failed save only field indexes are ever taken out
//! ([`Store::drop_unwritable_indexes`]); a file that loads with content
//! beyond the limits is served read-only.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use log::{error, info, warn};
use om_calc::Locale;
use om_collate::DateOrder;
use om_data::containers::{self, MemberInfo};
use om_data::rules::recalc::{ContainerResult, Recalculation};
use om_data::rules::RecordEnvironment;
use om_hbam::slot::{be_uint, uint_segment};
use om_hbam::writer::{holds_value, put_refusals, unwritable_in_tree, Unwritable};
use om_hbam::{serial, Catalog, DataType, HbamFile, KeyTree, OwnedNode, RidList};
use om_query::keys::TextKeys;

use crate::anchored::{FileAt, FileId, Folder};
use crate::derived::{self, cell_text, counts_key, Counts, Derived, Marks};
use crate::engine::{OnDisk, Source, TreeView, Version, Waiting};
use crate::filelock::FileLock;
use crate::library::{self, BinaryData, Stored, LIBRARY};
use crate::modcount;
use crate::recalc::{self, TableBasis};

/// Keys under a base table `T` (query-program.md 7.1, write-path.md 5).
pub(crate) mod keys {
    pub const LAST_RECORD_ID: u8 = 0x00;
    pub const INDEXES: u8 = 0x01;
    pub const FIELDS: u8 = 0x03;
    pub const RECORDS: u8 = 0x05;
    /// A table's global values `[T, 08, F]` (calc-values.md, "Global
    /// values").
    pub const GLOBALS: u8 = 0x08;
    pub const RECORD_IDS: u8 = 0x0d;
    /// Under `[T, 03]`: the field definitions, then a field's next serial.
    pub const FIELD_DEFINITIONS: u8 = 0x05;
    pub const SERIAL_VALUE: u8 = 0x0c;
    /// Under `[T, 01, F]`: the value and word indexes and their counts.
    pub const VALUE_INDEX: u8 = 0x00;
    pub const WORD_INDEX: u8 = 0x01;
    pub const VALUE_COUNTS: u8 = 0x10;
    pub const WORD_COUNTS: u8 = 0x11;
    /// Under `[T, 03]`: the field catalog's index; under that, the deferred
    /// field work (schema-path.md 7.2).
    pub const FIELD_CATALOG_INDEX: u8 = 0x01;
    pub const DEFERRED: u8 = 0xfd;
}

/// Deferred field work bits (schema-path.md 7.2).
mod deferred {
    /// The field was deleted, or its storage changed: drop its values.
    pub const DELETE: u32 = 0x1;
    /// The old field was global: the work applies to the table's global
    /// value instead of its records.
    pub const GLOBAL: u32 = 0x2;
    /// The repetition count was reduced: delete the repetitions above it
    /// (with `0x8` on a container, releasing them).
    pub const FEWER: u32 = 0x4;
    /// The old field was a container: release its library members. Without
    /// `0x1` or `0x4` it is a type change from container, which deletes
    /// every repetition (schema-path.md 7.2.1).
    pub const CONTAINER: u32 = 0x8;
    /// (Re)build the field's indexes.
    pub const BUILD_INDEX: u32 = 0x10;
    /// The data type, storage or repetitions changed.
    pub const CONVERT: u32 = 0x40;
    /// Delete the field's indexes.
    pub const DROP_INDEX: u32 = 0x20;
    /// A normal field changed to date: rewrite each stored value as a date
    /// (schema-path.md 7.2.1).
    pub const TO_DATE: u32 = 0x400;
    /// A normal field changed to timestamp: rewrite each stored value as a
    /// timestamp (7.2.1).
    pub const TO_TIMESTAMP: u32 = 0x800;
    pub const KNOWN: u32 = 0x1fff;
    pub const REMOVES_VALUES: u32 = DELETE | FEWER | CONTAINER;
    // `0x40` alone changes no value of the field's own; its dependents are
    // recalculated ([`crate::recalc`]). `0x1000` (fewer repetitions) does
    // nothing by itself.
}

/// Field option bits of the definition's `mOptionSet` (schema-path.md 5.5).
const VALUE_INDEX_OPTION: u32 = 0x8000_0000;
const WORD_INDEX_OPTION: u32 = 0x2000_0000;

/// `node` as a key tree [`om_hbam::Node`] borrowing its keys and values:
/// what decoders that read a `Node` take (`Script::decode`, the security
/// catalog's). It takes a place for each node and nothing for keys or
/// values, so less than `node`'s own size (`authoring::memory`).
/// Recursive: a definition read from a request, or from the file, is at
/// most 17 keys deep (`om_hbam::slot::MAX_DEPTH`).
pub(crate) fn view(node: &OwnedNode) -> om_hbam::Node<'_> {
    om_hbam::Node {
        segment: om_hbam::KeySegment(&node.segment),
        value: node.value.as_deref(),
        push: node.push,
        children: node.children.iter().map(view).collect(),
    }
}

/// A hosted file's key tree and schema.
pub struct Store {
    root: OwnedNode,
    /// The version of the tree: how many times the store was taken for
    /// writing (`engine::View::version`).
    version: Version,
    /// The state readers need besides the tree: the decoded catalog, the
    /// locale and date order, the file's name and whether it is served to a
    /// desktop ([`Derived`]): computed when the file is loaded, and the
    /// catalog again after each change of the schema
    /// ([`Store::reread_catalog`]).
    derived: Arc<Derived>,
    /// The file's name, as calculations see it (`Get ( FileName )`).
    name: String,
    /// The bases of the stored calculations of the version the tree holds
    /// ([`Bases`]): state of its own, not derived from the tree, changed by
    /// the writes that change it ([`Store::set_basis_in`]) and put back by
    /// a roll-back.
    bases: Arc<Bases>,
    /// The change number (hbam-writer.md 5.1) the next save starts from:
    /// the loaded page 0's, then the one each save left in its page 0. The
    /// rest of the page is the loaded one, in derived state
    /// ([`Derived::page_zero`]).
    change_number: u64,
    /// The change number the save that wrote the file on disk started from;
    /// `None` before the first save. An export of the version that save
    /// wrote starts from it, so that it is that file byte for byte
    /// ([`Store::export_source`]).
    saved_from: Option<u64>,
    /// The file loaded with content the writer cannot write back: hosted
    /// read-only, and exported as the bytes it was loaded from.
    unwritable: bool,
    /// Whether the tree has changes the file on disk lacks.
    dirty: bool,
    /// How many saves wrote the file since it was loaded
    /// ([`Store::saves`]).
    saves: u64,
    /// A test makes every commit's save fail, as storage refusing it would,
    /// while other saves work ([`crate::ServerHandle::failing_commit_saves`]).
    /// Only in debug builds.
    #[cfg(debug_assertions)]
    pub(crate) fail_commit_saves: bool,
    /// A test makes every save fail at one step ([`SaveFault`],
    /// [`crate::ServerHandle::failing_saves`]). Only in debug builds.
    #[cfg(debug_assertions)]
    pub(crate) save_fault: Option<SaveFault>,
    /// Every field index a save that failed took out
    /// ([`Store::drop_unwritable_indexes`]), as (table, field), in order: a
    /// test's check of a roll-back is told which marks may go
    /// (`engine::checking`). Only in debug builds.
    #[cfg(debug_assertions)]
    dropped_indexes: Vec<(Vec<u8>, Vec<u8>)>,
    /// Why the file takes no more changes: a save renamed its new copy over
    /// the file and could not flush the folder, so whether the file on disk
    /// keeps the change is unknown ([`SaveError::Unknown`]). Every later
    /// save is refused; hosting the file again clears it.
    unknown: Option<String>,
    /// Counts the changes of what the derived state reads (a write the
    /// derived state reads, op73's field work, a roll-back): the
    /// verified-index marks and kept counts (`engine::records`) and the accounts
    /// ([`Store::follow_accounts`]) read before a change are stale after
    /// it.
    generation: u64,
    /// The schema generation the derived state's accounts were decoded at
    /// ([`Store::follow_accounts`]).
    accounts_at: u64,
    /// What reads left waiting for a write ([`Waiting`]): the member ids
    /// and modification counts GenerateMemberKey issued per catalog while
    /// the tree was shared for reading, until
    /// [`Store::take_issued_member_keys`] takes them to be written into the
    /// catalogs (schema-path.md 3.4), and the indexes (table, field, kind)
    /// queries built on demand, until [`Store::take_indexes_on_demand`]
    /// takes them to be stored.
    waiting: Waiting,
    /// The lock this process holds on the file ([`crate::filelock`]), for
    /// a file hosted privately for a local client; each save moves it to
    /// the file it writes.
    lock: Option<FileLock>,
    /// The device and inode of the file on disk the store was read from or
    /// last saved as, where it has them ([`Store::set_file`]): a save
    /// without a lock writes only where the path still leads to it (#468).
    file: Option<FileId>,
    /// Why the file may not be written, if it may not: saves fail, their
    /// changes stay in memory ([`Store::set_read_only`]). Set once, the
    /// first cause, and shared with the hosting, which reads it without the
    /// store's lock ([`Store::read_only_published`]).
    read_only: Arc<std::sync::OnceLock<ReadOnlyCause>>,
}

/// Why a hosted file may not be written ([`Store::set_read_only`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnlyCause {
    /// The desktop's host opened it so: it may not be written there, it
    /// has other names, it cannot be locked, or something is at its save's
    /// copy name (`crate::local::ReadOnly`).
    Opened,
    /// It holds content the writer cannot write back.
    Unwritable,
    /// Its deferred field work cannot be done, or could not be saved, and
    /// is kept (`Store::recover`, op73).
    DeferredWork,
    /// The server's user may not write it, or its file system is
    /// read-only ([`save_refused`]): a save, which renames a new copy over
    /// it, would replace it all the same.
    NotWritable,
    /// The folder that holds it does not allow the new copy a save writes
    /// beside it ([`save_refused`]).
    FolderNotWritable,
    /// Whether a save may write it could not be checked: a question of its
    /// permissions could not be asked, or the entry at its name is not the
    /// file loaded ([`save_refused`]; the log says which). Held read-only
    /// all the same: nothing is written where it may be forbidden.
    Unchecked,
    /// The store engine hosts it, which takes no changes yet
    /// (docs/server-storage.md 5, 11).
    StoreEngine,
}

impl ReadOnlyCause {
    /// Why a file is held read-only for this cause, as the server's log,
    /// its alerts and the Admin Console say it.
    pub fn why(self) -> &'static str {
        match self {
            ReadOnlyCause::Opened => "it was opened read-only",
            ReadOnlyCause::Unwritable => "it holds content OpenMaker cannot write back",
            ReadOnlyCause::DeferredWork => {
                "its deferred field work cannot be done or could not be saved"
            }
            ReadOnlyCause::NotWritable => {
                "the server's user may not write the file, or its file system is read-only"
            }
            ReadOnlyCause::FolderNotWritable => {
                "its folder does not allow the new copy a save writes beside it"
            }
            ReadOnlyCause::Unchecked => {
                "whether a save may write it could not be checked (the server's log says why)"
            }
            ReadOnlyCause::StoreEngine => "the store engine hosts it, which takes no changes yet",
        }
    }
}

/// Deferred field work that cannot be done (an unknown work bit or field
/// key, a value removal or conversion whose old type is unknown, a work
/// list that is not a list), with why. Decided from what the version holds,
/// its tree and its bases, before anything changes, so every server that
/// applies the same operation decides alike. The work is kept, and the
/// engine holds the file read-only for it (`ReadOnlyCause::DeferredWork`)
/// as the operation's outcome (`engine::Outcome::holds_read_only`); the
/// store sets nothing of its hold itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkKept(pub &'static str);

/// Why op73's field work was not done ([`Store::update_table`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotUpdated {
    /// The file is hosted read-only: nothing is tried.
    ReadOnly,
    /// The work cannot be done, and is kept ([`WorkKept`]).
    Kept(WorkKept),
}

impl NotUpdated {
    /// Why, as op73's reply says it.
    pub fn why(self) -> &'static str {
        match self {
            NotUpdated::ReadOnly => "the file is hosted read-only",
            NotUpdated::Kept(WorkKept(why)) => why,
        }
    }
}

/// An index: its table, field and kind (value 0, word 1).
pub type IndexId = (Vec<u8>, Vec<u8>, u8);

/// The basis of each table's stored calculations: the field definitions
/// its stored values were computed with ([`recalc`]); a table without one
/// has every stored calculation recomputed by its next op73. State of a
/// version of its own, not derived from its tree (docs/server-storage.md
/// 5, "The basis of stored calculations").
pub(crate) type Bases = BTreeMap<Vec<u8>, TableBasis>;

/// What became of the member keys a request issued
/// ([`Store::issued_keys`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssuedKeysAre<'a> {
    /// Each is in its catalog's index.
    Stored,
    /// One of them is not in its catalog's index: no save stored it.
    NotStored,
    /// The file takes no more changes, for this reason: whether they are
    /// on disk is unknown.
    Unknown(&'a str),
}

impl IssuedKeysAre<'_> {
    /// The FileMaker error an op86 request that issued these keys answers
    /// with its error slot, or `None` for the program's own answer:
    /// `draft_failed`, the error of its own draft when that was not
    /// stored; `own_writes`, whether the program had catalog writes of its
    /// own besides the keys. The file taking no more changes answers 800
    /// (an unknown outcome); a key not stored, the draft's error (800 when
    /// it had none: the keys did not reach a save, the file read-only); keys
    /// stored, the program's answer, unless its own catalog writes failed,
    /// which keeps that failure. So for a program whose only write is its
    /// keys this look decides both ways: a draft that failed and whose keys
    /// a later write stored answers as stored.
    pub fn error(&self, draft_failed: Option<u16>, own_writes: bool) -> Option<u16> {
        match self {
            IssuedKeysAre::Unknown(why) => Some(crate::hosting::save_error(
                &std::io::Error::other((*why).to_owned()),
            )),
            IssuedKeysAre::NotStored => Some(draft_failed.unwrap_or(800)),
            IssuedKeysAre::Stored => draft_failed.filter(|_| own_writes),
        }
    }
}

/// A catalog path with the last member id and modification count
/// GenerateMemberKey issued for it (schema-path.md 3.4).
pub type MemberKey = (Vec<Vec<u8>>, (u64, u64));

/// What a commit changed ([`Store::begin_commit`]), to put back when its
/// save fails, and the bookkeeping it does once at its end: each table's
/// record list and each changed index's counts are written once per
/// commit, not once per record, so a commit costs what its records do.
#[derive(Debug)]
pub struct Journal {
    /// Whether the tree had unsaved changes before the commit.
    was_dirty: bool,
    /// How many saves had replaced the file when the commit began
    /// (`Store::saves`): one more means a save renamed its copy, holding the
    /// commit, over the file, which nothing may take back.
    saves: u64,
    /// Whether the tree's root was a list (`OwnedNode::push`) before the
    /// commit: a file's root reads as not one, and a put at the top level
    /// makes it one.
    root_push: bool,
    /// In the order made.
    undo: Vec<Undo>,
    /// The paths of the nodes saved in `undo`: the first saving of a path
    /// holds its state before the commit, later ones are not needed.
    saved: BTreeSet<Vec<Vec<u8>>>,
    /// The derived state (`derived::Derived`, the decoded catalog and the
    /// accounts with it) as the store held it before the commit's first
    /// change to the catalogs it reads or to its accounts
    /// ([`Journal::schema_from`], [`Store::follow_accounts`]): a roll-back
    /// puts it back as it was. Reading the tree put back instead could fail
    /// (a catalog that does not decode, which the store served with the
    /// schema it last read) and keep the schema the commit decoded.
    schema: Option<Arc<Derived>>,
    /// Why a write of the commit was refused (for example, a posting
    /// whose RID encoding the writer cannot preserve). The refused write
    /// changed nothing. [`Store::save_commit`] takes back the rest of the
    /// commit and fails it.
    refused: Option<String>,
    /// The bases of stored calculations before the change's first write of
    /// them ([`Store::set_basis_in`]): a roll-back puts them back.
    bases: Option<Arc<Bases>>,
    /// Log lines that say what the change did, written once it is stored
    /// ([`Journal::take_lines`]) and dropped when it is taken back.
    lines: Vec<String>,
}

/// Where a save failed, for a test that makes saves fail on purpose
/// ([`crate::ServerHandle::failing_saves`]). Only in debug builds.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveFault {
    /// Before the new copy is renamed over the file: the file on disk is
    /// as it was ([`SaveError::NotWritten`]).
    BeforeRename,
    /// Flushing the folder after the rename: the file holds the change,
    /// which may or may not survive a crash ([`SaveError::Unknown`]).
    FolderFlush,
    /// A panic right after the rename, before the folder is flushed, as a
    /// log line or any later step could unwind there: the file holds the
    /// change, and nothing may take it back.
    UnwindAfterRename,
}

/// Why the file takes no more changes while a save that renamed its new
/// copy over the file has not confirmed it on disk: set at the rename,
/// before anything that can fail or unwind, and cleared once the folder's
/// flush confirms it ([`Store::save`]). A save left by an unwind keeps it.
const UNCONFIRMED: &str = "a save replaced the file and did not confirm it on disk; whether the \
                           file keeps that change is unknown";

/// Why a save did not confirm that the file on disk holds the tree
/// (docs/server-storage.md 2, rule 4; 5).
#[derive(Debug)]
pub enum SaveError {
    /// The file on disk is as it was before the save: it stopped before
    /// the new copy was renamed over the file (or the file is read-only,
    /// or takes no more changes), and the copy it made is gone.
    NotWritten(std::io::Error),
    /// The new copy was renamed over the file, but flushing the folder
    /// failed: the file holds the tree, which may or may not survive a
    /// crash. The store takes no more changes from now on
    /// ([`Store::writes_refused`]).
    Unknown(std::io::Error),
}

impl SaveError {
    /// The error the save failed with.
    pub fn error(&self) -> &std::io::Error {
        match self {
            SaveError::NotWritten(e) | SaveError::Unknown(e) => e,
        }
    }

    /// Whether the file on disk may hold the change.
    pub fn is_unknown(&self) -> bool {
        matches!(self, SaveError::Unknown(_))
    }
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SaveError::NotWritten(e) => e.fmt(f),
            SaveError::Unknown(e) => write!(
                f,
                "the file was written but could not be confirmed on disk ({e})"
            ),
        }
    }
}

impl From<std::io::Error> for SaveError {
    fn from(error: std::io::Error) -> Self {
        SaveError::NotWritten(error)
    }
}

/// Pending field operations and the named cell keys used to resolve them.
type DeferredFieldWork<'a> = (&'a [(Vec<u8>, u32)], &'a BTreeSet<Vec<u8>>);

/// What a recalculation draws: each record's environment, and the unique
/// ids of the container data it stores.
type Draws<'a> = (
    &'a mut dyn FnMut() -> RecordEnvironment,
    &'a mut dyn FnMut() -> [u8; 16],
);

#[cfg(test)]
thread_local! {
    /// Makes the journal's entry of this number on this thread panic, as an
    /// unwind at any change would leave it, 0 for none: a test injects a
    /// panic at each change of an operation (`engine::tests`).
    pub(crate) static PANIC_AT_ENTRY: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The journal's entries on this thread since the test began counting.
    pub(crate) static ENTRIES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A change is about to be made and kept in a journal, which holds every
/// change before it: where a test injects a panic ([`PANIC_AT_ENTRY`]).
/// Taking an inner journal into a commit's is no change of its own.
fn entry() {
    #[cfg(test)]
    {
        let n = ENTRIES.with(|count| {
            count.set(count.get() + 1);
            count.get()
        });
        if n == PANIC_AT_ENTRY.with(std::cell::Cell::get) {
            panic!("a test's panic at journal entry {n}");
        }
    }
}

impl Journal {
    /// Keep `derived`, the state the store derives from its catalogs,
    /// before the commit's first change to them ([`Journal::schema`]).
    fn schema_from(&mut self, derived: &Arc<Derived>) {
        entry();
        if self.schema.is_none() {
            self.schema = Some(derived.clone());
        }
    }

    /// Keep the node at `path` of `root` as it is now, unless this commit
    /// already kept it, and what a change there would create on its way
    /// ([`Self::save_parents`]): a missing parent is kept as missing, so a
    /// roll-back removes all the change created, the parent included.
    fn save_node(&mut self, root: &OwnedNode, path: Vec<Vec<u8>>) {
        if self.save_parents(root, &path) {
            self.keep_node(root, path);
        }
    }

    /// Keep the node at `path` of `root` as it is now, unless this commit
    /// already kept it; its parents are not looked at.
    fn keep_node(&mut self, root: &OwnedNode, path: Vec<Vec<u8>>) {
        entry();
        if self.saved.contains(&path) {
            return;
        }
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        let old = root.at(&segments).cloned();
        self.saved.insert(path.clone());
        self.undo.push(Undo::Node(path, old));
    }

    /// Keep what putting a node at `path` of `root` changes besides the
    /// node there: the parents `OwnedNode::ensure` would create, or turn
    /// into lists. The first of them that is missing is kept as missing,
    /// so a roll-back removes all it created; a node on the way that is not
    /// a list yet (it has no children) is kept as it is. Returns whether
    /// every parent exists as a list already.
    fn save_parents(&mut self, root: &OwnedNode, path: &[Vec<u8>]) -> bool {
        let Some((_, parents)) = path.split_last() else {
            return true;
        };
        let mut node = root;
        for depth in 1..=parents.len() {
            match node.child(&parents[depth - 1]) {
                Some(child) if child.push => node = child,
                _ => {
                    self.keep_node(root, parents[..depth].to_vec());
                    return false;
                }
            }
        }
        true
    }

    /// Remove the node at `path` of `root`, kept here (moved, not copied)
    /// unless this commit already kept the path, and return whether there
    /// was one.
    fn take(&mut self, root: &mut OwnedNode, path: Vec<Vec<u8>>) -> bool {
        entry();
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        let old = root.remove(&segments);
        let was = old.is_some();
        if self.saved.insert(path.clone()) {
            self.undo.push(Undo::Node(path, old));
        }
        was
    }

    /// Put `node` at `path` of `root`, replacing what is there, which is
    /// kept here (moved) with the parents the put creates.
    ///
    /// A node that is there, beneath parents that are all lists already, is
    /// swapped where it stands ([`in_place`]): `OwnedNode::put` would
    /// replace it there and change no parent, so the tree is the same, and
    /// no sibling moves. Taking it out and putting it back would move every
    /// sibling after it twice, which for a record of a table of N records
    /// is a move of the N records' list on each record written.
    fn replace(&mut self, root: &mut OwnedNode, path: Vec<Vec<u8>>, mut node: OwnedNode) {
        entry();
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        if let Some(slot) = in_place(root, &segments) {
            node.segment = std::mem::take(&mut slot.segment);
            let old = std::mem::replace(slot, node);
            if self.saved.insert(path.clone()) {
                self.undo.push(Undo::Node(path, Some(old)));
            }
            return;
        }
        self.save_parents(root, &path);
        #[cfg(test)]
        count_siblings_moved(root, &segments);
        let old = root.remove(&segments);
        root.put(&segments, node);
        if self.saved.insert(path.clone()) {
            self.undo.push(Undo::Node(path, old));
        }
    }

    /// Keep record `record` of `table` as it is now, before a change of its
    /// own made in place (op73's field work), unless this commit already
    /// kept it.
    fn save_record(&mut self, table: &[u8], record: &OwnedNode) {
        entry();
        let path = vec![table.to_vec(), vec![keys::RECORDS], record.segment.clone()];
        if self.saved.insert(path.clone()) {
            self.undo.push(Undo::Node(path, Some(record.clone())));
        }
    }

    /// Take `inner`'s changes into this journal, after its own: a part of
    /// the change that kept a journal of its own and was not taken back.
    fn absorb(&mut self, inner: Journal) {
        self.saved.extend(inner.saved);
        self.undo.extend(inner.undo);
        self.lines.extend(inner.lines);
    }

    /// A write of the change was refused, `reason` for the log: the rest
    /// of the change is taken back and its save fails
    /// ([`Store::save_commit`]).
    pub(crate) fn refuse(&mut self, reason: String) {
        self.refused.get_or_insert(reason);
    }

    /// Note a log line that says what the change did, written once it is
    /// stored.
    fn note(&mut self, line: String) {
        self.lines.push(line);
    }

    /// The log lines that say what the change did ([`Self::note`]), for
    /// the caller to write once it is stored.
    pub fn take_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.lines)
    }

    /// The derived state kept before the change's first change of it, for
    /// a roll-back ([`Journal::schema_from`]).
    #[cfg(debug_assertions)]
    pub(crate) fn kept_schema(&self) -> Option<&Arc<Derived>> {
        self.schema.as_ref()
    }

    /// The bases kept before the change's first write of them, for a
    /// roll-back.
    #[cfg(debug_assertions)]
    pub(crate) fn kept_bases(&self) -> Option<&Arc<Bases>> {
        self.bases.as_ref()
    }

    /// Whether a write of the change was refused, so that its save fails
    /// and takes it back ([`Self::refuse`]).
    pub(crate) fn is_refused(&self) -> bool {
        self.refused.is_some()
    }

    /// Whether the change wrote the tree: a node put, replaced or removed,
    /// which a roll-back would put back.
    pub(crate) fn wrote_tree(&self) -> bool {
        !self.undo.is_empty()
    }

    /// Whether the change has effects to store or take back: it changed
    /// the tree, a basis of stored calculations, or a write of it was
    /// refused.
    pub fn changed(&self) -> bool {
        !self.undo.is_empty() || self.bases.is_some() || self.refused.is_some()
    }
}

/// The node at `path` of `root` when `OwnedNode::put` at `path` would
/// replace it where it stands and change nothing else: it is there, and
/// every node above it is a list already, so that `ensure` creates no
/// parent and turns none into a list (dropping an empty value of its
/// own), the root too when `path` is one of its children, as `set_child`
/// turns its parent into a list.
fn in_place<'r>(root: &'r mut OwnedNode, path: &[&[u8]]) -> Option<&'r mut OwnedNode> {
    let (last, parents) = path.split_last()?;
    let mut node = root;
    if parents.is_empty() && !node.push {
        return None;
    }
    for segment in parents {
        node = node.child_mut(segment).filter(|child| child.push)?;
    }
    node.child_mut(last)
}

#[cfg(test)]
thread_local! {
    /// The siblings [`Journal::replace`] moved on this thread, taking a
    /// node out and putting it back, for a test that counts them.
    pub(crate) static SIBLINGS_MOVED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count into [`SIBLINGS_MOVED`] the siblings that taking the node at
/// `path` of `root` out and putting it back moves: those after it, once
/// each way.
#[cfg(test)]
fn count_siblings_moved(root: &OwnedNode, path: &[&[u8]]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let Some(parent) = root.at(parents) else {
        return;
    };
    let after = match parent
        .children
        .binary_search_by(|c| c.segment.as_slice().cmp(last))
    {
        Ok(i) => 2 * (parent.children.len() - i - 1),
        Err(i) => parent.children.len() - i,
    };
    SIBLINGS_MOVED.with(|moved| moved.set(moved.get() + after));
}

/// Whether the node at `path`, or anything under it, is part of what the
/// store's derived state reads ([`Derived`]): the schema catalogs and every
/// other catalog at the top of the tree (its preferences and locale, the
/// layouts, scripts, value lists, custom functions, the security catalog),
/// a table's node and its field catalog `[T, 03]`. Not a table's records,
/// record ids, last issued id, indexes or library, the file's library
/// `[1f]`, a field's next serial value `[T, 03, 05, F, 0c]` or the deferred
/// field work `[T, 03, 01, fd]`, which change without the schema; a table
/// occurrence's saved found set `[TO, 07]` is under a key of a table's
/// range and counts as data the same way.
fn feeds_derived(path: &[Vec<u8>]) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return true;
    };
    match be_uint(first) {
        Some(table) if table >= 0x8000 => match rest {
            [] => true,
            [fields, ..] if fields.as_slice() == [keys::FIELDS] => {
                !matches!(
                    rest,
                    [_, definitions, _, serial, ..]
                        if definitions.as_slice() == [keys::FIELD_DEFINITIONS]
                            && serial.as_slice() == [keys::SERIAL_VALUE]
                ) && !matches!(
                    rest,
                    [_, work, deferred, ..]
                        if work.as_slice() == [0x01] && deferred.as_slice() == [keys::DEFERRED]
                )
            }
            _ => false,
        },
        Some(library) if library == u64::from(LIBRARY) => false,
        _ => true,
    }
}

/// What a write of an operation's transaction changed
/// ([`Store::write_in`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Written {
    /// It reaches what the derived state reads ([`feeds_derived`]), which
    /// the caller then reads again ([`Store::schema_changed_in`]).
    pub feeds: bool,
    /// The length of the shortest prefix of the written path whose node
    /// changed: a parent the put created or turned into a list, or the
    /// path itself.
    pub from: usize,
}

/// How a write of an operation's transaction counts ([`Store::write_in`]).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Writing {
    /// A commit's own upkeep of its records, record list and stored indexes
    /// (`engine::Transaction::upkeep`), which answers for the verified-index
    /// marks itself: the write forgets none of them.
    pub upkeep: bool,
    /// A record a commit writes: a change even when it is the node there,
    /// kept in the journal and counting the tree as changed, as a commit
    /// always counted the records it wrote (docs/server-storage.md 5, "The
    /// operations' transaction").
    pub counted: bool,
    /// A put made as a commit always made it, in place, beneath whatever
    /// the tree holds, not asked what the file can hold there
    /// ([`put_refusals`]): a commit's upkeep, its questions asked before it
    /// writes a record (`engine::Transaction::upkeep`), and a server
    /// script's commit's change to a container library, which only the
    /// library's own rules refuse beforehand (`library::refusal`). A node
    /// the file cannot hold fails the commit's save, as before
    /// (`engine::records`).
    pub unchecked: bool,
}

/// Write `line` about the file named `name` into `journal`'s log lines, or
/// now without one.
fn note(name: &str, journal: Option<&mut Journal>, line: String) {
    let line = format!("{name}: {line}");
    match journal {
        Some(journal) => journal.note(line),
        None => info!("{line}"),
    }
}

#[derive(Debug)]
enum Undo {
    /// The node at a path as it was.
    Node(Vec<Vec<u8>>, Option<OwnedNode>),
}

/// Why this process may not save the hosted file `at`, the one it loaded
/// (`loaded`, its device and inode), the way a save writes it, a new copy
/// beside it renamed over it, with what the log says of it. Asked of the
/// file's folder and entry as a save finds them, never through a link and
/// without opening the file, so nothing is copied up, no lease is broken
/// and no time changes: the entry must be the regular file loaded
/// ([`Folder::entry`]); this process may not write it, or its file system
/// is read-only (`NotWritable`, [`Folder::may_write`]); its folder does not
/// allow the new copy (`FolderNotWritable`, [`Folder::allows_new_entries`]).
/// Where the entry is not the file loaded, or a question could not be
/// asked, the file is held read-only all the same, never written where it
/// may be forbidden, for a cause that says so (`Unchecked`), the detail in
/// what is returned. A server hosting the file asks once, as it hosts it;
/// the desktop's host asks the same two questions as it opens a file, which
/// it keeps open (`local::open_file`). On Windows the entry has no identity
/// here, so it is not verified to be the file loaded.
pub(crate) fn save_refused(at: &FileAt, loaded: Option<FileId>) -> Option<(ReadOnlyCause, String)> {
    let unchecked = |why: String| Some((ReadOnlyCause::Unchecked, why));
    let folder = match at.folder() {
        Ok(folder) => folder,
        Err(error) => {
            return unchecked(format!(
                "its folder could not be opened to check it: {error}"
            ))
        }
    };
    match folder.entry(at.name()) {
        Ok(Some(entry)) if entry.regular && entry.id == loaded => {}
        Ok(_) => {
            return unchecked(
                "the entry at its name is not the file it loaded, so whether a save may \
                 write it was not asked"
                    .to_owned(),
            )
        }
        Err(error) => {
            return unchecked(format!(
                "whether the entry at its name is the file it loaded could not be asked: {error}"
            ))
        }
    }
    match folder.may_write(at.name()) {
        Ok(true) => {}
        Ok(false) => {
            let cause = ReadOnlyCause::NotWritable;
            return Some((cause, cause.why().to_owned()));
        }
        Err(error) => {
            return unchecked(format!(
                "whether it may be written could not be asked: {error}"
            ))
        }
    }
    match folder.allows_new_entries() {
        Ok(true) => None,
        Ok(false) => {
            let cause = ReadOnlyCause::FolderNotWritable;
            Some((cause, cause.why().to_owned()))
        }
        Err(error) => unchecked(format!(
            "whether its folder allows a save's new copy could not be asked: {error}"
        )),
    }
}

/// Whether `error`, of opening a file for writing, says this user may not
/// write it or its file system is read-only.
pub(crate) fn refuses_writing(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
}

/// Where a save writes the file's new copy: `<file>.omsave` beside it.
pub(crate) fn save_copy_path(path: &Path) -> PathBuf {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".omsave");
    PathBuf::from(temporary)
}

/// The name of a save's new copy of the file named `name`, beside it.
fn save_copy_name(name: &std::ffi::OsStr) -> std::ffi::OsString {
    let mut temporary = name.to_owned();
    temporary.push(".omsave");
    temporary
}

/// Whether anything is under the name of a save's new copy beside the file
/// named `name` in `folder` (`<name>.omsave`, [`save_copy_path`]), looked
/// at without following a link: a copy a save left when it stopped part
/// way, or anything else. Saves of the file fail while it is there, and
/// nothing removes it: a server opening the file raises an alert that
/// names it (docs/server-storage.md 5).
pub(crate) fn copy_beside(folder: &Folder, name: &std::ffi::OsStr) -> std::io::Result<bool> {
    Ok(folder.entry(&save_copy_name(name))?.is_some())
}

/// Whether `file`, the copy a save created, is still entry `name` of the
/// file's folder.
fn owned_copy(folder: &Folder, file: &std::fs::File, name: &std::ffi::OsStr) -> bool {
    #[cfg(unix)]
    {
        folder.is_entry(file, name).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        // No inode identity (Windows): a regular file where the save made it.
        let _ = file;
        folder.is_regular(name)
    }
}

/// The paths and reasons of nodes the file cannot hold, for a log line.
pub(crate) fn describe(unwritable: &[Unwritable]) -> String {
    unwritable
        .iter()
        .map(|u| {
            let path: Vec<String> = u
                .path
                .iter()
                .map(|s| {
                    let hex: String = s.iter().take(8).map(|b| format!("{b:02x}")).collect();
                    if s.len() > 8 {
                        format!("{hex}..({} bytes)", s.len())
                    } else {
                        hex
                    }
                })
                .collect();
            format!("[{}]: {}", path.join(", "), u.reason)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// A node that holds a value a write would have gone beneath, for a log line.
pub(crate) fn describe_value(path: &[Vec<u8>]) -> String {
    describe(&[Unwritable {
        path: path.to_vec(),
        reason: "a value cannot become a list",
    }])
}

impl Store {
    /// The file is served privately to a desktop client
    /// ([`crate::LocalHost`]): its calculations compile as FileMaker Pro's.
    pub(crate) fn serve_desktop(&mut self) {
        Arc::make_mut(&mut self.derived).serve_desktop();
    }

    /// A store that holds nothing, read-only for `cause`, with `derived`
    /// the state of the file another engine hosts: what a file the store
    /// engine hosts keeps where the file engine keeps its store
    /// (`Hosted::from_store`). Nothing reads its tree.
    pub(crate) fn placeholder(name: &str, derived: Arc<Derived>, cause: ReadOnlyCause) -> Self {
        Self {
            root: OwnedNode::list(Vec::new(), Vec::new()),
            version: 0,
            derived,
            name: name.to_string(),
            bases: Arc::default(),
            change_number: 0,
            saved_from: None,
            unwritable: false,
            dirty: false,
            saves: 0,
            #[cfg(debug_assertions)]
            fail_commit_saves: false,
            #[cfg(debug_assertions)]
            save_fault: None,
            #[cfg(debug_assertions)]
            dropped_indexes: Vec::new(),
            unknown: None,
            generation: 0,
            accounts_at: 0,
            waiting: Waiting::default(),
            lock: None,
            file: None,
            read_only: Arc::new(std::sync::OnceLock::from(cause)),
        }
    }

    /// Load every key of `file` into memory.
    pub fn load(file: &HbamFile, name: &str) -> om_hbam::Result<Self> {
        let root = file.key_tree()?.root.to_owned_node();
        let catalog = file.catalog()?;
        let mut derived = Derived::new(&TreeView::new(&root, 0), catalog, name)
            .expect("the file engine's tree never fails a read");
        let page_zero = file.superblock().raw;
        derived.set_page_zero(page_zero);
        let mut store = Self {
            root,
            version: 0,
            derived: Arc::new(derived),
            name: name.to_string(),
            bases: Arc::default(),
            change_number: om_hbam::writer::change_number(page_zero).unwrap_or(0),
            saved_from: None,
            unwritable: false,
            dirty: false,
            saves: 0,
            #[cfg(debug_assertions)]
            fail_commit_saves: false,
            #[cfg(debug_assertions)]
            save_fault: None,
            #[cfg(debug_assertions)]
            dropped_indexes: Vec::new(),
            unknown: None,
            generation: 0,
            accounts_at: 0,
            waiting: Waiting::default(),
            lock: None,
            file: None,
            read_only: Arc::default(),
        };
        // A file holding keys or values the writer cannot write (a reader
        // accepts longer key segments and one more level) is served but
        // never written: saving it would fail, and dropping what it holds
        // would lose data.
        let unwritable = unwritable_in_tree(&store.root, 3);
        if !unwritable.is_empty() {
            error!(
                "{name}: the file holds content this server cannot write back ({}); \
                 it is hosted read-only",
                describe(&unwritable)
            );
            let _ = store.read_only.set(ReadOnlyCause::Unwritable);
            store.unwritable = true;
        }
        // Tables with deferred work pending (the server stopped between a
        // client's op13 and its op73) get no basis: [`Store::recover`]
        // recomputes all their stored calculations. Nor does a table the
        // catalog names whose tree `[T]` the file does not hold (a
        // DeleteTable's physical delete saved before its catalog write): a
        // basis is only ever of a table the version holds.
        let mut bases = Bases::new();
        for table in &store.derived.catalog().tables {
            let t = uint_segment(table.id);
            if store.node(&[&t]).is_some() && store.node(&Self::deferred_path(&t)).is_none() {
                bases.insert(t, recalc::table_basis(&store.root, table));
            }
        }
        store.bases = Arc::new(bases);
        Ok(store)
    }

    /// `[T, 03, 01, fd]`: a table's deferred field work (schema-path.md 7.2).
    fn deferred_path(table: &[u8]) -> [&[u8]; 4] {
        [
            table,
            &[keys::FIELDS],
            &[keys::FIELD_CATALOG_INDEX],
            &[keys::DEFERRED],
        ]
    }

    /// Finish deferred field work the file was saved with: a server that
    /// stopped during or before a client's op73 left the work list in the
    /// file (the save that would have removed it never happened), so it
    /// runs now, before the file is served, as op73 would have. Returns
    /// whether anything changed, or the work of the first table that
    /// cannot be done ([`WorkKept`]), decided for every pending table
    /// before any changes, so that nothing changes then.
    pub fn recover(
        &mut self,
        mut journal: Option<&mut Journal>,
        environment: &mut dyn FnMut() -> RecordEnvironment,
        unique_id: &mut dyn FnMut() -> [u8; 16],
    ) -> Result<bool, WorkKept> {
        if self.is_read_only() {
            return Ok(false);
        }
        // A failed recovery must leave the file and the pending work intact:
        // every pending table's work is planned before any is done, as op73
        // plans its own ([`Store::planned_work`]).
        let derived = Arc::clone(&self.derived);
        let mut pending = Vec::new();
        for definition in &derived.catalog().tables {
            let table = uint_segment(definition.id);
            if self.node(&Self::deferred_path(&table)).is_none() {
                continue;
            }
            if let Err(reason) = self.planned_work(&table, definition) {
                warn!(
                    "{}: table {table:02x?}: deferred work kept, hosting read-only: {reason}",
                    self.name
                );
                return Err(WorkKept(reason));
            }
            pending.push(table);
        }
        let mut changed = false;
        for table in pending {
            note(
                &self.name,
                journal.as_deref_mut(),
                format!("finished the deferred field work of table {table:02x?}"),
            );
            // Planned above for every pending table before any changed.
            changed |= self
                .update_table(journal.as_deref_mut(), &table, environment, unique_id)
                .unwrap_or(false);
        }
        Ok(changed)
    }

    /// What op73 is to do for `table`, whose definition is `definition`,
    /// read from the version alone: the deferred work list, the basis the
    /// work leaves, and the fields whose stored values a container
    /// calculation replaces; or why the work cannot be done ([`WorkKept`]).
    #[allow(clippy::type_complexity)]
    fn planned_work(
        &self,
        table: &[u8],
        definition: &om_hbam::catalog::Table,
    ) -> Result<(Vec<(Vec<u8>, u32)>, TableBasis, BTreeSet<u64>), &'static str> {
        let work = self.deferred_work(table)?;
        let basis = recalc::table_basis(&self.root, definition);
        let retyped = recalc::retyped_to_container(self.bases.get(table), &basis)?;
        Ok((work, basis, retyped))
    }

    fn deferred_work(&self, table: &[u8]) -> Result<Vec<(Vec<u8>, u32)>, &'static str> {
        let Some(list) = self.node(&Self::deferred_path(table)) else {
            return Ok(Vec::new());
        };
        if holds_value(list) {
            return Err("the deferred work list is not a list");
        }
        list.children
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
                if bits & (deferred::REMOVES_VALUES | deferred::TO_DATE | deferred::TO_TIMESTAMP)
                    != 0
                {
                    let old = self.bases.get(table).and_then(|basis| basis.get(&field));
                    let (container, global) =
                        old.and_then(recalc::FieldBasis::known_storage).ok_or(
                            "deferred value removal or conversion has no known old field type",
                        )?;
                    if bits & deferred::REMOVES_VALUES != 0
                        && (container != (bits & deferred::CONTAINER != 0)
                            || global != (bits & deferred::GLOBAL != 0))
                    {
                        return Err(
                            "deferred value removal disagrees with the old field type or storage",
                        );
                    }
                    if bits & deferred::FEWER != 0
                        && !self
                            .defined_repetitions(table, &entry.segment)
                            .is_some_and(|n| n >= 1)
                    {
                        return Err(
                            "deferred repetition removal has no known new repetition count",
                        );
                    }
                }
                Ok((entry.segment.clone(), bits))
            })
            .collect()
    }

    /// The file's own language (`Locale::Type`), which an index in
    /// language 0 keys text in (query-program.md 7.2): its locale record's,
    /// en-US's English when it has none, and `None` when the record does
    /// not decode, rather than English, which would key a German file's `ä`
    /// as `a`.
    pub fn file_language(&self) -> Option<u32> {
        self.derived.file_language()
    }

    /// The file's locale and formats: its record when it decodes, else
    /// en-US with the date order its stored dates use.
    pub fn locale(&self) -> Locale {
        self.derived.locale()
    }

    /// Hold `lock` on the file for as long as the store has it, moving it
    /// to each file a save writes ([`crate::filelock`]).
    pub(crate) fn set_lock(&mut self, lock: FileLock) {
        self.lock = Some(lock);
    }

    /// Refuse to write the file: a save fails without touching it, and its
    /// changes stay in memory (a commit's are taken back,
    /// [`Store::save_commit`]).
    pub fn set_read_only(&mut self, cause: ReadOnlyCause) {
        let _ = self.read_only.set(cause);
    }

    /// The read-only cause as the store sets it, to be read without the
    /// store's lock: the administrator's list of files reads it while a
    /// save holds the store (`Hosted::read_only_cause`).
    pub(crate) fn read_only_published(&self) -> Arc<std::sync::OnceLock<ReadOnlyCause>> {
        Arc::clone(&self.read_only)
    }

    /// Why the file may not be written ([`Store::set_read_only`]), the
    /// first cause that made it so.
    pub fn read_only_cause(&self) -> Option<ReadOnlyCause> {
        self.read_only.get().copied()
    }

    /// Serve the file as one that loaded with content the writer cannot
    /// write back (tests: such a file cannot be written to make one).
    #[cfg(all(test, debug_assertions))]
    pub(crate) fn set_unwritable_for_tests(&mut self) {
        let _ = self.read_only.set(ReadOnlyCause::Unwritable);
        self.unwritable = true;
    }

    /// Whether the file may not be written: [`Store::set_read_only`], or it
    /// loaded with content the writer cannot write back.
    pub fn is_read_only(&self) -> bool {
        self.read_only.get().is_some()
    }

    /// How many saves have written the file since it was loaded. The file
    /// on disk changes only by a save, which replaces it whole, so an
    /// unchanged count read under the store's lock means the file at its
    /// path is the one an earlier read saw (a backup links its last copy
    /// instead of copying the file again, `crate::backups`).
    pub fn saves(&self) -> u64 {
        self.saves
    }

    /// Whether the tree has changes the file on disk lacks: a save failed
    /// and they wait in memory for the next one.
    pub fn has_unsaved_changes(&self) -> bool {
        self.dirty
    }

    /// Write the tree to the file `at` if it has unsaved changes: a complete new
    /// file (`om_hbam::writer::rebuild`) written beside it, flushed, given
    /// the old file's permissions, then renamed over it, so a crash leaves
    /// the old file or the new one (hbam-writer.md 6.2). Returns whether it
    /// wrote.
    ///
    /// The new copy, [`save_copy_path`], is created only where nothing is:
    /// an entry of that name the store did not make (a copy a crash left,
    /// a link to another file) stops the save, untouched ([`copy_beside`]).
    /// A store holding
    /// the file's lock first checks that its locked descriptor is still the
    /// file's entry in its folder, with no other names (a file another
    /// program replaced or linked is not saved over), and locks the new
    /// copy before the rename. On an error before the rename the file is
    /// the old one, the copy the store made is removed (only it), the tree
    /// stays unsaved and the error is [`SaveError::NotWritten`]. Once the
    /// rename succeeded the file is the new one: a failure to flush the
    /// folder after it is [`SaveError::Unknown`], since the rename may not
    /// survive a crash, and the store takes no more changes until the file
    /// is hosted again ([`Store::writes_refused`]). Every step goes through
    /// the file's folder, opened again and checked to be the one the file
    /// was hosted from ([`FileAt::folder`]): a folder of the path swapped
    /// for a link, or moved, since then fails the save rather than move it
    /// (#468).
    ///
    /// The copy is the whole database, password verifiers included. Until
    /// it has the old file's permissions it is owner-only (0600 on Unix,
    /// given as it is created, whatever the umask), so no one the file
    /// keeps out can open it while it is written: a descriptor opened then
    /// would go on reading it whatever its permissions became. With no file
    /// there it is a new file from the start (0666 less the umask);
    /// when the old file's permissions cannot be read, nothing is saved.
    pub fn save(&mut self, at: &FileAt) -> Result<bool, SaveError> {
        self.save_observed(at, &mut |_| {})
    }

    /// [`Store::save`], calling `created` with the new copy's path once it
    /// exists, before anything is written to it (tests).
    fn save_observed(
        &mut self,
        at: &FileAt,
        created: &mut dyn FnMut(&Path),
    ) -> Result<bool, SaveError> {
        use std::io::Error;
        if !self.dirty {
            return Ok(false);
        }
        if let Some(why) = &self.unknown {
            return Err(SaveError::NotWritten(Error::other(why.clone())));
        }
        // From the rename on, the file holds the tree: `write_new_copy`
        // recorded so before it returned (the save counted, the store
        // clean, the outcome unconfirmed), so nothing takes it back.
        let folder = self.write_new_copy(at, created)?;
        #[cfg(debug_assertions)]
        if self.save_fault == Some(SaveFault::UnwindAfterRename) {
            panic!("a test's panic right after the rename");
        }
        #[cfg(debug_assertions)]
        let flushed = match self.save_fault {
            Some(SaveFault::FolderFlush) => Err(Error::other("a test makes the folder flush fail")),
            _ => folder.sync(),
        };
        #[cfg(not(debug_assertions))]
        let flushed = folder.sync();
        if let Err(e) = flushed {
            let why = format!(
                "the file takes no more changes until it is hosted again: its last save \
                 could not flush the folder of {} ({e}), so whether the file on disk keeps \
                 that change is unknown",
                at.path().display()
            );
            // Recorded before it is logged: a log line can unwind.
            self.unknown = Some(why);
            error!(
                "{}: {}",
                self.name,
                self.unknown.as_deref().unwrap_or_default()
            );
            return Err(SaveError::Unknown(e));
        }
        self.unknown = None;
        Ok(true)
    }

    /// Why the file takes no more changes, when a save's outcome is
    /// unknown ([`SaveError::Unknown`]): every later save is refused, and
    /// the engine refuses every operation that would change the file.
    pub fn writes_refused(&self) -> Option<&str> {
        self.unknown.as_deref()
    }

    /// The steps of [`Store::save`] up to and including the rename: an
    /// error is a save that did not write the file, which is as it was.
    /// After the rename the store holds the new file's identity, lock and
    /// change number. Returns the folder the rename was made in, to flush.
    fn write_new_copy(
        &mut self,
        at: &FileAt,
        created: &mut dyn FnMut(&Path),
    ) -> std::io::Result<Folder> {
        use std::io::{Error, ErrorKind};
        if self.read_only.get().is_some() {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "the file is open read-only",
            ));
        }
        // Every step goes through the file's folder, checked to be the one
        // the file was hosted from (#468), by the file's name.
        let name = at.name();
        let folder = at.folder_now()?;
        let permissions = match &self.lock {
            Some(lock) => {
                let current = folder.is_entry(lock.file(), name)?
                    && crate::filelock::link_count(lock.file())? == 1;
                if !current {
                    return Err(Error::other(
                        "the file was replaced or given another name by another program; \
                         it was not saved over",
                    ));
                }
                Some(lock.file().metadata()?.permissions())
            }
            // One look at the entry, never through a link: whether it is
            // the file this store was read from or last saved as, and its
            // permissions. A folder of the path swapped for a link to other
            // content, to an empty folder, or to a folder whose entry links
            // back to the file, is not saved into (#468).
            None => match (self.file, folder.entry(name)?) {
                (Some(file), Some(entry)) if entry.regular && entry.id == Some(file) => {
                    Some(entry.permissions)
                }
                (Some(_), _) => {
                    return Err(Error::other(format!(
                        "{} no longer leads to the file this server read or last saved \
                         there (a folder of the path, or the file, was replaced); it was \
                         not saved",
                        at.path().display()
                    )))
                }
                (None, Some(entry)) if entry.regular => Some(entry.permissions),
                (None, Some(_)) => {
                    return Err(Error::other(format!(
                        "{} is not a regular file; it was not saved over",
                        at.path().display()
                    )))
                }
                (None, None) => None,
            },
        };
        let bytes = om_hbam::writer::rebuild(&self.root, &self.page_zero_from(self.change_number))
            .map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
        let temporary = save_copy_name(name);
        let shown = save_copy_path(at.place());
        // Owner-only until it takes the old file's permissions; a new
        // file's (0666 less the umask) when there is none to take.
        let file = folder
            .create_new(&temporary, permissions.is_some())
            .map_err(|e| {
                if e.kind() == ErrorKind::AlreadyExists {
                    Error::new(
                        e.kind(),
                        format!(
                            "{} is in the way of the save's new copy (left by an earlier save?)",
                            shown.display()
                        ),
                    )
                } else {
                    e
                }
            })?;
        created(&shown);
        // The copy is this save's from here on: on an error it removes the
        // entry only while it is still that copy.
        let owner = match file.try_clone() {
            Ok(owner) => owner,
            Err(e) => {
                if owned_copy(&folder, &file, &temporary) {
                    let _ = folder.remove(&temporary);
                }
                return Err(e);
            }
        };
        let saved = {
            let written = (|| {
                let mut file = file;
                file.write_all(&bytes)?;
                file.sync_all()?;
                if let Some(permissions) = permissions {
                    file.set_permissions(permissions)?;
                }
                match self.lock.as_ref().map(FileLock::kind) {
                    Some(kind) => FileLock::acquire(file, kind).map(Some).map_err(|(e, _)| e),
                    None => Ok(None),
                }
            })();
            let renamed = written.and_then(|lock| {
                // Read the staged file's identity before publication. The
                // destination name could refer to another file after rename.
                let identity = if self.file.is_some() {
                    let staged = crate::anchored::file_identity(&owner)?;
                    Some(staged.ok_or_else(|| Error::other("the new copy has no file identity"))?)
                } else {
                    None
                };
                if !owned_copy(&folder, &owner, &temporary) {
                    return Err(Error::other("the save's new copy was replaced"));
                }
                #[cfg(debug_assertions)]
                if self.save_fault == Some(SaveFault::BeforeRename) {
                    return Err(Error::other("a test makes saves fail before the rename"));
                }
                folder.rename(&temporary, name)?;
                Ok((lock, identity))
            });
            if renamed.is_err() && owned_copy(&folder, &owner, &temporary) {
                let _ = folder.remove(&temporary);
            }
            renamed
        };
        let (lock, identity) = saved?;
        // The file is replaced. Recorded before anything that can fail or
        // unwind: the save is counted, the store holds what the file holds
        // (so a roll-back of an unwind, `Store::roll_back_unwound`, puts
        // nothing back), and until the folder's flush confirms it the
        // outcome is unknown, the file taking no more changes.
        self.saves += 1;
        self.dirty = false;
        self.unknown = Some(UNCONFIRMED.to_owned());
        self.file = identity;
        if lock.is_some() {
            // The old file is gone from the path: its lock guards nothing.
            self.lock = lock;
        }
        // The change number the next save starts from is the one this one
        // left in its page 0 (hbam-writer.md 5.1), and an export of the
        // version it wrote starts from the one it started from.
        self.saved_from = Some(self.change_number);
        self.change_number = om_hbam::writer::change_number(&bytes).unwrap_or(self.change_number);
        Ok(folder)
    }

    /// The loaded page 0 with change number `scn`: what a writer of the
    /// file starts from.
    fn page_zero_from(&self, scn: u64) -> Vec<u8> {
        om_hbam::writer::with_change_number(self.derived.page_zero(), scn)
    }

    /// How an export writes the version the store holds now
    /// (`engine::export`, the module doc). With nothing changed since the
    /// last save or the load, the file on disk holds the version, and is
    /// copied ([`Store::on_disk`]); so is the file of a store that loaded
    /// content the writer cannot write, the bytes it was loaded from, also
    /// with changes its refused saves left in memory. With changes the disk
    /// lacks, the tree is written from the change number the next save
    /// starts from: what that save would write. A store that cannot tell
    /// that the file at `at` is the one it holds (no lock, no identity)
    /// writes the tree too: a version a save wrote from the change number
    /// that save started from, so that it is the saved file byte for byte,
    /// and the file as loaded from the loaded change number, as its
    /// compacted copy was.
    pub(crate) fn export_source(&self, at: &FileAt) -> std::io::Result<Source> {
        let on_disk = !self.dirty || self.unwritable;
        if on_disk && (self.lock.is_some() || self.file.is_some()) {
            return Ok(Source::OnDisk(self.on_disk(at)?));
        }
        let change_number = match (self.dirty, self.saved_from) {
            (false, Some(saved_from)) => saved_from,
            _ => self.change_number,
        };
        Ok(Source::Written { change_number })
    }

    /// How a compacted copy is written: the tree from the change number
    /// the next save starts from (the shape of FileMaker's compacted
    /// copies, hbam-writer.md 9.3), whatever the file on disk holds.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn compacted_source(&self) -> Source {
        Source::Written {
            change_number: self.change_number,
        }
    }

    /// The file on disk, as [`Store::open_saved`] opens it, with its length
    /// and permissions, how many saves wrote it since the load, and whether
    /// the tree holds changes it lacks: what a copy of it needs, taken
    /// while the store is held.
    pub(crate) fn on_disk(&self, at: &FileAt) -> std::io::Result<OnDisk> {
        let file = self.open_saved(at)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other("not a regular file"));
        }
        Ok(OnDisk {
            file,
            len: metadata.len(),
            permissions: metadata.permissions(),
            saves: self.saves,
            unsaved: self.dirty,
        })
    }

    /// The file on disk the store was read from or last saved as, opened to
    /// read: the entry at `at`, opened through its folder without following
    /// a link, while it is the file this store holds locked or read or last
    /// saved there (#468). A store with neither a lock nor an identity takes
    /// the entry as it is, as backups always did.
    pub(crate) fn open_saved(&self, at: &FileAt) -> std::io::Result<std::fs::File> {
        let file = at.folder_now()?.open_regular(at.name())?;
        let expected = match &self.lock {
            Some(lock) => crate::anchored::file_identity(lock.file())?,
            None => self.file,
        };
        if let Some(expected) = expected {
            if crate::anchored::file_identity(&file)? != Some(expected) {
                return Err(std::io::Error::other(
                    "the path no longer leads to the file this server read or last saved",
                ));
            }
        }
        Ok(file)
    }

    /// Start a commit whose save must succeed for it to count
    /// ([`Store::save_commit`]).
    pub fn begin_commit(&self) -> Journal {
        Journal {
            was_dirty: self.dirty,
            saves: self.saves,
            root_push: self.root.push,
            undo: Vec::new(),
            saved: BTreeSet::new(),
            schema: None,
            refused: None,
            bases: None,
            lines: Vec::new(),
        }
    }

    fn adjust_container_counts(
        &mut self,
        journal: &mut Journal,
        table: &[u8],
        deltas: BTreeMap<Vec<u8>, i32>,
    ) {
        let library: [&[u8]; 2] = [table, &[LIBRARY]];
        for (member, delta) in deltas.into_iter().filter(|(_, d)| *d != 0) {
            if let Some(reason) = self.library_refusal(&library, None, Some((&member, delta))) {
                journal.refused.get_or_insert(reason);
                continue;
            }
            // The member's counts, or the member with its entries in the
            // header when it goes: the decision the adjustment makes.
            let Some(changed) = self
                .node(&library)
                .and_then(|l| library::adjust_keys(l, &member, delta))
            else {
                continue;
            };
            let base = vec![table.to_vec(), vec![LIBRARY]];
            for keys in changed {
                let mut path = base.clone();
                path.extend(keys);
                journal.save_node(&self.root, path);
            }
            if let Some(library) = self.root.at_mut(&library) {
                library::adjust(library, &member, delta);
                self.dirty = true;
            }
        }
    }

    /// References that remain after deferred value removal, including
    /// globals and cells kept when an old field's record cannot advance.
    fn naming_cells(
        &self,
        table: &[u8],
        work: &[(Vec<u8>, u32)],
        named: &BTreeSet<Vec<u8>>,
    ) -> BTreeMap<Vec<u8>, i64> {
        let mut naming = BTreeMap::new();
        for storage in [keys::RECORDS, keys::GLOBALS] {
            let old: BTreeSet<_> = work
                .iter()
                .filter(|(_, bits)| {
                    bits & deferred::CONTAINER != 0
                        && (bits & deferred::GLOBAL != 0) == (storage == keys::GLOBALS)
                })
                .flat_map(|(field, _)| self.cells_from(table, field, 1, named))
                .collect();
            let Some(values) = self.node(&[table, &[storage]]) else {
                continue;
            };
            let mut count = |cell: &OwnedNode| {
                if old.contains(&cell.segment)
                    || (self.container_cell(table, &cell.segment)
                        && (!named.contains(&cell.segment)
                            || self.field_type(table, &cell.segment) == Some(DataType::Container)))
                {
                    if let Some(member) = member_key(cell) {
                        *naming.entry(member).or_default() += 1;
                    }
                }
            };
            if storage == keys::GLOBALS {
                values.children.iter().for_each(&mut count);
            } else {
                for record in &values.children {
                    record.children.iter().for_each(&mut count);
                }
            }
        }
        naming
    }

    /// Releases can spend only pre-existing references left after
    /// protecting surviving names. Acquisitions from this change are
    /// reserved for its new cells, even when old text named the same key.
    fn guarded_container_release(
        &self,
        table: &[u8],
        member: &[u8],
        counted: i32,
        surviving: i64,
        removed: i32,
    ) -> i32 {
        let stored = self
            .library_member(&[table, &[LIBRARY]], member)
            .map_or(0, library::reference_count);
        let available = i64::from(stored) - i64::from(counted) - surviving.max(0);
        let release = available.clamp(0, i64::from(removed)) as i32;
        if release < removed {
            warn!(
                "{}: table {table:02x?} member {member:02x?}: held {} container release(s)",
                self.name,
                removed - release
            );
        }
        release
    }

    /// Store container data op73's recalculation made into a field of a
    /// record of `table` in the table's library (containers.md 3.4, as op88
    /// stores a client's upload): a member that already holds the data
    /// counts one more reference, otherwise a new member holds it with
    /// count 1, the library made on first use. Returns the member; what the
    /// store changes goes into `journal`. A new member's unique id comes
    /// from `unique_id`. (A commit's container data goes through the
    /// transaction, `engine::records`.)
    fn store_container_with(
        &mut self,
        journal: &mut Journal,
        table: &[u8],
        data: BinaryData,
        unique_id: &mut dyn FnMut() -> [u8; 16],
    ) -> Vec<u8> {
        let base = vec![table.to_vec(), vec![LIBRARY]];
        if let Some(reason) = self.library_refusal(&[table, &[LIBRARY]], Some(&data), None) {
            journal.refused.get_or_insert(reason);
            return Vec::new();
        }
        // One decision, which the journal keeps and the store carries out.
        let library = self.node(&[table, &[LIBRARY]]);
        let plan = library::store_plan(library, &data.md5);
        match plan.keys(library) {
            None => journal.save_node(&self.root, base),
            Some(keys) => {
                for keys in keys {
                    let mut path = base.clone();
                    path.extend(keys);
                    journal.save_node(&self.root, path);
                }
            }
        }
        self.dirty = true;
        let library = self.root.ensure(&[table, &[LIBRARY]]);
        match library::store_as(library, data, &plan, unique_id) {
            Some(Stored::New(member) | Stored::Existing(member)) => member,
            // Not reached: `library_refusal` checked the same counters.
            None => {
                journal
                    .refused
                    .get_or_insert_with(|| "a library counter cannot advance".to_string());
                Vec::new()
            }
        }
    }

    /// Whether `cell` of a record of `table` is a container field's value
    /// (repetition n of field F is the cell `F * 256 + n`).
    pub fn container_cell(&self, table: &[u8], cell: &[u8]) -> bool {
        self.derived.container_cell(table, cell)
    }

    /// Write a commit to `path` ([`Store::save`]). When the file cannot be
    /// written, everything the commit changed is put back, newest first,
    /// and the error returned: the tree never holds a commit the file
    /// lacks (write-path.md 5; OpenMaker's rule, FileMaker Server's own
    /// handling of a failed write is not observed). A commit with a refused
    /// write ([`Journal`]'s `refused`: it would have changed a value it does
    /// not name, or left something the file cannot hold) is put back the
    /// same way without a save, and fails as content the file cannot hold
    /// (`InvalidData`). When the save failed on content that was in the
    /// tree before the commit, the field indexes among it are taken out
    /// ([`Store::drop_unwritable_indexes`]), so the next commit is saved;
    /// anything else stays as it is and is logged.
    pub fn save_commit(&mut self, at: &FileAt, journal: Journal) -> Result<(), SaveError> {
        self.save_journal(at, journal, true)
    }

    /// [`Store::save_commit`] for a change that is not a commit (op71's
    /// reservation, op72's serial, the schema and container operations,
    /// op240's Save): the same, except that the test switch that makes
    /// commits fail ([`crate::ServerHandle::failing_commit_saves`]) does not
    /// apply.
    pub fn save_change(&mut self, at: &FileAt, journal: Journal) -> Result<(), SaveError> {
        self.save_journal(at, journal, false)
    }

    fn save_journal(
        &mut self,
        at: &FileAt,
        mut journal: Journal,
        commit: bool,
    ) -> Result<(), SaveError> {
        #[cfg(not(debug_assertions))]
        let _ = commit;
        let saved = self.guarded(&mut journal, |store, journal| {
            if let Some(reason) = journal.refused.take() {
                return Err(SaveError::NotWritten(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("a write of the commit was refused: {reason}"),
                )));
            }
            #[cfg(debug_assertions)]
            if commit && store.fail_commit_saves {
                return Err(SaveError::NotWritten(std::io::Error::other(
                    "a test makes commit saves fail",
                )));
            }
            store.save(at)
        });
        let error = match saved {
            Ok(_) => return Ok(()),
            // The file may hold the commit: the tree keeps it, as the
            // renamed file's content.
            Err(SaveError::Unknown(e)) => return Err(SaveError::Unknown(e)),
            Err(SaveError::NotWritten(e)) => e,
        };
        self.roll_back(journal);
        let (dropped, kept) = self.drop_unwritable_indexes();
        if !dropped.is_empty() {
            error!(
                "{}: took out field indexes the file cannot hold, which the next find that \
                 reads them builds again: {}",
                self.name,
                describe(&dropped)
            );
        }
        if !kept.is_empty() {
            error!(
                "{}: the file cannot hold what the tree holds here, which is kept as it is \
                 and not saved: {}",
                self.name,
                describe(&kept)
            );
        }
        Err(SaveError::NotWritten(error))
    }

    /// After a save failed: take out of the tree the field indexes the file
    /// cannot hold (`om_hbam::writer::unwritable_in_tree`), each whole
    /// (`[T, 01, F]`, a field of base table `T`). An index is built from the
    /// records (query-program.md 7.1; the next find that reads it builds it
    /// again), so taking it out loses nothing. Nothing else is taken out:
    /// where any other node the file cannot hold came from is not known,
    /// and the checks where writes come in keep such nodes out, so it stays
    /// as it is and saves keep failing rather than delete data. A failure
    /// of the disk leaves nothing to take out. A read-only store takes
    /// nothing out: it loaded what it holds from the file. Returns the
    /// indexes taken out (each once) and what stays.
    pub fn drop_unwritable_indexes(&mut self) -> (Vec<Unwritable>, Vec<Unwritable>) {
        let (mut dropped, mut kept): (Vec<Unwritable>, Vec<Unwritable>) = (Vec::new(), Vec::new());
        if self.read_only.get().is_some() {
            return (dropped, kept);
        }
        loop {
            kept.clear();
            let mut removed = false;
            for mut node in unwritable_in_tree(&self.root, 64) {
                if !self.is_field_index(&node.path) {
                    kept.push(node);
                    continue;
                }
                node.path.truncate(3);
                let segments: Vec<&[u8]> = node.path.iter().map(Vec::as_slice).collect();
                if self.root.remove(&segments).is_some() {
                    removed = true;
                    self.forget_verified(None, &node.path);
                    #[cfg(debug_assertions)]
                    self.dropped_indexes
                        .push((node.path[0].clone(), node.path[2].clone()));
                    if !dropped.iter().any(|d| d.path == node.path) {
                        dropped.push(node);
                    }
                }
            }
            if !removed {
                break;
            }
        }
        if !dropped.is_empty() {
            self.dirty = true;
        }
        (dropped, kept)
    }

    /// Whether `path` lies in a field index: `[T, 01, F, ..]` with `T` a base
    /// table and `F` one of its fields (query-program.md 7.1).
    fn is_field_index(&self, path: &[Vec<u8>]) -> bool {
        match path {
            [table, indexes, field, ..] => {
                indexes.as_slice() == [keys::INDEXES]
                    && be_uint(table)
                        .and_then(|t| self.derived.catalog().table(t))
                        .is_some_and(|t| be_uint(field).and_then(|f| t.field(f)).is_some())
            }
            _ => false,
        }
    }

    /// Run `work` on a commit's changes: when it panics, everything the
    /// commit changed is put back before the panic goes on, so the store a
    /// poisoned lock hands to the next request is the one before the commit
    /// ([`crate::hosting::Hosted::write_store`]), counted as changed since
    /// its last save ([`Store::roll_back_unwound`]).
    pub fn guarded<T>(
        &mut self,
        journal: &mut Journal,
        work: impl FnOnce(&mut Store, &mut Journal) -> T,
    ) -> T {
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(self, journal)));
        match done {
            Ok(value) => value,
            Err(panic) => {
                let taken = std::mem::replace(journal, self.begin_commit());
                self.roll_back_unwound(taken);
                // Begun again from the store as it was put back, so that a
                // handler outside, rolling this one back, leaves it so.
                *journal = self.begin_commit();
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// [`Store::roll_back`] of a change an unwind left: what the journal
    /// holds is put back, and the store counts as changed since its last
    /// save from now on, whatever it counted before. A panic can leave
    /// changes no journal holds (one it unwound past before it was put back
    /// or absorbed), so memory is no longer known to equal the file on
    /// disk: the next save writes the tree, and an export walks it rather
    /// than copy the disk (`engine::export`).
    ///
    /// A commit a save already wrote, its new copy renamed over the file,
    /// is not put back: the file holds it, and putting it back would leave
    /// memory behind the file, which a later save would overwrite.
    pub(crate) fn roll_back_unwound(&mut self, journal: Journal) {
        if self.saves == journal.saves {
            self.roll_back(journal);
        }
        self.dirty = true;
    }

    /// Put back everything a commit changed, newest first, each as it was
    /// kept, byte for byte and kind for kind: nothing is put back through
    /// the checks and reshaping that guard a client's write (a record's
    /// `put_record`, which makes a record a list and refuses one that
    /// holds a value), which could refuse it or put back something else.
    pub(crate) fn roll_back(&mut self, journal: Journal) {
        // The record lists, the index entries a record moved between and
        // the counts are nodes the journal kept before the record's own
        // undo, so they are put back after it, as they were.
        for undo in journal.undo.into_iter().rev() {
            match undo {
                Undo::Node(path, old) => {
                    let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
                    match old {
                        Some(node) => self.root.put(&segments, node),
                        None => {
                            self.root.remove(&segments);
                        }
                    }
                }
            }
        }
        // The derived state from before the change, its verified-index
        // marks with it, and the bases.
        if let Some(derived) = journal.schema {
            self.derived = derived;
        }
        if let Some(bases) = journal.bases {
            self.bases = bases;
        }
        // Catalog members put back are a change readers of them must see,
        // as their replacement was (a server script session's schema).
        self.generation += 1;
        // The accounts are those of the tree put back: the derived state
        // put back holds the ones from before the change, decoded before
        // its first change of them; one that kept none never had its
        // accounts replaced (`Store::follow_accounts`).
        self.accounts_at = self.generation;
        self.dirty = journal.was_dirty;
        self.root.push = journal.root_push;
    }

    /// The file's schema as last read.
    pub fn catalog(&self) -> &Catalog {
        self.derived.catalog()
    }

    /// The state readers need besides the tree ([`Derived`]).
    pub(crate) fn derived(&self) -> &Arc<Derived> {
        &self.derived
    }

    /// The tree itself, for the engine's check of an operation's writes
    /// (`engine::checking`).
    #[cfg(debug_assertions)]
    pub(crate) fn tree(&self) -> &OwnedNode {
        &self.root
    }

    /// The store's version, which views of it read at.
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    /// The tree as a view (`engine::TreeView`), at the store's version.
    pub(crate) fn tree_view(&self) -> TreeView<'_> {
        TreeView::new(&self.root, self.version)
    }

    /// What reads left waiting for a write ([`Waiting`]).
    pub(crate) fn waiting(&self) -> &Waiting {
        &self.waiting
    }

    /// The store is being taken for writing: views from now on read a new
    /// version.
    pub(crate) fn begin_writing(&mut self) {
        self.version += 1;
    }

    /// The order of the parts of the file's stored dates.
    pub fn date_order(&self) -> DateOrder {
        self.derived.date_order()
    }

    /// The node at `path`, if present.
    pub fn node(&self, path: &[&[u8]]) -> Option<&OwnedNode> {
        self.root.at(path)
    }

    /// Whether `table` (a one-segment key) is a base table of the file.
    pub fn has_table(&self, table: &[u8]) -> bool {
        self.derived.has_table(table)
    }

    /// The data type of `field` in `table`, if the field exists.
    pub fn field_type(&self, table: &[u8], field: &[u8]) -> Option<DataType> {
        self.derived.field_type(table, field)
    }

    /// How many repetitions `field` of `table` has (1 when unknown).
    fn repetitions(&self, table: &[u8], field: &[u8]) -> u16 {
        self.derived.repetitions(table, field)
    }

    /// The repetitions `field` of `table`'s definition gives, if it reads.
    fn defined_repetitions(&self, table: &[u8], field: &[u8]) -> Option<u16> {
        self.derived.defined_repetitions(table, field)
    }

    /// The value-index keys of `text` in `field` of `table`, a field of
    /// `data_type`, as this file's indexes hold them
    /// ([`Derived::value_keys`]).
    pub fn value_keys(
        &self,
        table: &[u8],
        field: &[u8],
        data_type: DataType,
        text: &str,
    ) -> Vec<Vec<u8>> {
        self.derived.value_keys(table, field, data_type, text)
    }

    /// The form `field` of `table`, of `data_type`, is written in when its
    /// index is built and stored ([`derived::written_form`]).
    fn written_form(&self, table: &[u8], field: &[u8], data_type: DataType) -> Option<TextKeys> {
        derived::written_form(&self.tree_view(), &self.derived, table, field, data_type)
            .expect("the file engine's tree never fails a read")
    }

    /// The last record id issued in `table` (`[T, 00]`, 0 when absent).
    pub fn last_record_id(&self, table: &[u8]) -> u64 {
        self.node(&[table, &[keys::LAST_RECORD_ID]])
            .and_then(|n| n.value.as_deref())
            .and_then(|v| v.split_first())
            .filter(|(&len, segment)| usize::from(len) == segment.len())
            .and_then(|(_, segment)| serial::decode(segment))
            .unwrap_or(0)
    }

    /// A field's next serial value (op72), read and possibly replaced or
    /// advanced, outside a journal (a test's; op72 itself goes through its
    /// transaction, `writes::get_serial`); returns the value before the
    /// update. `None` when the field
    /// does not exist, or when the new value cannot go beneath its
    /// definition as the tree is (a definition that holds a value), which
    /// changes nothing.
    #[cfg(test)]
    pub fn serial_value(
        &mut self,
        table: &[u8],
        field: &[u8],
        replace: Option<&str>,
        increment: Option<i32>,
    ) -> Option<String> {
        self.field_type(table, field)?;
        let path: [&[u8]; 5] = [
            table,
            &[keys::FIELDS],
            &[keys::FIELD_DEFINITIONS],
            field,
            &[keys::SERIAL_VALUE],
        ];
        let current = self
            .node(&path)
            .and_then(cell_text)
            .unwrap_or_else(|| "1".to_string());
        let next = match (replace, increment) {
            (Some(value), _) => Some(value.to_string()),
            (None, Some(by)) => Some(increment_serial(&current, by)),
            (None, None) => None,
        };
        if let Some(next) = next {
            // Only an existing field definition gets a serial node, and only
            // one the tree can take it under.
            if self.node(&path[..4]).is_some() {
                let leaf = OwnedNode::leaf(vec![keys::SERIAL_VALUE], om_scsu::encode_scsu(&next));
                let refused = put_refusals(&self.root, &path[..4], &leaf, 1);
                if !refused.is_empty() {
                    warn!(
                        "{}: serial value not set: {}",
                        self.name,
                        describe(&refused)
                    );
                    return None;
                }
                self.root.put(
                    &path,
                    OwnedNode::leaf(Vec::new(), om_scsu::encode_scsu(&next)),
                );
                self.dirty = true;
            }
        }
        Some(current)
    }

    /// Why a store of `data` into the library at `path` (or, with `member`,
    /// an adjustment of that member's count by its delta) is refused in the
    /// tree as it is ([`library::refusal`]), for a log line; `None` when
    /// the write is safe.
    fn library_refusal(
        &self,
        path: &[&[u8]],
        data: Option<&BinaryData>,
        member: Option<(&[u8], i32)>,
    ) -> Option<String> {
        library::refusal(&self.tree_view(), path, data, member)
            .expect("the file engine's tree never fails a read")
    }

    /// A member of the library at `path`.
    pub fn library_member(&self, path: &[&[u8]], member: &[u8]) -> Option<&OwnedNode> {
        library::member(self.node(path)?, member)
    }

    /// The member of `table`'s library a container field's stored text
    /// names (containers.md 1.4), and its key.
    fn named_member(&self, table: &[u8], text: &str) -> Option<(Vec<u8>, &OwnedNode)> {
        let member = containers::reference(text)?;
        let node = self.library_member(&[table, &[LIBRARY]], &member)?;
        Some((member, node))
    }

    /// A container field's value of `table` as calculations see it, from
    /// its stored text: the file name of the library member it names, the
    /// member referenced for its data ([`Store::member_data`]), which is
    /// read only when a function needs it. Text that names no member of the
    /// library (a reference the library lost) stays the reference alone,
    /// without data.
    pub fn container(&self, table: &[u8], text: &str) -> om_calc::Container {
        let table_id = be_uint(table).unwrap_or(0);
        self.named_member(table, text)
            .and_then(|(member, node)| Some(MemberInfo::read(node)?.value(table_id, &member)))
            .unwrap_or_else(|| om_calc::Container {
                text: om_calc::Text::plain(text),
                ..Default::default()
            })
    }

    /// The data of member `member` of `table`'s library ([`containers::read`]:
    /// every stream, whether they are intact).
    pub fn member_data(
        &self,
        table: &[u8],
        member: &[u8],
    ) -> Option<om_calc::eval::StoredContainer> {
        containers::read(self.library_member(&[table, &[LIBRARY]], member)?)
    }

    /// The text form of a container field's value: the file name of the
    /// member its stored text names (execute-sql.md 8.1), or the text
    /// itself when it names none.
    pub fn container_name(&self, table: &[u8], text: &str) -> String {
        match self.named_member(table, text) {
            Some((_, member)) => MemberInfo::read(member).map(|i| i.name).unwrap_or_default(),
            None => text.to_string(),
        }
    }

    /// What became of the member keys a request's GenerateMemberKey issued
    /// (each catalog with its id), asked once the request submitted its
    /// own write ([`derived::issued_keys`], read through the store's tree).
    pub fn issued_keys(&self, issued: &[(Vec<Vec<u8>>, u64)]) -> IssuedKeysAre<'_> {
        derived::issued_keys(&self.tree_view(), self.writes_refused(), issued)
            .expect("the file engine's tree never fails a read")
    }

    /// Issue the next member id and modification count of the catalog at
    /// `catalog` ([`derived::issue_member_key`]); op86 (`engine::schema`)
    /// stores them.
    pub fn issue_member_key(&self, catalog: &[Vec<u8>]) -> Option<(u64, u64)> {
        derived::issue_member_key(&self.tree_view(), &self.waiting, &self.name, catalog)
            .expect("the file engine's tree never fails a read")
    }

    /// Whether GenerateMemberKey issued ids not yet written.
    pub fn has_issued_member_keys(&self) -> bool {
        self.waiting.has_member_keys()
    }

    /// Take the member ids and modification counts GenerateMemberKey
    /// issued and nobody wrote yet, by catalog, for
    /// op86 (`engine::schema`): they are no longer waiting.
    pub fn take_issued_member_keys(&mut self) -> Vec<MemberKey> {
        self.waiting.take_member_keys()
    }

    /// Put `keys`, taken by [`Store::take_issued_member_keys`] and not
    /// written, back among those waiting: a write that took them was left
    /// by a panic before it wrote them.
    pub fn put_back_member_keys(&mut self, keys: Vec<MemberKey>) {
        self.waiting.put_back_member_keys(keys);
    }

    /// Why putting `placed` (named by its own segment) beneath `parents`
    /// would change a value it does not name or leave what the file cannot
    /// hold, in the tree as it is (`put_refusals`), for a log line. The node
    /// is checked where it is, not copied.
    fn put_refusal(&self, parents: &[&[u8]], placed: &OwnedNode) -> Option<String> {
        let refused = put_refusals(&self.root, parents, placed, 3);
        (!refused.is_empty()).then(|| describe(&refused))
    }

    /// One write of an operation's transaction (`engine::Transaction`):
    /// `node` put at `path`, replacing whatever is there and everything
    /// under it, as `OwnedNode::put` puts it, or, with `None`, the node at
    /// `path` and everything under it removed. What it replaces, and the
    /// parents a put creates, go into `journal`. A put the file cannot hold
    /// there (`put_refusals`) is refused, for a log line, and changes
    /// nothing, unless it is made unchecked ([`Writing::unchecked`]); so is
    /// a write at the empty path, always. A write that would leave
    /// the tree as it is (the same node put where it is, a missing node
    /// removed) is no change: nothing goes into `journal`, and the tree
    /// does not count as changed for it. Otherwise the tree then has
    /// changes the file on disk lacks, the verified-index marks the write
    /// can affect are forgotten ([`Store::forget_verified`]) unless it is a
    /// commit's own upkeep ([`Writing::upkeep`]), and the result
    /// ([`Written`]) says what changed; `None` for no change. A record a
    /// commit writes is a change even when it is the node there
    /// ([`Writing::counted`]).
    pub(crate) fn write_in(
        &mut self,
        journal: &mut Journal,
        path: &[Vec<u8>],
        node: Option<OwnedNode>,
        how: Writing,
    ) -> Result<Option<Written>, String> {
        let Some(last) = path.last() else {
            return Err("a write at the root".into());
        };
        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        let mut feeds = feeds_derived(path);
        let mut from = path.len();
        match node {
            Some(node) => {
                let placed = OwnedNode {
                    segment: last.clone(),
                    ..node
                };
                if !how.unchecked {
                    if let Some(reason) = self.put_refusal(&segments[..segments.len() - 1], &placed)
                    {
                        return Err(reason);
                    }
                }
                // The same node where it is, with every parent a list
                // already. The root's own list flag is not content: the
                // writer writes its children only, and a file loaded from
                // disk has it clear, as no slot names the root.
                let ancestor = self.changed_ancestor(path);
                if ancestor.is_none() && self.root.at(&segments) == Some(&placed) && !how.counted {
                    return Ok(None);
                }
                // A put below what the derived state leaves out (a field's
                // deferred work) still changes what it reads when it
                // creates a parent, or turns one into a list. A commit's
                // upkeep writes beneath a table's records, record list and
                // indexes: a parent it makes or turns into a list there
                // (the table's node, when the tree has none) holds no field
                // catalog `[T, 03]` and nothing else the derived state reads
                // (`derived::read_catalog`), and the commit never read the
                // schema again for it, nor forgot the marks.
                if let Some(depth) = ancestor {
                    if !how.upkeep {
                        feeds |= feeds_derived(&path[..depth]);
                    }
                    from = depth;
                }
                journal.replace(&mut self.root, path.to_vec(), placed);
            }
            None => {
                if self.root.at(&segments).is_none() {
                    return Ok(None);
                }
                journal.take(&mut self.root, path.to_vec());
            }
        }
        self.dirty = true;
        if !how.upkeep {
            self.forget_verified(Some(journal), path);
        }
        if feeds {
            // Who read what the schema derives from reads it again: the
            // accounts follow the count, and every verified-index mark is
            // checked again.
            self.generation += 1;
            self.forget_marks(Some(journal));
        }
        Ok(Some(Written { feeds, from }))
    }

    /// The length of the shortest proper prefix of `path` whose node a put
    /// at `path` creates or changes, if any: as `OwnedNode::ensure` passes
    /// through, a missing parent is created and one that is not a list yet
    /// becomes one (as [`Journal`]'s `save_parents` keeps them).
    fn changed_ancestor(&self, path: &[Vec<u8>]) -> Option<usize> {
        let mut node = &self.root;
        for (depth, segment) in path.iter().enumerate().take(path.len().saturating_sub(1)) {
            match node.child(segment) {
                Some(child) if child.push => node = child,
                _ => return Some(depth + 1),
            }
        }
        None
    }

    /// Forget the verified-index marks and the kept counts
    /// (`derived::Marks`, `derived::Counts`) a write at `path` that is not
    /// a commit's own upkeep (`engine::records`) can make wrong, the counts
    /// by the marks' rules: at, above or below a table's records `[T, 05]`
    /// or its record list `[T, 0d]`, or
    /// at or above its indexes `[T, 01]` and a field's `[T, 01, F]`, a mark
    /// of that table or field; at or below a field's postings, value
    /// `[T, 01, F, 00]` or word `[T, 01, F, 01]`, a mark of that index. The
    /// agreement check reads the postings and the records alone, so a
    /// field's counts `[T, 01, F, 10]` and `[T, 01, F, 11]`, a serial value,
    /// a library member and the rest of a table touch no mark. A commit
    /// keeps its marks itself, and a change of the schema forgets them all
    /// through the generation.
    fn forget_verified(&mut self, journal: Option<&mut Journal>, path: &[Vec<u8>]) {
        let Some((table, rest)) = path.split_first() else {
            self.forget_marks(journal);
            return;
        };
        /// What a write can make wrong: a table's marks, a field's, one
        /// index's.
        enum Scope<'p> {
            Table,
            Field(&'p [u8]),
            Index(&'p [u8], u8),
        }
        let is = |segment: &[u8], key: u8| segment == [key];
        let scope = match rest {
            [] => Scope::Table,
            [list, ..] if is(list, keys::RECORDS) || is(list, keys::RECORD_IDS) => Scope::Table,
            [indexes] if is(indexes, keys::INDEXES) => Scope::Table,
            [indexes, field] if is(indexes, keys::INDEXES) => Scope::Field(field),
            [indexes, field, index, ..] if is(indexes, keys::INDEXES) => match index.as_slice() {
                [kind @ (keys::VALUE_INDEX | keys::WORD_INDEX)] => Scope::Index(field, *kind),
                // The counts, `10` and `11`, and anything else under the
                // field's index node.
                _ => return,
            },
            // A serial value, a library member, the field catalog (the
            // generation forgets all for that) and the rest of a table.
            _ => return,
        };
        // Only a table has marks and counts.
        if (self.derived.marks().is_empty() && self.derived.counts().is_empty())
            || !be_uint(table).is_some_and(|t| t >= 0x8000)
        {
            return;
        }
        let affected = |(t, f, kind): &IndexId| {
            t == table
                && match scope {
                    Scope::Table => true,
                    Scope::Field(field) => f.as_slice() == field,
                    Scope::Index(field, index) => f.as_slice() == field && *kind == index,
                }
        };
        let counted = self.derived.counts().keys().any(affected);
        if !self.derived.marks().keys().any(affected) && !counted {
            return;
        }
        let mut marks = self.derived.marks().clone();
        marks.retain(|id, _| !affected(id));
        let mut counts = self.derived.counts().clone();
        counts.retain(|id, _| !affected(id));
        if let Some(journal) = journal {
            journal.schema_from(&self.derived);
        }
        self.derived = Arc::new(self.derived.with_marks(marks).with_counts(counts));
    }

    /// Keep the verified-index mark of index `id`, that it agrees with its
    /// records or not, in the derived state of the version, the state from
    /// before the change's first change of it kept in `journal`
    /// (`engine::Transaction::mark_index`).
    pub(crate) fn keep_mark(&mut self, journal: &mut Journal, id: IndexId, agrees: bool) {
        if self.derived.marks().get(&id) == Some(&agrees) {
            return;
        }
        let mut marks = self.derived.marks().clone();
        marks.insert(id, agrees);
        self.keep_marks(Some(journal), marks);
    }

    /// Keep the counts of index `id` (its entries' records together and its
    /// entries, [`Counts`]) in the derived state of the version, the state
    /// from before the change's first change of it kept in `journal`
    /// (`engine::Transaction::keep_counts`).
    pub(crate) fn keep_counts(&mut self, journal: &mut Journal, id: IndexId, counts: (u64, u64)) {
        if self.derived.counts().get(&id) == Some(&counts) {
            return;
        }
        let mut kept = self.derived.counts().clone();
        kept.insert(id, counts);
        journal.schema_from(&self.derived);
        self.derived = Arc::new(self.derived.with_counts(kept));
    }

    /// Forget every verified-index mark and every index's counts: a change
    /// of what the derived state reads, op73's field work.
    fn forget_marks(&mut self, journal: Option<&mut Journal>) {
        if self.derived.marks().is_empty() && self.derived.counts().is_empty() {
            return;
        }
        if let Some(journal) = journal {
            journal.schema_from(&self.derived);
        }
        self.derived = Arc::new(
            self.derived
                .with_marks(Marks::new())
                .with_counts(Counts::new()),
        );
    }

    /// Keep `marks` as the verified-index marks of the version, in its
    /// derived state, the derived state before the change's first change
    /// of it kept in `journal`, so a roll-back puts the marks back with it.
    fn keep_marks(&mut self, journal: Option<&mut Journal>, marks: Marks) {
        if let Some(journal) = journal {
            journal.schema_from(&self.derived);
        }
        self.derived = Arc::new(self.derived.with_marks(marks));
    }

    /// The derived state read again after writes that reach it
    /// ([`Store::write_in`]), the state before them kept in `journal`.
    pub(crate) fn schema_changed_in(&mut self, journal: &mut Journal) {
        journal.schema_from(&self.derived);
        self.reread_catalog();
    }

    /// The bases of stored calculations of the version the tree holds
    /// ([`Bases`]).
    pub(crate) fn bases(&self) -> &Arc<Bases> {
        &self.bases
    }

    /// Set the basis of `table`'s stored calculations to `basis` (`None`:
    /// it has none), the bases before the change's first write of them
    /// kept in `journal`: a write of the version's own state, as a tree
    /// write is one of its tree (docs/server-storage.md 5, "The basis of
    /// stored calculations"). A basis set to what it is is no change.
    /// Returns whether it changed.
    pub(crate) fn set_basis_in(
        &mut self,
        journal: Option<&mut Journal>,
        table: &[u8],
        basis: Option<TableBasis>,
    ) -> bool {
        if self.bases.get(table) == basis.as_ref() {
            return false;
        }
        if let Some(journal) = journal {
            journal.bases.get_or_insert_with(|| self.bases.clone());
        }
        let bases = Arc::make_mut(&mut self.bases);
        match basis {
            Some(basis) => bases.insert(table.to_vec(), basis),
            None => bases.remove(table),
        };
        true
    }

    /// Put `node` at `path` as op13 does, for tests that set a tree up:
    /// whether it was stored (`Self::write_in`).
    #[cfg(test)]
    pub fn put_subtree(&mut self, path: &[Vec<u8>], node: OwnedNode) -> bool {
        let mut journal = self.begin_commit();
        let stored = self
            .write_in(&mut journal, path, Some(node), Writing::default())
            .is_ok();
        if stored {
            // Read again, as after any upload, whatever the path.
            self.generation += 1;
            self.forget_marks(Some(&mut journal));
            self.schema_changed_in(&mut journal);
        }
        stored
    }

    fn reread_catalog(&mut self) {
        let view = self.tree_view();
        let derived = derived::read_catalog(&view)
            .map_err(|e| e.to_string())
            .and_then(|catalog| {
                self.derived
                    .with_catalog(&view, catalog)
                    .map_err(|e| e.to_string())
            });
        match derived {
            Ok(derived) => self.derived = Arc::new(derived),
            Err(e) => warn!("re-reading the schema after a change: {e}"),
        }
    }

    /// Decode the file's accounts again ([`derived::read_accounts`]) when
    /// the schema generation moved since they were: a change of the
    /// security catalog moves it, as every schema change does, and the
    /// accounts are decoded again at the end of the operation that moved
    /// it, before its save, as the store's write lock is still held
    /// (`FileEngine::submit`; `hosting::StoreWriteGuard` for a write
    /// outside an operation). The derived state that held the accounts is
    /// kept in `journal` first, so that a roll-back puts back the accounts
    /// from before the operation with the rest of it ([`Store::roll_back`]).
    pub(crate) fn follow_accounts(&mut self, journal: Option<&mut Journal>) {
        if self.accounts_at == self.generation {
            return;
        }
        if let Some(journal) = journal {
            journal.schema_from(&self.derived);
        }
        let accounts = derived::read_accounts(&self.tree_view());
        self.derived = Arc::new(self.derived.with_accounts(self.version, accounts));
        self.accounts_at = self.generation;
    }

    /// op73: do the field work the client listed in `[T, 03, 01, fd]` and
    /// clear the list (schema-path.md 7.2): drop the values of deleted
    /// fields (releasing container data), recompute the stored calculations
    /// the change made stale ([`recalc`]; `environment` gives what `Get`
    /// answers, `unique_id` the unique ids of container data a calculation
    /// made), and delete or build field indexes. A field defined as
    /// indexed that has no index yet gets one too: how FileMaker Pro has a
    /// new table's indexes built is not established (schema-path.md 12.1).
    /// Everything happens in memory under the caller's write lock; the
    /// caller's one save then writes it all or, if the server stops first,
    /// nothing (the work list stays in the file for [`Store::recover`]).
    /// With a `journal` (op73) every change goes into it, so a save that
    /// fails takes it all back: each record as it was before its first
    /// change, the work list, global values, indexes and library entries
    /// replaced or removed, and the table's basis; the log lines that say
    /// what changed wait in it too. Without one (a test's) the changes are
    /// made in place.
    /// Returns whether anything changed; or why nothing was done
    /// ([`NotUpdated`]): on a file hosted read-only, or work that cannot be
    /// done, which is kept, and which the engine then holds the file
    /// read-only for ([`WorkKept`]).
    pub fn update_table(
        &mut self,
        mut journal: Option<&mut Journal>,
        table: &[u8],
        environment: &mut dyn FnMut() -> RecordEnvironment,
        unique_id: &mut dyn FnMut() -> [u8; 16],
    ) -> Result<bool, NotUpdated> {
        if self.is_read_only() {
            return Err(NotUpdated::ReadOnly);
        }
        let Some(definition) = be_uint(table)
            .and_then(|t| self.derived.catalog().table(t))
            .cloned()
        else {
            return Ok(false);
        };
        let (work, basis, retyped) = match self.planned_work(table, &definition) {
            Ok(planned) => planned,
            Err(reason) => {
                warn!(
                    "{}: table {table:02x?}: deferred work kept, hosting read-only: {reason}",
                    self.name
                );
                return Err(NotUpdated::Kept(WorkKept(reason)));
            }
        };
        let stale = recalc::changed_fields(self.bases.get(table), &basis, &work);
        let list = Self::deferred_path(table);
        let mut changed = match journal.as_deref_mut() {
            Some(journal) => {
                let list = list.iter().map(|s| s.to_vec()).collect();
                journal.take(&mut self.root, list)
            }
            None => self.root.remove(&list).is_some(),
        };
        // Every field the work names keeps its own cells: a field deleted in
        // the same edit is no longer in the catalog, and its key may read as
        // another's repetition (`repetition_cells`).
        let mut named: BTreeSet<Vec<u8>> = work.iter().map(|(field, _)| field.clone()).collect();
        if let Some(old) = self.bases.get(table) {
            named.extend(old.keys().map(|id| uint_segment(*id)));
        }
        let mut removed = BTreeMap::new();
        for (field, bits) in &work {
            if bits & deferred::REMOVES_VALUES != 0 {
                // For a repetition cut, the preflight checked the new
                // maximum. A delete or type change removes all repetitions.
                let from = if bits & deferred::FEWER != 0 && bits & deferred::DELETE == 0 {
                    self.repetitions(table, field).saturating_add(1)
                } else {
                    1
                };
                let container = bits & deferred::CONTAINER != 0;
                let values = (from, container);
                if bits & deferred::GLOBAL != 0 {
                    let journal = journal.as_deref_mut();
                    self.drop_global_value(journal, table, field, values, &named, &mut removed);
                } else {
                    let journal = journal.as_deref_mut();
                    self.drop_field_values(journal, table, field, values, &named, &mut removed);
                }
                changed = true;
            }
            // The values left are rewritten as dates or timestamps, after
            // the repetitions above a reduced maximum went (7.2, step 3;
            // 7.2.1): no deleted value, no container's, and not a global's,
            // which is not in the records the rewrite walks.
            let kept = bits & (deferred::DELETE | deferred::CONTAINER | deferred::GLOBAL) == 0;
            if kept && bits & (deferred::TO_DATE | deferred::TO_TIMESTAMP) != 0 {
                let timestamp = bits & deferred::TO_TIMESTAMP != 0;
                let journal = journal.as_deref_mut();
                changed |= self.convert_field_values(
                    journal,
                    table,
                    field,
                    timestamp,
                    &named,
                    environment,
                );
            }
            if bits & (deferred::DELETE | deferred::DROP_INDEX) != 0 {
                let index = [table, &[keys::INDEXES], field.as_slice()];
                changed |= match journal.as_deref_mut() {
                    Some(journal) => {
                        let index = index.iter().map(|s| s.to_vec()).collect();
                        journal.take(&mut self.root, index)
                    }
                    None => self.root.remove(&index).is_some(),
                };
            }
        }
        if journal.is_some() {
            entry();
        }
        // A basis is only ever of a table the version holds: a table the
        // catalog names without its tree `[T]` has none (`Store::load`).
        let basis = self.node(&[table]).is_some().then_some(basis);
        self.set_basis_in(journal.as_deref_mut(), table, basis);
        for field in &retyped {
            let journal = journal.as_deref_mut();
            changed |= self.drop_retyped_cells(journal, table, *field, &named);
        }
        if !removed.is_empty() {
            let naming = self.naming_cells(table, &work, &named);
            self.release_containers(journal.as_deref_mut(), table, removed, &naming);
        }
        let recomputed = if stale.is_empty() {
            Vec::new()
        } else {
            self.recalculate(
                journal.as_deref_mut(),
                table,
                &definition,
                &stale,
                (&work, &named),
                (environment, unique_id),
            )
        };
        changed |= !recomputed.is_empty();
        let mut rebuild: BTreeSet<Vec<u8>> = work
            .iter()
            .filter(|(_, bits)| bits & deferred::BUILD_INDEX != 0 && bits & deferred::DELETE == 0)
            .map(|(field, _)| field.clone())
            .collect();
        // A field whose type changed is keyed anew in every index it has.
        // `0x10` names an index the definition asks for; one a query built
        // on demand (`store_indexes`) sets no option bit, so it
        // would keep the old type's keys (#441).
        rebuild.extend(
            work.iter()
                .filter(|(field, bits)| {
                    bits & deferred::CONVERT != 0
                        && bits & deferred::DELETE == 0
                        && self.node(&[table, &[keys::INDEXES], field]).is_some()
                })
                .map(|(field, _)| field.clone()),
        );
        // A recomputed field's index follows its new values.
        rebuild.extend(
            recomputed
                .iter()
                .map(|f| uint_segment(*f))
                .filter(|f| self.node(&[table, &[keys::INDEXES], f]).is_some()),
        );
        let fields: Vec<(Vec<u8>, DataType, u32)> = self
            .node(&[table, &[keys::FIELDS], &[keys::FIELD_DEFINITIONS]])
            .map(|n| {
                n.children
                    .iter()
                    .filter_map(|member| {
                        let field = definition.field(be_uint(&member.segment)?)?;
                        let options = field.options.get(8..12)?.try_into().ok()?;
                        Some((
                            member.segment.clone(),
                            field.data_type,
                            u32::from_be_bytes(options),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (field, data_type, options) in fields {
            let index = self.node(&[table, &[keys::INDEXES], &field]);
            // The indexes the field is defined with, and those it has (a
            // query may have built one on demand).
            let has = |a: u8, b: u8| {
                index.is_some_and(|i| i.child(&[a]).is_some() || i.child(&[b]).is_some())
            };
            let value =
                options & VALUE_INDEX_OPTION != 0 || has(keys::VALUE_INDEX, keys::VALUE_COUNTS);
            let word = options & WORD_INDEX_OPTION != 0 || has(keys::WORD_INDEX, keys::WORD_COUNTS);
            let missing = index.is_none();
            if rebuild.contains(&field) || (missing && (value || word)) {
                let journal = journal.as_deref_mut();
                self.build_index(journal, table, &field, data_type, (value, word));
                changed = true;
            }
        }
        self.dirty |= changed;
        if changed {
            self.generation += 1;
            self.forget_marks(journal);
        }
        Ok(changed)
    }

    /// `f` of the catalogs a calculation of `table` reads and of the file's
    /// calculation schema ([`derived::with_calc_inputs`]); `None` when they
    /// cannot be read.
    fn with_calc_inputs<R>(
        &self,
        table: &[u8],
        f: impl FnOnce(&KeyTree<'_>, &om_data::host::CalcSchema) -> R,
    ) -> Option<R> {
        derived::with_calc_inputs(&self.tree_view(), &self.derived, table, f)
            .expect("the file engine's tree never fails a read")
    }

    /// The evaluator of a custom privilege set's formula `code` limiting a
    /// record action on base table `table` ([`derived::record_limit`]), for
    /// a test (a commit reads it through its transaction).
    #[cfg(test)]
    pub(crate) fn record_limit(
        &self,
        table: &[u8],
        code: &[u8],
    ) -> Result<om_data::rules::recalc::RecordLimit, String> {
        derived::record_limit(&self.tree_view(), &self.derived, table, code)
            .expect("the file engine's tree never fails a read")
    }

    /// Recompute the stored calculations of `table` that the fields in
    /// `stale` make stale, on every record (schema-path.md "Implementation
    /// notes (recalculation)"). A calculation this server cannot evaluate,
    /// and a record on which one fails, keep their values; both are
    /// logged. Returns the calculations recomputed.
    fn recalculate(
        &mut self,
        mut journal: Option<&mut Journal>,
        table: &[u8],
        definition: &om_hbam::Table,
        stale: &BTreeSet<u64>,
        deferred: DeferredFieldWork<'_>,
        (environment, unique_id): Draws<'_>,
    ) -> Vec<u64> {
        let Some(plan) = self.with_calc_inputs(table, |tree, calc| {
            Recalculation::plan(definition, tree, calc, stale)
        }) else {
            warn!(
                "{}: table {table:02x?}: the field catalog could not be read; \
                 stored calculations were not recomputed",
                self.name
            );
            return Vec::new();
        };
        for skipped in plan.skipped() {
            warn!(
                "{}: table {:?}: stored calculation {:?} was not recomputed, its values \
                 are left as they were: {}",
                self.name, definition.name, skipped.name, skipped.reason
            );
        }
        if plan.is_empty() {
            return Vec::new();
        }
        let fields = plan.fields();
        // Calculations read container data from the table's library, set
        // aside (not copied) while the records are rewritten, and put back
        // whatever happens.
        let library = self
            .root
            .remove(&[table, &[LIBRARY]])
            .map(std::sync::Arc::new);
        let reader = library.as_ref().map(|library| {
            std::sync::Arc::new(LibraryContainers {
                table: be_uint(table).unwrap_or(0),
                library: std::sync::Arc::clone(library),
            })
        });
        let mut with_containers = || {
            let mut environment = environment();
            if let Some(reader) = &reader {
                environment.containers = Some(reader.clone());
            }
            environment
        };
        let mut before_change = |record: &OwnedNode| {
            if let Some(journal) = journal.as_deref_mut() {
                journal.save_record(table, record);
            }
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match self.root.at_mut(&[table, &[keys::RECORDS]]) {
                Some(records) => recalc::recompute_records(
                    records,
                    &plan,
                    &mut with_containers,
                    &mut before_change,
                ),
                None => recalc::Outcome::default(),
            }
        }));
        drop(reader);
        if let Some(library) = library {
            let node = std::sync::Arc::try_unwrap(library).unwrap_or_else(|l| (*l).clone());
            self.root.put(&[table, &[LIBRARY]], node);
        }
        let outcome = outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        // The library is back: container results go into it, each release
        // held to the references the table's cells make
        // ([`Self::naming_cells`]).
        if !outcome.containers.is_empty() {
            let mut naming = self.naming_cells(table, deferred.0, deferred.1);
            for (record, cells) in &outcome.containers {
                self.store_recomputed_containers(
                    journal.as_deref_mut(),
                    table,
                    record,
                    cells,
                    &definition.name,
                    &mut naming,
                    unique_id,
                );
            }
        }
        for (field, (records, first)) in &outcome.failed {
            let name = definition.field(*field).map_or("", |f| f.name.as_str());
            warn!(
                "{}: table {:?}: stored calculation {name:?} failed on {records} record(s), \
                 whose values are left as they were: {first}",
                self.name, definition.name
            );
        }
        if outcome.exhausted > 0 {
            warn!(
                "{}: table {:?}: {} record(s) keep their old stored calculation values: \
                 their modification count is the largest a serial key holds",
                self.name, definition.name, outcome.exhausted
            );
        }
        let names: Vec<&str> = fields
            .iter()
            .filter_map(|f| definition.field(*f).map(|f| f.name.as_str()))
            .collect();
        note(
            &self.name,
            journal,
            format!(
                "table {:?}: recomputed {names:?} on {} record(s), {} changed",
                definition.name, outcome.records, outcome.changed
            ),
        );
        self.dirty |= outcome.changed > 0;
        fields
    }

    /// Drop, in every record of `table`, the cells of `field`, whose type
    /// changed to container in this change: they hold values of the old
    /// type, which name no member they counted, so they are not counted
    /// as references either (`recalc::retyped_to_container`). A record that
    /// lost one counts one more modification; one whose count cannot
    /// advance loses it too (it is not a container value), logged.
    /// Returns whether a record changed.
    fn drop_retyped_cells(
        &mut self,
        mut journal: Option<&mut Journal>,
        table: &[u8],
        field: u64,
        named: &BTreeSet<Vec<u8>>,
    ) -> bool {
        let key = uint_segment(field);
        let mut cells = self.repetition_cells(table, &key, named);
        cells.insert(key);
        let Some(records) = self.root.at_mut(&[table, &[keys::RECORDS]]) else {
            return false;
        };
        let mut changed = false;
        let mut exhausted = 0usize;
        for record in &mut records.children {
            if !record.children.iter().any(|c| cells.contains(&c.segment)) {
                continue;
            }
            if let Some(journal) = journal.as_deref_mut() {
                journal.save_record(table, record);
            }
            let before = record.children.len();
            record
                .children
                .retain(|cell| !cells.contains(&cell.segment));
            if record.children.len() != before {
                changed = true;
                if modcount::bump(record, 1).is_none() {
                    exhausted += 1;
                }
            }
        }
        if exhausted > 0 {
            warn!(
                "{}: table {table:02x?} field {field}: {exhausted} record(s) lost the old \
                 values of a field changed to container without counting the change: their \
                 modification count is the largest a serial key holds",
                self.name
            );
        }
        self.dirty |= changed;
        changed
    }

    /// Store the container results `cells` the recompute computed for
    /// record `record` of `table` (its key under `[T, 05]`), as a server
    /// script's commit stores container data (containers.md,
    /// "Implementation notes (OpenMaker Server scripts)"): a member of the
    /// table's library the value names takes one more reference, data
    /// (another table's member's, or data a calculation made) is stored as
    /// a member, or counts one more reference to a member with the same
    /// data, and text is the cell's text; a member a cell no longer names
    /// is released (deleted at 0). When the library would refuse a write,
    /// the record keeps its container values, logged.
    ///
    /// `naming` tracks surviving cells, including retained text in the
    /// form of a member reference. Releases cannot spend the references
    /// reserved for those cells or for this record's new results.
    /// `naming` follows the record's change only once storage succeeds.
    #[allow(clippy::too_many_arguments)]
    fn store_recomputed_containers(
        &mut self,
        outer: Option<&mut Journal>,
        table: &[u8],
        record: &[u8],
        cells: &BTreeMap<u64, ContainerResult>,
        name: &str,
        naming: &mut BTreeMap<Vec<u8>, i64>,
        unique_id: &mut dyn FnMut() -> [u8; 16],
    ) {
        let path: [&[u8]; 3] = [table, &[keys::RECORDS], record];
        let Some(old) = self.node(&path).cloned() else {
            return;
        };
        let mut new = old.clone();
        let mut journal = self.begin_commit();
        // Added cells, removed names, and additions already counted by storage.
        let mut references: BTreeMap<Vec<u8>, (i32, i32, i32)> = BTreeMap::new();
        // A panic part way (in a library write, or the draw of a new
        // member's unique id) takes back what this record's own journal
        // holds before it goes on, as the operation's does with its own.
        self.guarded(&mut journal, |store, journal| {
            for (cell, result) in cells {
                let key = uint_segment(*cell);
                if let Some(member) = old.child(&key).and_then(member_key) {
                    references.entry(member).or_default().1 += 1;
                }
                let text = match result {
                    ContainerResult::Empty => None,
                    ContainerResult::Text(text) => Some(text.clone()),
                    ContainerResult::Data(value) => {
                        let Some((member, stored)) =
                            store.recomputed_member(journal, table, value, unique_id)
                        else {
                            journal.refused.get_or_insert_with(|| {
                                "the container value has no data to store".to_string()
                            });
                            break;
                        };
                        let (added, _, counted) = references.entry(member.clone()).or_default();
                        *added += 1;
                        if stored {
                            *counted += 1;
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
            if journal.refused.is_none() {
                let deltas = references
                    .iter()
                    .map(|(member, &(added, removed, counted))| {
                        let surviving =
                            naming.get(member).copied().unwrap_or_default() - i64::from(removed);
                        let release = store
                            .guarded_container_release(table, member, counted, surviving, removed);
                        (member.clone(), added - counted - release)
                    })
                    .collect();
                store.adjust_container_counts(journal, table, deltas);
            }
        });
        if let Some(reason) = journal.refused.take() {
            warn!(
                "{}: table {name:?}: record {record:02x?} keeps its container calculation \
                 values: {reason}",
                self.name
            );
            self.roll_back(journal);
            return;
        }
        if let Some(outer) = outer {
            outer.absorb(journal);
            outer.save_record(table, &old);
        }
        if let Some(node) = self.root.at_mut(&path) {
            for (member, (added, removed, _)) in references {
                *naming.entry(member).or_default() += i64::from(added - removed);
            }
            *node = new;
            self.dirty = true;
        }
    }

    /// The member of `table`'s library a recomputed container value names
    /// when it is one of that library's, with `false`; else the member
    /// [`Self::store_container_with`] stores its data in, counted, with
    /// `true`: another table's member's tree as stored there, or the tree
    /// the field stores for data a calculation made
    /// (`om_data::containers::tree`). `None` without data to store, or
    /// when the library refused it (in `journal`).
    fn recomputed_member(
        &mut self,
        journal: &mut Journal,
        table: &[u8],
        value: &om_calc::Container,
        unique_id: &mut dyn FnMut() -> [u8; 16],
    ) -> Option<(Vec<u8>, bool)> {
        let mut data = None;
        if let Some(r) = &value.library {
            let library = [uint_segment(r.table), vec![LIBRARY]];
            let segments: Vec<&[u8]> = library.iter().map(Vec::as_slice).collect();
            let member = self
                .library_member(&segments, &r.member)
                .filter(|m| MemberInfo::read(m).is_some_and(|i| i.md5 == r.md5));
            if let Some(member) = member {
                if library[0] == table {
                    return Some((r.member.clone(), false));
                }
                data = library::member_tree(member);
            }
        }
        let data = match data {
            Some(data) => data,
            None if value.streams.is_empty() => return None,
            None => {
                let (keys, md5) = containers::tree(value)?;
                BinaryData::from_tree(keys, md5)
            }
        };
        let member = self.store_container_with(journal, table, data, unique_id);
        (!member.is_empty()).then_some((member, true))
    }

    /// The cells holding repetitions 2 to 255 of `field`, in a record of
    /// `table` or among its global values: `field` followed by the byte n
    /// (calc-values.md, "Repetitions in records"), but none that is
    /// another field's own key, in the catalog or in `others` (fields the
    /// same work names, which may be gone from the catalog).
    pub(crate) fn repetition_cells(
        &self,
        table: &[u8],
        field: &[u8],
        others: &BTreeSet<Vec<u8>>,
    ) -> BTreeSet<Vec<u8>> {
        self.derived.repetition_cells(table, field, others)
    }

    /// The cells holding `field`'s repetitions `from` and above: the field's
    /// own cell (repetition 1) from 1, and those of [`Self::repetition_cells`]
    /// whose repetition byte is at least `from`.
    fn cells_from(
        &self,
        table: &[u8],
        field: &[u8],
        from: u16,
        others: &BTreeSet<Vec<u8>>,
    ) -> BTreeSet<Vec<u8>> {
        let mut cells = self.repetition_cells(table, field, others);
        cells.retain(|cell| cell.last().is_some_and(|n| u16::from(*n) >= from));
        if from <= 1 {
            cells.insert(field.to_vec());
        }
        cells
    }

    /// Release names removed by deferred work after protecting the names
    /// that still appear in records and globals.
    fn release_containers(
        &mut self,
        mut journal: Option<&mut Journal>,
        table: &[u8],
        removed: BTreeMap<Vec<u8>, i32>,
        naming: &BTreeMap<Vec<u8>, i64>,
    ) {
        let path: [&[u8]; 2] = [table, &[LIBRARY]];
        for (member, removed) in removed {
            let surviving = naming.get(&member).copied().unwrap_or_default();
            let release = self.guarded_container_release(table, &member, 0, surviving, removed);
            if release == 0 {
                continue;
            }
            if let Some(reason) = self.library_refusal(&path, None, Some((&member, -release))) {
                warn!(
                    "{}: container data {member:02x?} of table {table:02x?} not released: {reason}",
                    self.name
                );
                continue;
            }
            if let Some(journal) = journal.as_deref_mut() {
                let changed = self
                    .node(&path)
                    .and_then(|l| library::adjust_keys(l, &member, -release))
                    .unwrap_or_default();
                for keys in changed {
                    let mut at = vec![table.to_vec(), vec![LIBRARY]];
                    at.extend(keys);
                    journal.save_node(&self.root, at);
                }
            }
            if let Some(library) = self.root.at_mut(&path) {
                library::adjust(library, &member, -release);
            }
        }
    }

    fn collect_removed_references(values: Vec<OwnedNode>, removed: &mut BTreeMap<Vec<u8>, i32>) {
        for member in values.iter().filter_map(member_key) {
            let count = removed.entry(member).or_default();
            *count = count.saturating_add(1);
        }
    }

    /// Delete global field `field`'s repetitions `from` and above (every
    /// one from 1) from `table`'s global values `[T, 08, F]` (calc-values.md,
    /// "Global values"), releasing a container's library members.
    fn drop_global_value(
        &mut self,
        journal: Option<&mut Journal>,
        table: &[u8],
        field: &[u8],
        (from, container): (u16, bool),
        others: &BTreeSet<Vec<u8>>,
        removed: &mut BTreeMap<Vec<u8>, i32>,
    ) {
        let cells = self.cells_from(table, field, from, others);
        let globals = [table, &[keys::GLOBALS]];
        let Some(values) = self.root.at(&globals) else {
            return;
        };
        if !values.children.iter().any(|c| cells.contains(&c.segment)) {
            return;
        }
        if let Some(journal) = journal {
            journal.save_node(&self.root, vec![table.to_vec(), vec![keys::GLOBALS]]);
        }
        let Some(globals) = self.root.at_mut(&globals) else {
            return;
        };
        let (gone, kept): (Vec<OwnedNode>, Vec<OwnedNode>) = std::mem::take(&mut globals.children)
            .into_iter()
            .partition(|c| cells.contains(&c.segment));
        globals.children = kept;
        if gone.is_empty() {
            return;
        }
        if container {
            Self::collect_removed_references(gone, removed);
        }
        self.dirty = true;
    }

    /// Rewrite `field`'s stored values as dates (or, with `timestamp`, as
    /// timestamps) after its type changed to one (schema-path.md 7.2.1;
    /// [`om_calc::datetime::type_change_text`]): every record and every
    /// repetition it stores, read in the file's locale with the host's
    /// current year, a value written only when its length changed. A
    /// record whose values change counts one more modification, as a
    /// deleted field's do; one whose count is the largest keeps its values.
    /// A styled (nested) value stays as stored. Whether any changed.
    fn convert_field_values(
        &mut self,
        mut journal: Option<&mut Journal>,
        table: &[u8],
        field: &[u8],
        timestamp: bool,
        others: &BTreeSet<Vec<u8>>,
        environment: &mut dyn FnMut() -> RecordEnvironment,
    ) -> bool {
        let locale = self.locale();
        let clock = environment().date;
        let Ok(Some(today)) = om_calc::Date::parse(
            &clock,
            &Locale::en_us(),
            om_calc::Date::from_ymd(2000, 1, 1).expect("a date"),
        ) else {
            warn!(
                "{}: table {table:02x?} field {field:02x?}: stored values not converted: the \
                 host's date {clock:?} does not read",
                self.name
            );
            return false;
        };
        let cells = self.repetition_cells(table, field, others);
        let is_value = |c: &OwnedNode| c.segment == field || cells.contains(&c.segment);
        let (mut converted, mut kept) = (0usize, 0usize);
        if let Some(records) = self.root.at_mut(&[table, &[keys::RECORDS]]) {
            for record in &mut records.children {
                let rewrites: Vec<(usize, String)> = record
                    .children
                    .iter()
                    .enumerate()
                    .filter(|(_, cell)| is_value(cell))
                    .filter_map(|(at, cell)| {
                        let stored = cell_text(cell)?;
                        let new = om_calc::datetime::type_change_text(
                            &stored, timestamp, &locale, today,
                        )?;
                        Some((at, new))
                    })
                    .collect();
                if rewrites.is_empty() {
                    continue;
                }
                if let Some(journal) = journal.as_deref_mut() {
                    journal.save_record(table, record);
                }
                if modcount::bump(record, 1).is_none() {
                    kept += 1;
                    continue;
                }
                for (at, new) in rewrites {
                    let segment = record.children[at].segment.clone();
                    record.children[at] = OwnedNode::leaf(segment, om_scsu::encode_scsu(&new));
                }
                converted += 1;
            }
        }
        if kept > 0 {
            warn!(
                "{}: {kept} record(s) of table {table:02x?} keep field {field:02x?}'s values as \
                 stored: their modification count is the largest a serial key holds",
                self.name
            );
        }
        if converted > 0 {
            note(
                &self.name,
                journal,
                format!(
                    "{converted} record(s) of table {table:02x?}: field {field:02x?}'s values \
                     rewritten as {}",
                    if timestamp { "timestamps" } else { "dates" }
                ),
            );
            self.dirty = true;
        }
        converted > 0
    }

    /// Remove a field's repetitions `from` and above (every one from 1)
    /// from every record of `table`, counting a modification on each record
    /// that had one (schema-path.md 7.3), and release container data the
    /// values named. A record whose modification count is the largest a
    /// serial key holds keeps the values and their container references:
    /// removed without a new count, a client's copy would not show as stale
    /// (#361).
    fn drop_field_values(
        &mut self,
        mut journal: Option<&mut Journal>,
        table: &[u8],
        field: &[u8],
        (from, container): (u16, bool),
        others: &BTreeSet<Vec<u8>>,
        removed: &mut BTreeMap<Vec<u8>, i32>,
    ) {
        let cells = self.cells_from(table, field, from, others);
        let is_value = |c: &OwnedNode| cells.contains(&c.segment);
        let mut kept = 0usize;
        if let Some(records) = self.root.at_mut(&[table, &[keys::RECORDS]]) {
            for record in &mut records.children {
                if !record.children.iter().any(is_value) {
                    continue;
                }
                if let Some(journal) = journal.as_deref_mut() {
                    journal.save_record(table, record);
                }
                if modcount::bump(record, 1).is_none() {
                    kept += 1;
                    continue;
                }
                let (gone, others): (Vec<OwnedNode>, Vec<OwnedNode>) =
                    std::mem::take(&mut record.children)
                        .into_iter()
                        .partition(is_value);
                record.children = others;
                if container {
                    Self::collect_removed_references(gone, removed);
                }
            }
        }
        if kept > 0 {
            warn!(
                "{}: {kept} record(s) of table {table:02x?} keep the deleted values of field \
                 {field:02x?}: their modification count is the largest a serial key holds",
                self.name
            );
        }
        self.dirty = true;
    }

    /// Build `field`'s value and word indexes from every record of `table`
    /// (query-program.md 7.2, 7.3), replacing any it had. With neither, the
    /// field is left without an index.
    fn build_index(
        &mut self,
        mut journal: Option<&mut Journal>,
        table: &[u8],
        field: &[u8],
        data_type: DataType,
        (value, word): (bool, bool),
    ) {
        let word = word && data_type == DataType::Text;
        match journal.as_deref_mut() {
            Some(journal) => {
                let index = vec![table.to_vec(), vec![keys::INDEXES], field.to_vec()];
                journal.take(&mut self.root, index.clone());
                let mut kind = index;
                kind.push(vec![keys::VALUE_INDEX]);
                journal.save_parents(&self.root, &kind);
            }
            None => {
                self.root.remove(&[table, &[keys::INDEXES], field]);
            }
        }
        self.dirty = true;
        // An index language whose keys this server does not build leaves
        // the field without an index rather than with English keys (#159):
        // the one it had no longer matches what changed.
        let Some(form) = self.written_form(table, field, data_type) else {
            warn!(
                "{}: table {table:02x?} field {field:02x?} left without an index: its records \
                 hold text, and OpenMaker does not build the keys of its index language (#1279)",
                self.name
            );
            return;
        };
        if value {
            let index = self.index_keys(table, field, data_type, keys::VALUE_INDEX, form);
            self.put_index(table, field, keys::VALUE_INDEX, index);
        }
        if word {
            let index = self.index_keys(table, field, data_type, keys::WORD_INDEX, form);
            self.put_index(table, field, keys::WORD_INDEX, index);
        }
        note(
            &self.name,
            journal,
            format!(
                "built the indexes of table {table:02x?} field {field:02x?} (value {value}, \
                 word {word})"
            ),
        );
        self.dirty = true;
    }

    /// The keys of `field`'s value or word index over every record of
    /// `table`, each with the records holding it (query-program.md 7.2,
    /// 7.3).
    fn index_keys(
        &self,
        table: &[u8],
        field: &[u8],
        data_type: DataType,
        kind: u8,
        form: TextKeys,
    ) -> BTreeMap<Vec<u8>, RidList> {
        self.index_entries(table, field, data_type, kind, form, false)
            .unwrap_or_default()
    }

    fn index_entries(
        &self,
        table: &[u8],
        field: &[u8],
        data_type: DataType,
        kind: u8,
        form: TextKeys,
        accounted: bool,
    ) -> Option<BTreeMap<Vec<u8>, RidList>> {
        derived::index_entries(
            &self.tree_view(),
            &self.derived,
            table,
            field,
            data_type,
            kind,
            form,
            accounted,
        )
        .expect("the file engine's tree never fails a read")
    }

    /// Note the device and inode of the file on disk the store was read
    /// from ([`anchored::file_identity`](crate::anchored::file_identity)).
    pub fn set_file(&mut self, file: Option<FileId>) {
        self.file = file;
    }

    /// The device and inode of the file on disk the store was read from or
    /// last saved as, where it has them.
    pub fn file(&self) -> Option<FileId> {
        self.file
    }

    /// Take `built` back from the indexes due to be stored
    /// ([`Store::store_indexes`]). A query refused for an index
    /// this server cannot key keeps none of the others it built (#572), so
    /// the client that asks next which indexes are missing sees the file as
    /// the query found it, whichever query stores the due indexes first. A
    /// later query builds them again.
    pub fn forget_indexes_on_demand(&self, built: &[IndexId]) {
        self.waiting.forget_indexes(built);
    }

    /// Whether a query read indexes that were built on demand and are not
    /// yet stored.
    pub fn has_indexes_on_demand(&self) -> bool {
        self.waiting.has_indexes()
    }

    /// Take the indexes queries built on demand and nobody stored yet, for
    /// [`Store::store_indexes`]: they are no longer waiting.
    pub fn take_indexes_on_demand(&mut self) -> Vec<IndexId> {
        self.waiting.take_indexes()
    }

    /// Put `indexes`, taken by [`Store::take_indexes_on_demand`] and not
    /// stored, back among those waiting: the write that took them was not
    /// stored, so the next one stores them.
    pub fn put_back_indexes(&mut self, indexes: Vec<IndexId>) {
        self.waiting.put_back_indexes(indexes);
    }

    /// Write one index and its counts; an index without keys is its counts
    /// alone, as [`Store::move_record`] leaves an emptied one. An index the
    /// file cannot hold is not stored (its keys are cut to fit, so this
    /// does not happen; logged if it does): the field stays without it, and
    /// a find that reads it is answered from one built for that find.
    /// Returns whether it was stored.
    fn put_index(
        &mut self,
        table: &[u8],
        field: &[u8],
        index: u8,
        keys: BTreeMap<Vec<u8>, RidList>,
    ) -> bool {
        let counts = counts_key(index);
        let entries: usize = keys.values().map(RidList::len).sum();
        let distinct = keys.len();
        let parents: [&[u8]; 3] = [table, &[keys::INDEXES], field];
        let refused = put_refusals(
            &self.root,
            &parents,
            &OwnedNode::leaf(vec![counts], vec![0; 16]),
            3,
        );
        if !refused.is_empty() {
            error!(
                "{}: index {index} of table {table:02x?} field {field:02x?} cannot be \
                 stored: {}",
                self.name,
                describe(&refused)
            );
            return false;
        }
        if !keys.is_empty() {
            let nodes = keys
                .into_iter()
                .map(|(key, ids)| ids.to_node(key))
                .collect();
            let node = OwnedNode::list(vec![index], nodes);
            let refused = put_refusals(&self.root, &parents, &node, 3);
            if !refused.is_empty() {
                error!(
                    "{}: index {index} of table {table:02x?} field {field:02x?} cannot be \
                     stored: {}",
                    self.name,
                    describe(&refused)
                );
                return false;
            }
            self.root
                .put(&[table, &[keys::INDEXES], field, &[index]], node);
        }
        let mut value = (entries as u64).to_be_bytes().to_vec();
        value.extend((distinct as u64).to_be_bytes());
        self.root.put(
            &[table, &[keys::INDEXES], field, &[counts]],
            OwnedNode::leaf(Vec::new(), value),
        );
        true
    }

    /// A store holding only `records` of `table` (and the table's field
    /// definitions), for a query that must see records as a script's
    /// transaction left them: its indexes are built on demand from these
    /// records alone. What a script's find inside a transaction read before
    /// the overlay view (`engine::Overlay`), kept as the reference its test
    /// compares the overlay with (`ServerHost::query_by_scratch`).
    #[cfg(test)]
    pub fn scratch(&self, table: &[u8], records: &[(u64, &OwnedNode)]) -> Store {
        let mut root = OwnedNode::default();
        if let Some(fields) = self.node(&[table, &[keys::FIELDS]]) {
            root.put(&[table, &[keys::FIELDS]], fields.clone());
        }
        let mut ids = RidList::new();
        for (id, record) in records {
            let segment = serial::encode(*id);
            root.put(&[table, &[keys::RECORDS], &segment], (*record).clone());
            ids.insert(*id);
        }
        root.put(&[table, &[keys::RECORD_IDS]], ids.to_node(Vec::new()));
        Store {
            root,
            version: 0,
            derived: self.derived.clone(),
            name: self.name.clone(),
            bases: Arc::default(),
            change_number: 0,
            saved_from: None,
            unwritable: false,
            dirty: false,
            saves: 0,
            #[cfg(debug_assertions)]
            fail_commit_saves: false,
            #[cfg(debug_assertions)]
            save_fault: None,
            #[cfg(debug_assertions)]
            dropped_indexes: Vec::new(),
            unknown: None,
            generation: 0,
            accounts_at: 0,
            waiting: Waiting::default(),
            lock: None,
            file: None,
            read_only: Arc::default(),
        }
    }

    /// Whether `record` exists in `table`.
    pub fn has_record(&self, table: &[u8], record: u64) -> bool {
        self.node(&[table, &[keys::RECORDS], &serial::encode(record)])
            .is_some()
    }

    /// The field indexes saves that failed took out, in order
    /// (`engine::checking`).
    #[cfg(debug_assertions)]
    pub(crate) fn dropped_indexes(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.dropped_indexes
    }

    /// Whether index `id` holds the keys the current rules give its
    /// records, checked now: what a verified-index mark that it agrees must
    /// say (`engine::checking`).
    #[cfg(debug_assertions)]
    pub(crate) fn index_holds(&self, id: &IndexId) -> bool {
        crate::engine::records::check_index(&self.tree_view(), &self.derived, &id.0, &id.1, id.2)
            .expect("the file engine's tree never fails a read")
    }
}

impl om_query::Source for Store {
    fn catalog(&self) -> om_hbam::Result<Catalog> {
        Ok(self.derived.catalog().clone())
    }

    fn node(&self, path: &[&[u8]]) -> om_hbam::Result<Option<Cow<'_, OwnedNode>>> {
        Ok(Store::node(self, path).map(Cow::Borrowed))
    }

    /// Build a missing index from the stored records for a query that reads
    /// it ([`derived::index_on_demand`]); [`Store::store_indexes`] stores it
    /// afterwards.
    fn index_on_demand(
        &self,
        table: &[u8],
        field: &[u8],
        kind: u8,
    ) -> Result<Option<OwnedNode>, om_query::QueryError> {
        derived::index_on_demand(
            &self.tree_view(),
            &self.derived,
            &self.waiting,
            table,
            field,
            kind,
        )
    }

    /// Issue the catalog's next member id and modification count
    /// ([`Store::issue_member_key`]), as key strings.
    fn generate_member_key(&self, catalog: &[Vec<u8>]) -> Option<(Vec<u8>, Vec<u8>)> {
        let next = self.issue_member_key(catalog)?;
        Some((modcount::key_string(next.0), modcount::key_string(next.1)))
    }
}

/// A table's library for the calculations of a recompute
/// ([`Store::recalculate`]).
struct LibraryContainers {
    table: u64,
    library: std::sync::Arc<OwnedNode>,
}

impl LibraryContainers {
    fn member(&self, table: u64, member: &[u8]) -> Option<&OwnedNode> {
        (table == self.table)
            .then(|| library::member(&self.library, member))
            .flatten()
    }
}

impl om_data::rules::ContainerReader for LibraryContainers {
    fn value(&self, table: u64, text: &str) -> Option<om_calc::Container> {
        let member = containers::reference(text)?;
        let info = MemberInfo::read(self.member(table, &member)?)?;
        Some(info.value(table, &member))
    }

    fn data(&self, table: u64, member: &[u8]) -> Option<om_calc::eval::StoredContainer> {
        containers::read(self.member(table, member)?)
    }
}

/// The record list an index entry holds, when the entry is nothing but a
/// list of record-id runs written as [`RidList::entries`] writes them
/// (FileMaker Server's form, write-path.md 5.3): no value of its own, each
/// run a leaf. `None` if re-encoding would discard the stored shape.
pub(crate) fn plain_entry(entry: &OwnedNode) -> Option<RidList> {
    if entry.value.is_some() {
        return None;
    }
    let list = RidList::from_owned(entry).ok()?;
    let runs = list.entries();
    let same = runs.len() == entry.children.len()
        && runs.iter().zip(&entry.children).all(|(ours, stored)| {
            ours.segment == stored.segment
                && ours.value == stored.value
                && stored.children.is_empty()
        });
    same.then_some(list)
}

/// The library member a container field's value names (containers.md
/// 1.4, [`containers::reference`]).
pub(crate) fn member_key(value: &OwnedNode) -> Option<Vec<u8>> {
    containers::reference(&cell_text(value)?)
}

/// Advance a serial number's text by `by`: the rightmost run of digits is
/// incremented keeping its width ("INV0099" + 1 = "INV0100"); text without
/// digits gets the number appended (write-path.md 3.2, Med).
pub(crate) fn increment_serial(text: &str, by: i32) -> String {
    let bytes = text.as_bytes();
    let Some(end) = bytes.iter().rposition(u8::is_ascii_digit).map(|i| i + 1) else {
        return format!("{text}{by}");
    };
    let start = bytes[..end]
        .iter()
        .rposition(|b| !b.is_ascii_digit())
        .map_or(0, |i| i + 1);
    let digits = &text[start..end];
    if let Ok(by) = u32::try_from(by) {
        // Digit by digit, however long the run: a value that stayed as it
        // was would be handed out again, and two records would share it.
        let mut next = digits.as_bytes().to_vec();
        let mut carry = by;
        for digit in next.iter_mut().rev() {
            if carry == 0 {
                break;
            }
            let sum = u64::from(*digit - b'0') + u64::from(carry);
            *digit = b'0' + (sum % 10) as u8;
            carry = (sum / 10) as u32;
        }
        let carried = if carry == 0 {
            String::new()
        } else {
            carry.to_string()
        };
        let next = std::str::from_utf8(&next).expect("ASCII digits");
        return format!("{}{carried}{next}{}", &text[..start], &text[end..]);
    }
    // A decrease (FileMaker Pro may send one; OpenMaker's client refuses
    // an increment below 1) stops at 0. A number too large to read stays
    // as it is.
    let Some(next) = digits
        .parse::<i128>()
        .ok()
        .and_then(|number| number.checked_add(i128::from(by)))
    else {
        return text.to_string();
    };
    let next = next.max(0);
    format!(
        "{}{:0width$}{}",
        &text[..start],
        next,
        &text[end..],
        width = digits.len()
    )
}

#[cfg(all(test, debug_assertions))]
impl Store {
    /// The basis of stored calculations, by table ([`recalc`]): tests check
    /// that a change not stored leaves it as it was.
    pub(crate) fn basis_for_tests(&self) -> &Bases {
        &self.bases
    }

    /// What reads left waiting: the indexes built on demand and the member
    /// keys issued, each in order.
    pub(crate) fn waiting_for_tests(&self) -> (Vec<IndexId>, Vec<MemberKey>) {
        self.waiting.snapshot()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The #137 fixture's `limited` set (FileMaker Pro 26.0.3, out of git):
    /// Contacts' edit limited by `First Name = "Allowed"`, stored at
    /// `[23, 2, 5, 04, 05, 80 02, 08, 06]`; its two records have First
    /// Name "Allowed" and "Denied".
    #[test]
    #[ignore = "requires the FileMaker-made fixture of #137 (OM_CUSTOM_SETS_FIXTURE, or re/work/137-custom-sets/Contacts-custom.fmp12; not in git)"]
    fn a_custom_sets_limiting_formula_evaluates_on_each_record() {
        let path = std::env::var_os("OM_CUSTOM_SETS_FIXTURE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../re/work/137-custom-sets/Contacts-custom.fmp12")
            });
        let file = HbamFile::open(&path).unwrap();
        let store = Store::load(&file, "Contacts-custom.fmp12").unwrap();
        let contacts = uint_segment(0x8002);
        let edit: &[&[u8]] = &[&[23], &[2], &[5], &[4], &[5], &contacts, &[8], &[6]];
        let code = store.node(edit).and_then(|n| n.value.clone()).unwrap();
        let limit = store.record_limit(&contacts, &code).unwrap();
        let environment =
            crate::recalc::record_environment("limited", crate::recalc::random_uuid());
        let mut answers = BTreeMap::new();
        for record in &store.node(&[&contacts, &[5]]).unwrap().children {
            let row = crate::recalc::texts(record);
            let first_name = row.get(&1).cloned().unwrap_or_default();
            answers.insert(first_name, limit.allows(&row, &environment));
        }
        assert_eq!(
            answers,
            BTreeMap::from([("Allowed".to_owned(), true), ("Denied".to_owned(), false)])
        );
    }

    /// The calculations of a store FileMaker Server's engine serves compile
    /// text without the location functions (script oracle s48), as its
    /// view and write limits and stored recalculation read them; one served
    /// privately to a desktop client keeps them, as FileMaker Pro has them
    /// (#79).
    #[test]
    fn only_a_desktop_clients_store_compiles_the_location_functions() {
        use om_formula::Names;
        let location = om_formula::catalog::find_builtin("Location").unwrap().id;
        for (desktop, known) in [(false, false), (true, true)] {
            let mut store = store_of(OwnedNode::default());
            if desktop {
                store.serve_desktop();
            }
            let compiles = store.with_calc_inputs(&uint_segment(0x8001), |_, calc| {
                calc.names().builtin_known(location)
            });
            assert_eq!(compiles, Some(known), "desktop={desktop}");
        }
    }

    /// The check of a hosted file's permissions is of the file the server
    /// loaded (the reviews of #842 of github.com/OpenMaker-Dev/openmaker):
    /// asked of its folder's entry, never through a link, and of that
    /// file's device and inode. Another file at its name, or a link there,
    /// holds it read-only as unchecked, saying why; the file loaded,
    /// writable, in a writable folder, holds nothing.
    #[cfg(unix)]
    #[test]
    fn the_permission_check_is_of_the_file_loaded() {
        use crate::anchored::{file_identity, FileAt};
        let folder = std::env::temp_dir().join(format!(
            "om-save-refused-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("Tasks.fmp12");
        std::fs::write(&path, b"a file").unwrap();
        let at = FileAt::open(&path).unwrap();
        let loaded = file_identity(&std::fs::File::open(&path).unwrap()).unwrap();
        assert_eq!(save_refused(&at, loaded), None);
        let (cause, why) = save_refused(&at, Some((0, 0))).unwrap();
        assert_eq!(cause, ReadOnlyCause::Unchecked);
        assert!(why.contains("not the file it loaded"), "{why}");
        // A link at the name, to the very file: not followed.
        let real = folder.join("Real.fmp12");
        std::fs::rename(&path, &real).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        let (cause, why) = save_refused(&at, loaded).unwrap();
        assert_eq!(cause, ReadOnlyCause::Unchecked);
        assert!(why.contains("not the file it loaded"), "{why}");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// A record replaced in a table of N records, as a transaction's write
    /// replaces it (`Store::write_in`), is swapped where it stands: no other
    /// record moves. A record put between two others moves those after it,
    /// as the count shows.
    #[test]
    fn a_record_replaced_moves_no_other_record() {
        let table = uint_segment(0x8001);
        let mut root = OwnedNode::default();
        for id in (2..=2_000u64).step_by(2) {
            root.put(
                &[&table, &[keys::RECORDS], &serial::encode(id)],
                OwnedNode::list(Vec::new(), vec![OwnedNode::leaf(vec![1], b"a".to_vec())]),
            );
        }
        let mut store = store_of(root);
        let mut journal = store.begin_commit();
        let moved = |store: &mut Store, journal: &mut Journal, id: u64| {
            SIBLINGS_MOVED.with(|moved| moved.set(0));
            let path = vec![table.clone(), vec![keys::RECORDS], serial::encode(id)];
            let record = OwnedNode::list(Vec::new(), vec![OwnedNode::leaf(vec![1], b"b".to_vec())]);
            store
                .write_in(journal, &path, Some(record), Writing::default())
                .unwrap()
                .unwrap();
            SIBLINGS_MOVED.with(std::cell::Cell::get)
        };
        assert_eq!(moved(&mut store, &mut journal, 1_000), 0);
        assert_eq!(moved(&mut store, &mut journal, 1_001), 500);
        let path: [&[u8]; 3] = [&table, &[keys::RECORDS], &serial::encode(1_000)];
        assert_eq!(
            store
                .node(&path)
                .and_then(|r| r.child(&[1]))
                .and_then(|c| c.value.clone()),
            Some(b"b".to_vec())
        );
        store.roll_back(journal);
        assert_eq!(
            store
                .node(&path)
                .and_then(|r| r.child(&[1]))
                .and_then(|c| c.value.clone()),
            Some(b"a".to_vec())
        );
    }

    /// A store holding `root`, with nothing unsaved and no lock.
    pub(crate) fn store_of(root: OwnedNode) -> Store {
        let derived = Derived::new(&TreeView::new(&root, 0), Catalog::default(), "")
            .expect("the file engine's tree never fails a read");
        Store {
            root,
            version: 0,
            derived: Arc::new(derived),
            name: String::new(),
            bases: Arc::default(),
            change_number: 0,
            saved_from: None,
            unwritable: false,
            dirty: false,
            saves: 0,
            #[cfg(debug_assertions)]
            fail_commit_saves: false,
            #[cfg(debug_assertions)]
            save_fault: None,
            #[cfg(debug_assertions)]
            dropped_indexes: Vec::new(),
            unknown: None,
            generation: 0,
            accounts_at: 0,
            waiting: Waiting::default(),
            lock: None,
            file: None,
            read_only: Arc::default(),
        }
    }

    /// A save's new copy holds the whole database: it is owner-only from
    /// the moment it exists, whatever the umask, and takes the old file's
    /// permissions only once it is complete. With no old file it is a new
    /// file from the start.
    #[cfg(unix)]
    #[test]
    fn a_saves_copy_is_owner_only_until_it_takes_the_files_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path =
            std::env::temp_dir().join(format!("om-store-save-modes-{}.fmp12", std::process::id()));
        let mode = |path: &Path| std::fs::symlink_metadata(path).map(|m| m.permissions().mode());
        let mut store = store_of(OwnedNode::default());
        let mut page_zero = vec![0; 4096];
        page_zero[0x0f..0x14].copy_from_slice(b"HBAM7");
        page_zero[0x14..0x18].copy_from_slice(&4096u32.to_be_bytes());
        Arc::make_mut(&mut store.derived).set_page_zero(&page_zero);
        std::fs::write(&path, b"old").unwrap();
        let at = FileAt::open(&path).unwrap();
        let save = |store: &mut Store| {
            store.dirty = true;
            let mut copy = None;
            let saved = store.save_observed(&at, &mut |c| copy = mode(c).ok());
            (
                saved.ok(),
                copy.map(|m| m & 0o777),
                mode(&path).ok().map(|m| m & 0o777),
            )
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        // Under this umask a copy made with a new file's permissions is
        // 0644, readable by everyone.
        let (replaced, new) = crate::with_umask(0o022, || {
            let replaced = save(&mut store);
            std::fs::remove_file(&path).unwrap();
            (replaced, save(&mut store))
        });
        let _ = std::fs::remove_file(&path);
        assert_eq!(replaced, (Some(true), Some(0o600), Some(0o640)));
        assert_eq!(new, (Some(true), Some(0o644), Some(0o644)));
    }

    /// A hosted file is saved only where its path still leads to the file
    /// the store was read from (#468). With its folder moved away and a link
    /// to another folder in its place, the save fails, writes nowhere, and
    /// the changes stay unsaved; so it does when that folder's entry is a
    /// link back to the file. With the link leading to the moved folder,
    /// which holds the same file, the save goes there.
    #[cfg(unix)]
    #[test]
    fn a_save_is_refused_where_a_link_leads_away_from_the_hosted_file() {
        use std::os::unix::fs::MetadataExt;
        let base = std::env::temp_dir().join(format!("om-store-anchor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (databases, moved, elsewhere) = (
            base.join("Databases"),
            base.join("moved"),
            base.join("elsewhere"),
        );
        std::fs::create_dir_all(&databases).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let path = databases.join("Tasks.fmp12");
        std::fs::write(&path, b"old").unwrap();
        let at = FileAt::open(&path).unwrap();
        let mut store = store_of(OwnedNode::default());
        let read = std::fs::metadata(&path).unwrap();
        store.set_file(Some((read.dev(), read.ino())));
        let mut page_zero = vec![0; 4096];
        page_zero[0x0f..0x14].copy_from_slice(b"HBAM7");
        page_zero[0x14..0x18].copy_from_slice(&4096u32.to_be_bytes());
        Arc::make_mut(&mut store.derived).set_page_zero(&page_zero);
        std::fs::rename(&databases, &moved).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &databases).unwrap();
        store.dirty = true;
        let refused = store.save(&at);
        let unsaved = store.dirty;
        let kept = std::fs::read(moved.join("Tasks.fmp12")).ok();
        let followed = std::fs::read_dir(&elsewhere).map(|d| d.count()).ok();
        // The other folder's entry, a link back to the file.
        std::os::unix::fs::symlink(moved.join("Tasks.fmp12"), elsewhere.join("Tasks.fmp12"))
            .unwrap();
        let through_link = store.save(&at);
        let link_kept = std::fs::symlink_metadata(elsewhere.join("Tasks.fmp12"))
            .is_ok_and(|m| m.file_type().is_symlink());
        let still_old = std::fs::read(moved.join("Tasks.fmp12")).ok();
        // The administrator's move: the path leads to the same file again.
        std::fs::remove_file(&databases).unwrap();
        std::os::unix::fs::symlink(&moved, &databases).unwrap();
        let saved = store.save(&at);
        let published = std::fs::metadata(&path).ok().map(|m| (m.dev(), m.ino()));
        let written = std::fs::read(moved.join("Tasks.fmp12"))
            .map(|b| b.len())
            .ok();
        let _ = std::fs::remove_dir_all(&base);
        assert!(refused.is_err(), "{refused:?}");
        assert!(unsaved, "the changes wait in memory");
        assert_eq!(kept.as_deref(), Some(&b"old"[..]));
        assert_eq!(followed, Some(0), "nothing written through the link");
        assert!(through_link.is_err(), "{through_link:?}");
        assert!(link_kept, "the link back is not saved over");
        assert_eq!(still_old.as_deref(), Some(&b"old"[..]));
        assert_eq!(saved.ok(), Some(true));
        assert_ne!(store.file(), Some((read.dev(), read.ino())));
        assert_eq!(store.file(), published);
        assert!(written.is_some_and(|n| n > 3), "{written:?}");
    }
    #[test]
    fn serials_advance_their_last_number() {
        assert_eq!(increment_serial("698047", 1), "698048");
        assert_eq!(increment_serial("INV0099", 1), "INV0100");
        assert_eq!(increment_serial("A9-B", 1), "A10-B");
        assert_eq!(increment_serial("1", 10), "11");
        assert_eq!(increment_serial("X", 1), "X1");
        assert_eq!(increment_serial("INV0999-2026", 7), "INV0999-2033");
        assert_eq!(increment_serial("98", 2147483647), "2147483745");
        // However long the number, it advances: a value left as it was
        // would go to two records.
        let nines = "9".repeat(60);
        assert_eq!(
            increment_serial(&format!("A{nines}"), 1),
            format!("A1{}", "0".repeat(60))
        );
        assert_eq!(increment_serial("5", -2), "3");
        assert_eq!(increment_serial("1", -2), "0");
    }

    /// Serial numbers are handed out under the store's write lock, as op72
    /// takes it (`writes::get_serial`) and a server script's commit does:
    /// two clients reserving at once never get one value, and a value whose
    /// record was never committed (a reverted record) is not handed out
    /// again. The next value stays in the field's `0c` as text, where
    /// FileMaker reads it.
    #[test]
    fn two_clients_never_get_the_same_serial_number() {
        let (t, f) = ([0x80, 0x02], [0x04]);
        let mut definition = vec![0; 26];
        definition[..2].copy_from_slice(&[1, 1]);
        definition[8..12].copy_from_slice(&2u32.to_be_bytes());
        definition[16..20].copy_from_slice(&1u32.to_be_bytes());
        let mut root = OwnedNode::default();
        root.put(
            &[&t, &[3], &[5], &f, &[2]],
            OwnedNode::leaf(Vec::new(), definition.clone()),
        );
        root.put(
            &[&t, &[3], &[5], &f, &[keys::SERIAL_VALUE]],
            OwnedNode::leaf(Vec::new(), om_scsu::encode_scsu("INV0098")),
        );
        let mut store = store_of(root);
        Arc::make_mut(&mut store.derived)
            .catalog_mut()
            .tables
            .push(om_hbam::Table {
                id: 0x8002,
                name: "Invoices".into(),
                fields: vec![om_hbam::Field {
                    id: 4,
                    name: "Number".into(),
                    kind: om_hbam::FieldKind::Normal,
                    data_type: DataType::Text,
                    options: definition,
                }],
            });
        let store = std::sync::RwLock::new(store);
        let reserve = || {
            (0..100)
                .map(|_| {
                    let mut store = store.write().unwrap();
                    store.serial_value(&t, &f, None, Some(1)).unwrap()
                })
                .collect::<Vec<_>>()
        };
        let handed: Vec<String> = std::thread::scope(|scope| {
            let clients = [scope.spawn(reserve), scope.spawn(reserve)];
            clients
                .into_iter()
                .flat_map(|client| client.join().unwrap())
                .collect()
        });
        let handed: BTreeSet<String> = handed.into_iter().collect();
        let expected: BTreeSet<String> = (98..298).map(|n| format!("INV{n:04}")).collect();
        assert_eq!(handed, expected);
        let store = store.into_inner().unwrap();
        let next = store.node(&[&t, &[3], &[5], &f, &[keys::SERIAL_VALUE]]);
        assert_eq!(next.and_then(cell_text).as_deref(), Some("INV0298"));
    }

    /// A field's repetition cells are `F` then the byte n, but not a key
    /// another field of the same work owns: deleted in the same edit, it
    /// is gone from the catalog, and its own deletion releases its
    /// container data.
    #[test]
    fn repetitions_leave_other_fields_cells() {
        let store = store_of(OwnedNode::default());
        let others: BTreeSet<Vec<u8>> = [vec![1], vec![1, 2]].into();
        let cells = store.repetition_cells(&[0x80, 0x02], &[1], &others);
        assert_eq!(cells.len(), 253);
        assert!(cells.contains(&vec![1, 3]) && !cells.contains(&vec![1, 2]));
        assert_eq!(
            store
                .repetition_cells(&[0x80, 0x02], &[1], &BTreeSet::new())
                .len(),
            254
        );
    }

    #[test]
    fn member_keys_are_issued_from_the_catalog() {
        use om_query::Source;
        // live:s4: [4, 1, 00] = 01 04 and fc = 01 0d give 05/0e, then 06/0f;
        // live:s4b: [3, 16, 1, 00] = 02 80 05 and fc = 01 02 give 80 06/03.
        let mut root = OwnedNode::default();
        root.put(&[&[4], &[1], &[0]], OwnedNode::leaf(Vec::new(), vec![1, 4]));
        root.put(
            &[&[4], &[1], &[0xfc]],
            OwnedNode::leaf(Vec::new(), vec![1, 0x0d]),
        );
        let tables: [&[u8]; 3] = [&[3], &[0x10], &[1]];
        root.put(
            &[tables[0], tables[1], tables[2], &[0]],
            OwnedNode::leaf(Vec::new(), vec![2, 0x80, 0x05]),
        );
        root.put(
            &[tables[0], tables[1], tables[2], &[0xfc]],
            OwnedNode::leaf(Vec::new(), vec![1, 2]),
        );
        let mut store = store_of(root);
        let layouts = vec![vec![4]];
        let generate = |catalog: &[Vec<u8>]| store.generate_member_key(catalog).unwrap();
        assert_eq!(generate(&layouts), (vec![1, 5], vec![1, 0x0e]));
        assert_eq!(generate(&layouts), (vec![1, 6], vec![1, 0x0f]));
        assert_eq!(
            generate(&[vec![3], vec![0x10]]),
            (vec![2, 0x80, 0x06], vec![1, 3])
        );
        assert_eq!(generate(&layouts), (vec![1, 7], vec![1, 0x10]));
        // Taken, they are no longer waiting (op86 writes them into the
        // indexes: `engine::schema`'s test).
        assert!(store.has_issued_member_keys());
        store.take_issued_member_keys();
        assert!(!store.has_issued_member_keys());
        // A catalog whose last issued id is the largest has no next one.
        let scripts: [&[u8]; 3] = [&[0x11], &[1], &[0]];
        let largest = modcount::serial_leaf(0, u64::MAX);
        store.root.put(&scripts, largest);
        assert_eq!(store.generate_member_key(&[vec![0x11]]), None);
        let issued = store.take_issued_member_keys();
        assert!(issued.iter().all(|(catalog, _)| catalog != &[vec![0x11]]));
    }

    /// A library whose last member id or member count the file holds at the
    /// largest a serial key holds (#361): op88 and op87 are refused through
    /// `library::refusal`, as the script's container store and its reference
    /// counting are, and change nothing.
    #[test]
    fn library_counters_at_the_largest_are_refused() {
        let data = file_data;
        let table: &[u8] = &[0x80, 0x01];
        let path: [&[u8]; 2] = [table, &[LIBRARY]];
        let mut store = store_of(OwnedNode::default());
        let store_binary = |store: &mut Store, data, id: u8| {
            crate::engine::written(store, |tx| {
                crate::containers::store_binary(tx, "", &path, data, || [id; 16])
            })
        };
        let stored = store_binary(&mut store, data(b"a"), 1);
        assert_eq!(stored, Some(Stored::New(vec![1])));
        let largest = |key: u8| modcount::serial_leaf(key, u64::MAX);
        store.root.put(&[table, &[LIBRARY], &[1], &[0]], largest(0));
        // Reusing data advances its member's counters, not the last issued id.
        assert_eq!(
            store_binary(&mut store, data(b"a"), 2),
            Some(Stored::Existing(vec![1]))
        );
        assert_eq!(
            library::reference_count(store.library_member(&path, &[1]).unwrap()),
            2
        );
        store.root.put(
            &[table, &[LIBRARY], &[5], &[1], &[modcount::MOD_COUNT]],
            largest(modcount::MOD_COUNT),
        );
        let before = store.root.clone();
        // A new member, the member reused, its count adjusted.
        assert_eq!(store_binary(&mut store, data(b"b"), 2), None);
        assert_eq!(store_binary(&mut store, data(b"a"), 2), None);
        let adjusted = crate::engine::written(&mut store, |tx| {
            crate::containers::adjust_count(tx, "", &path, &[1], 1)
        });
        assert_eq!(adjusted, None);
        assert_eq!(store.root, before);
    }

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
        for cell in [&first, &second] {
            store
                .root
                .put(&[table, &[keys::RECORDS], &record, cell], reference.clone());
        }
        // Cut to one repetition: from repetition 2 up.
        let mut removed = BTreeMap::new();
        store.drop_field_values(
            None,
            table,
            &first,
            (2, true),
            &BTreeSet::new(),
            &mut removed,
        );
        let naming = store.naming_cells(
            table,
            &[(first.clone(), deferred::FEWER | deferred::CONTAINER)],
            &BTreeSet::new(),
        );
        store.release_containers(None, table, removed, &naming);
        let cell = |cell: &[u8]| {
            store
                .node(&[table, &[keys::RECORDS], &record, cell])
                .is_some()
        };
        assert!(cell(&first) && !cell(&second));
        assert_eq!(count(&store), 1);
    }

    /// Repetition n of field F is the cell `F * 256 + n`, F from the file
    /// (#361): the largest field id whose repetitions have keys reads its
    /// 255th from the cell `u64::MAX`; past it only the first repetition
    /// has a cell, and the others read as empty.
    #[test]
    fn repetitions_of_the_largest_field_ids() {
        use crate::derived::field_texts;
        let text = |id: u64, value: &str| om_scripts::text_node(&uint_segment(id), value);
        let largest = u64::MAX / 256;
        let record = OwnedNode::list(
            vec![1],
            vec![text(largest, "first"), text(u64::MAX, "last")],
        );
        let texts = field_texts(&record, &uint_segment(largest), 255);
        assert_eq!((texts[0].as_str(), texts[254].as_str()), ("first", "last"));
        let past = OwnedNode::list(vec![1], vec![text(largest + 1, "only")]);
        assert_eq!(
            field_texts(&past, &uint_segment(largest + 1), 3),
            ["only", "", ""]
        );
    }
}
