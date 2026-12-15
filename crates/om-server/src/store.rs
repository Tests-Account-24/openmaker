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

use log::{error, warn};
use om_calc::Locale;
use om_collate::DateOrder;
use om_data::containers::{self, MemberInfo};
use om_hbam::slot::{be_uint, uint_segment};
use om_hbam::writer::{put_refusals, unwritable_in_tree, Unwritable};
use om_hbam::{serial, Catalog, DataType, HbamFile, OwnedNode, RidList};

use crate::anchored::{FileAt, FileId, Folder};
use crate::derived::{self, cell_text, Counts, Derived, Marks};
use crate::engine::{OnDisk, Source, TreeView, Version, Waiting};
use crate::filelock::FileLock;
use crate::library::{self, LIBRARY};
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
pub(crate) mod deferred {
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
pub(crate) const VALUE_INDEX_OPTION: u32 = 0x8000_0000;
pub(crate) const WORD_INDEX_OPTION: u32 = 0x2000_0000;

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
    /// How many times the tree was changed (a write, a roll-back, a save
    /// that took out an index, a serial value issued): the shadow's twin
    /// is made again only when the tree changed outside its operations
    /// (`engine::shadow`). Only in debug builds.
    #[cfg(debug_assertions)]
    tree_changes: u64,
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
    /// is kept (`engine::field_work`, op73).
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

/// Why op73's field work was not done (`engine::field_work::update_table`).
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
    /// Whether the change counts the tree as changed whether or not a write
    /// changed it ([`Store::count_as_changed`]): it has effects to store or
    /// take back.
    counted: bool,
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

    /// Take `inner`'s changes into this journal, after its own: a part of
    /// the change that kept a journal of its own and was not taken back
    /// (`engine::Transaction::savepoint`). Its entries keep each node as it
    /// was when the inner journal began, so a node this journal kept
    /// before is kept twice, and a roll-back, newest first, puts back the
    /// older state last. What the inner journal kept of the derived state
    /// and of the bases is this one's when it kept none (nothing changed
    /// them before the inner journal began); a refusal recorded in it
    /// stands.
    pub(crate) fn absorb(&mut self, inner: Journal) {
        // Taken over whole when this journal kept no node (op73's work,
        // run whole from a savepoint), rather than moved entry by entry.
        if self.undo.is_empty() {
            self.saved = inner.saved;
            self.undo = inner.undo;
        } else {
            self.saved.extend(inner.saved);
            self.undo.extend(inner.undo);
        }
        if self.schema.is_none() {
            self.schema = inner.schema;
        }
        if self.bases.is_none() {
            self.bases = inner.bases;
        }
        if let Some(reason) = inner.refused {
            self.refused.get_or_insert(reason);
        }
        self.counted |= inner.counted;
    }

    /// A write of the change was refused, `reason` for the log: the rest
    /// of the change is taken back and its save fails
    /// ([`Store::save_commit`]).
    pub(crate) fn refuse(&mut self, reason: String) {
        self.refused.get_or_insert(reason);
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

    /// Why a write of the change was refused, as its save would say.
    #[cfg(test)]
    pub(crate) fn refusal(&self) -> Option<&str> {
        self.refused.as_deref()
    }

    /// Whether the change kept anything beside the tree to put back: the
    /// derived state, the bases, or that it counts as changed (a test's
    /// count, `engine::transaction::READ_FAULT_BESIDE`).
    #[cfg(test)]
    pub(crate) fn kept_beside_tree(&self) -> bool {
        self.schema.is_some() || self.bases.is_some() || self.counted
    }

    /// Whether the change wrote the tree: a node put, replaced or removed,
    /// which a roll-back would put back.
    pub(crate) fn wrote_tree(&self) -> bool {
        !self.undo.is_empty()
    }

    /// Whether the change has effects to store or take back: it changed
    /// the tree, a basis of stored calculations, or a write of it was
    /// refused, or it counts the tree as changed all the same
    /// ([`Store::count_as_changed`]).
    pub fn changed(&self) -> bool {
        !self.undo.is_empty() || self.bases.is_some() || self.refused.is_some() || self.counted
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
pub(crate) fn feeds_derived(path: &[Vec<u8>]) -> bool {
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

/// The verified-index marks and kept counts (`derived::Marks`,
/// `derived::Counts`) a write at a path that is not a commit's own upkeep
/// can make wrong ([`verified_at`]).
pub(crate) enum VerifiedAt<'p> {
    /// Every one: a write at the root.
    All,
    /// Those of one table that [`Affected`] names.
    Table(Affected<'p>),
    /// None.
    None,
}

/// The marks and counts of one table a write can make wrong: the table's
/// all, a field's, or one index's.
pub(crate) struct Affected<'p> {
    table: &'p [u8],
    scope: Scope<'p>,
}

enum Scope<'p> {
    Table,
    Field(&'p [u8]),
    Index(&'p [u8], u8),
}

impl Affected<'_> {
    /// Whether the mark or the counts of index `id` are among them.
    pub(crate) fn affects(&self, (t, f, kind): &IndexId) -> bool {
        t.as_slice() == self.table
            && match self.scope {
                Scope::Table => true,
                Scope::Field(field) => f.as_slice() == field,
                Scope::Index(field, index) => f.as_slice() == field && *kind == index,
            }
    }
}

/// What a write at `path` that is not a commit's own upkeep
/// (`engine::records`) can make wrong of the verified-index marks and the
/// kept counts, the counts by the marks' rules: at, above or below a
/// table's records `[T, 05]` or its record list `[T, 0d]`, or at or above
/// its indexes `[T, 01]` and a field's `[T, 01, F]`, a mark of that table
/// or field; at or below a field's postings, value `[T, 01, F, 00]` or word
/// `[T, 01, F, 01]`, a mark of that index. The agreement check reads the
/// postings and the records alone, so a field's counts `[T, 01, F, 10]` and
/// `[T, 01, F, 11]`, a serial value, a library member and the rest of a
/// table touch no mark. Only a table (a key from `80 00`) has marks; a
/// write at the root can make any wrong. A commit keeps its marks itself,
/// and a change of the schema forgets them all through the generation
/// ([`Store::forget_verified`]; the store engine's backing keeps the same
/// rule).
pub(crate) fn verified_at(path: &[Vec<u8>]) -> VerifiedAt<'_> {
    let Some((table, rest)) = path.split_first() else {
        return VerifiedAt::All;
    };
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
            _ => return VerifiedAt::None,
        },
        // A serial value, a library member, the field catalog (the
        // generation forgets all for that) and the rest of a table.
        _ => return VerifiedAt::None,
    };
    if !be_uint(table).is_some_and(|t| t >= 0x8000) {
        return VerifiedAt::None;
    }
    VerifiedAt::Table(Affected { table, scope })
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
            #[cfg(debug_assertions)]
            tree_changes: 0,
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
            #[cfg(debug_assertions)]
            tree_changes: 0,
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
        // client's op13 and its op73) get no basis: the deferred work at opening (`engine::field_work::recover`)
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
    /// The change number the last save started from, which it wrote the
    /// file from: what a version written byte for byte as that save wrote
    /// it starts from.
    #[cfg(all(test, debug_assertions))]
    pub(crate) fn saved_from(&self) -> Option<u64> {
        self.saved_from
    }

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
            counted: false,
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
                    self.changed_tree();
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
        if !journal.undo.is_empty() {
            self.changed_tree();
        }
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

    /// How many times the tree was changed, for the shadow
    /// (`engine::shadow`).
    #[cfg(debug_assertions)]
    pub(crate) fn tree_changes(&self) -> u64 {
        self.tree_changes
    }

    /// The tree was changed: counted in a debug build, for the shadow.
    fn changed_tree(&mut self) {
        #[cfg(debug_assertions)]
        {
            self.tree_changes += 1;
        }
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
                self.changed_tree();
                self.dirty = true;
            }
        }
        Some(current)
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
                self.changed_tree();
            }
            None => {
                if self.root.at(&segments).is_none() {
                    return Ok(None);
                }
                journal.take(&mut self.root, path.to_vec());
                self.changed_tree();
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
    /// a commit's own upkeep (`engine::records`) can make wrong
    /// ([`verified_at`] says which).
    fn forget_verified(&mut self, journal: Option<&mut Journal>, path: &[Vec<u8>]) {
        let affected = match verified_at(path) {
            VerifiedAt::All => {
                self.forget_marks(journal);
                return;
            }
            VerifiedAt::None => return,
            VerifiedAt::Table(affected) => affected,
        };
        // Only a table has marks and counts.
        if self.derived.marks().is_empty() && self.derived.counts().is_empty() {
            return;
        }
        let affected = |id: &IndexId| affected.affects(id);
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

    /// What op73's field work does to the derived state once it changed the
    /// file (`engine::Transaction::forget_marks`): the generation advanced,
    /// so the accounts are decoded again after the operation, and every
    /// verified-index mark and kept count of the file forgotten, the
    /// derived state before it kept in `journal`.
    pub(crate) fn forget_every_mark(&mut self, journal: &mut Journal) {
        self.generation += 1;
        self.forget_marks(Some(journal));
    }

    /// Count the tree as changed since its save, whether or not a write
    /// changed it (`engine::Transaction::count_as_changed`), a change
    /// `journal` keeps: its save is made, and a save that fails answers
    /// that it was not stored and puts back what the tree counted before.
    pub(crate) fn count_as_changed(&mut self, journal: &mut Journal) {
        self.dirty = true;
        journal.counted = true;
    }

    /// Lend the node at `path` (`engine::Transaction::lend`): taken out of
    /// the tree, whole and uncopied, with nothing kept in a journal, for
    /// [`Store::give_back`] to put back where it was.
    pub(crate) fn lend(&mut self, path: &[&[u8]]) -> Option<OwnedNode> {
        self.root.remove(path)
    }

    /// Put back `node` at `path`, lent by [`Store::lend`]: the tree is as it
    /// was before the loan.
    pub(crate) fn give_back(&mut self, path: &[&[u8]], node: OwnedNode) {
        self.root.put(path, node);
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
            #[cfg(debug_assertions)]
            tree_changes: 0,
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
    use crate::library::{BinaryData, Stored};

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
            let compiles = derived::with_calc_inputs(
                &store.tree_view(),
                store.derived(),
                &uint_segment(0x8001),
                |_, calc| calc.names().builtin_known(location),
            )
            .unwrap();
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
            #[cfg(debug_assertions)]
            tree_changes: 0,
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
        let cells = store
            .derived()
            .repetition_cells(&[0x80, 0x02], &[1], &others);
        assert_eq!(cells.len(), 253);
        assert!(cells.contains(&vec![1, 3]) && !cells.contains(&vec![1, 2]));
        assert_eq!(
            store
                .derived()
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
