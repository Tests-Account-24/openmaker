//! The store folder (docs/server-storage.md 11, "The store folder"): a
//! store of `om-store`'s ([`Store`]: `state`, a log, a page file and an
//! incident journal) with two files of the server's own, the marker
//! ([`MARKER`]) and the source file ([`super::sources`]). The server writes
//! nothing else in it: every file the store holds was put there by entries
//! of its log, and is read through the store's views.
//!
//! **Opening** ([`StoreFolder::open_with`]): nothing is written in a folder
//! before it is known to be this server's ([`claim`]); the store is then
//! opened, which replays its log after the newest checkpoint it can use
//! and discards the groups a stop left open, or created in a folder that
//! holds none yet. An open that fails is [`StoreError::Open`], and the
//! server does not start. A folder of the earlier mark is refused
//! untouched ([`StoreError::EarlierFormat`]).
//!
//! **Holding a file** ([`StoreFolder::hold`]): by the name clients open it
//! by, served from the store or imported into it, by the rules of
//! docs/server-storage.md 11, "Moving to the store engine": a file the store
//! does not hold, or holds as imported from other bytes with no change
//! since, is imported; any other file the store holds is served as it holds
//! it, never imported over ([`Notice`] says what the start should alert).
//!
//! **The import** is a group of the log that makes a new file
//! (docs/server-storage.md 6.9, and 11, "The import"): a `group` entry *new
//! file*, `paged::import_parts`'s batches as its parts, a `group` entry
//! *publish*, flushed before the file is served. A stop before that flush
//! leaves the group open, and the next open discards it.

use std::collections::BTreeMap;
use std::io::{self, Read as IoRead, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use log::{error, info, warn};
use om_store::entry::{Change, Group, GroupEvent, Payload, Step, REPLACES};
use om_store::incident::What;
use om_store::log::LogError;
use om_store::store::{CheckpointFailed, Opened, Store, View, WriteError};
use om_store::sys::{Fs, Random};
use om_store::tree::Edit;

use super::sources::{self, Source};
use crate::engine::paged::{self, Batch, ImportError};
use crate::eventlog::{Event, EventLog};

/// The marker file a store folder this server made holds, written before
/// anything else in the folder: its content is [`FORMAT_MARK`] and a line
/// end. A folder without it is never written to.
pub(crate) const MARKER: &str = "om-server-store";
/// The mark of a folder this server writes: a later server that reads
/// another mark, or none, refuses the folder.
pub(crate) const FORMAT_MARK: &[u8] = b"om-server store folder 1: files in om-store's log and \
    trees; not a format promise (docs/server-storage.md 6.10)";
/// The mark of the earlier format: one page file holding files imported
/// outside any log ([`StoreError::EarlierFormat`]).
pub(crate) const EARLIER_MARK: &[u8] = b"om-server store folder 0: files imported outside the \
    log, hosted read-only; not a format promise (docs/server-storage.md 6.10)";
/// The most of a file named [`MARKER`] that is read.
const MAX_MARKER: usize = 1024;

/// The bytes of an import's parts appended and not yet flushed past which
/// the parts are flushed: what the log's open batch holds in memory during
/// an import. OpenMaker's choice.
pub(crate) const FLUSH_PARTS: usize = 16 << 20;

/// The most passes [`Folder::settle_dying`] makes in one call: each takes
/// a dropped tree down one level, and no tree is that deep.
const SETTLE_PASSES: usize = 64;

/// The store's settings for the store engine: the page cache's size from
/// `--store-cache-mib`, the rest `om-store`'s defaults.
pub fn config(cache_bytes: u64) -> om_store::store::Config {
    om_store::store::Config {
        log: om_store::log::Config::default(),
        pages: om_store::pagefile::Config {
            cache_bytes,
            ..om_store::pagefile::Config::default()
        },
    }
}

#[cfg(test)]
thread_local! {
    /// Fail the source file's write this many writes from now (1: the
    /// next): for the tests of what a record not written, or not
    /// completed, leaves.
    pub(crate) static FAIL_SOURCES: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    /// Run once between an open that found no store and the creation
    /// that follows it: for the test of another process that makes the
    /// store in that moment.
    pub(crate) static BEFORE_CREATE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    /// Run before each try of [`Folder::append`], with the store, the
    /// entry and whether the try is a retry: for the tests that place the
    /// log's segment end, a full batch or a needed checkpoint before each
    /// append of a sequence in turn.
    #[allow(clippy::type_complexity)]
    pub(crate) static BEFORE_APPEND: std::cell::RefCell<Option<Box<dyn FnMut(&mut Store, &Payload, bool)>>> = const { std::cell::RefCell::new(None) };
}

/// Why the store folder could not be opened, or a file not held.
#[derive(Debug)]
pub enum StoreError {
    /// A source file could not be read.
    Io(io::Error),
    /// The store folder could not be made or read, or a file of the
    /// server's own in it not written: why, and the folder's path when the
    /// folder was named by one.
    Folder {
        error: om_store::sys::Error,
        folder: Option<PathBuf>,
    },
    /// The store does not open (`om_store::store::OpenError`): the server
    /// does not start, and says in its own words what happened and what to
    /// do ([`open_words`]). The folder's path, when it was named by one.
    Open {
        error: Box<om_store::store::OpenError>,
        folder: Option<PathBuf>,
    },
    /// A file of the server's own in the store folder (its marker, its
    /// source file) the system refused to open or read: what it is, its
    /// name, the system's error, whether the store was opened before (its
    /// `state`, log and incident journal written), and the folder's path
    /// when the folder was named by one.
    Unread {
        part: &'static str,
        file: &'static str,
        error: Box<om_store::sys::Error>,
        opened: bool,
        folder: Option<PathBuf>,
    },
    /// The folder holds what this server did not make, or another mark:
    /// what it found.
    Foreign(String),
    /// The folder is of the earlier format, mark 0 ([`EARLIER_MARK`]),
    /// which this server does not open: refused untouched. Its path, when
    /// the folder was named by one.
    EarlierFormat { folder: Option<PathBuf> },
    /// The store refused an entry, or a read of its own state failed: why.
    Store(String),
    /// The store has stopped (a failure after a unit committed, or of a
    /// flush or a checkpoint): every later hold fails until a restart.
    Stopped(String),
    /// The disk that holds the store folder had no room for a write of the
    /// store's: why, as the store says it, and whether the store stopped
    /// for it (a flush's or a checkpoint's write) or refused the write and
    /// goes on. Nothing of the file being held was published.
    DiskFull { why: String, stopped: bool },
    /// The import was published, so the store holds the file and the next
    /// start serves it without importing it again, but the checkpoint
    /// after it found the disk full: why, as the store says it, and
    /// whether the store stopped for it. The hold fails: the file is not
    /// hosted at this start.
    ImportedUncheckpointed { why: String, stopped: bool },
    /// The disk filled while the import's publication was flushed: the
    /// entry was appended, and whether it reached the disk is not known
    /// here (the log's batch can be whole though the store's update after
    /// it failed, and an open keeps a whole batch). The hold fails: the
    /// file is not hosted at this start, and the next start serves it as
    /// imported when the publication is on disk, or imports it again when
    /// it is not. Why, as the store says it, and whether the store stopped
    /// for it.
    PublicationUnsettled { why: String, stopped: bool },
    /// The source file could not be written: why. Nothing of the file was
    /// served.
    Sources(String),
    /// The import refused the file (`paged::ImportError`).
    Import(ImportError),
    /// The source changed while the server read it: nothing of it is
    /// published, and the next start imports it again.
    SourceChanged,
    /// The store folder is not one only the server's own user can reach,
    /// or it was replaced while it was opened: why, and what to do.
    NotPrivate(String),
    /// The store opened, but the compaction after its open failed
    /// ([`Folder::compact`]): the server does not start. Why, as the store
    /// says it, whether the disk was full, and the folder's path when the
    /// folder was named by one.
    NotCompacted {
        why: String,
        full: bool,
        folder: Option<PathBuf>,
    },
    /// The store folder is not where the store may be: its parent is
    /// missing, its name is not plain, it is not a folder, or it overlaps a
    /// database folder (`config::check_store_folder`). Why, and what to do.
    Misplaced(String),
}

impl StoreError {
    /// The error, naming the store folder `dir` where it says which.
    pub(crate) fn at(self, dir: &Path) -> StoreError {
        let dir = Some(dir.to_path_buf());
        match self {
            StoreError::EarlierFormat { folder: None } => StoreError::EarlierFormat { folder: dir },
            StoreError::Folder {
                error,
                folder: None,
            } => StoreError::Folder { error, folder: dir },
            StoreError::Open {
                error,
                folder: None,
            } => StoreError::Open { error, folder: dir },
            StoreError::NotCompacted {
                why,
                full,
                folder: None,
            } => StoreError::NotCompacted {
                why,
                full,
                folder: dir,
            },
            StoreError::Unread {
                part,
                file,
                error,
                opened,
                folder: None,
            } => StoreError::Unread {
                part,
                file,
                error,
                opened,
                folder: dir,
            },
            other => other,
        }
    }

    /// The compaction after an open that failed with `error`, its folder
    /// not named yet.
    fn not_compacted(error: StoreError) -> StoreError {
        let (why, full) = match error {
            StoreError::DiskFull { why, .. } => (why, true),
            StoreError::Stopped(why) | StoreError::Store(why) => (why, false),
            other => (other.to_string(), false),
        };
        StoreError::NotCompacted {
            why,
            full,
            folder: None,
        }
    }

    /// An open that failed (`om_store::store::OpenError`), its folder not
    /// named yet.
    fn open(error: om_store::store::OpenError) -> StoreError {
        StoreError::Open {
            error: Box::new(error),
            folder: None,
        }
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "reading the file: {e}"),
            StoreError::Folder { error, folder } => {
                write!(f, "{}: {error}", named(folder.as_deref()))
            }
            // Not the folder's fault: another server's, whose folder must
            // not be moved or removed under it.
            StoreError::Open { error, folder }
                if matches!(**error, om_store::store::OpenError::Locked) =>
            {
                write!(
                    f,
                    "{} is in use by another process, most likely another OpenMaker Server \
                     started with it as its store folder; nothing in it was changed. \
                     Stop that server first, or start this one with another store folder \
                     (--store-dir)",
                    named(folder.as_deref())
                )
            }
            StoreError::Open { error, folder } => {
                let (what, first) = open_words(error);
                write!(
                    f,
                    "{} does not open: {what}. Nothing of the files it holds was changed (the \
                     open may have written the store's own state file and incident journal). \
                     No file has taken a change in the store yet, so nothing is lost by starting \
                     it over: {first}move that folder aside or remove it, and start the server \
                     again with an empty or new store folder (--store-dir, or the default one, \
                     which is made again when it is missing): it imports every hosted .fmp12 \
                     again. The store's own words: {}.",
                    named(folder.as_deref()),
                    store_detail(error)
                )
            }
            StoreError::Unread {
                part,
                file,
                error,
                opened,
                folder,
            } => {
                write!(
                    f,
                    "{} does not open: its {part} {file} could not be opened or read ({error}). ",
                    named(folder.as_deref())
                )?;
                f.write_str(match opened {
                    true => {
                        "Nothing of the files it holds was changed (the store was opened first, \
                         which wrote its own state file, log and incident journal)."
                    }
                    false => "Nothing in it was changed.",
                })?;
                write!(
                    f,
                    " No file has taken a change in the store yet, so nothing is lost by starting \
                     it over: {OWNER}move that folder aside or remove it, and start the server \
                     again with an empty or new store folder (--store-dir, or the default one, \
                     which is made again when it is missing): it imports every hosted .fmp12 \
                     again."
                )
            }
            StoreError::Foreign(what) => write!(
                f,
                "the store folder holds {what}, which this server did not make: nothing in it \
                 was changed; give --store-dir an empty or new folder (one this server made \
                 has the file {MARKER})"
            ),
            StoreError::EarlierFormat { folder } => write!(
                f,
                "{} is of an earlier format (mark 0), which this server does not open; nothing \
                 in it was changed. It holds only imports of .fmp12 files, which no client \
                 changed: the store engine took no changes then. Move that folder aside or \
                 remove it, and start the server again with an empty or new store folder \
                 (--store-dir, or the default one, which is made again when it is missing): it \
                 imports every hosted .fmp12 again.",
                named(folder.as_deref())
            ),
            StoreError::NotCompacted { why, full, folder } => {
                write!(
                    f,
                    "{} opened, but the checkpoint after its open failed ({why}). Nothing of \
                     the files it holds was changed. ",
                    named(folder.as_deref())
                )?;
                if *full {
                    write!(
                        f,
                        "The disk that holds it is full: make room on that disk and start the \
                         server again."
                    )
                } else {
                    write!(
                        f,
                        "Start the server again; if it fails the same way, check that disk. No \
                         file has taken a change in the store yet, so nothing is lost by starting \
                         it over: move that folder aside or remove it, and start the server again \
                         with an empty or new store folder (--store-dir, or the default one, \
                         which is made again when it is missing): it imports every hosted .fmp12 \
                         again."
                    )
                }
            }
            StoreError::Store(why) => write!(f, "the store: {why}"),
            StoreError::DiskFull { why, stopped } => {
                write!(
                    f,
                    "the disk that holds the store folder is full ({why}): nothing of the file \
                     was published"
                )?;
                if *stopped {
                    f.write_str(
                        ", and the store has stopped: no file is held until room is made on \
                         that disk and the server is started again",
                    )
                } else {
                    f.write_str("; make room on that disk and start the server again")
                }
            }
            StoreError::ImportedUncheckpointed { why, stopped } => {
                write!(
                    f,
                    "the file was imported and the store holds it, but the checkpoint after its \
                     import failed: the disk that holds the store folder is full ({why})"
                )?;
                f.write_str(match stopped {
                    true => {
                        ", and the store has stopped, so no other file is held at this start \
                         either"
                    }
                    false => "; the file is not hosted at this start",
                })?;
                f.write_str(
                    ": make room on that disk and start the server again, which serves the file \
                     as imported, without importing it again",
                )
            }
            StoreError::PublicationUnsettled { why, stopped } => {
                write!(
                    f,
                    "the disk that holds the store folder filled as the file's import was made \
                     durable ({why}): the file is not hosted at this start"
                )?;
                f.write_str(match stopped {
                    true => {
                        ", and the store has stopped, so no other file is held at this start \
                         either"
                    }
                    false => "",
                })?;
                f.write_str(
                    ": make room on that disk and start the server again, which serves the file \
                     as imported if its publication reached the disk, and imports it again if \
                     not",
                )
            }
            StoreError::Stopped(why) => write!(
                f,
                "the store has stopped ({why}): no file is held until the server is started \
                 again"
            ),
            StoreError::Sources(why) => {
                write!(f, "the store's source file could not be written: {why}")
            }
            StoreError::Import(e) => write!(f, "the import refused the file: {e}"),
            StoreError::SourceChanged => write!(
                f,
                "the file changed while the server read it (its bytes, or its length, times or \
                 inode, which a chmod, a new link or a rename moves too): not hosted at this \
                 start; start the server again once nothing changes the file"
            ),
            StoreError::NotPrivate(why) | StoreError::Misplaced(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for StoreError {}

/// What to try first for a part of the store folder the system refused to
/// open or read, before moving the folder aside: a mode or an owner that a
/// `chmod` or a `chown` corrects needs no import again.
const OWNER: &str = "check the owner and mode of that file and of the folder (the server's own \
                     user must be able to read and write them) and that the disk works, and \
                     start the server again; if it fails the same way, ";

/// "the store folder", with its path when it was named by one.
fn named(folder: Option<&Path>) -> String {
    match folder {
        Some(folder) => format!("the store folder {}", folder.display()),
        None => "the store folder".into(),
    }
}

/// What happened, in the server's words, to a store that does not open,
/// and what to try before moving the folder aside, where something else
/// can help: an operator's words for each [`OpenError`] a start can meet.
/// A part of the store the system refused to open or read is named as
/// such, with the system's error, and its owner and mode come first: a
/// mode a `chmod` corrects needs no import again. While no file takes a
/// change (until the store engine's first write, docs/server-storage.md
/// 11), moving the folder aside loses nothing; the store's own remedies (a
/// backup, a cluster, its recovery calls) are no command of this server's,
/// and are not given.
fn open_words(error: &om_store::store::OpenError) -> (String, &'static str) {
    use om_store::log::LogError;
    use om_store::pagefile::OpenError as PagesError;
    use om_store::state::StateError;
    use om_store::store::OpenError;
    const AGAIN: &str = "start the server again; if it fails the same way, ";
    let said = |what: &str, first| (what.to_owned(), first);
    let unread = |part: &str, why: &dyn std::fmt::Display| {
        (
            format!("its {part} could not be opened or read ({why})"),
            OWNER,
        )
    };
    match error {
        OpenError::NoState { .. } => said("its state file is gone", ""),
        OpenError::State(StateError::Disk(e)) => unread("state file", e),
        OpenError::State(StateError::Unreadable { .. }) => {
            said("the disk failed to read its state file", AGAIN)
        }
        OpenError::State(StateError::NewerFormat { .. }) => said(
            "its state file is of a newer format than this server reads",
            "start the server that made it, or ",
        ),
        OpenError::State(_) => said("its state file has no valid copy", ""),
        OpenError::Pages(PagesError::Disk(e)) => unread("page file", e),
        OpenError::Pages(PagesError::Unreadable { .. }) => {
            said("the disk failed to read its page file", AGAIN)
        }
        OpenError::Pages(PagesError::Missing) => said("its page file is missing", ""),
        OpenError::Pages(PagesError::NewerFormat { .. } | PagesError::NewerTrees { .. }) => said(
            "its page file is of a newer format than this server reads",
            "start the server that made it, or ",
        ),
        OpenError::Pages(_) => said(
            "its page file is damaged: no checkpoint in it can be used",
            "",
        ),
        OpenError::Log(LogError::Disk(e)) => unread("log", e),
        OpenError::Log(LogError::Unreadable { .. }) | OpenError::UnreadableEnd { .. } => {
            said("the disk failed to read its log", AGAIN)
        }
        OpenError::LogDamaged(_) | OpenError::Log(_) => said("its log is damaged", ""),
        OpenError::Replay { .. } | OpenError::Unreadable(_) => said(
            "it cannot make again what it confirmed: an entry of its log does not apply, or a \
             page does not read or check",
            "",
        ),
        OpenError::NoSpace(_) => said(
            "the disk has no room to open it",
            "make room on that disk and start the server again, or ",
        ),
        // A start's own entry the log or the page file had no room for,
        // also when no checkpoint could free any but by giving up the
        // fallback (`Store::checkpoint`; review of #1872, round 5, finding
        // 2).
        OpenError::Start(failed) if failed.disk_full() => said(
            "the disk has no room to open it",
            "make room on that disk and start the server again, or ",
        ),
        // Said in its own words by `StoreError::Open`'s display.
        OpenError::Locked => said("another process holds it", ""),
        OpenError::Lock(e) => unread("lock file", e),
        OpenError::Disk(_) | OpenError::Start(_) => said(
            "the disk failed, or the server was stopped, while it opened",
            AGAIN,
        ),
        OpenError::Journal(om_store::incident::JournalError::Disk(e)) => {
            unread("incident journal", e)
        }
        OpenError::Journal(_) => said("its incident journal could not be read or written", ""),
        OpenError::Config(_) => said(
            "the store's settings cannot hold it",
            "start the server with other store settings (--store-cache-mib), or ",
        ),
        OpenError::AfterIncidents(failed) => open_words(&failed.error),
        OpenError::AfterGivingUp(failed) => open_words(&failed.error),
        OpenError::Missing | OpenError::Exists | OpenError::Refused(_) => {
            said("it refused to open", "")
        }
    }
}

/// The store's own words for an open that failed, without the remedies
/// they carry, which name what this server does not do: a backup, a
/// cluster, the store's recovery calls, and what giving a checkpoint or
/// the log's end up would lose or how to open without it.
fn store_detail(error: &om_store::store::OpenError) -> String {
    use om_store::store::OpenError;
    let mut text = error.to_string();
    let mut errors = vec![error];
    match error {
        OpenError::AfterIncidents(failed) => errors.push(&failed.error),
        OpenError::AfterGivingUp(failed) => errors.push(&failed.error),
        _ => {}
    }
    for error in errors {
        text = text.replace(&format!(" ({})", error.remedy()), "");
        for clause in giving_up(error) {
            text = text.replace(&clause, "");
        }
    }
    text.replace(
        "; restore the store from a backup, or add the server to its cluster again as a new \
         server",
        "",
    )
}

/// The clauses of the store's words for `error` that say what giving a
/// checkpoint or the log's end up would lose, or how to open without it,
/// as the store writes them.
fn giving_up(error: &om_store::store::OpenError) -> Vec<String> {
    use om_store::pagefile::{Lost, OpenError as PagesError, ReadFailure};
    use om_store::store::OpenError;
    let loses = |lost: &Lost| format!("; giving it up loses {lost}");
    let mut clauses = vec![
        "; open it again, or give up what may follow it".to_owned(),
        ", or give up what may follow it".to_owned(),
    ];
    let (give_up, fallback) = match error {
        OpenError::Pages(PagesError::Damaged {
            passed,
            give_up,
            fallback,
        }) => {
            clauses.push(loses(&passed.lost));
            (give_up, fallback)
        }
        OpenError::Pages(PagesError::Unreadable {
            failure,
            give_up,
            fallback,
        }) => {
            match failure {
                ReadFailure::Meta { .. } => clauses.push(loses(&Lost::Unknown)),
                ReadFailure::Root { lost, .. } => clauses.push(loses(lost)),
                ReadFailure::Slot { .. } => {}
            }
            (give_up, fallback)
        }
        _ => return clauses,
    };
    if let Some(give_up) = give_up {
        clauses.push(format!("; to open without it: {give_up}"));
    }
    if let Some(fallback) = fallback {
        clauses.push(loses(&fallback.lost));
    }
    clauses
}

impl From<om_store::sys::Error> for StoreError {
    fn from(error: om_store::sys::Error) -> Self {
        StoreError::Folder {
            error,
            folder: None,
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

/// The store folder, as the server opened it at its start: one for the
/// whole server.
pub struct StoreFolder {
    folder: Mutex<Folder>,
    /// What the open found and did, for the start's log and alerts
    /// ([`StoreFolder::report`]).
    opened: Box<Opened>,
    /// How long the open took, its replay included.
    opened_in: std::time::Duration,
    /// What the compaction after the open did ([`Folder::compact`]).
    compacted: Compacted,
}

/// What a compaction did ([`Folder::compact`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Compacted {
    /// The checkpoints it took: none or one.
    pub(crate) checkpoints: u64,
    /// The entry it is of: the published one.
    pub(crate) entry: u64,
    /// The log segments retired.
    pub(crate) retired: u64,
    /// The pages freed.
    pub(crate) freed: u64,
}

/// What the store folder's lock guards: the store, and the source file as
/// the server last read or wrote it.
struct Folder {
    store: Store,
    fs: Arc<dyn Fs>,
    sources: sources::Read,
    config: om_store::store::Config,
    /// The import's batches: `paged`'s, but in tests.
    batch: Batch,
    /// The bytes of an import's parts past which they are flushed:
    /// [`FLUSH_PARTS`], but in tests.
    flush_parts: usize,
}

impl std::fmt::Debug for StoreFolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreFolder").finish_non_exhaustive()
    }
}

/// What the store holds of one file ([`StoreFolder::hold`]).
pub struct Held {
    /// The version the file is read from: the store's view when it was
    /// held, kept for as long as the file is hosted.
    pub view: View,
    /// The file's id in the store.
    pub id: u64,
    /// The file's page 0, from its row in the store's tree.
    pub page_zero: Vec<u8>,
    /// Whether this call imported it (otherwise the store held it).
    pub imported: bool,
    /// The entry that last changed the file's tree (its root's stamp).
    pub changed: u64,
    /// What the start is to say of the file's `.fmp12`, when anything.
    pub notice: Option<Notice>,
}

impl std::fmt::Debug for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Held")
            .field("id", &self.id)
            .field("imported", &self.imported)
            .field("changed", &self.changed)
            .field("notice", &self.notice)
            .finish_non_exhaustive()
    }
}

/// What the store engine says of a file it serves as its store holds it,
/// whatever its `.fmp12` holds (docs/server-storage.md 11, "Moving to the
/// store engine"): an error line and an alert at each start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The `.fmp12` is not what the store's copy was imported from, and a
    /// change reached the store's copy: the store's copy was served, and
    /// nothing imported.
    ChangedAfterImport,
    /// The `.fmp12` moved while it was read, and a change reached the
    /// store's copy: it was served, the `.fmp12` not compared.
    NotCompared,
    /// The store does not know what its copy was imported from (no record
    /// counts in the source file): it was served, the `.fmp12` not
    /// compared, and nothing imported.
    SourceUnknown,
}

impl Notice {
    /// The alert's words, after the file's name.
    pub fn text(self) -> &'static str {
        match self {
            Notice::ChangedAfterImport => {
                "its .fmp12 changed after it was imported into the store, and the store's copy \
                 has taken changes since: the store's copy is served, and the .fmp12 was not \
                 imported"
            }
            Notice::NotCompared => {
                "its .fmp12 changed while it was read, and the store's copy has taken changes \
                 since its import: the store's copy is served, and the .fmp12 was not compared"
            }
            Notice::SourceUnknown => {
                "the store does not know which .fmp12 its copy was imported from (its source \
                 file holds no record of it): the store's copy is served, and the .fmp12 was \
                 neither compared nor imported"
            }
        }
    }
}

impl StoreFolder {
    /// Every check [`Self::open_dir`] makes of the store folder named `dir`,
    /// made without writing or making anything: its placement
    /// ([`crate::config::check_store_folder`]) and, when the folder exists,
    /// its owner and mode (Unix) and that it is this server's or empty
    /// ([`MARKER`]). A start runs it before it makes anything else (its TLS
    /// identity, a default database folder), so that a refused start
    /// leaves nothing behind. Returns the folder's path as it is used.
    pub fn check_dir(
        dir: &std::path::Path,
        database_folders: &[std::path::PathBuf],
    ) -> Result<std::path::PathBuf, StoreError> {
        let dir = crate::config::check_store_folder(dir, database_folders)
            .map_err(StoreError::Misplaced)?;
        if std::fs::symlink_metadata(&dir).is_ok() {
            #[cfg(unix)]
            private_folder(&dir)?;
            claimed(&om_store::os::OsFs::new(dir.clone())).map_err(|e| e.at(&dir))?;
        }
        Ok(dir)
    }

    /// The store folder named `dir` on this system's file system
    /// ([`Self::open_with`]): placed as [`crate::config::check_store_folder`]
    /// says (its parent exists, resolved, plus its own plain name, outside
    /// every one of `database_folders`), made if missing (that one folder
    /// only, mode 700, its parent flushed), and one only the server's own
    /// user may reach (docs/server-storage.md 11). On Unix the folder is
    /// looked at twice. First it is opened without following a link and
    /// checked on that handle: owned by the server's user, no access for
    /// its group or others. Then the store opens its files by path, and
    /// afterwards the path is looked at again (`lstat`): the same device and
    /// inode, owner and mode. That detects a folder replaced, or its mode
    /// or owner changed, and left so, and refuses the start; it does not
    /// prevent what the store wrote before the second look in whatever the
    /// path then led to, a link to a folder outside the store folder
    /// included, and it does not see a swap and a swap back between the two
    /// looks by someone who can rename entries in the folder's parent, as
    /// the store's own opens are by path
    /// ([#814](https://github.com/OpenMaker-Dev/openmaker/issues/814)): the
    /// parent must be a folder only the server's user, or root, can change.
    /// Other systems take the folder as it is.
    pub fn open_dir(
        dir: &std::path::Path,
        database_folders: &[std::path::PathBuf],
        cache_bytes: u64,
    ) -> Result<StoreFolder, StoreError> {
        let dir = crate::config::check_store_folder(dir, database_folders)
            .map_err(StoreError::Misplaced)?;
        make_store_folder(&dir)?;
        #[cfg(unix)]
        let opened = private_folder(&dir)?;
        let fs: Arc<dyn Fs> = Arc::new(om_store::os::OsFs::new(dir.clone()));
        let folder = Self::open_with(fs, &om_store::os::OsRandom::new(), config(cache_bytes))
            .map_err(|e| e.at(&dir))?;
        #[cfg(unix)]
        {
            let now = rustix::fs::lstat(&dir).map_err(|e| {
                StoreError::NotPrivate(format!("the store folder {}: {e}", dir.display()))
            })?;
            let look =
                |stat: &rustix::fs::Stat| (stat.st_dev, stat.st_ino, stat.st_uid, stat.st_mode);
            if look(&now) != look(&opened) {
                return Err(StoreError::NotPrivate(format!(
                    "the store folder {} was replaced, or its owner or mode changed, while the \
                     server opened it: start again",
                    dir.display()
                )));
            }
        }
        Ok(folder)
    }

    /// Open the store folder `fs` gives, making it when missing, its lock
    /// held for as long as the value lives (a folder another process holds
    /// is refused): claimed first ([`claim`]), then the store opened, which
    /// replays the log and discards the groups a stop left open, or created
    /// when the folder holds nothing of one yet, its server id drawn from
    /// `random`. The source file is read last. An open that discarded a
    /// group is compacted ([`Folder::compact`]); any other takes no
    /// checkpoint and only frees what no kept checkpoint reaches
    /// ([`Folder::free_unreached`]).
    pub(crate) fn open_with(
        fs: Arc<dyn Fs>,
        random: &dyn Random,
        config: om_store::store::Config,
    ) -> Result<StoreFolder, StoreError> {
        Self::open_compacting(fs, random, config, true)
    }

    /// [`Self::open_with`] without the compaction after the open: for
    /// tests that count the steps of an open before its compaction.
    #[cfg(test)]
    pub(crate) fn open_uncompacted(
        fs: Arc<dyn Fs>,
        random: &dyn Random,
        config: om_store::store::Config,
    ) -> Result<StoreFolder, StoreError> {
        Self::open_compacting(fs, random, config, false)
    }

    fn open_compacting(
        fs: Arc<dyn Fs>,
        random: &dyn Random,
        config: om_store::store::Config,
        compact: bool,
    ) -> Result<StoreFolder, StoreError> {
        fs.create_root()?;
        claim(&*fs)?;
        let started = std::time::Instant::now();
        let (store, opened) = match Store::open(Arc::clone(&fs), config) {
            Ok(opened) => opened,
            // The marker and nothing of a store, or a creation cut short.
            Err(om_store::store::OpenError::Missing) => {
                #[cfg(test)]
                if let Some(meanwhile) = BEFORE_CREATE.with(|hook| hook.borrow_mut().take()) {
                    meanwhile();
                }
                match Store::create(Arc::clone(&fs), random, config) {
                    Ok(created) => created,
                    // Another process made the store since the open looked
                    // (another server started on the same new folder): the
                    // creation lets the folder's lock go between making
                    // `state` and opening the store, so a store exists that
                    // this process did not make. It is opened as any other:
                    // while that process holds it, refused as in use.
                    Err(om_store::store::OpenError::Exists) => {
                        Store::open(Arc::clone(&fs), config).map_err(StoreError::open)?
                    }
                    Err(e) => return Err(StoreError::open(e)),
                }
            }
            Err(e) => return Err(StoreError::open(e)),
        };
        let opened_in = started.elapsed();
        let sources = sources::read(&*fs, &store.server()).map_err(|error| StoreError::Unread {
            part: "source file",
            file: sources::FILE,
            error: Box::new(error),
            opened: true,
            folder: None,
        })?;
        let mut folder = Folder {
            store,
            fs,
            sources,
            config,
            batch: Batch::default(),
            flush_parts: FLUSH_PARTS,
        };
        // A checkpoint before the first hold only where the open must take
        // one: when it discarded a group a stop left open (an import cut
        // short), whose entries count towards no checkpoint of an import,
        // so that the next start replays at most what the next stop cuts.
        // An open after a clean stop, or one that replayed only published
        // entries, takes none: a checkpoint replaces the older kept one,
        // and with it the fallback of every page written before the newest
        // (docs/server-storage.md 11, "Checkpoints"). It still frees what no
        // kept checkpoint reaches: a map on disk records pages free only as
        // of its checkpoint, so what a stop's compaction freed after its
        // checkpoint (the copy that checkpoint let go) comes back as waiting
        // to die, and an import that met it so would grow the page file.
        let compacted = match (compact, opened.discarded.is_some()) {
            (true, true) => folder.compact().map_err(StoreError::not_compacted)?,
            (true, false) => folder.free_unreached().map_err(StoreError::not_compacted)?,
            (false, _) => Compacted::default(),
        };
        Ok(StoreFolder {
            folder: Mutex::new(folder),
            opened: Box::new(opened),
            opened_in,
            compacted,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Folder> {
        self.folder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Say in the server's log, and in `events`, what the open found and
    /// did (docs/server-storage.md 11, "What a start does"): where it
    /// started from and what it replayed, the groups it discarded, and as
    /// an error line each and one alert for the store, the incidents no
    /// administrator acknowledged and a last batch that may be lost. What is
    /// printed names the folder's files, log segments, entries and pages,
    /// never a key of a file's tree.
    pub fn report(&self, events: &EventLog) {
        let opened = &self.opened;
        info!(
            "the store: opened at entry {}, from the checkpoint of entry {}: {} entries \
             replayed, {} checkpoints taken during the replay, in {:.2} s",
            opened.recovered.index,
            opened.checkpoint.entry.index,
            opened.replayed,
            opened.replay_checkpoints,
            self.opened_in.as_secs_f64()
        );
        if let Some(discarded) = opened.discarded {
            warn!(
                "the store: the groups a stop left open (an import cut short) were discarded \
                 by entry {}",
                discarded.index
            );
        }
        let compacted = self.compacted;
        if compacted.checkpoints > 0 {
            info!(
                "the store: after the open, {} checkpoint(s) of entry {}: {} log segment(s) \
                 retired and {} pages freed",
                compacted.checkpoints, compacted.entry, compacted.retired, compacted.freed
            );
        } else if compacted.freed > 0 {
            info!(
                "the store: after the open, {} pages freed that no kept checkpoint reaches \
                 (no checkpoint taken)",
                compacted.freed
            );
        }
        let mut incidents = Vec::new();
        for incident in &opened.incidents {
            error!("the store reports an incident not acknowledged: {incident}");
            incidents.push(incident.to_string());
        }
        // The store records a last batch that may be lost as an incident,
        // which says so; the open's note is said again only when no
        // incident does, and is never counted as one.
        let said = opened.incidents.iter().any(|incident| {
            matches!(
                incident.what,
                What::LastBatch { .. }
                    | What::LogDamage {
                        last_batch_after: Some(_),
                        ..
                    }
            )
        });
        let last_batch = opened.last_batch_may_be_lost && !said;
        if last_batch {
            error!(
                "the store: the last batch it confirmed before a copy of its state was passed \
                 over may be lost"
            );
        }
        if !incidents.is_empty() || last_batch {
            events.alert(Event::store_incidents(&incidents, last_batch));
        }
        let folder = self.lock();
        info!("the store: {}", folder.space_line());
        if let sources::Read::Unknown(why) = &folder.sources {
            let holds_files = folder.view().is_ok_and(|view| {
                view.store_tree()
                    .ok()
                    .flatten()
                    .is_some_and(|tree| tree.files().is_ok_and(|files| !files.is_empty()))
            });
            if holds_files {
                error!(
                    "the store: no record of its source file counts ({why}): no file it holds \
                     is compared with its .fmp12, or imported again"
                );
            }
        }
    }

    /// The file clients open as `name`, read from `source`, which is never
    /// written, by the rules of docs/server-storage.md 11, "Moving to the
    /// store engine": served as the store holds it, or imported first.
    ///
    /// The source is read whole for its digest ([`digest`]) between two
    /// looks at its [`Stamp`]. The store's file is served when its source
    /// is known and its digest is the one recorded, the stamp still; when a
    /// change reached its tree since the import, or its source is unknown,
    /// it is served whatever the source holds, with a [`Notice`]. A file the
    /// store does not hold, or holds with a known source, no change since,
    /// and other bytes, is imported ([`Folder::import`]), and then read whole
    /// once more: the import is published only when that digest is the
    /// first and the stamp is still the one taken first. So every byte the
    /// import used was read between two whole readings that found the same
    /// bytes; unless a byte was changed and changed back between them while
    /// the stamp stayed the same, the tree is the tree of the bytes the file
    /// held whole at one moment
    /// ([#853](https://github.com/OpenMaker-Dev/openmaker/issues/853)). A
    /// source that moved when what is
    /// served depends on it is refused ([`StoreError::SourceChanged`]).
    pub fn hold<R: IoRead + Seek + Stamped>(
        &self,
        name: &str,
        mut source: R,
    ) -> Result<Held, StoreError> {
        let mut folder = self.lock();
        folder.usable()?;
        let changed = || {
            warn!(
                "the store: {name:?} changed while it was read (its bytes, or its stamp: a chmod \
                 or a new link moves it too); not hosted at this start"
            );
            StoreError::SourceChanged
        };
        // The first whole reading, between two looks at the stamp.
        let before = source.stamp()?;
        let len = before.as_ref().map(|stamp| stamp.len);
        let first = digest(&mut source, len)?;
        // A source that does not end where its stamp says moved too.
        let still = source.stamp()? == before && first.is_some();
        let mut replacing = None;
        if let Some((id, stamp)) = folder.file_named(name)? {
            match folder.source(id, stamp)? {
                Some(recorded) => {
                    let untouched = recorded.entry == Some(stamp);
                    let same = first == Some(recorded.digest);
                    match (untouched, still, same) {
                        (_, true, true) => return folder.held(id, false, None),
                        (true, true, false) => replacing = Some(id),
                        (true, false, _) => return Err(changed()),
                        (false, true, false) => {
                            return folder.held(id, false, Some(Notice::ChangedAfterImport))
                        }
                        (false, false, _) => {
                            return folder.held(id, false, Some(Notice::NotCompared))
                        }
                    }
                }
                None => return folder.held(id, false, Some(Notice::SourceUnknown)),
            }
        }
        let first = match first {
            Some(first) if still => first,
            _ => return Err(changed()),
        };
        // The second whole reading, after the import: the same bytes, the
        // stamp as it was first.
        let unchanged = |source: &mut R| -> Result<bool, StoreError> {
            Ok(digest(source, len)? == Some(first) && source.stamp()? == before)
        };
        source.seek(SeekFrom::Start(0))?;
        let id = folder.import(name, &mut source, first, replacing, unchanged)?;
        let held = folder.held(id, true, None)?;
        info!(
            "the store: {name:?} imported as file {id}{}, {} bytes",
            match replacing {
                Some(old) => format!(", in place of file {old}"),
                None => String::new(),
            },
            first.len
        );
        Ok(held)
    }

    /// At a clean stop: the store compacted ([`Folder::compact`]), so that
    /// the next start replays nothing, and the log and the page file hold
    /// only what the two kept checkpoints need (docs/server-storage.md 11,
    /// "Checkpoints"). A store that stopped takes none.
    pub fn close(&self) {
        self.compact_at_stop();
    }

    /// [`Self::close`], returning what its compaction did (nothing when it
    /// failed).
    pub(crate) fn compact_at_stop(&self) -> Compacted {
        let mut folder = self.lock();
        match folder.compact() {
            Ok(done) => {
                if done.checkpoints > 0 || done.freed > 0 {
                    info!(
                        "the store: at the stop, {} checkpoint(s) of entry {}: {} log segment(s) \
                         retired and {} pages freed; {}",
                        done.checkpoints,
                        done.entry,
                        done.retired,
                        done.freed,
                        folder.space_line()
                    )
                }
                done
            }
            Err(e) => {
                let why = match StoreError::not_compacted(e) {
                    StoreError::NotCompacted { why, .. } => why,
                    other => other.to_string(),
                };
                error!(
                    "the store: the checkpoint at the stop failed ({why}): the next start replays \
                     the log from the checkpoint before it"
                );
                Compacted::default()
            }
        }
    }

    /// The entries the open replayed.
    pub fn replayed(&self) -> u64 {
        self.opened.replayed
    }

    /// The files the store holds, by name, each with its id: for tests.
    #[cfg(test)]
    pub(crate) fn files(&self) -> Vec<(String, u64)> {
        let folder = self.lock();
        let view = folder.store.view().unwrap();
        let tree = view.store_tree().unwrap().unwrap();
        tree.names()
            .unwrap()
            .into_iter()
            .map(|(name, id)| (String::from_utf8(name).unwrap(), id))
            .collect()
    }

    /// The store's view now, for tests.
    #[cfg(test)]
    pub(crate) fn view(&self) -> View {
        self.lock().store.view().unwrap()
    }

    /// The source file's records as the folder holds them, for tests.
    #[cfg(test)]
    pub(crate) fn sources(&self) -> sources::Read {
        self.lock().sources.clone()
    }

    /// The folder, its imports in batches of `batch`: for tests of imports
    /// in several parts, and the test view's copies (`engine::copies`).
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn with_batch(self, batch: Batch) -> StoreFolder {
        self.lock().batch = batch;
        self
    }

    /// The folder, an import's parts flushed past `bytes`: for tests of
    /// imports cut with parts durable.
    #[cfg(test)]
    pub(crate) fn with_flush_parts(self, bytes: usize) -> StoreFolder {
        self.lock().flush_parts = bytes;
        self
    }

    /// Store `edits` to file `id` as one change, flushed: for tests of a
    /// file a change reached, which nothing else makes until the store
    /// engine takes writes.
    #[cfg(test)]
    pub(crate) fn change(&self, id: u64, edits: Vec<Edit>) {
        let mut folder = self.lock();
        let change = Payload::Change(Change {
            edits,
            ..Change::default()
        });
        folder.append(id, &change).unwrap();
        folder.flush().unwrap();
    }

    /// The store's space, for tests.
    #[cfg(test)]
    pub(crate) fn space(&self) -> om_store::pagefile::Space {
        self.lock().store.space()
    }

    /// The entries of the checkpoints the store keeps, newest first, for
    /// tests; asserted to be different entries ([`Folder::compact`]).
    #[cfg(test)]
    pub(crate) fn kept_apart(&self) -> Vec<u64> {
        let folder = self.lock();
        let kept = folder.store.checkpoints();
        assert!(folder.checkpoints_apart(), "{kept:?}");
        kept.iter().map(|kept| kept.entry.index).collect()
    }

    /// The log's segments in use, for tests.
    #[cfg(test)]
    pub(crate) fn segments(&self) -> om_store::state::Segments {
        self.lock().store.log_segments()
    }

    /// A checkpoint and as much reclaiming as the page file can do, for
    /// tests of the space a discard gives back: of an entry of its own (a
    /// `mark`, which changes nothing a file holds), as the store takes no
    /// second checkpoint of the newest one's entry.
    #[cfg(test)]
    pub(crate) fn checkpoint_and_reclaim(&self) {
        let mut folder = self.lock();
        let mark = om_store::entry::Mark {
            purpose: om_store::entry::Purpose::Comparison,
            name: b"checkpoint".to_vec(),
        };
        folder.append(0, &Payload::Mark(mark)).unwrap();
        folder.flush().unwrap();
        folder.store.checkpoint(None).unwrap();
        folder.store.reclaim(usize::MAX).unwrap();
    }
}

impl Folder {
    /// What the store's files hold, for the log: the page file's pages, how
    /// many are free and how many wait for a checkpoint to be, and the log's
    /// segments.
    fn space_line(&self) -> String {
        let space = self.store.space();
        let segments = self.store.log_segments().count;
        let size = self.config.log.segment_size;
        format!(
            "the page file holds {} pages, {} of them free and {} to be freed; the log {} \
             segment(s) of {} MiB, {} MiB on disk",
            space.end.saturating_sub(1),
            space.free,
            space.dying,
            segments,
            size >> 20,
            (segments * size) >> 20
        )
    }

    /// Take the newest of the store's two kept checkpoints to the published
    /// entry, and let go of what the two no longer need (docs/server-storage.md
    /// 11, "Checkpoints"), at a clean stop and at an open that discarded a
    /// group a stop left open: one checkpoint, of the published entry, when
    /// the newest kept one is older, so that the next open replays nothing
    /// of what was published before it. Never a second: the older kept
    /// checkpoint stays at an earlier entry, with the log from it, so that
    /// an open that finds the newest one's meta stream or a tree's root
    /// page damaged falls back to it and replays (server-storage-format.md
    /// 4.7), and the two never name the same pages for what was written
    /// since the older. The log keeps every segment from the one holding the
    /// entry after the older kept checkpoint (server-storage-format.md
    /// 3.10): after a compaction, what was published since the checkpoint
    /// before it (the last compaction's, or an import's). The pages waiting
    /// to die are settled first; the checkpoint frees what it lets go among
    /// the 4,096 of them it examines, and passes after it free the rest: a
    /// later checkpoint takes free pages for what it writes and grows the
    /// page file when they fall short, without reclaiming first (review of
    /// #1872, round 3, P3-1: a 99 MB file imported again at every start
    /// grew the page file to 809.6 MB without them). Nothing when the store
    /// has stopped or holds entries not yet published. A checkpoint that
    /// fails stops the store.
    fn compact(&mut self) -> Result<Compacted, StoreError> {
        let mut done = Compacted::default();
        if self.store.stopped().is_some() || self.store.unpublished() > 0 {
            return Ok(done);
        }
        let entry = self.store.published().index;
        done.entry = entry;
        // Settled before the checkpoint, so that its map records settled
        // what these passes settle: a page settled after a map on disk
        // recorded it unsettled keeps its bytes until every checkpoint on
        // disk is one taken after it (server-storage-format.md 4.5,
        // "Holds"), which, settled only after this compaction's checkpoint,
        // is two compactions later, and a stop that takes no checkpoint
        // after it leaves a later compaction to settle it again.
        done.freed = self.settle_dying()?;
        if self.newest_checkpoint() < entry {
            let taken = match self.store.checkpoint(None) {
                Ok(taken) => taken,
                Err(e) => return Err(self.not_checkpointed(e)),
            };
            done.checkpoints = 1;
            done.retired = taken.retired;
            // What the checkpoint lets go: the checkpoint it replaced was
            // the last kept one to reach those pages. Its own freeing
            // examines at most 4,096 dying pages; the passes free the rest
            // now, where the next checkpoint would grow the page file for
            // what it writes rather than reclaim them (review of #1872,
            // round 3, P3-1).
            done.freed += taken.freed + self.settle_dying()?;
        }
        debug_assert!(
            self.checkpoints_apart(),
            "two kept checkpoints at one entry: {:?}",
            self.store.checkpoints()
        );
        Ok(done)
    }

    /// At an open that takes no checkpoint: the pages waiting to die that no
    /// kept checkpoint reaches freed ([`Folder::settle_dying`]), nothing
    /// written. Nothing when the store has stopped.
    fn free_unreached(&mut self) -> Result<Compacted, StoreError> {
        let mut done = Compacted::default();
        if self.store.stopped().is_none() {
            done.freed = self.settle_dying()?;
        }
        Ok(done)
    }

    /// Passes over the pages waiting to die ([`Store::reclaim`], every one
    /// of them), each freeing those no kept version reaches and nothing
    /// holds, and reading those whose birth, or what they refer to, is not
    /// known yet. A dropped tree is learned a level at a time: a page read
    /// is taken down into what it refers to, which waits for the next pass.
    /// Passes until one learns nothing (it read nothing, or only pages that
    /// failed to read), after which another would free nothing more, and
    /// at most [`SETTLE_PASSES`]. Returns the pages freed.
    fn settle_dying(&mut self) -> Result<u64, StoreError> {
        let mut freed = 0;
        for _ in 0..SETTLE_PASSES {
            if self.store.space().dying == 0 {
                break;
            }
            let reclaimed = self
                .store
                .reclaim(usize::MAX)
                .map_err(|e| StoreError::Store(e.to_string()))?;
            freed += reclaimed.freed;
            if reclaimed.read <= reclaimed.faults.len() as u64 {
                break;
            }
        }
        Ok(freed)
    }

    /// Refused once the store has stopped.
    fn usable(&self) -> Result<(), StoreError> {
        match self.store.stopped() {
            Some(why) => Err(StoreError::Stopped(why.to_owned())),
            None => Ok(()),
        }
    }

    fn view(&self) -> Result<View, StoreError> {
        self.store.view().map_err(|e| self.failed(e))
    }

    /// A write's error as the hold returns it: a full disk, the store's
    /// stop, or its refusal.
    fn failed(&self, e: WriteError) -> StoreError {
        let stopped = self.store.stopped();
        match e {
            WriteError::Full(_) | WriteError::Log(LogError::NoSpace(_)) => StoreError::DiskFull {
                why: e.to_string(),
                stopped: stopped.is_some(),
            },
            WriteError::NoSpace(why) => StoreError::DiskFull { why, stopped: true },
            e => match stopped {
                Some(why) => StoreError::Stopped(why.to_owned()),
                None => StoreError::Store(e.to_string()),
            },
        }
    }

    /// A checkpoint's failure as the hold returns it: a full disk, the
    /// store's stop, or its refusal.
    fn not_checkpointed(&self, e: CheckpointFailed) -> StoreError {
        let stopped = self.store.stopped();
        match e {
            CheckpointFailed::NoSpace(why) => StoreError::DiskFull {
                why,
                stopped: stopped.is_some(),
            },
            e => match stopped {
                Some(why) => StoreError::Stopped(why.to_owned()),
                None => StoreError::Store(format!("a checkpoint was refused: {e}")),
            },
        }
    }

    /// The file the store holds under `name`: its id, and the entry that
    /// last changed its tree.
    fn file_named(&self, name: &str) -> Result<Option<(u64, u64)>, StoreError> {
        let view = self.view()?;
        let store_error = |e: &dyn std::fmt::Display| StoreError::Store(e.to_string());
        let Some(tree) = view.store_tree().map_err(|e| store_error(&e))? else {
            return Ok(None);
        };
        let Some(id) = tree
            .file_named(name.as_bytes())
            .map_err(|e| store_error(&e))?
        else {
            return Ok(None);
        };
        let file = view
            .file_tree(id)
            .map_err(|e| store_error(&e))?
            .ok_or_else(|| StoreError::Store(format!("file {id} has no tree")))?;
        Ok(Some((id, file.last_entry())))
    }

    /// The source file's record of file `id`, whose tree was last changed
    /// by entry `stamp`: one written before its import's publication was
    /// known to be durable is completed now, before the file is served,
    /// with `stamp` (nothing reaches a file's tree before the server serves
    /// it). `None` when no record counts.
    fn source(&mut self, id: u64, stamp: u64) -> Result<Option<Source>, StoreError> {
        let Some(mut source) = self.sources.get(id) else {
            return Ok(None);
        };
        if source.entry.is_none() {
            source.entry = Some(stamp);
            self.record(id, source)?;
            info!("the store: the record of file {id}'s source completed");
        }
        Ok(Some(source))
    }

    /// Write the source file with file `id`'s record `source`, and without
    /// the records of files the store no longer holds.
    fn record(&mut self, id: u64, source: Source) -> Result<(), StoreError> {
        let view = self.view()?;
        let mut records = match &self.sources {
            sources::Read::Known(records) => records.clone(),
            sources::Read::Unknown(_) => BTreeMap::new(),
        };
        records.insert(id, source);
        let held: std::collections::BTreeSet<u64> = view
            .store_tree()
            .map_err(|e| StoreError::Store(e.to_string()))?
            .map(|tree| tree.files())
            .transpose()
            .map_err(|e| StoreError::Store(e.to_string()))?
            .unwrap_or_default()
            .into_iter()
            .map(|(file, _)| file)
            .collect();
        records.retain(|file, _| *file == id || held.contains(file));
        #[cfg(test)]
        if FAIL_SOURCES.with(|fail| match fail.get() {
            Some(1) => fail.replace(None).is_some(),
            Some(n) => fail.replace(Some(n - 1)).is_none(),
            None => false,
        }) {
            return Err(StoreError::Sources(
                "a test's failure of the source file".into(),
            ));
        }
        sources::write(&*self.fs, &self.store.server(), &records)
            .map_err(|e| StoreError::Sources(e.to_string()))?;
        self.sources = sources::Read::Known(records);
        Ok(())
    }

    /// File `id` as the store's view now holds it.
    fn held(&self, id: u64, imported: bool, notice: Option<Notice>) -> Result<Held, StoreError> {
        let view = self.view()?;
        let store_error = |e: &dyn std::fmt::Display| StoreError::Store(e.to_string());
        let row = view
            .store_tree()
            .map_err(|e| store_error(&e))?
            .and_then(|tree| tree.file(id).transpose())
            .transpose()
            .map_err(|e| store_error(&e))?
            .ok_or_else(|| StoreError::Store(format!("file {id} has no row")))?;
        let changed = view
            .file_tree(id)
            .map_err(|e| store_error(&e))?
            .ok_or_else(|| StoreError::Store(format!("file {id} has no tree")))?
            .last_entry();
        Ok(Held {
            view,
            id,
            page_zero: row.page0,
            imported,
            changed,
            notice,
        })
    }

    /// Append `payload` as an entry of file `file`: when the log calls its
    /// open batch full, after a flush; when the pages waiting for a
    /// checkpoint are past their budget, after a flush and a checkpoint.
    fn append(&mut self, file: u64, payload: &Payload) -> Result<(), StoreError> {
        let (mut flushed, mut checkpointed) = (false, false);
        loop {
            #[cfg(test)]
            BEFORE_APPEND.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() {
                    hook(&mut self.store, payload, flushed || checkpointed);
                }
            });
            match self.store.append(file, payload) {
                Ok(_) => return Ok(()),
                Err(WriteError::Log(LogError::BatchFull)) if !flushed => {
                    self.flush()?;
                    flushed = true;
                }
                Err(WriteError::CheckpointNeeded(_)) if !checkpointed => {
                    self.flush()?;
                    self.checkpoint()?;
                    checkpointed = true;
                }
                Err(e) => return Err(self.failed(e)),
            }
        }
    }

    /// Flush what was appended: durable, then published.
    fn flush(&mut self) -> Result<(), StoreError> {
        if self.store.unpublished() == 0 {
            return Ok(());
        }
        match self.store.flush() {
            Ok(_) => Ok(()),
            Err(e) => Err(self.failed(e)),
        }
    }

    /// A checkpoint of the published entry, for an import: when an append
    /// finds the pages waiting for one past their budget (after a flush),
    /// and after its publication past half of it ([`Folder::settle`]).
    /// Those pages are written by entries published since the newest kept
    /// checkpoint, so it is of a later entry, and the two kept checkpoints
    /// stay apart ([`Folder::compact`]; review of #1872, round 3, P3-1: a
    /// guard for a checkpoint at the newest kept one's entry was never
    /// reached). As before the compaction's, the pages waiting to die are
    /// settled before it, so that its map records settled the copy the
    /// import's publication replaced: settled only after an import's
    /// checkpoint, that copy was held one checkpoint longer
    /// (server-storage-format.md 4.5, "Holds"), and a file imported again at
    /// every start that checkpointed at its publication grew the page file
    /// a copy more (round 3).
    fn checkpoint(&mut self) -> Result<(), StoreError> {
        self.settle_dying()?;
        match self.store.checkpoint(None) {
            Ok(_) => {
                debug_assert!(
                    self.checkpoints_apart(),
                    "two kept checkpoints at one entry: {:?}",
                    self.store.checkpoints()
                );
            }
            Err(e) => return Err(self.not_checkpointed(e)),
        }
        Ok(())
    }

    /// The entry of the newest checkpoint the store keeps.
    fn newest_checkpoint(&self) -> u64 {
        let kept = self.store.checkpoints();
        kept.iter().map(|kept| kept.entry.index).max().unwrap_or(0)
    }

    /// Whether the store's two kept checkpoints are at different entries,
    /// or it keeps one alone (its creation's).
    pub(crate) fn checkpoints_apart(&self) -> bool {
        match &self.store.checkpoints()[..] {
            [first, second, ..] => first.entry.index != second.entry.index,
            _ => true,
        }
    }

    /// After a flush: a checkpoint when the pages waiting for one pass half
    /// the budget (docs/server-storage.md 11, "Checkpoints").
    fn settle(&mut self) -> Result<(), StoreError> {
        if self.store.space().dirty > self.config.pages.dirty_budget / 2 {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Import `source` as the file clients open as `name`, in place of file
    /// `replacing` when given: a group that makes a new file, its parts the
    /// walk's batches, then, when `unchanged` finds the source as it was
    /// read first (`first`), the source file's record, and the publication,
    /// which removes the file it replaces in the same entry
    /// ([`REPLACES`]), flushed. What fails before that flush discards the
    /// group. Returns the new file's id.
    fn import<R: IoRead + Seek>(
        &mut self,
        name: &str,
        source: &mut R,
        first: Digest,
        replacing: Option<u64>,
        unchanged: impl Fn(&mut R) -> Result<bool, StoreError>,
    ) -> Result<u64, StoreError> {
        // The group's id, and the file's, is its opening entry's index.
        let id = self.store.next_index();
        self.append(id, &Payload::Group(GroupEvent::NewFile))?;
        let made = (|| {
            let mut waiting = 0;
            // Why a part was not appended, as the store said it: the walk
            // stops on it and it is returned as it is, a full disk as a
            // full disk, never as the file's fault.
            let mut unappended = None;
            let walked = paged::import_parts(
                io::BufReader::with_capacity(64 << 10, &mut *source),
                self.batch,
                |edits: Vec<Edit>| {
                    waiting += edits.iter().map(edit_bytes).sum::<usize>();
                    let part = Payload::Change(Change {
                        group: Some(Group {
                            id,
                            step: Step::Part,
                        }),
                        edits,
                        ..Change::default()
                    });
                    let appended = self.append(id, &part).and_then(|()| {
                        if waiting >= self.flush_parts {
                            waiting = 0;
                            self.flush()
                        } else {
                            Ok(())
                        }
                    });
                    appended.map_err(|e| {
                        let why = e.to_string();
                        unappended = Some(e);
                        ImportError::Log(why)
                    })
                },
            );
            // A source that changed while it was read is reported as such,
            // whatever the walk made of the bytes it got.
            let walked = match walked {
                Ok(walked) => walked,
                Err(e) => {
                    return Err(match unchanged(source) {
                        Ok(true) => unappended.unwrap_or(StoreError::Import(e)),
                        Ok(false) => StoreError::SourceChanged,
                        Err(read) => read,
                    })
                }
            };
            if !unchanged(source)? {
                return Err(StoreError::SourceChanged);
            }
            // The record first: an id the store never publishes counts for
            // nothing.
            self.record(
                id,
                Source {
                    digest: first,
                    entry: None,
                },
            )?;
            // A replacement is the publication itself: one entry that
            // removes the file the name names and gives the name to the new
            // one, so that no boundary of the log (a segment's end, a full
            // batch, a checkpoint's flush) can fall between the two (review
            // of #1872, round 5, finding 1).
            self.append(
                id,
                &Payload::Group(GroupEvent::Publish {
                    id,
                    name: name.as_bytes().to_vec(),
                    flags: match replacing {
                        Some(_) => REPLACES,
                        None => 0,
                    },
                    page0: walked.page_zero,
                }),
            )?;
            // The publication is appended: a full disk at its flush leaves
            // it unsettled, and is never said as "nothing of the file was
            // published". The log's batch can be whole on the disk though
            // the store's update after it failed, and the next open keeps a
            // whole batch, so the next start then holds the file (review
            // of #1872, round 5: the narrow review's P2-1).
            self.flush().map_err(|e| match e {
                StoreError::DiskFull { why, stopped } => {
                    StoreError::PublicationUnsettled { why, stopped }
                }
                e => e,
            })
        })();
        if let Err(error) = made {
            if matches!(error, StoreError::SourceChanged) {
                warn!(
                    "the store: {name:?} changed while it was read (its bytes, or its stamp: a \
                     chmod or a new link moves it too); not hosted at this start"
                );
            }
            self.discard(id);
            return Err(error);
        }
        // The record's entry, now that the publication is durable; when it
        // cannot be written, the next hold writes it before the file is
        // served, and this one fails.
        let (_, stamp) = self
            .file_named(name)?
            .ok_or_else(|| StoreError::Store(format!("file {id} is not published")))?;
        self.record(
            id,
            Source {
                digest: first,
                entry: Some(stamp),
            },
        )?;
        // The file is published: a full disk at the checkpoint after it is
        // said as such, never as a refusal before the publication (review
        // of #1872, round 5, note).
        self.settle().map_err(|e| match e {
            StoreError::DiskFull { why, stopped } => {
                StoreError::ImportedUncheckpointed { why, stopped }
            }
            e => e,
        })?;
        Ok(id)
    }

    /// Discard group `id`, flushed: its tree's pages go back. A store that
    /// stopped, or a discard that fails, leaves it to the next open's
    /// `empty` entry.
    fn discard(&mut self, id: u64) {
        if self.store.stopped().is_some() {
            return;
        }
        let discarded = self
            .append(0, &Payload::Group(GroupEvent::Discard { id }))
            .and_then(|()| self.flush());
        if let Err(e) = discarded {
            warn!("the store: the import's group {id} is left to the next start to discard: {e}");
        }
    }
}

/// The bytes of an edit's path and node.
fn edit_bytes(edit: &Edit) -> usize {
    match edit {
        Edit::Put { path, node } => path.iter().map(Vec::len).sum::<usize>() + node.value().len(),
        Edit::Delete { path } => path.iter().map(Vec::len).sum(),
    }
}

/// A source file's length and SHA-256.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Digest {
    pub(crate) len: u64,
    pub(crate) sha256: [u8; 32],
}

/// The length and SHA-256 of what `source` holds, read whole from its
/// start with one buffer: no further than `len` when its [`Stamp`] gave a
/// length, and then the source must end there. `None` when it does not (it
/// grew, or shrank, since the stamp): a source that changed. A source
/// without a stamp is read to its end.
fn digest<R: IoRead + Seek>(source: &mut R, len: Option<u64>) -> io::Result<Option<Digest>> {
    source.seek(SeekFrom::Start(0))?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0; 1 << 16];
    let mut read = 0u64;
    loop {
        let want = match len {
            Some(len) => usize::try_from(len - read).map_or(buffer.len(), |n| n.min(buffer.len())),
            None => buffer.len(),
        };
        if want == 0 {
            break;
        }
        let n = match source.read(&mut buffer[..want]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        context.update(&buffer[..n]);
        read += n as u64;
    }
    if let Some(len) = len {
        let mut past = [0; 1];
        let more = loop {
            match source.read(&mut past) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        };
        if read != len || more != 0 {
            return Ok(None);
        }
    }
    let mut sha256 = [0; 32];
    sha256.copy_from_slice(context.finish().as_ref());
    Ok(Some(Digest { len: read, sha256 }))
}

/// What tells a source's contents changed without reading them: its
/// length, modification and change times and inode. The change time moves
/// with a write through the file and cannot be set back by the writer, and
/// moves too with a change of the file's metadata alone (a chmod, a new
/// link, a rename), which refuses a file whose bytes did not change. It is
/// not a complete witness: a write through a shared memory mapping of the
/// file can change a byte with neither time moving (docs/server-storage.md
/// 11, the limit of [`StoreFolder::hold`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub(crate) len: u64,
    modified: Option<std::time::SystemTime>,
    changed: (i64, i64),
    inode: u64,
}

/// A source whose [`Stamp`] can be read: a file. One without (a test's
/// bytes in memory) answers none, which never changes.
pub trait Stamped {
    fn stamp(&self) -> io::Result<Option<Stamp>>;
}

impl Stamped for std::fs::File {
    fn stamp(&self) -> io::Result<Option<Stamp>> {
        let metadata = self.metadata()?;
        #[cfg(unix)]
        let (changed, inode) = {
            use std::os::unix::fs::MetadataExt;
            ((metadata.ctime(), metadata.ctime_nsec()), metadata.ino())
        };
        #[cfg(not(unix))]
        let (changed, inode) = ((0, 0), 0);
        Ok(Some(Stamp {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            changed,
            inode,
        }))
    }
}

impl<T> Stamped for io::Cursor<T> {
    fn stamp(&self) -> io::Result<Option<Stamp>> {
        Ok(None)
    }
}

/// Make the store folder `dir` if it is missing: that one folder, its
/// parent existing (`check_store_folder`), for the server's user only on
/// Unix, and the parent flushed so that its new entry is durable.
fn make_store_folder(dir: &std::path::Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    };
    #[cfg(not(unix))]
    let created = std::fs::create_dir(dir);
    let refused =
        |e: io::Error| StoreError::Misplaced(format!("--store-dir {}: {e}", dir.display()));
    match created {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(refused(e)),
    }
    #[cfg(unix)]
    if let Some(parent) = dir.parent() {
        std::fs::File::open(parent)
            .and_then(|parent| parent.sync_all())
            .map_err(refused)?;
    }
    Ok(())
}

/// The status of the directory at `dir`, opened without following a link
/// and checked to be one only the server's own user can reach
/// ([`StoreFolder::open_dir`]).
#[cfg(unix)]
fn private_folder(dir: &std::path::Path) -> Result<rustix::fs::Stat, StoreError> {
    use rustix::fs::{Mode, OFlags};
    let refused =
        |why: String| StoreError::NotPrivate(format!("--store-dir {}: {why}", dir.display()));
    let fd = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| match e {
        rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP => {
            refused("not a folder (a link, or a file): give it a new or empty folder".into())
        }
        e => refused(e.to_string()),
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(|e| refused(e.to_string()))?;
    let mode = stat.st_mode & 0o777;
    if mode & 0o077 != 0 {
        return Err(StoreError::NotPrivate(format!(
            "--store-dir {} can be reached by its group or others (mode {mode:03o}); the store \
             holds whole databases: run `chmod 700 {}`, or give a new folder, which the server \
             makes for its own user only",
            dir.display(),
            dir.display()
        )));
    }
    let user = rustix::process::geteuid().as_raw();
    if stat.st_uid != user {
        return Err(StoreError::NotPrivate(format!(
            "--store-dir {} belongs to another user (uid {}): give a folder of the server's own \
             user (uid {user})",
            dir.display(),
            stat.st_uid
        )));
    }
    Ok(stat)
}

/// Make sure the store folder `fs` gives is this server's before anything
/// is written in it: an empty folder is given the [`MARKER`] file (and a
/// marker a stop cut short, alone in the folder, is written again); a
/// folder with the marker goes on; any other folder is refused, untouched,
/// with what it holds. A marker of another content is refused too: of the
/// earlier format as [`StoreError::EarlierFormat`].
pub(crate) fn claim(fs: &dyn Fs) -> Result<(), StoreError> {
    match claimed(fs)? {
        true => Ok(()),
        false => write_marker(fs, &[FORMAT_MARK, b"\n"].concat()),
    }
}

/// Whether the store folder `fs` gives is this server's ([`claim`]),
/// reading only: `true` when it holds the marker, `false` when it is to be
/// given one (empty, or a marker a stop cut short alone in it), and a
/// refusal for any other folder.
fn claimed(fs: &dyn Fs) -> Result<bool, StoreError> {
    let marker = [FORMAT_MARK, b"\n"].concat();
    let names = fs.list("")?;
    let unread = |error| StoreError::Unread {
        part: "marker file",
        file: MARKER,
        error: Box::new(error),
        opened: false,
        folder: None,
    };
    let found = match names.iter().any(|name| name == MARKER) {
        true => {
            let file = fs
                .open(MARKER, om_store::sys::FileOptions::PLAIN)
                .map_err(unread)?;
            let mut bytes = vec![0; MAX_MARKER];
            let n = file.read_at(0, &mut bytes).map_err(unread)?;
            bytes.truncate(n);
            Some(bytes)
        }
        false => None,
    };
    match found {
        Some(bytes) if bytes == marker => Ok(true),
        Some(bytes) if names.len() == 1 && marker.starts_with(&bytes) => Ok(false),
        None if names.is_empty() => Ok(false),
        Some(bytes) if bytes == [EARLIER_MARK, b"\n"].concat() => {
            Err(StoreError::EarlierFormat { folder: None })
        }
        Some(bytes) => Err(StoreError::Foreign(format!(
            "a {MARKER} of another format ({:?})",
            String::from_utf8_lossy(bytes.split(|b| *b == b'\n').next().unwrap_or_default())
        ))),
        None => {
            let shown: Vec<&str> = names.iter().take(5).map(String::as_str).collect();
            let more = match names.len().saturating_sub(shown.len()) {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            Err(StoreError::Foreign(format!(
                "{}{more} and no {MARKER}",
                shown.join(", ")
            )))
        }
    }
}

/// Write the marker file, durable before anything else is written.
fn write_marker(fs: &dyn Fs, marker: &[u8]) -> Result<(), StoreError> {
    let file = match fs.create(MARKER, om_store::sys::FileOptions::SYNC) {
        Ok(file) => file,
        // Written meanwhile by another start, or cut short by a stop.
        Err(e) if e.kind() == om_store::sys::ErrorKind::AlreadyExists => {
            fs.open(MARKER, om_store::sys::FileOptions::SYNC)?
        }
        Err(e) => return Err(e.into()),
    };
    file.write_at(0, marker)?;
    file.flush()?;
    drop(file);
    fs.flush_folder("")?;
    info!("the store: a new store folder, marked with {MARKER}");
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
