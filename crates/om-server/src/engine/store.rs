//! The store engine (docs/server-storage.md 5, 6, 11): each file the server
//! hosts is a file of a store of `om-store`'s, in the store folder
//! (`--store-dir`, [`StoreFolder`]), read through a [`PagedView`] of the
//! store's view published when the file was held.
//!
//! A file named by the server's database folders is held by its name
//! when the server starts or the Admin Console opens it
//! ([`StoreFolder::hold`]): imported into the store, through its log, as a
//! group that makes a new file, when the store does not hold it, or holds
//! it as imported from other bytes with no change since; served as the
//! store holds it otherwise (docs/server-storage.md 11, "Moving to the
//! store engine"). The store's folder, its open and its imports are
//! [`folder`]; what a start does with an `.fmp12` it imported before is
//! recorded in the folder's source file ([`sources`]).
//!
//! The state readers need besides the tree ([`Derived`]) is computed from
//! the view when the file is hosted. At this step the engine takes no
//! changes: every file is hosted read-only ([`ReadOnlyCause::StoreEngine`]),
//! so a client's write requests are refused before they reach the engine,
//! as those to any file the server hosts read-only are, and each operation
//! that would change the file and still reaches it (a server script's
//! write, an authoring edit) answers a typed "unavailable", FileMaker's
//! error 3 ([`StoreEngine::submit`]; docs/server-storage.md 11 lists each
//! answer).

use std::sync::Arc;
#[cfg(debug_assertions)]
use std::sync::{Mutex, PoisonError};

use log::{info, warn};
use om_store::store::View as StoreView;

use super::paged::PagedView;
use super::reading::Waiting;
use super::{
    design, not_run, run, Credentials, Draft, Edited, Environment, FileNotSaved, Hold,
    HostEnvironment, Locks, Operation, Outcome, ReadError, Reply, StorageError, View, WRITER,
};
use crate::anchored::FileId;
use crate::derived::Derived;
use crate::hosting::Hosted;
use crate::store::ReadOnlyCause;

pub(crate) mod folder;
pub(crate) mod sources;

pub use folder::{Digest, Held, StoreError, StoreFolder};

/// What the store engine holds of one hosted file: the store's view it was
/// held at, its id there, the state derived from it, and what reads leave
/// waiting (nothing is ever stored, so no index is noted as waiting).
pub struct StoreFile {
    view: StoreView,
    id: u64,
    /// The entry that last changed the file's tree (its root's stamp).
    changed: u64,
    derived: Arc<Derived>,
    waiting: Waiting,
    /// The source file's device and inode when it was hosted.
    on_disk: Option<FileId>,
}

impl std::fmt::Debug for StoreFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreFile")
            .field("id", &self.id)
            .field("changed", &self.changed)
            .finish_non_exhaustive()
    }
}

impl StoreFile {
    /// The file `held`, its state `derived` computed from its view, read
    /// from the source with identity `on_disk`.
    pub(crate) fn new(held: Held, derived: Derived, on_disk: Option<FileId>) -> StoreFile {
        StoreFile {
            view: held.view,
            id: held.id,
            changed: held.changed,
            derived: Arc::new(derived),
            waiting: Waiting::storing_nothing(),
            on_disk,
        }
    }

    /// The file's id in the store, and the entry that last changed its
    /// tree: what a backup of it holds (`backups`).
    pub(crate) fn copy(&self) -> (u64, u64) {
        (self.id, self.changed)
    }

    /// The view of the file's version.
    pub(crate) fn view(&self) -> Result<PagedView<'_, om_store::pagefile::PageFile>, ReadError> {
        view_of(&self.view, self.id)
    }

    pub(crate) fn derived(&self) -> &Arc<Derived> {
        &self.derived
    }

    pub(crate) fn waiting(&self) -> &Waiting {
        &self.waiting
    }
}

/// The view of file `id` in the store's view `view`, for the state a file
/// is hosted with: computed before the file is a [`StoreFile`].
pub(crate) fn view_of(
    view: &StoreView,
    id: u64,
) -> Result<PagedView<'_, om_store::pagefile::PageFile>, ReadError> {
    let unreadable = |why: String| ReadError::Unreadable {
        path: Vec::new(),
        why,
    };
    let tree = view
        .file_tree(id)
        .map_err(|e| unreadable(format!("the file's tree does not open: {e}")))?
        .ok_or_else(|| unreadable(format!("the store holds no tree of file {id}")))?;
    Ok(PagedView::over(tree))
}

/// The most hosting a file on the store engine reads whole of it, each
/// read on its own, counted as an owned tree's memory
/// (`om_hbam::tree::memory`): its schema catalog `[3]`, its layout catalog
/// `[4]`, each table's field catalog `[T, 03]`, its custom functions `[16]`
/// and value lists `[21]`, its privilege sets `[23, 2, 5]`, and each
/// account `[23, 1, 5, A]`. Past it the file is not hosted
/// ([`crate::hosting::HostingError::TooLarge`]); the page cache's bound
/// leaves these out, as it leaves out the state derived from them
/// (docs/server-storage.md 11). OpenMaker's choice.
pub const HOSTING_LIMIT: usize = 256 << 20;

/// A view that refuses, as too large, any subtree its reader asks for whole
/// past `limit`, even with no limit of its own ([`super::NO_LIMIT`]): what
/// hosting reads of a file on the store engine.
pub(crate) struct Capped<'v> {
    inner: &'v dyn View,
    limit: usize,
}

impl<'v> Capped<'v> {
    pub(crate) fn new(inner: &'v dyn View, limit: usize) -> Self {
        Capped { inner, limit }
    }
}

impl View for Capped<'_> {
    fn version(&self) -> super::Version {
        self.inner.version()
    }

    fn node(&self, path: &[&[u8]]) -> Result<Option<super::Head<'_>>, ReadError> {
        self.inner.node(path)
    }

    fn subtree(
        &self,
        path: &[&[u8]],
        limit: usize,
    ) -> Result<Option<std::borrow::Cow<'_, om_hbam::OwnedNode>>, ReadError> {
        self.inner.subtree(path, limit.min(self.limit))
    }

    fn children_page<'v>(
        &'v self,
        path: &[&[u8]],
        from: std::ops::Bound<&[u8]>,
        direction: super::Direction,
        max: usize,
        out: &mut Vec<super::Child<'v>>,
    ) -> Result<bool, ReadError> {
        self.inner.children_page(path, from, direction, max, out)
    }

    fn subtrees_page<'v>(
        &'v self,
        path: &[&[u8]],
        from: std::ops::Bound<&[u8]>,
        direction: super::Direction,
        max: usize,
        limit: usize,
        out: &mut Vec<std::borrow::Cow<'v, om_hbam::OwnedNode>>,
    ) -> Result<bool, ReadError> {
        self.inner
            .subtrees_page(path, from, direction, max, limit.min(self.limit), out)
    }

    fn walk_page<'v>(
        &'v self,
        path: &[&[u8]],
        after: Option<&[Vec<u8>]>,
        max: usize,
        out: &mut Vec<super::view::Step<'v>>,
    ) -> Result<Option<Vec<Vec<u8>>>, ReadError> {
        self.inner.walk_page(path, after, max, out)
    }

    fn changed_since(&self, path: &[&[u8]], since: super::Version) -> Result<bool, ReadError> {
        self.inner.changed_since(path, since)
    }
}

/// The store engine: the store folder it hosts files from, and the
/// environment the operations it runs read the world from.
pub struct StoreEngine {
    folder: Arc<StoreFolder>,
    environment: Box<dyn Environment>,
    /// The files whose root a test made fail to open
    /// (`ServerHandle::failing_reads` with the empty path).
    #[cfg(debug_assertions)]
    broken_roots: Mutex<Vec<String>>,
}

impl std::fmt::Debug for StoreEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreEngine")
            .field("folder", &self.folder)
            .finish_non_exhaustive()
    }
}

/// Why each operation that would change a file is refused.
const UNAVAILABLE: &str = "the store engine takes no changes yet: the file is hosted read-only";

impl StoreEngine {
    pub fn new(folder: Arc<StoreFolder>) -> Self {
        StoreEngine {
            folder,
            environment: Box::new(HostEnvironment),
            #[cfg(debug_assertions)]
            broken_roots: Mutex::default(),
        }
    }

    /// The store folder files are hosted from.
    pub(crate) fn folder(&self) -> &Arc<StoreFolder> {
        &self.folder
    }

    /// The version `file` is hosted at, for reading.
    pub fn read<'h>(&self, file: &'h Hosted) -> super::reading::Reading<'h> {
        #[cfg(debug_assertions)]
        let broken = self
            .broken_roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&file.name);
        #[cfg(not(debug_assertions))]
        let broken = false;
        super::reading::Reading::of_store(file, file.store_file(), broken)
    }

    /// From now on the root of the file named `file` does not open: every
    /// reading of it is broken, as one whose root page no longer reads.
    /// Only in debug builds, for tests.
    #[cfg(debug_assertions)]
    pub(crate) fn break_root(&self, file: &str) {
        self.broken_roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(file.to_owned());
    }

    /// Run `operation` on `file` as the store engine can: the lock table's
    /// operations as the file engine runs them, op60 with the modification
    /// count read from the file's view, a save as a read-only file's
    /// (`FileNotSaved::ReadOnly`), and every other operation, each of which
    /// would change the file, refused without running ([`unavailable`]).
    pub fn submit_with(
        &self,
        file: &Hosted,
        operation: Operation,
        credentials: Credentials,
    ) -> Outcome {
        super::reading::assert_no_reading_held("an operation submitted");
        match operation {
            Operation::UpgradeLock(_)
            | Operation::ReleaseLock(_)
            | Operation::ReleaseLocks(_)
            | Operation::TakeScriptLock(_)
            | Operation::ReleaseScriptLock(_)
            | Operation::ReleaseSessionLocks(_) => {
                let mut locks = Locks::new(file.locks(&WRITER));
                let outcome = run(
                    operation,
                    credentials,
                    &file.name,
                    Hold::LockTable,
                    &mut locks,
                    &*self.environment,
                );
                locks.keep();
                outcome
            }
            Operation::TakeLock(op) => {
                // op60 reads the node's modification count through the
                // file's tree, as the file engine does through its view.
                let stored = file.store_file();
                let view = match stored.view() {
                    Ok(view) => view,
                    Err(error) => {
                        warn!(
                            "{:?}: op60: the file's tree cannot be read: {error}",
                            file.name
                        );
                        return unavailable(Operation::TakeLock(op));
                    }
                };
                let mut locks = Locks::new(file.locks(&WRITER));
                let reply = crate::writes::lock(op, &file.name, &view, &mut locks);
                locks.keep();
                Outcome::new(Reply::TakeLock(reply))
            }
            Operation::SaveFile => Outcome::new(Reply::SaveFile(Err(FileNotSaved::ReadOnly))),
            other => {
                info!("{:?}: not done: {UNAVAILABLE}", file.name);
                unavailable(other)
            }
        }
    }

    pub fn submit(&self, file: &Hosted, operation: Operation) -> Outcome {
        self.submit_with(file, operation, Credentials::None)
    }

    /// A draft is a write: what reads left waiting is never stored (none
    /// is noted on the store engine), and a program's own writes are
    /// refused as on a file hosted read-only.
    pub fn submit_draft(&self, file: &Hosted, draft: Draft) -> Outcome {
        let operation = match draft {
            Draft::ChangeSchema { writes } if !writes.is_empty() => {
                Operation::ChangeSchema(super::ChangeSchema {
                    writes,
                    member_keys: Vec::new(),
                    indexes: Vec::new(),
                })
            }
            Draft::ChangeSchema { .. } | Draft::StoreIndexes => {
                return Outcome::new(Reply::StoreIndexes(Ok(())))
            }
        };
        self.submit(file, operation)
    }

    /// Why `file` takes no changes: the store engine takes none yet. The
    /// cause its hosting set as it hosted the file (`Hosted::from_store`),
    /// which readers that hold no lock read from the same cell; the
    /// engine's own answer does not hang on that cell having been filled,
    /// since every write's admission asks it, so a file with an empty cell
    /// is read-only too, for the store engine's cause.
    pub fn read_only(&self, file: &Hosted) -> Option<ReadOnlyCause> {
        Some(file.read_only_cause().unwrap_or(ReadOnlyCause::StoreEngine))
    }

    /// Whether this engine saves a hosted file by writing the file it was
    /// loaded from: never; it reads its source once, to import it.
    pub fn saves_to_source(&self) -> bool {
        false
    }

    /// The device and inode of the `.fmp12` the file was imported from or
    /// checked against when it was hosted.
    pub fn file_on_disk(&self, file: &Hosted) -> Option<FileId> {
        file.store_file().on_disk
    }
}

/// The answer to `operation`, which would change the file, refused
/// without running: a typed "unavailable", FileMaker's error 3 ("Command
/// is unavailable"; OpenMaker's choice). Each reply carries it where it
/// has a status (`not_run`): an authoring edit is refused with status 3
/// and says nothing was changed. A server script's steps meet the script
/// host's 6, "File is read-only", before they reach it
/// (`ServerHost::require_edit`). Nothing is
/// stored and no client is told of a change.
fn unavailable(operation: Operation) -> Outcome {
    let error = StorageError {
        code: UNAVAILABLE_CODE,
        message: UNAVAILABLE.to_owned(),
        unknown: false,
    };
    match operation {
        Operation::EditDesign(_) => Outcome::new(Reply::EditDesign(Edited {
            reply: design::Reply::Refused {
                status: design::status::UNSUPPORTED,
                message: format!("Nothing was changed: {UNAVAILABLE}."),
                current: None,
            },
            not_stored: None,
        })),
        other => not_run(other, &error),
    }
}

/// FileMaker's error 3, "Command is unavailable".
const UNAVAILABLE_CODE: u16 = 3;

/// Why the store engine computes no state for a file ([`derived_of`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Underived {
    /// What it reads of the file does not read, or is past the limit it
    /// reads whole.
    Read(ReadError),
    /// The file's decoded accounts would keep `kept` bytes together, more
    /// than `limit` ([`crate::hosting::kept_by_accounts`]): refused before
    /// any account is decoded.
    AccountsTooLarge { kept: usize, limit: usize },
}

impl From<ReadError> for Underived {
    fn from(error: ReadError) -> Self {
        Underived::Read(error)
    }
}

/// The state of `file` the store engine computes from `view` when it is
/// hosted, page 0 as imported ([`derived_within`], its accounts within
/// [`HOSTING_LIMIT`]).
pub(crate) fn derived_of(
    view: &dyn View,
    name: &str,
    page_zero: &[u8],
) -> Result<Derived, Underived> {
    derived_within(view, name, page_zero, HOSTING_LIMIT)
}

/// [`derived_of`], refused when what its decoded accounts would keep
/// together passes `kept_limit` ([`crate::hosting::kept_by_accounts`]),
/// however small each account's and each set's tree is: counted from the
/// tree first, so that a file past the limit is refused having decoded no
/// account.
pub(crate) fn derived_within(
    view: &dyn View,
    name: &str,
    page_zero: &[u8],
    kept_limit: usize,
) -> Result<Derived, Underived> {
    let catalog = crate::derived::read_catalog(view).map_err(|e| match e {
        // A catalog past what the reader reads whole (`Capped`).
        om_hbam::Error::TooLarge { limit } => ReadError::TooLarge {
            path: Vec::new(),
            limit,
        },
        e => ReadError::Unreadable {
            path: Vec::new(),
            why: format!("the schema does not read: {e}"),
        },
    })?;
    let kept = crate::hosting::kept_by_accounts(view)?;
    if kept > kept_limit {
        return Err(Underived::AccountsTooLarge {
            kept,
            limit: kept_limit,
        });
    }
    let mut derived = Derived::new(view, catalog, name)?;
    // Accounts that cannot be read whole (past the limit, or unreadable)
    // would leave the file listed and every login failing: refused, as a
    // catalog past the limit is, and the file is not hosted.
    if let Err(error) = derived.accounts() {
        return Err(Underived::Read(error.clone()));
    }
    derived.set_page_zero(page_zero);
    Ok(derived)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use om_store::sim::Sim;

    use super::*;
    use crate::scripts::fixture;

    const NAME: &str = "Tasks.fmp12";

    fn open(sim: &Sim) -> StoreFolder {
        StoreFolder::open_with(Arc::new(sim.fs()), &sim.random(), folder::tests::small()).unwrap()
    }

    /// The fixture's file with tasks 1 to `tasks`, as bytes.
    fn file(tag: &str, tasks: u64) -> Vec<u8> {
        let mut tree = fixture::tree(&[], true);
        fixture::add_tasks(&mut tree, 1..=tasks);
        let file = fixture::TempFile::from_tree(tag, &tree);
        std::fs::read(&file.0).unwrap()
    }

    /// What hosting reads whole of a file on the store engine is read
    /// within a limit ([`HOSTING_LIMIT`]): past it the state it derives is
    /// refused as too large, never read whole.
    #[test]
    fn hosting_reads_nothing_whole_past_its_limit() {
        let source = file("store-capped", 10);
        let sim = Sim::new(4);
        let folder = open(&sim);
        let held = folder.hold(NAME, Cursor::new(&source)).unwrap();
        let view = view_of(&held.view, held.id).unwrap();
        assert!(derived_of(&Capped::new(&view, HOSTING_LIMIT), NAME, &held.page_zero).is_ok());
        let refused = derived_of(&Capped::new(&view, 256), NAME, &held.page_zero);
        assert!(
            matches!(
                refused,
                Err(Underived::Read(ReadError::TooLarge { limit: 256, .. }))
            ),
            "{:?}",
            refused.err()
        );
    }

    /// A file whose accounts cannot be read whole within the limit is not
    /// hosted, as one whose catalog cannot: its derived state is refused
    /// as too large rather than kept with its accounts unreadable, which
    /// would leave it listed and every login failing. The same file without
    /// the large account derives within the same limit.
    #[test]
    fn a_file_whose_accounts_pass_the_limit_is_refused() {
        let limit = 128 << 10;
        let derive = |tag: &str, large_account: bool| {
            let mut tree = fixture::tree(&[], true);
            if large_account {
                // Admin's record (key 2) with a member of 256 KiB.
                tree.put(
                    &[&[23], &[1], &[5], &[2], &[0x7f]],
                    om_hbam::OwnedNode::leaf(Vec::new(), vec![0x5a; 256 << 10]),
                );
            }
            let source = std::fs::read(&fixture::TempFile::from_tree(tag, &tree).0).unwrap();
            let sim = Sim::new(6);
            let folder = open(&sim);
            let held = folder.hold(NAME, Cursor::new(&source)).unwrap();
            let view = view_of(&held.view, held.id).unwrap();
            derived_of(&Capped::new(&view, limit), NAME, &held.page_zero).map(|_| ())
        };
        assert_eq!(derive("store-accounts-small", false), Ok(()));
        let refused = derive("store-accounts-large", true);
        assert!(
            matches!(refused, Err(Underived::Read(ReadError::TooLarge { .. }))),
            "{refused:?}"
        );
    }

    /// What the decoded accounts would keep together is held under a limit
    /// before any is decoded (`hosting::kept_by_accounts`,
    /// [`derived_within`]): each account keeps its own copy of its custom
    /// privilege set's rules, so 100 copies of Temp's account on custom set
    /// 4, made large (a 32 KiB member), would keep that set 100 times; the
    /// file is refused as its accounts too large, with no account decoded,
    /// although every tree is far under the limit. The file's own accounts
    /// derive within it, and 200 copies of Clerk's account on the built-in
    /// [Data Entry Only], which keeps no rules, count only their records.
    #[test]
    fn accounts_that_would_keep_too_much_are_refused_before_any_is_decoded() {
        const LIMIT: usize = 1 << 20;
        let derive = |copies: u8, of: u8| {
            let mut tree = fixture::tree(&[], true);
            fixture::add_custom_clerk(&mut tree);
            tree.put(
                &[&[23], &[2], &[5], &[4], &[0x7e]],
                om_hbam::OwnedNode::leaf(Vec::new(), vec![0x5a; 32 << 10]),
            );
            let account = tree.at(&[&[23], &[1], &[5], &[of]]).unwrap().clone();
            for n in 0..copies {
                let key = vec![0x80, n];
                let mut copy = account.clone();
                copy.segment = key.clone();
                tree.put(&[&[23], &[1], &[5], &key], copy);
            }
            let source =
                std::fs::read(&fixture::TempFile::from_tree("store-kept", &tree).0).unwrap();
            let sim = Sim::new(8);
            let folder = open(&sim);
            let held = folder.hold(NAME, Cursor::new(&source)).unwrap();
            let view = view_of(&held.view, held.id).unwrap();
            let kept = crate::hosting::kept_by_accounts(&view).unwrap();
            crate::hosting::DECODED_ACCOUNTS.with(|decoded| decoded.set(0));
            let derived = derived_within(
                &Capped::new(&view, HOSTING_LIMIT),
                NAME,
                &held.page_zero,
                LIMIT,
            )
            .map(|_| ());
            let decoded = crate::hosting::DECODED_ACCOUNTS.with(std::cell::Cell::get);
            (kept, derived, decoded)
        };
        let (few, derived, decoded) = derive(0, 7);
        assert!(few < LIMIT, "{few}");
        assert_eq!(derived, Ok(()));
        assert!(decoded > 0);
        let (many, refused, decoded) = derive(100, 7);
        assert!(many > LIMIT, "{many}");
        assert_eq!(
            refused,
            Err(Underived::AccountsTooLarge {
                kept: many,
                limit: LIMIT
            })
        );
        assert_eq!(decoded, 0, "no account decoded before the refusal");
        let (built_in, derived, _) = derive(200, 3);
        assert!(built_in < 200 << 10, "{built_in}");
        assert_eq!(derived, Ok(()));
    }
}
