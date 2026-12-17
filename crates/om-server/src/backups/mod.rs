//! Backups of the hosted files: FileMaker Server's backup schedules, Back
//! Up Now, retention and preserved backups (docs/re/backups.md; what
//! OpenMaker does and its limits: docs/admin-console.md, "Backups").
//!
//! **A backup** is a folder in its schedule's target folder, laid out as
//! FileMaker Server lays one out (re 2): `<schedule>_YYYY-MM-DD_HHMM`
//! (the run's start, the scheduler's local time) holding FileMaker's
//! `backup.config` (label, start time in UTC, preserved, id) and
//! `Databases/` with a copy of each chosen file. OpenMaker Server has no
//! database folder of its own: `Databases/` holds the files as they lie
//! below the deepest folder that holds every hosted file, so that copying
//! it back restores them (inf). A file's externally stored container data
//! (`RC_Data_FMS/<file>/` beside it) is copied beside its copy, where
//! FileMaker Server puts it (re 2.1, read in its code). A linked or
//! unreadable container folder fails the run. Inside it Unix logs and
//! skips special entries, while Windows fails the run on reparse points.
//! Every container file is copied on every run: FileMaker
//! links those unchanged since the last backup (re 2.3, #493).
//!
//! **Through folder handles** (`fs`): each operation opens its target
//! folder once, lists and opens children relative to it, and deletes by
//! handle without following links. Unix renames through the folder handle.
//! Windows holds the resolved directory chain open during a rename and
//! verifies its identity. Container data is read through handles too.
//!
//! **A backup folder holds only backups**: one that holds a hosted file or
//! its container data, or lies in a hosted file's container data folder,
//! is refused when the server is set up ([`check_folder`]); a target that
//! comes to lie in container data is not used; and no backup folder that
//! hosted data has come to lie in is deleted (retention, Delete, the
//! cleanup of unfinished backups). Folders are compared by device and
//! inode numbers, found where the server reads the hosted files, links
//! followed (`fs::Protected`).
//!
//! **Consistency.** OpenMaker Server writes each change of a file as a
//! complete new file renamed over the old one, and never writes a file in
//! place (`crate::store::Store::save`). A run opens each file while it
//! holds the file's store for reading, so that no save is half done, and
//! lets go at once ([`crate::engine::FileEngine::stored`]): the descriptor
//! names that version of the file whatever later saves rename over it, so
//! the copy made from it is a snapshot of one save. The copy is an export
//! of that file (`crate::engine::export::copy`): copied by the kernel where
//! the system can, as before, checked to be as long as the file was when it
//! was opened, without a name and then linked to it where the folder's
//! file system can, else under its name as before (`crate::staged`). It is
//! not read back: that is FileMaker's Verify option
//! ([#158](https://github.com/OpenMaker-Dev/openmaker/issues/158)), which
//! OpenMaker does not have. The store is held only for that open call,
//! never while the file is copied. Clients see no pause (FileMaker Server
//! pauses each file at the end of its copy, re 3): a client's write waits
//! at most for one `open`, and a save in progress delays the backup, not
//! the client. Changes a failed save left in memory are not in the copy;
//! the run logs a warning.
//!
//! **On Unix unchanged files are linked**, as FileMaker does (re 2.3): when the
//! file holds what it held at this schedule's last complete backup made in
//! this process ([`Contents`]: on the file engine the same load of the
//! file and no save since, `Store::saves`; on the store engine the same
//! file of the store, by its id, and the same entry last changing its
//! tree), its entry is a hard link to that backup's copy,
//! while that copy is still the file the run made. A file closed and
//! opened again keeps its id, and is linked only when what it holds is
//! the same. After a restart, the first run of each schedule copies every
//! file. Windows always makes independent copies.
//!
//! **A run** writes `<name>_InProgress`, flushes every file and folder,
//! and renames it to `<name>` once it is complete, so a crash never leaves
//! a backup that looks finished. A run that fails or is cancelled removes
//! its folder (FileMaker's Keep Cancelled Backups off). The folder carries
//! a marker naming the process writing it ([`MARKER`]) until it is
//! complete; the schedule's next run removes an `_InProgress` folder whose
//! marker, exactly in this server's form, names a process that is gone,
//! and leaves any other alone. If the target folder cannot be flushed
//! after the rename, the run fails, the backup stays, and no older backup
//! is deleted. After a run that completed, it deletes the schedule's
//! oldest backups past its keep count among those that are not preserved
//! ([`BackupTask::keep`]): only folders of that schedule's name with a
//! `backup.config`, in the target folder; but not one that is the newest
//! backup of the schedule holding a hosted file (open or closed, at its
//! place in the layout) that no newer backup that stays holds, so that a
//! run which left a closed file out never retires the last backup of it
//! (OpenMaker's choice). It reads names only, not whether a copy can be
//! restored, and never deletes what the keep count alone would not. A folder is removed through the
//! handle it was checked on, its contents first and then its name, which
//! fails unless the name still holds an empty folder. One run copies at a
//! time across the server (FileMaker's Parallel Backup off); a run due
//! meanwhile waits for its turn.
//!
//! **Preserved state and labels** live in each backup's `backup.config`,
//! where FileMaker keeps them; the backups are listed from the target
//! folders each time, so a folder copied in or out is seen as it is.
//!
//! The process log has FileMaker's event log lines (re 4) where they hold:
//! `Schedule "S" running.`, `Starting to back up N database(s) to folder
//! "...".`, `Starting to back up database "F", current status: Normal`,
//! the hard-link line, `Backup of "F" completed, current status: Normal`,
//! `Deleted backup folder "...".` and `Schedule "S" completed.`; failures
//! and cancels are OpenMaker's own lines.

mod config;
mod fs;
#[cfg(windows)]
pub(crate) use fs::{Folder as WindowsFolder, Kind as WindowsKind};

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use jiff::civil::DateTime;
use jiff::{Timestamp, Zoned};
use log::{debug, error, info, warn};

use crate::anchored::{FileAt, FileId};
use crate::connection::Shared;
use crate::engine::{export, Destination, ExportError, Progress};
use crate::hosting::{save_error, Hosted};
use crate::schedules::{BackupFiles, BackupTask};
use crate::scripts::AbortReason;

pub use config::MAX_LABEL_CHARS;
use config::{Config, AUTO_BACKUP, IN_PROGRESS, ON_DEMAND};
use fs::{CopyError, Folder, Identity, Kind, Protected};

/// The most backups a schedule keeps (FileMaker's limit, 99).
pub const MAX_KEEP: u8 = 99;

/// The longest backup schedule name in characters (FileMaker's) and in
/// bytes, which keeps its folder names within a file system's 255.
const MAX_SCHEDULE_CHARS: usize = 100;
const MAX_SCHEDULE_BYTES: usize = 200;

/// The most entries read from one target folder to find its backups.
const MAX_FOLDER_ENTRIES: usize = 100_000;

/// The folder a backup holds its copies in.
const DATABASES: &str = "Databases";

/// The folder beside a hosted file that holds its externally stored
/// container data (re/containers.md 8.1).
const CONTAINER_FOLDER: &str = "RC_Data_FMS";

/// A run's errors (OpenMaker's choice of FileMaker codes; FileMaker
/// Server's for backups are unmeasured): 1 "User canceled action" for a
/// cancel, 802 "Unable to open file" when no hosted file is chosen or one
/// cannot be read, and a save's codes when the backup cannot be written
/// ([`save_error`]: 800, 809 for a full disk, 810 for a read-only one).
/// A run that panics fails with -1 (`crate::schedules`).
const CANCELLED: i32 = 1;
const UNOPENABLE: i32 = 802;
const CANNOT_WRITE: i32 = 800;

/// A backup, as the administrator sees it (the Backups tab, re 4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupInfo {
    /// Its id (`backup.config`'s 32 hex digits), which names it to
    /// [`crate::ServerHandle::preserve_backup`] and the others.
    pub id: String,
    /// The schedule its folder name names.
    pub schedule: String,
    /// Its folder's name, `<schedule>_YYYY-MM-DD_HHMM`.
    pub folder: String,
    /// Its folder.
    pub path: PathBuf,
    /// When its run started, as its folder name says (the server's local
    /// time, to the minute).
    pub started: DateTime,
    /// When its run started, as its `backup.config` says, if that reads.
    pub time: Option<Timestamp>,
    /// "Auto-backup", "On-demand", or the administrator's.
    pub label: String,
    /// Kept from automatic deletion.
    pub preserved: bool,
    /// The bytes of its files (a file it shares with other backups by a
    /// hard link counts in each).
    pub size: u64,
}

/// A backup run under way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupProgress {
    pub schedule: String,
    /// When it started, by the schedules' clock.
    pub started: Zoned,
    /// Back Up Now (or Run Now) started it.
    pub on_demand: bool,
    /// It waits for another backup to finish.
    pub waiting: bool,
    /// How many files it backs up, and how many it has done.
    pub files: usize,
    pub files_done: usize,
    /// The bytes it has copied (a linked file copies none).
    pub bytes_copied: u64,
}

/// Errors managing backups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackupError {
    /// No backup has this id.
    NotFound(String),
    /// Several backups have this id (a folder copied within the backup
    /// folders): none is changed.
    Ambiguous(String),
    /// Only a preserved backup is deleted by hand.
    NotPreserved(String),
    /// A label that cannot be one.
    InvalidLabel(String),
    /// The backup could not be changed.
    Io(String),
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackupError::NotFound(id) => write!(f, "no backup {id}"),
            BackupError::Ambiguous(id) => write!(f, "several backups are {id}"),
            BackupError::NotPreserved(id) => write!(f, "backup {id} is not preserved"),
            BackupError::InvalidLabel(reason) => write!(f, "{reason}"),
            BackupError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for BackupError {}

/// Why `name` cannot name a backup schedule: it begins each backup's
/// folder name, so it is a valid folder name on Linux, macOS and Windows
/// (FileMaker: "a valid folder name, with no characters or words reserved
/// by the operating system"), of at most 100 characters.
pub(crate) fn check_schedule_name(name: &str) -> Result<(), String> {
    if name.chars().count() > MAX_SCHEDULE_CHARS || name.len() > MAX_SCHEDULE_BYTES {
        return Err(format!(
            "a backup schedule's name has at most {MAX_SCHEDULE_CHARS} characters"
        ));
    }
    let reserved = |c: char| c.is_control() || "/\\:*?\"<>|".contains(c);
    if name.chars().any(reserved) || name.starts_with('.') || name.trim() != name {
        return Err(
            "a backup schedule's name is a valid folder name: no control characters, \
             none of / \\ : * ? \" < > |, no spaces around it, not starting with ."
                .into(),
        );
    }
    Ok(())
}

/// The backups of a server: the default backup folder, the runs under
/// way, and what each schedule's last backup copied.
#[derive(Default)]
pub(crate) struct Backups {
    folder: RwLock<Option<PathBuf>>,
    state: Mutex<State>,
    /// Signaled when a run ends or gives up its turn, and on a cancel.
    changed: Condvar,
    /// Held while backup folders are deleted or their configs written:
    /// retention, and the administrator's changes.
    manage: Mutex<()>,
    /// A test fixture: the next run's flush of its target folder fails
    /// ([`crate::ServerHandle::failing_next_backup_flush`]).
    #[cfg(debug_assertions)]
    fail_next_flush: std::sync::atomic::AtomicBool,
    /// A test fixture: the backup folders act as on a file system without
    /// hard links ([`crate::ServerHandle::backing_up_without_hard_links`]).
    #[cfg(debug_assertions)]
    no_hard_links: std::sync::atomic::AtomicBool,
    /// A test fixture: run before a checked backup folder is removed
    /// ([`crate::ServerHandle::before_backup_removal`]).
    #[cfg(debug_assertions)]
    #[allow(clippy::type_complexity)]
    removing: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// A test fixture: run once a backup is written and its run has let go
    /// of its files, before the hosted files' paths are resolved for
    /// retention ([`crate::ServerHandle::after_backup_written`]).
    #[cfg(debug_assertions)]
    #[allow(clippy::type_complexity)]
    written: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

impl std::fmt::Debug for Backups {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backups").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    /// Shut down: no run starts.
    closed: bool,
    next_run: u64,
    runs: Vec<Run>,
    /// A run has its turn to copy.
    copying: bool,
    /// Per schedule (its name in lower case): the copies its last complete
    /// backup made, by hosted file id.
    last: HashMap<String, HashMap<u32, Made>>,
}

/// A run under way.
struct Run {
    id: u64,
    schedule: String,
    started: Zoned,
    on_demand: bool,
    cancel: Arc<OnceLock<AbortReason>>,
    copying: bool,
    files: usize,
    files_done: usize,
    bytes_copied: u64,
}

/// A copy a backup made of a hosted file.
#[derive(Clone, Debug)]
struct Made {
    /// What the copy holds.
    contents: Contents,
    /// The finished backup's folder name in its target folder.
    backup: String,
    /// The copy's folder below the backup's `Databases`, and its name.
    relative: PathBuf,
    file: OsString,
    identity: Identity,
}

/// What a copy of a hosted file holds, for a later backup to link to it
/// only when the file holds the same: on the file engine, the load of the
/// file (`Derived::instance`, new each time it is opened, so a file
/// replaced while closed is another) and the saves since
/// ([`crate::store::Store::saves`]); on the store engine, the file of its
/// store (its id: a file imported again is a new file) and the entry that
/// last changed its tree (its root's stamp).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Contents {
    Saved { load: u64, saves: u64 },
    Stored { file: u64, changed: u64 },
}

impl Made {
    /// Where the copy is in its target folder.
    fn path(&self) -> PathBuf {
        Path::new(&self.backup)
            .join(DATABASES)
            .join(&self.relative)
            .join(&self.file)
    }
}

/// A run's place among the backups: registered while it lives, so that
/// it can be listed and cancelled.
pub(crate) struct Ticket {
    backups: Arc<Backups>,
    id: u64,
    schedule: String,
    started: Zoned,
    on_demand: bool,
    cancel: Arc<OnceLock<AbortReason>>,
}

impl Ticket {
    fn cancelled(&self) -> Option<AbortReason> {
        self.cancel.get().copied()
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut state = self.backups.lock();
        if let Some(at) = state.runs.iter().position(|r| r.id == self.id) {
            if state.runs.remove(at).copying {
                state.copying = false;
            }
        }
        drop(state);
        self.backups.changed.notify_all();
    }
}

/// How a run ended.
pub(crate) struct Outcome {
    /// It began copying.
    pub copied: bool,
    pub error: i32,
    /// The backup's folder name, when it is complete.
    pub folder: Option<String>,
    pub cancelled: Option<AbortReason>,
}

/// A backup folder that refuses hard links, as some file systems do
/// ([`Backups::refuse_hard_links`]).
#[cfg_attr(
    not(any(unix, windows)),
    expect(dead_code, reason = "no backup handles on this platform")
)]
struct WithoutLinks<'a>(&'a fs::Folder);

impl export::Folder for WithoutLinks<'_> {
    #[cfg(windows)]
    fn create_backup(&self, name: &OsStr) -> io::Result<crate::staged::Staged> {
        self.0.create_backup(name)
    }

    #[cfg(unix)]
    fn descriptor(&self) -> std::os::fd::BorrowedFd<'_> {
        export::Folder::descriptor(self.0)
    }

    fn links(&self) -> bool {
        false
    }
}

/// Why a run did not complete.
enum Failure {
    Cancelled(AbortReason),
    Failed { code: i32, message: String },
}

impl Failure {
    fn io(what: &dyn std::fmt::Display, e: &io::Error) -> Self {
        Failure::Failed {
            code: i32::from(save_error(e)),
            message: format!("{what}: {e}"),
        }
    }

    fn copy(what: &dyn std::fmt::Display, e: CopyError, ticket: &Ticket) -> Self {
        match e {
            CopyError::Stopped => {
                Failure::Cancelled(ticket.cancelled().unwrap_or(AbortReason::Admin))
            }
            CopyError::Io(e) => Failure::io(what, &e),
        }
    }

    /// A file's copy to `what` failed: stopped, or not read or written,
    /// with a save's codes, as a copy failed before; or the file changed
    /// length while it was copied (800).
    fn export(what: &dyn std::fmt::Display, e: ExportError, ticket: &Ticket) -> Self {
        match e {
            ExportError::Stopped => {
                Failure::Cancelled(ticket.cancelled().unwrap_or(AbortReason::Admin))
            }
            ExportError::Io(e) | ExportError::Source(e) => Failure::io(what, &e),
            e => Failure::Failed {
                code: CANNOT_WRITE,
                message: format!("{what}: {e}"),
            },
        }
    }
}

impl Backups {
    /// The state. Every change leaves it whole, so a poisoned lock is used
    /// as it is.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn manage(&self) -> MutexGuard<'_, ()> {
        self.manage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The default backup folder: backup schedules without their own go
    /// there.
    pub fn folder(&self) -> Option<PathBuf> {
        self.folder
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_folder(&self, folder: PathBuf) {
        *self.folder.write().unwrap_or_else(PoisonError::into_inner) = Some(folder);
    }

    /// Make the next run's flush of its target folder fail (tests).
    #[cfg(debug_assertions)]
    pub fn fail_next_flush(&self) {
        self.fail_next_flush
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Make the backup folders act as on a file system without hard links
    /// (tests): no copy is linked to an earlier backup's, and each copy is
    /// made under its name, as a file system that refuses links makes it.
    #[cfg(debug_assertions)]
    pub fn refuse_hard_links(&self) {
        self.no_hard_links
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether the backup folders may be given hard links.
    fn links(&self) -> bool {
        #[cfg(debug_assertions)]
        {
            !self
                .no_hard_links
                .load(std::sync::atomic::Ordering::Acquire)
        }
        #[cfg(not(debug_assertions))]
        true
    }

    /// The failure [`Backups::fail_next_flush`] asked for, once.
    fn flush_failure(&self) -> Option<io::Error> {
        #[cfg(debug_assertions)]
        {
            if self
                .fail_next_flush
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                return Some(io::Error::other("the flush failed (test fixture)"));
            }
        }
        None
    }

    /// Register a run of `schedule` started at `started`; `None` once the
    /// server shuts down.
    pub fn enter(
        self: &Arc<Self>,
        schedule: &str,
        started: Zoned,
        on_demand: bool,
    ) -> Option<Ticket> {
        let mut state = self.lock();
        if state.closed {
            return None;
        }
        state.next_run += 1;
        let id = state.next_run;
        let cancel = Arc::new(OnceLock::new());
        state.runs.push(Run {
            id,
            schedule: schedule.to_string(),
            started: started.clone(),
            on_demand,
            cancel: cancel.clone(),
            copying: false,
            files: 0,
            files_done: 0,
            bytes_copied: 0,
        });
        Some(Ticket {
            backups: self.clone(),
            id,
            schedule: schedule.to_string(),
            started,
            on_demand,
            cancel,
        })
    }

    /// The runs under way, the one copying first.
    pub fn progress(&self) -> Vec<BackupProgress> {
        let state = self.lock();
        let mut runs: Vec<BackupProgress> = state
            .runs
            .iter()
            .map(|run| BackupProgress {
                schedule: run.schedule.clone(),
                started: run.started.clone(),
                on_demand: run.on_demand,
                waiting: !run.copying,
                files: run.files,
                files_done: run.files_done,
                bytes_copied: run.bytes_copied,
            })
            .collect();
        runs.sort_by_key(|run| run.waiting);
        runs
    }

    /// Cancel the backup that is copying (FileMaker's Cancel): it stops
    /// within a few megabytes and removes its folder. Returns whether one
    /// was copying.
    pub fn cancel(&self) -> bool {
        let state = self.lock();
        let mut cancelled = false;
        for run in state.runs.iter().filter(|run| run.copying) {
            cancelled |= run.cancel.set(AbortReason::Admin).is_ok();
        }
        drop(state);
        self.changed.notify_all();
        cancelled
    }

    /// Shut down: start no run from now on, and cancel every run, those
    /// waiting for their turn too.
    pub fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        for run in &state.runs {
            let _ = run.cancel.set(AbortReason::Shutdown);
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Wait up to `timeout` until no run is under way. Returns whether
    /// none is.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        while !state.runs.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    /// Wait for `ticket`'s turn to copy; the reason when it is cancelled
    /// first.
    fn take_turn(&self, ticket: &Ticket) -> Result<(), AbortReason> {
        let mut state = self.lock();
        loop {
            if let Some(reason) = ticket.cancelled() {
                return Err(reason);
            }
            if !state.copying {
                state.copying = true;
                if let Some(run) = state.runs.iter_mut().find(|r| r.id == ticket.id) {
                    run.copying = true;
                }
                return Ok(());
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn update(&self, ticket: &Ticket, change: impl FnOnce(&mut Run)) {
        if let Some(run) = self.lock().runs.iter_mut().find(|r| r.id == ticket.id) {
            change(run);
        }
    }

    /// The backups in the folders `folders` (each once), newest first.
    pub fn list(&self, shared: &Shared, folders: &[PathBuf]) -> Vec<BackupInfo> {
        let Ok(protected) = protected(shared) else {
            return Vec::new();
        };
        let mut backups: Vec<BackupInfo> = open_targets(folders, &protected)
            .iter()
            .flat_map(|target| {
                found_in(&target.folder)
                    .into_iter()
                    .map(|found| found.info(target))
                    .collect::<Vec<_>>()
            })
            .collect();
        backups.sort_by(|a, b| (b.started, b.time, &b.folder).cmp(&(a.started, a.time, &a.folder)));
        backups
    }

    /// Preserve the backup `id` in `folders`, or stop preserving it.
    pub fn set_preserved(
        &self,
        shared: &Shared,
        folders: &[PathBuf],
        id: &str,
        preserved: bool,
    ) -> Result<BackupInfo, BackupError> {
        let _manage = self.manage();
        let (target, mut found) = find(shared, folders, id)?;
        found.config.set_preserved(preserved);
        config::write(&found.folder, &found.config).map_err(|e| BackupError::Io(e.to_string()))?;
        let info = found.info(&target);
        info!(
            "Backup {:?} {}.",
            info.path.display(),
            if preserved {
                "preserved"
            } else {
                "no longer preserved"
            }
        );
        Ok(info)
    }

    /// Give the backup `id` in `folders` the label `label`.
    pub fn set_label(
        &self,
        shared: &Shared,
        folders: &[PathBuf],
        id: &str,
        label: &str,
    ) -> Result<BackupInfo, BackupError> {
        config::check_label(label).map_err(BackupError::InvalidLabel)?;
        let _manage = self.manage();
        let (target, mut found) = find(shared, folders, id)?;
        found.config.set_label(label);
        config::write(&found.folder, &found.config).map_err(|e| BackupError::Io(e.to_string()))?;
        let info = found.info(&target);
        info!("Backup {:?} labeled {label:?}.", info.path.display());
        Ok(info)
    }

    /// Delete the preserved backup `id` in `folders`, unless a file
    /// `shared` hosts, or its container data, lies in it.
    pub fn delete(
        &self,
        shared: &Shared,
        folders: &[PathBuf],
        id: &str,
    ) -> Result<(), BackupError> {
        let _manage = self.manage();
        let protected = protected(shared).map_err(|e| BackupError::Io(e.to_string()))?;
        if let Some(reason) = protected.removal_refused() {
            return Err(BackupError::Io(format!("no backup is deleted: {reason}")));
        }
        let (target, found) = find_in(&open_targets(folders, &protected), id)?;
        if !found.config.preserved() {
            return Err(BackupError::NotPreserved(found.config.id()));
        }
        let path = target.path.join(&found.name);
        if protected.lies_in(&found.folder).unwrap_or(true) {
            return Err(BackupError::Io(format!(
                "{} holds a file the server hosts, or its container data: not deleted",
                path.display()
            )));
        }
        self.before_removal();
        target
            .folder
            .remove(OsStr::new(&found.name), found.folder)
            .map_err(|e| BackupError::Io(format!("{}: {e}", path.display())))?;
        info!("Deleted backup folder \"{}/\".", path.display());
        Ok(())
    }

    /// Delete the oldest backups of `schedule` in `target` past `keep`,
    /// among those that are not preserved, never `made`, nor one that
    /// hosted data lies in, nor one that is the newest backup of the
    /// schedule holding a hosted file (at one of `places`) that no newer
    /// backup that stays holds: a run that left a closed file out must not
    /// retire the last backup of it. That only keeps what the keep count
    /// would delete; it never deletes anything the keep count alone would
    /// not. It looks at names (`holds`), not at whether a copy can be
    /// restored, so a planted or damaged file at a hosted file's place in a
    /// newer backup takes the rule's protection away from an older one.
    fn retain(
        &self,
        target: &Target,
        protected: &Protected,
        schedule: &str,
        keep: u8,
        made: &str,
        places: &[Place],
    ) {
        if let Some(reason) = protected.removal_refused() {
            error!("Schedule {schedule:?}: no old backup is deleted: {reason}");
            return;
        }
        let _manage = self.manage();
        let mut ours: Vec<Found> = found_in(&target.folder)
            .into_iter()
            .filter(|found| found.schedule == schedule)
            .collect();
        ours.sort_by_key(|found| (found.started, found.config.time()));
        // What the keep count deletes, as before: the oldest past it among
        // those not preserved, never the one just made.
        let unpreserved = ours
            .iter()
            .filter(|found| !found.config.preserved())
            .count();
        let mut excess = unpreserved.saturating_sub(usize::from(keep));
        let mut doomed: Vec<bool> = ours
            .iter()
            .map(|found| {
                let take = excess > 0 && !found.config.preserved();
                if take {
                    excess -= 1;
                }
                take && found.name != made
            })
            .collect();
        let spared = spare_last_holders(&mut doomed, places.len(), |backup, open| {
            open.iter()
                .copied()
                .filter(|&place| holds(&ours[backup].folder, &places[place]))
                .collect()
        });
        for (backup, held) in spared {
            let names: Vec<&str> = held
                .iter()
                .map(|&place| places[place].name.as_str())
                .collect();
            info!(
                "Schedule {schedule:?}: the old backup {} is kept: it is the newest that holds \
                 {names:?}",
                target.path.join(&ours[backup].name).display()
            );
        }
        for found in ours
            .into_iter()
            .zip(doomed)
            .filter_map(|(found, doomed)| doomed.then_some(found))
        {
            let path = target.path.join(&found.name);
            if protected.lies_in(&found.folder).unwrap_or(true) {
                error!(
                    "Schedule {schedule:?}: the old backup {} holds a file the server hosts, or \
                     its container data: not deleted",
                    path.display()
                );
                continue;
            }
            self.before_removal();
            match target.folder.remove(OsStr::new(&found.name), found.folder) {
                Ok(()) => info!("Deleted backup folder \"{}/\".", path.display()),
                Err(e) => warn!(
                    "Schedule {schedule:?}: cannot delete the old backup {}: {e}",
                    path.display()
                ),
            }
        }
    }

    /// Run the test hook set to run before a backup folder is removed.
    fn before_removal(&self) {
        #[cfg(debug_assertions)]
        {
            let mut hook = self.removing.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(hook) = hook.as_mut() {
                hook();
            }
        }
    }

    /// Run `hook` each time a backup folder is about to be removed, after
    /// it was checked (tests).
    #[cfg(debug_assertions)]
    pub fn on_removal(&self, hook: Box<dyn FnMut() + Send>) {
        *self.removing.lock().unwrap_or_else(PoisonError::into_inner) = Some(hook);
    }

    /// Run the test hook set to run once a backup is written and its run
    /// has let go of its files.
    fn after_written(&self) {
        #[cfg(debug_assertions)]
        {
            let mut hook = self.written.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(hook) = hook.as_mut() {
                hook();
            }
        }
    }

    /// Run `hook` each time a backup is written and its run has let go of
    /// its files, before retention resolves the hosted files' paths
    /// (tests).
    #[cfg(debug_assertions)]
    pub fn on_written(&self, hook: Box<dyn FnMut() + Send>) {
        *self.written.lock().unwrap_or_else(PoisonError::into_inner) = Some(hook);
    }
}

/// Retention's rule over a schedule's backups, oldest first: `doomed`
/// marks those the keep count would delete. Walking newest first, a doomed
/// backup that holds a place (of `places`) that no newer backup that stays
/// holds stays too: its mark is cleared, and it is returned with those
/// places. `held_by(backup, open)` gives the places among `open`, those
/// no backup that stays holds yet, that `backup` holds.
///
/// Only what can change a mark is looked at: nothing when no backup is
/// doomed, nothing older than the oldest doomed one, and nothing once every
/// place is held by a backup that stays. A covered place is not looked at
/// again, so a run that holds every hosted file costs one look per place.
fn spare_last_holders(
    doomed: &mut [bool],
    places: usize,
    mut held_by: impl FnMut(usize, &[usize]) -> Vec<usize>,
) -> Vec<(usize, Vec<usize>)> {
    let mut spared = Vec::new();
    let Some(oldest) = doomed.iter().position(|&doomed| doomed) else {
        return spared;
    };
    let mut covered = vec![false; places];
    let mut open: Vec<usize> = (0..places).collect();
    for backup in (oldest..doomed.len()).rev() {
        if open.is_empty() {
            break;
        }
        let held = held_by(backup, &open);
        if held.is_empty() {
            continue;
        }
        for &place in &held {
            covered[place] = true;
        }
        open.retain(|&place| !covered[place]);
        if doomed[backup] {
            doomed[backup] = false;
            spared.push((backup, held));
        }
    }
    spared
}

/// A target folder, opened for one operation: what an operation lists,
/// renames and deletes is reached through its handle.
struct Target {
    /// Its path as configured, made absolute (for the log and the lists).
    path: PathBuf,
    folder: Folder,
}

/// The folders `folders`, each opened once ([`Folder::open_configured`]):
/// the same folder named twice once, and one that is missing, cannot be
/// opened or lies in container data left out.
fn open_targets(folders: &[PathBuf], protected: &Protected) -> Vec<Target> {
    let mut targets: Vec<Target> = Vec::new();
    let mut seen = Vec::new();
    for path in folders {
        let folder = match Folder::open_configured(path) {
            Ok(folder) => folder,
            Err(e) => {
                debug!("{}: {e}", path.display());
                continue;
            }
        };
        let Ok(id) = folder.id() else {
            continue;
        };
        if seen.contains(&id) {
            continue;
        }
        if protected.in_container_data(&folder).unwrap_or(true) {
            warn!(
                "{}: lies in a hosted file's container data: not used as a backup folder",
                path.display()
            );
            continue;
        }
        seen.push(id);
        targets.push(Target {
            path: path.clone(),
            folder,
        });
    }
    targets
}

/// A backup found in a target folder, opened.
struct Found {
    name: String,
    schedule: String,
    started: DateTime,
    folder: Folder,
    config: Config,
}

impl Found {
    fn info(&self, target: &Target) -> BackupInfo {
        BackupInfo {
            id: self.config.id(),
            schedule: self.schedule.clone(),
            folder: self.name.clone(),
            path: target.path.join(&self.name),
            started: self.started,
            time: self.config.time(),
            label: self.config.label().to_string(),
            preserved: self.config.preserved(),
            size: self.folder.size(),
        }
    }
}

/// The backups in `target`: folders (not links) named
/// `<schedule>_YYYY-MM-DD_HHMM` holding a `backup.config` that reads.
/// Unfinished backups (`_InProgress`) are not among them.
fn found_in(target: &Folder) -> Vec<Found> {
    let Ok(entries) = target.entries() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (name, kind) in entries.into_iter().take(MAX_FOLDER_ENTRIES) {
        let Ok(name) = name.into_string() else {
            continue;
        };
        let Some((schedule, started)) = config::parse_folder_name(&name) else {
            continue;
        };
        if kind != Kind::Folder {
            continue;
        }
        let Ok(folder) = target.open(OsStr::new(&name)) else {
            continue;
        };
        match config::read(&folder) {
            Ok(config) => found.push(Found {
                schedule: schedule.to_string(),
                started,
                name,
                folder,
                config,
            }),
            Err(e) => debug!("{name}: not a backup: {e}"),
        }
    }
    found
}

/// The one backup with id `id` in `folders`, and its target.
fn find(shared: &Shared, folders: &[PathBuf], id: &str) -> Result<(Target, Found), BackupError> {
    let protected = protected(shared).map_err(|e| BackupError::Io(e.to_string()))?;
    find_in(&open_targets(folders, &protected), id)
}

/// The one backup with id `id` in `targets`, and its target (opened
/// again for the caller).
fn find_in(targets: &[Target], id: &str) -> Result<(Target, Found), BackupError> {
    let wanted = id.to_ascii_uppercase();
    let mut matches: Vec<(&Target, Found)> = targets
        .iter()
        .flat_map(|target| {
            found_in(&target.folder)
                .into_iter()
                .filter(|found| found.config.id() == wanted)
                .map(move |found| (target, found))
                .collect::<Vec<_>>()
        })
        .collect();
    match matches.len() {
        0 => Err(BackupError::NotFound(id.to_string())),
        1 => {
            let (target, found) = matches.remove(0);
            let folder = target
                .folder
                .duplicate()
                .map_err(|e| BackupError::Io(e.to_string()))?;
            Ok((
                Target {
                    path: target.path.clone(),
                    folder,
                },
                found,
            ))
        }
        _ => Err(BackupError::Ambiguous(id.to_string())),
    }
}

/// The folder a hosted file is read from: the folder its path names.
fn home_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// The folders the server's files and their container data are in now,
/// where the server reads them (links followed): each file's folder, its
/// `RC_Data_FMS` and its `RC_Data_FMS/<file>` (`fs` module docs). A file's
/// folder is both the folder its path names and the folder of the file
/// that path leads to, which differ when the path is a link to a file
/// elsewhere. For a slot that was hosted through a file link, also
/// protect the location where the server saves and reopens the file.
///
/// Every file the server was given counts, whether it is open, paused,
/// closing or closed ([`crate::hosting::Slot`]), or failed to open at
/// startup: closing or failing does not make a file's folder deletable.
/// A file the server hosts (it has a slot) that cannot be found makes this
/// fail, and with it every deletion. A file that failed at startup and
/// cannot be found keeps what of it can be opened (its folder and
/// container data) and is recorded as unresolved: nothing is deleted
/// while it is ([`Protected::removal_refused`]), but backups are still
/// made and checked against what is known. An unverified saved location
/// also blocks removal, including when its slot is closed or opening.
fn protected(shared: &Shared) -> io::Result<Protected> {
    let mut protected = Protected::default();
    for configured in shared.hosting.configured() {
        let slot = shared.hosting.slot_named(&configured.name);
        match protect(&mut protected, &configured.path) {
            Ok(()) => {}
            Err(e) if slot.is_none() && absent(&e) => protected.add_unresolved(&configured.path),
            Err(e) => return Err(e),
        }
        if let Some(slot) = slot {
            let at = slot.file_at();
            // The saved location can differ from the configured link's
            // current target, and a closed slot still reopens there (#468).
            if at.place() != configured.path.as_path()
                && protect(&mut protected, at.place()).is_err()
            {
                // Incomplete protection prevents removal. A schedule can
                // still copy its own files outside the known container data.
                protected.add_unresolved(at.place());
            }
            // The last saved file may lie in a backup if its path no
            // longer leads to it, even while the slot is closed (#468).
            if !leads_to_saved(at, slot.saved_file(&shared.engine)) {
                protected.add_unresolved(at.place());
            }
        }
    }
    Ok(protected)
}

/// Whether `at` still names the last saved file, where its identity is known.
fn leads_to_saved(at: &FileAt, expected: Option<FileId>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    at.folder_now()
        .and_then(|folder| folder.entry(at.name()))
        .is_ok_and(|entry| entry.is_some_and(|e| e.regular && e.id == Some(expected)))
}

/// A file or folder that is not there.
fn absent(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Record in `protected` the folders of the file at `path`: the folder its
/// path names and its container data first, then the folder the path
/// leads to.
fn protect(protected: &mut Protected, path: &Path) -> io::Result<()> {
    let home = Folder::open_following(home_of(path))?;
    protected.add_home(&home)?;
    match home.open_following_at(OsStr::new(CONTAINER_FOLDER)) {
        Ok(containers) => {
            protected.add_container(&containers)?;
            if let Some(stem) = path.file_stem() {
                match containers.open_following_at(stem) {
                    Ok(own) => protected.add_container(&own)?,
                    Err(e) if absent(&e) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Err(e) if absent(&e) => {}
        Err(e) => return Err(e),
    }
    let real = std::fs::canonicalize(path)?;
    if let Some(parent) = real.parent() {
        protected.add_home(&Folder::open_following(parent)?)?;
    }
    Ok(())
}

/// Why `folder` cannot hold backups of `shared`'s files: retention deletes
/// old backups in it, so hosted data may not lie in it, nor it in a hosted
/// file's container data (OpenMaker's rule; FileMaker keeps backups in a
/// folder of their own). A folder beside the hosted files, or below the
/// folder that holds them, is fine. Compared by device and inode numbers,
/// links followed; a folder that does not exist yet by the nearest one
/// above it, and the names it would be made by.
#[cfg(any(unix, windows))]
pub(crate) fn check_folder(shared: &Shared, folder: &Path) -> Result<(), String> {
    let cannot = |e: io::Error| format!("cannot check the backup folder {}: {e}", folder.display());
    let protected = protected(shared).map_err(cannot)?;
    let absolute = std::path::absolute(folder).map_err(cannot)?;
    let mut existing = absolute.as_path();
    let opened = loop {
        match Folder::open_following(existing) {
            Ok(opened) => break opened,
            Err(e) if e.kind() == io::ErrorKind::NotFound => match existing.parent() {
                Some(parent) => existing = parent,
                None => return Ok(()),
            },
            Err(e) => return Err(cannot(e)),
        }
    };
    let in_containers = protected.in_container_data(&opened).map_err(cannot)?
        // Made later inside a hosted file's folder as `RC_Data_FMS/...`.
        || (existing != absolute
            && protected.is_home(&opened).map_err(cannot)?
            && absolute
                .strip_prefix(existing)
                .ok()
                .and_then(|rest| rest.components().next())
                .is_some_and(|part| {
                    let name = part.as_os_str();
                    name == CONTAINER_FOLDER
                        || (cfg!(windows) && name.eq_ignore_ascii_case(CONTAINER_FOLDER))
                }));
    if in_containers {
        return Err(format!(
            "the backup folder {} lies in a hosted file's container data folder ({CONTAINER_FOLDER})",
            folder.display()
        ));
    }
    if existing == absolute && protected.lies_in(&opened).map_err(cannot)? {
        return Err(format!(
            "the backup folder {} holds a hosted file or its container data: old backups are \
             deleted from it, so give backups a folder of their own",
            folder.display()
        ));
    }
    Ok(())
}

/// Backups need descriptor-relative calls: they are refused when they
/// run, so there is nothing to check here.
#[cfg(not(any(unix, windows)))]
pub(crate) fn check_folder(_shared: &Shared, _folder: &Path) -> Result<(), String> {
    Ok(())
}

/// The hosted files `files` chooses, in id order: each only if it is open
/// or paused, taken under its slot's lock ([`crate::hosting::Slot::admit`]),
/// so that a backup never holds a file that is closing or closed. The run
/// holds what it takes until it ends, as a script does, so a close waits
/// for it. For a folder, every file's folder is resolved before any file is
/// taken ([`in_folder`], then [`take_matched`]): a path that takes long to
/// resolve, on a mount that does not answer, keeps no file chosen before it
/// from closing. A file in the folder that was served when the choice
/// began and is closed before it is taken fails the choice, with the
/// reason: a run without it would count as a backup of the folder, and
/// its retention could remove the last backup that held the file
/// (OpenMaker's choice; FileMaker Server's is unmeasured).
pub(crate) fn chosen(shared: &Shared, files: &BackupFiles) -> Result<Vec<Arc<Hosted>>, String> {
    let slots = shared.hosting.slots();
    match files {
        BackupFiles::All => Ok(slots
            .iter()
            .filter_map(|slot| slot.admit(Arc::clone).ok())
            .collect()),
        BackupFiles::File(name) => Ok(shared.hosting.by_name(name).into_iter().collect()),
        BackupFiles::Folder(folder) => {
            // The moment the choosing begins, before any lookup that can
            // stall, the folder's own included.
            let served = served_now(slots);
            let Ok(folder) = std::fs::canonicalize(folder) else {
                return Ok(Vec::new());
            };
            take_matched(&in_folder(slots, &served, &folder))
        }
    }
}

/// Which of `slots` serve their file (open or paused): each slot's status
/// read once, in one pass without any file-system call, as the run begins
/// to choose. Each is read under its own slot's lock, one after another,
/// not at one instant: a file whose close had begun when its status was
/// read is left out, as one closed before the run, and so is one opened
/// after that read. A file left out of a run that completes is protected
/// by retention, which keeps the newest backup holding a hosted file no
/// newer backup holds (`Backups::retain`), not by the timing of this pass.
fn served_now(slots: &[crate::hosting::Slot]) -> Vec<bool> {
    slots
        .iter()
        .map(|slot| {
            matches!(
                slot.status(),
                crate::admin::FileStatus::Open | crate::admin::FileStatus::Paused
            )
        })
        .collect()
}

/// Where a hosted file's copy lies in a backup, as a run lays it out
/// (`write_backup`): the folders below `Databases/` (its folder's place
/// below the database root, [`below`]) and its file name. The same names
/// find a previous backup's copy to link to (`link_previous`).
struct Place {
    /// The hosted file's id ([`Hosted::id`]).
    id: u32,
    /// The file's hosted name, for the log.
    name: String,
    folders: PathBuf,
    file: OsString,
}

/// A hosted file's path as one lookup resolved it.
struct Resolved {
    /// The slot's id ([`crate::hosting::Slot::id`]).
    id: u32,
    name: String,
    /// The folder that holds it, links followed ([`real_folder`]).
    folder: PathBuf,
    file: Option<OsString>,
}

/// Every slot's file, a closed one and one whose opening again failed
/// included, its path resolved once; one whose path does not resolve now
/// is left out. A file that failed to open at startup has no slot.
fn resolve_slots(shared: &Shared) -> Vec<Resolved> {
    shared
        .hosting
        .slots()
        .iter()
        .filter_map(|slot| {
            Some(Resolved {
                id: slot.id,
                name: slot.name.clone(),
                folder: real_folder(&slot.path).ok()?,
                file: slot.path.file_name().map(OsStr::to_os_string),
            })
        })
        .collect()
}

/// The places retention decides by, after a run that wrote its backup
/// under the database root `root` and copied the files at `copied` (their
/// places as the writer laid them out): those, and the place of every
/// other hosted file in `now` (the slots resolved once, after the run let
/// go of its files) below the root `now` gives. None when that root is not
/// `root`: the hosted files' common folder changed while the backup was
/// written, so the two sets of places follow different layouts, and a
/// backup could be taken to hold no copy of a file it holds. The run then
/// deletes no old backup; deleting less than the keep count says is safe,
/// and the next run decides again.
fn retention_places(root: &Path, copied: Vec<Place>, now: &[Resolved]) -> Option<Vec<Place>> {
    if common_folder(now.iter().map(|resolved| resolved.folder.as_path())) != root {
        return None;
    }
    let left_out: Vec<Place> = now
        .iter()
        .filter(|resolved| !copied.iter().any(|place| place.id == resolved.id))
        .filter_map(|resolved| {
            Some(Place {
                id: resolved.id,
                name: resolved.name.clone(),
                folders: below(&resolved.folder, root),
                file: resolved.file.clone()?,
            })
        })
        .collect();
    let mut places = copied;
    places.extend(left_out);
    Some(places)
}

/// The place of the resolved folder `real` below the database root `root`:
/// every part a plain name; none when it does not lie below the root.
fn below(real: &Path, root: &Path) -> PathBuf {
    real.strip_prefix(root)
        .unwrap_or(Path::new(""))
        .components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .collect()
}

/// The first pass of a folder backup's choice: the slots whose file lies
/// in `folder` (resolved, links followed), each with whether it was served
/// when the choice began (`served`, [`served_now`] of the same slots).
/// Nothing is taken.
fn in_folder<'s>(
    slots: &'s [crate::hosting::Slot],
    served: &[bool],
    folder: &Path,
) -> Vec<(&'s crate::hosting::Slot, bool)> {
    slots
        .iter()
        .zip(served)
        .filter_map(|(slot, &served)| {
            real_folder(&slot.path)
                .is_ok_and(|real| real.starts_with(folder))
                .then_some((slot, served))
        })
        .collect()
}

/// The second pass: take the files [`in_folder`] matched that were served
/// when the choice began. One that cannot be taken now was closed while
/// the backup was choosing its files, and fails the choice (what was taken
/// goes back). One that was not served then is left out, as a closed file
/// is, also when it was opened again since: it is not taken.
fn take_matched(matched: &[(&crate::hosting::Slot, bool)]) -> Result<Vec<Arc<Hosted>>, String> {
    let mut taken = Vec::with_capacity(matched.len());
    for &(slot, served) in matched {
        if !served {
            continue;
        }
        match slot.admit(Arc::clone) {
            Ok(file) => taken.push(file),
            Err(_) => {
                return Err(format!(
                    "{:?} closed while the backup was choosing its files; nothing was copied",
                    slot.name
                ))
            }
        }
    }
    Ok(taken)
}

/// Whether backup `backup` holds a file at `place`: a regular file of that
/// name, looked up without following links. A name only: whether the file
/// can be restored is not checked, so an empty or damaged file there
/// counts. Not when the lookup fails: a backup retention would delete that
/// cannot be read is deleted as before, and one that stays and cannot be
/// read holds nothing for the rule, so an older one may stay instead.
/// Either way retention deletes no more than its keep count says.
fn holds(backup: &Folder, place: &Place) -> bool {
    let found = (|| {
        let mut folder = backup.open(OsStr::new(DATABASES))?;
        for part in &place.folders {
            folder = folder.open(part)?;
        }
        folder.kind(&place.file)
    })();
    matches!(found, Ok(Some(Kind::File)))
}

/// The folder that holds the file at `path`, links resolved.
fn real_folder(path: &Path) -> io::Result<PathBuf> {
    let path = std::fs::canonicalize(path)?;
    Ok(path.parent().map(Path::to_path_buf).unwrap_or(path))
}

/// The deepest folder that holds every hosted file, open or not: a file
/// closing or opening again does not move the backups' layout.
fn database_root(shared: &Shared) -> PathBuf {
    common_folder(
        resolve_slots(shared)
            .iter()
            .map(|resolved| resolved.folder.as_path()),
    )
}

/// The deepest folder that holds every one of `folders`; empty when there
/// are none.
fn common_folder<'a>(folders: impl IntoIterator<Item = &'a Path>) -> PathBuf {
    let mut root: Option<PathBuf> = None;
    for folder in folders {
        root = Some(match root {
            None => folder.to_path_buf(),
            Some(root) => root
                .components()
                .zip(folder.components())
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| a)
                .collect(),
        });
    }
    root.unwrap_or_default()
}

/// The name FileMaker's event log gives a file: without its extension.
fn shown_name(hosted: &Hosted) -> String {
    Path::new(&hosted.name)
        .file_stem()
        .map_or_else(|| hosted.name.clone(), |s| s.to_string_lossy().into_owned())
}

/// One run of a backup schedule: wait for its turn, write the backup,
/// then apply the schedule's keep count.
pub(crate) fn run(
    shared: &Shared,
    backups: &Backups,
    ticket: Ticket,
    task: &BackupTask,
) -> Outcome {
    let name = ticket.schedule.clone();
    info!("Schedule {name:?} running.");
    let failed = |copied: bool, failure: Failure| {
        let (error, cancelled) = match failure {
            Failure::Cancelled(reason) => {
                warn!(
                    "Schedule {name:?} aborted; {} (error {CANCELLED}).",
                    match reason {
                        AbortReason::Shutdown => "the server is shutting down",
                        _ => "an administrator cancelled the backup",
                    }
                );
                (CANCELLED, Some(reason))
            }
            Failure::Failed { code, message } => {
                error!("Schedule {name:?} aborted; {message} (error {code}).");
                (code, None)
            }
        };
        Outcome {
            copied,
            error,
            folder: None,
            cancelled,
        }
    };
    let Some(target) = task.folder.clone().or_else(|| backups.folder()) else {
        return failed(
            false,
            Failure::Failed {
                code: CANNOT_WRITE,
                message: "no backup folder: give the schedule a target or the server one".into(),
            },
        );
    };
    // A choice that failed copies nothing and removes nothing: an
    // incomplete set never counts as a backup.
    let files = match chosen(shared, &task.files) {
        Ok(files) => files,
        Err(message) => {
            return failed(
                false,
                Failure::Failed {
                    code: UNOPENABLE,
                    message,
                },
            )
        }
    };
    if files.is_empty() {
        return failed(
            false,
            Failure::Failed {
                code: UNOPENABLE,
                message: "no hosted file is in its backup".into(),
            },
        );
    }
    if let Err(reason) = backups.take_turn(&ticket) {
        return failed(false, Failure::Cancelled(reason));
    }
    backups.update(&ticket, |run| run.files = files.len());
    let path = std::path::absolute(&target).unwrap_or(target);
    let opened = (|| {
        make_target(&path).map_err(|e| Failure::io(&path.display(), &e))?;
        let protected = protected(shared).map_err(|e| Failure::io(&"the hosted files", &e))?;
        let folder =
            Folder::open_configured(&path).map_err(|e| Failure::io(&path.display(), &e))?;
        if protected
            .in_container_data(&folder)
            .map_err(|e| Failure::io(&path.display(), &e))?
        {
            return Err(Failure::Failed {
                code: CANNOT_WRITE,
                message: format!(
                    "{} lies in a hosted file's container data: no backup is made there",
                    path.display()
                ),
            });
        }
        Ok((
            Target {
                path: path.clone(),
                folder,
            },
            protected,
        ))
    })();
    let (target, protected) = match opened {
        Ok(opened) => opened,
        Err(failure) => return failed(false, failure),
    };
    match write_backup(shared, backups, &ticket, &target, &protected, &files) {
        Ok(written) => {
            // The backup is published: the run lets go of the files it
            // copied before it resolves the hosted files' paths and applies
            // retention, so that neither keeps a file from closing. The
            // copied files' places are those the writer laid them out at.
            drop(files);
            backups.after_written();
            match retention_places(&written.root, written.places, &resolve_slots(shared)) {
                Some(places) => backups.retain(
                    &target,
                    &protected,
                    &name,
                    task.keep,
                    &written.folder,
                    &places,
                ),
                None => warn!(
                    "Schedule {name:?}: no old backup is deleted: the hosted files' common \
                     folder changed while the backup was written; the next run decides again"
                ),
            }
            info!("Schedule {name:?} completed.");
            Outcome {
                copied: true,
                error: 0,
                folder: Some(written.folder),
                cancelled: None,
            }
        }
        Err(failure) => failed(true, failure),
    }
}

/// Removes an unfinished backup's folder unless the run completes: its
/// contents through the run's own handle on it, then its name in the
/// target folder; not when hosted data has come to lie in it.
struct Unfinished<'a> {
    target: &'a Target,
    protected: &'a Protected,
    name: OsString,
    folder: Option<Folder>,
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        let Some(folder) = self.folder.take() else {
            return;
        };
        let path = self.target.path.join(&self.name);
        if self.protected.lies_in(&folder).unwrap_or(true) {
            error!(
                "the unfinished backup {} holds a file the server hosts, or its container data: \
                 not removed",
                path.display()
            );
            return;
        }
        match self.target.folder.remove(&self.name, folder) {
            Ok(()) => info!("Removed the unfinished backup {}", path.display()),
            Err(e) => warn!(
                "cannot remove the unfinished backup {}: {e}",
                path.display()
            ),
        }
    }
}

/// A backup a run wrote.
struct Written {
    /// Its folder's name.
    folder: String,
    /// The database root its layout follows ([`database_root`]).
    root: PathBuf,
    /// Where each file it copied lies in it.
    places: Vec<Place>,
}

/// Write `ticket`'s backup of `files` in `target`.
fn write_backup(
    shared: &Shared,
    backups: &Backups,
    ticket: &Ticket,
    target: &Target,
    protected: &Protected,
    files: &[Arc<Hosted>],
) -> Result<Written, Failure> {
    let schedule = &ticket.schedule;
    let name = config::folder_name(schedule, ticket.started.datetime());
    let done = target.path.join(&name);
    let temporary_name = OsString::from(format!("{name}{IN_PROGRESS}"));
    let temporary_path = target.path.join(&temporary_name);
    let exists = |what: &str| Failure::Failed {
        code: CANNOT_WRITE,
        message: format!("{} {what}", done.display()),
    };
    if target
        .folder
        .stat(OsStr::new(&name))
        .map_err(|e| Failure::io(&done.display(), &e))?
        .is_some()
    {
        return Err(exists(
            "already exists: one backup of a schedule per minute",
        ));
    }
    remove_unfinished(backups, target, protected, schedule, writer(shared));
    let temporary = target
        .folder
        .make_new(&temporary_name)
        .map_err(|e| Failure::io(&temporary_path.display(), &e))?;
    let mut unfinished = Unfinished {
        target,
        protected,
        name: temporary_name.clone(),
        folder: Some(
            temporary
                .duplicate()
                .map_err(|e| Failure::io(&temporary_path.display(), &e))?,
        ),
    };
    write_marker(&temporary, writer(shared))
        .map_err(|e| Failure::io(&temporary_path.display(), &e))?;
    info!(
        "Starting to back up {} database(s) to folder \"{}/\".",
        files.len(),
        temporary_path.display()
    );
    let databases = temporary
        .make_new(OsStr::new(DATABASES))
        .map_err(|e| Failure::io(&temporary_path.display(), &e))?;
    // The folders made in `Databases`, by their path below it, to flush
    // once every copy is in them.
    let mut folders: Vec<(PathBuf, Folder)> = Vec::new();
    let root = database_root(shared);
    let last = backups
        .lock()
        .last
        .get(&schedule.to_lowercase())
        .cloned()
        .unwrap_or_default();
    let mut made = HashMap::new();
    let mut places = Vec::with_capacity(files.len());
    let stop = || ticket.cancelled().is_some();
    let copied = |n: u64| backups.update(ticket, |run| run.bytes_copied += n);
    for hosted in files {
        if let Some(reason) = ticket.cancelled() {
            return Err(Failure::Cancelled(reason));
        }
        let unreadable = |e: &io::Error| Failure::Failed {
            code: UNOPENABLE,
            message: format!("{}: {e}", hosted.path.display()),
        };
        let real = real_folder(&hosted.path).map_err(|e| unreadable(&e))?;
        let relative = below(&real, &root);
        let file_name = hosted
            .path
            .file_name()
            .ok_or_else(|| unreadable(&io::Error::other("no file name")))?;
        let dest_path = temporary_path.join(DATABASES).join(&relative);
        let into = folder_below(&databases, &relative, &mut folders)
            .map_err(|e| Failure::io(&dest_path.display(), &e))?;
        // The file as its last save left it, opened under the store's read
        // lock for that call alone, and copied after it. An engine with no
        // file on disk (the store engine's, whose file takes no changes
        // while hosted) has its backup written from the view.
        let source = match shared.engine.capabilities().copies_files_on_disk {
            true => Some(shared.engine.stored(hosted).map_err(|e| unreadable(&e))?),
            false => None,
        };
        if source.as_ref().is_some_and(|source| source.unsaved) {
            warn!(
                "{:?}: the backup holds the file as last saved: changes the server could not \
                 save are not in it",
                hosted.name
            );
        }
        let contents = match &source {
            Some(source) => Contents::Saved {
                load: shared.engine.read(hosted).read().derived.instance(),
                saves: source.saves,
            },
            None => {
                let (file, changed) = hosted.store_file().copy();
                Contents::Stored { file, changed }
            }
        };
        let shown = shown_name(hosted);
        let previous = last.get(&hosted.id).filter(|p| p.contents == contents);
        let links = backups.links();
        let linked = match previous {
            Some(previous) if links => link_previous(&target.folder, previous, &into, file_name)
                .map_err(|e| Failure::io(&dest_path.display(), &e))?,
            _ => false,
        };
        let identity = if let (true, Some(previous)) = (linked, previous) {
            info!(
                "Backup of {shown:?} skipped because no changes were made since last backup; \
                 created hard link to last backup file \"{}\".",
                target.path.join(previous.path()).display()
            );
            previous.identity
        } else {
            info!("Starting to back up database {shown:?}, current status: Normal");
            let without_links = WithoutLinks(&into);
            let to = Destination {
                folder: if links { &into } else { &without_links },
                name: file_name,
                permissions: source.as_ref().map(|source| source.permissions.clone()),
            };
            let progress = Progress {
                stop: &stop,
                written: &copied,
            };
            let exported = match &source {
                Some(source) => export::copy(source, &to, progress),
                None => shared.engine.export(
                    hosted,
                    export::Kind::Current,
                    export::Target::Folder(&to),
                    progress,
                ),
            };
            let exported = match exported {
                Ok(exported) => exported,
                // The copy is complete under its name. The run flushes every
                // folder of the backup before the backup is named, and fails
                // if one cannot be, as it always did.
                Err(ExportError::NotFlushed { exported, error }) => {
                    warn!(
                        "{}: copied, but flushing its folder failed for now: {error}",
                        dest_path.join(file_name).display()
                    );
                    exported
                }
                Err(e) => {
                    return Err(Failure::export(
                        &dest_path.join(file_name).display(),
                        e,
                        ticket,
                    ))
                }
            };
            let id = exported.id.ok_or_else(|| Failure::Failed {
                code: CANNOT_WRITE,
                message: format!(
                    "{}: the copy has no device and inode numbers to link it by",
                    dest_path.join(file_name).display()
                ),
            })?;
            info!("Backup of {shown:?} completed, current status: Normal");
            Identity::exported(id, exported.size)
        };
        made.insert(
            hosted.id,
            Made {
                contents,
                backup: name.clone(),
                relative: relative.clone(),
                file: file_name.to_os_string(),
                identity,
            },
        );
        back_up_container_data(hosted, &into, &stop, &mut |n| copied(n))
            .map_err(|e| Failure::copy(&hosted.path.display(), e, ticket))?;
        places.push(Place {
            id: hosted.id,
            name: hosted.name.clone(),
            folders: relative,
            file: file_name.to_os_string(),
        });
        backups.update(ticket, |run| run.files_done += 1);
    }
    let stamp = Config::new(
        if ticket.on_demand {
            ON_DEMAND
        } else {
            AUTO_BACKUP
        },
        ticket.started.timestamp(),
        config::new_id(),
    );
    config::write(&temporary, &stamp).map_err(|e| Failure::io(&temporary_path.display(), &e))?;
    // Every entry reaches the disk before the backup looks finished:
    // the deepest folders first.
    folders.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, folder) in folders.iter().chain([(PathBuf::new(), databases)].iter()) {
        folder
            .sync()
            .map_err(|e| Failure::io(&temporary_path.join(DATABASES).join(path).display(), &e))?;
    }
    // Windows cannot rename a directory with open descendants.
    #[cfg(windows)]
    drop(folders);
    temporary
        .sync()
        .map_err(|e| Failure::io(&temporary_path.display(), &e))?;
    if let Some(reason) = ticket.cancelled() {
        return Err(Failure::Cancelled(reason));
    }
    target
        .folder
        .rename_new(&temporary_name, OsStr::new(&name))
        .map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => exists("appeared while the backup was written"),
            _ => Failure::io(&done.display(), &e),
        })?;
    unfinished.folder = None;
    drop(unfinished);
    // Windows publishes by name with the directory chain held open.
    // Never apply retention if the published entry changed under the run.
    #[cfg(windows)]
    {
        let published = target.folder.open(OsStr::new(&name)).and_then(|f| f.id());
        let io = |e: io::Error| Failure::io(&done.display(), &e);
        if published.map_err(io)? != temporary.id().map_err(io)? {
            return Err(exists("changed during publication"));
        }
    }
    if let Err(e) = temporary.remove_file(OsStr::new(MARKER)) {
        warn!("{}: cannot remove {MARKER}: {e}", done.display());
    }
    // Until the target folder is flushed, a crash may lose the rename: the
    // run fails, the backup stays as it is, and the schedule's earlier
    // backups are kept (no retention) and not linked to.
    let flushed = backups
        .flush_failure()
        .map_or_else(|| target.folder.sync(), Err);
    if let Err(e) = flushed {
        return Err(Failure::io(
            &format_args!(
                "{} is written, but flushing {} failed, so it may not survive a crash; \
                 it is kept and no older backup is deleted",
                done.display(),
                target.path.display()
            ),
            &e,
        ));
    }
    backups.lock().last.insert(schedule.to_lowercase(), made);
    Ok(Written {
        folder: name,
        root,
        places,
    })
}

/// The folder `relative` below `databases`, made as needed, each made one
/// kept in `folders` to be flushed.
fn folder_below(
    databases: &Folder,
    relative: &Path,
    folders: &mut Vec<(PathBuf, Folder)>,
) -> io::Result<Folder> {
    let mut folder = databases.duplicate()?;
    let mut path = PathBuf::new();
    for part in relative.components() {
        let Component::Normal(name) = part else {
            continue;
        };
        path.push(name);
        folder = folder.make(name)?;
        if !folders.iter().any(|(p, _)| *p == path) {
            folders.push((path.clone(), folder.duplicate()?));
        }
    }
    Ok(folder)
}

/// Link `file` in `into` to the copy `previous` made, through `target`
/// without following links; whether it did.
fn link_previous(
    target: &Folder,
    previous: &Made,
    into: &Folder,
    file: &OsStr,
) -> io::Result<bool> {
    let opened = (|| {
        let mut folder = target
            .open(OsStr::new(&previous.backup))?
            .open(OsStr::new(DATABASES))?;
        for part in previous.relative.components() {
            if let Component::Normal(name) = part {
                folder = folder.open(name)?;
            }
        }
        Ok::<_, io::Error>(folder)
    })();
    match opened {
        Ok(from) => fs::link(&from, &previous.file, into, file, previous.identity),
        Err(e) => {
            debug!("no link to {}: {e}", previous.path().display());
            Ok(false)
        }
    }
}

/// Make the target folder if it is missing, owner-only (it holds whole
/// databases; OpenMaker's choice), with the folders above it.
fn make_target(target: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(target)
}

/// The marker file a run puts in its `_InProgress` folder, naming the
/// process that writes it (OpenMaker's own; FileMaker's is unknown): only a
/// folder that carries it and whose writer is gone is removed as an
/// unfinished backup. It is removed once the backup is complete.
const MARKER: &str = ".openmaker-in-progress";

/// The marker's first line.
const MARKER_HEADER: &str = "OpenMaker Server is writing this backup. If it stops first, its \
                             next run of the schedule removes this folder.";

/// The largest marker read: one this server writes is about 140 bytes.
const MAX_MARKER_BYTES: u64 = 256;

/// A process that writes backups: its id and when it started (nanoseconds
/// since the Unix epoch), which a marker records with the id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Writer {
    pid: u32,
    started: u128,
}

/// This server process as a [`Writer`].
fn writer(shared: &Shared) -> Writer {
    Writer {
        pid: std::process::id(),
        started: shared
            .started
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    }
}

/// The marker's text: the header, then `pid=` and `started=` lines.
fn marker_text(writer: Writer) -> String {
    format!(
        "{MARKER_HEADER}\npid={}\nstarted={}\n",
        writer.pid, writer.started
    )
}

/// Put the marker naming `writer` in the new folder `folder`, flushed.
fn write_marker(folder: &Folder, writer: Writer) -> io::Result<()> {
    use std::io::Write;
    let mut file = folder.create_file(OsStr::new(MARKER), 0o600)?;
    file.write_all(marker_text(writer).as_bytes())?;
    file.sync_all()?;
    folder.sync()
}

/// The writer the marker in `folder` names, when it is a regular file of
/// at most [`MAX_MARKER_BYTES`] holding exactly what [`marker_text`]
/// writes.
fn read_marker(folder: &Folder) -> Option<Writer> {
    use std::io::Read;
    let file = folder.read_file(OsStr::new(MARKER)).ok()?;
    if file.metadata().ok()?.len() > MAX_MARKER_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_MARKER_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    parse_marker(&text)
}

/// The writer `text` names, when it is exactly a marker this server
/// writes.
fn parse_marker(text: &str) -> Option<Writer> {
    if text.len() as u64 > MAX_MARKER_BYTES {
        return None;
    }
    let rest = text.strip_prefix(MARKER_HEADER)?.strip_prefix('\n')?;
    let (pid, rest) = rest.strip_prefix("pid=")?.split_once('\n')?;
    let started = rest.strip_prefix("started=")?.strip_suffix('\n')?;
    fn digits(text: &str) -> Option<&str> {
        text.bytes().all(|b| b.is_ascii_digit()).then_some(text)
    }
    let writer = Writer {
        pid: digits(pid)?.parse().ok()?,
        started: digits(started)?.parse().ok()?,
    };
    // Nothing else, and in the one form this server writes.
    (marker_text(writer) == text).then_some(writer)
}

/// Whether the backup `marked` writes is abandoned, seen from `me`: this
/// process's own (a run of the schedule is not under way: runs of a
/// schedule never overlap), an earlier process's under this one's id, or
/// a process that no longer runs. Another live process's is not; nor is
/// one whose process id the system has given to another process since,
/// which is left until that process ends.
fn abandoned(marked: Writer, me: Writer) -> bool {
    marked.pid == me.pid || !process_runs(marked.pid)
}

/// Whether process `pid` runs on this machine (a signal 0 reaches it, or
/// is refused for permission).
#[cfg(unix)]
fn process_runs(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    rustix::process::test_kill_process(pid) != Err(rustix::io::Errno::SRCH)
}

/// An unknown or inaccessible writer is treated as live.
#[cfg(windows)]
fn process_runs(pid: u32) -> bool {
    use winsafe::{co, HPROCESS};
    match HPROCESS::OpenProcess(co::PROCESS::SYNCHRONIZE, false, pid) {
        Ok(process) => process.WaitForSingleObject(Some(0)) != Ok(co::WAIT::OBJECT_0),
        Err(error) => error != co::ERROR::INVALID_PARAMETER,
    }
}

/// Without a way to ask, another process's backup is taken to be under way.
#[cfg(not(any(unix, windows)))]
fn process_runs(_pid: u32) -> bool {
    true
}

/// Remove the unfinished backups of `schedule` in `target` that runs which
/// never ended (the server stopped or crashed) left: `_InProgress` folders
/// carrying [`MARKER`] whose writer is gone ([`abandoned`]), unless hosted
/// data lies in one. One without a marker this server wrote is left alone
/// and logged: it may be anyone's.
fn remove_unfinished(
    backups: &Backups,
    target: &Target,
    protected: &Protected,
    schedule: &str,
    me: Writer,
) {
    if let Some(reason) = protected.removal_refused() {
        error!("Schedule {schedule:?}: no unfinished backup is removed: {reason}");
        return;
    }
    let Ok(entries) = target.folder.entries() else {
        return;
    };
    for (name, kind) in entries.into_iter().take(MAX_FOLDER_ENTRIES) {
        let Some(base) = name.to_str().and_then(|n| n.strip_suffix(IN_PROGRESS)) else {
            continue;
        };
        if kind != Kind::Folder
            || !config::parse_folder_name(base).is_some_and(|(s, _)| s == schedule)
        {
            continue;
        }
        let path = target.path.join(&name);
        let Ok(folder) = target.folder.open(&name) else {
            continue;
        };
        match read_marker(&folder) {
            None => warn!(
                "Schedule {schedule:?}: left the unfinished backup {} alone: it has no {MARKER} \
                 this server wrote",
                path.display()
            ),
            Some(marked) if !abandoned(marked, me) => info!(
                "Schedule {schedule:?}: left the unfinished backup {} alone: process {} still \
                 runs",
                path.display(),
                marked.pid
            ),
            Some(_) if protected.lies_in(&folder).unwrap_or(true) => error!(
                "Schedule {schedule:?}: the unfinished backup {} holds a file the server hosts, \
                 or its container data: not removed",
                path.display()
            ),
            Some(_) => {
                backups.before_removal();
                match target.folder.remove(&name, folder) {
                    Ok(()) => warn!(
                        "Schedule {schedule:?}: removed the unfinished backup {} an earlier run \
                         left",
                        path.display()
                    ),
                    Err(e) => warn!(
                        "Schedule {schedule:?}: cannot remove the unfinished backup {}: {e}",
                        path.display()
                    ),
                }
            }
        }
    }
}

/// Copy `hosted`'s externally stored container data, the folder
/// `RC_Data_FMS/<file name>` beside it, to the same place in `into`, the
/// folder of its copy, as FileMaker Server does (re 2.1). Every file is
/// copied, also one unchanged since the last backup, which FileMaker links
/// (re 2.3, #493). Only a missing folder means the file has none: a folder
/// that is a link (OpenMaker reads container data only through real
/// folders, `scripts::host::files`), or that cannot be read, fails the
/// backup rather than leave it without the data.
fn back_up_container_data(
    hosted: &Hosted,
    into: &Folder,
    stop: &dyn Fn() -> bool,
    copied: &mut dyn FnMut(u64),
) -> Result<(), CopyError> {
    let Some(stem) = hosted.path.file_stem() else {
        return Ok(());
    };
    let copied_files = fs::copy_tree_beneath(
        home_of(&hosted.path),
        &[OsStr::new(CONTAINER_FOLDER), stem],
        into,
        stop,
        copied,
    )?;
    if let Some(files) = copied_files.filter(|files| *files > 0) {
        info!(
            "Backup of {:?}: {files} container file(s) copied",
            shown_name(hosted)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HostedFile;
    use crate::hosting::{FileClose, Hosting};
    use crate::scripts::fixture;

    /// A folder backup's choice fails when a file that was served when the
    /// choice began cannot be taken, also when it closed before its path
    /// was looked up (the re-check's case of #1006's review), and leaves out
    /// a file that was no longer served when it began: the served snapshot,
    /// the lookup and the take run in turn, the file's close begun between
    /// the snapshot and the lookup.
    #[test]
    fn a_file_closed_while_a_folder_backup_chooses_fails_the_choice() {
        let disk = fixture::TempFile::new("backup-choice", &[], true);
        let hosted = HostedFile {
            name: fixture::FILE.into(),
            path: disk.0.clone(),
        };
        let hbam = om_hbam::HbamFile::open(&disk.0).unwrap();
        let hosting = Hosting::local(&hosted, &hbam, None, false).unwrap();
        let folder = std::fs::canonicalize(disk.0.parent().unwrap()).unwrap();
        let served = served_now(hosting.slots());
        assert_eq!(served, [true], "served when the choice began");
        hosting.slots()[0]
            .start_close(FileClose {
                text: String::new(),
                started: Instant::now(),
                grace: Duration::ZERO,
            })
            .unwrap();
        let matched = in_folder(hosting.slots(), &served, &folder);
        assert_eq!(matched.len(), 1);
        let error = take_matched(&matched).unwrap_err();
        assert!(
            error.contains("closed while the backup was choosing its files"),
            "{error}"
        );
        // Closing already when the choice began: left out, as on main;
        // and so when it is opened again before it would be taken.
        let served = served_now(hosting.slots());
        assert_eq!(served, [false]);
        let matched = in_folder(hosting.slots(), &served, &folder);
        assert!(take_matched(&matched).unwrap().is_empty());
        hosting.slots()[0].cancel_close();
        assert!(
            take_matched(&matched).unwrap().is_empty(),
            "a file opened after the snapshot is not taken"
        );
    }

    /// Retention's pass looks at no backup when the keep count deletes
    /// none, and at no older backup once the newest holds every hosted file
    /// (#1189): the old doomed ones then go, none spared.
    #[test]
    fn retention_looks_no_further_than_it_must() {
        let mut looked: Vec<usize> = Vec::new();
        let mut doomed = [false; 5];
        let spared = spare_last_holders(&mut doomed, 3, |backup, open| {
            looked.push(backup);
            open.to_vec()
        });
        assert!(spared.is_empty());
        assert!(
            looked.is_empty(),
            "nothing is looked at when nothing is deleted: {looked:?}"
        );

        let mut doomed = [true, true, true, false, false];
        let spared = spare_last_holders(&mut doomed, 3, |backup, open| {
            looked.push(backup);
            open.to_vec()
        });
        assert!(spared.is_empty());
        assert_eq!(doomed, [true, true, true, false, false]);
        assert_eq!(looked, [4], "only the newest is looked at");
    }
}
