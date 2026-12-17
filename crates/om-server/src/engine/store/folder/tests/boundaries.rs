//! The folder's sequences against the log's boundaries (review of #1872,
//! round 5, finding 1). Every sequence of the folder's that takes more
//! than one durable step to mean one thing: a hold that imports a name, one
//! that replaces the store's file, one whose source changes after its parts
//! (its group discarded), an open after a start killed during an import
//! (its `empty` entry, its start's, its compaction), an open after a clean
//! stop (its start's entry), and a clean stop. Each append of a sequence
//! in turn is made the first that does not fit the current log segment,
//! the first that meets a full batch, and the first that needs a
//! checkpoint, where the log allows it; then the sequence is cut at each
//! disk call under each fate (kept, lost, torn), and, separately, the next
//! log segment's creation fails once for a full disk and its allocation
//! once for a write error. After each, the store is opened again, and
//! before any hold each name holds the file it held before the sequence
//! whole or the one after it whole, never neither and never a mixture; no
//! group is open, the two kept checkpoints are at different entries, each
//! file held again is the import of its source, and a clean stop leaves
//! nothing to replay.
//!
//! Earlier rounds cut these sequences at every call thousands of times and
//! never placed a segment's end between a replacement's removal of the old
//! file and its publication: an import's entries all fell into one batch
//! of one segment. Fillers (`mark` entries, which change nothing the
//! folder reads) put the end where each case needs it: in the hold's open
//! batch right before the append, or at the end of the run before an open.
//!
//! The log itself rules some places out, and the sweep says which: an
//! entry that takes the room the log keeps for ending the open groups (a
//! discard, an open's `empty` and start entries) always fits beside it, and
//! an open's two entries cannot fill a batch.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use om_store::entry::{LockEdit, Mark, Purpose, Session, SessionEvent};
use om_store::sim::{Fates, Fault, Sim, SimFs};
use om_store::sys::{File, FileOptions, FolderLock};

use super::*;

/// The second file every history holds, untouched by the sequences.
const OTHER: &str = "Other.fmp12";

/// A page budget no sequence here reaches.
const UNREACHED: u64 = 1 << 20;

/// Log segments of 32 KiB, so that fillers place a segment's end with
/// few entries.
const SEGMENT: u64 = 32 << 10;

/// The store's settings here: segments of [`SEGMENT`], the page budget
/// `budget`.
fn config(budget: u64) -> om_store::store::Config {
    let mut config = small();
    config.log.segment_size = SEGMENT;
    config.log.max_payload = 16 << 10;
    config.pages.dirty_budget = budget;
    config
}

/// An import in parts of at most 100 nodes: two parts for the files here.
const BATCH: Batch = Batch {
    nodes: 100,
    bytes: 4 << 20,
};

/// The threads each sweep runs its runs on.
const THREADS: usize = 4;

/// A sequence of the folder's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Sequence {
    /// A hold that imports a name the store does not hold.
    Import,
    /// A hold that imports the name's changed `.fmp12` in place of the
    /// store's file.
    Replacement,
    /// A replacement whose `.fmp12` changes after its parts were read: its
    /// group is discarded.
    Discard,
    /// An open after a start killed during an import, its parts durable:
    /// its `empty` entry, its start's entry, and the compaction's
    /// checkpoint.
    OpenAfterKill,
    /// An open after a clean stop: its start's entry.
    OpenAfterStop,
    /// A clean stop: the compaction's checkpoint and retirement.
    Close,
}

impl Sequence {
    /// Whether the sequence is an open's.
    fn opens(self) -> bool {
        matches!(self, Sequence::OpenAfterKill | Sequence::OpenAfterStop)
    }
}

/// Where a run puts the log's boundary before an append.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// The append is the first entry of its batch that does not fit the
    /// current segment.
    SegmentEnd,
    /// The append meets a full batch: the batch before it spans two
    /// segments, and it would need a third.
    FullBatch,
    /// The append is the first that needs a checkpoint.
    Checkpoint,
}

/// How a run is arranged.
#[derive(Clone, Copy, Debug)]
struct Arranged {
    /// The append (counted from 0 in the sequence, retries not counted)
    /// the boundary is placed before.
    target: usize,
    /// The bytes of fillers before it: in a hold's open batch, right
    /// before the append (before the hold for its first, whose id the
    /// folder takes before it appends it); for an open's sequence, flushed
    /// at the end of the run before it.
    fill: u64,
    /// Fillers that each write a page, after those bytes ([`dirty`]).
    pages: u32,
    /// The page budget of the run's open.
    budget: u64,
}

impl Arranged {
    const PLAIN: Arranged = Arranged {
        target: usize::MAX,
        fill: 0,
        pages: 0,
        budget: UNREACHED,
    };
}

/// The page-writing fillers for a checkpoint's place: more pages than any
/// sequence here leaves waiting, within a batch.
const PAGES: u32 = 4;

/// What happens to a run besides its arrangement.
#[derive(Clone, Copy, Debug)]
enum Fate {
    None,
    /// The power fails at the sequence's `n`th disk call, what was not
    /// flushed settled so.
    Cut(u64, Fates),
    /// The next log segment's creation (`Fault::NoSpace`) or allocation
    /// (`Fault::FailWrite`) fails once, from the target on.
    Arm(Fault),
}

/// The simulator's file system, which fails the next log segment's
/// creation (`Fault::NoSpace`) or allocation (`Fault::FailWrite`) once
/// when armed: the simulator's own fault, placed at that call.
struct Armed {
    sim: Sim,
    fs: SimFs,
    fault: Arc<Mutex<Option<Fault>>>,
}

impl Fs for Armed {
    fn create_root(&self) -> om_store::sys::Result<()> {
        self.fs.create_root()
    }

    fn lock(&self) -> om_store::sys::Result<FolderLock> {
        self.fs.lock()
    }

    fn owns(&self, lock: &FolderLock) -> bool {
        self.fs.owns(lock)
    }

    fn create(&self, path: &str, options: FileOptions) -> om_store::sys::Result<Box<dyn File>> {
        let fault = match path.starts_with("log/") {
            true => self.fault.lock().unwrap().take(),
            false => None,
        };
        match fault {
            Some(Fault::NoSpace) => {
                self.sim.place(self.sim.steps() + 1, Fault::NoSpace);
                self.fs.create(path, options)
            }
            Some(fault) => Ok(Box::new(ArmedFile {
                file: self.fs.create(path, options)?,
                sim: self.sim.clone(),
                fault: Mutex::new(Some(fault)),
            })),
            None => self.fs.create(path, options),
        }
    }

    fn open(&self, path: &str, options: FileOptions) -> om_store::sys::Result<Box<dyn File>> {
        self.fs.open(path, options)
    }

    fn create_folder(&self, path: &str) -> om_store::sys::Result<()> {
        self.fs.create_folder(path)
    }

    fn flush_folder(&self, path: &str) -> om_store::sys::Result<()> {
        self.fs.flush_folder(path)
    }

    fn rename(&self, from: &str, to: &str) -> om_store::sys::Result<()> {
        self.fs.rename(from, to)
    }

    fn remove(&self, path: &str) -> om_store::sys::Result<()> {
        self.fs.remove(path)
    }

    fn list(&self, path: &str) -> om_store::sys::Result<Vec<String>> {
        self.fs.list(path)
    }
}

/// A log segment made while armed: its first allocation fails.
struct ArmedFile {
    file: Box<dyn File>,
    sim: Sim,
    fault: Mutex<Option<Fault>>,
}

impl File for ArmedFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> om_store::sys::Result<usize> {
        self.file.read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> om_store::sys::Result<()> {
        self.file.write_at(offset, data)
    }

    fn flush(&self) -> om_store::sys::Result<()> {
        self.file.flush()
    }

    fn allocate(&self, size: u64) -> om_store::sys::Result<()> {
        if let Some(fault) = self.fault.lock().unwrap().take() {
            self.sim.place(self.sim.steps() + 1, fault);
        }
        self.file.allocate(size)
    }

    fn size(&self) -> om_store::sys::Result<u64> {
        self.file.size()
    }
}

/// What a run saw of one append of a hold (retries not counted).
#[derive(Clone, Copy, Debug)]
struct Seen {
    /// Its entry's index, after the fillers put before it.
    index: u64,
    /// The index of the first filler put before it (its own when none).
    fillers_from: u64,
    /// Whether it was tried again: after a full batch, or a checkpoint.
    retried: bool,
}

/// The hook's state for one run.
#[derive(Default)]
struct Probe {
    target: usize,
    fill: u64,
    pages: u32,
    /// This start's count and the other file's id, for [`dirty`].
    start: u64,
    other: u64,
    arm: Option<Fault>,
    /// Instead of the target: before the publication, the fillers
    /// appended, everything flushed and the power cut (the run before an
    /// open after a kill).
    kill: bool,
    /// The index of the first filler.
    fillers_from: Option<u64>,
    seen: Vec<Seen>,
    /// A filler the store refused.
    refused: bool,
}

/// Append `bytes` of `mark` entries to the store's open batch, as the log
/// counts them (64 bytes for an entry, 4 and a name of 1 to 1,024 for its
/// payload); fewer than one entry's 69 append none.
fn fill(store: &mut Store, mut bytes: u64) -> Result<(), WriteError> {
    const MIN: u64 = 64 + 4 + 1;
    const MAX: u64 = 64 + 4 + 1024;
    while bytes >= MIN {
        let take = if bytes <= MAX {
            bytes
        } else {
            (bytes - MIN).min(MAX)
        };
        let mark = Mark {
            purpose: Purpose::Comparison,
            name: vec![b'f'; (take - 68) as usize],
        };
        store.append(0, &Payload::Mark(mark))?;
        bytes -= take;
    }
    Ok(())
}

/// When `count` is not 0, append a `session` entry opening a session of
/// start `start`, then `count` changes of file `file` that each set a lock
/// of that session with a value of 3,900 bytes: each writes a page of the
/// store's tree that waits for a checkpoint, and none changes a file's
/// tree. The next start's own entry closes the session and its locks.
fn dirty(store: &mut Store, start: u64, file: u64, count: u32) -> Result<(), WriteError> {
    if count == 0 {
        return Ok(());
    }
    let session = Session {
        server: store.server(),
        start,
        connection: 1 << 40,
    };
    store.append(0, &Payload::Session(SessionEvent::Opened(session)))?;
    for n in 0..count {
        let lock = LockEdit::Set {
            session,
            key: n.to_be_bytes().to_vec(),
            user: b"filler".to_vec(),
            value: vec![0x5a; 3_900],
        };
        let change = om_store::entry::Change {
            locks: vec![lock],
            ..om_store::entry::Change::default()
        };
        store.append(file, &Payload::Change(change))?;
    }
    Ok(())
}

/// Run `f` with the hook installed for `probe`, `sim` and `armed`.
fn hooked<T>(
    probe: &Rc<RefCell<Probe>>,
    sim: &Sim,
    armed: &Arc<Mutex<Option<Fault>>>,
    f: impl FnOnce() -> T,
) -> T {
    let (probe, sim, armed) = (Rc::clone(probe), sim.clone(), Arc::clone(armed));
    BEFORE_APPEND.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(
            move |store: &mut Store, payload: &Payload, retry: bool| {
                let mut p = probe.borrow_mut();
                if retry {
                    if let Some(last) = p.seen.last_mut() {
                        last.retried = true;
                    }
                    return;
                }
                let fillers_from = store.next_index();
                let publication = matches!(payload, Payload::Group(GroupEvent::Publish { .. }));
                let here = match p.kill {
                    true => publication && p.fillers_from.is_none(),
                    false => p.seen.len() == p.target,
                };
                if here {
                    p.fillers_from = Some(fillers_from);
                    if fill(store, p.fill)
                        .and_then(|()| dirty(store, p.start, p.other, p.pages))
                        .is_err()
                    {
                        p.refused = true;
                    }
                    if p.kill {
                        if store.flush().is_err() {
                            p.refused = true;
                        }
                        sim.crash(Fates::KeepAll);
                    }
                    if let Some(fault) = p.arm {
                        *armed.lock().unwrap() = Some(fault);
                    }
                }
                p.seen.push(Seen {
                    index: store.next_index(),
                    fillers_from,
                    retried: false,
                });
            },
        ));
    });
    let out = f();
    BEFORE_APPEND.with(|hook| hook.borrow_mut().take());
    out
}

/// The sources: the name's first and changed `.fmp12`, the other file's,
/// and each one's import.
struct Sources {
    first: Vec<u8>,
    second: Vec<u8>,
    other: Vec<u8>,
    first_import: [u8; 32],
    second_import: [u8; 32],
    other_import: [u8; 32],
}

impl Sources {
    fn new() -> Sources {
        let first = file("store-bounds-first", 20);
        let second = file("store-bounds-second", 24);
        let other = file("store-bounds-other", 12);
        Sources {
            first_import: imported(&first),
            second_import: imported(&second),
            other_import: imported(&other),
            first,
            second,
            other,
        }
    }

    /// What the name may hold after `sequence`, cut anywhere: the file
    /// before it, or after it.
    fn allowed(&self, sequence: Sequence) -> Vec<Option<[u8; 32]>> {
        match sequence {
            Sequence::Import => vec![None, Some(self.first_import)],
            Sequence::Replacement => vec![Some(self.first_import), Some(self.second_import)],
            Sequence::OpenAfterKill => vec![None],
            Sequence::Discard | Sequence::OpenAfterStop | Sequence::Close => {
                vec![Some(self.first_import)]
            }
        }
    }

    /// The source the name is held from after the sequence, and its import.
    fn last(&self, sequence: Sequence) -> (&[u8], [u8; 32]) {
        match sequence {
            Sequence::Replacement | Sequence::Discard => (&self.second, self.second_import),
            _ => (&self.first, self.first_import),
        }
    }
}

fn open_on(fs: Arc<dyn Fs>, sim: &Sim, budget: u64) -> Result<StoreFolder, StoreError> {
    StoreFolder::open_with(fs, &sim.random(), config(budget)).map(|f| f.with_batch(BATCH))
}

/// What the device holds after a history, and the index of the first
/// filler it flushed before an open's sequence.
type Image = (Vec<(String, Option<Vec<u8>>)>, u64);

/// The histories made so far, by sequence and fill: each made once, and
/// written onto a new simulator for every run.
#[allow(clippy::type_complexity)]
static HISTORIES: Mutex<BTreeMap<(Sequence, u64, u32), Arc<Image>>> = Mutex::new(BTreeMap::new());

/// The run before the sequence, on a new simulator, ended by a restart:
/// the other file held and a clean stop; then, by sequence, the name held
/// and a clean stop (a replacement, a discard, a clean stop), a start
/// killed during the name's import, its parts durable, with `fill` bytes
/// of fillers and `pages` page-writing ones flushed after them (an open
/// after a kill), or the name imported, a stop without a checkpoint, a
/// start that replays it, the fillers flushed and a clean stop (an open
/// after a clean stop: its checkpoint the first to hold the name's file,
/// the older kept one before the import).
fn history(sequence: Sequence, sources: &Sources, fill_bytes: u64, pages: u32) -> Arc<Image> {
    let key = (sequence, fill_bytes, pages);
    if let Some(image) = HISTORIES.lock().unwrap().get(&key) {
        return Arc::clone(image);
    }
    let sim = Sim::new(41);
    let plain = |sim: &Sim| open_on(Arc::new(sim.fs()), sim, UNREACHED).unwrap();
    let folder = plain(&sim);
    folder.hold(OTHER, Cursor::new(&sources.other)).unwrap();
    folder.close();
    drop(folder);
    sim.restart();
    let mut fillers_from = 0;
    match sequence {
        Sequence::Import => {}
        Sequence::Replacement | Sequence::Discard | Sequence::Close => {
            let folder = plain(&sim);
            folder.hold(NAME, Cursor::new(&sources.first)).unwrap();
            folder.close();
            drop(folder);
            sim.restart();
        }
        Sequence::OpenAfterKill => {
            let folder = plain(&sim);
            let probe = Rc::new(RefCell::new(Probe {
                fill: fill_bytes,
                pages,
                start: folder.opened.start_count,
                other: content(&folder, OTHER).unwrap().0,
                kill: true,
                ..Probe::default()
            }));
            let armed = Arc::default();
            let held = hooked(&probe, &sim, &armed, || {
                folder.hold(NAME, Cursor::new(&sources.first))
            });
            assert!(held.is_err() && sim.halted(), "the killed import");
            fillers_from = probe.borrow().fillers_from.unwrap();
            drop(folder);
            sim.restart();
        }
        Sequence::OpenAfterStop => {
            let folder = plain(&sim);
            folder.hold(NAME, Cursor::new(&sources.first)).unwrap();
            drop(folder);
            sim.restart();
            let folder = plain(&sim);
            fillers_from = folder.lock().store.next_index();
            // In flushed batches of at most 4 KiB, so that no batch fills.
            for chunk in 0..fill_bytes.div_ceil(4096) {
                let bytes = (fill_bytes - chunk * 4096).min(4096);
                fill(&mut folder.lock().store, bytes).unwrap();
                folder.lock().flush().unwrap();
            }
            let (start, other) = (
                folder.opened.start_count,
                content(&folder, OTHER).unwrap().0,
            );
            dirty(&mut folder.lock().store, start, other, pages).unwrap();
            folder.lock().flush().unwrap();
            folder.close();
            drop(folder);
            sim.restart();
        }
    }
    let image = Arc::new((sim.image(), fillers_from));
    HISTORIES.lock().unwrap().insert(key, Arc::clone(&image));
    image
}

/// A new simulator whose device holds `image`.
fn restored(image: &Image) -> Sim {
    let sim = Sim::new(41);
    let fs = sim.fs();
    fs.create_root().unwrap();
    let mut folders = vec![String::new()];
    for (path, bytes) in &image.0 {
        match bytes {
            None => {
                fs.create_folder(path).unwrap();
                folders.push(path.clone());
            }
            Some(bytes) => {
                let file = fs.create(path, FileOptions::PLAIN).unwrap();
                file.write_at(0, bytes).unwrap();
                file.flush().unwrap();
            }
        }
    }
    for folder in folders {
        fs.flush_folder(&folder).unwrap();
    }
    sim.restart();
    sim
}

/// What a run did.
struct Ran {
    sim: Sim,
    folder: Option<StoreFolder>,
    /// The sequence's disk calls.
    steps: u64,
    seen: Vec<Seen>,
    refused: bool,
    /// The hold's or the open's error.
    error: Option<String>,
    /// An open's `empty` and start entries, the checkpoints its replay
    /// and its own entries took, and the entries of the kept checkpoints
    /// before its compaction's, newest first.
    own: (Option<u64>, u64, u64, Vec<u64>),
    /// The index of the first filler the history flushed before an open.
    fillers_from: u64,
}

/// Run `sequence` on its history, arranged and with `fate`.
fn run(sequence: Sequence, sources: &Sources, arranged: Arranged, fate: Fate) -> Ran {
    let opens = sequence.opens();
    let image = match opens {
        true => history(sequence, sources, arranged.fill, arranged.pages),
        false => history(sequence, sources, 0, 0),
    };
    let sim = restored(&image);
    let armed: Arc<Mutex<Option<Fault>>> = Arc::default();
    let fs: Arc<dyn Fs> = Arc::new(Armed {
        sim: sim.clone(),
        fs: sim.fs(),
        fault: Arc::clone(&armed),
    });
    let start = |at: u64| {
        if let Fate::Cut(n, fates) = fate {
            sim.set_crash_fates(fates);
            sim.place(at + n, Fault::Crash);
        }
    };
    let mut ran = Ran {
        sim: sim.clone(),
        folder: None,
        steps: 0,
        seen: Vec::new(),
        refused: false,
        error: None,
        own: (None, 0, 0, Vec::new()),
        fillers_from: image.1,
    };
    if opens {
        let at = sim.steps();
        start(at);
        if let Fate::Arm(fault) = fate {
            *armed.lock().unwrap() = Some(fault);
        }
        match open_on(fs, &sim, arranged.budget) {
            Ok(folder) => {
                let mut kept: Vec<u64> = folder.lock().store.checkpoints()[..]
                    .iter()
                    .map(|c| c.entry.index)
                    .collect();
                if folder.compacted.checkpoints > 0 {
                    kept.remove(0);
                }
                ran.own = (
                    folder.opened.discarded.map(|p| p.index),
                    folder.opened.started.index,
                    folder.opened.replay_checkpoints,
                    kept,
                );
                ran.folder = Some(folder);
            }
            Err(e) => ran.error = Some(e.to_string()),
        }
        ran.steps = sim.steps() - at;
        return ran;
    }
    let folder = open_on(fs, &sim, arranged.budget).unwrap();
    if sequence == Sequence::Close {
        let at = sim.steps();
        start(at);
        folder.close();
        ran.steps = sim.steps() - at;
        ran.folder = Some(folder);
        return ran;
    }
    // Fillers before the first append go before the hold: the folder takes
    // the group's id, its first entry's index, before it appends it.
    let (start_count, other) = (
        folder.opened.start_count,
        content(&folder, OTHER).unwrap().0,
    );
    let first = (arranged.target == 0).then(|| {
        let mut held = folder.lock();
        let from = held.store.next_index();
        ran.refused |= fill(&mut held.store, arranged.fill)
            .and_then(|()| dirty(&mut held.store, start_count, other, arranged.pages))
            .is_err();
        if let Fate::Arm(fault) = fate {
            *armed.lock().unwrap() = Some(fault);
        }
        from
    });
    let at = sim.steps();
    start(at);
    let probe = Rc::new(RefCell::new(Probe {
        target: if first.is_some() {
            usize::MAX
        } else {
            arranged.target
        },
        fill: arranged.fill,
        pages: arranged.pages,
        start: start_count,
        other,
        arm: match fate {
            Fate::Arm(fault) => Some(fault),
            _ => None,
        },
        ..Probe::default()
    }));
    let held = hooked(&probe, &sim, &armed, || match sequence {
        Sequence::Import => folder.hold(NAME, Cursor::new(&sources.first)),
        Sequence::Replacement => folder.hold(NAME, Cursor::new(&sources.second)),
        _ => folder.hold(
            NAME,
            Changes {
                bytes: sources.second.clone(),
                at: 2 * sources.second.len() as u64,
                change: Some(Box::new(|bytes: &mut Vec<u8>| bytes[4096 + 100] ^= 0xff)),
                stamp_moves: false,
                moved: false,
                read: 0,
                pos: 0,
            },
        ),
    });
    ran.steps = sim.steps() - at;
    let probe = probe.borrow();
    if !ran.refused && !probe.refused && matches!(fate, Fate::None) {
        let expected = match sequence {
            Sequence::Discard => matches!(held, Err(StoreError::SourceChanged)),
            _ => held.is_ok(),
        };
        assert!(
            expected,
            "{sequence:?}, {arranged:?}: the hold ended otherwise: {:?}",
            held.err()
        );
    }
    ran.error = held.err().map(|e| e.to_string());
    ran.seen = probe.seen.clone();
    if let (Some(from), Some(seen)) = (first, ran.seen.first_mut()) {
        seen.fillers_from = from;
    }
    ran.refused |= probe.refused;
    ran.folder = Some(folder);
    ran
}

/// The first index of each log segment the store lists, from its header.
fn segment_starts(sim: &Sim, folder: &StoreFolder) -> Vec<u64> {
    let segments = folder.segments();
    (segments.first..segments.first + segments.count)
        .filter_map(|n| sim.visible(&format!("log/{n:016x}")))
        .filter(|bytes| bytes.len() >= 56 && bytes[..7] == *b"OMLOGSG")
        .map(|bytes| u64::from_le_bytes(bytes[48..56].try_into().unwrap()))
        .collect()
}

/// Where an arrangement put the boundary, against where it was wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probed {
    TooLittle,
    Exact,
    TooMuch,
}

/// A run without faults, judged against `place` at `arranged.target`.
fn probe(sequence: Sequence, sources: &Sources, arranged: Arranged, place: Place) -> Probed {
    let ran = run(sequence, sources, arranged, Fate::None);
    if sequence.opens() {
        let Some(folder) = &ran.folder else {
            return Probed::TooMuch;
        };
        let (empty, started, checkpoints, kept) = &ran.own;
        let wanted = match (sequence, arranged.target) {
            (Sequence::OpenAfterKill, 0) => empty.unwrap(),
            _ => *started,
        };
        return match place {
            Place::SegmentEnd => {
                let starts = segment_starts(&ran.sim, folder);
                if starts.contains(&wanted) {
                    Probed::Exact
                } else if starts
                    .iter()
                    .any(|&s| (ran.fillers_from..wanted).contains(&s))
                {
                    // A filler, or the open's `empty` entry, began a
                    // segment: the fillers did not end where they were to.
                    Probed::TooMuch
                } else {
                    Probed::TooLittle
                }
            }
            // The append that needs a checkpoint has it taken at the entry
            // before it; the open's first checkpoint, and only one.
            Place::Checkpoint => match checkpoints {
                0 => Probed::TooLittle,
                1 if kept.first() == Some(&(wanted - 1)) => Probed::Exact,
                _ => Probed::TooMuch,
            },
            Place::FullBatch => Probed::TooLittle,
        };
    }
    if ran.refused {
        return Probed::TooMuch;
    }
    let Some(seen) = ran.seen.get(arranged.target) else {
        return Probed::TooLittle;
    };
    match place {
        Place::SegmentEnd => {
            let starts = segment_starts(&ran.sim, ran.folder.as_ref().unwrap());
            if starts.contains(&seen.index) {
                Probed::Exact
            } else if starts
                .iter()
                .any(|&s| (seen.fillers_from..seen.index).contains(&s))
            {
                Probed::TooMuch
            } else {
                Probed::TooLittle
            }
        }
        _ if ran.seen[..arranged.target].iter().any(|s| s.retried) => Probed::TooMuch,
        _ if seen.retried => Probed::Exact,
        _ => Probed::TooLittle,
    }
}

/// The arrangement that puts `place` before append `target` of
/// `sequence`, when the log allows one.
fn arrange(sequence: Sequence, sources: &Sources, target: usize, place: Place) -> Option<Arranged> {
    let at = |fill, budget| Arranged {
        target,
        fill,
        pages: 0,
        budget,
    };
    match place {
        Place::FullBatch if sequence.opens() => None,
        // Page-writing fillers before the append, and the budget they
        // reach: a smaller budget is met earlier.
        Place::Checkpoint => {
            let (mut low, mut high) = (1, 64);
            while low <= high {
                let mid = (low + high) / 2;
                let arranged = Arranged {
                    pages: PAGES,
                    ..at(0, mid)
                };
                match probe(sequence, sources, arranged, place) {
                    Probed::Exact => return Some(arranged),
                    Probed::TooMuch => low = mid + 1,
                    Probed::TooLittle => high = mid - 1,
                }
            }
            None
        }
        // More fill moves the boundary earlier: the least fill that is not
        // too little.
        Place::SegmentEnd | Place::FullBatch => {
            let (mut low, mut high) = (0, if place == Place::FullBatch { 3 } else { 1 } * SEGMENT);
            if probe(sequence, sources, at(high, UNREACHED), place) == Probed::TooLittle {
                return None;
            }
            while low < high {
                let mid = (low + high) / 2;
                match probe(sequence, sources, at(mid, UNREACHED), place) {
                    Probed::TooLittle => low = mid + 1,
                    _ => high = mid,
                }
            }
            let a = at(low, UNREACHED);
            (probe(sequence, sources, a, place) == Probed::Exact).then_some(a)
        }
    }
}

/// The checks after a run: the store opened again and, before any hold,
/// each name as `sources` allows; no group open; the kept checkpoints at
/// different entries; each file held again equal to its source's import;
/// a clean stop, and a start that replays nothing.
fn check(sequence: Sequence, sources: &Sources, ran: Ran) -> Result<(), String> {
    let Ran { sim, folder, .. } = ran;
    if let Some(folder) = &folder {
        if !folder.lock().checkpoints_apart() {
            return Err(format!(
                "two kept checkpoints at one entry after the run: {:?}",
                folder.lock().store.checkpoints()
            ));
        }
    }
    drop(folder);
    sim.restart();
    let folder = open_on(Arc::new(sim.fs()), &sim, UNREACHED)
        .map_err(|e| format!("the open after it failed: {e}"))?;
    let name = content(&folder, NAME).map(|(_, digest)| digest);
    if !sources.allowed(sequence).contains(&name) {
        let said = match name {
            None => "nothing",
            Some(d) if d == sources.first_import => "the first file",
            Some(d) if d == sources.second_import => "the second file",
            Some(_) => "a mixture",
        };
        return Err(format!("the name holds {said} before any hold"));
    }
    if content(&folder, OTHER).map(|(_, d)| d) != Some(sources.other_import) {
        return Err("the other name does not hold its file".into());
    }
    if open_groups(&folder) != 0 {
        return Err("a group is open".into());
    }
    if !folder.lock().checkpoints_apart() {
        return Err("two kept checkpoints at one entry after the open".into());
    }
    let (source, expected) = sources.last(sequence);
    folder
        .hold(NAME, Cursor::new(source))
        .map_err(|e| format!("held again: {e}"))?;
    folder
        .hold(OTHER, Cursor::new(&sources.other))
        .map_err(|e| format!("the other held again: {e}"))?;
    if content(&folder, NAME).map(|(_, d)| d) != Some(expected) {
        return Err("the name held again is not its source's import".into());
    }
    folder.close();
    drop(folder);
    sim.restart();
    let folder = open_on(Arc::new(sim.fs()), &sim, UNREACHED)
        .map_err(|e| format!("the start after the clean stop failed: {e}"))?;
    if folder.replayed() != 0 {
        return Err(format!(
            "the start after the clean stop replayed {}",
            folder.replayed()
        ));
    }
    if content(&folder, NAME).map(|(_, d)| d) != Some(expected)
        || content(&folder, OTHER).map(|(_, d)| d) != Some(sources.other_import)
    {
        return Err("a file changed across the clean stop".into());
    }
    Ok(())
}

/// `f` of each of `items`, on [`THREADS`] threads, in order.
fn on_threads<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else {
                    break;
                };
                let r = f(item);
                out.lock().unwrap().push((i, r));
            });
        }
    });
    let mut out = out.into_inner().unwrap();
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, r)| r).collect()
}

/// Every append of `sequence` in turn before each boundary, cut at every
/// disk call under each fate, and the next segment's creation and
/// allocation failed once (module docs). Panics with every run that
/// failed its checks.
fn sweep(sequence: Sequence) {
    let sources = Sources::new();
    let appends = match sequence {
        Sequence::Close => 0,
        Sequence::OpenAfterKill => 2,
        Sequence::OpenAfterStop => 1,
        _ => run(sequence, &sources, Arranged::PLAIN, Fate::None)
            .seen
            .len(),
    };
    let mut places = Vec::new();
    for target in 0..appends {
        for place in [Place::SegmentEnd, Place::FullBatch, Place::Checkpoint] {
            places.push((target, place));
        }
    }
    let arrangements = on_threads(&places, |&(target, place)| {
        (
            format!("{place:?} before append {target}"),
            arrange(sequence, &sources, target, place),
        )
    });
    let mut cases: Vec<(String, Arranged)> = Vec::new();
    let mut unarranged = Vec::new();
    for (what, arranged) in arrangements {
        match arranged {
            Some(arranged) => cases.push((what, arranged)),
            None => unarranged.push(what),
        }
    }
    if sequence == Sequence::Close {
        cases.push(("no boundary".into(), Arranged::PLAIN));
    }
    let mut runs: Vec<(usize, Fate)> = Vec::new();
    for (i, (_, arranged)) in cases.iter().enumerate() {
        let steps = run(sequence, &sources, *arranged, Fate::None).steps;
        for fates in [Fates::KeepAll, Fates::LoseAll, Fates::Drawn] {
            runs.extend((1..=steps).map(|n| (i, Fate::Cut(n, fates))));
        }
        if sequence != Sequence::Close {
            runs.extend([
                (i, Fate::Arm(Fault::NoSpace)),
                (i, Fate::Arm(Fault::FailWrite)),
            ]);
        }
    }
    let results = on_threads(&runs, |&(i, fate)| {
        let (what, arranged) = &cases[i];
        let ran = run(sequence, &sources, *arranged, fate);
        if let Fate::Arm(fault) = fate {
            if !ran.sim.fired().contains_key(&fault) {
                return None;
            }
        }
        let error = ran.error.clone();
        Some(
            check(sequence, &sources, ran)
                .map_err(|why| format!("{what}, {fate:?} (the run: {error:?}): {why}")),
        )
    });
    let ran = results.iter().flatten().count();
    let failed: Vec<&String> = results
        .iter()
        .flatten()
        .filter_map(|r| r.as_ref().err())
        .collect();
    eprintln!(
        "{sequence:?}: {} arrangements, {ran} runs; not arranged: {unarranged:?}",
        cases.len()
    );
    for (what, arranged) in &cases {
        eprintln!("  {what}: {arranged:?}");
    }
    assert!(
        failed.is_empty(),
        "{sequence:?}: {} of {ran} runs failed:\n{}",
        failed.len(),
        failed
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn an_import_cut_at_every_boundary_leaves_the_name_empty_or_whole() {
    sweep(Sequence::Import);
}

#[test]
fn a_replacement_cut_at_every_boundary_leaves_the_old_file_or_the_new() {
    sweep(Sequence::Replacement);
}

#[test]
fn a_discarded_replacement_cut_at_every_boundary_leaves_the_old_file() {
    sweep(Sequence::Discard);
}

#[test]
fn an_open_after_a_kill_cut_at_every_boundary_leaves_each_name_whole() {
    sweep(Sequence::OpenAfterKill);
}

#[test]
fn an_open_after_a_clean_stop_cut_at_every_boundary_leaves_each_name_whole() {
    sweep(Sequence::OpenAfterStop);
}

#[test]
fn a_clean_stop_cut_at_every_call_leaves_each_name_whole() {
    sweep(Sequence::Close);
}

/// The review's schedule (#1872, round 5, finding 2): a file imported and
/// published without a checkpoint of its own, a stop without one, a start
/// that replays it, fillers, and a clean stop, whose checkpoint is the
/// first to hold the file; the older kept one is from before the import.
/// The next start's own entry needs the log's next segment, whose
/// creation fails once for a full disk. `ac19b0da2` took a checkpoint at
/// the newest one's entry, which replaced the older one, and went on:
/// both kept checkpoints named the file's root page, and that page damaged
/// refused the store. Now no checkpoint is taken: the start fails for the
/// room it lacked, in the words of a start that cannot go on for room,
/// the kept checkpoints where they were; the next start goes on, and with
/// the file's root page damaged falls back to the older one and replays
/// the import. The same with the next segment's allocation failing with a
/// write error, which the open never checkpointed for.
#[test]
fn a_start_without_room_for_its_entry_keeps_the_fallback() {
    use om_store::apply::TreeId;
    let sources = Sources::new();
    let arranged = arrange(Sequence::OpenAfterStop, &sources, 0, Place::SegmentEnd).unwrap();
    for fault in [Fault::NoSpace, Fault::FailWrite] {
        let ran = run(
            Sequence::OpenAfterStop,
            &sources,
            arranged,
            Fate::Arm(fault),
        );
        assert!(ran.sim.fired().contains_key(&fault), "{fault:?}");
        let said = match &ran.folder {
            None => ran.error.clone().unwrap(),
            Some(folder) => panic!(
                "{fault:?}: the start went on, kept {:?}",
                folder.lock().store.checkpoints()
            ),
        };
        let words = match fault {
            Fault::NoSpace => [
                "the disk has no room to open it",
                "make room on that disk and start the server again",
            ],
            _ => [
                "the disk failed, or the server was stopped, while it opened",
                "start the server again",
            ],
        };
        for word in words {
            assert!(said.contains(word), "{fault:?}: {said}");
        }
        let Ran { sim, .. } = ran;
        sim.restart();
        let folder = open_on(Arc::new(sim.fs()), &sim, UNREACHED).unwrap();
        let kept = folder.kept_apart();
        assert_eq!(folder.replayed(), 0, "{fault:?}");
        assert_eq!(
            kept[0], folder.opened.recovered.index,
            "{fault:?}: {kept:?}"
        );
        let (id, _) = content(&folder, NAME).unwrap();
        let root = folder.view().root(TreeId::File(id)).unwrap();
        drop(folder);
        sim.restart();
        let page = root.page * om_store::page::PAGE_SIZE as u64;
        sim.damage(om_store::pagefile::FILE, page + 100, 8).unwrap();
        let folder = open_on(Arc::new(sim.fs()), &sim, UNREACHED)
            .unwrap_or_else(|e| panic!("{fault:?}: the root damaged, kept {kept:?}: {e}"));
        assert_eq!(folder.opened.checkpoint.entry.index, kept[1], "{fault:?}");
        assert!(folder.opened.replayed > 0 && !folder.opened.incidents.is_empty());
        assert_eq!(
            content(&folder, NAME).map(|(_, d)| d),
            Some(sources.first_import),
            "{fault:?}"
        );
    }
}
