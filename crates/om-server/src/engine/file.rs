//! The file engine: each hosted file one `.fmp12`, loaded whole into a
//! `Store` and saved whole (docs/server-storage.md 1, 5).

use log::{info, warn};

use super::transaction::{self, Hold, Locks, Transaction};
use super::{
    not_run, run, ChangeSchema, Credentials, Draft, Edited, Environment, FileNotSaved,
    HostEnvironment, Operation, Outcome, Reply, StorageError, StoreIndexes, WRITER,
};
use crate::hosting::{Hosted, Saving, StoreWriteGuard};
use crate::store::{IndexId, MemberKey, SaveError, Store};

/// The file engine. Its environment is the one operations read the clock
/// and randomness from ([`Environment`]).
pub struct FileEngine {
    environment: Box<dyn Environment>,
    recorder: Option<Recorder>,
    /// The test view reads go through when a test asked for it
    /// (`super::copies`).
    #[cfg(debug_assertions)]
    pub(super) copies: std::sync::RwLock<Option<std::sync::Arc<super::copies::Switch>>>,
    /// Whether each operation's reads and writes through its transaction
    /// are checked (`super::checking`), when a test asked for it.
    #[cfg(debug_assertions)]
    checking_writes: std::sync::atomic::AtomicBool,
    /// The store engine's backing run as a shadow of each operation over a
    /// transaction (`super::shadow`), when a test asked for it.
    #[cfg(debug_assertions)]
    shadow: std::sync::OnceLock<std::sync::Arc<super::shadow::Shadow>>,
}

/// What the engine offers each operation to, by reference, completed and
/// before it runs it: a recording (`engine::tests`). The running server
/// installs none, so the engine keeps no copy of what an operation owns.
/// An account edit's passwords are not part of its operation
/// ([`Credentials`]), so a recording never gets them.
type Recorder = Box<dyn Fn(&Operation) + Send + Sync>;

impl Default for FileEngine {
    fn default() -> Self {
        Self::new(Box::new(HostEnvironment))
    }
}

/// What of the file the engine holds for an operation: what today's code
/// took for each request. op61, op62 and op65 never took the store, nor did
/// a server script's lock and its releases or a session's end, and op60
/// only read it. op13, op73, op86's writes, a find's indexes, op87, op88,
/// op240's save (and a server script's end), Set Next Serial Value, the
/// account edits, the deferred field work finished at opening and a saved
/// found set took the store for writing and never the lock table, which
/// their runs do not use (a found set only when no one held the store,
/// [`FileEngine::try_submit`]); an authoring edit took the store for
/// writing and the lock table only while it took and released its locks;
/// a server script's commit took both from its start.
enum Needs {
    LockTable,
    View,
    Transaction,
}

/// When the engine saves what an operation changed: as each request saved
/// before the engine interface, so that with saves succeeding the file is
/// written as often, and at the same points, as before. Every save is one
/// ([`Hosted::save_change`]), and its result is read: what the operation
/// changed is stored, taken back, or kept with the file taking no more
/// changes ([`FileEngine::submit`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Save {
    /// Nothing to save: lock-table edits only, or a server script's op71,
    /// whose reservation its commit saves, or its end
    /// ([`Save::Requested`]). What it changed stays in memory, unsaved.
    Nothing,
    /// The operation's commit, when it began one: op70, an authoring edit,
    /// a server script's commit and Set Next Serial Value, the account
    /// edits.
    Commit,
    /// A window's saved found set: its commit, saved as the desktop always
    /// saved it, so a failed save raises no alert and logs only the
    /// engine's warning (an unknown outcome is alerted all the same).
    QuietCommit,
    /// A client's op71: its reservation is saved before the ids are
    /// answered (#927); on a read-only file the save fails.
    Reservation,
    /// op72, op13, op86's writes, a find's indexes, op87 and op88: the file
    /// is saved if it holds changes the disk lacks, unless it is hosted
    /// read-only.
    Always,
    /// op73 and the deferred field work finished at opening:
    /// [`Save::Always`] when the work changed the file, which is otherwise
    /// not saved.
    IfChanged,
    /// op240's save, when the file may be written: the reply then says
    /// whether the disk holds every change the file holds. A server
    /// script's end submits it too.
    Requested,
}

fn needs(operation: &Operation) -> Needs {
    match operation {
        Operation::ReserveRecordIds(_)
        | Operation::AdvanceSerial(_)
        | Operation::CommitRecords(_)
        | Operation::UploadToCatalog(_)
        | Operation::ChangeSchema(_)
        | Operation::StoreIndexes(_)
        | Operation::UpdateTable(_)
        | Operation::StoreContainerData(_)
        | Operation::AdjustContainerCount(_)
        | Operation::EditDesign(_)
        | Operation::SaveFile
        | Operation::CommitScriptRecords(_)
        | Operation::SetNextSerial(_)
        | Operation::ChangePassword(_)
        | Operation::ResetPassword(_)
        | Operation::EnableAccount(_)
        | Operation::DeleteAccount(_)
        | Operation::FinishDeferredWork
        | Operation::SaveFoundSet(_) => Needs::Transaction,
        Operation::TakeLock(_) => Needs::View,
        Operation::UpgradeLock(_)
        | Operation::ReleaseLock(_)
        | Operation::ReleaseLocks(_)
        | Operation::TakeScriptLock(_)
        | Operation::ReleaseScriptLock(_)
        | Operation::ReleaseSessionLocks(_) => Needs::LockTable,
    }
}

fn save(operation: &Operation) -> Save {
    match operation {
        Operation::ReserveRecordIds(op) if op.durable => Save::Reservation,
        // An authoring edit or an account edit that changed the file did
        // it in a commit, and so does a server script's Set Next Serial
        // Value.
        Operation::CommitRecords(_)
        | Operation::EditDesign(_)
        | Operation::CommitScriptRecords(_)
        | Operation::SetNextSerial(_)
        | Operation::ChangePassword(_)
        | Operation::ResetPassword(_)
        | Operation::EnableAccount(_)
        | Operation::DeleteAccount(_) => Save::Commit,
        Operation::SaveFoundSet(_) => Save::QuietCommit,
        Operation::AdvanceSerial(_)
        | Operation::UploadToCatalog(_)
        | Operation::ChangeSchema(_)
        | Operation::StoreIndexes(_)
        | Operation::StoreContainerData(_)
        | Operation::AdjustContainerCount(_) => Save::Always,
        Operation::UpdateTable(_) | Operation::FinishDeferredWork => Save::IfChanged,
        Operation::SaveFile => Save::Requested,
        _ => Save::Nothing,
    }
}

/// Whether a read of the file that failed in `operation`'s transaction
/// makes it not stored, with its reply's storage error 800, "a read of the
/// file failed" (docs/server-storage.md 5, "A read that fails"): every
/// operation that runs over a transaction ([`Needs::Transaction`]), the
/// change taken back with its locks and nothing of it kept in memory,
/// whether or not it saves at once (a server script's op71, whose
/// reservation its commit saves, among them), also where its request only
/// reads (op72 with flags 0, op87 with a delta of 0, op240's Save), which
/// then answers 800 rather than from what the failed read left; but a
/// record commit, which answers by `Transaction::past_first_write`, and
/// field work, which takes its whole savepoint back, each storing nothing
/// then either. The file engine's reads never fail but in a test
/// (`READ_FAULT`).
pub(crate) fn unread_rule(operation: &Operation) -> bool {
    matches!(needs(operation), Needs::Transaction)
        && !matches!(
            operation,
            Operation::CommitRecords(_)
                | Operation::CommitScriptRecords(_)
                | Operation::UpdateTable(_)
                | Operation::FinishDeferredWork
        )
}

/// Whether `operation` would change the file, as its value says before it
/// runs: on a file that takes no more changes, only these are refused
/// (docs/server-storage.md 5). op72 that neither replaces nor advances the
/// serial (flags 0) and op87 with a delta of 0 read, and so does a find's
/// draft with no index to store; every other operation that takes the store
/// for writing may change it.
fn changes_file(operation: &Operation) -> bool {
    use om_protocol::write::{SERIAL_INCREMENT, SERIAL_REPLACE};
    match operation {
        Operation::AdvanceSerial(op) => op.request.flags & (SERIAL_REPLACE | SERIAL_INCREMENT) != 0,
        Operation::AdjustContainerCount(op) => op.request.delta != 0,
        Operation::StoreIndexes(op) => !op.indexes.is_empty(),
        _ => true,
    }
}

/// What a completed draft took of what reads left waiting: the member keys
/// and indexes, small values, which wait again when the operation is not
/// stored or its run is left by a panic.
#[derive(Default)]
struct Taken {
    member_keys: Vec<MemberKey>,
    indexes: Vec<IndexId>,
}

impl Taken {
    /// Put it back among what waits in `store`.
    fn put_back(self, store: &mut Store) {
        store.put_back_member_keys(self.member_keys);
        store.put_back_indexes(self.indexes);
    }
}

/// Complete `draft` with what reads left waiting in `store`, which the
/// engine holds for writing (the module doc of [`super`], "Drafts"): all of
/// it, as the first write to hold the store took it before the engine
/// interface, and only what the run will store. Writes refused on a
/// read-only file take nothing, and member keys stay waiting on a
/// read-only file. Also returns what it took ([`Taken`]).
fn complete(draft: Draft, store: &mut Store) -> (Operation, Taken) {
    match draft {
        Draft::ChangeSchema { writes } => {
            if store.is_read_only() && !writes.is_empty() {
                let refused = Operation::ChangeSchema(ChangeSchema {
                    writes,
                    member_keys: Vec::new(),
                    indexes: Vec::new(),
                });
                return (refused, Taken::default());
            }
            let indexes = store.take_indexes_on_demand();
            let member_keys = if store.is_read_only() {
                Vec::new()
            } else {
                store.take_issued_member_keys()
            };
            let taken = Taken {
                member_keys: member_keys.clone(),
                indexes: indexes.clone(),
            };
            let operation = if writes.is_empty() && member_keys.is_empty() {
                Operation::StoreIndexes(StoreIndexes { indexes })
            } else {
                Operation::ChangeSchema(ChangeSchema {
                    writes,
                    member_keys,
                    indexes,
                })
            };
            (operation, taken)
        }
        Draft::StoreIndexes => {
            let indexes = store.take_indexes_on_demand();
            let taken = Taken {
                member_keys: Vec::new(),
                indexes: indexes.clone(),
            };
            (Operation::StoreIndexes(StoreIndexes { indexes }), taken)
        }
    }
}

impl FileEngine {
    pub fn new(environment: Box<dyn Environment>) -> Self {
        FileEngine {
            environment,
            recorder: None,
            #[cfg(debug_assertions)]
            copies: Default::default(),
            #[cfg(debug_assertions)]
            checking_writes: Default::default(),
            #[cfg(debug_assertions)]
            shadow: Default::default(),
        }
    }

    /// Check each operation's reads and writes through its transaction
    /// (`super::checking`, `Server::checking_reads`).
    /// Nothing in a release build, which has no check.
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub(crate) fn check_writes(&self) {
        #[cfg(debug_assertions)]
        {
            self.checking_writes
                .store(true, std::sync::atomic::Ordering::Relaxed);
            if super::shadow::asked() {
                self.shadow_writes();
            }
        }
    }

    /// Run each operation over a transaction again on the store engine's
    /// backing and compare (`super::shadow`).
    #[cfg(debug_assertions)]
    pub(crate) fn shadow_writes(&self) {
        self.shadow.get_or_init(Default::default);
    }

    /// [`Self::shadow_writes`] for a server under real clients
    /// (`Shadow::live`): a difference is logged, never panicked with, and
    /// the notes go to `log`, made new. An error when it cannot be made,
    /// and when a shadow is on already: a test's (`Self::check_writes`),
    /// which panics on a difference and appends its notes, is not taken
    /// for a server's.
    #[cfg(debug_assertions)]
    pub(crate) fn shadow_writes_live(&self, log: Option<&std::path::Path>) -> std::io::Result<()> {
        let already = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the shadow is on already, as a test's: a server under real clients switches \
                 it on by itself, once",
            )
        };
        if self.shadow.get().is_some() {
            return Err(already());
        }
        let shadow = super::shadow::Shadow::live(log)?;
        self.shadow
            .set(std::sync::Arc::new(shadow))
            .map_err(|_| already())
    }

    /// Make a twin again once its store grew by `pages` past twice those it
    /// was made with: for tests of that bound.
    #[cfg(all(test, debug_assertions))]
    pub(crate) fn shadow_slack(&self, pages: usize) {
        if let Some(shadow) = self.shadow.get() {
            shadow.set_slack(pages);
        }
    }

    /// The shadow's twin of `file`'s current load written into `target`
    /// as the store engine's export of it would be, from the change number
    /// `file`'s last save started from: byte for byte the file that save
    /// wrote, when the twin holds what the file engine held. `None` when
    /// the shadow is off, the load has no twin or the file was not saved.
    #[cfg(all(test, debug_assertions))]
    pub(crate) fn shadow_export(
        &self,
        file: &Hosted,
        target: &mut std::fs::File,
    ) -> Option<Result<(), super::export::ExportError>> {
        let shadow = self.shadow.get()?;
        let store = file.read_store();
        let change_number = store.saved_from()?;
        let key = (file.id, store.derived().instance());
        let page_zero = store.derived().page_zero().to_vec();
        drop(store);
        shadow.export_twin(key, &page_zero, change_number, target)
    }

    /// What the shadow compared so far, when it is on.
    #[cfg(debug_assertions)]
    pub(crate) fn shadow_counts(&self) -> Option<super::ShadowCounts> {
        self.shadow.get().map(|shadow| shadow.counts())
    }

    /// Let go of the twin of `file`'s load, whose close completed.
    #[cfg(debug_assertions)]
    pub(crate) fn release_twin(&self, file: &Hosted) {
        if let Some(shadow) = self.shadow.get() {
            let instance = file.read_store().derived().instance();
            shadow.release((file.id, instance));
        }
    }

    /// This engine, offering each operation it runs to `recorder` first
    /// ([`Recorder`]).
    #[cfg(all(test, debug_assertions))]
    pub fn recording(mut self, recorder: impl Fn(&Operation) + Send + Sync + 'static) -> Self {
        self.recorder = Some(Box::new(recorder));
        self
    }

    fn record(&self, operation: &Operation) {
        if let Some(recorder) = &self.recorder {
            recorder(operation);
        }
    }

    /// Run `operation` on `file` and store what it changed before
    /// returning its outcome, which the caller then sends: the reply
    /// encoded, the notices delivered. Operations on one file run one at a
    /// time under the store's write lock, or the lock table's mutex for
    /// those that only edit it (lock order: the module doc of
    /// [`super`]). Each save has one of three outcomes
    /// (docs/server-storage.md 2, rule 4; 5):
    ///
    /// - stored: the outcome as the operation gave it;
    /// - not stored (the save stopped before its rename): everything the
    ///   operation changed is taken back from its journal (the tree, the
    ///   schema read from it, op73's basis), so are the locks it took and
    ///   the member keys and indexes it took from what reads left waiting,
    ///   the releases and the log lines that waited for it are dropped, and
    ///   the outcome is its storage error with no notices
    ///   ([`Outcome::not_stored`]);
    /// - unknown (the folder flush after the rename failed): what it
    ///   changed is kept, as the renamed file holds it, the outcome is its
    ///   storage error saying so with no notices, and the file takes no
    ///   more changes until it is hosted again: every later operation that
    ///   would change it is refused unrun with the storage error, while
    ///   reads and lock requests go on.
    ///
    /// An operation that changed nothing of the tree (a serial read, a
    /// delta of 0) is answered as it was when the save it makes, of
    /// changes others left waiting, fails; those changes wait on, and op240's
    /// Save says whether the disk holds them.
    pub fn submit(&self, file: &Hosted, operation: Operation) -> Outcome {
        self.submit_with(file, operation, Credentials::None)
    }

    /// [`Self::submit`] of an account edit, with the passwords it was given
    /// beside it: Change Password's and Reset Account Password's
    /// ([`Credentials`]). They reach the run and nothing else: not the
    /// recording, which gets the operation alone.
    pub fn submit_with(
        &self,
        file: &Hosted,
        operation: Operation,
        credentials: Credentials,
    ) -> Outcome {
        super::reading::assert_no_reading_held("an operation submitted");
        #[cfg(test)]
        file.read_fault.note(|| submitted(&operation));
        let environment = &*self.environment;
        match needs(&operation) {
            Needs::LockTable => {
                self.record(&operation);
                let mut locks = Locks::new(file.locks(&WRITER));
                let outcome = run(
                    operation,
                    credentials,
                    &file.name,
                    Hold::LockTable,
                    &mut locks,
                    environment,
                );
                locks.keep();
                outcome
            }
            Needs::View => {
                let store = file.read_store();
                self.record(&operation);
                let mut locks = Locks::new(file.locks(&WRITER));
                let outcome = run(
                    operation,
                    credentials,
                    &file.name,
                    Hold::View(&store),
                    &mut locks,
                    environment,
                );
                locks.keep();
                outcome
            }
            Needs::Transaction => {
                self.submit_write(file, file.write_store(&WRITER), credentials, |_| {
                    (operation, Taken::default())
                })
            }
        }
    }

    /// [`Self::submit`], for an operation that takes the store for
    /// writing, only if no one holds the store now: `None` when someone
    /// does, and then nothing ran, nothing was recorded and the operation
    /// is dropped. For work that must not wait on a request: a window
    /// closing on a local file keeps its found set this way
    /// (`LocalHost::save_found_set`).
    pub fn try_submit(&self, file: &Hosted, operation: Operation) -> Option<Outcome> {
        match needs(&operation) {
            Needs::Transaction => {
                let store = file.try_write_store(&WRITER)?;
                #[cfg(test)]
                file.read_fault.note(|| submitted(&operation));
                Some(self.submit_write(file, store, Credentials::None, |_| {
                    (operation, Taken::default())
                }))
            }
            Needs::LockTable | Needs::View => Some(self.submit(file, operation)),
        }
    }

    /// Complete `draft` with what reads left waiting in `file`, under the
    /// store's write lock, and run the operation it becomes as
    /// [`Self::submit`] does, in the same hold. A recording gets the
    /// completed operation ([`Self::recording`]), which [`Self::submit`]
    /// replays.
    pub fn submit_draft(&self, file: &Hosted, draft: Draft) -> Outcome {
        super::reading::assert_no_reading_held("an operation submitted");
        #[cfg(test)]
        file.read_fault
            .note(|| format!("draft {}", submitted(&draft)));
        self.submit_write(
            file,
            file.write_store(&WRITER),
            Credentials::None,
            |store| complete(draft, store),
        )
    }

    /// Run the operation `operation` gives for `store`, `file`'s, which
    /// the caller took for writing, with what it took of what reads left
    /// waiting ([`complete`]), and store it ([`Self::submit`]). On a file
    /// that takes no more changes the operation is refused unrun, and what
    /// it took waits again. If the run is left by a panic, what it changed
    /// is taken back and what it took waits again.
    fn submit_write(
        &self,
        file: &Hosted,
        mut store: StoreWriteGuard<'_>,
        credentials: Credentials,
        operation: impl FnOnce(&mut Store) -> (Operation, Taken),
    ) -> Outcome {
        let (operation, taken) = operation(&mut store);
        if let Some(why) = store.writes_refused().filter(|_| changes_file(&operation)) {
            let error = StorageError::refused(why);
            taken.put_back(&mut store);
            warn!("{:?}: not done: {error}", file.name);
            return not_run(operation, &error);
        }
        self.record(&operation);
        let save = save(&operation);
        let unread_rule = unread_rule(&operation);
        let mut locks = Locks::new(file.locks(&WRITER));
        // The shadow's twin of the file, and the draws and the calls of the
        // lock table of this run recorded for it (`super::shadow`).
        #[cfg(debug_assertions)]
        let shadowed = self
            .shadow
            .get()
            .and_then(|shadow| shadow.begin(file, &store, &operation, &credentials));
        #[cfg(debug_assertions)]
        if shadowed.is_some() {
            locks.record_calls();
        }
        #[cfg(debug_assertions)]
        let recorder = shadowed
            .as_ref()
            .map(|_| super::shadow::Recorder::new(&*self.environment));
        #[cfg(debug_assertions)]
        let environment: &dyn Environment = match &recorder {
            Some(recorder) => recorder,
            None => &*self.environment,
        };
        #[cfg(not(debug_assertions))]
        let environment: &dyn Environment = &*self.environment;
        let mut tx = Transaction::new(&mut store);
        #[cfg(debug_assertions)]
        if self
            .checking_writes
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            tx.checked();
        }
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let outcome = run(
                operation,
                credentials,
                &file.name,
                Hold::Transaction(&mut tx),
                &mut locks,
                environment,
            );
            // The derived state follows the operation's last writes.
            tx.settle();
            outcome
        }));
        let mut outcome = match ran {
            Ok(outcome) => outcome,
            Err(panic) => {
                let journal = tx.backing.into_journal();
                unwound(file, &mut store, journal, taken, locks, panic)
            }
        };
        let unread = tx.failed_read().filter(|_| unread_rule);
        #[cfg(debug_assertions)]
        let check = tx.check.take();
        #[cfg(debug_assertions)]
        let file_run = shadowed
            .as_ref()
            .map(|_| super::shadow::FileRun::of(&tx, &outcome, &mut locks));
        let Transaction {
            backing,
            committing,
            reserved,
            stored_lines,
            released_libraries,
            emptied_libraries,
            ..
        } = tx;
        let mut journal = backing.into_journal();
        // The accounts follow the change in the same step, before its save
        // (an account edit's, an op13 upload of the security catalog's):
        // a save that is not written puts back those from before with it.
        // Left by a panic, they are taken back with the change, as a run
        // left by one is.
        let followed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.follow_accounts(Some(&mut journal));
        }));
        if let Err(panic) = followed {
            unwound(file, &mut store, journal, taken, locks, panic);
        }
        // The operation's writes said all it changed (a test's check).
        #[cfg(debug_assertions)]
        let settled = match check {
            Some(check) => {
                let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    check.finish(&store, &journal)
                }));
                match checked {
                    Ok(settled) => Some(settled),
                    Err(panic) => unwound(file, &mut store, journal, taken, locks, panic),
                }
            }
            None => None,
        };
        // The operation run again on the shadow's twin, its run compared.
        #[cfg(debug_assertions)]
        let twin = match (shadowed, recorder, file_run) {
            (Some(shadowed), Some(recorder), Some(file_run)) => {
                Some(shadowed.run(&file.name, recorder.into_draws(), file_run))
            }
            _ => None,
        };
        // An authoring edit's locks, released once the store is let go.
        let held = locks.after_stored();
        let effects = journal.changed();
        let saves = match save {
            Save::Nothing => false,
            Save::Commit | Save::QuietCommit => committing,
            Save::Reservation => reserved,
            Save::Always => !store.is_read_only(),
            Save::IfChanged => {
                matches!(
                    outcome.reply,
                    Reply::UpdateTable(Ok(true)) | Reply::FinishDeferredWork(Ok(true))
                ) && !store.is_read_only()
            }
            Save::Requested => outcome.reply == Reply::SaveFile(Ok(())),
        };
        let saved = if unread.is_some() {
            // Nothing of it is stored: everything it changed is taken back.
            store.roll_back(journal);
            Ok(())
        } else if !saves {
            // Kept in memory, unsaved: lock-table edits, what waits for a
            // later save, what a read-only file holds in memory.
            drop(journal);
            Ok(())
        } else if save == Save::Reservation && store.is_read_only() {
            store.roll_back(journal);
            Err(SaveError::NotWritten(std::io::Error::new(
                std::io::ErrorKind::ReadOnlyFilesystem,
                "the file is hosted read-only",
            )))
        } else {
            let saving = match save {
                Save::Commit => Saving::Commit,
                Save::QuietCommit => Saving::QuietCommit,
                _ => Saving::Change,
            };
            file.save_change(&mut store, journal, saving)
        };
        // Whether the change stays: stored, kept without a save, or written
        // with an unknown outcome.
        #[cfg(debug_assertions)]
        let ended = match &saved {
            _ if unread.is_some() => super::shadow::FileEnd::NotStored,
            Ok(()) if saves => super::shadow::FileEnd::Stored,
            Ok(()) => super::shadow::FileEnd::Unsaved,
            Err(error) if error.is_unknown() => super::shadow::FileEnd::Stored,
            Err(SaveError::NotWritten(error))
                if error.kind() == std::io::ErrorKind::InvalidData =>
            {
                super::shadow::FileEnd::Content(error.to_string())
            }
            Err(_) => super::shadow::FileEnd::NotStored,
        };
        let outcome = match saved {
            _ if unread.is_some() => {
                #[cfg(debug_assertions)]
                if let Some(settled) = &settled {
                    settled.after_roll_back(&store);
                }
                locks.take_back();
                taken.put_back(&mut store);
                let error = StorageError::unread();
                warn!("{:?}: not stored: {error}", file.name);
                outcome.unread(&error)
            }
            Ok(()) => {
                #[cfg(debug_assertions)]
                if let Some(settled) = &settled {
                    settled.after_stored(&store);
                }
                stored(file, &released_libraries, &emptied_libraries);
                locks.keep();
                for line in stored_lines {
                    info!("{line}");
                }
                outcome
            }
            Err(error) if error.is_unknown() => {
                // The renamed file holds the change: the tree keeps it, as
                // what was derived from it does, and the file takes no
                // more changes (`Hosted::save_change`).
                #[cfg(debug_assertions)]
                if let Some(settled) = &settled {
                    settled.after_stored(&store);
                }
                stored(file, &released_libraries, &emptied_libraries);
                locks.keep();
                for line in stored_lines {
                    info!("{line} (not confirmed on disk)");
                }
                let error = StorageError::of(&error);
                if effects || outcome.reply == Reply::SaveFile(Ok(())) {
                    outcome.not_stored(&error)
                } else {
                    outcome
                }
            }
            Err(error) => {
                let error = StorageError::of(&error);
                if !effects {
                    // Nothing of its own to take back: what others left
                    // waiting waits on (`Hosted::save_change` alerted it),
                    // and what it took waits again. The store still took
                    // back its (empty) journal and the indexes the file
                    // cannot hold (`Store::save_commit`).
                    #[cfg(debug_assertions)]
                    if let Some(settled) = &settled {
                        settled.after_roll_back(&store);
                    }
                    taken.put_back(&mut store);
                    locks.keep();
                    if outcome.reply == Reply::SaveFile(Ok(())) {
                        outcome.reply = Reply::SaveFile(Err(FileNotSaved::Failed(error)));
                    }
                    outcome
                } else {
                    // The journal was put back (`Store::save_commit`).
                    #[cfg(debug_assertions)]
                    if let Some(settled) = &settled {
                        settled.after_roll_back(&store);
                    }
                    locks.take_back();
                    taken.put_back(&mut store);
                    if let Reply::EditDesign(Edited {
                        not_stored: Some(not_stored),
                        ..
                    }) = &outcome.reply
                    {
                        warn!("{:?}: {}: {error}", file.name, not_stored.not_done);
                    }
                    if outcome.reply == Reply::SaveFoundSet(true) {
                        warn!(
                            "{}: keeping the window's found set failed, taken back: {error}",
                            file.name
                        );
                    }
                    // The work list is back, and the file cannot hold the
                    // work finished: served read-only, as when the work
                    // cannot be done (`field_work::recover`).
                    let kept = outcome.reply == Reply::FinishDeferredWork(Ok(true));
                    let outcome = outcome.not_stored(&error);
                    if kept {
                        outcome.work_kept()
                    } else {
                        outcome
                    }
                }
            }
        };
        // What the outcome asks of the file's state, here alone: the
        // operation's (work that cannot be done) and its save's (finished
        // work that could not be saved), after the save (#809).
        if let Some(cause) = outcome.holds_read_only {
            store.set_read_only(cause);
        }
        // The twin follows, and must hold what the file engine holds.
        #[cfg(debug_assertions)]
        let differs = twin.and_then(|twin| twin.finish(&store, ended).err());
        drop(store);
        transaction::release(file.locks(&WRITER), held);
        #[cfg(debug_assertions)]
        if let Some(difference) = differs {
            // A test fails on it. Under real clients it is logged, and the
            // operation answers as the file engine answered it, with all
            // that follows its answer (`Shadow::logs_differences`).
            let logged = self
                .shadow
                .get()
                .is_some_and(|shadow| shadow.logs_differences());
            if logged {
                log::error!(
                    "{:?}: the store engine's backing answered otherwise than the file \
                     engine's: {difference}",
                    file.name
                );
            } else {
                panic!(
                    "{:?}: the store engine's backing answered otherwise than the file \
                     engine's: {difference}",
                    file.name
                );
            }
        }
        outcome
    }
}

/// Take back an operation of `file` left by `panic`, then let the panic go
/// on: what it changed is put back from `journal`, member keys it wrote and
/// indexes it stored included, what it `taken` of what reads left waiting
/// waits again, and the locks it took are released, an authoring edit's
/// too, as when its save is not written (docs/server-storage.md 5, "Taking
/// a change back"). The store counts as changed since its last save: an
/// unwind can leave what no journal holds ([`Store::roll_back_unwound`]).
/// The lock table is taken under the store, in the engine's lock order.
fn unwound(
    file: &Hosted,
    store: &mut Store,
    journal: crate::store::Journal,
    taken: Taken,
    mut locks: Locks<'_>,
    panic: Box<dyn std::any::Any + Send>,
) -> ! {
    store.roll_back_unwound(journal);
    taken.put_back(store);
    let held = locks.after_stored();
    locks.take_back();
    transaction::release(file.locks(&WRITER), held);
    std::panic::resume_unwind(panic)
}

/// What follows from an operation's change once the file holds it (stored,
/// or kept with an unknown outcome): the thumbnails of the libraries a
/// deleted table took, forgotten under the store, and those of libraries a
/// server script's commit emptied, whose member ids start again, forgotten
/// under the store and the lock table, as a server script's commit always
/// forgot them.
fn stored(file: &Hosted, released: &[Vec<Vec<u8>>], emptied: &[Vec<Vec<u8>>]) {
    if released.is_empty() && emptied.is_empty() {
        return;
    }
    let mut thumbnails = file.thumbnails.lock().expect("thumbnail lock");
    for library in released.iter().chain(emptied) {
        thumbnails.forget_library(library);
    }
}

/// The name of what a test's read fault notes as submitted
/// (`hosting::ReadFault::since`): its variant, without its contents.
#[cfg(test)]
fn submitted(what: &dyn std::fmt::Debug) -> String {
    let debug = format!("{what:?}");
    debug
        .split(['(', ' ', '{'])
        .next()
        .unwrap_or_default()
        .to_owned()
}
