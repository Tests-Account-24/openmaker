//! The store on the simulated disk (`docs/server-storage.md` section 12),
//! against the reference model ([`crate::model`]).
//!
//! The seeded test drives one store with entries of every kind, several
//! appended before a flush, views taken and held across writes and
//! checkpoints, checkpoints, restore points kept, read and dropped, the
//! log's retirement, stops, power losses and the faults the disk injects
//! (crashes, failed writes and flushes, a full disk, failed reads, damage,
//! writeback). The two "accept the loss" calls are made where the faults
//! lead there. After every open, flush, view and restore point read:
//!
//! - every published version equals the model at its entry (check 1), and
//!   a held view still reads what it read;
//! - no entry answered as stored is lost (check 2), and no restore point
//!   whose keep returned, unless an incident recorded since names it
//!   (incidents an open reports, or the run acknowledged): what the store
//!   gave up by itself (the page file's damage, the last batch after a
//!   passed-over copy of `state`) or the administrator did (a read that
//!   keeps failing, an accepted loss, an unreadable end); every incident an
//!   open reported is reported by every later open until acknowledged, and
//!   every file the store set aside is named by one;
//! - no view ever showed an entry that was not durable (check 4): after
//!   every open, the durable entry is at or after every view taken;
//! - a restore point reads as the model at its entry (check 9);
//! - the store opens from every state the faults leave, or says why, and
//!   only where the disk did damage (check 11); a read that returns data
//!   returns the model's, and a page that does not check is an error
//!   (check 12).
//!
//! `OM_STORE_SCALE=<n>` runs `n` times as many seeds; `OM_STORE_SEED=<s>`
//! runs seed `s` alone.

use std::collections::BTreeMap;

use super::*;
use crate::apply::{FileRow, LockRow, ServerRow, SessionRow};
use crate::entry::{
    Change, FileEvent, Group, GroupEvent, GroupPath, Kind, LockEdit, Mark, Members, Op,
    Purpose as MarkPurpose, Session, Step,
};
use crate::model::{Model, Path};
use crate::sim::{self, Fates, Fault, Rates, Rng, Sim};
use crate::tree::{Edit, Node};

/// Small pieces, so that the schedules cross segments, fill the dirty
/// budget and grow the page file.
const CONFIG: Config = Config {
    log: log::Config {
        segment_size: 64 << 10,
        max_payload: 48 << 10,
    },
    pages: pagefile::Config {
        cache_bytes: 1 << 20,
        dirty_budget: 24,
        reserve: 32,
        growth: 32,
    },
};

/// The seeds of a schedule: `default` of them, scaled.
fn seeds(default: u64) -> Vec<u64> {
    let read = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    if let Some(seed) = read("OM_STORE_SEED") {
        return vec![seed];
    }
    (0..default.saturating_mul(read("OM_STORE_SCALE").unwrap_or(1))).collect()
}

/// The simulated disk, with one place that fails every read until the next
/// open of the store succeeds: a sector gone bad, which the simulator's
/// read faults (one read each) do not make. Directed tests can also have
/// the folder's lock lost after so many more checks of it, and every write
/// fail under a path. The cluster simulator gives a member one for a start
/// (`consensus::tests`).
#[derive(Clone)]
pub(crate) struct Flaky {
    inner: sim::SimFs,
    pub(crate) bad: Arc<std::sync::Mutex<Option<(String, u64)>>>,
    lock_checks_left: Arc<std::sync::Mutex<Option<u64>>>,
    /// Writes under a path fail, with this kind, once so many more of them
    /// succeeded.
    fail_writes: Arc<std::sync::Mutex<Option<(String, u64, ErrorKind)>>>,
    /// Another process makes a store in the folder just before the lock
    /// is taken for the so manyth time from now.
    create_at_lock: Arc<std::sync::Mutex<Option<(u64, sim::SimRandom)>>>,
    /// The calls made, in order: each change when it is asked for, each
    /// flush once it returned, and each open of the incident journal.
    ops: Ops,
    /// Writes under a path fail once `ops` holds an open of the incident
    /// journal: an act that fails after its record.
    fail_after_journal: Arc<std::sync::Mutex<Option<String>>>,
}

/// What [`Flaky`] saw: the call, its path, and for a write to the journal
/// the kind of the record it begins.
type Ops = Arc<std::sync::Mutex<Vec<(&'static str, String, Option<u16>)>>>;

struct FlakyFile {
    inner: Box<dyn sys::File>,
    path: String,
    bad: Arc<std::sync::Mutex<Option<(String, u64)>>>,
    fail_writes: Arc<std::sync::Mutex<Option<(String, u64, ErrorKind)>>>,
    ops: Ops,
    fail_after_journal: Arc<std::sync::Mutex<Option<String>>>,
}

impl Flaky {
    fn op(&self, op: &'static str, path: &str) {
        self.ops.lock().unwrap().push((op, path.to_owned(), None));
    }
}

impl FlakyFile {
    fn op(&self, op: &'static str) {
        self.ops.lock().unwrap().push((op, self.path.clone(), None));
    }
}

impl sys::Fs for Flaky {
    fn create_root(&self) -> sys::Result<()> {
        self.inner.create_root()
    }
    fn lock(&self) -> sys::Result<sys::FolderLock> {
        let other = {
            let mut at = self.create_at_lock.lock().unwrap();
            match at.as_mut() {
                Some((0, _)) => at.take().map(|(_, random)| random),
                Some((n, _)) => {
                    *n -= 1;
                    None
                }
                None => None,
            }
        };
        if let Some(random) = other {
            let fs: Arc<dyn Fs> = Arc::new(self.inner.clone());
            drop(Store::create(fs, &random, CONFIG).expect("the other process's creation"));
        }
        self.inner.lock()
    }
    fn owns(&self, lock: &sys::FolderLock) -> bool {
        let mut left = self.lock_checks_left.lock().unwrap();
        match left.as_mut() {
            Some(0) => return false,
            Some(n) => *n -= 1,
            None => {}
        }
        self.inner.owns(lock)
    }
    fn create(&self, path: &str, options: sys::FileOptions) -> sys::Result<Box<dyn sys::File>> {
        self.op("create", path);
        let inner = self.inner.create(path, options)?;
        Ok(self.wrap(path, inner))
    }
    fn open(&self, path: &str, options: sys::FileOptions) -> sys::Result<Box<dyn sys::File>> {
        if path == incident::FILE {
            self.op("open", path);
        }
        let inner = self.inner.open(path, options)?;
        Ok(self.wrap(path, inner))
    }
    fn create_folder(&self, path: &str) -> sys::Result<()> {
        self.op("create", path);
        self.inner.create_folder(path)
    }
    fn flush_folder(&self, path: &str) -> sys::Result<()> {
        self.inner.flush_folder(path)?;
        self.op("flush_folder", path);
        Ok(())
    }
    fn rename(&self, from: &str, to: &str) -> sys::Result<()> {
        self.op("remove", from);
        self.op("create", to);
        self.inner.rename(from, to)
    }
    fn remove(&self, path: &str) -> sys::Result<()> {
        self.op("remove", path);
        self.inner.remove(path)
    }
    fn list(&self, path: &str) -> sys::Result<Vec<String>> {
        self.inner.list(path)
    }
}

impl Flaky {
    pub(crate) fn new(sim: &Sim) -> Flaky {
        Flaky {
            inner: sim.fs(),
            bad: Arc::new(std::sync::Mutex::new(None)),
            lock_checks_left: Arc::new(std::sync::Mutex::new(None)),
            fail_writes: Arc::new(std::sync::Mutex::new(None)),
            create_at_lock: Arc::new(std::sync::Mutex::new(None)),
            ops: Ops::default(),
            fail_after_journal: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn wrap(&self, path: &str, inner: Box<dyn sys::File>) -> Box<dyn sys::File> {
        Box::new(FlakyFile {
            inner,
            path: path.to_owned(),
            bad: self.bad.clone(),
            fail_writes: self.fail_writes.clone(),
            ops: self.ops.clone(),
            fail_after_journal: self.fail_after_journal.clone(),
        })
    }
}

impl sys::File for FlakyFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> sys::Result<usize> {
        let end = offset + buf.len() as u64;
        let bad = self
            .bad
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(p, at)| *p == self.path && (offset..end).contains(at));
        if bad {
            return Err(sys::Error::new(ErrorKind::Read, sys::Op::Read, &self.path));
        }
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> sys::Result<()> {
        let fail = match self.fail_writes.lock().unwrap().as_mut() {
            Some((prefix, left, kind)) if self.path.starts_with(prefix.as_str()) => {
                let fail = (*left == 0).then_some(*kind);
                *left = left.saturating_sub(1);
                fail
            }
            _ => None,
        };
        if let Some(kind) = fail {
            return Err(sys::Error::new(kind, sys::Op::Write, &self.path));
        }
        let after_journal = self
            .fail_after_journal
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|prefix| self.path.starts_with(prefix.as_str()))
            && self
                .ops
                .lock()
                .unwrap()
                .iter()
                .any(|(op, path, _)| *op == "open" && path == incident::FILE);
        if after_journal {
            return Err(sys::Error::new(
                ErrorKind::Write,
                sys::Op::Write,
                &self.path,
            ));
        }
        let kind = [incident::FILE, incident::NEW_FILE]
            .contains(&self.path.as_str())
            .then(|| incident::kind_of(data))
            .flatten();
        self.ops
            .lock()
            .unwrap()
            .push(("write", self.path.clone(), kind));
        self.inner.write_at(offset, data)
    }
    fn flush(&self) -> sys::Result<()> {
        self.inner.flush()?;
        self.op("flush");
        Ok(())
    }
    fn allocate(&self, size: u64) -> sys::Result<()> {
        self.op("write");
        self.inner.allocate(size)
    }
    fn size(&self) -> sys::Result<u64> {
        self.inner.size()
    }
}

/// An entry as appended, for the model.
#[derive(Clone, Debug)]
struct Built {
    index: u64,
    term: u64,
    kind: u16,
    file: u64,
    payload: Vec<u8>,
    hash: Hash,
    /// The session it opened and those it closed, by the model, once it
    /// was applied to it.
    effects: Option<(Option<Session>, Vec<Session>)>,
}

impl Built {
    fn new(prev: &Position, term: u64, file: u64, payload: &Payload) -> Built {
        let bytes = payload.encode().expect("the generator stays within bounds");
        let index = prev.index + 1;
        let kind = payload.kind().code();
        let hash = entry_hash(&prev.hash, index, term, kind, file, &bytes);
        Built {
            index,
            term,
            kind,
            file,
            payload: bytes,
            hash,
            effects: None,
        }
    }

    fn entry(&self) -> Entry<'_> {
        Entry {
            index: self.index,
            term: self.term,
            kind: self.kind,
            file: self.file,
            payload: &self.payload,
            hash: self.hash,
        }
    }
}

/// Servers other than the store's, whose sessions entries open and close.
const SERVERS: [ServerId; 2] = [[1; 16], [2; 16]];

/// Entries of every kind, valid for the model they are drawn from.
struct Gen {
    rng: Rng,
    names: u64,
}

impl Gen {
    fn next(&mut self, model: &Model, next_index: u64) -> (u64, Payload) {
        let roll = self.rng.below(100);
        if model.files.is_empty() || (model.files.len() < 4 && roll < 6) {
            return self.added(next_index);
        }
        // Groups: opened now and then, and while one is open, a part, a
        // close or a discard a third of the time.
        if roll >= 97 || (!model.groups.is_empty() && self.rng.below(3) == 0) {
            if let Some(drawn) = self.group(model, next_index) {
                return drawn;
            }
        }
        let ids: Vec<u64> = model.files.keys().copied().collect();
        let file = ids[self.rng.below(ids.len() as u64) as usize];
        match roll {
            6..=59 => (file, Payload::Change(self.change(model, file))),
            60..=74 => (0, Payload::Session(self.session(model))),
            75..=78 => {
                self.names += 1;
                let name = format!("renamed {}", self.names).into_bytes();
                (file, Payload::File(FileEvent::Renamed { name }))
            }
            79..=81 if ids.len() > 1 => (file, Payload::File(FileEvent::Removed)),
            82..=86 => {
                let n = 1 + self.rng.below(20) as usize;
                let mut name = vec![0u8; n];
                self.rng.fill(&mut name);
                let on = if self.rng.below(2) == 0 { 0 } else { file };
                (
                    on,
                    Payload::Mark(Mark {
                        purpose: MarkPurpose::RestorePoint,
                        name,
                    }),
                )
            }
            87..=90 => (0, Payload::Empty),
            91..=93 => (0, Payload::Members(Members::FormatVersion(1))),
            _ => (file, Payload::Change(self.change(model, file))),
        }
    }

    /// A group's entry (`docs/server-storage.md` section 6.9), of either
    /// kind, up to six open: a staged group's opening part declaring one or
    /// two paths under `[e0, k]` and `[e1, k]` that no open group declared,
    /// or a new file's opening; a part (a staged part now and then larger
    /// than a staging chunk); a close or a publication; a discard. Now and
    /// then an entry that is refused (`refused`).
    fn group(&mut self, model: &Model, next_index: u64) -> Option<(u64, Payload)> {
        let ids: Vec<u64> = model.files.keys().copied().collect();
        let roll = self.rng.below(20);
        if roll >= 18 {
            if let Some(drawn) = self.refused(model, next_index) {
                return Some(drawn);
            }
        }
        if model.groups.is_empty() || (roll < 8 && model.groups.len() < 6) {
            if self.rng.below(3) == 0 {
                return Some((next_index, Payload::Group(GroupEvent::NewFile)));
            }
            let taken: Vec<&GroupPath> = model.groups.values().flat_map(|g| &g.paths).collect();
            let file = ids[self.rng.below(ids.len() as u64) as usize];
            let k = (0..6u8).find(|&k| {
                !taken
                    .iter()
                    .any(|p| p.file == file && p.path == [vec![0xe0], vec![k]])
            })?;
            let mut paths = vec![GroupPath {
                file,
                path: vec![vec![0xe0], vec![k]],
            }];
            if self.rng.below(3) == 0 {
                let other = ids[self.rng.below(ids.len() as u64) as usize];
                if !taken
                    .iter()
                    .any(|p| p.file == other && p.path == [vec![0xe1], vec![k]])
                {
                    paths.push(GroupPath {
                        file: other,
                        path: vec![vec![0xe1], vec![k]],
                    });
                }
            }
            let edits = self.group_edits(&paths[0].path);
            return Some((
                file,
                Payload::Change(Change {
                    group: Some(Group {
                        id: next_index,
                        step: Step::Open(paths),
                    }),
                    edits,
                    ..Change::default()
                }),
            ));
        }
        let open: Vec<(&u64, &crate::model::Group)> = model.groups.iter().collect();
        let (&id, group) = open[self.rng.below(open.len() as u64) as usize];
        let part = |id: u64, edits: Vec<Edit>| {
            Payload::Change(Change {
                group: Some(Group {
                    id,
                    step: Step::Part,
                }),
                edits,
                ..Change::default()
            })
        };
        if group.making.is_some() {
            return Some(match roll % 10 {
                0..=5 => {
                    let base = vec![vec![0xd0], vec![self.rng.below(4) as u8]];
                    (id, part(id, self.group_edits(&base)))
                }
                6..=8 => {
                    self.names += 1;
                    let mut page0 = vec![0u8; self.rng.below(64) as usize];
                    self.rng.fill(&mut page0);
                    let publish = GroupEvent::Publish {
                        id,
                        name: format!("made {}", self.names).into_bytes(),
                        flags: self.rng.below(2) as u32,
                        page0,
                    };
                    (id, Payload::Group(publish))
                }
                _ => (0, Payload::Group(GroupEvent::Discard { id })),
            });
        }
        let declared = &group.paths[self.rng.below(group.paths.len() as u64) as usize];
        Some(match roll % 10 {
            0..=5 => (declared.file, part(id, self.group_edits(&declared.path))),
            6..=8 => {
                let mut close = self.change(model, declared.file);
                close.edits.clear();
                close.locks.clear();
                close.group = Some(Group {
                    id,
                    step: Step::Close,
                });
                (declared.file, Payload::Change(close))
            }
            _ => (0, Payload::Group(GroupEvent::Discard { id })),
        })
    }

    /// An entry the open groups make the store refuse, as the model does:
    /// a change at, above or below a staged group's declared path, a part
    /// outside its group's paths, an overlapping open, a staged close or a
    /// change for a file a group is still making, a publication under a
    /// name taken, or the removal of a file with declared paths.
    fn refused(&mut self, model: &Model, next_index: u64) -> Option<(u64, Payload)> {
        let open: Vec<(&u64, &crate::model::Group)> = model.groups.iter().collect();
        let (&id, group) = *open.get(self.rng.below(open.len().max(1) as u64) as usize)?;
        if group.making.is_some() {
            return Some(match self.rng.below(3) {
                0 => {
                    let mut change = Change {
                        edits: vec![Edit::leaf(vec![vec![0xd1]], vec![1])],
                        ..Change::default()
                    };
                    if self.rng.below(2) == 0 {
                        change.group = Some(Group {
                            id,
                            step: Step::Close,
                        });
                        change.edits.clear();
                    }
                    (id, Payload::Change(change))
                }
                1 => {
                    let name = model.files.values().next()?.name.clone();
                    let publish = GroupEvent::Publish {
                        id,
                        name,
                        flags: 0,
                        page0: Vec::new(),
                    };
                    (id, Payload::Group(publish))
                }
                _ => (
                    id,
                    Payload::File(FileEvent::Renamed {
                        name: b"x".to_vec(),
                    }),
                ),
            });
        }
        let declared = &group.paths[self.rng.below(group.paths.len() as u64) as usize];
        let at = match self.rng.below(3) {
            0 => declared.path.clone(),
            1 => declared.path[..1].to_vec(),
            _ => {
                let mut below = declared.path.clone();
                below.push(vec![self.rng.below(8) as u8]);
                below
            }
        };
        Some(match self.rng.below(4) {
            0 => {
                let edit = if self.rng.below(2) == 0 {
                    Edit::delete(at)
                } else {
                    Edit::leaf(at, vec![7; 10])
                };
                let change = Change {
                    edits: vec![edit],
                    ..Change::default()
                };
                (declared.file, Payload::Change(change))
            }
            1 => {
                let mut outside = declared.path.clone();
                outside[0] = vec![0xe2];
                let change = Change {
                    group: Some(Group {
                        id,
                        step: Step::Part,
                    }),
                    edits: vec![Edit::leaf(outside, vec![1])],
                    ..Change::default()
                };
                (declared.file, Payload::Change(change))
            }
            2 => {
                let change = Change {
                    group: Some(Group {
                        id: next_index,
                        step: Step::Open(vec![GroupPath {
                            file: declared.file,
                            path: at,
                        }]),
                    }),
                    ..Change::default()
                };
                (declared.file, Payload::Change(change))
            }
            _ => (declared.file, Payload::File(FileEvent::Removed)),
        })
    }

    /// Edits under `base`: puts of small values or, now and then, of
    /// values in overflow pages, a delete, and now and then a batch of
    /// values larger than a staging chunk (16,344 bytes) together.
    fn group_edits(&mut self, base: &Path) -> Vec<Edit> {
        let mut edits = Vec::new();
        if self.rng.below(8) == 0 {
            for i in 0..4 + self.rng.below(2) {
                let mut path = base.clone();
                path.push(vec![0x80 | i as u8]);
                let mut value = vec![0u8; 4300 + self.rng.below(200) as usize];
                self.rng.fill(&mut value);
                edits.push(Edit::leaf(path, value));
            }
            return edits;
        }
        for _ in 0..1 + self.rng.below(2) {
            let mut path = base.clone();
            path.push(vec![self.rng.below(8) as u8]);
            if self.rng.below(5) == 0 {
                edits.push(Edit::delete(path));
                continue;
            }
            let value = if self.rng.below(6) == 0 {
                self.bytes(4500)
            } else {
                self.bytes(60)
            };
            edits.push(Edit::leaf(path, value));
        }
        edits
    }

    fn added(&mut self, next_index: u64) -> (u64, Payload) {
        self.names += 1;
        let mut page0 = vec![0u8; self.rng.below(64) as usize];
        self.rng.fill(&mut page0);
        (
            next_index,
            Payload::File(FileEvent::Added {
                name: format!("file {}", self.names).into_bytes(),
                flags: self.rng.below(2) as u32,
                page0,
            }),
        )
    }

    fn bytes(&mut self, max: u64) -> Vec<u8> {
        let mut out = vec![0u8; self.rng.below(max + 1) as usize];
        self.rng.fill(&mut out);
        out
    }

    fn session(&mut self, model: &Model) -> SessionEvent {
        let server = SERVERS[self.rng.below(2) as usize];
        match (model.servers.get(&server), self.rng.below(10)) {
            (None, _) | (Some(_), 0) => SessionEvent::Started {
                server,
                count: model.servers.get(&server).map_or(1, |r| r.0 + 1),
            },
            (Some(&(start, highest)), 1..=6) => SessionEvent::Opened(Session {
                server,
                start,
                connection: highest + 1,
            }),
            _ => {
                let open: Vec<Session> = model.sessions.keys().copied().collect();
                match open.len() {
                    0 => SessionEvent::Closed(Session {
                        server,
                        start: 9,
                        connection: 9,
                    }),
                    n => SessionEvent::Closed(open[self.rng.below(n as u64) as usize]),
                }
            }
        }
    }

    fn change(&mut self, model: &Model, file: u64) -> Change {
        let mut change = Change::default();
        let open: Vec<(Session, u64)> = model.sessions.iter().map(|(s, (q, _))| (*s, *q)).collect();
        if !open.is_empty() && self.rng.below(10) < 6 {
            let (session, seq) = open[self.rng.below(open.len() as u64) as usize];
            change.op = Some(Op {
                session,
                seq: seq + 1,
            });
            change.reply = self.bytes(40);
        }
        for _ in 0..self.rng.below(3) {
            change.notices.push(self.bytes(30));
        }
        if !open.is_empty() && self.rng.below(3) == 0 {
            let held: Vec<(Session, Vec<u8>, Vec<u8>)> = model
                .locks
                .keys()
                .filter(|l| l.file == file)
                .map(|l| (l.session, l.key.clone(), l.user.clone()))
                .collect();
            let session = open[self.rng.below(open.len() as u64) as usize].0;
            if !held.is_empty() && self.rng.below(3) == 0 {
                let (session, key, user) = held[self.rng.below(held.len() as u64) as usize].clone();
                change.locks.push(LockEdit::Remove { session, key, user });
            } else {
                change.locks.push(LockEdit::Set {
                    session,
                    key: vec![self.rng.below(8) as u8],
                    user: vec![b'u'],
                    value: self.bytes(10),
                });
            }
        }
        let paths: Vec<&Path> = model.files[&file].nodes.keys().collect();
        if self.rng.below(15) == 0 {
            // A large change: more pages than a first reservation holds,
            // values in overflow pages of their own.
            let top = vec![0xf0, self.rng.below(4) as u8];
            for j in 0..8 + self.rng.below(3) as u16 {
                let mut value = vec![0u8; 4500];
                self.rng.fill(&mut value);
                change.edits.push(Edit::leaf(
                    vec![top.clone(), j.to_be_bytes().to_vec()],
                    value,
                ));
            }
            return change;
        }
        for _ in 0..1 + self.rng.below(4) {
            let edit = if !paths.is_empty() && self.rng.below(5) == 0 {
                Edit::delete(paths[self.rng.below(paths.len() as u64) as usize].clone())
            } else {
                let mut path: Path = if !paths.is_empty() && self.rng.below(2) == 0 {
                    paths[self.rng.below(paths.len() as u64) as usize].clone()
                } else {
                    Vec::new()
                };
                path.truncate(6);
                path.push(vec![self.rng.below(16) as u8]);
                let value = if self.rng.below(30) == 0 {
                    self.bytes(6000)
                } else {
                    self.bytes(60)
                };
                Edit::leaf(path, value)
            };
            change.edits.push(edit);
        }
        change
    }
}

/// The trees a view holds, against the model: `Ok` when every read
/// returned the model's, `Err` naming the first read that failed. A read
/// that returns other data than the model's fails the test.
fn compare(view: &View, model: &Model, at: &str) -> Result<(), String> {
    let fail = |e: &dyn std::fmt::Display| format!("{at}: {e}");
    let state = view.store_tree().map_err(|e| fail(&e))?;
    let Some(state) = state else {
        assert_eq!(model.applied, Position::START, "{at}: no store tree");
        return Ok(());
    };
    assert_eq!(
        state.applied().map_err(|e| fail(&e))?,
        model.applied,
        "{at}: last applied"
    );
    assert_eq!(view.position(), model.applied, "{at}: the view's entry");
    assert_eq!(state.format_version().map_err(|e| fail(&e))?, model.format);
    let files = state.files().map_err(|e| fail(&e))?;
    let want: Vec<(u64, FileRow)> = model
        .files
        .iter()
        .map(|(id, f)| {
            (
                *id,
                FileRow {
                    name: f.name.clone(),
                    flags: f.flags,
                    page0: f.page0.clone(),
                },
            )
        })
        .collect();
    assert!(files == want, "{at}: files");
    for (id, file) in &model.files {
        let tree = view
            .file_tree(*id)
            .map_err(|e| fail(&e))?
            .unwrap_or_else(|| panic!("{at}: no tree for file {id}"));
        let root: &[Vec<u8>] = &[];
        let mut got = Vec::new();
        for item in tree.walk(root) {
            let item = item.map_err(|e| fail(&e))?;
            got.push((item.key.path(), item.node));
        }
        let want: Vec<(Path, Node)> = file
            .nodes
            .iter()
            .map(|(p, n)| (p.clone(), n.clone()))
            .collect();
        assert!(got == want, "{at}: file {id}'s tree");
    }
    let servers: BTreeMap<ServerId, (u64, u64)> = state
        .servers()
        .map_err(|e| fail(&e))?
        .into_iter()
        .map(|(s, ServerRow { start, connection })| (s, (start, connection)))
        .collect();
    assert_eq!(servers, model.servers, "{at}: servers");
    let sessions: BTreeMap<Session, (u64, Vec<u8>)> = state
        .sessions()
        .map_err(|e| fail(&e))?
        .into_iter()
        .map(|(s, SessionRow { seq, reply })| (s, (seq, reply)))
        .collect();
    assert!(sessions == model.sessions, "{at}: sessions");
    let mut locks = state.locks().map_err(|e| fail(&e))?;
    locks.sort();
    let mut want: Vec<LockRow> = model
        .locks
        .iter()
        .map(|(id, value)| LockRow {
            session: id.session,
            file: id.file,
            key: id.key.clone(),
            user: id.user.clone(),
            value: value.clone(),
        })
        .collect();
    want.sort();
    assert!(locks == want, "{at}: locks");
    // The open groups: their ids, what they declared and how many parts
    // they staged. No file shows a part of one: the file trees above are
    // the model's, which keeps a group's edits aside until its close.
    let groups = state.groups().map_err(|e| fail(&e))?;
    let ids: Vec<u64> = groups.iter().map(|(id, _)| *id).collect();
    let want: Vec<u64> = model.groups.keys().copied().collect();
    assert_eq!(ids, want, "{at}: open groups");
    for (id, row) in groups {
        let group = &model.groups[&id];
        let mut declared = group.paths.clone();
        declared.sort_by_key(|p| p.file);
        assert_eq!(
            state.group_declared(id).map_err(|e| fail(&e))?,
            declared,
            "{at}: group {id}'s paths"
        );
        assert_eq!(
            row.parts,
            group.staged.len() as u64,
            "{at}: group {id}'s parts"
        );
        assert_eq!(
            row.kind == crate::apply::GroupKind::NewFile,
            group.making.is_some(),
            "{at}: group {id}'s kind"
        );
        assert_eq!(row.staged, group.staged_bytes, "{at}: group {id}'s bytes");
    }
    // The trees a reader opens: the store's and the catalog's files, no
    // other. An open group's tree, a staged group's staging or the file a
    // group is making, has the name `group:<id>`, which no reader asks for,
    // and the view does not list it: a file being made has no root as a
    // file, in the current view and in a restore point's. The version
    // holds it, as the group's parts left it.
    let mut want: Vec<TreeId> = vec![TreeId::Store];
    want.extend(model.files.keys().map(|id| TreeId::File(*id)));
    want.sort();
    let mut trees: Vec<TreeId> = view
        .roots()
        .iter()
        .map(|(name, _)| TreeId::from_name(name.as_bytes()).expect("a tree the state names"))
        .collect();
    trees.sort();
    assert_eq!(trees, want, "{at}: the view's trees");
    let mut held: Vec<TreeId> = view
        .version
        .pin
        .roots()
        .iter()
        .map(|(name, _)| TreeId::from_name(name.as_bytes()).expect("a tree the state names"))
        .filter(|t| matches!(t, TreeId::Group(_)))
        .collect();
    held.sort();
    let groups: Vec<TreeId> = model.groups.keys().map(|id| TreeId::Group(*id)).collect();
    assert_eq!(held, groups, "{at}: the open groups' trees");
    for (id, group) in &model.groups {
        assert_eq!(
            view.root(TreeId::File(*id)),
            None,
            "{at}: group {id}'s file"
        );
        assert_eq!(
            view.root(TreeId::Group(*id)),
            None,
            "{at}: group {id}'s tree"
        );
        assert!(
            view.file_tree(*id).map_err(|e| fail(&e))?.is_none(),
            "{at}: file {id}, still being made, opened through the view"
        );
        let Some(nodes) = &group.making else { continue };
        let root = view
            .version
            .pin
            .roots()
            .iter()
            .find(|(name, _)| *name == TreeId::Group(*id).name())
            .map(|(_, root)| *root)
            .expect("listed");
        let tree = Tree::open(&*view.pages, root).map_err(|e| fail(&e))?;
        let mut got = Vec::new();
        for item in tree.walk(&[] as &[Vec<u8>]) {
            let item = item.map_err(|e| fail(&e))?;
            got.push((item.key.path(), item.node));
        }
        let want: Vec<(Path, Node)> = nodes.iter().map(|(p, n)| (p.clone(), n.clone())).collect();
        assert!(got == want, "{at}: the file group {id} is making");
    }
    Ok(())
}

/// The model after `record`'s entries up to `index`, from `from` (the
/// model at `from.applied`) when `record` still holds that entry, or from
/// the start. An entry the record replaced (a start's entry written again
/// after an accepted loss lowered the marker) has another hash.
fn model_at(record: &[Built], index: u64, from: Option<&Model>) -> Model {
    let holds = |m: &Model| match m.applied.index {
        0 => true,
        i => record
            .get(i as usize - 1)
            .is_some_and(|b| b.hash == m.applied.hash),
    };
    let mut model = match from {
        Some(m) if m.applied.index <= index && holds(m) => m.clone(),
        _ => Model::new(),
    };
    let from = model.applied.index;
    for built in record.iter().filter(|b| b.index > from && b.index <= index) {
        model
            .apply(&built.entry())
            .unwrap_or_else(|r| panic!("the model refuses entry {}: {r:?}", built.index));
    }
    model
}

/// Where the chain of entries up to `start` stops checking in a segment's
/// bytes, by the format's description (sections 3.2 to 3.5): from the
/// header's previous hash (bytes 64 to 96), through each batch header
/// that continues it (its mark, its first index at 16, its length at 24,
/// its count at 12, its previous hash at 40), a batch ending early where
/// such a header stands instead of an entry (a cut), and each entry's
/// hash, SHA-256 over the hash before it and its bytes before its own;
/// `start` must have `start_hash`. `None` when it checks through `start`.
fn chain_stops(bytes: &[u8], start: u64, start_hash: &[u8; 32]) -> Option<u64> {
    let u64_at = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let header = |at: usize, next: u64, prev: &[u8; 32]| -> Option<(u32, usize)> {
        let fits = at + 136 <= bytes.len()
            && &bytes[at..at + 8] == b"OMBATCH\0"
            && u64_at(at + 16) == next
            && bytes[at + 40..at + 72] == prev[..];
        fits.then(|| (u32_at(at + 12), u64_at(at + 24) as usize))
    };
    if bytes.len() < 128 {
        return Some(0);
    }
    let mut next = u64_at(48);
    let mut prev: [u8; 32] = bytes[64..96].try_into().unwrap();
    let mut at = 128usize;
    while next <= start {
        let Some((count, length)) = header(at, next, &prev) else {
            return Some(next);
        };
        let mut entry = at + 136;
        at = entry + length;
        for _ in 0..count {
            if next > start {
                return None;
            }
            if header(entry, next, &prev).is_some() {
                at = entry;
                break;
            }
            if entry + 32 > bytes.len() {
                return Some(next);
            }
            let len = u32_at(entry + 28) as usize;
            let content = 32 + len;
            if u64_at(entry) != next || entry + content + 32 > bytes.len() {
                return Some(next);
            }
            let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
            digest.update(&prev);
            digest.update(&bytes[entry..entry + content]);
            let hash: [u8; 32] = digest.finish().as_ref().try_into().unwrap();
            if hash[..] != bytes[entry + content..entry + content + 32]
                || (next == start && hash != *start_hash)
            {
                return Some(next);
            }
            prev = hash;
            next += 1;
            entry += content + 32;
        }
    }
    None
}

/// Whether `incident` names restore point `name`, kept at checkpoint
/// `number`, as given up: the checkpoints an approval gives up with the
/// points that go with each (or unknown ones, after the landing), and the
/// slots it writes over unread (any point kept after the landing).
fn names_point(incident: &Incident, name: &str, number: u64) -> bool {
    let What::Checkpoints { approval, .. } = &incident.what else {
        return false;
    };
    let after_landing = number > approval.onto.number;
    approval.checkpoints.iter().any(|given| match &given.lost {
        pagefile::Lost::Points(points) => points.iter().any(|(n, at)| n == name && *at == number),
        pagefile::Lost::Unknown => after_landing && number <= given.checkpoint.number,
    }) || (!approval.slots.is_empty() && after_landing)
}

/// Counts over many runs, to show the schedules reach what they test.
#[derive(Debug, Default)]
struct Reached {
    appended: u64,
    flushes: u64,
    published: u64,
    several_in_a_flush: u64,
    extended: u64,
    views: u64,
    held_view_checks: u64,
    checkpoints: u64,
    refused_checkpoints: u64,
    kept: u64,
    restore_reads: u64,
    dropped: u64,
    retired: u64,
    freed: u64,
    checkpoint_needed: u64,
    full: u64,
    stopped_after_failure: u64,
    stops: u64,
    power_losses: u64,
    opens: u64,
    replayed: u64,
    passed_over_checkpoints: u64,
    damage_accepted: u64,
    unreadable_given_up: u64,
    unreadable_ends: u64,
    passed_over_state: u64,
    last_batch_may_be_lost: u64,
    damaged_reads: u64,
    ended_unopenable: u64,
    space_freed: u64,
    fallback_reported: u64,
    chain_reported: u64,
    chain_damaged: u64,
    chain_excused: u64,
    /// Groups closed by an entry, and those a restart discarded; files
    /// published by their groups; staged parts that span staging chunks;
    /// the most groups open at once; entries the store refused as the
    /// model did; `empty` entries a failed start left in the log without
    /// its own.
    groups_closed: u64,
    groups_discarded_by_a_restart: u64,
    groups_published: u64,
    parts_spanning_chunks: u64,
    most_groups_open: u64,
    refused: u64,
    discards_left_by_a_failed_start: u64,
    /// Incidents seen, by path; acknowledgements; places of the journal
    /// that did not check.
    incidents: BTreeMap<&'static str, u64>,
    acknowledged: u64,
    journal_damaged: u64,
    kinds: BTreeMap<u16, u64>,
    fired: BTreeMap<Fault, u64>,
}

/// One seeded run.
struct Run {
    sim: Sim,
    fs: Arc<dyn Fs>,
    store: Option<Store>,
    plan: Rng,
    /// Draws for the calls that must be refused without changing anything,
    /// kept apart from `plan` so they do not move the run's other draws.
    asks: Rng,
    gen: Gen,
    /// Every entry appended and not lost, by index.
    record: Vec<Built>,
    /// The model at the published entry, and at the appended one.
    published: Model,
    appended: Model,
    /// The last entry answered as stored, and the one before the last
    /// flush that answered (a lost copy of `state` can take the marker
    /// back over that flush).
    acked: u64,
    before_last_flush: u64,
    /// The place that stays unreadable, if one does.
    bad: Arc<std::sync::Mutex<Option<(String, u64)>>>,
    /// The latest entry any view showed.
    viewed: u64,
    /// Incidents reported (by an open, or by an error as recorded) and not
    /// acknowledged, by number: every later open reports each.
    incidents: BTreeMap<u64, Incident>,
    /// Incidents first seen since the last open that succeeded: what can
    /// name a loss of what was answered since.
    new_incidents: Vec<Incident>,
    /// Incidents the run acknowledged.
    acknowledged: Vec<Incident>,
    views: Vec<(View, Model)>,
    /// Restore points kept, with the model at their entry, the number of
    /// the checkpoint that wrote them, the device's step then and the
    /// number the next incident would take.
    points: BTreeMap<String, (Model, u64, u64, u64)>,
    names: u64,
    reached: Reached,
    seed: u64,
    trace: Vec<String>,
    /// The device may misplace or drop a write it reported done: the
    /// store's guarantees do not hold, and the run checks only that every
    /// call returns, typed, without a panic.
    lying: bool,
    /// The fault rates of the run, put back after an open without faults.
    rates: Rates,
    /// The store cannot be opened again, for a reason the device explains.
    unopenable: bool,
    /// The disk's size, when the run gives it one.
    capacity: Option<u64>,
    /// The step the current attempt to open began at.
    opening: u64,
}

/// A failing run prints what it did, to read with the seed.
impl Drop for Run {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("seed {}: the run's steps:", self.seed);
            for line in &self.trace {
                eprintln!("  {line}");
            }
            for event in self.sim.events() {
                if !matches!(event, sim::Event::Stopped { .. }) {
                    eprintln!("  {event:?}");
                }
            }
        }
    }
}

impl Run {
    fn note(&mut self, line: String) {
        let step = self.sim.steps();
        self.trace.push(format!("[{step}] {line}"));
    }

    fn new(seed: u64, rates: Rates) -> Run {
        let lying = rates.misplace != 0 || rates.lose_write != 0;
        let sim = Sim::new(seed);
        let flaky = Flaky::new(&sim);
        let bad = flaky.bad.clone();
        let fs: Arc<dyn Fs> = Arc::new(flaky);
        let (store, opened) = Store::create(fs.clone(), &sim.random(), CONFIG).unwrap();
        // A small disk, which fills.
        let capacity = (seed % 4 == 3).then_some(3 << 20);
        if let Some(bytes) = capacity {
            sim.set_capacity(bytes);
        }
        sim.set_rates(rates);
        let mut run = Run {
            sim,
            fs,
            store: None,
            plan: Rng::stream(seed, 21),
            asks: Rng::stream(seed, 23),
            gen: Gen {
                rng: Rng::stream(seed, 22),
                names: 0,
            },
            record: Vec::new(),
            published: Model::new(),
            appended: Model::new(),
            acked: 0,
            before_last_flush: 0,
            bad,
            viewed: 0,
            incidents: BTreeMap::new(),
            new_incidents: Vec::new(),
            acknowledged: Vec::new(),
            views: Vec::new(),
            points: BTreeMap::new(),
            names: 0,
            reached: Reached::default(),
            seed,
            trace: Vec::new(),
            lying,
            rates,
            unopenable: false,
            capacity,
            opening: 0,
        };
        run.opened(store, &opened);
        run
    }

    /// Whether the device damaged a file whose name begins with `prefix`.
    fn damaged(&self, prefix: &str) -> bool {
        self.sim
            .events()
            .iter()
            .any(|e| matches!(e, sim::Event::Damaged { path, .. } if path.starts_with(prefix)))
    }

    /// A read that failed is allowed where the device failed to read,
    /// damaged pages, or the process crashed during the read (the next call
    /// finds it stopped); never otherwise.
    fn read_failed(&mut self, why: String) {
        if self.lying {
            return;
        }
        assert!(
            why.contains("unreadable:") || self.damaged(pagefile::FILE) || self.sim.halted(),
            "seed {}: a read failed, though the device damaged no page: {why}",
            self.seed
        );
        self.reached.damaged_reads += 1;
    }

    /// The store stopped, or the process ends.
    fn stop(&mut self, power_loss: bool) {
        self.note(format!("stop, power loss {power_loss}"));
        // Now and then the device damages the newest checkpoint's meta
        // stream while an older checkpoint is on disk, which the store
        // gives up by itself at the next open (format section 4.7): drawn
        // damage lands there too rarely for the seeds to reach it.
        let meta = self.store.as_ref().and_then(|store| {
            let kept = store.checkpoints();
            (kept.len() >= 2 && self.plan.below(24) == 0).then(|| kept[0].meta.0)
        });
        self.store = None;
        self.views.clear();
        if power_loss {
            self.sim.crash(Fates::Drawn);
            self.reached.power_losses += 1;
        } else {
            self.reached.stops += 1;
        }
        if let Some(page) = meta {
            let at = page * crate::page::PAGE_SIZE as u64 + self.plan.below(64);
            if self.sim.damage(pagefile::FILE, at, 1).is_ok() {
                self.note(format!("damage at {at}, the newest checkpoint's meta page"));
            }
        }
        self.sim.restart();
    }

    /// After an open: the checks of the module docs, and the model taken to
    /// the store's state.
    fn opened(&mut self, store: Store, opened: &Opened) {
        let seed = self.seed;
        *self.bad.lock().unwrap() = None;
        self.note(format!(
            "opened: checkpoint {} at {}, recovered {}, replayed {}, state passed over {:?}, \
             may be lost {}, gave up {:?}, log kept {} cut {:?}",
            opened.checkpoint.checkpoint,
            opened.checkpoint.entry.index,
            opened.recovered.index,
            opened.replayed,
            opened.passed_over_state,
            opened.last_batch_may_be_lost,
            opened.gave_up,
            opened.log.kept,
            opened.log.cut
        ));
        self.reached.opens += 1;
        self.reached.replayed += opened.replayed;
        self.reached.passed_over_checkpoints += opened.checkpoint.passed_over.len() as u64;
        if opened.passed_over_state.is_some() {
            self.reached.passed_over_state += 1;
        }
        if opened.last_batch_may_be_lost {
            self.reached.last_batch_may_be_lost += 1;
        }
        let durable = opened.recovered;
        // A loss an explicit call reports in this open: the store opens
        // exactly where it says (or, when nothing after the marker was
        // given up, at or after it, by whole batches after the marker).
        if let Some(gave_up) = &opened.gave_up {
            self.gave_up(gave_up);
        }
        let reported = match &opened.gave_up {
            Some(GaveUp::Damage(d)) if !self.lying => {
                if d.cut_count.is_some() {
                    assert_eq!(
                        durable.index, d.kept.index,
                        "seed {seed}: the loss reported"
                    );
                    assert_eq!(
                        durable.hash.0, d.kept.hash,
                        "seed {seed}: the loss reported"
                    );
                } else {
                    // Nothing after it was given up: it is the later of the
                    // marker and the checkpoint's entry (a lost copy of
                    // `state` can leave the marker behind the checkpoint).
                    let firm = d.marker.max(opened.checkpoint.entry.index);
                    assert_eq!(d.kept.index, firm, "seed {seed}: the loss reported");
                    assert!(
                        durable.index >= d.kept.index,
                        "seed {seed}: the loss reported"
                    );
                }
                Some(d.kept.index)
            }
            Some(GaveUp::UnreadableEnd { last, done, .. }) if !self.lying => {
                assert!(
                    done.is_some(),
                    "seed {seed}: a give-up that succeeded says what it did"
                );
                assert_eq!(durable.index, last.index, "seed {seed}: the end given up");
                assert_eq!(durable.hash.0, last.hash, "seed {seed}: the end given up");
                Some(last.index)
            }
            _ => None,
        };
        let _ = reported;
        // The journal: every incident reported before and not acknowledged
        // is reported again (a place of the journal the device damaged
        // excepted), and those first seen now are counted.
        self.check_incidents(opened);
        // What the incidents recorded since the last open name as given up:
        // the entries after the lowest of them.
        let floor = self
            .new_incidents
            .iter()
            .filter_map(|i| match &i.what {
                What::LogDamage {
                    plan,
                    last_batch_after,
                } => Some(plan.kept.index.min(last_batch_after.unwrap_or(u64::MAX))),
                What::UnreadableEnd { last, .. } => Some(last.index),
                What::LastBatch { after } => Some(*after),
                _ => None,
            })
            .min();
        let named = |at: u64| self.lying || floor.is_some_and(|floor| at >= floor);
        // Check 2: nothing answered as stored is lost, but what an incident
        // recorded since names.
        if durable.index < self.acked && !named(durable.index) {
            panic!(
                "seed {seed}: entry {} was answered as stored, and the store opened at {}, \
                 with no incident naming it (since the last open: {:?})",
                self.acked, durable.index, self.new_incidents
            );
        }
        // Check 4: no view showed an entry that is not durable, but what an
        // incident names.
        if durable.index < self.viewed && !named(durable.index) {
            panic!(
                "seed {seed}: a view showed entry {}, and the store opened at {}, with no \
                 incident naming it",
                self.viewed, durable.index
            );
        }
        self.new_incidents.clear();
        if self.lying {
            // A device that drops writes: what the store holds is not what
            // was written, and the model follows it as far as it can.
            self.record.truncate(durable.index as usize);
            let mut model = Model::new();
            for b in &self.record {
                if model.apply(&b.entry()).is_err() {
                    break;
                }
            }
            self.published = model;
            self.appended = self.published.clone();
            self.store = Some(store);
            return;
        }
        assert!(
            durable.index as usize <= self.record.len(),
            "seed {seed}: the store holds entry {} that was never appended",
            durable.index
        );
        self.record.truncate(durable.index as usize);
        if let Some(last) = self.record.last() {
            assert_eq!(last.hash, durable.hash, "seed {seed}: entry {}", last.index);
        }
        self.published = model_at(&self.record, durable.index, Some(&self.published));
        // The groups left open, discarded by the open's own `empty` entry.
        let mut durable = durable;
        if let Some(discarded) = opened.discarded {
            assert!(
                !self.published.groups.is_empty(),
                "seed {seed}: a discard with no group open"
            );
            let empty = Built::new(&durable, store.term(), 0, &Payload::Empty);
            assert_eq!(
                empty.hash, discarded.hash,
                "seed {seed}: the open's discard"
            );
            self.published.apply(&empty.entry()).unwrap();
            self.record.push(empty);
            self.reached.groups_discarded_by_a_restart += 1;
            durable = discarded;
        } else {
            assert!(
                self.published.groups.is_empty(),
                "seed {seed}: a group left open by a restart"
            );
        }
        // This start's own entry.
        let start = Built::new(
            &durable,
            store.term(),
            0,
            &Payload::Session(SessionEvent::Started {
                server: store.server(),
                count: opened.start_count,
            }),
        );
        assert_eq!(
            start.hash, opened.started.hash,
            "seed {seed}: the start's entry"
        );
        self.published.apply(&start.entry()).unwrap();
        self.record.push(start);
        self.appended = self.published.clone();
        self.acked = opened.started.index;
        self.before_last_flush = durable.index;
        self.viewed = self.viewed.min(self.acked);
        // The chain before the checkpoint's entry, in the segment that holds
        // the entry after it, as a read shows it: what the open reports
        // must be where it stops checking (or, for a read the device failed,
        // no later), and nothing when it checks.
        let start = opened.checkpoint.entry;
        let header_first = |number: u64| {
            let path = format!("{}/{number:016x}", log::FOLDER);
            self.sim
                .visible(&path)
                .filter(|b| b.len() >= 128)
                .map(|b| (u64::from_le_bytes(b[48..56].try_into().unwrap()), b))
        };
        // The segment the open walked to its start, as it says.
        let anchor = opened
            .log
            .walked_before_start
            .and_then(header_first)
            .filter(|(first, _)| *first <= start.index);
        let stops = anchor
            .as_ref()
            .and_then(|(_, bytes)| chain_stops(bytes, start.index, &start.hash.0));
        // The device's damage shows in a read once the cache drops what it
        // held: a segment whose cache was dropped during this open may have
        // been read before it was.
        let changed = opened.log.walked_before_start.is_some_and(|n| {
            let path = format!("{}/{n:016x}", log::FOLDER);
            self.sim.events().iter().any(|e| {
                matches!(e, sim::Event::Evicted { step, path: p }
                    if *step >= self.opening && *p == path)
            })
        });
        match opened.before_start {
            Some(found) if found.unreadable => self.reached.chain_reported += 1,
            Some(_) => self.reached.chain_damaged += 1,
            None => {}
        }
        match (opened.before_start, stops) {
            _ if changed => self.reached.chain_excused += 1,
            (None, None) => {}
            (Some(found), _) if found.unreadable => {
                assert!(
                    stops.is_none_or(|at| found.index <= at),
                    "seed {seed}: a read failed at entry {}, after where the chain stops, {stops:?}",
                    found.index
                );
            }
            (Some(found), Some(at)) => assert_eq!(
                found.index, at,
                "seed {seed}: where the chain before the checkpoint's entry stops"
            ),
            (None, Some(at)) => {
                panic!(
                "seed {seed}: the chain before the checkpoint's entry {} stops checking at entry \
                 {at}, and the open reported nothing (the segment begins at {:?})",
                start.index,
                anchor.as_ref().map(|(first, _)| *first)
            )
            }
            (Some(found), None) => panic!(
                "seed {seed}: the open reported the chain stopping at {found:?}, and it checks"
            ),
        }
        let older = store.checkpoints().get(1).map(|c| c.entry.index);
        assert_eq!(
            opened.fallback_cannot_replay,
            opened
                .before_start
                .is_some_and(|f| older.is_some_and(|older| older < f.index)),
            "seed {seed}: the older checkpoint"
        );
        if opened.fallback_cannot_replay {
            self.reached.fallback_reported += 1;
        }
        // Restore points: every one a checkpoint at or before the one the
        // open used wrote is listed; those of a checkpoint it passed over
        // are gone with it.
        let listed: Vec<String> = store
            .restore_points()
            .into_iter()
            .map(|rp| rp.name)
            .collect();
        let used = opened.checkpoint.checkpoint;
        let events = self.sim.events();
        // Both superblock copies of a checkpoint damaged: the page file
        // takes the one before as the newest and reports nothing (its
        // limit, format 4.7), so no incident names what only it listed.
        let slots_damaged_since = |at: u64| {
            events.iter().any(|e| {
                matches!(e, sim::Event::Damaged { step, path, offset, .. }
                    if *step >= at && path == pagefile::FILE
                        // Page 0 is the four superblock slots.
                        && *offset < crate::page::PAGE_SIZE as u64)
            })
        };
        // Reported, acknowledged, or seen and hidden since by the journal's
        // own damage (which `check_incidents` allowed).
        let incidents: Vec<Incident> = opened
            .incidents
            .iter()
            .chain(self.acknowledged.iter())
            .chain(self.incidents.values())
            .cloned()
            .collect();
        let mut gone = Vec::new();
        self.points.retain(|name, (_, number, at, since)| {
            if listed.contains(name) {
                return true;
            }
            let named = incidents
                .iter()
                .filter(|i| i.number >= *since)
                .any(|i| names_point(i, name, *number));
            if named {
                self.reached
                    .incidents
                    .entry("restore points named")
                    .and_modify(|n| *n += 1)
                    .or_insert(1);
            } else if !slots_damaged_since(*at) {
                gone.push(format!("{name} of checkpoint {number}"));
            }
            false
        });
        assert!(
            self.lying || gone.is_empty(),
            "seed {seed}: restore points {gone:?} are gone, though the open used checkpoint {used} \
             and no incident names them"
        );
        // Every file the store set aside is named by an incident's plan.
        if !self.lying {
            let prefixes: Vec<String> = incidents
                .iter()
                .filter_map(|i| match &i.what {
                    What::LogDamage { plan, .. } => plan.prefix.clone(),
                    _ => None,
                })
                .collect();
            for name in self.fs.list(log::FOLDER).unwrap_or_default() {
                if name.starts_with(log::GIVEN_UP_PREFIX) {
                    assert!(
                        prefixes.iter().any(|p| name.starts_with(p.as_str())),
                        "seed {seed}: {name} was set aside, and no incident names it"
                    );
                }
            }
        }
        self.store = Some(store);
        self.check_held("after the open");
        self.check_published("after the open");
    }

    /// Incidents an open reported or an error said were recorded: first
    /// seen ones counted by their path, and kept until acknowledged.
    fn seen(&mut self, incidents: &[Incident]) {
        for incident in incidents {
            if self.incidents.contains_key(&incident.number)
                || self
                    .acknowledged
                    .iter()
                    .any(|a| a.number == incident.number)
            {
                continue;
            }
            let path = match &incident.what {
                What::Checkpoints {
                    by_administrator: false,
                    ..
                } => "page file damage given up by the store",
                What::Checkpoints { .. } => "page file reads given up by the administrator",
                What::LogDamage { .. } => "log damage accepted",
                What::UnreadableEnd { .. } => "unreadable ends given up",
                What::LastBatch { .. } => "last batches possibly lost",
                What::JournalLost => "journals lost",
            };
            *self.reached.incidents.entry(path).or_default() += 1;
            self.incidents.insert(incident.number, incident.clone());
            self.new_incidents.push(incident.clone());
        }
    }

    /// Every incident reported before and not acknowledged is reported by
    /// this open, as it was; a place of the journal the device damaged can
    /// hide one, and the open says so.
    fn check_incidents(&mut self, opened: &Opened) {
        let seed = self.seed;
        if !opened.journal.damaged.is_empty() || opened.journal.ends_damaged {
            self.reached.journal_damaged += 1;
        }
        if !self.lying {
            // The device damaged the journal, or failed a read of it: a
            // record there can be hidden, and the open says where.
            let journal_damaged =
                self.damaged(incident::FILE) || !opened.journal.unreadable.is_empty();
            for (number, incident) in &self.incidents {
                let again = opened.incidents.iter().find(|i| i.number == *number);
                assert!(
                    again == Some(incident) || (again.is_none() && journal_damaged),
                    "seed {seed}: incident {number} was reported, not acknowledged, and this open \
                     reports {again:?}: {incident:?}"
                );
            }
        }
        self.seen(&opened.incidents);
    }

    /// The administrator acknowledges every incident the store reports.
    fn acknowledge(&mut self) {
        let Some(store) = self.store.as_mut() else {
            return;
        };
        // What a fresh read shows, acknowledged as shown: all of it.
        let Ok(reading) = store.incidents() else {
            return;
        };
        if reading.incidents.is_empty() && reading.found.is_clean() {
            return;
        }
        let done = store.acknowledge(&reading.shown);
        self.note(format!(
            "acknowledge {} incidents: {done:?}",
            reading.incidents.len()
        ));
        if matches!(done, Err(WriteError::Rule(_))) {
            // Refused, with nothing written: the journal reads otherwise.
            return;
        }
        // Done, or (a failed call) perhaps done: its rename may have landed
        // before the failure. Either way every incident may be gone: those
        // the read showed, and any hidden in the places it found.
        let acked: Vec<u64> = self.incidents.keys().copied().collect();
        for number in acked {
            let incident = self.incidents.remove(&number).expect("listed");
            self.acknowledged.push(incident);
        }
        match done {
            Ok(_) => self.reached.acknowledged += 1,
            Err(_) => {
                self.reached.stopped_after_failure += 1;
                let power_loss = self.plan.below(2) == 0;
                self.stop(power_loss);
            }
        }
    }

    /// An explicit call's decision, counted; the entry it kept.
    fn gave_up(&mut self, gave_up: &GaveUp) -> u64 {
        match gave_up {
            GaveUp::Damage(d) => {
                self.reached.damage_accepted += 1;
                d.kept.index
            }
            GaveUp::UnreadableEnd { last, .. } => {
                self.reached.unreadable_given_up += 1;
                last.index
            }
        }
    }

    /// The published version against the model.
    /// The page file holds what the open groups' rows of the newest state
    /// say they hold (section 6.9): a part's hold stays until its group
    /// closes or is discarded, a reopen holds it again, and nothing more is
    /// held.
    fn check_held(&self, at: &str) {
        let Some(store) = &self.store else { return };
        if self.lying || store.stopped().is_some() {
            return;
        }
        if let Ok(groups) = StoreTree::of(&*store.pages).and_then(|s| s.groups()) {
            let held: u64 = groups.iter().map(|(_, g)| g.held).sum();
            assert_eq!(
                store.space().groups,
                held,
                "seed {}: pages held for groups {at}",
                self.seed
            );
        }
    }

    fn check_published(&mut self, at: &str) {
        if self.lying {
            return;
        }
        let Some(store) = &self.store else { return };
        let Ok(view) = store.view() else { return };
        if let Err(why) = compare(&view, &self.published, at) {
            self.read_failed(why);
        }
    }

    /// Opens the store again, until it opens or says why it cannot.
    fn open(&mut self) -> bool {
        let seed = self.seed;
        for attempt in 0..60 {
            if attempt == 40 {
                // A disk that keeps failing the open: without faults the
                // store opens, or fails for a reason the device explains.
                self.note("faults off".into());
                self.sim.set_rates(Rates::default());
            }
            self.sim.restart();
            self.opening = self.sim.steps();
            let opened = Store::open(self.fs.clone(), CONFIG);
            if let Err(e) = &opened {
                self.note(format!("open: {e}"));
            }
            let opened = match opened {
                Err(OpenError::LogDamaged(damage)) => {
                    assert!(
                        self.lying || self.damaged("log/"),
                        "seed {seed}: {damage:?}, though the device damaged no segment"
                    );
                    self.sim.restart();
                    plan_and_accept(self.fs.clone(), CONFIG)
                }
                Err(OpenError::UnreadableEnd { end, last }) => {
                    self.reached.unreadable_ends += 1;
                    // The place stays unreadable: the give-up must not need
                    // to read it again.
                    *self.bad.lock().unwrap() =
                        Some((format!("{}/{:016x}", log::FOLDER, end.segment), end.offset));
                    self.sim.restart();
                    let given = Store::give_up_unreadable_end(self.fs.clone(), CONFIG, last);
                    if matches!(given, Err(OpenError::Refused(_))) {
                        // The place reads now: nothing to give up.
                        continue;
                    }
                    given
                }
                other => other,
            };
            // The page file's open failed for a read the device fails: the
            // administrator opens it again, or gives up what it cannot read
            // with the approval the error carries.
            let opened = match opened {
                Err(OpenError::Pages(e @ pagefile::OpenError::Unreadable { .. }))
                    if e.give_up().is_some() && self.plan.below(3) == 0 =>
                {
                    let approval = e.give_up().cloned().expect("checked");
                    self.sim.restart();
                    Store::give_up_pages(self.fs.clone(), CONFIG, &approval)
                }
                other => other,
            };
            if let Err(e) = &opened {
                self.note(format!("then: {e}"));
            }
            // What the open recorded before it failed: durable, and reported
            // by the next open.
            let opened = match opened {
                Err(OpenError::AfterIncidents(failed)) => {
                    let IncidentsThenFailed { recorded, error } = *failed;
                    self.seen(&recorded);
                    Err(error)
                }
                other => other,
            };
            // A decision an explicit call recorded, or may have, before the
            // open failed: its incident names what it gave up.
            let opened = match opened {
                Err(OpenError::AfterGivingUp(failed)) => {
                    let GaveUpThenFailed {
                        gave_up,
                        recorded,
                        error,
                    } = *failed;
                    self.note(format!("gave up {gave_up:?} ({recorded:?}), then: {error}"));
                    self.gave_up(&gave_up);
                    Err(error)
                }
                other => other,
            };
            match opened {
                Ok((store, opened)) => {
                    if attempt >= 40 {
                        self.sim.set_rates(self.rates);
                    }
                    self.opened(store, &opened);
                    return true;
                }
                // The open's `empty` entry, the start's own entry, or both,
                // reached the log: the next open may find them durable.
                Err(OpenError::Start(failed))
                    if failed.written.is_some() || failed.discarded.is_some() =>
                {
                    let StartFailed {
                        discarded, written, ..
                    } = *failed;
                    let first = discarded
                        .map(|d| d.index)
                        .or(written.as_ref().map(|(at, _)| at.index))
                        .expect("one of them") as usize;
                    if self.lying && first > self.record.len() + 1 {
                        continue;
                    }
                    assert!(first >= 1 && first <= self.record.len() + 1, "seed {seed}");
                    self.record.truncate(first - 1);
                    let last = |record: &[Built]| {
                        record.last().map_or(Position::START, |b| Position {
                            index: b.index,
                            term: b.term,
                            hash: b.hash,
                        })
                    };
                    if let Some(discarded) = discarded {
                        let empty =
                            Built::new(&last(&self.record), discarded.term, 0, &Payload::Empty);
                        assert!(
                            self.lying || empty.hash == discarded.hash,
                            "seed {seed}: the open's discard"
                        );
                        self.record.push(empty);
                        self.reached.discards_left_by_a_failed_start +=
                            u64::from(written.is_none());
                    }
                    if let Some((at, payload)) = written {
                        let built = Built::new(&last(&self.record), at.term, 0, &payload);
                        assert!(
                            self.lying || built.hash == at.hash,
                            "seed {seed}: the start's entry"
                        );
                        self.record.push(built);
                    }
                    continue;
                }
                // A full disk: the administrator frees space, as the
                // remedy says, and the store opens. (Elsewhere the device
                // drew a refusal for space, which passes.)
                Err(e) if e.remedy().starts_with("free space") => {
                    if let Some(bytes) = self.capacity {
                        let bytes = bytes + (1 << 20);
                        self.capacity = Some(bytes);
                        self.sim.set_capacity(bytes);
                        self.reached.space_freed += 1;
                    }
                    continue;
                }
                // The framing before the checkpoint's entry broken: the
                // acceptance refuses, and only a restore helps.
                Err(e @ OpenError::Log(LogError::FramingBroken { .. })) => {
                    assert!(self.lying || self.damaged("log/"), "seed {seed}: {e}");
                    self.reached.ended_unopenable += 1;
                    self.unopenable = true;
                    return false;
                }
                Err(
                    OpenError::Disk(_)
                    | OpenError::Lock(_)
                    | OpenError::Start(_)
                    | OpenError::NoSpace(_)
                    | OpenError::State(StateError::Disk(_))
                    | OpenError::State(StateError::Unreadable { .. })
                    | OpenError::Log(_)
                    | OpenError::Unreadable(_)
                    | OpenError::Pages(pagefile::OpenError::Disk(_))
                    | OpenError::UnreadableEnd { .. }
                    | OpenError::LogDamaged(_),
                ) => continue,
                Err(e @ OpenError::Pages(pagefile::OpenError::NoCheckpoint { .. }))
                    if e.to_string().contains("unreadable:") =>
                {
                    // A read the device failed passed the checkpoint over.
                    continue;
                }
                // A read the device fails: open again later.
                Err(OpenError::Pages(pagefile::OpenError::Unreadable { .. })) => continue,
                // The journal full of incidents not acknowledged: the
                // administrator acknowledges them.
                Err(OpenError::Journal(incident::JournalError::Full)) => {
                    // What a fresh read shows, acknowledged as shown.
                    let Ok(reading) = Store::read_incidents(&self.fs) else {
                        continue;
                    };
                    // Done, or perhaps done when it failed.
                    match Store::acknowledge_incidents(&self.fs, &reading.shown) {
                        Ok(_) => self.reached.acknowledged += 1,
                        Err(OpenError::Journal(incident::JournalError::Refused(_))) => continue,
                        Err(_) => {}
                    }
                    let acked: Vec<u64> = self.incidents.keys().copied().collect();
                    for number in acked {
                        let incident = self.incidents.remove(&number).expect("listed");
                        self.acknowledged.push(incident);
                    }
                    continue;
                }
                Err(OpenError::Journal(_) | OpenError::Refused(_)) => continue,
                Err(e @ OpenError::State(StateError::NoValidCopy { .. })) => {
                    assert!(
                        self.lying || self.damaged(crate::state::FILE),
                        "seed {seed}: {e}"
                    );
                    self.reached.ended_unopenable += 1;
                    self.unopenable = true;
                    return false;
                }
                Err(e @ (OpenError::Pages(_) | OpenError::Replay { .. })) => {
                    assert!(
                        self.lying || self.damaged(pagefile::FILE),
                        "seed {seed}: {e}"
                    );
                    self.reached.ended_unopenable += 1;
                    self.unopenable = true;
                    return false;
                }
                Err(_) if self.lying => {
                    self.reached.ended_unopenable += 1;
                    self.unopenable = true;
                    return false;
                }
                Err(e) => panic!("seed {seed}: {e}"),
            }
        }
        panic!("seed {seed}: the store does not open on a disk without faults")
    }

    /// A step of the schedule; false when the store cannot be opened again.
    fn step(&mut self) -> bool {
        if self.store.is_none() {
            return self.open();
        }
        match self.plan.below(100) {
            0..=39 => {
                for _ in 0..1 + self.plan.below(3) {
                    if !self.append() {
                        break;
                    }
                }
            }
            40..=59 => self.flush(),
            60..=66 => self.take_view(),
            67..=74 => self.check_views(),
            75..=80 => self.checkpoint(),
            81..=82 => self.drop_point(),
            83..=85 => self.read_point(),
            86..=88 => {
                if let Some(Ok(r)) = self.store.as_mut().map(|s| s.reclaim(64)) {
                    self.reached.freed += r.freed;
                }
            }
            89 => self.acknowledge(),
            90..=94 => self.stop(false),
            _ => self.stop(true),
        }
        true
    }

    fn append(&mut self) -> bool {
        let seed = self.seed;
        let store = self.store.as_mut().expect("open");
        let next = store.next_index();
        let (file, payload) = self.gen.next(&self.appended, next);
        let built = Built::new(&self.appended.applied, store.term(), file, &payload);
        // An entry the model refuses goes to the store too, which must
        // refuse it the same way and change nothing.
        let refused = self.appended.clone().apply(&built.entry()).err();
        // A device that lies can leave the store's state otherwise than
        // the model's: there the model's refusals are not the store's.
        if refused.is_some() && self.lying {
            return true;
        }
        let before = (store.next_index(), store.space().groups);
        let appended = store.append(file, &payload);
        if let Some(why) = refused {
            match appended {
                Ok(_) => panic!("seed {seed}: the store took an entry the model refuses: {why}"),
                Err(WriteError::Refused(r)) => {
                    assert_eq!(r, why, "seed {seed}: the store's refusal");
                    let store = self.store.as_ref().expect("open");
                    assert_eq!(
                        (store.next_index(), store.space().groups),
                        before,
                        "seed {seed}: a refused entry changed the store"
                    );
                    self.reached.refused += 1;
                    self.note(format!("refused {}: {why}", built.index));
                    return true;
                }
                // Refused for space, or stopped, before it was judged.
                _ => {}
            }
        }
        if appended.is_ok() {
            match &payload {
                Payload::Change(Change {
                    group: Some(_),
                    edits,
                    ..
                }) => {
                    let bytes = crate::entry::encode_edits(edits).map_or(0, |b| b.len());
                    self.reached.parts_spanning_chunks +=
                        u64::from(bytes > crate::page::OVERFLOW_DATA);
                }
                Payload::Group(GroupEvent::Publish { .. }) => self.reached.groups_published += 1,
                _ => {}
            }
        }
        self.reached.most_groups_open = self
            .reached
            .most_groups_open
            .max(self.appended.groups.len() as u64);
        self.note(format!(
            "append {}: {:?}",
            built.index,
            appended
                .as_ref()
                .map(|a| a.position.index)
                .map_err(|e| e.to_string())
        ));
        match appended {
            Ok(appended) => {
                assert_eq!(appended.position.hash, built.hash, "seed {seed}");
                self.reached.extended += u64::from(appended.extended);
                self.reached.appended += 1;
                *self.reached.kinds.entry(built.kind).or_default() += 1;
                if let Payload::Change(Change {
                    group:
                        Some(Group {
                            step: Step::Close, ..
                        }),
                    ..
                }) = &payload
                {
                    self.reached.groups_closed += 1;
                }
                self.check_held("after an append");
                let outcome = self.appended.apply(&built.entry()).unwrap();
                let mut built = built;
                built.effects = Some((outcome.opened, outcome.closed));
                self.record.truncate(built.index as usize - 1);
                self.record.push(built);
                true
            }
            Err(WriteError::CheckpointNeeded(_)) => {
                self.reached.checkpoint_needed += 1;
                self.flush();
                self.checkpoint();
                false
            }
            Err(WriteError::Full(_) | WriteError::Log(_)) => {
                self.reached.full += 1;
                false
            }
            Err(WriteError::Apply(e)) => {
                self.read_failed(e.to_string());
                false
            }
            Err(WriteError::Failed(_) | WriteError::NoSpace(_) | WriteError::Stopped(_)) => {
                self.reached.stopped_after_failure += 1;
                let power_loss = self.plan.below(2) == 0;
                self.stop(power_loss);
                false
            }
            Err(WriteError::Refused(_)) if self.lying => false,
            Err(e) => panic!("seed {seed}: append: {e}"),
        }
    }

    fn flush(&mut self) {
        let seed = self.seed;
        let Some(store) = self.store.as_mut() else {
            return;
        };
        let before = self.published.applied.index;
        let flushed = store.flush();
        self.note(format!(
            "flush after {before}: {:?}",
            flushed.as_ref().map(|p| p.len()).map_err(|e| e.to_string())
        ));
        let store = self.store.as_mut().expect("open");
        match flushed {
            Ok(published) => {
                self.reached.flushes += 1;
                self.reached.published += published.len() as u64;
                if published.len() > 1 {
                    self.reached.several_in_a_flush += 1;
                }
                if !self.lying {
                    // Every entry waiting is answered, in order, with its
                    // notices and reply, and the last is the published one.
                    let waiting =
                        &self.record[before as usize..self.appended.applied.index as usize];
                    assert_eq!(
                        published.len(),
                        waiting.len(),
                        "seed {seed}: the flush answered {} of the {} entries waiting",
                        published.len(),
                        waiting.len()
                    );
                    for (p, built) in published.iter().zip(waiting) {
                        assert_eq!(p.applied.position.index, built.index, "seed {seed}");
                        assert_eq!(p.applied.position.hash, built.hash, "seed {seed}");
                        let payload = Payload::decode(built.kind, &built.payload).unwrap();
                        assert_eq!(p.applied.payload, payload, "seed {seed}: notices and reply");
                        // What it did to the sessions, as the model says; and
                        // what its checks listed, within the format's bound of
                        // one row held per level of listing (section 5.8).
                        if let Some((opened, closed)) = &built.effects {
                            assert_eq!(&p.applied.opened, opened, "seed {seed}: opened");
                            let mut got = p.applied.closed.clone();
                            let mut want = closed.clone();
                            got.sort_by_key(|s| (s.server, s.start, s.connection));
                            want.sort_by_key(|s| (s.server, s.start, s.connection));
                            assert_eq!(got, want, "seed {seed}: closed");
                        }
                        assert!(p.applied.listed.held <= 2, "seed {seed}: listed");
                    }
                    let last = published
                        .last()
                        .map_or(before, |p| p.applied.position.index);
                    assert_eq!(
                        store.published().index,
                        last,
                        "seed {seed}: the published entry"
                    );
                }
                // What is answered as stored is what the flush returned.
                if let Some(last) = published.last() {
                    self.before_last_flush = self.acked;
                    self.acked = last.applied.position.index;
                }
                self.published = self.appended.clone();
            }
            Err(WriteError::Failed(_) | WriteError::NoSpace(_) | WriteError::Stopped(_)) => {
                self.reached.stopped_after_failure += 1;
                let power_loss = self.plan.below(2) == 0;
                self.stop(power_loss);
            }
            Err(e) => panic!("seed {seed}: flush: {e}"),
        }
    }

    fn take_view(&mut self) {
        if self.lying {
            return;
        }
        let Some(store) = &self.store else { return };
        let Ok(view) = store.view() else { return };
        self.reached.views += 1;
        self.viewed = self.viewed.max(view.position().index);
        match compare(&view, &self.published, "a new view") {
            Ok(()) => {
                if self.views.len() < 3 {
                    self.views.push((view, self.published.clone()));
                } else {
                    let at = self.plan.below(3) as usize;
                    self.views[at] = (view, self.published.clone());
                }
            }
            Err(why) => self.read_failed(why),
        }
    }

    fn check_views(&mut self) {
        for i in 0..self.views.len() {
            self.reached.held_view_checks += 1;
            if let Err(why) = compare(&self.views[i].0, &self.views[i].1, "a held view") {
                self.read_failed(why);
            }
        }
        if !self.views.is_empty() && self.plan.below(2) == 0 {
            self.views.remove(0);
        }
    }

    fn checkpoint(&mut self) {
        let seed = self.seed;
        if self.store.as_ref().is_some_and(|s| s.unpublished() > 0) {
            // A checkpoint is only of a published entry: with entries
            // waiting for their flush the store refuses and changes nothing.
            if self.asks.below(3) == 0 {
                let store = self.store.as_mut().expect("open");
                let published = store.published();
                let segments = store.log_segments();
                let refused = store.checkpoint(None);
                assert!(
                    matches!(refused, Err(CheckpointFailed::Refused(_))),
                    "seed {seed}: a checkpoint with entries waiting: {:?}",
                    refused.map(|d| d.entry.index)
                );
                assert_eq!(store.published(), published, "seed {seed}");
                assert_eq!(store.log_segments(), segments, "seed {seed}");
                self.reached.refused_checkpoints += 1;
            }
            self.flush();
        }
        let keep = (self.plan.below(4) == 0 && self.points.len() < 3).then(|| {
            self.names += 1;
            format!("point {}", self.names)
        });
        let Some(store) = self.store.as_mut() else {
            return;
        };
        let segments = store.log_segments();
        let done = store.checkpoint(keep.as_deref());
        self.note(format!(
            "checkpoint {keep:?}: {:?}",
            done.as_ref()
                .map(|d| d.entry.index)
                .map_err(|e| e.to_string())
        ));
        let store = self.store.as_mut().expect("open");
        match done {
            Ok(done) => {
                self.reached.checkpoints += 1;
                self.reached.retired += done.retired;
                self.reached.freed += done.freed;
                assert!(store.log_segments().first >= segments.first, "seed {seed}");
                if let Some(name) = keep {
                    self.reached.kept += 1;
                    let number = done.written.number;
                    let step = self.sim.steps();
                    let since = store
                        .journal
                        .incidents()
                        .last()
                        .map_or(0, |i| i.number)
                        .max(self.acknowledged.last().map_or(0, |i| i.number))
                        + 1;
                    self.points
                        .insert(name, (self.published.clone(), number, step, since));
                }
            }
            Err(CheckpointFailed::Refused(_)) => {}
            Err(CheckpointFailed::NoSpace(_)) if store.stopped().is_none() => {}
            Err(
                CheckpointFailed::Failed(_)
                | CheckpointFailed::Stopped(_)
                | CheckpointFailed::NoSpace(_),
            ) => {
                self.reached.stopped_after_failure += 1;
                let power_loss = self.plan.below(2) == 0;
                self.stop(power_loss);
            }
        }
    }

    fn drop_point(&mut self) {
        let Some(name) = self.points.keys().next().cloned() else {
            return;
        };
        let Some(store) = self.store.as_mut() else {
            return;
        };
        if store.drop_restore_point(&name).is_ok() {
            self.points.remove(&name);
            self.reached.dropped += 1;
        }
    }

    fn read_point(&mut self) {
        if self.lying {
            return;
        }
        let Some((name, (model, _, _, _))) = self.points.iter().next() else {
            return;
        };
        let Some(store) = &self.store else { return };
        let view = match store.restore_point(name) {
            Ok(view) => view,
            Err(WriteError::Unreadable(e)) => {
                // The restore point's table of roots did not read back.
                self.read_failed(e.to_string());
                return;
            }
            Err(e) => panic!("seed {}: restore point {name}: {e}", self.seed),
        };
        let result = compare(&view, model, "a restore point");
        self.reached.restore_reads += 1;
        if let Err(why) = result {
            self.read_failed(why);
        }
    }

    /// The end of a run: no faults, a stop, and the whole state again.
    fn finish(mut self, reached: &mut Reached) {
        self.sim.set_rates(Rates::default());
        self.rates = Rates::default();
        if self.store.is_some() {
            self.stop(false);
        }
        // Without faults the store opens, unless the device made it
        // unopenable earlier for a reason it explains.
        if !self.unopenable {
            assert!(
                self.open(),
                "seed {}: the last open, without faults",
                self.seed
            );
            self.check_published("at the end");
        }
        for (fault, n) in self.sim.fired() {
            *self.reached.fired.entry(fault).or_default() += n;
        }
        add(reached, std::mem::take(&mut self.reached));
    }
}

/// Damage the newest copy of `state` on `sim`'s device (by its number,
/// format section 1.1): the next open passes it over. Says which slot.
pub(crate) fn damage_newest_state(sim: &Sim) -> usize {
    let state = sim
        .image()
        .into_iter()
        .find(|(p, _)| p == crate::state::FILE)
        .and_then(|(_, b)| b)
        .unwrap();
    let number = |slot: usize| {
        let at = slot * crate::state::SLOT + 16;
        u64::from_le_bytes(state[at..at + 8].try_into().unwrap())
    };
    let newest = usize::from(number(1) > number(0));
    sim.damage(
        crate::state::FILE,
        (newest * crate::state::SLOT + 40) as u64,
        4,
    )
    .unwrap();
    newest
}

fn add(into: &mut Reached, from: Reached) {
    macro_rules! sum {
        ($($f:ident),*) => { $( into.$f += from.$f; )* };
    }
    sum!(
        appended,
        flushes,
        published,
        several_in_a_flush,
        extended,
        views,
        held_view_checks,
        checkpoints,
        refused_checkpoints,
        kept,
        restore_reads,
        dropped,
        retired,
        freed,
        checkpoint_needed,
        full,
        stopped_after_failure,
        stops,
        power_losses,
        opens,
        replayed,
        passed_over_checkpoints,
        damage_accepted,
        unreadable_given_up,
        unreadable_ends,
        passed_over_state,
        last_batch_may_be_lost,
        damaged_reads,
        ended_unopenable,
        space_freed,
        fallback_reported,
        chain_reported,
        chain_damaged,
        chain_excused,
        groups_closed,
        groups_discarded_by_a_restart,
        groups_published,
        parts_spanning_chunks,
        refused,
        discards_left_by_a_failed_start,
        acknowledged,
        journal_damaged
    );
    into.most_groups_open = into.most_groups_open.max(from.most_groups_open);
    for (k, n) in from.incidents {
        *into.incidents.entry(k).or_default() += n;
    }
    for (k, n) in from.kinds {
        *into.kinds.entry(k).or_default() += n;
    }
    for (k, n) in from.fired {
        *into.fired.entry(k).or_default() += n;
    }
}

/// The faults the store answers for (honest device).
const FAULTS: Rates = Rates {
    crash: 400,
    fail_flush: 300,
    fail_write: 400,
    no_space: 500,
    fail_read: 300,
    damage: 3000,
    misplace: 0,
    lose_write: 0,
    writeback: 40,
};

fn run_seeds(seeds: &[u64], steps: u64) -> Reached {
    let mut reached = Reached::default();
    for &seed in seeds {
        let mut run = Run::new(seed, FAULTS);
        for _ in 0..steps {
            if !run.step() {
                break;
            }
        }
        run.finish(&mut reached);
    }
    reached
}

#[test]
fn the_store_survives_drawn_faults_against_the_model() {
    let seeds = seeds(24);
    let reached = run_seeds(&seeds, 150);
    eprintln!("{reached:?}");
    if seeds.len() >= 24 {
        for (what, n) in [
            ("appended", reached.appended),
            ("flushes", reached.flushes),
            ("several in a flush", reached.several_in_a_flush),
            ("extended reservations", reached.extended),
            ("views", reached.views),
            ("held view checks", reached.held_view_checks),
            ("checkpoints", reached.checkpoints),
            (
                "checkpoints refused with entries waiting",
                reached.refused_checkpoints,
            ),
            ("restore points kept", reached.kept),
            ("restore points read", reached.restore_reads),
            ("restore points dropped", reached.dropped),
            ("segments retired", reached.retired),
            ("stops after a failure", reached.stopped_after_failure),
            ("stops", reached.stops),
            ("power losses", reached.power_losses),
            ("entries replayed", reached.replayed),
            ("pages freed", reached.freed),
            ("refusals for a checkpoint", reached.checkpoint_needed),
            ("refusals for a full disk", reached.full),
            ("losses accepted after damage", reached.damage_accepted),
            ("unreadable ends given up", reached.unreadable_given_up),
            ("copies of state passed over", reached.passed_over_state),
            ("last batches reported lost", reached.last_batch_may_be_lost),
            (
                "chains before the start reported damaged",
                reached.chain_damaged,
            ),
            (
                "reads failed before the start reported",
                reached.chain_reported,
            ),
            (
                "older checkpoints reported unable to replay",
                reached.fallback_reported,
            ),
            ("acknowledgements", reached.acknowledged),
            ("groups closed", reached.groups_closed),
            (
                "groups discarded by a restart",
                reached.groups_discarded_by_a_restart,
            ),
            ("new files published", reached.groups_published),
            (
                "parts spanning staging chunks",
                reached.parts_spanning_chunks,
            ),
            (
                "more than three groups open",
                reached.most_groups_open.saturating_sub(3),
            ),
            ("entries refused as the model refuses them", reached.refused),
        ] {
            assert!(n > 0, "no {what}: {reached:?}");
        }
        // Every give-up path recorded first, and reported.
        for path in [
            "page file damage given up by the store",
            "page file reads given up by the administrator",
            "log damage accepted",
            "unreadable ends given up",
            "last batches possibly lost",
        ] {
            assert!(
                reached.incidents.get(path).copied().unwrap_or(0) > 0,
                "no {path}: {reached:?}"
            );
        }
        for kind in Kind::ALL {
            assert!(
                reached.kinds.get(&kind.code()).copied().unwrap_or(0) > 0,
                "no {kind:?}: {reached:?}"
            );
        }
    }
}

/// A device that misplaces or drops writes it reported done: the store's
/// guarantees do not hold (section 6.12, "What is not found"), and every
/// call still returns, typed, with no panic.
#[test]
fn the_store_returns_typed_answers_on_a_lying_device() {
    let rates = Rates {
        misplace: 300,
        lose_write: 300,
        ..FAULTS
    };
    let mut reached = Reached::default();
    for seed in seeds(12) {
        let mut run = Run::new(seed, rates);
        for _ in 0..150 {
            if !run.step() {
                break;
            }
        }
        run.finish(&mut reached);
    }
    eprintln!("{reached:?}");
    assert!(reached.fired.get(&Fault::LoseWrite).copied().unwrap_or(0) > 0);
}

/// A fixed script that does every operation of the store, with a crash
/// placed at each of its steps in turn, each settled three ways: what was
/// published is there after the next open, exactly, and nothing else is.
#[test]
fn the_store_survives_a_crash_at_every_step() {
    fn script(sim: &Sim, record: &mut Vec<Built>, acked: &mut usize) -> Result<(), String> {
        let fs: Arc<dyn Fs> = Arc::new(sim.fs());
        let (mut store, opened) = match Store::open(fs.clone(), CONFIG) {
            Ok(opened) => opened,
            Err(OpenError::Start(failed)) if failed.written.is_some() => {
                let StartFailed { written, error, .. } = *failed;
                let (at, payload) = written.expect("written");
                // The start's entry reached the log: it may be durable.
                record.truncate(at.index as usize - 1);
                let prev = record.last().map_or(Position::START, |b| Position {
                    index: b.index,
                    term: b.term,
                    hash: b.hash,
                });
                record.push(Built::new(&prev, at.term, 0, &payload));
                return Err(error.to_string());
            }
            Err(e) => return Err(e.to_string()),
        };
        record.truncate(opened.recovered.index as usize);
        let start = Built::new(
            &opened.recovered,
            store.term(),
            0,
            &Payload::Session(SessionEvent::Started {
                server: store.server(),
                count: opened.start_count,
            }),
        );
        record.push(start);
        *acked = record.len();
        let mut model = model_at(record, record.len() as u64, None);
        let file = match model.files.keys().next() {
            Some(id) => *id,
            None => {
                let id = store.next_index();
                let payload = Payload::File(FileEvent::Added {
                    name: b"f".to_vec(),
                    flags: 0,
                    page0: Vec::new(),
                });
                let built = Built::new(&model.applied, store.term(), id, &payload);
                store.append(id, &payload).map_err(|e| e.to_string())?;
                model.apply(&built.entry()).unwrap();
                record.push(built);
                id
            }
        };
        let mut views = Vec::new();
        for round in 0..3u8 {
            for i in 0..3u8 {
                let payload = put(&[round, i], &[i; 300]);
                let built = Built::new(&model.applied, store.term(), file, &payload);
                store.append(file, &payload).map_err(|e| e.to_string())?;
                model.apply(&built.entry()).unwrap();
                record.push(built);
            }
            store.flush().map_err(|e| e.to_string())?;
            *acked = record.len();
            let view = store.view().map_err(|e| e.to_string())?;
            views.push((view, model.clone()));
            let keep = (round == 1).then_some("kept");
            store.checkpoint(keep).map_err(|e| e.to_string())?;
            for (view, at) in &views {
                compare(view, at, "a view held").map_err(|e| e.to_string())?;
            }
        }
        if store.restore_points().iter().any(|rp| rp.name == "kept") {
            store
                .drop_restore_point("kept")
                .map_err(|e| e.to_string())?;
        }
        // The checkpoint that lets the dropped point go is of an entry of
        // its own: a single server takes no second checkpoint of the
        // newest one's entry (review of #1872, round 5, finding 2).
        let payload = put(&[3, 0], &[3; 300]);
        let built = Built::new(&model.applied, store.term(), file, &payload);
        store.append(file, &payload).map_err(|e| e.to_string())?;
        model.apply(&built.entry()).unwrap();
        record.push(built);
        store.flush().map_err(|e| e.to_string())?;
        *acked = record.len();
        store.checkpoint(None).map_err(|e| e.to_string())?;
        Ok(())
    }
    // A store made, with its first start's entry, which the record holds.
    let setup = |sim: &Sim| -> Vec<Built> {
        let (store, opened) = made(sim);
        let start = Built::new(
            &Position::START,
            store.term(),
            0,
            &Payload::Session(SessionEvent::Started {
                server: store.server(),
                count: opened.start_count,
            }),
        );
        assert_eq!(start.hash, opened.started.hash);
        drop(store);
        sim.restart();
        vec![start]
    };
    let base = {
        let sim = Sim::new(40);
        let mut record = setup(&sim);
        let begin = sim.steps();
        let mut acked = 0;
        script(&sim, &mut record, &mut acked).unwrap();
        (begin, sim.steps())
    };
    let mut crashes = 0;
    for step in base.0 + 1..=base.1 {
        let step = step - base.0;
        for fates in [Fates::KeepAll, Fates::LoseAll, Fates::Drawn] {
            let sim = Sim::new(40);
            let mut record = setup(&sim);
            let mut acked = record.len();
            sim.set_crash_fates(fates);
            sim.place(sim.steps() + step, Fault::Crash);
            if script(&sim, &mut record, &mut acked).is_ok() {
                continue;
            }
            crashes += 1;
            let what = format!("crash at step {step}, {fates:?}");
            sim.restart();
            let (store, opened) =
                Store::open(Arc::new(sim.fs()), CONFIG).unwrap_or_else(|e| panic!("{what}: {e}"));
            let durable = opened.recovered.index as usize;
            assert!(durable >= acked, "{what}: {durable} < {acked}");
            assert!(durable <= record.len(), "{what}");
            record.truncate(durable);
            let model = model_at(&record, durable as u64, None);
            let mut model = model;
            let start = Built::new(
                &opened.recovered,
                store.term(),
                0,
                &Payload::Session(SessionEvent::Started {
                    server: store.server(),
                    count: opened.start_count,
                }),
            );
            model.apply(&start.entry()).unwrap();
            compare(&store.view().unwrap(), &model, &what).unwrap();
        }
    }
    assert!(crashes > 0);
}

/// How a group's life in [`a_group_survives_a_crash_at_every_step`] ends.
#[derive(Clone, Copy, Debug)]
enum Ending {
    /// A staged group closed.
    Close,
    /// A staged group discarded.
    Discard,
    /// A group making a new file published.
    Publish,
    /// A group making a new file discarded.
    DiscardNew,
}

/// One group's life (section 6.9), of each kind, with a crash placed at
/// each of its steps in turn, settled as drawn: the group opened with a
/// part (a staged group's, or a new file's and its first part), a change
/// beside it, a flush, a checkpoint with the group open, a part over two
/// staging chunks and a batch, a flush, and the group closed (or the new
/// file published) or discarded, flushed and checkpointed. After any stop
/// the store answers as the model at its durable entry with the open's
/// discard taken; no view, at any point, shows a part of the group or the
/// file it is making; and nothing stays held for it, and no tree of it is
/// left, across a second reopen too.
#[test]
fn a_group_survives_a_crash_at_every_step() {
    group_crashed_at_every_step(false);
}

#[test]
#[ignore = "long: every step of a group's life, closed and discarded, each settled three ways (about 2 minutes in debug)"]
fn long_a_group_survives_a_crash_at_every_step() {
    group_crashed_at_every_step(true);
}

fn group_crashed_at_every_step(every_fate: bool) {
    fn script(
        sim: &Sim,
        record: &mut Vec<Built>,
        acked: &mut usize,
        ending: Ending,
    ) -> Result<(), String> {
        let fs: Arc<dyn Fs> = Arc::new(sim.fs());
        let (mut store, opened) = match Store::open(fs, CONFIG) {
            Ok(opened) => opened,
            Err(OpenError::Start(failed)) if failed.written.is_some() => {
                let StartFailed { written, error, .. } = *failed;
                let (at, payload) = written.expect("written");
                record.truncate(at.index as usize - 1);
                let prev = record.last().map_or(Position::START, |b| Position {
                    index: b.index,
                    term: b.term,
                    hash: b.hash,
                });
                record.push(Built::new(&prev, at.term, 0, &payload));
                return Err(error.to_string());
            }
            Err(e) => return Err(e.to_string()),
        };
        assert!(opened.discarded.is_none(), "no group was open");
        record.truncate(opened.recovered.index as usize);
        record.push(Built::new(
            &opened.recovered,
            store.term(),
            0,
            &Payload::Session(SessionEvent::Started {
                server: store.server(),
                count: opened.start_count,
            }),
        ));
        *acked = record.len();
        let mut model = model_at(record, record.len() as u64, None);
        fn append(
            store: &mut Store,
            model: &mut Model,
            record: &mut Vec<Built>,
            file: u64,
            payload: Payload,
        ) -> Result<(), String> {
            let built = Built::new(&model.applied, store.term(), file, &payload);
            store.append(file, &payload).map_err(|e| e.to_string())?;
            model.apply(&built.entry()).unwrap();
            record.push(built);
            Ok(())
        }
        fn flushed(store: &mut Store, model: &Model) -> Result<(), String> {
            store.flush().map_err(|e| e.to_string())?;
            let view = store.view().map_err(|e| e.to_string())?;
            compare(&view, model, "a view").map_err(|e| e.to_string())
        }
        let file = store.next_index();
        let added = Payload::File(FileEvent::Added {
            name: b"f".to_vec(),
            flags: 0,
            page0: Vec::new(),
        });
        append(&mut store, &mut model, record, file, added)?;
        append(&mut store, &mut model, record, file, put(b"a", &[1; 300]))?;
        let group = store.next_index();
        let new_file = matches!(ending, Ending::Publish | Ending::DiscardNew);
        // The file the parts change: the existing one, or the new one.
        let parts_in = if new_file { group } else { file };
        let declared = vec![b"g".to_vec()];
        let at = |i: u8| vec![b"g".to_vec(), vec![i]];
        let part = |step: Step, edits: Vec<Edit>| {
            Payload::Change(Change {
                group: Some(Group { id: group, step }),
                edits,
                ..Change::default()
            })
        };
        let first = vec![Edit::leaf(at(0), vec![2; 300])];
        if new_file {
            let open = Payload::Group(GroupEvent::NewFile);
            append(&mut store, &mut model, record, group, open)?;
            append(
                &mut store,
                &mut model,
                record,
                group,
                part(Step::Part, first),
            )?;
        } else {
            let open = part(
                Step::Open(vec![GroupPath {
                    file,
                    path: declared.clone(),
                }]),
                first,
            );
            append(&mut store, &mut model, record, file, open)?;
        }
        append(&mut store, &mut model, record, file, put(b"b", &[3; 300]))?;
        flushed(&mut store, &model)?;
        *acked = record.len();
        store.checkpoint(None).map_err(|e| e.to_string())?;
        // A value past a staging chunk: two chunks.
        let spill = part(Step::Part, vec![Edit::leaf(at(1), vec![4; 20_000])]);
        append(&mut store, &mut model, record, parts_in, spill)?;
        let batch = part(
            Step::Part,
            (2..60u8)
                .map(|i| Edit::leaf(at(i), vec![i; 200]))
                .chain([Edit::delete(at(0))])
                .collect(),
        );
        append(&mut store, &mut model, record, parts_in, batch)?;
        flushed(&mut store, &model)?;
        *acked = record.len();
        match ending {
            Ending::Publish => {
                let publish = GroupEvent::Publish {
                    id: group,
                    name: b"made".to_vec(),
                    flags: 0,
                    page0: vec![5; 40],
                };
                append(
                    &mut store,
                    &mut model,
                    record,
                    group,
                    Payload::Group(publish),
                )?
            }
            Ending::Close => append(
                &mut store,
                &mut model,
                record,
                file,
                part(Step::Close, Vec::new()),
            )?,
            Ending::Discard | Ending::DiscardNew => append(
                &mut store,
                &mut model,
                record,
                0,
                Payload::Group(GroupEvent::Discard { id: group }),
            )?,
        }
        flushed(&mut store, &model)?;
        *acked = record.len();
        store.checkpoint(None).map_err(|e| e.to_string())?;
        Ok(())
    }
    let setup = |sim: &Sim| -> Vec<Built> {
        let (store, opened) = made(sim);
        let start = Built::new(
            &Position::START,
            store.term(),
            0,
            &Payload::Session(SessionEvent::Started {
                server: store.server(),
                count: opened.start_count,
            }),
        );
        drop(store);
        sim.restart();
        vec![start]
    };
    // After a stop: the model at the durable entry, the open's `empty`
    // entry when a group was open, and its start; nothing held, no staging
    // tree.
    let settled = |store: &Store, opened: &Opened, record: &[Built], what: &str| {
        let durable = opened.recovered.index;
        let mut model = model_at(record, durable, None);
        let mut prev = opened.recovered;
        match (model.groups.is_empty(), opened.discarded) {
            (true, None) => {}
            (false, Some(at)) => {
                let empty = Built::new(&prev, store.term(), 0, &Payload::Empty);
                assert_eq!(empty.hash, at.hash, "{what}: the open's empty entry");
                model.apply(&empty.entry()).unwrap();
                prev = at;
            }
            (open, discarded) => {
                panic!("{what}: groups open {}, discarded {discarded:?}", !open)
            }
        }
        assert!(model.groups.is_empty(), "{what}");
        let start = Built::new(
            &prev,
            store.term(),
            0,
            &Payload::Session(SessionEvent::Started {
                server: store.server(),
                count: opened.start_count,
            }),
        );
        assert_eq!(start.hash, opened.started.hash, "{what}: the start's entry");
        model.apply(&start.entry()).unwrap();
        compare(&store.view().unwrap(), &model, what).unwrap();
        let space = store.space();
        assert_eq!((space.groups, space.promised), (0, 0), "{what}: held");
        // No staging tree, and no file a group was making, is left.
        assert!(
            crate::page::PageStore::trees(&*store.pages)
                .iter()
                .all(|(name, _)| match TreeId::from_name(name.as_bytes()) {
                    Some(TreeId::Store) => true,
                    Some(TreeId::File(id)) => model.files.contains_key(&id),
                    _ => false,
                }),
            "{what}: a group's tree left"
        );
        model
    };
    for ending in [
        Ending::Close,
        Ending::Discard,
        Ending::Publish,
        Ending::DiscardNew,
    ] {
        let base = {
            let sim = Sim::new(41);
            let mut record = setup(&sim);
            let begin = sim.steps();
            let mut acked = 0;
            script(&sim, &mut record, &mut acked, ending).unwrap();
            (begin, sim.steps())
        };
        let (mut crashes, mut left_open) = (0, 0);
        for step in base.0 + 1..=base.1 {
            let step = step - base.0;
            let fates: &[Fates] = if every_fate {
                &[Fates::KeepAll, Fates::LoseAll, Fates::Drawn]
            } else {
                &[Fates::Drawn]
            };
            for &fates in fates {
                let sim = Sim::new(41);
                let mut record = setup(&sim);
                let mut acked = record.len();
                sim.set_crash_fates(fates);
                sim.place(sim.steps() + step, Fault::Crash);
                if script(&sim, &mut record, &mut acked, ending).is_ok() {
                    continue;
                }
                crashes += 1;
                let what = format!("{ending:?}: crash at step {step}, {fates:?}");
                let (store, opened) = reopened(&sim).unwrap_or_else(|e| panic!("{what}: {e}"));
                let durable = opened.recovered.index as usize;
                assert!(durable >= acked, "{what}: {durable} < {acked}");
                assert!(durable <= record.len(), "{what}");
                record.truncate(durable);
                left_open += u64::from(opened.discarded.is_some());
                settled(&store, &opened, &record, &what);
                // Opened again: the discard is durable, nothing to hold.
                drop(store);
                let (store, again) = reopened(&sim).unwrap_or_else(|e| panic!("{what}: {e}"));
                assert!(again.discarded.is_none(), "{what}: discarded twice");
                let space = store.space();
                assert_eq!((space.groups, space.promised), (0, 0), "{what}: held again");
            }
        }
        eprintln!("{ending:?}: {crashes} crashes, {left_open} opens discarded the group");
        assert!(crashes > 0 && left_open > 0, "{ending:?}");
    }
}

/// A group left open, and a replay that leaves the pages waiting for a
/// checkpoint past their budget: the open's `empty` entry is refused for
/// a checkpoint, and the open checkpoints the recovered version and
/// appends it again, as it does for its start's entry, rather than fail
/// at every open (the long drawn test found that, seed 150).
#[test]
fn a_restart_discards_groups_when_the_replay_leaves_pages_past_their_budget() {
    let sim = Sim::new(43);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    store.flush().unwrap();
    store.checkpoint(None).unwrap();
    let open = Payload::Change(Change {
        group: Some(Group {
            id: store.next_index(),
            step: Step::Open(vec![GroupPath {
                file,
                path: vec![b"g".to_vec()],
            }]),
        }),
        edits: vec![Edit::leaf(vec![b"g".to_vec(), vec![0]], vec![1; 300])],
        ..Change::default()
    });
    store.append(file, &open).unwrap();
    // Changes beside the group, each flushed, until the budget refuses
    // one.
    for i in 0u16.. {
        match store.append(file, &put(&i.to_be_bytes(), &[2; 3000])) {
            Ok(_) => {
                store.flush().unwrap();
            }
            Err(WriteError::CheckpointNeeded(_)) => break,
            Err(e) => panic!("change {i}: {e}"),
        }
    }
    store.flush().unwrap();
    assert!(store.space().dirty >= CONFIG.pages.dirty_budget);
    drop(store);
    let (store, opened) = reopened(&sim).unwrap();
    assert!(opened.discarded.is_some());
    assert!(opened.replay_checkpoints > 0, "{opened:?}");
    assert!(StoreTree::of(&*store.pages)
        .unwrap()
        .groups()
        .unwrap()
        .is_empty());
    let space = store.space();
    assert_eq!((space.groups, space.promised), (0, 0));
}

/// Review of #796, finding 1: a discard never fails for space. A group
/// left open in a checkpoint, a disk that cannot grow, older versions kept
/// by a restore point, and no reserve: what is free outside the group's
/// hold cannot fund an ordinary reservation, and the open's `empty` entry
/// takes the hold it is about to release instead.
#[test]
fn a_restart_discards_a_group_on_a_disk_that_cannot_grow() {
    const TIGHT: Config = Config {
        log: CONFIG.log,
        pages: pagefile::Config {
            reserve: 0,
            ..CONFIG.pages
        },
    };
    let sim = Sim::new(44);
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    let (mut store, _) = Store::create(fs.clone(), &sim.random(), TIGHT).unwrap();
    let file = add_file(&mut store, "f");
    store.flush().unwrap();
    store.checkpoint(Some("kept")).unwrap();
    let open = Payload::Change(Change {
        group: Some(Group {
            id: store.next_index(),
            step: Step::Open(vec![GroupPath {
                file,
                path: vec![b"g".to_vec()],
            }]),
        }),
        edits: vec![Edit::leaf(vec![b"g".to_vec(), vec![0]], vec![1; 300])],
        ..Change::default()
    });
    store.append(file, &open).unwrap();
    store.flush().unwrap();
    let used: u64 = sim
        .image()
        .iter()
        .map(|(_, b)| b.as_ref().map_or(0, |b| b.len() as u64))
        .sum();
    sim.set_capacity(used + (256 << 10));
    // Changes beside the group, each flushed and checkpointed as a restore
    // point, so that every version stays and no reclaim makes room, until
    // the disk refuses one.
    let mut full = false;
    for i in 0u16..2000 {
        match store.append(file, &put(&i.to_be_bytes(), &[2; 3000])) {
            Ok(_) => {}
            Err(WriteError::Full(_) | WriteError::Log(_) | WriteError::CheckpointNeeded(_)) => {
                full = true;
                break;
            }
            Err(e) => panic!("change {i}: {e}"),
        }
        store.flush().unwrap();
        if store.checkpoint(Some(&format!("p{i}"))).is_err() {
            full = true;
            break;
        }
    }
    assert!(full, "the disk never filled");
    assert!(store.space().groups > 0);
    drop(store);
    let (store, opened) = reopened_with(&sim, TIGHT).unwrap_or_else(|e| panic!("{e}"));
    assert!(opened.discarded.is_some());
    let space = store.space();
    assert_eq!((space.groups, space.promised), (0, 0));
    assert!(StoreTree::of(&*store.pages)
        .unwrap()
        .groups()
        .unwrap()
        .is_empty());
}

/// What [`ending_entries_find_room_at_a_full_segments_end`] does at the
/// log's end once it is full.
#[derive(Clone, Copy, Debug)]
enum AtTheEnd {
    /// Each group discarded by an entry, then a restart.
    Discard,
    /// A staged group's close and the new file's publication, each refused
    /// for the disk, then every discard and a restart.
    CloseOrPublish,
    /// A restart with every group still open: one `empty` entry.
    Restart,
}

/// Review of #796, round 2, finding 2 (and point 6): an entry that only
/// gives back can always be appended. Two staged groups and a new file
/// group open; the log's segment filled with changes beside them until no
/// ordinary entry fits, on a disk that cannot grow, with the segments
/// since the last checkpoint all still needed. The discards, or a
/// restart's `empty` entry for all three groups and its start's entry,
/// take the room the log kept. A staged close and a publication, which are
/// not among them, are refused for the disk with nothing changed, and so
/// is a caller's start of another server (review of #796, round 3); the
/// discards run after them.
#[test]
fn ending_entries_find_room_at_a_full_segments_end() {
    for end in [
        AtTheEnd::Discard,
        AtTheEnd::CloseOrPublish,
        AtTheEnd::Restart,
    ] {
        let what = format!("{end:?}");
        let sim = Sim::new(47);
        let (mut store, _) = made(&sim);
        let file = add_file(&mut store, "f");
        store.flush().unwrap();
        store.checkpoint(None).unwrap();
        let mut groups = Vec::new();
        for k in 0..2u8 {
            let id = store.next_index();
            let open = Payload::Change(Change {
                group: Some(Group {
                    id,
                    step: Step::Open(vec![GroupPath {
                        file,
                        path: vec![vec![b'g', k]],
                    }]),
                }),
                edits: vec![Edit::leaf(vec![vec![b'g', k], vec![0]], vec![1; 300])],
                ..Change::default()
            });
            store.append(file, &open).unwrap();
            groups.push(id);
        }
        let made_file = store.next_index();
        store
            .append(made_file, &Payload::Group(GroupEvent::NewFile))
            .unwrap();
        let part = Payload::Change(Change {
            group: Some(Group {
                id: made_file,
                step: Step::Part,
            }),
            edits: vec![Edit::leaf(vec![b"r".to_vec()], vec![2; 300])],
            ..Change::default()
        });
        store.append(made_file, &part).unwrap();
        groups.push(made_file);
        store.flush().unwrap();
        let used: u64 = sim
            .image()
            .iter()
            .map(|(_, b)| b.as_ref().map_or(0, |b| b.len() as u64))
            .sum();
        sim.set_capacity(used);
        // Changes beside the groups, each a notice of decreasing size, each
        // flushed, until not even one without a notice fits.
        let mut sizes = vec![8000usize, 1000, 100, 10, 0].into_iter();
        let mut size = sizes.next();
        while let Some(n) = size {
            let change = Payload::Change(Change {
                notices: vec![vec![3; n]],
                ..Change::default()
            });
            match store.append(file, &change) {
                Ok(_) => store
                    .flush()
                    .map(drop)
                    .unwrap_or_else(|e| panic!("{what}: {e}")),
                Err(WriteError::Log(LogError::NoSpace(_))) => size = sizes.next(),
                Err(e) => panic!("{what}: a change beside: {e}"),
            }
        }
        // Entries that are not the open's own and do not only give back
        // leave the kept room: refused for the disk, nothing changed.
        let refused = |store: &mut Store, file: u64, payload: &Payload, which: &str| {
            let before = (store.next_index(), store.space().groups);
            match store.append(file, payload) {
                Err(WriteError::Log(LogError::NoSpace(_))) => {}
                other => panic!("{what}: {which}: {other:?}"),
            }
            assert_eq!(
                (store.next_index(), store.space().groups),
                before,
                "{what}: {which}"
            );
        };
        let start = Payload::Session(SessionEvent::Started {
            server: SERVERS[1],
            count: 1,
        });
        refused(&mut store, 0, &start, "another server's start");
        match end {
            AtTheEnd::Discard => {
                for id in &groups {
                    let discard = Payload::Group(GroupEvent::Discard { id: *id });
                    store
                        .append(0, &discard)
                        .unwrap_or_else(|e| panic!("{what}: the discard of {id}: {e}"));
                    store.flush().unwrap();
                }
            }
            AtTheEnd::CloseOrPublish => {
                let close = Payload::Change(Change {
                    group: Some(Group {
                        id: groups[0],
                        step: Step::Close,
                    }),
                    ..Change::default()
                });
                refused(&mut store, file, &close, "the staged close");
                let publish = Payload::Group(GroupEvent::Publish {
                    id: made_file,
                    name: b"made".to_vec(),
                    flags: 0,
                    page0: Vec::new(),
                });
                refused(&mut store, made_file, &publish, "the publication");
                for id in &groups {
                    let discard = Payload::Group(GroupEvent::Discard { id: *id });
                    store
                        .append(0, &discard)
                        .unwrap_or_else(|e| panic!("{what}: the discard of {id}: {e}"));
                    store.flush().unwrap();
                }
            }
            AtTheEnd::Restart => {}
        }
        let open_before = StoreTree::of(&*store.pages)
            .unwrap()
            .groups()
            .unwrap()
            .len();
        drop(store);
        let (store, opened) = reopened(&sim).unwrap_or_else(|e| panic!("{what}: the open: {e}"));
        assert_eq!(opened.discarded.is_some(), open_before > 0, "{what}");
        assert!(
            StoreTree::of(&*store.pages)
                .unwrap()
                .groups()
                .unwrap()
                .is_empty(),
            "{what}"
        );
        assert_eq!(store.space().groups, 0, "{what}");
    }
}

/// Review of #796, finding 2: an entry that ends a group, which takes what
/// the group holds as its reservation, is judged by the budget of pages
/// waiting for a checkpoint as any entry is: with the budget filled beside
/// an open group, its close is refused until a checkpoint, and then taken.
#[test]
fn a_close_waits_for_a_checkpoint_as_any_entry_does() {
    let sim = Sim::new(46);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    store.flush().unwrap();
    store.checkpoint(None).unwrap();
    let group = store.next_index();
    let part = |step: Step, edits: Vec<Edit>| {
        Payload::Change(Change {
            group: Some(Group { id: group, step }),
            edits,
            ..Change::default()
        })
    };
    let open = part(
        Step::Open(vec![GroupPath {
            file,
            path: vec![b"g".to_vec()],
        }]),
        vec![Edit::leaf(vec![b"g".to_vec(), vec![0]], vec![1; 300])],
    );
    store.append(file, &open).unwrap();
    store.flush().unwrap();
    for i in 0u16.. {
        match store.append(file, &put(&i.to_be_bytes(), &[2; 3000])) {
            Ok(_) => store.flush().map(drop).unwrap(),
            Err(WriteError::CheckpointNeeded(_)) => break,
            Err(e) => panic!("change {i}: {e}"),
        }
    }
    let close = part(Step::Close, Vec::new());
    let held = store.space().groups;
    match store.append(file, &close) {
        Err(WriteError::CheckpointNeeded(_)) => {}
        other => panic!("the close, past the budget: {other:?}"),
    }
    assert_eq!(store.space().groups, held, "the hold stays the group's");
    store.checkpoint(None).unwrap();
    store.append(file, &close).unwrap();
    store.flush().unwrap();
    assert_eq!(store.space().groups, 0);
}

/// Review of #796, finding 4: an open whose `empty` entry the log took and
/// flushed, and whose start's entry then needed a checkpoint that failed,
/// says the `empty` entry is in the log and not the start's; the next open
/// finds it durable. The store's tree is grown past one leaf, so that the
/// group's rows are on a leaf of their own, which only the `empty` entry
/// changes after the checkpoint; the changes before the stop, one new page
/// each, leave the replay one page under the budget of pages waiting for a
/// checkpoint, and the page file's first write after its open fails.
#[test]
fn a_failed_start_says_when_its_empty_entry_alone_is_in_the_log() {
    let mut found = None;
    'search: for n in 0..60u16 {
        for k in 4..8u64 {
            let sim = Sim::new(45);
            let flaky = Flaky::new(&sim);
            let fs: Arc<dyn Fs> = Arc::new(flaky.clone());
            let (mut store, _) = Store::create(fs.clone(), &sim.random(), CONFIG).unwrap();
            for i in 0..40u8 {
                add_file(&mut store, &format!("{i:0>300}"));
                store.flush().unwrap();
                if i % 8 == 7 {
                    store.checkpoint(None).unwrap();
                }
            }
            let file = add_file(&mut store, "f");
            let open = Payload::Change(Change {
                group: Some(Group {
                    id: store.next_index(),
                    step: Step::Open(vec![GroupPath {
                        file,
                        path: vec![b"g".to_vec()],
                    }]),
                }),
                edits: vec![Edit::leaf(vec![b"g".to_vec(), vec![0]], vec![1; 300])],
                ..Change::default()
            });
            store.append(file, &open).unwrap();
            store.flush().unwrap();
            store.checkpoint(None).unwrap();
            for i in 0..n {
                if store
                    .append(file, &put(&i.to_be_bytes(), &[2; 5000]))
                    .is_err()
                {
                    break 'search;
                }
                store.flush().unwrap();
            }
            drop(store);
            *flaky.fail_writes.lock().unwrap() =
                Some((pagefile::FILE.to_owned(), k, ErrorKind::Write));
            sim.restart();
            let failed = Store::open(fs.clone(), CONFIG);
            *flaky.fail_writes.lock().unwrap() = None;
            let Err(OpenError::Start(failed)) = failed else {
                continue;
            };
            if let (Some(discarded), None) = (failed.discarded, &failed.written) {
                found = Some((sim, fs, discarded));
                break 'search;
            }
        }
    }
    let (sim, fs, discarded) = found.expect("an open that failed after its empty entry alone");
    sim.restart();
    let (store, opened) = Store::open(fs, CONFIG).unwrap();
    assert_eq!(opened.recovered, discarded, "the empty entry, durable");
    assert!(opened.discarded.is_none());
    assert_eq!(store.space().groups, 0);
}

/// A group left open by every stop, through checkpoints and reopens: each
/// open discards it, gives back what its parts held and its staging pages,
/// and the page file does not grow from cycle to cycle.
#[test]
fn groups_left_open_by_restarts_take_no_space() {
    let sim = Sim::new(42);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    let mut ends = Vec::new();
    for cycle in 0..12u8 {
        let group = store.next_index();
        let edits = (0..40u8)
            .map(|i| Edit::leaf(vec![b"g".to_vec(), vec![i]], vec![cycle; 400]))
            .collect();
        let open = Payload::Change(Change {
            group: Some(Group {
                id: group,
                step: Step::Open(vec![GroupPath {
                    file,
                    path: vec![b"g".to_vec()],
                }]),
            }),
            edits,
            ..Change::default()
        });
        store.append(file, &open).unwrap();
        store.flush().unwrap();
        assert!(store.space().groups > 0, "cycle {cycle}: the part holds");
        store.checkpoint(None).unwrap();
        drop(store);
        let (again, opened) = reopened(&sim).unwrap();
        store = again;
        assert!(opened.discarded.is_some(), "cycle {cycle}");
        let space = store.space();
        assert_eq!((space.groups, space.promised), (0, 0), "cycle {cycle}");
        store.checkpoint(None).unwrap();
        ends.push(store.space().end);
    }
    // Steady once the first cycles' pages are free again.
    assert!(ends[11] <= ends[3], "the page file grew: {ends:?}");
}

#[test]
#[ignore = "long: 400 seeds of 400 steps on the simulated disk (OM_STORE_SCALE multiplies the seeds); run with --release"]
fn long_the_store_survives_drawn_faults_against_the_model() {
    let reached = run_seeds(&seeds(400), 400);
    eprintln!("{reached:?}");
}

/// Plans accepting the loss and accepts that plan, as an administrator
/// would.
/// An open's error without what it says the open recorded.
fn peel(e: &OpenError) -> &OpenError {
    match e {
        OpenError::AfterIncidents(failed) => &failed.error,
        e => e,
    }
}

fn plan_and_accept(fs: Arc<dyn Fs>, config: Config) -> Result<(Store, Opened), OpenError> {
    let plan = Store::plan_damage(fs.clone(), config)?;
    Store::accept_damage(fs, config, &plan)
}

/// A store on `sim` with `CONFIG`, made where there is none.
fn made(sim: &Sim) -> (Store, Opened) {
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    Store::create(fs, &sim.random(), CONFIG).unwrap()
}

fn reopened(sim: &Sim) -> Result<(Store, Opened), OpenError> {
    reopened_with(sim, CONFIG)
}

fn reopened_with(sim: &Sim, config: Config) -> Result<(Store, Opened), OpenError> {
    sim.restart();
    Store::open(Arc::new(sim.fs()), config)
}

/// A change of file `file` putting `value` at `path`.
fn put(path: &[u8], value: &[u8]) -> Payload {
    Payload::Change(Change {
        edits: vec![Edit::leaf(vec![path.to_vec()], value.to_vec())],
        notices: vec![b"note".to_vec()],
        ..Change::default()
    })
}

fn add_file(store: &mut Store, name: &str) -> u64 {
    let id = store.next_index();
    store
        .append(
            id,
            &Payload::File(FileEvent::Added {
                name: name.as_bytes().to_vec(),
                flags: 0,
                page0: Vec::new(),
            }),
        )
        .unwrap();
    store.flush().unwrap();
    id
}

/// What a view reads at `path` of file `file`.
fn read(view: &View, file: u64, path: &[u8]) -> Option<Vec<u8>> {
    let tree = view.file_tree(file).unwrap()?;
    tree.get(&[path]).unwrap().map(|n| n.value().to_vec())
}

/// Decision 3: a failure after an entry's unit committed (here the log's
/// flush) stops the store; every later call is refused; opened again, the
/// store is what the durable log says.
#[test]
fn a_failure_after_the_unit_committed_stops_the_store() {
    for fault in [Fault::FailWrite, Fault::FailFlush] {
        let sim = Sim::new(31);
        let (mut store, _) = made(&sim);
        let file = add_file(&mut store, "f");
        store.append(file, &put(b"a", b"1")).unwrap();
        store.flush().unwrap();
        let durable = store.published();
        store.append(file, &put(b"b", b"2")).unwrap();
        store.append(file, &put(b"c", b"3")).unwrap();
        // The batch's write is synchronous; a flush fault meets the marker.
        sim.place(sim.steps() + 1, fault);
        let flushed = store.flush();
        assert!(
            matches!(flushed, Err(WriteError::Failed(_))),
            "{fault:?}: {flushed:?}"
        );
        assert!(store.stopped().is_some());
        assert!(matches!(
            store.append(file, &put(b"d", b"4")),
            Err(WriteError::Stopped(_))
        ));
        assert!(matches!(store.flush(), Err(WriteError::Stopped(_))));
        assert!(store.view().is_err());
        assert!(matches!(
            store.checkpoint(None),
            Err(CheckpointFailed::Stopped(_))
        ));
        drop(store);
        sim.crash(Fates::LoseAll);
        let (store, opened) = reopened(&sim).unwrap();
        // The batch written before the fault may be found whole; what was
        // published before it is there.
        assert!(opened.recovered.index >= durable.index, "{fault:?}");
        let view = store.view().unwrap();
        assert_eq!(read(&view, file, b"a"), Some(b"1".to_vec()));
        let b = read(&view, file, b"b");
        let c = read(&view, file, b"c");
        assert_eq!(
            b.is_some(),
            c.is_some(),
            "{fault:?}: one batch, whole or not"
        );
        assert_eq!(
            opened.recovered.index,
            durable.index + if b.is_some() { 2 } else { 0 }
        );
        assert_eq!(read(&view, file, b"d"), None);
    }

    // The folder's lock lost between the log's check before the unit and
    // its append (an entry that needs the next segment checks it in both):
    // the append is refused after the unit committed, and the store stops.
    let sim = Sim::new(31);
    let flaky = Flaky::new(&sim);
    let fs: Arc<dyn Fs> = Arc::new(flaky.clone());
    let (mut store, _) = Store::create(fs.clone(), &sim.random(), CONFIG).unwrap();
    let file = add_file(&mut store, "f");
    let big = vec![5u8; 40 << 10];
    store.append(file, &put(b"x", &big)).unwrap();
    store.flush().unwrap();
    let durable = store.published();
    *flaky.lock_checks_left.lock().unwrap() = Some(1);
    let failed = store.append(file, &put(b"y", &big));
    assert!(matches!(failed, Err(WriteError::Failed(_))), "{failed:?}");
    assert!(store.stopped().is_some());
    *flaky.lock_checks_left.lock().unwrap() = None;
    drop(store);
    sim.restart();
    let (store, opened) = Store::open(fs, CONFIG).unwrap();
    assert_eq!(opened.recovered, durable);
    assert_eq!(read(&store.view().unwrap(), file, b"y"), None);
}

/// A full disk refuses the entry with nothing appended, and the store
/// keeps reading and can checkpoint.
#[test]
fn a_full_disk_refuses_the_entry_and_the_store_keeps_reading() {
    let sim = Sim::new(32);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    store.checkpoint(None).unwrap();
    let used: u64 = sim
        .image()
        .iter()
        .map(|(_, b)| b.as_ref().map_or(0, |b| b.len() as u64))
        .sum();
    sim.set_capacity(used + (64 << 10));
    let big = vec![7u8; 6000];
    let mut refused = None;
    for i in 0..400u32 {
        let before = (store.appended(), store.unpublished());
        match store.append(file, &put(&i.to_be_bytes(), &big)) {
            Ok(_) => {
                if store.flush().is_err() {
                    panic!("a flush failed at entry {i}");
                }
            }
            Err(e @ (WriteError::Full(_) | WriteError::Log(_))) => {
                assert_eq!((store.appended(), store.unpublished()), before, "{e}");
                refused = Some(e);
                break;
            }
            Err(WriteError::CheckpointNeeded(_)) => {
                store.checkpoint(None).unwrap();
            }
            Err(e) => panic!("{e}"),
        }
    }
    let refused = refused.expect("the disk filled");
    assert!(store.stopped().is_none(), "{refused}");
    let view = store.view().unwrap();
    assert_eq!(read(&view, file, &0u32.to_be_bytes()), Some(big.clone()));
    store.checkpoint(None).unwrap();
}

/// When the newest checkpoint cannot be used, the open takes the one
/// before it and applies every entry after that one again, in order: the
/// log was kept from the oldest checkpoint.
#[test]
fn the_entries_after_the_older_checkpoint_are_applied_when_the_newest_cannot_be_used() {
    let sim = Sim::new(33);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    for i in 0..30u8 {
        store.append(file, &put(&[i], &[i; 200])).unwrap();
        if i % 3 == 2 {
            store.flush().unwrap();
        }
        if i == 10 || i == 20 {
            store.flush().unwrap();
            store.checkpoint(None).unwrap();
        }
    }
    store.flush().unwrap();
    let durable = store.published();
    let older = store.checkpoints()[1].entry.index;
    let newest = store.checkpoints()[0].number;
    drop(store);
    sim.restart();
    // Both copies of the newest checkpoint's superblock damaged, by the
    // format's description: the copy number at bytes 16 to 24 of a slot.
    let pages = sim
        .image()
        .into_iter()
        .find(|(p, _)| p == pagefile::FILE)
        .and_then(|(_, b)| b)
        .unwrap();
    let mut hit = 0;
    for slot in 0..pagefile::SLOTS {
        let at = slot * pagefile::SLOT;
        let number = u64::from_le_bytes(pages[at + 16..at + 24].try_into().unwrap());
        if number == newest {
            sim.damage(pagefile::FILE, (at + 100) as u64, 2).unwrap();
            hit += 1;
        }
    }
    assert_eq!(hit, 2);
    let (store, opened) = reopened(&sim).unwrap();
    assert_eq!(opened.checkpoint.entry.index, older);
    let invalid = opened
        .checkpoint
        .slots
        .iter()
        .filter(|s| matches!(s, pagefile::SlotSeen::Invalid(_)))
        .count();
    assert_eq!(invalid, 2, "{:?}", opened.checkpoint.slots);
    assert_eq!(opened.replayed, durable.index - older);
    assert_eq!(opened.recovered, durable);
    let view = store.view().unwrap();
    for i in 0..30u8 {
        assert_eq!(read(&view, file, &[i]), Some(vec![i; 200]), "entry {i}");
    }
}

/// A view held across a checkpoint and a restart of the writer side still
/// reads what it read: its pages are kept by its pin in the page file it
/// holds, and, after the restart, by the checkpoints on disk.
#[test]
fn a_view_is_held_across_a_checkpoint_and_a_restart() {
    let sim = Sim::new(34);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    for i in 0..5u8 {
        store.append(file, &put(&[i], b"old")).unwrap();
    }
    store.flush().unwrap();
    store.checkpoint(None).unwrap();
    let view = store.view().unwrap();
    for i in 0..5u8 {
        store.append(file, &put(&[i], b"new")).unwrap();
    }
    store.flush().unwrap();
    store.checkpoint(None).unwrap();
    assert_eq!(read(&view, file, &[3]), Some(b"old".to_vec()));
    // The writer side stops and opens again; the view stays.
    drop(store);
    let (mut store, _) = reopened(&sim).unwrap();
    for i in 0..5u8 {
        store.append(file, &put(&[i + 10], b"newer")).unwrap();
    }
    store.flush().unwrap();
    store.checkpoint(None).unwrap();
    for i in 0..5u8 {
        assert_eq!(read(&view, file, &[i]), Some(b"old".to_vec()), "{i}");
    }
    let now = store.view().unwrap();
    assert_eq!(read(&now, file, &[3]), Some(b"new".to_vec()));
}

/// A steady workload with checkpoints keeps the disk it uses bounded, and
/// the log's segments are retired.
#[test]
fn a_steady_workload_uses_bounded_space() {
    let sim = Sim::new(35);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    let mut ends = Vec::new();
    let mut segments = Vec::new();
    for round in 0..12u32 {
        for i in 0..40u32 {
            let key = (i % 20).to_be_bytes();
            store
                .append(file, &put(&key, &round.to_be_bytes().repeat(50)))
                .unwrap();
            store.flush().unwrap();
        }
        store.checkpoint(None).unwrap();
        ends.push(store.space().end);
        segments.push(store.log_segments().count);
    }
    let late = *ends[6..].iter().max().unwrap();
    assert!(
        late <= ends[5] + ends[5] / 4,
        "the page file keeps growing: {ends:?}"
    );
    assert!(
        segments.iter().all(|&n| n <= 3),
        "the log is not retired: {segments:?}"
    );
}

/// The two copies of the entry hash, the log's and `entry`'s, agree over
/// generated entries: the store checks each append's hash against the one
/// it applied, and this compares them directly.
#[test]
fn the_log_and_the_entries_hash_an_entry_alike() {
    let sim = Sim::new(36);
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    let state = State::create(&*fs, &sim.random(), fs.lock().unwrap()).unwrap();
    let config = log::Config {
        segment_size: 1 << 20,
        max_payload: 64 << 10,
    };
    let (mut log, _) = Log::open(fs, state, config, log::Position::START).unwrap();
    let mut rng = Rng::new(36);
    let mut prev = log::Position::START;
    for _ in 0..300 {
        let term = prev.term + rng.below(2);
        let kind = rng.below(10) as u16;
        let file = rng.next_u64();
        let mut payload = vec![0u8; rng.below(3000) as usize];
        rng.fill(&mut payload);
        let at = log.append(term, kind, file, &payload).unwrap();
        let want = entry_hash(&Hash(prev.hash), prev.index + 1, term, kind, file, &payload);
        assert_eq!(at.hash, want.0);
        prev = at;
    }
}

/// Accepting the loss after damage through the marker: the store opens at
/// the last entry the log still holds whole, says so, and the call is
/// refused when there is no such loss.
#[test]
fn accepting_the_loss_after_damage_opens_the_store_at_what_the_log_still_holds() {
    let sim = Sim::new(37);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    store.checkpoint(None).unwrap();
    let mut positions = Vec::new();
    for i in 0..12u8 {
        store.append(file, &put(&[i], &[i; 100])).unwrap();
        store.flush().unwrap();
        positions.push(store.published());
    }
    drop(store);
    sim.restart();
    // Nothing to accept yet.
    assert!(matches!(
        plan_and_accept(Arc::new(sim.fs()), CONFIG),
        Err(OpenError::Log(LogError::Refused(_)))
    ));
    // Damage in the segment, at an entry past the middle (by the log's
    // format: the last segment's batches; here every entry's payload holds
    // its own byte repeated).
    let (path, bytes) = sim
        .image()
        .into_iter()
        .filter(|(p, _)| p.starts_with("log/"))
        .max()
        .map(|(p, b)| (p, b.unwrap()))
        .unwrap();
    let at = bytes.windows(100).position(|w| w == [8u8; 100]).unwrap();
    sim.damage(&path, at as u64 + 10, 4).unwrap();
    sim.restart();
    let damaged = Store::open(Arc::new(sim.fs()), CONFIG);
    assert!(
        matches!(damaged, Err(OpenError::LogDamaged(_))),
        "{damaged:?}"
    );
    sim.restart();
    let (store, opened) = plan_and_accept(Arc::new(sim.fs()), CONFIG).unwrap();
    let Some(GaveUp::Damage(accepted)) = opened.gave_up else {
        panic!("{opened:?}")
    };
    // Entry `i` is at index positions[i]; the damaged payload is entry 8's.
    assert_eq!(accepted.kept.index, positions[7].index);
    assert_eq!(accepted.marker, positions[11].index);
    assert_eq!(opened.recovered.index, positions[7].index);
    let view = store.view().unwrap();
    assert_eq!(read(&view, file, &[7]), Some(vec![7; 100]));
    assert_eq!(read(&view, file, &[8]), None);
    drop(store);
    // It holds: the next open is an ordinary one.
    let (_, again) = reopened(&sim).unwrap();
    assert!(again.gave_up.is_none());
    assert!(again.recovered.index > positions[7].index);
}

/// A lost older segment gives up nothing the chain from the checkpoint the
/// store opens on still holds: accepting the loss keeps that chain whole
/// and drops only the segments before it, which the older checkpoint alone
/// needed.
#[test]
fn accepting_a_lost_older_segment_keeps_the_chain_from_the_checkpoint() {
    let sim = Sim::new(44);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    let first = store.log_segments().first;
    let mut written = 0u8;
    let mut write = |store: &mut Store, count: u8| {
        for _ in 0..count {
            store
                .append(file, &put(&[written], &[written; 6000]))
                .unwrap();
            store.flush().unwrap();
            written += 1;
        }
    };
    // The older checkpoint in the first segment; the newest after the
    // second segment began.
    write(&mut store, 3);
    store.checkpoint(None).unwrap();
    while store.log_segments().count < 2 {
        write(&mut store, 1);
    }
    let second_begins = store.published().index;
    write(&mut store, 2);
    store.checkpoint(None).unwrap();
    write(&mut store, 3);
    let durable = store.published();
    let newest = store.checkpoints()[0].entry.index;
    assert!(newest > second_begins);
    assert_eq!(
        store.log_segments().first,
        first,
        "the older checkpoint keeps it"
    );
    drop(store);
    sim.restart();
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    fs.remove(&format!("{}/{first:016x}", log::FOLDER)).unwrap();
    fs.flush_folder(log::FOLDER).unwrap();
    let damaged = Store::open(fs.clone(), CONFIG);
    assert!(
        matches!(&damaged, Err(OpenError::LogDamaged(d)) if d.kind == log::DamageKind::Missing),
        "{damaged:?}"
    );
    sim.restart();
    let (store, opened) = plan_and_accept(fs.clone(), CONFIG).unwrap();
    assert_eq!(opened.checkpoint.entry.index, newest);
    let Some(GaveUp::Damage(accepted)) = opened.gave_up else {
        panic!("{opened:?}")
    };
    // Nothing confirmed was given up: only the segment before the chain.
    assert_eq!(accepted.kept.index, durable.index);
    assert_eq!(accepted.marker, durable.index);
    assert_eq!(accepted.cut_count, None);
    assert_eq!(accepted.listed_before.first, first);
    assert_eq!(accepted.listed.first, first + 1);
    assert_eq!(
        accepted.listed.first + accepted.listed.count,
        accepted.listed_before.first + accepted.listed_before.count
    );
    assert_eq!(opened.recovered, durable);
    let view = store.view().unwrap();
    for i in 0..written {
        assert_eq!(read(&view, file, &[i]), Some(vec![i; 6000]), "entry {i}");
    }
    drop(store);
    let (_, again) = reopened(&sim).unwrap();
    assert!(again.gave_up.is_none());
    assert_eq!(
        again.recovered.index,
        durable.index + 1,
        "the accept's start"
    );
}

/// A store whose `state` is gone is reported as one, to restore, and
/// nothing is created over it.
#[test]
fn a_store_without_state_is_reported_and_not_created_over() {
    let sim = Sim::new(45);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    store.append(file, &put(b"a", b"1")).unwrap();
    store.flush().unwrap();
    drop(store);
    sim.restart();
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    fs.remove(crate::state::FILE).unwrap();
    fs.flush_folder("").unwrap();
    let before = sim.image();
    let opened = Store::open(fs.clone(), CONFIG);
    let Err(e @ OpenError::NoState { .. }) = opened else {
        panic!("{opened:?}")
    };
    assert!(e.remedy().contains("restore"), "{e}");
    sim.restart();
    let created = Store::create(fs.clone(), &sim.random(), CONFIG);
    assert!(
        matches!(created, Err(OpenError::NoState { .. })),
        "{created:?}"
    );
    assert!(sim.image() == before, "nothing was changed");
}

/// A creation cut short at any step leaves a folder that opens as the
/// store, or as none (with the creation's marker), never as a store
/// without `state`; a creation begun again then succeeds.
#[test]
fn a_creation_cut_short_at_any_step_is_created_over() {
    let steps = {
        let sim = Sim::new(46);
        let begin = sim.steps();
        made(&sim);
        sim.steps() - begin
    };
    let mut cut = 0;
    for step in 1..=steps {
        for fates in [Fates::KeepAll, Fates::LoseAll, Fates::Drawn] {
            let sim = Sim::new(46);
            sim.set_crash_fates(fates);
            sim.place(sim.steps() + step, Fault::Crash);
            let fs: Arc<dyn Fs> = Arc::new(sim.fs());
            if Store::create(fs.clone(), &sim.random(), CONFIG).is_ok() {
                continue;
            }
            cut += 1;
            let what = format!("a crash at step {step} of the creation, {fates:?}");
            sim.restart();
            match Store::open(fs.clone(), CONFIG) {
                Ok(_) => {}
                Err(OpenError::Missing) => {
                    sim.restart();
                    Store::create(fs, &sim.random(), CONFIG)
                        .unwrap_or_else(|e| panic!("{what}: {e}"));
                }
                Err(e) => panic!("{what}: {e}"),
            }
        }
    }
    assert!(cut > 0);
}

/// The store starts with the smallest budget of pages waiting for a
/// checkpoint, and on a disk too full for an ordinary entry: this start's
/// entry is part of the recovery.
#[test]
fn the_store_starts_with_the_smallest_budget_and_on_a_full_disk() {
    let config = Config {
        pages: pagefile::Config {
            dirty_budget: 1,
            ..CONFIG.pages
        },
        ..CONFIG
    };
    let sim = Sim::new(47);
    let (store, _) = Store::create(Arc::new(sim.fs()), &sim.random(), config).unwrap();
    drop(store);
    let mut checkpoints = 0;
    for round in 0..4 {
        sim.restart();
        let (store, opened) =
            Store::open(Arc::new(sim.fs()), config).unwrap_or_else(|e| panic!("open {round}: {e}"));
        checkpoints += opened.replay_checkpoints;
        drop(store);
    }
    assert!(checkpoints > 0, "the budget was never reached");

    let sim = Sim::new(48);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    store.checkpoint(None).unwrap();
    let used: u64 = sim
        .image()
        .iter()
        .map(|(_, b)| b.as_ref().map_or(0, |b| b.len() as u64))
        .sum();
    sim.set_capacity(used + (64 << 10));
    let big = vec![7u8; 6000];
    let mut full = false;
    for i in 0..400u32 {
        match store.append(file, &put(&i.to_be_bytes(), &big)) {
            Ok(_) => {
                store.flush().unwrap();
            }
            Err(WriteError::Full(_)) => {
                full = true;
                break;
            }
            Err(WriteError::CheckpointNeeded(_)) => {
                store.checkpoint(None).unwrap();
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert!(full, "the disk filled");
    drop(store);
    for round in 0..6 {
        let (store, _) = reopened(&sim).unwrap_or_else(|e| panic!("open {round}: {e}"));
        drop(store);
    }
}

/// A restore point dropped but still listed by the older checkpoint on
/// disk keeps the log it needs until no superblock lists it: an open that
/// falls back to that checkpoint lists the point again.
#[test]
fn the_log_keeps_what_a_restore_point_on_disk_needs() {
    let sim = Sim::new(49);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    let mut written = 0u32;
    let mut write = |store: &mut Store, count: u32| {
        for _ in 0..count {
            store
                .append(file, &put(&written.to_be_bytes(), &[1; 6000]))
                .unwrap();
            store.flush().unwrap();
            written += 1;
        }
    };
    write(&mut store, 2);
    let point = store.checkpoint(Some("p")).unwrap().entry.index;
    write(&mut store, 12);
    store.checkpoint(None).unwrap();
    write(&mut store, 12);
    store.checkpoint(None).unwrap();
    store.drop_restore_point("p").unwrap();
    write(&mut store, 12);
    store.checkpoint(None).unwrap();
    assert!(
        store
            .pages
            .restore_points()
            .iter()
            .any(|(rp, dropped)| rp.name == "p" && *dropped),
        "the older checkpoint still lists it"
    );
    assert!(
        store.log.read(point + 1).is_ok(),
        "the log was retired past the point's entry"
    );
    let newest = store.checkpoints()[0].number;
    drop(store);
    sim.restart();
    let pages = sim
        .image()
        .into_iter()
        .find(|(p, _)| p == pagefile::FILE)
        .and_then(|(_, b)| b)
        .unwrap();
    for slot in 0..pagefile::SLOTS {
        let at = slot * pagefile::SLOT;
        let number = u64::from_le_bytes(pages[at + 16..at + 24].try_into().unwrap());
        if number == newest {
            sim.damage(pagefile::FILE, (at + 100) as u64, 2).unwrap();
        }
    }
    let (store, opened) = reopened(&sim).unwrap();
    assert!(opened.checkpoint.checkpoint < newest);
    assert!(store.restore_points().iter().any(|rp| rp.name == "p"));
    assert!(store.log.read(point + 1).is_ok());
}

/// A loss accepted before the open fails is in the error, and stands: the
/// next open starts from it. When the update of `state` that records it
/// fails, the error says the decision may or may not stand, and the next
/// open shows which.
#[test]
fn a_loss_accepted_before_the_open_fails_is_reported() {
    let sim = Sim::new(50);
    let flaky = Flaky::new(&sim);
    let fs: Arc<dyn Fs> = Arc::new(flaky.clone());
    let (mut store, _) = Store::create(fs.clone(), &sim.random(), CONFIG).unwrap();
    let file = add_file(&mut store, "f");
    store.checkpoint(None).unwrap();
    let mut positions = Vec::new();
    for i in 0..12u8 {
        store.append(file, &put(&[i], &[i; 100])).unwrap();
        store.flush().unwrap();
        positions.push(store.published());
    }
    drop(store);
    let (path, bytes) = sim
        .image()
        .into_iter()
        .filter(|(p, _)| p.starts_with("log/"))
        .max()
        .map(|(p, b)| (p, b.unwrap()))
        .unwrap();
    let at = bytes.windows(100).position(|w| w == [8u8; 100]).unwrap();
    sim.damage(&path, at as u64 + 10, 4).unwrap();
    let fail_writes = |prefix: &str, after: u64| {
        *flaky.fail_writes.lock().unwrap() = Some((prefix.to_owned(), after, ErrorKind::Write));
    };
    // The update of `state` that records the decision fails, after the
    // writes of `state`'s own open (counted on an open of it alone).
    fail_writes(crate::state::FILE, 1000);
    sim.restart();
    drop(State::open(&*fs, fs.lock().unwrap()).unwrap());
    let opening = 1000 - flaky.fail_writes.lock().unwrap().as_ref().unwrap().1;
    // The plan first, as an administrator asks for it; then the acceptance,
    // whose own open writes `state` before the decision does.
    sim.restart();
    let plan = Store::plan_damage(fs.clone(), CONFIG).unwrap();
    fail_writes(crate::state::FILE, opening);
    sim.restart();
    let failed = Store::accept_damage(fs.clone(), CONFIG, &plan);
    // The plan was recorded before anything was changed, and the error says
    // so.
    let recorded = failed.as_ref().err().map_or(&[][..], OpenError::recorded);
    assert!(
        matches!(
            &recorded,
            [Incident { what: What::LogDamage { plan: p, .. }, .. }]
                if **p == PlanRecord::of(&plan).unwrap()
        ),
        "{failed:?}"
    );
    let Some(OpenError::AfterGivingUp(after)) = failed.as_ref().err().map(peel) else {
        panic!("{failed:?}")
    };
    let GaveUp::Damage(decided) = &after.gave_up else {
        panic!("{failed:?}")
    };
    assert_eq!(after.recorded, Recorded::Unknown);
    assert_eq!(decided.kept.index, positions[7].index);
    *flaky.fail_writes.lock().unwrap() = None;
    // It did not stand: the next open finds the damage again.
    sim.restart();
    let again = Store::open(fs.clone(), CONFIG);
    assert!(matches!(again, Err(OpenError::LogDamaged(_))), "{again:?}");
    // `state` records it, and this start's entry then fails: it stands.
    // The segments only (named by their numbers), not what the acceptance
    // sets aside.
    fail_writes("log/0", 0);
    sim.restart();
    let failed = plan_and_accept(fs.clone(), CONFIG);
    let Some(OpenError::AfterGivingUp(after)) = failed.as_ref().err().map(peel) else {
        panic!("{failed:?}")
    };
    let GaveUp::Damage(decided) = &after.gave_up else {
        panic!("{failed:?}")
    };
    assert_eq!(after.recorded, Recorded::Done);
    assert!(
        matches!(after.error, OpenError::Start(_)),
        "{}",
        after.error
    );
    assert_eq!(decided.kept.index, positions[7].index);
    *flaky.fail_writes.lock().unwrap() = None;
    sim.restart();
    let (store, opened) = Store::open(fs.clone(), CONFIG).unwrap();
    assert!(opened.gave_up.is_none());
    assert_eq!(opened.recovered.index, positions[7].index);
    // Both attempts were recorded before they acted, and are reported until
    // acknowledged.
    let plans: Vec<u64> = opened
        .incidents
        .iter()
        .filter_map(|i| match &i.what {
            What::LogDamage { plan, .. } => Some(plan.kept.index),
            _ => None,
        })
        .collect();
    assert_eq!(plans, [positions[7].index; 2]);
    let view = store.view().unwrap();
    assert_eq!(read(&view, file, &[7]), Some(vec![7; 100]));
    assert_eq!(read(&view, file, &[8]), None);
}

/// This server's start entry is the store's to write: a caller's is
/// refused, as is a session of this server opened in another start, and
/// the next start closes the sessions of this one.
#[test]
fn a_caller_cannot_write_this_servers_start() {
    let sim = Sim::new(51);
    let (mut store, opened) = made(&sim);
    let server = store.server();
    let start = opened.start_count;
    let started = store.append(
        0,
        &Payload::Session(SessionEvent::Started {
            server,
            count: start + 5,
        }),
    );
    assert!(matches!(started, Err(WriteError::Rule(_))), "{started:?}");
    let elsewhere = Session {
        server,
        start: start + 1,
        connection: 1,
    };
    let opened_elsewhere = store.append(0, &Payload::Session(SessionEvent::Opened(elsewhere)));
    assert!(
        matches!(opened_elsewhere, Err(WriteError::Rule(_))),
        "{opened_elsewhere:?}"
    );
    assert_eq!(store.unpublished(), 0, "nothing was appended");
    let session = Session {
        server,
        start,
        connection: 1,
    };
    store
        .append(0, &Payload::Session(SessionEvent::Opened(session)))
        .unwrap();
    store.flush().unwrap();
    drop(store);
    let (store, again) = reopened(&sim).unwrap();
    assert_eq!(again.start_count, start + 1);
    let view = store.view().unwrap();
    let tree = view.store_tree().unwrap().unwrap();
    assert!(!tree.is_open(&session).unwrap(), "the next start closed it");
    assert_eq!(tree.server(&server).unwrap().unwrap().start, start + 1);
}

/// A store whose log spans four segments, with the older checkpoint in the
/// first and the newest in the second, for the shapes of damage below.
struct Shaped {
    sim: Sim,
    flaky: Flaky,
    file: u64,
    /// The newest checkpoint's entry, and the last durable one.
    start: u64,
    durable: Position,
    /// The segments' files, in order.
    segments: Vec<String>,
    /// Each tag's entry: its index, its segment (by place in `segments`)
    /// and the offset of its payload there.
    entries: BTreeMap<u8, (u64, usize, u64)>,
    /// The first page of the newest checkpoint's meta stream.
    meta: u64,
}

const SHAPE_PAYLOAD: usize = 6000;

/// The shapes' pieces: [`CONFIG`]'s, with room for their large entries
/// waiting for a checkpoint.
const SHAPE_CONFIG: Config = Config {
    pages: pagefile::Config {
        dirty_budget: 4096,
        ..CONFIG.pages
    },
    ..CONFIG
};

impl Shaped {
    fn new() -> Shaped {
        let sim = Sim::new(60);
        let flaky = Flaky::new(&sim);
        let fs: Arc<dyn Fs> = Arc::new(flaky.clone());
        let (mut store, _) = Store::create(fs, &sim.random(), SHAPE_CONFIG).unwrap();
        let file = add_file(&mut store, "f");
        let mut indexes = BTreeMap::new();
        let mut tag = 0u8;
        let mut write = |store: &mut Store| {
            store
                .append(file, &put(&[tag], &[tag; SHAPE_PAYLOAD]))
                .unwrap();
            store.flush().unwrap();
            indexes.insert(tag, store.published().index);
            tag += 1;
        };
        for _ in 0..3 {
            write(&mut store);
        }
        store.checkpoint(None).unwrap();
        while store.log_segments().count < 2 {
            write(&mut store);
        }
        write(&mut store);
        store.checkpoint(None).unwrap();
        let start = store.checkpoints()[0].entry.index;
        let meta = store.checkpoints()[0].meta.0;
        while store.log_segments().count < 4 {
            write(&mut store);
        }
        write(&mut store);
        let durable = store.published();
        let first = store.log_segments().first;
        assert_eq!(store.log_segments().count, 4);
        drop(store);
        sim.restart();
        let segments: Vec<String> = (first..first + 4)
            .map(|n| format!("{}/{n:016x}", log::FOLDER))
            .collect();
        let image = sim.image();
        let mut entries = BTreeMap::new();
        for (&tag, &index) in &indexes {
            for (at, path) in segments.iter().enumerate() {
                let bytes = image
                    .iter()
                    .find(|(p, _)| p == path)
                    .and_then(|(_, b)| b.as_ref())
                    .unwrap();
                if let Some(offset) = bytes
                    .windows(SHAPE_PAYLOAD)
                    .position(|w| w == [tag; SHAPE_PAYLOAD])
                {
                    entries.insert(tag, (index, at, offset as u64));
                }
            }
        }
        assert_eq!(entries.len(), indexes.len(), "every entry found once");
        Shaped {
            sim,
            flaky,
            file,
            start,
            durable,
            segments,
            entries,
            meta,
        }
    }

    fn fs(&self) -> Arc<dyn Fs> {
        Arc::new(self.flaky.clone())
    }

    fn bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.sim
            .image()
            .into_iter()
            .find(|(p, _)| p == path)
            .and_then(|(_, b)| b)
    }

    /// The tags of the entries in segment `at`, in order.
    fn tags_in(&self, at: usize) -> Vec<u8> {
        self.entries
            .iter()
            .filter(|(_, (_, seg, _))| *seg == at)
            .map(|(tag, _)| *tag)
            .collect()
    }

    fn index(&self, tag: u8) -> u64 {
        self.entries[&tag].0
    }

    /// The tag of the entry at `index`.
    fn tag_at(&self, index: u64) -> u8 {
        *self
            .entries
            .iter()
            .find(|(_, (i, _, _))| *i == index)
            .expect("an entry of the shape")
            .0
    }

    /// Damage the newest copy of `state`: the next open passes it over.
    fn damage_newest_state(&self) {
        damage_newest_state(&self.sim);
    }

    fn remove(&self, at: usize) {
        let fs = self.sim.fs();
        fs.remove(&self.segments[at]).unwrap();
        fs.flush_folder(log::FOLDER).unwrap();
    }

    /// Damage `len` bytes of entry `tag`'s value, `from` bytes into it.
    fn damage(&self, tag: u8, from: u64, len: u64) {
        let (_, at, offset) = self.entries[&tag];
        self.sim
            .damage(&self.segments[at], offset + from, len)
            .unwrap();
    }

    /// Damage the index in entry `tag`'s fixed fields, which begin with it
    /// (format section 3.4): found as the entry's index, little-endian,
    /// last before its payload.
    fn damage_head(&self, tag: u8) {
        let (at, place) = self.head(tag);
        self.sim.damage(&self.segments[at], place, 8).unwrap();
    }

    /// Damage the first index named in the header of the batch that entry
    /// `tag` begins (bytes 16 to 24 of the header, 136 bytes before it).
    fn damage_batch_header(&self, tag: u8) {
        let (at, place) = self.head(tag);
        self.sim
            .damage(&self.segments[at], place - 136 + 16, 8)
            .unwrap();
    }

    /// Where entry `tag` begins: its segment and offset.
    fn head(&self, tag: u8) -> (usize, u64) {
        let (index, at, offset) = self.entries[&tag];
        let bytes = self.bytes(&self.segments[at]).unwrap();
        let from = offset.saturating_sub(256) as usize;
        let head = bytes[from..offset as usize]
            .windows(8)
            .rposition(|w| w == index.to_le_bytes())
            .expect("the entry's index before its payload");
        (at, (from + head) as u64)
    }

    /// Where segment `at`'s batches end: after its last batch, by the
    /// format's description of a batch header (its mark, `OMBATCH\0`, and
    /// the length of its entries at bytes 24 to 32; 136 bytes in all).
    fn end_of_batches(&self, at: usize) -> u64 {
        let bytes = self.bytes(&self.segments[at]).unwrap();
        let mark = bytes
            .windows(8)
            .rposition(|w| w == b"OMBATCH\0")
            .expect("a batch");
        let length = u64::from_le_bytes(bytes[mark + 24..mark + 32].try_into().unwrap());
        mark as u64 + 136 + length
    }

    /// Segment `at` cut to its first `len` bytes.
    fn shorten(&self, at: usize, len: u64) {
        let bytes = self.bytes(&self.segments[at]).unwrap();
        let fs = self.sim.fs();
        let path = &self.segments[at];
        fs.remove(path).unwrap();
        let file = fs.create(path, sys::FileOptions::PLAIN).unwrap();
        file.write_at(0, &bytes[..len as usize]).unwrap();
        file.flush().unwrap();
        fs.flush_folder(log::FOLDER).unwrap();
    }

    /// Segment `at`'s header made one of a newer format (its hash kept
    /// right, by the format's description: the version at bytes 8 to 10,
    /// the hash over the first 96 bytes at 96 to 128).
    fn newer(&self, at: usize) {
        let mut header = self.bytes(&self.segments[at]).unwrap()[..128].to_vec();
        header[8..10].copy_from_slice(&2u16.to_le_bytes());
        let hash = ring::digest::digest(&ring::digest::SHA256, &header[..96]);
        header[96..128].copy_from_slice(hash.as_ref());
        let file = self
            .sim
            .fs()
            .open(&self.segments[at], sys::FileOptions::PLAIN)
            .unwrap();
        file.write_at(0, &header).unwrap();
        file.flush().unwrap();
    }

    fn number(&self, at: usize) -> u64 {
        u64::from_str_radix(&self.segments[at][log::FOLDER.len() + 1..], 16).unwrap()
    }
}

/// What a shape of damage leads to.
enum Want {
    /// The ordinary open opens the store, with nothing lost, and reports
    /// that the chain before the checkpoint's entry stops checking at entry
    /// `stops` (in the segment that holds the entry after it), past which
    /// the older checkpoint could not replay.
    Opens { stops: u64 },
    /// The ordinary open reports damage, and accepting the loss keeps
    /// through entry `kept`, the segments `listed` (by place), lengthens
    /// the segments `lengthened`, and copies the one whose tail it gives
    /// up, `tail`.
    Accepts {
        kept: u64,
        listed: Option<(usize, usize)>,
        lengthened: Vec<usize>,
        tail: Option<usize>,
    },
    /// The acceptance is refused with nothing changed.
    Refused(fn(&OpenError) -> bool),
}

/// Accepting the loss after damage, over the shapes the damage can take: a
/// hole before, at and after the segment of the checkpoint's successor;
/// several holes; the last segment missing; an entry that does not verify
/// before the checkpoint's entry, at it and after it; a file short only in
/// its padding, and one short into an entry; a segment of a newer format; a
/// read the device fails while deciding; an entry's fields broken in a
/// batch before the checkpoint's (crossed by its header); the framing broken
/// before the checkpoint's entry (a batch header). Whatever is kept opens; whatever is given up is
/// copied first, byte for byte; a refusal changes nothing.
#[test]
fn accepting_the_loss_over_every_shape_of_damage() {
    type Shape = (&'static str, fn(&Shaped), fn(&Shaped) -> Want);
    let shapes: Vec<Shape> = vec![
        (
            "a hole before",
            |s| s.remove(0),
            |s| Want::Accepts {
                kept: s.durable.index,
                listed: Some((1, 3)),
                lengthened: vec![],
                tail: None,
            },
        ),
        (
            "a hole at the checkpoint's successor",
            |s| s.remove(1),
            |s| Want::Accepts {
                kept: s.start,
                listed: None,
                lengthened: vec![],
                tail: None,
            },
        ),
        (
            "a hole after",
            |s| s.remove(2),
            |s| Want::Accepts {
                kept: s.index(*s.tags_in(1).last().unwrap()),
                listed: Some((0, 1)),
                lengthened: vec![],
                tail: Some(1),
            },
        ),
        (
            "several holes",
            |s| {
                s.remove(0);
                s.remove(2);
            },
            |s| Want::Accepts {
                kept: s.index(*s.tags_in(1).last().unwrap()),
                listed: Some((1, 1)),
                lengthened: vec![],
                tail: Some(1),
            },
        ),
        (
            "the last segment missing",
            |s| s.remove(3),
            |s| Want::Accepts {
                kept: s.index(*s.tags_in(2).last().unwrap()),
                listed: Some((0, 2)),
                lengthened: vec![],
                tail: Some(2),
            },
        ),
        (
            "an entry that does not verify before the checkpoint's",
            |s| s.damage(s.tags_in(1)[0], 100, 4),
            |s| Want::Opens {
                stops: s.index(s.tags_in(1)[0]),
            },
        ),
        (
            "the checkpoint's entry does not verify",
            |s| s.damage(s.tag_at(s.start), 100, 4),
            |s| Want::Opens { stops: s.start },
        ),
        (
            "an entry after the checkpoint's does not verify",
            |s| s.damage(s.tag_at(s.start + 2), 100, 4),
            |s| Want::Accepts {
                kept: s.start + 1,
                listed: Some((0, 1)),
                lengthened: vec![],
                tail: Some(1),
            },
        ),
        (
            "a file short only in its padding",
            |s| {
                let last = *s.tags_in(3).last().unwrap();
                let end = s.entries[&last].2 + SHAPE_PAYLOAD as u64 + 32;
                s.shorten(3, end);
            },
            |s| Want::Accepts {
                kept: s.durable.index,
                listed: Some((0, 3)),
                lengthened: vec![3],
                tail: None,
            },
        ),
        (
            "a file short into its last entry",
            |s| {
                let last = *s.tags_in(3).last().unwrap();
                s.shorten(3, s.entries[&last].2 + 100);
            },
            |s| Want::Accepts {
                kept: s.durable.index - 1,
                listed: Some((0, 3)),
                lengthened: vec![3],
                tail: Some(3),
            },
        ),
        (
            "a segment of a newer format",
            |s| s.newer(2),
            |_| Want::Refused(|e| matches!(e, OpenError::Log(LogError::NewerFormat { .. }))),
        ),
        (
            "a read the device fails while deciding",
            |s| {
                s.remove(0);
                let tag = s.tag_at(s.start + 3);
                let (_, at, offset) = s.entries[&tag];
                *s.flaky.bad.lock().unwrap() = Some((s.segments[at].clone(), offset + 10));
            },
            |_| Want::Refused(|e| matches!(e, OpenError::Log(LogError::Unreadable { .. }))),
        ),
        (
            "an entry's fields broken in a batch before the checkpoint's",
            |s| s.damage_head(s.tags_in(1)[0]),
            |s| Want::Opens {
                stops: s.index(s.tags_in(1)[0]),
            },
        ),
        (
            "the framing broken before the checkpoint's entry",
            |s| s.damage_batch_header(s.tags_in(1)[0]),
            |_| Want::Refused(|e| matches!(e, OpenError::Log(LogError::FramingBroken { .. }))),
        ),
    ];
    for (name, harm, want) in shapes {
        let s = Shaped::new();
        harm(&s);
        let want = want(&s);
        let before = s.sim.image();
        s.sim.restart();
        let ordinary = Store::open(s.fs(), SHAPE_CONFIG);
        match want {
            Want::Opens { stops } => {
                let (store, opened) = ordinary.unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(opened.recovered, s.durable, "{name}");
                assert!(opened.gave_up.is_none(), "{name}");
                let reported = opened
                    .before_start
                    .expect("the chain before the start reported");
                assert_eq!(reported.index, stops, "{name}: where the chain stops");
                assert_eq!(reported.segment, s.number(1), "{name}");
                assert!(!reported.unreadable, "{name}");
                assert!(
                    opened.fallback_cannot_replay,
                    "{name}: the older checkpoint"
                );
                let view = store.view().unwrap();
                for &tag in s.entries.keys() {
                    let value = read(&view, s.file, &[tag]);
                    assert_eq!(value, Some(vec![tag; SHAPE_PAYLOAD]), "{name}: {tag}");
                }
                drop(store);
                s.sim.restart();
                let refused = plan_and_accept(s.fs(), SHAPE_CONFIG);
                assert!(
                    matches!(refused, Err(OpenError::Log(LogError::Refused(_)))),
                    "{name}: {refused:?}"
                );
            }
            Want::Refused(is) => {
                assert!(ordinary.is_err(), "{name}: the ordinary open opened");
                drop(ordinary);
                // The log as it is: its files and any acceptance's folder
                // (the store's own open writes `state` and the page file's
                // slots, as every open does).
                let log = |sim: &Sim| -> Vec<(String, Option<Vec<u8>>)> {
                    sim.image()
                        .into_iter()
                        .filter(|(p, _)| p.starts_with("log"))
                        .collect()
                };
                let at_refusal = log(&s.sim);
                s.sim.restart();
                let refused = plan_and_accept(s.fs(), SHAPE_CONFIG);
                let Err(e) = &refused else {
                    panic!("{name}: accepted")
                };
                assert!(is(e), "{name}: {e}");
                assert!(
                    log(&s.sim) == at_refusal,
                    "{name}: the refusal changed the log"
                );
            }
            Want::Accepts {
                kept,
                listed,
                lengthened,
                tail,
            } => {
                assert!(ordinary.is_err(), "{name}: the ordinary open opened");
                drop(ordinary);
                s.sim.restart();
                let (store, opened) =
                    plan_and_accept(s.fs(), SHAPE_CONFIG).unwrap_or_else(|e| panic!("{name}: {e}"));
                let Some(GaveUp::Damage(d)) = &opened.gave_up else {
                    panic!("{name}: {opened:?}")
                };
                assert_eq!(d.kept.index, kept, "{name}: kept");
                assert_eq!(opened.recovered.index, kept, "{name}: opened at");
                let want_listed = listed.map(|(a, b)| (s.number(a), (b - a + 1) as u64));
                let got_listed = (d.listed.count > 0).then_some((d.listed.first, d.listed.count));
                assert_eq!(got_listed, want_listed, "{name}: listed");
                let lengthened: Vec<u64> = lengthened.iter().map(|&a| s.number(a)).collect();
                assert_eq!(d.lengthened, lengthened, "{name}: lengthened");
                assert_eq!(d.tail_copied, tail.map(|a| s.number(a)), "{name}: tail");
                // Every file given up is kept whole under its new name, and
                // the segment whose tail is given up is copied byte for byte.
                let original = |number: u64| {
                    before
                        .iter()
                        .find(|(p, _)| *p == format!("{}/{number:016x}", log::FOLDER))
                        .and_then(|(_, b)| b.clone())
                };
                for given in &d.given_up {
                    match &given.moved_to {
                        Some(path) => assert!(
                            s.bytes(path) == original(given.number),
                            "{name}: segment {} moved",
                            given.number
                        ),
                        None => assert!(
                            original(given.number).is_none(),
                            "{name}: segment {} was there and not moved",
                            given.number
                        ),
                    }
                }
                if let Some(number) = d.tail_copied {
                    let prefix = d.prefix.as_ref().expect("names for what was given up");
                    let copy = s.bytes(&format!("{prefix}{number:016x}.tail"));
                    assert!(copy == original(number), "{name}: the tail's copy");
                    assert!(d.tail_unreadable.is_empty(), "{name}");
                }
                // The entries kept read back; those given up do not.
                let view = store.view().unwrap();
                for (&tag, &(index, _, _)) in &s.entries {
                    let value = read(&view, s.file, &[tag]);
                    if index <= kept {
                        assert_eq!(value, Some(vec![tag; SHAPE_PAYLOAD]), "{name}: {tag}");
                    } else {
                        assert_eq!(value, None, "{name}: {tag}");
                    }
                }
                drop(store);
                s.sim.restart();
                let (_, again) =
                    Store::open(s.fs(), SHAPE_CONFIG).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert!(again.gave_up.is_none(), "{name}");
                assert_eq!(
                    again.recovered.index,
                    kept + 1,
                    "{name}: the acceptance's start"
                );
            }
        }
    }
}

/// An acceptance `state` recorded, after which the log's open meets an
/// unreadable end, says what it gave up in the error; giving up the end
/// then opens the store, and the acceptance stands.
#[test]
fn an_unreadable_end_after_a_recorded_acceptance_says_what_was_given_up() {
    let s = Shaped::new();
    s.remove(0);
    let end = s.end_of_batches(3);
    *s.flaky.bad.lock().unwrap() = Some((s.segments[3].clone(), end));
    s.sim.restart();
    let failed = plan_and_accept(s.fs(), SHAPE_CONFIG);
    let Some(OpenError::AfterGivingUp(after)) = failed.as_ref().err().map(peel) else {
        panic!("{failed:?}")
    };
    let GaveUp::Damage(accepted) = &after.gave_up else {
        panic!("{failed:?}")
    };
    assert_eq!(after.recorded, Recorded::Done);
    assert_eq!(accepted.listed.first, s.number(1));
    let OpenError::UnreadableEnd { last, .. } = &after.error else {
        panic!("{failed:?}")
    };
    s.sim.restart();
    let (store, opened) = Store::give_up_unreadable_end(s.fs(), SHAPE_CONFIG, *last).unwrap();
    assert_eq!(opened.recovered, s.durable);
    assert_eq!(
        store.log_segments().first,
        s.number(1),
        "the acceptance stands"
    );
}

/// An open that finds no `state` while another process creates the store,
/// between its two holds of the lock, opens what was created; it never
/// says to restore it.
#[test]
fn an_open_during_a_creation_opens_what_was_created() {
    let sim = Sim::new(61);
    let flaky = Flaky::new(&sim);
    *flaky.create_at_lock.lock().unwrap() = Some((1, sim.random()));
    let opened = Store::open(Arc::new(flaky), CONFIG);
    assert!(opened.is_ok(), "{opened:?}");
}

/// A start whose own entry finds no room after its reservation (the log's
/// write, the marker's write) says to free space, and the store opens once
/// there is room.
#[test]
fn a_start_that_finds_no_room_says_to_free_space() {
    for (path, measure) in [("log/", false), (crate::state::FILE, true)] {
        let sim = Sim::new(62);
        let flaky = Flaky::new(&sim);
        let fs: Arc<dyn Fs> = Arc::new(flaky.clone());
        drop(Store::create(fs.clone(), &sim.random(), CONFIG).unwrap());
        let fail = |after: u64| {
            *flaky.fail_writes.lock().unwrap() = Some((path.to_owned(), after, ErrorKind::NoSpace));
        };
        // For `state`, the writes of its own open go first (counted on an
        // open of it alone).
        let skip = if measure {
            fail(1000);
            sim.restart();
            drop(State::open(&*fs, fs.lock().unwrap()).unwrap());
            1000 - flaky.fail_writes.lock().unwrap().as_ref().unwrap().1
        } else {
            0
        };
        fail(skip);
        sim.restart();
        let failed = Store::open(fs.clone(), CONFIG);
        let Err(e @ OpenError::Start(_)) = &failed else {
            panic!("{path}: {failed:?}")
        };
        assert!(e.remedy().starts_with("free space"), "{path}: {e}");
        *flaky.fail_writes.lock().unwrap() = None;
        sim.restart();
        Store::open(fs, CONFIG).unwrap_or_else(|e| panic!("{path}: {e}"));
    }
}

/// A configuration whose largest payload cannot hold this start's own
/// entry is refused before anything is created or opened: no file made,
/// no start counted.
#[test]
fn a_configuration_too_small_for_the_start_is_refused_first() {
    let small = Config {
        log: log::Config {
            max_payload: 25,
            ..CONFIG.log
        },
        ..CONFIG
    };
    let sim = Sim::new(63);
    let created = Store::create(Arc::new(sim.fs()), &sim.random(), small);
    assert!(matches!(created, Err(OpenError::Config(_))), "{created:?}");
    assert!(sim.image().is_empty(), "nothing was created");
    let (store, opened) = made(&sim);
    drop(store);
    sim.restart();
    let before = sim.image();
    let refused = Store::open(Arc::new(sim.fs()), small);
    assert!(matches!(refused, Err(OpenError::Config(_))), "{refused:?}");
    assert!(sim.image() == before, "nothing was written");
    let (_, again) = reopened(&sim).unwrap();
    assert_eq!(
        again.start_count,
        opened.start_count + 1,
        "no start counted"
    );
}

/// A store with restore point "point" kept at its newest checkpoint, the
/// checkpoint before it, and an entry after it: the simulator, its flaky
/// folder, the newest checkpoint's meta page, the number of the checkpoint
/// that kept the point, and the last entry answered as stored.
fn with_a_point(seed: u64) -> (Sim, Flaky, u64, u64, Position) {
    let sim = Sim::new(seed);
    let flaky = Flaky::new(&sim);
    let fs: Arc<dyn Fs> = Arc::new(flaky.clone());
    let (mut store, _) = Store::create(fs, &sim.random(), CONFIG).unwrap();
    let file = add_file(&mut store, "f");
    for (i, kept) in [None, Some("point")].into_iter().enumerate() {
        store.append(file, &put(&[i as u8], b"value")).unwrap();
        store.flush().unwrap();
        store.checkpoint(kept).unwrap();
    }
    store.append(file, &put(b"after", b"value")).unwrap();
    store.flush().unwrap();
    let newest = store.checkpoints()[0].clone();
    let acked = store.published();
    drop(store);
    sim.restart();
    (sim, flaky, newest.meta.0, newest.number, acked)
}

/// The newest checkpoint's meta stream damaged: the store gives it up by
/// itself, the approval recorded before the call, with the restore point
/// that goes with it; every open reports it until it is acknowledged.
#[test]
fn a_damaged_newest_checkpoint_is_given_up_by_the_store_with_its_incident() {
    let (sim, flaky, meta, number, acked) = with_a_point(70);
    sim.damage(pagefile::FILE, meta * crate::page::PAGE_SIZE as u64 + 64, 8)
        .unwrap();
    let fs: Arc<dyn Fs> = Arc::new(flaky);
    let (store, opened) = Store::open(fs.clone(), CONFIG).unwrap();
    assert_eq!(opened.checkpoint.passed_over.len(), 1, "{opened:?}");
    assert_eq!(
        opened.recovered, acked,
        "the entries after the older one replayed"
    );
    assert!(store.restore_points().is_empty());
    let [incident] = &opened.incidents[..] else {
        panic!("{:?}", opened.incidents)
    };
    assert!(
        matches!(
            incident.what,
            What::Checkpoints {
                damaged: true,
                by_administrator: false,
                ..
            }
        ),
        "{incident:?}"
    );
    assert!(names_point(incident, "point", number), "{incident:?}");
    drop(store);
    sim.restart();
    let (mut store, opened) = Store::open(fs.clone(), CONFIG).unwrap();
    assert_eq!(opened.incidents, std::slice::from_ref(incident));
    // Acknowledged as a fresh read shows it.
    let reading = store.incidents().unwrap();
    assert_eq!(reading.incidents, std::slice::from_ref(incident));
    assert_eq!(store.acknowledge(&reading.shown).unwrap(), 1);
    drop(store);
    sim.restart();
    let (_, opened) = Store::open(fs, CONFIG).unwrap();
    assert!(opened.incidents.is_empty());
    assert!(opened.journal.is_clean());
}

/// The device fails every read of the newest checkpoint's meta stream: no
/// open gives it up, and none records anything; the administrator's call,
/// given the approval the error carries, records it and then gives it up.
#[test]
fn a_read_that_keeps_failing_is_given_up_only_by_the_explicit_call() {
    let (sim, flaky, meta, number, acked) = with_a_point(71);
    *flaky.bad.lock().unwrap() = Some((
        pagefile::FILE.to_owned(),
        meta * crate::page::PAGE_SIZE as u64 + 64,
    ));
    let fs: Arc<dyn Fs> = Arc::new(flaky);
    let mut approval = None;
    for _ in 0..2 {
        sim.restart();
        let failed = Store::open(fs.clone(), CONFIG);
        let Err(e @ OpenError::Pages(p @ pagefile::OpenError::Unreadable { .. })) = &failed else {
            panic!("{failed:?}")
        };
        assert!(e.remedy().contains("Store::give_up_pages"), "{e}");
        approval = p.give_up().cloned();
    }
    sim.restart();
    let recorded = Store::read_incidents(&fs).unwrap().incidents;
    assert!(recorded.is_empty(), "nothing given up, nothing recorded");
    sim.restart();
    let (store, opened) =
        Store::give_up_pages(fs.clone(), CONFIG, &approval.expect("an approval")).unwrap();
    assert_eq!(opened.checkpoint.passed_over.len(), 1);
    assert_eq!(opened.recovered, acked);
    assert!(store.restore_points().is_empty());
    let [incident] = &opened.incidents[..] else {
        panic!("{:?}", opened.incidents)
    };
    assert!(
        matches!(
            incident.what,
            What::Checkpoints {
                by_administrator: true,
                ..
            }
        ),
        "{incident:?}"
    );
    assert!(names_point(incident, "point", number), "{incident:?}");
}

/// An acceptance renames what it sets aside and then fails before `state`
/// records it: the next plan names each of those segments with where it
/// went and its entries, from the acceptance's record, and accepting that
/// plan reports them so.
#[test]
fn an_acceptance_interrupted_after_its_renames_is_understood_by_the_next_plan() {
    let s = Shaped::new();
    s.remove(1);
    s.sim.restart();
    let plan = Store::plan_damage(s.fs(), SHAPE_CONFIG).unwrap();
    let prefix = plan.prefix.clone().expect("something set aside");
    let moved: Vec<(u64, Option<u64>, Option<u64>)> = plan
        .files
        .iter()
        .filter(|f| matches!(f.fate, log::Fate::SetAside { .. }))
        .map(|f| (f.number, f.first, f.last))
        .collect();
    assert!(!moved.is_empty(), "{plan:?}");
    // `state`'s own open writes three copies; the acceptance's update is
    // the next write, and fails.
    *s.flaky.fail_writes.lock().unwrap() =
        Some((crate::state::FILE.to_owned(), 3, ErrorKind::Write));
    s.sim.restart();
    let failed = Store::accept_damage(s.fs(), SHAPE_CONFIG, &plan);
    assert!(failed.is_err(), "{failed:?}");
    *s.flaky.fail_writes.lock().unwrap() = None;
    s.sim.restart();
    let again = Store::plan_damage(s.fs(), SHAPE_CONFIG).unwrap();
    for &(number, first, last) in &moved {
        let to = format!("{}/{prefix}{number:016x}", log::FOLDER);
        assert!(s.bytes(&to).is_some(), "{to} is there");
        let fate = again.files.iter().find(|f| f.number == number).unwrap();
        assert_eq!(
            fate.fate,
            log::Fate::MovedEarlier { to: to.clone() },
            "{again:?}"
        );
        assert_eq!((fate.first, fate.last), (first, last), "{again:?}");
    }
    s.sim.restart();
    let (_, opened) = Store::accept_damage(s.fs(), SHAPE_CONFIG, &again).unwrap();
    let Some(GaveUp::Damage(accepted)) = &opened.gave_up else {
        panic!("{opened:?}")
    };
    for &(number, _, _) in &moved {
        let given = accepted
            .given_up
            .iter()
            .find(|g| g.number == number)
            .unwrap();
        assert_eq!(
            given.moved_to.as_deref(),
            Some(format!("{}/{prefix}{number:016x}", log::FOLDER).as_str())
        );
    }
}

/// Round 1 of #766, Sol's second finding: a plan names a missing segment
/// as set aside earlier only while `state` is the one that acceptance's
/// plan was made against. An acceptance keeps a prefix and sets the rest
/// aside; appends list a set-aside number again; that newer file gone, the
/// next plan says it is missing, though the record not acknowledged still
/// names the older file set aside under that number.
#[test]
fn a_number_listed_again_is_not_taken_for_one_set_aside_earlier() {
    let s = Shaped::new();
    let tag = s.tags_in(2)[1];
    s.damage(tag, 100, 4);
    s.sim.restart();
    let plan = Store::plan_damage(s.fs(), SHAPE_CONFIG).unwrap();
    let after = plan.listed.first + plan.listed.count;
    let parked: Vec<u64> = plan
        .files
        .iter()
        .filter(|f| matches!(f.fate, log::Fate::SetAside { .. }) && f.number >= after)
        .map(|f| f.number)
        .collect();
    assert!(
        plan.listed.count > 0 && parked.first() == Some(&after),
        "{plan:?}"
    );
    s.sim.restart();
    let (mut store, _) = Store::accept_damage(s.fs(), SHAPE_CONFIG, &plan).unwrap();
    // Appends until that number is listed again.
    while store.log_segments().first + store.log_segments().count <= after {
        store
            .append(s.file, &put(b"again", &[9; SHAPE_PAYLOAD]))
            .unwrap();
        store.flush().unwrap();
    }
    drop(store);
    s.sim.restart();
    let fs = s.sim.fs();
    fs.remove(&format!("{}/{after:016x}", log::FOLDER)).unwrap();
    fs.flush_folder(log::FOLDER).unwrap();
    s.sim.restart();
    let incidents = Store::read_incidents(&s.fs()).unwrap().incidents;
    let recorded = incidents.iter().any(|i| match &i.what {
        What::LogDamage { plan, .. } => plan
            .files()
            .any(|f| f.number == after && matches!(f.fate, log::Fate::SetAside { .. })),
        _ => false,
    });
    assert!(
        recorded,
        "the record names {after} set aside: {incidents:?}"
    );
    s.sim.restart();
    let again = Store::plan_damage(s.fs(), SHAPE_CONFIG).unwrap();
    let fate = again.files.iter().find(|f| f.number == after).unwrap();
    assert_eq!(fate.fate, log::Fate::Missing, "{again:?}");
}

/// Round 3 of #766 (answer 4): a record equal to one not acknowledged is
/// not written again. The store records that the last batch may be lost,
/// then its act fails (the settling open's write of `state`), at every
/// start, more times than the journal holds records: the journal holds one
/// record of it, and once the act can run the store opens.
#[test]
fn a_record_already_held_is_not_written_again() {
    let s = Shaped::new();
    s.damage_newest_state();
    let last = *s.entries.keys().last().unwrap();
    s.damage(last, 100, 4);
    *s.flaky.fail_after_journal.lock().unwrap() = Some(crate::state::FILE.to_owned());
    for round in 0..incident::MAX_RECORDS + 4 {
        s.flaky.ops.lock().unwrap().clear();
        s.sim.restart();
        let failed = Store::open(s.fs(), SHAPE_CONFIG);
        let Err(e) = &failed else {
            panic!("round {round}: the act ran")
        };
        assert!(
            matches!(peel(e), OpenError::Log(LogError::State(_))),
            "round {round}: {e}"
        );
    }
    *s.flaky.fail_after_journal.lock().unwrap() = None;
    s.sim.restart();
    let (_, opened) = Store::open(s.fs(), SHAPE_CONFIG).unwrap();
    let batches: Vec<&Incident> = opened
        .incidents
        .iter()
        .filter(|i| matches!(i.what, What::LastBatch { .. }))
        .collect();
    assert_eq!(batches.len(), 1, "{:?}", opened.incidents);
    assert!(opened.last_batch_may_be_lost);
}

/// A give-up path to crash, built once: the disk as the call finds it (and
/// a place of it the device keeps failing to read), what must not go
/// missing without an incident (a restore point, by name and the checkpoint
/// that kept it; the last entry answered as stored), and the call.
struct GivingUp {
    image: Vec<(String, Option<Vec<u8>>)>,
    bad: Option<(String, u64)>,
    config: Config,
    point: Option<(String, u64)>,
    acked: u64,
    call: OpenCall,
    /// The incident the path records: every open after a crash reports
    /// one of it.
    kind: fn(&What) -> bool,
    /// Its acts: each the kind of its record, and the changes (call, path)
    /// it makes only once a record of that kind is durable, from the call's
    /// open of the journal on, and never while a record is being written.
    /// The log, `state` and the page file; the log and `state` where the
    /// page file's ordinary open comes first; for the unreadable end, given
    /// up after an ordinary open (section 6.12), the fence's new segment
    /// file.
    acts: Vec<(u16, Guard)>,
}

/// The changes (call, path) an act makes.
type Guard = fn(&str, &str) -> bool;

/// A change of the log, `state` or the page file.
fn all_three(op: &str, path: &str) -> bool {
    log_and_state(op, path) || pages(op, path)
}

/// A change of the page file.
fn pages(op: &str, path: &str) -> bool {
    is_change(op) && path == pagefile::FILE
}

/// A change of the log or `state`.
fn log_and_state(op: &str, path: &str) -> bool {
    is_change(op) && (path == crate::state::FILE || path.starts_with(log::FOLDER))
}

/// A segment file made: the fence after an unreadable end.
fn fence(op: &str, path: &str) -> bool {
    op == "create"
        && path
            .strip_prefix(&format!("{}/", log::FOLDER))
            .is_some_and(|name| name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn is_change(op: &str) -> bool {
    matches!(op, "write" | "create" | "remove")
}

/// A call that opens the store.
type OpenCall = Box<dyn Fn(Arc<dyn Fs>) -> Result<(Store, Opened), OpenError>>;

impl GivingUp {
    /// A new simulated disk holding the image, its folder failing reads
    /// of `bad`, and what the folder sees.
    fn disk(&self) -> (Sim, Arc<dyn Fs>, Ops) {
        let sim = Sim::new(90);
        let flaky = Flaky::new(&sim);
        *flaky.bad.lock().unwrap() = self.bad.clone();
        let ops = flaky.ops.clone();
        let fs = sim.fs();
        fs.create_root().unwrap();
        let mut folders = vec![String::new()];
        for (path, bytes) in &self.image {
            match bytes {
                None if !path.is_empty() => {
                    fs.create_folder(path).unwrap();
                    folders.push(path.clone());
                }
                None => {}
                Some(bytes) => {
                    let file = fs.create(path, sys::FileOptions::PLAIN).unwrap();
                    file.write_at(0, bytes).unwrap();
                    file.flush().unwrap();
                }
            }
        }
        for folder in folders.iter().rev() {
            fs.flush_folder(folder).unwrap();
        }
        sim.restart();
        (sim, Arc::new(flaky), ops)
    }
}

/// Whether, from the first open of the journal in `ops`, each act's
/// changes come after a record of its own kind was durable, and none while
/// a record is being written. A record appended is durable once the
/// journal's file is flushed; a journal made, once `incidents.new` was
/// flushed after its write and before its rename to `incidents`, and the
/// store folder flushed after that.
fn recorded_before_acting(
    ops: &[(&'static str, String, Option<u16>)],
    acts: &[(u16, Guard)],
) -> Result<(), String> {
    /// The record being written, of its kind.
    enum Pending {
        Appended(u16),
        Made {
            kind: u16,
            flushed: bool,
            renamed: bool,
        },
    }
    let Some(read) = ops
        .iter()
        .position(|(op, path, _)| *op == "open" && path == incident::FILE)
    else {
        return Ok(());
    };
    let mut durable: Vec<u16> = Vec::new();
    let mut pending: Option<Pending> = None;
    for (op, path, kind) in &ops[read..] {
        match (*op, path.as_str(), &mut pending) {
            ("write", incident::FILE, _) => pending = kind.map(Pending::Appended),
            ("flush", incident::FILE, Some(Pending::Appended(kind))) => {
                durable.push(*kind);
                pending = None;
            }
            ("write", incident::NEW_FILE, _) => {
                pending = kind.map(|kind| Pending::Made {
                    kind,
                    flushed: false,
                    renamed: false,
                })
            }
            (
                "flush",
                incident::NEW_FILE,
                Some(Pending::Made {
                    flushed,
                    renamed: false,
                    ..
                }),
            ) => *flushed = true,
            ("create", incident::FILE, Some(Pending::Made { renamed, .. })) => *renamed = true,
            (
                "flush_folder",
                "",
                Some(Pending::Made {
                    kind,
                    flushed: true,
                    renamed: true,
                }),
            ) => {
                durable.push(*kind);
                pending = None;
            }
            (op, path, _) => {
                for (kind, guarded) in acts {
                    if !guarded(op, path) {
                        continue;
                    }
                    if pending.is_some() {
                        return Err(format!("{op} {path} while a record was being written"));
                    }
                    if !durable.contains(kind) {
                        return Err(format!(
                            "{op} {path} before its own record (kind {kind}) was durable"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Open the store as an administrator would after a failure: again, and
/// through whichever explicit call the error names.
fn settle_open(sim: &Sim, fs: &Arc<dyn Fs>, config: Config) -> (Store, Opened) {
    for _ in 0..12 {
        sim.restart();
        let opened = match Store::open(fs.clone(), config) {
            Ok(opened) => return opened,
            Err(e) => match peel(&e) {
                OpenError::LogDamaged(_) => {
                    sim.restart();
                    plan_and_accept(fs.clone(), config)
                }
                OpenError::UnreadableEnd { last, .. } => {
                    sim.restart();
                    Store::give_up_unreadable_end(fs.clone(), config, *last)
                }
                OpenError::Pages(p) if p.give_up().is_some() => {
                    let approval = p.give_up().cloned().expect("checked");
                    sim.restart();
                    Store::give_up_pages(fs.clone(), config, &approval)
                }
                _ => continue,
            },
        };
        if let Ok(opened) = opened {
            return opened;
        }
    }
    panic!("the store does not open after the crash")
}

/// The newest checkpoint's meta stream, as a place of the page file.
fn meta_place(meta: u64) -> u64 {
    meta * crate::page::PAGE_SIZE as u64 + 64
}

/// Every give-up path, with a crash at each of its steps, settled one of
/// three ways in turn (all three in the long run): at the next open that
/// succeeds, what is missing (the restore point whose keep returned,
/// entries answered as stored) is named by an incident that open reports.
/// Each path's incident is reported after some crash, and the paths that
/// can lose a restore point or an entry answered as stored reach a case
/// where one is missing and named.
#[test]
fn every_give_up_names_what_it_gave_up_after_a_crash_at_every_step() {
    give_ups_crashed_at_every_step(false);
}

#[test]
#[ignore = "long: every step of the five give-up paths, each settled three ways (about 1 minute in debug)"]
fn long_every_give_up_names_what_it_gave_up_after_a_crash_at_every_step() {
    give_ups_crashed_at_every_step(true);
}

fn give_ups_crashed_at_every_step(every_fate: bool) {
    type Build = fn() -> GivingUp;
    let paths: [(&str, Build); 8] = [
        ("the page file's damage, by the store", || {
            let (sim, _, meta, number, acked) = with_a_point(72);
            sim.damage(pagefile::FILE, meta_place(meta), 8).unwrap();
            GivingUp {
                image: sim.image(),
                bad: None,
                config: CONFIG,
                point: Some(("point".into(), number)),
                acked: acked.index,
                call: Box::new(|fs| Store::open(fs, CONFIG)),
                kind: |w| matches!(w, What::Checkpoints { damaged: true, .. }),
                acts: vec![(incident::CHECKPOINTS, all_three)],
            }
        }),
        ("a read of the page file, by the administrator", || {
            let (sim, flaky, meta, number, acked) = with_a_point(73);
            let bad = Some((pagefile::FILE.to_owned(), meta_place(meta)));
            *flaky.bad.lock().unwrap() = bad.clone();
            let Err(OpenError::Pages(e)) = Store::open(Arc::new(flaky), CONFIG) else {
                panic!("the read fails")
            };
            let approval = e.give_up().cloned().expect("an approval");
            sim.restart();
            GivingUp {
                image: sim.image(),
                bad,
                config: CONFIG,
                point: Some(("point".into(), number)),
                acked: acked.index,
                call: Box::new(move |fs| Store::give_up_pages(fs, CONFIG, &approval)),
                kind: |w| {
                    matches!(
                        w,
                        What::Checkpoints {
                            by_administrator: true,
                            ..
                        }
                    )
                },
                acts: vec![(incident::CHECKPOINTS, all_three)],
            }
        }),
        ("the log's damage, accepted", || {
            let s = Shaped::new();
            s.remove(1);
            s.sim.restart();
            let plan = Store::plan_damage(s.fs(), SHAPE_CONFIG).unwrap();
            s.sim.restart();
            GivingUp {
                image: s.sim.image(),
                bad: None,
                config: SHAPE_CONFIG,
                point: None,
                acked: s.durable.index,
                call: Box::new(move |fs| Store::accept_damage(fs, SHAPE_CONFIG, &plan)),
                kind: |w| matches!(w, What::LogDamage { .. }),
                acts: vec![(incident::LOG_DAMAGE, log_and_state)],
            }
        }),
        ("the log's unreadable end", || {
            let s = Shaped::new();
            let bad = Some((s.segments[3].clone(), s.end_of_batches(3)));
            *s.flaky.bad.lock().unwrap() = bad.clone();
            s.sim.restart();
            let Err(OpenError::UnreadableEnd { last, .. }) = Store::open(s.fs(), SHAPE_CONFIG)
            else {
                panic!("the end is unreadable")
            };
            s.sim.restart();
            GivingUp {
                image: s.sim.image(),
                bad,
                config: SHAPE_CONFIG,
                point: None,
                acked: s.durable.index,
                call: Box::new(move |fs| Store::give_up_unreadable_end(fs, SHAPE_CONFIG, last)),
                kind: |w| matches!(w, What::UnreadableEnd { .. }),
                acts: vec![(incident::UNREADABLE_END, fence)],
            }
        }),
        (
            "the page file's damage and the last batch, two give-ups in one open",
            || {
                let s = Shaped::new();
                s.damage_newest_state();
                let last = *s.entries.keys().last().unwrap();
                s.damage(last, 100, 4);
                s.sim.damage(pagefile::FILE, meta_place(s.meta), 8).unwrap();
                s.sim.restart();
                GivingUp {
                    image: s.sim.image(),
                    bad: None,
                    config: SHAPE_CONFIG,
                    point: None,
                    acked: s.durable.index,
                    call: Box::new(|fs| Store::open(fs, SHAPE_CONFIG)),
                    kind: |w| matches!(w, What::LastBatch { .. }),
                    acts: vec![
                        (incident::CHECKPOINTS, pages),
                        (incident::LAST_BATCH, log_and_state),
                    ],
                }
            },
        ),
        ("the last batch after a passed-over copy of state", || {
            let s = Shaped::new();
            // The newest copy of `state` damaged: the marker read is one
            // advance behind; and the batch after it damaged too.
            s.damage_newest_state();
            let last = *s.entries.keys().last().unwrap();
            s.damage(last, 100, 4);
            s.sim.restart();
            GivingUp {
                image: s.sim.image(),
                bad: None,
                config: SHAPE_CONFIG,
                point: None,
                acked: s.durable.index,
                call: Box::new(|fs| Store::open(fs, SHAPE_CONFIG)),
                kind: |w| matches!(w, What::LastBatch { .. }),
                acts: vec![(incident::LAST_BATCH, log_and_state)],
            }
        }),
        (
            "the log's damage accepted after a passed-over copy of state",
            || {
                let s = Shaped::new();
                s.remove(1);
                s.damage_newest_state();
                s.sim.restart();
                let plan = Store::plan_damage(s.fs(), SHAPE_CONFIG).unwrap();
                s.sim.restart();
                GivingUp {
                    image: s.sim.image(),
                    bad: None,
                    config: SHAPE_CONFIG,
                    point: None,
                    acked: s.durable.index,
                    call: Box::new(move |fs| Store::accept_damage(fs, SHAPE_CONFIG, &plan)),
                    kind: |w| {
                        matches!(
                            w,
                            What::LogDamage {
                                last_batch_after: Some(_),
                                ..
                            }
                        )
                    },
                    acts: vec![(incident::LOG_DAMAGE, log_and_state)],
                }
            },
        ),
        ("a lost journal, made again", || {
            let s = Shaped::new();
            s.sim.fs().remove(incident::FILE).unwrap();
            s.sim.fs().flush_folder("").unwrap();
            s.sim.restart();
            GivingUp {
                image: s.sim.image(),
                bad: None,
                config: SHAPE_CONFIG,
                point: None,
                acked: s.durable.index,
                call: Box::new(|fs| Store::open(fs, SHAPE_CONFIG)),
                kind: |w| *w == What::JournalLost,
                acts: vec![(incident::JOURNAL_LOST, all_three)],
            }
        }),
    ];
    for (name, build) in paths {
        let g = build();
        let steps = {
            let (sim, fs, _) = g.disk();
            let begin = sim.steps();
            (g.call)(fs).unwrap_or_else(|e| panic!("{name}: {e}"));
            sim.steps() - begin
        };
        eprintln!("{name}: {steps} steps");
        let mut missing = 0;
        let mut reported = 0;
        let all = [Fates::KeepAll, Fates::LoseAll, Fates::Drawn];
        for step in 1..=steps {
            let fates_now = if every_fate {
                &all[..]
            } else {
                &all[step as usize % 3..step as usize % 3 + 1]
            };
            for &fates in fates_now {
                let (sim, fs, ops) = g.disk();
                sim.set_crash_fates(fates);
                sim.place(sim.steps() + step, Fault::Crash);
                let crashed = (g.call)(fs.clone());
                assert!(crashed.is_err(), "{name}, step {step}: the crash fired");
                let case = format!("{name}, step {step}, {fates:?}");
                {
                    let ops = ops.lock().unwrap().clone();
                    if let Err(e) = recorded_before_acting(&ops, &g.acts) {
                        panic!("{case}: {e}: {ops:?}");
                    }
                }
                // What the journal holds after the stop, each record the
                // next open reports as it is, number and all.
                sim.restart();
                let before = Store::read_incidents(&fs).unwrap().incidents;
                let (store, opened) = settle_open(&sim, &fs, g.config);
                reported += opened.incidents.len();
                for incident in &before {
                    assert!(
                        opened.incidents.contains(incident),
                        "{case}: incident {} was in the journal after the stop and is not \
                         reported: {:?}",
                        incident.number,
                        opened.incidents
                    );
                }
                assert!(
                    opened.incidents.iter().any(|i| (g.kind)(&i.what)),
                    "{case}: no incident of the path: {:?}",
                    opened.incidents
                );
                if let Some((point, number)) = &g.point {
                    if !store.restore_points().iter().any(|rp| rp.name == *point) {
                        missing += 1;
                        assert!(
                            opened
                                .incidents
                                .iter()
                                .any(|i| names_point(i, point, *number)),
                            "{case}: {point} is gone, and no incident names it: {:?}",
                            opened.incidents
                        );
                    }
                }
                let at = opened.recovered.index;
                if at < g.acked {
                    missing += 1;
                    let named = opened.incidents.iter().any(|i| match &i.what {
                        What::LogDamage {
                            plan,
                            last_batch_after,
                        } => plan.kept.index.min(last_batch_after.unwrap_or(u64::MAX)) <= at,
                        What::UnreadableEnd { last, .. } => last.index <= at,
                        What::LastBatch { after } => *after <= at,
                        _ => false,
                    });
                    assert!(
                        named,
                        "{case}: entry {} was answered as stored, the store opened at {at}, and \
                         no incident names it: {:?}",
                        g.acked, opened.incidents
                    );
                }
            }
        }
        eprintln!("{name}: {missing} missing and named, {reported} incidents reported");
        assert!(reported > 0, "{name}: no incident was reported at any step");
        let can_lose = !name.contains("unreadable end") && !name.contains("journal");
        assert!(
            !can_lose || missing > 0,
            "{name}: nothing went missing at any step"
        );
    }
}

/// An entry that writes far more pages than its first reservation is
/// applied once: its unit sets more aside as it runs short and goes on
/// ([#1614](https://github.com/OpenMaker-Dev/openmaker/issues/1614)), and
/// the replay of it after a restart gives the same tree.
#[test]
fn a_large_entry_is_applied_once() {
    let sim = Sim::new(71);
    let (mut store, _) = made(&sim);
    let file = add_file(&mut store, "f");
    // Forty leaves of four values of 3,900 bytes, each filled by an entry
    // of its own; then one small entry that changes a key in each, writing
    // every leaf again, past the first reservation's 8 pages.
    let key = |leaf: u32, n: u32| vec![leaf.to_be_bytes().to_vec(), n.to_be_bytes().to_vec()];
    for leaf in 0..40 {
        let edits = (0..4)
            .map(|n| Edit::leaf(key(leaf, n), vec![0x5a; 3_900]))
            .collect();
        store
            .append(
                file,
                &Payload::Change(Change {
                    edits,
                    ..Change::default()
                }),
            )
            .unwrap();
        store.flush().unwrap();
        store.checkpoint(None).unwrap();
    }
    let edits = (0..40)
        .map(|leaf| Edit::leaf(key(leaf, 0), vec![1]))
        .collect();
    let appended = store
        .append(
            file,
            &Payload::Change(Change {
                edits,
                ..Change::default()
            }),
        )
        .unwrap();
    store.flush().unwrap();
    assert!(appended.extended > 0, "{appended:?}");
    assert_eq!(appended.applications, 1, "{appended:?}");
    let hash = store
        .view()
        .unwrap()
        .file_tree(file)
        .unwrap()
        .unwrap()
        .hash();
    drop(store);
    let (store, opened) = reopened(&sim).unwrap();
    assert_eq!(opened.replayed, 1, "{opened:?}");
    let again = store
        .view()
        .unwrap()
        .file_tree(file)
        .unwrap()
        .unwrap()
        .hash();
    assert_eq!(again, hash);
}

/// A member's required end (server-storage.md 7.5): recorded only in
/// repair, in both copies of `state`, kept as recorded across a restart;
/// and the record cleared only once it is known and the log is durable
/// through it, in both copies too.
#[test]
fn a_member_records_its_required_end_and_leaves_repair_only_durable_through_it() {
    let sim = Sim::new(41);
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    Store::create_member(fs.clone(), &sim.random(), CONFIG).unwrap();
    let (mut store, _) = Store::open_member(fs.clone(), CONFIG, Fencing::Kept).unwrap();
    // Not in repair: no required end.
    assert!(matches!(
        store.record_required_end(2),
        Err(WriteError::Rule(_))
    ));
    store
        .log
        .update_state(|v| v.repair = Some(Repair { required_end: None }))
        .unwrap();
    // Not yet known: no leaving.
    assert!(matches!(store.leave_repair(), Err(WriteError::Rule(_))));
    store.record_required_end(2).unwrap();
    let in_both = |sim: &Sim| {
        let bytes = sim.durable(crate::state::FILE).unwrap();
        crate::state::copies_in(&bytes).map(|c| c.unwrap().1.repair)
    };
    let known = Some(Repair {
        required_end: Some(2),
    });
    assert_eq!(in_both(&sim), [known, known]);
    // Durable through 0: no leaving.
    assert!(matches!(store.leave_repair(), Err(WriteError::Rule(_))));
    // A restart keeps the end as recorded, whatever the log says.
    drop(store);
    let (mut store, _) = Store::open_member(fs.clone(), CONFIG, Fencing::Kept).unwrap();
    assert_eq!(store.repair_record(), known);
    store.propose(1, 0, &Payload::Empty).unwrap();
    store.propose(1, 0, &Payload::Empty).unwrap();
    store.flush_member(0).unwrap();
    store.leave_repair().unwrap();
    assert_eq!(store.repair_record(), None);
    assert_eq!(in_both(&sim), [None, None]);
    drop(store);
    let (store, _) = Store::open_member(fs, CONFIG, Fencing::Kept).unwrap();
    assert_eq!(store.repair_record(), None);
}

/// The clearing of a member's repair record outlasts a crash at every step
/// of it (server-storage.md 7.5): the next open finds the record as it was,
/// with its known required end, or cleared, and both outcomes are reached;
/// or, where the crash tore the copy it was writing beside a log that ends
/// at the marker, a new sign, and the member is in repair again with its
/// end not yet known (section 6.1: such a tear cannot be told from a lost
/// advance).
#[test]
fn a_member_s_leaving_outlasts_a_crash_at_every_step() {
    let build = || {
        let sim = Sim::new(43);
        let fs: Arc<dyn Fs> = Arc::new(sim.fs());
        Store::create_member(fs.clone(), &sim.random(), CONFIG).unwrap();
        let (mut store, _) = Store::open_member(fs.clone(), CONFIG, Fencing::Kept).unwrap();
        store
            .log
            .update_state(|v| v.repair = Some(Repair { required_end: None }))
            .unwrap();
        store.record_required_end(1).unwrap();
        store.propose(1, 0, &Payload::Empty).unwrap();
        store.flush_member(0).unwrap();
        (sim, fs, store)
    };
    let steps = {
        let (sim, _, mut store) = build();
        let begin = sim.steps();
        store.leave_repair().unwrap();
        sim.steps() - begin
    };
    let known = Some(Repair {
        required_end: Some(1),
    });
    let mut seen = [0u64; 2];
    for step in 1..=steps {
        for fates in [Fates::KeepAll, Fates::LoseAll, Fates::Drawn] {
            let (sim, fs, mut store) = build();
            sim.set_crash_fates(fates);
            sim.place(sim.steps() + step, Fault::Crash);
            assert!(store.leave_repair().is_err(), "step {step}");
            drop(store);
            sim.restart();
            sim.set_crash_fates(Fates::Drawn);
            let (store, opened) = Store::open_member(fs, CONFIG, Fencing::Kept).unwrap();
            let record = store.repair_record();
            let sign = opened.passed_over_state.is_some() && opened.last_batch_may_be_lost;
            if record == Some(Repair { required_end: None }) {
                assert!(sign, "step {step}");
                continue;
            }
            assert!(
                record == known || record.is_none(),
                "step {step}: {record:?}"
            );
            seen[usize::from(record.is_none())] += 1;
        }
    }
    assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
}

/// The payloads of a state to copy: a file, then changes to it, some with
/// values long enough to spill to overflow pages.
fn copy_payloads(n: u64) -> Vec<(u64, Payload)> {
    let mut out = vec![(
        1,
        Payload::File(FileEvent::Added {
            name: b"copied".to_vec(),
            flags: 0,
            page0: vec![7; 16],
        }),
    )];
    for i in 2..=n {
        let mut edits = Vec::new();
        for k in 0..6u64 {
            let len = if (i + k) % 7 == 0 { 5_000 } else { 300 };
            let path = vec![b"r".to_vec(), ((i * 6 + k) % 40).to_be_bytes().to_vec()];
            edits.push(Edit::leaf(path, vec![(i + k) as u8; len]));
        }
        let change = Change {
            edits,
            ..Change::default()
        };
        out.push((1, Payload::Change(change)));
    }
    out
}

/// A member store on its own disk holding `payloads`, committed, published
/// and checkpointed.
fn copy_member(seed: u64, payloads: &[(u64, Payload)]) -> (Sim, Arc<dyn Fs>, Store) {
    let sim = Sim::new(seed);
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    Store::create_member(fs.clone(), &sim.random(), CONFIG).unwrap();
    let (mut store, _) = Store::open_member(fs.clone(), CONFIG, Fencing::Kept).unwrap();
    for (file, payload) in payloads {
        store.propose(1, *file, payload).unwrap();
        let durable = store.flush_member(0).unwrap();
        store.set_committed(durable.index).unwrap();
        store.publish(durable.index).unwrap();
    }
    store.checkpoint_member().unwrap();
    (sim, fs, store)
}

/// Every page of every tree of `store`'s newest version reads back,
/// checked against the hash its parent holds.
fn trees_whole(store: &Store) -> Result<u64, String> {
    use crate::page::PageStore;
    let mut pages = 0;
    for (name, root) in store.pages.trees() {
        let mut stack = vec![(root.page, root.hash)];
        while let Some((n, h)) = stack.pop() {
            let page = store
                .pages
                .read_fresh(n, &h)
                .map_err(|f| format!("tree {name}, page {n}: {f}"))?;
            pages += 1;
            stack.extend(page.references());
        }
    }
    Ok(pages)
}

/// Runs a copy of `leader`'s state into `member` by hand, each request
/// answered within `bytes`, and installs it.
fn copy_state(
    leader: &mut Store,
    member: &mut Store,
    bytes: u64,
) -> Result<Option<copy::Installed>, WriteError> {
    let to = member.server();
    let offered = leader.offer_state(to, 1, 1)?.expect("a checkpoint to pin");
    assert!(member.begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)?);
    for _ in 0..10_000 {
        let want = member.state_want().unwrap();
        let give = leader.give_state(to, 1, &want, bytes).unwrap();
        let Some((_, complete)) = member.take_state(&give)? else {
            return Ok(None);
        };
        if complete {
            return member.install_state();
        }
    }
    panic!("the copy did not end");
}

/// A member copies its leader's state (section 7.5, "State, as built"):
/// with nothing in common, and holding an older state of the same log,
/// whose unchanged pages it keeps. Either way it ends with the leader's
/// root hashes, every page whole, its log beginning after the installed
/// entry, and opens again on the installed state.
#[test]
fn a_member_installs_its_leader_s_state_and_opens_on_it() {
    let payloads = copy_payloads(60);
    for common in [0usize, 40] {
        let (_, _, mut leader) = copy_member(61, &payloads);
        let (_, fs, mut member) = copy_member(62, &payloads[..common]);
        let before = trees_whole(&member).unwrap();
        let installed = copy_state(&mut leader, &mut member, 16 << 10)
            .unwrap()
            .expect("installed");
        assert_eq!(installed.at.index, 60);
        assert!(!installed.kept_log);
        assert_eq!(member.root_hashes(), leader.root_hashes());
        let pages = trees_whole(&member).unwrap();
        assert!(pages > before, "{pages} pages, {before} before");
        assert_eq!(member.log_base().index, 60);
        assert_eq!(member.published().index, 60);
        assert_eq!(member.committed_position(), 60);
        assert_eq!(
            member.checkpoints().len(),
            1,
            "the older checkpoint retired"
        );
        let hashes = member.root_hashes();
        drop(member);
        let (member, _) = Store::open_member(fs, CONFIG, Fencing::Kept).unwrap();
        assert_eq!(member.published().index, 60);
        assert_eq!(member.root_hashes(), hashes);
        trees_whole(&member).unwrap();
    }
}

/// A member whose log runs past the leader's: `common` entries of
/// `payloads` committed and published, then `own` entries of its own
/// (other values than its leader's), flushed and never committed.
fn member_with_tail(
    seed: u64,
    payloads: &[(u64, Payload)],
    common: usize,
    own: u64,
) -> (Sim, Arc<dyn Fs>, Store) {
    let (sim, fs, mut store) = copy_member(seed, &payloads[..common]);
    for k in 0..own {
        let change = Change {
            edits: vec![Edit::leaf(
                vec![b"own".to_vec(), k.to_be_bytes().to_vec()],
                vec![0xee; 200],
            )],
            ..Change::default()
        };
        store.propose(1, 1, &Payload::Change(change)).unwrap();
        store.flush_member(common as u64).unwrap();
    }
    (sim, fs, store)
}

/// A member that holds its leader's log through `held`, durable, its
/// committed and published entry at `common`.
fn member_holding(
    seed: u64,
    payloads: &[(u64, Payload)],
    common: usize,
    held: usize,
) -> (Sim, Arc<dyn Fs>, Store) {
    let (sim, fs, mut store) = copy_member(seed, &payloads[..common]);
    for (file, payload) in &payloads[common..held] {
        store.propose(1, *file, payload).unwrap();
        store.flush_member(common as u64).unwrap();
    }
    (sim, fs, store)
}

/// A copy and its install outlast a crash at every disk call (format
/// section 6.8), under every fate of what was not flushed, in each shape of
/// a member's log: it ends before the installed entry; it runs past it with
/// the member's own entries, its marker past it; it holds it (kept). The
/// member opens on its old state or on the installed one, each whole, with
/// the root hashes of its entry, and both are reached in each shape; an
/// open after a crash between the install's checkpoint and its last update
/// of `state` finishes the install by the record `state` holds.
#[test]
fn a_copy_and_its_install_outlast_a_crash_at_every_disk_call() {
    let payloads = copy_payloads(40);
    // The leader: entries 1 to 40, its newest checkpoint at 30.
    let leader = || {
        let (sim, fs, mut l) = copy_member(71, &payloads[..30]);
        for (file, payload) in &payloads[30..40] {
            l.propose(1, *file, payload).unwrap();
            let d = l.flush_member(0).unwrap();
            l.set_committed(d.index).unwrap();
            l.publish(d.index).unwrap();
        }
        (sim, fs, l)
    };
    let new = {
        let (_, _, l) = copy_member(71, &payloads[..30]);
        l.root_hashes()
    };
    type Build = fn(&[(u64, Payload)]) -> (Sim, Arc<dyn Fs>, Store);
    let shapes: [(&str, Build, bool); 3] = [
        (
            "its log ends before the state",
            |p| copy_member(72, &p[..12]),
            false,
        ),
        (
            "its own log runs past the state",
            |p| member_with_tail(72, p, 12, 28),
            false,
        ),
        (
            "its log holds the state",
            |p| member_holding(72, p, 12, 40),
            true,
        ),
    ];
    for (name, build, kept) in shapes {
        let (old, steps) = {
            let (_, _, mut l) = leader();
            let (sim, _, mut member) = build(&payloads);
            let old = member.root_hashes();
            let begin = sim.steps();
            let installed = copy_state(&mut l, &mut member, 16 << 10).unwrap().unwrap();
            assert_eq!(installed.kept_log, kept, "{name}");
            (old, sim.steps() - begin)
        };
        let mut seen = [0u64; 2];
        let mut finished = 0;
        for step in 1..=steps {
            for fates in [Fates::KeepAll, Fates::LoseAll, Fates::Drawn] {
                let (_, _, mut l) = leader();
                let (sim, fs, mut member) = build(&payloads);
                sim.set_crash_fates(fates);
                sim.place(sim.steps() + step, Fault::Crash);
                let r = copy_state(&mut l, &mut member, 16 << 10);
                assert!(
                    !matches!(r, Ok(Some(_))),
                    "{name}, step {step}: installed through a crash"
                );
                drop(member);
                sim.restart();
                sim.set_crash_fates(Fates::Drawn);
                // The record of an install `state` holds before the open.
                let recorded = crate::state::copies_in(&sim.durable(crate::state::FILE).unwrap())
                    .iter()
                    .flatten()
                    .max_by_key(|(number, _)| *number)
                    .is_some_and(|(_, v)| v.install.is_some());
                let (member, _) = Store::open_member(fs, CONFIG, Fencing::Kept)
                    .unwrap_or_else(|e| panic!("{name}, step {step}, {fates:?}: {e}"));
                let hashes = member.root_hashes();
                let at = member.published().index;
                trees_whole(&member)
                    .unwrap_or_else(|e| panic!("{name}, step {step}, {fates:?}: {e}"));
                assert_eq!(
                    member.log.state().values().install,
                    None,
                    "{name}, step {step}"
                );
                match at {
                    12 => assert_eq!(hashes, old, "{name}, step {step}"),
                    30 => {
                        assert_eq!(hashes, new, "{name}, step {step}");
                        if !kept {
                            assert_eq!(member.log_base().index, 30, "{name}, step {step}");
                        }
                        finished += u64::from(recorded);
                    }
                    _ => panic!("{name}, step {step}, {fates:?}: opened at {at}"),
                }
                seen[usize::from(at == 30)] += 1;
            }
        }
        assert!(seen.iter().all(|n| *n > 0), "{name}: {seen:?}");
        assert!(
            finished > 0,
            "{name}: no open finished an install: {seen:?}"
        );
    }
}

/// An install that fails before its checkpoint leaves no record that an
/// open would obey (format section 6.8; the second review by experiment's
/// A7). A read of a new root fails at the install's read-back, and the
/// install drops the copy. The member then appends the leader's entries 13
/// to 40 itself, checkpoints at 30 (the state's own entry) and restarts: it
/// opens at 40 with every entry. So it does with the record left in place
/// (`consensus::Plant::RecordLeftOnFailure`), and with a restart right
/// after the failure, since the record names a checkpoint number that no
/// other checkpoint carries. Planted with that number shared too
/// (`consensus::Plant::InstallNumberShared`), the member's own checkpoint
/// at 30 matches the record, and the open finishes an install that never
/// took effect: it comes up at 30, out of repair, having lost 31 to 40,
/// which were committed.
#[test]
fn a_failed_install_leaves_no_record_a_later_checkpoint_can_match() {
    let payloads = copy_payloads(40);
    // A member with its copy complete.
    let copied = |plant: Option<CopyPlant>| {
        let (_, _, mut leader) = copy_member(97, &payloads[..30]);
        let (sim, fs, mut member) = copy_member(98, &payloads[..12]);
        if let Some(plant) = plant {
            member.plant_copy(plant);
        }
        let to = member.server();
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        assert!(walk_copy(&leader, &mut member, 1, 16 << 10, &mut |_| ()));
        (sim, fs, member)
    };
    // The install reads its staged state before its record; the first
    // read after those is a new root's read-back: found by placing the
    // failure ever later until the staged state reads whole.
    let after_staged = (1..200)
        .find(|k| {
            let (sim, _, mut member) = copied(None);
            sim.place(sim.steps() + k, Fault::FailRead);
            assert!(member.install_state().unwrap().is_none());
            member.copy_refusals().is_empty()
        })
        .expect("a read after the staged state's");
    let run = |plant: Option<CopyPlant>, restart_first: bool| {
        let (sim, fs, mut member) = copied(plant);
        sim.place(sim.steps() + after_staged, Fault::FailRead);
        assert!(
            member.install_state().unwrap().is_none(),
            "the install failed"
        );
        assert!(member.copy_refusals().is_empty());
        assert_eq!(sim.fired().get(&Fault::FailRead).copied(), Some(1));
        let left = member.log.state().values().install.is_some();
        let mut member = if restart_first {
            drop(member);
            sim.restart();
            Store::open_member(fs.clone(), CONFIG, Fencing::Kept)
                .unwrap()
                .0
        } else {
            member
        };
        // The member catches up by itself, its own checkpoint at 30.
        for (file, payload) in &payloads[12..40] {
            member.propose(1, *file, payload).unwrap();
            let d = member.flush_member(0).unwrap();
            member.set_committed(d.index).unwrap();
            member.publish(d.index).unwrap();
            if d.index == 30 {
                member.checkpoint_member().unwrap();
            }
        }
        assert_eq!(member.published().index, 40);
        drop(member);
        sim.restart();
        let (member, _) = Store::open_member(fs, CONFIG, Fencing::Kept).unwrap();
        let after = (
            member.published().index,
            member.durable_entry().0,
            member.repair_record().is_some(),
            member.log.state().values().install.is_some(),
        );
        (left, after)
    };
    let whole = (40, 40, false, false);
    assert_eq!(run(None, false), (false, whole));
    assert_eq!(run(Some(CopyPlant::RecordLeft), false), (true, whole));
    assert_eq!(run(Some(CopyPlant::RecordLeft), true), (true, whole));
    // Planted: the stale record obeyed, 31 to 40 lost out of repair.
    assert_eq!(
        run(Some(CopyPlant::NumberShared), false),
        (true, (30, 30, false, false))
    );
}

/// The store opens one way or another after a crash in an install and
/// damage to its log after it (format section 6.8; the second review by
/// experiment's finding 1). At every disk call of a copy and install that
/// leaves its record in `state`, power lost with nothing lost, the log's
/// last batch is damaged before the next open.
/// - A record that keeps the log is settled before the log is judged, so
///   the open that fails on the damage points to the acceptance, the plan
///   is made, and the acceptance opens the store, on the installed
///   checkpoint among the cases; the next open opens it again, no record
///   left.
/// - A record that discards the log is finished by the plain open, which
///   never reads that log; a plan or an acceptance of damage to it is
///   refused, saying so.
#[test]
fn a_damaged_log_after_a_crash_in_its_install_still_opens() {
    let payloads = copy_payloads(40);
    let leader = || copy_member(75, &payloads[..30]).2;
    let damage_last_batch = |sim: &Sim| {
        let (path, at) = sim
            .image()
            .into_iter()
            .filter(|(p, _)| p.starts_with(crate::log::FOLDER))
            .filter_map(|(p, b)| {
                let b = b?;
                let at = b.windows(8).rposition(|w| w == b"OMBATCH\0")?;
                Some((p, at))
            })
            .max()
            .unwrap();
        sim.damage(&path, at as u64, 8).unwrap();
    };
    let recorded = |sim: &Sim| {
        crate::state::copies_in(&sim.durable(crate::state::FILE).unwrap())
            .iter()
            .flatten()
            .any(|(_, v)| v.install.is_some())
    };
    let calls = |build: &dyn Fn() -> (Sim, Arc<dyn Fs>, Store)| {
        let mut l = leader();
        let (sim, _, mut member) = build();
        let begin = sim.steps();
        copy_state(&mut l, &mut member, 16 << 10).unwrap().unwrap();
        sim.steps() - begin
    };
    // Each crash point that leaves a record: the disk, the log damaged.
    let disks = |build: &dyn Fn() -> (Sim, Arc<dyn Fs>, Store)| {
        let mut out = Vec::new();
        for step in 1..=calls(build) {
            let mut l = leader();
            let (sim, fs, mut member) = build();
            sim.set_crash_fates(Fates::KeepAll);
            sim.place(sim.steps() + step, Fault::Crash);
            let _ = copy_state(&mut l, &mut member, 16 << 10);
            drop(member);
            sim.restart();
            sim.set_crash_fates(Fates::Drawn);
            if recorded(&sim) {
                damage_last_batch(&sim);
                out.push((step, sim, fs));
            }
        }
        out
    };
    let new = leader().root_hashes();
    // Keeps its log: entries 13 to 40 held, 12 committed.
    let mut plan_of_keep = None;
    let mut accepted_new = 0;
    for (step, _sim, fs) in disks(&|| member_holding(76, &payloads, 12, 40)) {
        if let Err(e) = Store::open_member(fs.clone(), CONFIG, Fencing::Kept) {
            assert!(
                matches!(e, OpenError::LogDamaged(_)),
                "kept, step {step}: {e}"
            );
            let plan = Store::plan_damage(fs.clone(), CONFIG)
                .unwrap_or_else(|e| panic!("kept, step {step}: the plan: {e}"));
            let (accepted, _) = Store::accept_damage(fs.clone(), CONFIG, &plan)
                .unwrap_or_else(|e| panic!("kept, step {step}: the acceptance: {e}"));
            // On the installed checkpoint, at 30, its kept entries after.
            let newest = accepted.checkpoints().iter().map(|c| c.entry.index).max();
            accepted_new += u64::from(newest == Some(30));
            drop(accepted);
            plan_of_keep.get_or_insert(plan);
        }
        let (member, _) = Store::open_member(fs, CONFIG, Fencing::Kept)
            .unwrap_or_else(|e| panic!("kept, step {step}: {e}"));
        assert_eq!(
            member.log.state().values().install,
            None,
            "kept, step {step}"
        );
        trees_whole(&member).unwrap_or_else(|e| panic!("kept, step {step}: {e}"));
    }
    assert!(
        accepted_new > 0,
        "no acceptance came up on the installed state"
    );
    let plan = plan_of_keep.unwrap();
    // Discards its log: entries 13 to 20 held past its checkpoint at 12,
    // short of the state, so that damage to its last batch can be given up.
    let mut refused = 0;
    for (step, _sim, fs) in disks(&|| member_holding(76, &payloads, 12, 20)) {
        match Store::plan_damage(fs.clone(), CONFIG) {
            Err(OpenError::Refused(why)) => {
                assert_eq!(why, DISCARDS_UNREAD, "discarded, step {step}");
                let accepted = Store::accept_damage(fs.clone(), CONFIG, &plan);
                assert!(
                    matches!(&accepted, Err(OpenError::Refused(w)) if *w == DISCARDS_UNREAD),
                    "discarded, step {step}: {:?}",
                    accepted.as_ref().err()
                );
                let (member, _) = Store::open_member(fs, CONFIG, Fencing::Kept)
                    .unwrap_or_else(|e| panic!("discarded, step {step}: {e}"));
                assert_eq!(member.root_hashes(), new, "discarded, step {step}");
                refused += 1;
            }
            _ => {
                // The record named no checkpoint on disk: the open clears it
                // and judges the old log, the acceptance its damage.
                if Store::open_member(fs.clone(), CONFIG, Fencing::Kept).is_err() {
                    let plan = Store::plan_damage(fs.clone(), CONFIG)
                        .unwrap_or_else(|e| panic!("discarded, step {step}: the plan: {e}"));
                    drop(
                        Store::accept_damage(fs.clone(), CONFIG, &plan)
                            .unwrap_or_else(|e| panic!("discarded, step {step}: {e}")),
                    );
                }
                let (member, _) = Store::open_member(fs, CONFIG, Fencing::Kept)
                    .unwrap_or_else(|e| panic!("discarded, step {step}: {e}"));
                assert_eq!(member.log.state().values().install, None);
            }
        }
    }
    assert!(
        refused > 0,
        "no disk with a discard record and its checkpoint"
    );
}

/// What the durable page file's superblock slots hold: the newest
/// checkpoint's number, how many slots hold a copy of it, and how many hold
/// a copy of an older one.
fn superblock_slots(sim: &Sim) -> (u64, usize, usize) {
    let copies = crate::pagefile::superblocks_in(&sim.durable(crate::pagefile::FILE).unwrap());
    let newest = copies.iter().flatten().map(|sb| sb.number).max().unwrap();
    let mine = copies.iter().flatten().filter(|sb| sb.number == newest);
    let older = copies.iter().flatten().filter(|sb| sb.number < newest);
    (newest, mine.count(), older.count())
}

/// The checkpoint number of the install the newest valid copy of `state`
/// on the device records.
fn install_recorded(sim: &Sim) -> Option<u64> {
    crate::state::copies_in(&sim.durable(crate::state::FILE).unwrap())
        .iter()
        .flatten()
        .max_by_key(|(number, _)| *number)
        .and_then(|(_, v)| v.install)
        .map(|i| i.checkpoint)
}

/// The shapes of a member's log under an install of a state at 30: it ends
/// at 12, before the state; it runs past the state with 28 entries of the
/// member's own; it holds the leader's 13 to 40 (kept).
type Shape = (
    &'static str,
    fn(&[(u64, Payload)]) -> (Sim, Arc<dyn Fs>, Store),
);
const INSTALL_SHAPES: [Shape; 3] = [
    ("its log ends before the state", |p| {
        copy_member(82, &p[..12])
    }),
    ("its own log runs past the state", |p| {
        member_with_tail(82, p, 12, 28)
    }),
    ("its log holds the state", |p| member_holding(82, p, 12, 40)),
];

/// From an install until the member's next checkpoint of its own, the
/// install's checkpoint is the member's only one, however the install
/// ended (format section 6.8; the third review by experiment's finding 1).
/// The install of a state at 30 is cut at every disk call of its copy and
/// install: power lost under every fate, or a write or a flush that fails.
/// Where the next open comes up on the installed state, the member
/// acknowledges entries after it (31 to 35; the shape that keeps its log
/// holds them), and then the install's checkpoint is damaged: 4 bytes in
/// each of its superblock copies, or 16 bytes of its first meta stream
/// page. Every disk ends as the same damage ends after an install that ran
/// whole: the open refused, the plan its message names refused, no
/// approval offered, so that no route gives up an entry. Before the open
/// did the install's step 4 too, a cut from the install's first superblock
/// copy to the end of its step 4 left the older checkpoint as a fallback
/// that the discarded log no longer leads from, and the route the messages
/// name brought the member up at 13 out of repair, its entries 13 to 35
/// given up.
#[test]
fn damage_to_an_install_s_checkpoint_ends_as_after_a_whole_install_however_it_was_cut() {
    let payloads = copy_payloads(40);
    let (_, _, mut leader) = copy_member(81, &payloads[..30]);
    let acknowledge = |member: &mut Store| {
        if member.durable_entry().0 < 35 {
            for (file, payload) in &payloads[30..35] {
                member.propose(1, *file, payload).unwrap();
                member.flush_member(30).unwrap();
            }
        }
    };
    // The newest checkpoint damaged: both copies of its superblock, or the
    // first page of its meta stream.
    let damage = |sim: &Sim, superblocks: bool| {
        let file = crate::pagefile::FILE;
        let copies = crate::pagefile::superblocks_in(&sim.durable(file).unwrap());
        let newest = copies.iter().flatten().map(|sb| sb.number).max().unwrap();
        let slots: Vec<usize> = (0..crate::pagefile::SLOTS)
            .filter(|&s| copies[s].is_some_and(|sb| sb.number == newest))
            .collect();
        if superblocks {
            for s in &slots {
                sim.damage(file, (s * crate::pagefile::SLOT + 40) as u64, 4)
                    .unwrap();
            }
        } else {
            let meta = copies[slots[0]].unwrap().meta.0;
            sim.damage(file, meta * crate::page::PAGE_SIZE as u64 + 64, 16)
                .unwrap();
        }
    };
    // What the routes the messages name make of a disk: the open; when it
    // fails, the plan of damage; a plan made, its acceptance, then the
    // member's open.
    let end = |fs: &Arc<dyn Fs>| -> String {
        let open = match Store::open_member(fs.clone(), CONFIG, Fencing::Kept) {
            Ok((m, _)) => {
                return format!(
                    "opened at {}, durable {}",
                    m.published().index,
                    m.durable_entry().0
                )
            }
            Err(e) => e,
        };
        let approval = matches!(&open, OpenError::Pages(e) if e.give_up().is_some());
        let plan = match Store::plan_damage(fs.clone(), CONFIG) {
            Ok(plan) => plan,
            Err(e) => {
                return format!("refused: {open}; the plan refused: {e}; approval: {approval}")
            }
        };
        if let Err(e) = Store::accept_damage(fs.clone(), CONFIG, &plan) {
            return format!("refused: {open}; planned, the acceptance refused: {e}");
        }
        match Store::open_member(fs.clone(), CONFIG, Fencing::Kept) {
            Ok((m, _)) => format!(
                "refused: {open}; accepted: up at {}, durable {}, committed {}, repair {:?}",
                m.published().index,
                m.durable_entry().0,
                m.committed_position(),
                m.repair_record()
            ),
            Err(e) => format!("refused: {open}; accepted, then refused: {e}"),
        }
    };
    let ends = |sim: &Sim| -> [String; 2] {
        [true, false].map(|superblocks| {
            let fork = sim.fork();
            damage(&fork, superblocks);
            end(&(Arc::new(fork.fs()) as Arc<dyn Fs>))
        })
    };
    let cuts = [
        (Fault::Crash, Fates::KeepAll),
        (Fault::Crash, Fates::LoseAll),
        (Fault::Crash, Fates::Drawn),
        (Fault::FailWrite, Fates::Drawn),
        (Fault::FailFlush, Fates::Drawn),
    ];
    let mut differ = Vec::new();
    for (name, build) in INSTALL_SHAPES {
        // The install whole: its calls, and the end of each damage.
        let (calls, whole) = {
            let (sim, _, mut member) = build(&payloads);
            let begin = sim.steps();
            copy_state(&mut leader, &mut member, 16 << 10)
                .unwrap()
                .unwrap();
            let calls = sim.steps() - begin;
            acknowledge(&mut member);
            drop(member);
            sim.restart();
            (calls, ends(&sim))
        };
        for e in &whole {
            assert!(
                e.starts_with("refused") && e.ends_with("approval: false"),
                "{name}: after a whole install: {e}"
            );
        }
        let mut on_installed = 0;
        for call in 1..=calls {
            for (fault, fates) in cuts {
                let (sim, fs, mut member) = build(&payloads);
                sim.set_crash_fates(fates);
                sim.place(sim.steps() + call, fault);
                let _ = copy_state(&mut leader, &mut member, 16 << 10);
                sim.unplace(fault);
                drop(member);
                sim.restart();
                sim.set_crash_fates(Fates::Drawn);
                let (mut member, _) = Store::open_member(fs, CONFIG, Fencing::Kept)
                    .unwrap_or_else(|e| panic!("{name}, call {call}, {fault:?} {fates:?}: {e}"));
                if member.published().index != 30 {
                    continue;
                }
                on_installed += 1;
                acknowledge(&mut member);
                drop(member);
                sim.restart();
                for (got, want) in ends(&sim).iter().zip(&whole) {
                    if got != want {
                        differ.push(format!("{name}, call {call}, {fault:?} {fates:?}: {got}"));
                    }
                }
            }
        }
        assert!(on_installed > 0, "{name}: no cut install took effect");
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// The open that finishes an install outlasts a crash at every disk call
/// of its own (format section 6.8), under every fate of what was not
/// flushed, for an install that discards its log and one that keeps it.
/// The install is cut after both copies of its checkpoint's superblock,
/// before its step 4, so that both copies of the older checkpoint are
/// still on disk; the open that finishes it is cut at each of its calls;
/// and the next open comes up on the installed state, whole, with no
/// record left and the install's checkpoint the only one on disk. Cuts
/// land inside the open's step 4 and between it and the log's step, the
/// record still in `state`.
#[test]
fn the_open_that_finishes_an_install_outlasts_a_crash_at_every_disk_call() {
    let payloads = copy_payloads(40);
    let (_, _, mut leader) = copy_member(81, &payloads[..30]);
    let new = leader.root_hashes();
    for (name, build) in [INSTALL_SHAPES[0], INSTALL_SHAPES[2]] {
        let kept = name == INSTALL_SHAPES[2].0;
        let calls = {
            let (sim, _, mut member) = build(&payloads);
            let begin = sim.steps();
            copy_state(&mut leader, &mut member, 16 << 10)
                .unwrap()
                .unwrap();
            sim.steps() - begin
        };
        let disk = (1..=calls)
            .find_map(|call| {
                let (sim, _, mut member) = build(&payloads);
                sim.set_crash_fates(Fates::KeepAll);
                sim.place(sim.steps() + call, Fault::Crash);
                let _ = copy_state(&mut leader, &mut member, 16 << 10);
                drop(member);
                sim.restart();
                sim.set_crash_fates(Fates::Drawn);
                let (newest, mine, older) = superblock_slots(&sim);
                (install_recorded(&sim) == Some(newest) && mine == 2 && older == 2).then_some(sim)
            })
            .unwrap_or_else(|| panic!("{name}: no cut between the checkpoint and step 4"));
        // The open's calls, whole.
        let calls = {
            let fork = disk.fork();
            let begin = fork.steps();
            let (member, _) =
                Store::open_member(Arc::new(fork.fs()), CONFIG, Fencing::Kept).unwrap();
            assert_eq!(member.published().index, 30, "{name}");
            drop(member);
            fork.steps() - begin
        };
        let (mut inside, mut between) = (0, 0);
        for call in 1..=calls {
            for fates in [Fates::KeepAll, Fates::LoseAll, Fates::Drawn] {
                let sim = disk.fork();
                let fs: Arc<dyn Fs> = Arc::new(sim.fs());
                sim.set_crash_fates(fates);
                sim.place(sim.steps() + call, Fault::Crash);
                drop(Store::open_member(fs.clone(), CONFIG, Fencing::Kept));
                sim.unplace(Fault::Crash);
                sim.restart();
                sim.set_crash_fates(Fates::Drawn);
                let (_, _, older) = superblock_slots(&sim);
                if install_recorded(&sim).is_some() && fates != Fates::Drawn {
                    inside += u64::from(older == 1);
                    between += u64::from(older == 0);
                }
                let at = format!("{name}, call {call}, {fates:?}");
                let (member, _) = Store::open_member(fs, CONFIG, Fencing::Kept)
                    .unwrap_or_else(|e| panic!("{at}: {e}"));
                assert_eq!(member.published().index, 30, "{at}");
                assert_eq!(member.root_hashes(), new, "{at}");
                trees_whole(&member).unwrap_or_else(|e| panic!("{at}: {e}"));
                assert_eq!(member.log.state().values().install, None, "{at}");
                assert_eq!(
                    member.checkpoints().len(),
                    1,
                    "{at}: the older checkpoint kept"
                );
                if kept {
                    assert_eq!(member.durable_entry().0, 40, "{at}");
                } else {
                    assert_eq!(member.log_base().index, 30, "{at}");
                }
                drop(member);
                let (_, mine, older) = superblock_slots(&sim);
                assert_eq!((mine, older), (2, 0), "{at}: the slots after the open");
            }
        }
        assert!(
            inside > 0 && between > 0,
            "{name}: {inside} cuts inside the open's step 4, {between} between it and the log's \
             step"
        );
    }
}

/// An open whose newest checkpoint lies past what the copy of `state` it
/// reads covers, with no install recorded, is not taken for an install: a
/// member that wrote entries 19 to 25 in one batch, acknowledged them and
/// checkpointed at 21, then lost that batch with the newest copy of
/// `state`, fails to open as before state transfer (coming up in repair
/// there is #1227's), rather than discarding its log and forgetting what
/// it acknowledged.
#[test]
fn a_checkpoint_past_the_marker_with_no_install_recorded_is_not_finished() {
    // The disk: entries 1 to 18 one batch each, 19 to 25 in one batch,
    // acknowledged, a checkpoint at 21; then the newest copy of `state`
    // (marker 25) damaged, and the batch of 19 to 25 with it: its header is
    // the last in the log.
    let disk = || {
        let payloads = copy_payloads(18);
        let sim = Sim::new(73);
        let fs: Arc<dyn Fs> = Arc::new(sim.fs());
        Store::create_member(fs.clone(), &sim.random(), CONFIG).unwrap();
        let (mut store, _) = Store::open_member(fs.clone(), CONFIG, Fencing::Kept).unwrap();
        for (file, payload) in &payloads {
            store.propose(1, *file, payload).unwrap();
            let d = store.flush_member(0).unwrap();
            store.set_committed(d.index).unwrap();
            store.publish(d.index).unwrap();
        }
        // Small, so that the batch fits in the open segment: one marker
        // advance, to 25 with 21 committed, in one slot of `state`; the
        // other keeps 18.
        for i in 19..=25u8 {
            let change = Change {
                edits: vec![Edit::leaf(vec![b"s".to_vec(), vec![i]], vec![i; 8])],
                ..Change::default()
            };
            store.propose(1, 1, &Payload::Change(change)).unwrap();
        }
        store.flush_member(21).unwrap();
        store.publish(21).unwrap();
        store.checkpoint_member().unwrap();
        assert_eq!(
            store.checkpoints().iter().map(|c| c.entry.index).max(),
            Some(21)
        );
        drop(store);
        let markers: Vec<u64> = crate::state::copies_in(&sim.durable(crate::state::FILE).unwrap())
            .iter()
            .flatten()
            .map(|(_, v)| v.marker.index)
            .collect();
        assert!(
            markers.contains(&18) && markers.contains(&25),
            "{markers:?}"
        );
        damage_newest_state(&sim);
        let (path, at) = sim
            .image()
            .into_iter()
            .filter(|(p, _)| p.starts_with(crate::log::FOLDER))
            .filter_map(|(p, b)| {
                let b = b?;
                let at = b.windows(8).rposition(|w| w == b"OMBATCH\0")?;
                Some((p, at))
            })
            .max()
            .unwrap();
        sim.damage(&path, at as u64, 8).unwrap();
        sim.restart();
        (sim, fs)
    };
    let (_sim, fs) = disk();
    let opened = Store::open_member(fs, CONFIG, Fencing::Kept);
    assert!(
        matches!(
            &opened,
            Err(OpenError::LogDamaged(_)) | Err(OpenError::Log(_))
        ),
        "{:?}",
        opened
            .as_ref()
            .map(|(s, _)| (s.published().index, s.repair_record()))
    );
    // Planted (`consensus::Plant::InstallFinishedByShape`), the rule gives
    // way: an open that takes the shape for an install comes up out of
    // repair at 21, having forgotten 22 to 25, which it acknowledged.
    let (_sim, fs) = disk();
    let planted = Store::open_member(fs, CONFIG, Fencing::InstallByShape)
        .map(|(s, _)| (s.published().index, s.repair_record()));
    assert_eq!(
        planted.as_ref().ok(),
        Some(&(21, None)),
        "the planted open: {:?}",
        planted.as_ref().err()
    );
}

/// The cost of a copy (section 7.5, "State, as built"), between two
/// simulated disks: a leader's state of `OM_COPY_MB` megabytes (300 by
/// default), its last 2% of entries changes to values spread over the
/// whole key range, copied to a member with nothing in common and to one
/// holding the state before those changes; the pages given and kept, the
/// bytes and the time; and what the leader's pin keeps while the leader
/// changes 2% more and checkpoints twice. A measurement:
/// `cargo test --release -p om-store --lib copy_cost -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement: run in release, OM_COPY_MB to size"]
fn copy_cost() {
    use std::time::Instant;
    const BIG: Config = Config {
        log: log::Config {
            segment_size: 64 << 20,
            max_payload: 48 << 10,
        },
        pages: pagefile::Config {
            cache_bytes: 64 << 20,
            dirty_budget: 4096,
            reserve: 32,
            growth: 1024,
        },
    };
    let mb: u64 = std::env::var("OM_COPY_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    // Changes of eight values of 3,900 bytes each, keys `k * 8` on: about
    // 31 KB of tree a change. `salt` changes the values, not the keys.
    let change = |k: u64, salt: u64| {
        let edits = (0..8u64)
            .map(|j| {
                let n = k * 8 + j;
                let mut v = vec![0u8; 3_900];
                for (i, b) in v.iter_mut().enumerate() {
                    *b = ((n ^ salt).wrapping_mul(2_654_435_761) >> (i % 24)) as u8 ^ i as u8;
                }
                Edit::leaf(vec![b"v".to_vec(), n.to_be_bytes().to_vec()], v)
            })
            .collect();
        Payload::Change(Change {
            edits,
            ..Change::default()
        })
    };
    let entries = mb * 1024 / 31;
    let updates = entries * 2 / 100;
    // Entry `k`: a change of new keys, then, past `entries`, a change of
    // values over keys spread across the whole range.
    let nth = |k: u64, salt: u64| {
        if k < entries {
            change(k, 0)
        } else {
            change((k - entries) * 49 % entries, salt)
        }
    };
    let build = |seed: u64, upto: u64| {
        let sim = Sim::new(seed);
        let fs: Arc<dyn Fs> = Arc::new(sim.fs());
        Store::create_member(fs.clone(), &sim.random(), BIG).unwrap();
        let (mut s, _) = Store::open_member(fs, BIG, Fencing::Kept).unwrap();
        s.propose(
            1,
            1,
            &Payload::File(FileEvent::Added {
                name: b"big".to_vec(),
                flags: 0,
                page0: vec![7; 16],
            }),
        )
        .unwrap();
        let d = s.flush_member(0).unwrap();
        s.set_committed(d.index).unwrap();
        s.publish(d.index).unwrap();
        for k in 0..upto {
            s.propose(1, 1, &nth(k, 1)).unwrap();
            if k % 16 == 15 || k + 1 == upto {
                let d = s.flush_member(0).unwrap();
                s.set_committed(d.index).unwrap();
                s.publish(d.index).unwrap();
            }
            if k % 512 == 511 {
                s.checkpoint_member().unwrap();
            }
        }
        s.checkpoint_member().unwrap();
        (sim, s)
    };
    let started = Instant::now();
    let (_lsim, mut leader) = build(81, entries + updates);
    let pages = leader.trees_whole().unwrap();
    eprintln!(
        "the leader: {entries} entries, {pages} pages of trees ({} MB), built in {:.1} s",
        pages * 16 / 1024,
        started.elapsed().as_secs_f64()
    );
    for (name, common) in [("nothing in common", 0), ("before the 2% changes", entries)] {
        let (_msim, mut member) = build(82, common);
        let to = member.server();
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        let (mut given, mut bytes, mut answers) = (0u64, 0u64, 0u64);
        let started = Instant::now();
        loop {
            let want = member.state_want().unwrap();
            let give = leader.give_state(to, 1, &want, 1 << 20).unwrap();
            answers += 1;
            given += give.pages.len() as u64;
            bytes += give.pages.iter().map(|(_, r)| r.len() as u64).sum::<u64>();
            let (_, complete) = member.take_state(&give).unwrap().unwrap();
            if complete {
                break;
            }
        }
        let (received, kept) = member.copying.as_ref().unwrap().counts();
        let held = member.copying.as_ref().unwrap().memory();
        let serving = leader.serving[&to].memory();
        let walked = started.elapsed().as_secs_f64();
        let started = Instant::now();
        member.install_state().unwrap().unwrap();
        let installed = started.elapsed().as_secs_f64();
        assert_eq!(member.root_hashes(), leader.root_hashes());
        eprintln!(
            "{name}: {given} pages given ({} MB of regions) in {answers} answers, {received} \
             received, {kept} places kept, of {pages}; the walk {walked:.1} s, the install \
             {installed:.1} s; memory held by the copy before its install {} KB on the member \
             ({} bytes a page received), {} bytes on the leader; {} pages declared",
            bytes >> 20,
            held >> 10,
            held / received.max(1),
            serving,
            offered.pages
        );
        leader.unpin(None);
    }
    // What a pin keeps: the leader pins its newest checkpoint, changes 2%
    // more over keys spread across the range, and checkpoints twice.
    let to = [9u8; 16];
    leader.offer_state(to, 2, 1).unwrap().unwrap();
    for k in 0..updates {
        leader.propose(1, 1, &nth(entries + k, 2)).unwrap();
        if k % 16 == 15 {
            let d = leader.flush_member(0).unwrap();
            leader.set_committed(d.index).unwrap();
            leader.publish(d.index).unwrap();
        }
    }
    let d = leader.flush_member(0).unwrap();
    leader.set_committed(d.index).unwrap();
    leader.publish(d.index).unwrap();
    leader.checkpoint_member().unwrap();
    leader.checkpoint_member().unwrap();
    leader.pages.reclaim(usize::MAX);
    let pinned = leader.pages.space();
    leader.unpin(None);
    leader.checkpoint_member().unwrap();
    leader.pages.reclaim(usize::MAX);
    let unpinned = leader.pages.space();
    eprintln!(
        "the pin: with it, {} pages dying and {} free of {}; without it, {} dying and {} free \
         of {}",
        pinned.dying, pinned.free, pinned.end, unpinned.dying, unpinned.free, unpinned.end
    );
}

/// What a leader sends a member that copies its state is input from the
/// network (section 7.5, "State, as built"; AGENTS.md rule 6): the member
/// takes no row out of order and no page it did not ask for, none whose
/// bytes do not hash to what its parent names, of an unknown format, of a
/// level the store does not allow or other than one below its parent's, or
/// of the wrong kind for its place, and an empty or short region; none of
/// it panics, and the copy then completes from honest answers and installs
/// the leader's state. The leader answers no place its pinned state does
/// not have: a tree past the table, a step past a page's references, a
/// path longer than any tree.
#[test]
fn a_copy_takes_nothing_hostile_and_answers_no_place_the_pin_does_not_hold() {
    use crate::copy::{Give, Place, Row, Want, MAX_PATH};
    let payloads = copy_payloads(40);
    let (_, _, mut leader) = copy_member(91, &payloads);
    let (_, _, mut member) = copy_member(92, &payloads[..5]);
    let to = member.server();
    let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
    // More trees than a page file holds: no copy.
    assert!(!member
        .begin_state_copy(
            offered.at,
            crate::pagefile::MAX_TREES as u32 + 1,
            offered.pages,
            offered.digest
        )
        .unwrap());
    assert!(member
        .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
        .unwrap());
    let honest = |leader: &Store, member: &Store| {
        leader
            .give_state(to, 1, &member.state_want().unwrap(), 16 << 10)
            .unwrap()
    };
    // The rows: one ahead of its turn and one past the table are refused;
    // the first row, after the one ahead of it, is taken.
    let rows = honest(&leader, &member).rows;
    assert!(rows.len() >= 2);
    let mut swapped = rows.clone();
    swapped.swap(0, 1);
    let mut taken = member
        .take_state(&Give {
            rows: swapped,
            pages: vec![],
        })
        .unwrap()
        .unwrap()
        .0;
    assert_eq!((taken.new, taken.refused), (1, 1));
    let past = Row {
        index: offered.trees + 3,
        ..rows[0].clone()
    };
    taken = member
        .take_state(&Give {
            rows: vec![past],
            pages: vec![],
        })
        .unwrap()
        .unwrap()
        .0;
    assert_eq!((taken.new, taken.refused), (0, 1));
    member
        .take_state(&Give {
            rows,
            pages: vec![],
        })
        .unwrap();
    // The roots, then the pages under one, each altered.
    let give = honest(&leader, &member);
    let (place, region) = give.pages[0].clone();
    let altered = |at: usize, xor: u8| {
        let mut r = region.clone();
        r[at] ^= xor;
        r
    };
    let not_asked = Place {
        tree: place.tree,
        path: vec![0, 0, 0],
    };
    let mut hostile: Vec<(Place, Vec<u8>)> = vec![
        (place.clone(), altered(region.len() - 1, 1)), // another hash
        (place.clone(), altered(0, 2)),                // format version 3
        (place.clone(), altered(2, 41)),               // another level
        (place.clone(), altered(1, 1)),                // another kind
        (place.clone(), Vec::new()),
        (place.clone(), region[..20].to_vec()),
        (not_asked, region.clone()),
    ];
    // A page deeper than the store allows: level 41.
    let mut deep = region.clone();
    deep[2] = 41;
    hostile.push((place.clone(), deep));
    taken = member
        .take_state(&Give {
            rows: vec![],
            pages: hostile.clone(),
        })
        .unwrap()
        .unwrap()
        .0;
    assert_eq!((taken.new, taken.refused), (0, hostile.len() as u64));
    // A page given for a child place whose region is its parent's: the
    // parent's level, not one below it.
    member.take_state(&give).unwrap().unwrap();
    let want = member.state_want().unwrap();
    {
        let child = want
            .places
            .iter()
            .find(|p| !p.path.is_empty())
            .expect("a place below a root to ask");
        let parent = Place {
            tree: child.tree,
            path: child.path[..child.path.len() - 1].to_vec(),
        };
        let parent_region = leader
            .give_state(
                to,
                1,
                &Want {
                    rows: None,
                    places: vec![parent],
                },
                16 << 10,
            )
            .unwrap()
            .pages
            .remove(0)
            .1;
        let r = member
            .take_state(&Give {
                rows: vec![],
                pages: vec![(child.clone(), parent_region)],
            })
            .unwrap()
            .unwrap()
            .0;
        assert_eq!((r.new, r.refused), (0, 1));
    }
    // The leader answers no place its pinned state does not have.
    let none = Want {
        rows: None,
        places: vec![
            Place {
                tree: offered.trees + 1,
                path: vec![],
            },
            Place {
                tree: 0,
                path: vec![u16::MAX],
            },
            Place {
                tree: 0,
                path: vec![0; MAX_PATH + 1],
            },
        ],
    };
    assert!(leader
        .give_state(to, 1, &none, 16 << 10)
        .unwrap()
        .pages
        .is_empty());
    assert!(
        leader.give_state(to, 2, &none, 16 << 10).is_none(),
        "another copy"
    );
    // Honest answers complete the copy.
    for _ in 0..1_000 {
        let give = honest(&leader, &member);
        if member.take_state(&give).unwrap().unwrap().1 {
            break;
        }
    }
    member.install_state().unwrap().unwrap();
    assert_eq!(member.root_hashes(), leader.root_hashes());
    trees_whole(&member).unwrap();
}

/// A member that installed a state holds the room of the groups that state
/// has open, as an open does (section 6.9): the entry that ends one, applied
/// after the install, draws what it holds, and what the member's old state
/// held for its own groups goes back.
#[test]
fn an_install_holds_the_room_of_the_groups_its_state_has_open() {
    let mut payloads = copy_payloads(20);
    let open = |id: u64, k: u8| {
        Payload::Change(Change {
            group: Some(crate::entry::Group {
                id,
                step: Step::Open(vec![GroupPath {
                    file: 1,
                    path: vec![b"g".to_vec(), vec![k]],
                }]),
            }),
            edits: vec![Edit::leaf(
                vec![b"g".to_vec(), vec![k], b"x".to_vec()],
                vec![k; 3_000],
            )],
            ..Change::default()
        })
    };
    // The leader's state has group 21 open; the member's has its own group
    // 3 open, which the state it installs does not hold.
    payloads.push((1, open(21, 9)));
    let (_, _, mut leader) = copy_member(95, &payloads);
    let mut mine = payloads[..2].to_vec();
    mine.push((1, open(3, 4)));
    let (_, _, mut member) = copy_member(96, &mine);
    copy_state(&mut leader, &mut member, 16 << 10)
        .unwrap()
        .expect("installed");
    let held = member.space().groups;
    // The leader closes group 21; the member takes and applies the close.
    let close = Payload::Change(Change {
        group: Some(crate::entry::Group {
            id: 21,
            step: Step::Close,
        }),
        ..Change::default()
    });
    let wire = leader.propose(1, 1, &close).unwrap();
    let d = leader.flush_member(0).unwrap();
    leader.set_committed(d.index).unwrap();
    leader.publish(d.index).unwrap();
    member.append_wire(&[wire]).unwrap();
    let d = member.flush_member(0).unwrap();
    member.set_committed(d.index).unwrap();
    member.publish(d.index).unwrap();
    assert_eq!(member.root_hashes(), leader.root_hashes());
    assert!(held > 0, "the installed state's open group holds no room");
    assert_eq!(member.space().groups, 0, "held {held} before the close");
}

/// A copy dropped gives back every page it took (section 7.5, "State, as
/// built"): 50 copies abandoned after a few answers, each replaced by the
/// next or dropped, leave the member's page file holding none, promising
/// what it promised before, and no larger than after the first. Planted
/// (`consensus::Plant::CopyPagesKept`), the rule gives way: the pages stay
/// held and the file grows.
#[test]
fn abandoned_copies_give_back_every_page_they_took() {
    let payloads = copy_payloads(30);
    let run = |plant: Option<CopyPlant>| {
        let (_, _, mut leader) = copy_member(97, &payloads);
        let (_, _, mut member) = copy_member(98, &payloads[..3]);
        if let Some(plant) = plant {
            member.plant_copy(plant);
        }
        let to = member.server();
        let before = member.space();
        let mut after_first = None;
        for n in 1..=50u64 {
            let offered = leader.offer_state(to, n, 1).unwrap().unwrap();
            assert!(member
                .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
                .unwrap());
            for _ in 0..1 + n % 3 {
                let want = member.state_want().unwrap();
                let give = leader.give_state(to, n, &want, 16 << 10).unwrap();
                member.take_state(&give).unwrap();
            }
            if n % 2 == 0 {
                member.drop_state_copy();
            }
            after_first.get_or_insert(member.space().end);
        }
        member.drop_state_copy();
        (before, after_first.unwrap(), member.space())
    };
    let (before, first, after) = run(None);
    assert_eq!(
        (after.held, after.promised),
        (0, before.promised),
        "{after:?}"
    );
    assert_eq!(after.end, first, "{after:?}");
    let (_, first, after) = run(Some(CopyPlant::PagesKept));
    assert!(after.held > 0 && after.end > first, "planted: {after:?}");
}

/// A copy asks for no more pages than its offer declares, and a state that
/// cannot fit is refused before anything is asked (section 7.5, "State, as
/// built"). A leader that declares only a page per tree has the copy
/// dropped as soon as the member would ask for more, every page it took
/// given back; at the edge, a count of exactly the pages the copy asks
/// for completes, and one fewer is dropped; one that declares more pages
/// than the member's disk can hold gets no copy, the page file as it was.
/// Planted (`consensus::Plant::CopyUncapped`), the copy asks past the
/// declared count and completes.
#[test]
fn a_copy_asks_for_no_more_pages_than_its_offer_declares() {
    let payloads = copy_payloads(40);
    // `declared` picks the count from the offer's trees and pages.
    let run = |plant: Option<CopyPlant>, declared: &dyn Fn(u64, u64) -> u64| {
        let (_, _, mut leader) = copy_member(95, &payloads);
        let (_, _, mut member) = copy_member(96, &payloads[..5]);
        if let Some(plant) = plant {
            member.plant_copy(plant);
        }
        let before = member.space();
        let to = member.server();
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert!(offered.pages > u64::from(offered.trees));
        let declared = declared(u64::from(offered.trees), offered.pages);
        assert!(member
            .begin_state_copy(offered.at, offered.trees, declared, offered.digest)
            .unwrap());
        for _ in 0..10_000 {
            let Some(want) = member.state_want() else {
                return (false, member.space(), before, 0);
            };
            let give = leader.give_state(to, 1, &want, 16 << 10).unwrap();
            match member.take_state(&give).unwrap() {
                None => return (false, member.space(), before, 0),
                Some((_, true)) => {
                    let received = member.copying.as_ref().unwrap().counts().0;
                    return (true, member.space(), before, received);
                }
                Some(_) => {}
            }
        }
        panic!("the copy neither completed nor was dropped");
    };
    // The edge: the pages a whole copy asks for.
    let (complete, _, _, asked) = run(None, &|_, pages| pages);
    assert!(complete && asked > 1);
    assert!(run(None, &|_, _| asked).0, "exactly the pages asked for");
    let (complete, after, before, _) = run(None, &|_, _| asked - 1);
    assert!(!complete, "one fewer");
    assert_eq!((after.held, after.promised), (0, before.promised));
    let (complete, after, before, _) = run(None, &|trees, _| trees);
    assert!(!complete);
    assert_eq!(
        (after.held, after.promised),
        (0, before.promised),
        "{after:?}"
    );
    let (complete, _, _, _) = run(Some(CopyPlant::Uncapped), &|trees, _| trees);
    assert!(complete, "planted: the copy did not complete");
    // More than the member's disk holds: refused, nothing taken or grown.
    let (_, _, mut leader) = copy_member(95, &payloads);
    let (sim, _, mut member) = copy_member(96, &payloads[..5]);
    let used: u64 = sim
        .image()
        .into_iter()
        .filter_map(|(_, b)| b.map(|b| b.len() as u64))
        .sum();
    sim.set_capacity(used + 64 * 16_384);
    let before = member.space();
    let to = member.server();
    let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
    assert!(!member
        .begin_state_copy(
            offered.at,
            offered.trees,
            offered.pages + 10_000,
            offered.digest
        )
        .unwrap());
    let after = member.space();
    assert_eq!(
        (after.end, after.held, after.promised),
        (before.end, 0, before.promised)
    );
    // Within its room, the same offer as declared copies and installs.
    sim.set_capacity(used + (offered.pages + 4_096) * 16_384);
    copy_state(&mut leader, &mut member, 16 << 10)
        .unwrap()
        .expect("installed");
    assert_eq!(member.root_hashes(), leader.root_hashes());
}

/// Every page a copy keeps of the member's own is read from the device and
/// checked before it is kept (section 7.5): a kept page damaged on the
/// member's disk before the copy is asked for instead, and the installed
/// trees read back whole. Planted (`consensus::Plant::KeptUnchecked`), the
/// rule gives way: the damaged page is kept, and a tree of the installed
/// state fails to read.
#[test]
fn a_kept_page_that_fails_its_check_is_asked_for() {
    let payloads = copy_payloads(40);
    // The pages a copy keeps of a member that holds the first 38.
    let kept = {
        let (_, _, mut leader) = copy_member(99, &payloads);
        let (_, _, mut member) = copy_member(100, &payloads[..38]);
        let to = member.server();
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        loop {
            let want = member.state_want().unwrap();
            let give = leader.give_state(to, 1, &want, 16 << 10).unwrap();
            if member.take_state(&give).unwrap().unwrap().1 {
                break;
            }
        }
        member.copy_kept_pages()
    };
    assert!(!kept.is_empty());
    let run = |plant: Option<CopyPlant>| {
        let (_, _, mut leader) = copy_member(99, &payloads);
        let (sim, _, mut member) = copy_member(100, &payloads[..38]);
        if let Some(plant) = plant {
            member.plant_copy(plant);
        }
        let n = kept[kept.len() / 2];
        sim.damage(pagefile::FILE, n * 16_384 + 64, 4).unwrap();
        copy_state(&mut leader, &mut member, 16 << 10)
            .unwrap()
            .expect("installed");
        assert_eq!(member.root_hashes(), leader.root_hashes());
        trees_whole(&member)
    };
    run(None).unwrap();
    let planted = run(Some(CopyPlant::KeptUnchecked));
    assert!(planted.is_err(), "planted: {planted:?}, kept {kept:?}");
}

/// The digest of a table `rows` of a state at `at`, as a sender whose
/// digest is of its own table computes it.
fn digest_of(at: EntryId, rows: &[crate::copy::Row]) -> Hash {
    let count = rows.len() as u32;
    let rows = rows.iter().map(|r| (&r.name, &r.hash));
    crate::copy::table_digest(at, crate::page::FORMAT_VERSION, count, rows)
}

/// Walks a copy `member` has begun of `leader`'s state, copy number `copy`,
/// each answer within `bytes` and passed through `change` first: whether
/// it completed (the copy dropped otherwise).
fn walk_copy(
    leader: &Store,
    member: &mut Store,
    copy: u64,
    bytes: u64,
    change: &mut dyn FnMut(&mut crate::copy::Give),
) -> bool {
    let to = member.server();
    for _ in 0..10_000 {
        let want = member.state_want().unwrap();
        let mut give = leader.give_state(to, copy, &want, bytes).unwrap();
        change(&mut give);
        let Some((_, complete)) = member.take_state(&give).unwrap() else {
            return false;
        };
        if complete {
            return true;
        }
    }
    panic!("the copy did not end");
}

/// An install whose offer names another entry than its staged state's own
/// last entry applied is refused before its record (format section 6.8,
/// "Before step 0"; the fourth review by reading of #1896, finding 1). The
/// offer's term, its hash or its index is changed within its bounds, every
/// page honest:
/// - by the leader, its digest computed over the entry it offers (a sender
///   whose offer and table agree with each other and not with its state,
///   which the digest does not hold against: section 7.1, "Trust"). The
///   walk completes and the install is refused: the copy is dropped, the
///   member's disk is byte for byte what it was before the install, and
///   the member goes on: the honest offer then installs. Planted
///   (`OfferUnchecked`), the member installs the state under the offer's
///   entry, as `b413de041` did;
/// - in flight, the offer's digest honest: the digest of the table the
///   member took, over the entry it was offered, is not the offer's, and
///   the copy is dropped as the first answer gives the table.
#[test]
fn an_install_offered_at_another_entry_than_its_state_s_is_refused_before_its_record() {
    let payloads = copy_payloads(40);
    let (_, _, mut leader) = copy_member(63, &payloads);
    let honest = leader.offer_state([9; 16], 1, 1).unwrap().unwrap().at;
    assert_eq!(honest.index, 40);
    leader.unpin(None);
    type Change = (&'static str, crate::copy::Forge);
    let changes: [Change; 3] = [
        ("term", |at, _| at.term += 1),
        ("hash", |at, _| at.hash.0[7] ^= 0x10),
        ("index", |at, _| at.index += 1),
    ];
    for (what, change) in changes {
        // In flight: the digest drops the copy.
        let (_, _, mut member) = copy_member(64, &payloads[..10]);
        let to = member.server();
        let mut offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        change(&mut offered.at, &mut Vec::new());
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        assert!(!walk_copy(&leader, &mut member, 1, 16 << 10, &mut |_| ()));
        let why = member.copy_drops().last().cloned().unwrap_or_default();
        assert!(why.contains(crate::copy::TABLE_DIFFERS), "{what}: {why}");
        leader.unpin(Some(to));
        // The leader's own: the staged state refuses it.
        for plant in [None, Some(CopyPlant::OfferUnchecked)] {
            let (sim, _, mut member) = copy_member(64, &payloads[..10]);
            if let Some(plant) = plant {
                member.plant_copy(plant);
            }
            let to = member.server();
            leader.forge_pins(Some(change));
            let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
            leader.forge_pins(None);
            assert_ne!(offered.at, honest, "{what}");
            assert!(member
                .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
                .unwrap());
            assert!(walk_copy(&leader, &mut member, 1, 16 << 10, &mut |_| ()));
            let image = sim.image();
            let before = (member.published(), member.log_base(), member.root_hashes());
            let installed = member.install_state().unwrap();
            if plant.is_some() {
                // `b413de041`'s install: the state under the offer's entry.
                let installed = installed.expect("planted: installed");
                assert_eq!(installed.at, offered.at, "{what}");
                assert_eq!(member.log_base().index, offered.at.index, "{what}");
                leader.unpin(Some(to));
                continue;
            }
            assert_eq!(installed, None, "{what}");
            assert!(sim.image() == image, "{what}: the disk changed");
            assert_eq!(
                (member.published(), member.log_base(), member.root_hashes()),
                before,
                "{what}"
            );
            assert!(member.stopped().is_none() && !member.copy_open(), "{what}");
            assert_eq!(member.space().held, 0, "{what}: the copy's pages held");
            let why = &member.copy_refusals()[0];
            assert!(
                why.contains("the state's own last entry applied"),
                "{what}: {why}"
            );
            // The honest offer of the same state installs.
            leader.unpin(Some(to));
            let installed = copy_state(&mut leader, &mut member, 16 << 10)
                .unwrap()
                .expect("installed");
            assert_eq!(installed.at, honest, "{what}");
            assert_eq!(member.root_hashes(), leader.root_hashes(), "{what}");
            leader.unpin(Some(to));
        }
    }
}

/// Walks a copy `member` has begun from a sender that gives `rows` as the
/// table and answers the member's tree `k` with `leader`'s tree `map[k]`,
/// its pages honest: a sender whose table and pages agree with each other
/// but not with its store tree. Whether the copy completed.
fn walk_mapped(leader: &Store, member: &mut Store, rows: &[crate::copy::Row], map: &[u32]) -> bool {
    use crate::copy::{Give, Place, Want};
    let to = member.server();
    for _ in 0..10_000 {
        let want = member.state_want().unwrap();
        let mut give = Give::default();
        if let Some(from) = want.rows {
            give.rows = rows[from as usize..].to_vec();
        }
        for place in &want.places {
            let theirs = Want {
                rows: None,
                places: vec![Place {
                    tree: map[place.tree as usize],
                    path: place.path.clone(),
                }],
            };
            let given = leader.give_state(to, 1, &theirs, u64::MAX).unwrap();
            for (_, region) in given.pages {
                give.pages.push((place.clone(), region));
            }
        }
        let Some((_, complete)) = member.take_state(&give).unwrap() else {
            return false;
        };
        if complete {
            return true;
        }
    }
    panic!("the copy did not end");
}

/// A table of trees that names other trees than its staged state's store
/// tree accounts for is refused before the install's record (format
/// section 6.8, "Before step 0"; the fourth review by reading of #1896,
/// finding 2). The state holds two trees, `file:1` and `store`:
/// - a row's name changed, `file:1` to `file:3`, still in order, every
///   page honest (pages are asked for by the table's position, so they all
///   match). In flight, the digest drops the copy as the table is taken.
///   By the leader, its digest computed over its own table (which the
///   digest does not hold against: section 7.1, "Trust"): the walk
///   completes, and the install is refused, the member's disk byte for
///   byte as before, and the honest offer then installs. Planted
///   (`TableUnchecked`), the member installs `file:3` with file 1's pages,
///   as `b413de041` did, and the next change to file 1 finds no tree;
/// - a sender whose table and pages agree with each other but not with its
///   store tree: a row added (`file:7`, file 1's tree again) or left out
///   (`file:1`): the walk completes and the install is refused the same
///   way.
#[test]
fn a_table_that_names_other_trees_than_its_state_s_is_refused_before_its_record() {
    use crate::copy::Row;
    let payloads = copy_payloads(40);
    let (_, _, mut leader) = copy_member(65, &payloads);
    let probe = leader.offer_state([9; 16], 1, 1).unwrap().unwrap();
    assert_eq!(probe.trees, 2);
    leader.unpin(None);
    let three = || TreeName::new(b"file:3".to_vec()).unwrap();
    // In flight.
    {
        let (_, _, mut member) = copy_member(66, &payloads[..10]);
        let to = member.server();
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        let mut first = true;
        assert!(!walk_copy(&leader, &mut member, 1, 16 << 10, &mut |give| {
            if std::mem::take(&mut first) {
                assert_eq!(give.rows[0].name.as_bytes(), b"file:1");
                give.rows[0].name = three();
            }
        }));
        let why = member.copy_drops().last().cloned().unwrap_or_default();
        assert!(why.contains(crate::copy::TABLE_DIFFERS), "{why}");
        leader.unpin(Some(to));
    }
    let rename: crate::copy::Forge = |_, trees| {
        assert_eq!(trees[0].0.as_bytes(), b"file:1");
        trees[0].0 = TreeName::new(b"file:3".to_vec()).unwrap();
    };
    for plant in [None, Some(CopyPlant::TableUnchecked)] {
        let (sim, _, mut member) = copy_member(66, &payloads[..10]);
        if let Some(plant) = plant {
            member.plant_copy(plant);
        }
        let to = member.server();
        leader.forge_pins(Some(rename));
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        leader.forge_pins(None);
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        assert!(walk_copy(&leader, &mut member, 1, 16 << 10, &mut |_| ()));
        let image = sim.image();
        let installed = member.install_state().unwrap();
        if plant.is_some() {
            // `b413de041`'s install: file 1's tree under another name.
            assert!(installed.is_some());
            let names: Vec<_> = member.root_hashes().into_iter().map(|(n, _)| n).collect();
            assert_eq!(names[0], three());
            let change = copy_payloads(41).pop().unwrap().1;
            member.propose(1, 1, &change).unwrap();
            let d = member.flush_member(0).unwrap();
            member.set_committed(d.index).unwrap();
            let refused = member.publish(d.index).map(|_| ());
            assert!(
                matches!(&refused, Err(e) if e.to_string().contains("no tree")),
                "{refused:?}"
            );
            leader.unpin(Some(to));
            continue;
        }
        assert_eq!(installed, None);
        assert!(sim.image() == image, "the disk changed");
        assert!(member.stopped().is_none() && !member.copy_open());
        let why = &member.copy_refusals()[0];
        assert!(why.contains("file:1 among them"), "{why}");
        leader.unpin(Some(to));
        copy_state(&mut leader, &mut member, 16 << 10)
            .unwrap()
            .expect("installed");
        assert_eq!(member.root_hashes(), leader.root_hashes());
        leader.unpin(Some(to));
    }
    // A sender whose table and pages agree, and its store tree does not.
    let rows = leader.root_hashes();
    let row = |index: u32, name: &[u8], from: usize| Row {
        index,
        name: TreeName::new(name.to_vec()).unwrap(),
        hash: rows[from].1,
    };
    let cases = [
        (
            "added",
            vec![
                row(0, b"file:1", 0),
                row(1, b"file:7", 0),
                row(2, b"store", 1),
            ],
            vec![0, 0, 1],
        ),
        ("left out", vec![row(0, b"store", 1)], vec![1]),
    ];
    for (what, table, map) in cases {
        let (sim, _, mut member) = copy_member(67, &payloads[..10]);
        let to = member.server();
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert!(member
            .begin_state_copy(
                offered.at,
                table.len() as u32,
                offered.pages + 8,
                digest_of(offered.at, &table)
            )
            .unwrap());
        assert!(walk_mapped(&leader, &mut member, &table, &map), "{what}");
        let image = sim.image();
        assert_eq!(member.install_state().unwrap(), None, "{what}");
        assert!(sim.image() == image, "{what}: the disk changed");
        let why = &member.copy_refusals()[0];
        assert!(why.contains("the table names"), "{what}: {why}");
        leader.unpin(Some(to));
    }
}

/// A row's root hash is bound to the state by the digest of the table the
/// offer carries (section 7.5, "The offer"; the narrow re-check of #1896's
/// round 4, its first case). On the 40/10 fixture the first answer's first
/// row, `file:1`, reaches the member with its hash changed in flight:
/// - to the member's own root of `file:1` at entry 10. The member keeps its
///   own tree and asks for nothing of it, and the honest store tree of
///   entry 40 passes both checks of the staged state;
/// - by a bit, to a hash no page has.
///
/// Either way the first answer gives the whole table of two rows, its
/// digest is not the offer's, and the copy is dropped then: nothing
/// installed, nothing held, nothing on the disk changed since the copy
/// began. The leader's next offer begins again from the first row and
/// installs its state. Planted (`DigestUnchecked`, `d85fb9bcb`'s code),
/// the first case installs entry 40 with file 1's tree of entry 10.
#[test]
fn a_row_s_root_hash_is_bound_to_its_state_by_the_table_s_digest() {
    let payloads = copy_payloads(40);
    let file1 = TreeName::new(b"file:1".to_vec()).unwrap();
    let hash_of = |rows: Vec<(TreeName, Hash)>, name: &TreeName| {
        rows.into_iter().find(|(n, _)| n == name).unwrap().1
    };
    type Change = fn(&mut Hash, Hash);
    let cases: [(&str, Change); 2] = [
        ("the member's own root", |h, own| *h = own),
        ("a bit flipped", |h, _| h.0[0] ^= 1),
    ];
    for (k, (what, change)) in cases.into_iter().enumerate() {
        // A bit flipped never completes planted: no page has that hash.
        let plants: &[Option<CopyPlant>] = if k == 0 {
            &[None, Some(CopyPlant::DigestUnchecked)]
        } else {
            &[None]
        };
        for &plant in plants {
            let (_, _, mut leader) = copy_member(68, &payloads);
            let (sim, _, mut member) = copy_member(69, &payloads[..10]);
            if let Some(plant) = plant {
                member.plant_copy(plant);
            }
            let own = hash_of(member.root_hashes(), &file1);
            assert_ne!(own, hash_of(leader.root_hashes(), &file1));
            let to = member.server();
            let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
            assert!(member
                .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
                .unwrap());
            let image = sim.image();
            let before = (member.published(), member.root_hashes());
            let mut first = true;
            let complete = walk_copy(&leader, &mut member, 1, 16 << 10, &mut |give| {
                if std::mem::take(&mut first) {
                    assert_eq!(give.rows.len(), 2, "{what}");
                    assert_eq!(give.rows[0].name, file1, "{what}");
                    change(&mut give.rows[0].hash, own);
                }
            });
            if plant.is_some() {
                // `d85fb9bcb`'s code: entry 40 with file 1's tree of 10.
                assert!(complete, "planted: the copy did not complete");
                let installed = member.install_state().unwrap().expect("planted: installed");
                assert_eq!(installed.at, offered.at);
                assert_eq!(hash_of(member.root_hashes(), &file1), own);
                let store = TreeName::new(b"store".to_vec()).unwrap();
                assert_eq!(
                    hash_of(member.root_hashes(), &store),
                    hash_of(leader.root_hashes(), &store)
                );
                continue;
            }
            assert!(!complete, "{what}: the copy completed");
            let why = member.copy_drops().last().cloned().unwrap_or_default();
            assert!(why.contains(crate::copy::TABLE_DIFFERS), "{what}: {why}");
            assert!(!member.copy_open() && member.stopped().is_none(), "{what}");
            assert_eq!((member.published(), member.root_hashes()), before, "{what}");
            assert_eq!(member.space().held, 0, "{what}: the copy's pages held");
            assert!(sim.image() == image, "{what}: the disk changed");
            // The next offer begins again from the first row and installs.
            leader.unpin(Some(to));
            copy_state(&mut leader, &mut member, 16 << 10)
                .unwrap()
                .expect("installed");
            assert_eq!(member.root_hashes(), leader.root_hashes(), "{what}");
        }
    }
}

/// The room an installed state's open groups hold is added with a check,
/// before the install's record (format section 6.8, "Before step 0"; the
/// fourth review by reading of #1896, finding 3). A leader's own state has
/// two open groups whose rows hold `u64::MAX` and 1 pages and more, as a
/// sender could forge them (`apply::FORGED_HELD`), every page and hash
/// honest. The member's install is refused before its record, its disk
/// byte for byte as before, and the member goes on. The leader, a store
/// that holds such rows, fails to open with an error: `b413de041`'s open
/// added them unchecked, which panics with overflow checks and wraps to
/// zero without them.
#[test]
fn group_rows_whose_room_overflows_are_refused_at_an_install_and_fail_an_open() {
    let payloads = copy_payloads(20);
    let (sim, fs, mut leader) = copy_member(70, &payloads);
    for (id, held) in [(21u64, u64::MAX), (22, 1)] {
        let open = Payload::Change(Change {
            group: Some(crate::entry::Group {
                id,
                step: Step::Open(vec![GroupPath {
                    file: 1,
                    path: vec![b"g".to_vec(), id.to_be_bytes().to_vec()],
                }]),
            }),
            edits: vec![Edit::leaf(
                vec![b"g".to_vec(), id.to_be_bytes().to_vec(), b"x".to_vec()],
                vec![7; 100],
            )],
            ..Change::default()
        });
        crate::apply::FORGED_HELD.with(|f| f.set(Some(held)));
        leader.propose(1, 1, &open).unwrap();
        let d = leader.flush_member(0).unwrap();
        leader.set_committed(d.index).unwrap();
        leader.publish(d.index).unwrap();
        crate::apply::FORGED_HELD.with(|f| f.set(None));
    }
    leader.checkpoint_member().unwrap();
    let (msim, _, mut member) = copy_member(71, &payloads[..5]);
    let to = member.server();
    let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
    assert_eq!(offered.trees, 4, "file:1, group:21, group:22, store");
    assert!(member
        .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
        .unwrap());
    assert!(walk_copy(&leader, &mut member, 1, 16 << 10, &mut |_| ()));
    let image = msim.image();
    let before = (member.published(), member.space().groups);
    assert_eq!(member.install_state().unwrap(), None);
    assert!(msim.image() == image, "the disk changed");
    assert_eq!((member.published(), member.space().groups), before);
    assert!(member.stopped().is_none() && !member.copy_open());
    let why = &member.copy_refusals()[0];
    assert!(why.contains("more pages than a count holds"), "{why}");
    // The leader's own store holds the rows: its open fails, saying so.
    drop(leader);
    sim.restart();
    let Err(e) = Store::open_member(fs, CONFIG, Fencing::Kept) else {
        panic!("the open refused nothing");
    };
    let e = e.to_string();
    assert!(e.contains("more pages than a count holds"), "{e}");
}

/// A member store whose log's segments are numbered from the second to
/// last number, holding a file and two small changes, committed and
/// published: its log has no number left for another segment.
fn member_at_last_segment(seed: u64) -> (Sim, Arc<dyn Fs>, Store) {
    let sim = Sim::new(seed);
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    Store::create_member(fs.clone(), &sim.random(), CONFIG).unwrap();
    {
        let mut state = State::open(&*fs, fs.lock().unwrap()).unwrap();
        assert_eq!(state.values().segments.count, 0);
        state
            .update(|v| {
                v.segments = crate::state::Segments {
                    first: u64::MAX - 1,
                    count: 0,
                }
            })
            .unwrap();
    }
    let (mut store, _) = Store::open_member(fs.clone(), CONFIG, Fencing::Kept).unwrap();
    let small = |k: u8| {
        Payload::Change(Change {
            edits: vec![Edit::leaf(vec![b"s".to_vec(), vec![k]], vec![k; 50])],
            ..Change::default()
        })
    };
    let payloads = [
        (1, copy_payloads(1).remove(0).1),
        (1, small(1)),
        (1, small(2)),
    ];
    for (file, payload) in &payloads {
        store.propose(1, *file, payload).unwrap();
        let d = store.flush_member(0).unwrap();
        store.set_committed(d.index).unwrap();
        store.publish(d.index).unwrap();
    }
    store.checkpoint_member().unwrap();
    assert_eq!(store.log.segments().first, u64::MAX - 1);
    (sim, fs, store)
}

/// Everything the log's discard needs is checked before the install's
/// record (format section 6.8, "Before step 0"; the fourth review by
/// reading of #1896, finding 4), so that no install writes its record,
/// installs and retires the older checkpoint, and then fails its discard
/// at every open:
/// - a state offered at the log's last index (`MAX_INDEX`; the offer's
///   entry is not compared with the state's, planted `OfferUnchecked`,
///   since no state reaches that index): refused before the record, the
///   member's disk byte for byte as before; one below it installs whole,
///   and the member opens on it again;
/// - a member whose log's segment numbers are spent: refused the same
///   way. Planted (`DiscardUnchecked`, `b413de041`'s install), the install
///   writes its record and checkpoint before its discard is refused, the
///   store stops, and the open refuses it the same way.
#[test]
fn an_install_whose_discard_cannot_be_done_is_refused_before_its_record() {
    use crate::log::MAX_INDEX;
    let payloads = copy_payloads(40);
    let (_, _, mut leader) = copy_member(72, &payloads);
    let copied = |leader: &mut Store, member: &mut Store, index: Option<u64>| {
        let to = member.server();
        leader.unpin(Some(to));
        let mut offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        if let Some(index) = index {
            // A sender whose digest is computed over the entry it offers.
            offered.at.index = index;
            let (_, table) = leader.pinned_table(to).unwrap();
            let rows = table.iter().map(|(n, h)| (n, h));
            let format = crate::page::FORMAT_VERSION;
            offered.digest = crate::copy::table_digest(offered.at, format, offered.trees, rows);
        }
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        assert!(walk_copy(leader, member, 1, 16 << 10, &mut |_| ()));
    };
    for index in [MAX_INDEX, MAX_INDEX - 1] {
        let (sim, fs, mut member) = copy_member(73, &payloads[..10]);
        member.plant_copy(CopyPlant::OfferUnchecked);
        copied(&mut leader, &mut member, Some(index));
        let image = sim.image();
        let installed = member.install_state().unwrap();
        if index == MAX_INDEX {
            assert_eq!(installed, None);
            assert!(sim.image() == image, "the disk changed");
            assert!(member.stopped().is_none() && !member.copy_open());
            let why = &member.copy_refusals()[0];
            assert!(why.contains("the log is at its last index"), "{why}");
            continue;
        }
        assert_eq!(installed.expect("installed").at.index, index);
        drop(member);
        sim.restart();
        let (member, _) = Store::open_member(fs, CONFIG, Fencing::Kept).unwrap();
        assert_eq!(member.published().index, index);
    }
    for plant in [None, Some(CopyPlant::DiscardUnchecked)] {
        let (sim, fs, mut member) = member_at_last_segment(74);
        if let Some(plant) = plant {
            member.plant_copy(plant);
        }
        copied(&mut leader, &mut member, None);
        let image = sim.image();
        let installed = member.install_state();
        if plant.is_none() {
            assert_eq!(installed.unwrap(), None);
            assert!(sim.image() == image, "the disk changed");
            assert!(member.stopped().is_none() && !member.copy_open());
            let why = &member.copy_refusals()[0];
            assert!(why.contains("the segment numbers are spent"), "{why}");
            continue;
        }
        // `b413de041`'s install: the record and the checkpoint written,
        // then the discard refused, at the install and at every open.
        let e = installed.expect_err("the discard refused").to_string();
        assert!(e.contains("the segment numbers are spent"), "{e}");
        assert!(member.stopped().is_some());
        drop(member);
        sim.restart();
        let Err(e) = Store::open_member(fs, CONFIG, Fencing::Kept) else {
            panic!("the open refused nothing");
        };
        let e = e.to_string();
        assert!(e.contains("the segment numbers are spent"), "{e}");
    }
}

/// The segment an install's discard begins is made before the install's
/// record (format section 6.8, "Before step 0"; the fourth review by
/// reading of #1896, a note): a member whose disk has room for the copy
/// and less than one segment refuses the install, its `state` and page
/// file byte for byte as before (the segment's file, made and not
/// allocated, is left empty, and the log takes it later), and goes on.
/// Planted (`DiscardUnchecked`, `b413de041`'s install), the install
/// retires the older checkpoint before the segment's allocation fails,
/// the store stops, and every open needs that segment again until the
/// disk has room; with room, the open finishes the install.
#[test]
fn an_install_makes_its_log_s_next_segment_before_its_record() {
    let payloads = copy_payloads(40);
    let (_, _, mut leader) = copy_member(77, &payloads);
    for plant in [None, Some(CopyPlant::DiscardUnchecked)] {
        let (sim, fs, mut member) = copy_member(78, &payloads[..10]);
        if let Some(plant) = plant {
            member.plant_copy(plant);
        }
        let to = member.server();
        leader.unpin(Some(to));
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        assert!(walk_copy(&leader, &mut member, 1, 16 << 10, &mut |_| ()));
        let image = sim.image();
        let used: u64 = image
            .iter()
            .map(|(_, b)| b.as_ref().map_or(0, |b| b.len() as u64))
            .sum();
        sim.set_capacity(used + (16 << 10));
        let installed = member.install_state();
        if plant.is_none() {
            assert_eq!(installed.unwrap(), None);
            let after = sim.image();
            for (path, bytes) in &image {
                let now = after.iter().find(|(p, _)| p == path).map(|(_, b)| b);
                assert_eq!(now, Some(bytes), "{path} changed");
            }
            for (path, bytes) in &after {
                let new = !image.iter().any(|(p, _)| p == path);
                assert!(
                    !new || bytes.as_ref().is_some_and(|b| b.is_empty()),
                    "{path} made"
                );
            }
            assert!(member.stopped().is_none() && !member.copy_open());
            let why = &member.copy_refusals()[0];
            assert!(why.contains("the log's next segment"), "{why}");
            continue;
        }
        // `b413de041`'s install: the older checkpoint retired, then the
        // segment refused, at the install and at the open.
        let e = installed.expect_err("the discard refused").to_string();
        assert!(e.contains("full"), "{e}");
        assert_eq!(member.checkpoints().len(), 1);
        drop(member);
        sim.restart();
        let Err(e) = Store::open_member(fs.clone(), CONFIG, Fencing::Kept) else {
            panic!("the open had room");
        };
        assert!(e.to_string().contains("full"), "{e}");
        sim.set_capacity(u64::MAX);
        let (member, _) = Store::open_member(fs, CONFIG, Fencing::Kept).unwrap();
        assert_eq!(member.published().index, 40);
    }
}

/// A failure the page file latches while a copy begins stops the store, as
/// any latched failure does (the fourth review by reading of #1896, a
/// note): the copy's first promise grows the member's page file, and the
/// growth's allocation fails to write. `b413de041` dropped the copy and
/// went on with a page file that refuses every later write.
#[test]
fn a_latched_failure_of_the_page_file_during_a_copy_stops_the_store() {
    let payloads = copy_payloads(40);
    let (_, _, mut leader) = copy_member(75, &payloads);
    let (sim, _, mut member) = copy_member(76, &payloads[..2]);
    let to = member.server();
    let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
    // A declared count past the member's file, so that the promise grows it.
    let declared = offered.pages + 4 * member.space().end;
    sim.place(sim.steps() + 1, Fault::FailWrite);
    let begun = member.begin_state_copy(offered.at, offered.trees, declared, offered.digest);
    assert_eq!(sim.fired().get(&Fault::FailWrite).copied(), Some(1));
    assert!(begun.is_err(), "{begun:?}");
    assert!(member
        .stopped()
        .is_some_and(|why| why.contains("page file failed")));
    assert!(member
        .begin_state_copy(offered.at, offered.trees, declared, offered.digest)
        .is_err());
}

/// A failure the page file latches while a copy takes an answer's pages
/// stops the store at that call (the fourth review by experiment of #1896,
/// finding 2). The leader's state and the member's own hold values that
/// spill to overflow pages, none in common, so the copy takes more pages
/// than it set aside as it began, the rest a chunk at a time; it is walked
/// one page an answer, and the growth of the member's page file for the
/// first answer whose chunk needs one fails to write. (A copy's page write
/// that fails latches nothing: nothing names the page, and the copy is
/// dropped.) The next open works, on the member's own state. With
/// `take_state`'s stop left out, the copy was dropped and the member went
/// on with a page file that refuses every later write.
#[test]
fn a_latched_failure_of_the_page_file_as_a_copy_takes_its_pages_stops_the_store() {
    // A file named `name`, then changes of six values of `byte` that spill
    // to overflow pages each, through entry `n`.
    let spilled = |n: u64, name: &[u8], byte: u8| {
        let mut out = vec![(
            1,
            Payload::File(FileEvent::Added {
                name: name.to_vec(),
                flags: 0,
                page0: vec![7; 16],
            }),
        )];
        for i in 2..=n {
            let edits = (0..6u64)
                .map(|k| {
                    let key = (i * 6 + k).to_be_bytes().to_vec();
                    Edit::leaf(vec![b"v".to_vec(), key], vec![byte; 7_000])
                })
                .collect();
            let change = Change {
                edits,
                ..Change::default()
            };
            out.push((1, Payload::Change(change)));
        }
        out
    };
    let payloads = spilled(40, b"copied", 0x11);
    let mine = spilled(20, b"mine", 0x22);
    let (_, _, mut leader) = copy_member(75, &payloads);
    let begin = |leader: &mut Store| {
        let (sim, fs, mut member) = copy_member(76, &mine);
        let to = member.server();
        leader.unpin(Some(to));
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        (sim, fs, member)
    };
    // One page an answer.
    let answer = |leader: &Store, member: &Store| {
        let want = member.state_want().unwrap();
        leader.give_state(member.server(), 1, &want, 1).unwrap()
    };
    // The first answer whose pages grow the member's page file.
    let grows = {
        let (_, _, mut member) = begin(&mut leader);
        (0..)
            .find(|_| {
                let end = member.space().end;
                let give = answer(&leader, &member);
                let (_, complete) = member.take_state(&give).unwrap().unwrap();
                assert!(!complete, "the copy completed with its page file as it was");
                member.space().end > end
            })
            .unwrap()
    };
    let (sim, fs, mut member) = begin(&mut leader);
    for _ in 0..grows {
        let give = answer(&leader, &member);
        member.take_state(&give).unwrap().unwrap();
    }
    let give = answer(&leader, &member);
    sim.place(sim.steps() + 1, Fault::FailWrite);
    let taken = member.take_state(&give);
    assert_eq!(sim.fired().get(&Fault::FailWrite).copied(), Some(1));
    assert!(taken.is_err(), "{taken:?}");
    assert!(
        member
            .stopped()
            .is_some_and(|why| why.contains("a copy's page file failed")),
        "{:?}",
        member.stopped()
    );
    assert!(member.take_state(&give).is_err());
    drop(member);
    sim.restart();
    let (again, _) = Store::open_member(fs, CONFIG, Fencing::Kept).unwrap();
    assert_eq!(again.published().index, 20);
}

/// A failure the page file latches during an install's checks stops the
/// store there (the fourth review by experiment of #1896, finding 2). The
/// leader's state has a group open whose row holds four times the pages of
/// the member's file, and the member's own row of that group none, so
/// `PageFile::hold_install` grows the member's page file before the
/// install's record, and the growth fails to write. The member's log holds
/// the state's entry and is kept, so the install makes no segment before
/// its room. The refusal (`copy_refused`) stops the store with no record
/// written, and the next open works, on the member's own state. With that
/// stop left out, the copy was refused and the member went on with a page
/// file that refuses every later write.
#[test]
fn a_latched_failure_of_the_page_file_during_an_install_s_checks_stops_the_store() {
    let payloads = kept_log_payloads();
    let (sim, fs, mut member) = kept_log_store(85, &payloads, 0, (12, 60, 12));
    let held = 4 * member.space().end;
    let (_, _, mut leader) = kept_log_store(84, &payloads, held, (40, 40, 40));
    let to = member.server();
    let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
    assert!(member
        .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
        .unwrap());
    assert!(walk_copy(&leader, &mut member, 1, 1 << 20, &mut |_| ()));
    sim.place(sim.steps() + 1, Fault::FailWrite);
    let installed = member.install_state();
    assert_eq!(sim.fired().get(&Fault::FailWrite).copied(), Some(1));
    assert!(installed.is_err(), "{installed:?}");
    assert!(
        member.stopped().is_some_and(|why| why
            .contains("a copy's install: the room the installed state and its next open need")),
        "{:?}",
        member.stopped()
    );
    assert!(member.install_state().is_err());
    assert_eq!(install_recorded(&sim), None);
    drop(member);
    sim.restart();
    let (again, _) = Store::open_member(fs, CONFIG, Fencing::Kept).unwrap();
    assert_eq!(again.published().index, 12);
}

/// A leader for the tests of an install's room: `files` small files (ids
/// 1 to `files`), or the few large trees of `copy_payloads(60)` when
/// `files` is 0; with `held`, an open group on file 1 whose opening
/// records that it holds `held` pages (`apply::FORGED_HELD`). Committed,
/// published and checkpointed.
fn room_leader(seed: u64, files: u64, held: Option<u64>) -> Store {
    let mut payloads: Vec<(u64, Payload)> = if files == 0 {
        copy_payloads(60)
    } else {
        (1..=files)
            .map(|i| {
                let added = FileEvent::Added {
                    name: format!("f{i}").into_bytes(),
                    flags: 0,
                    page0: vec![7; 16],
                };
                (i, Payload::File(added))
            })
            .collect()
    };
    if held.is_some() {
        let id = payloads.len() as u64 + 1;
        payloads.push((
            1,
            Payload::Change(Change {
                group: Some(crate::entry::Group {
                    id,
                    step: Step::Open(vec![GroupPath {
                        file: 1,
                        path: vec![b"g".to_vec()],
                    }]),
                }),
                edits: vec![Edit::leaf(vec![b"g".to_vec(), b"x".to_vec()], vec![9; 100])],
                ..Change::default()
            }),
        ));
    }
    let sim = Sim::new(seed);
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    Store::create_member(fs.clone(), &sim.random(), CONFIG).unwrap();
    let (mut store, _) = Store::open_member(fs, CONFIG, Fencing::Kept).unwrap();
    let last = payloads.len() - 1;
    for (k, (file, payload)) in payloads.iter().enumerate() {
        let forged = (k == last).then_some(held).flatten();
        crate::apply::FORGED_HELD.with(|f| f.set(forged));
        store.propose(1, *file, payload).unwrap();
        let durable = store.flush_member(0).unwrap();
        store.set_committed(durable.index).unwrap();
        store.publish(durable.index).unwrap();
        crate::apply::FORGED_HELD.with(|f| f.set(None));
        if k % 16 == 15 {
            store.checkpoint_member().unwrap();
        }
    }
    store.checkpoint_member().unwrap();
    store
}

/// One install of an install's room tests: a member started from `mine`
/// walks `leader`'s copy, its disk then given `room` bytes past what its
/// files take, and installs. Then, whatever the install did, it opens
/// again on the same disk and takes a checkpoint of its own. Whether it
/// installed; an error for what must not happen: an install that fails
/// once it wrote its record, an open that fails, a refusal that changed
/// the disk (but for the log's next segment, which the log makes ahead of
/// need in its own course) or grew the page file, or a checkpoint that
/// fails after the open.
fn room_step(
    leader: &mut Store,
    mine: &[(u64, Payload)],
    plant: Option<CopyPlant>,
    room: u64,
    declared: Option<u64>,
) -> Result<bool, String> {
    let (sim, fs, mut member) = copy_member(82, mine);
    if let Some(plant) = plant {
        member.plant_copy(plant);
    }
    let to = member.server();
    leader.unpin(Some(to));
    let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
    let pages = declared.unwrap_or(offered.pages);
    assert!(member
        .begin_state_copy(offered.at, offered.trees, pages, offered.digest)
        .unwrap());
    assert!(walk_copy(leader, &mut member, 1, 1 << 20, &mut |_| ()));
    sim.set_capacity(sim.used() + room);
    let image = sim.image();
    // The page file's growth is not on the device until a flush: its end.
    let end = member.space().end;
    let before = (member.published(), member.root_hashes());
    let installed = member
        .install_state()
        .map_err(|e| format!("the install failed: {e}"))?;
    let hashes = member.root_hashes();
    if installed.is_none() {
        let why = member.copy_refusals().last().cloned().unwrap_or_default();
        if !why.contains("the room the installed state and its next open need")
            && !why.contains("the log's next segment")
            && !why.contains("more pages than a page file can have")
        {
            return Err(format!("refused for another reason: {why}"));
        }
        let after = sim.image();
        let changed: Vec<&String> = after
            .iter()
            .filter(|(path, bytes)| {
                let was = image.iter().find(|(p, _)| p == path).map(|(_, b)| b);
                was != Some(bytes) && !(was.is_none() && path.starts_with(crate::log::FOLDER))
            })
            .map(|(p, _)| p)
            .collect();
        let gone = image
            .iter()
            .any(|(p, _)| !after.iter().any(|(q, _)| q == p));
        if !changed.is_empty() || gone {
            return Err(format!("refused, and the disk changed: {changed:?}"));
        }
        if member.space().end != end {
            return Err(format!(
                "refused, and the page file grew from {end} to {} pages",
                member.space().end
            ));
        }
    }
    drop(member);
    sim.restart();
    let what = if installed.is_some() {
        "installed"
    } else {
        "refused"
    };
    let (mut again, _) = Store::open_member(fs, CONFIG, Fencing::Kept)
        .map_err(|e| format!("{what}, and the open failed: {e}"))?;
    let now = (again.published(), again.root_hashes());
    match installed {
        Some(i)
            if (now.0.index, now.0.term, now.0.hash, &now.1)
                != (i.at.index, i.at.term, i.at.hash, &hashes) =>
        {
            return Err("installed, and the open came up on another state".into());
        }
        None if now != before => {
            return Err("refused, and the open came up on another state".into());
        }
        _ => {}
    }
    again
        .checkpoint_member()
        .map_err(|e| format!("{what}, opened, and its own checkpoint failed: {e}"))?;
    Ok(installed.is_some())
}

/// The re-check's case (the narrow re-check of #1896's round 4, its third
/// finding): an empty member copies 1,024 small files, `group:1025` and
/// `store`, the group's held count set to the member's free pages less
/// the floor its own table gives (two meta streams), on a disk with room
/// for the log's next segment and nothing more. Round 4's install
/// (`RoomOfOldTable`, `d85fb9bcb`'s code) holds the group's room against
/// that floor, installs, and the open after it returns `NoSpace`: the new
/// checkpoint took meta pages and the new table's floor is larger, and the
/// older checkpoint is retired. Now the install budgets the installed
/// table's floor and its checkpoint's pages too, and is refused before its
/// record: the member opens again on its old state and checkpoints.
#[test]
fn an_install_that_leaves_no_room_for_its_next_open_is_refused_before_its_record() {
    // The group's row holds the count forged and what its own part holds.
    // The member's free pages once it has walked the copy depend on the
    // pages the offer declares, which the leader's file gives: the probe's
    // count, and 1,024 more so that the member's file has room for what
    // the part holds, is declared for every copy, so that they do not
    // depend on the count forged.
    let (free, floor, part, declared) = {
        let mut leader = room_leader(81, 1_024, Some(0));
        let rows = crate::apply::StoreTree::of(&*leader.pages)
            .and_then(|state| state.groups())
            .unwrap();
        let part: u64 = rows.iter().map(|(_, row)| row.held).sum();
        let (_, _, mut member) = copy_member(82, &[]);
        let to = member.server();
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert_eq!(offered.trees, 1_026);
        let declared = offered.pages + 1_024;
        assert!(member
            .begin_state_copy(offered.at, offered.trees, declared, offered.digest)
            .unwrap());
        assert!(walk_copy(&leader, &mut member, 1, 1 << 20, &mut |_| ()));
        let space = member.space();
        let floor = space.floor - CONFIG.pages.reserve;
        (space.free, floor, part, declared)
    };
    let mut leader = room_leader(81, 1_024, Some(free - floor - part));
    let declared = Some(declared);
    let segment = CONFIG.log.segment_size;
    let planted = room_step(
        &mut leader,
        &[],
        Some(CopyPlant::RoomOfOldTable),
        segment,
        declared,
    );
    assert!(
        matches!(&planted, Err(e) if e.contains("installed, and the open failed")
            && e.contains("free space")),
        "planted: {planted:?}"
    );
    assert_eq!(
        room_step(&mut leader, &[], None, segment, declared),
        Ok(false)
    );
}

/// The room an install and the open after it need, page by page (format
/// section 6.8, "Before step 0"): for the same copy, the member's disk is
/// given room past what its files take: none, then more in steps found by
/// halving, then page by page across the first room that installs, 24
/// pages either side, then plenty. Every step is refused before the
/// record, the disk as it was but for the log's next segment, or installs;
/// and either way the member opens again on the same disk and takes a
/// checkpoint of its own ([`room_step`]). No step installs and then fails
/// to open. For a table of few large trees and one of 1,024 small trees,
/// with a group open and without; the groups' room large enough that the
/// member's page file must grow for it. With a group open, round 4's
/// checks planted away are looked for across the same steps by page: the
/// groups' room held only after the record (`RoomAfterRecord`,
/// `b413de041`), and held against the table now (`RoomOfOldTable`,
/// `d85fb9bcb`).
#[test]
fn every_install_on_a_full_disk_is_refused_or_opens_again() {
    let few = copy_payloads(60);
    // What, the leader's files (0: few large trees), the group's count
    // forged, and what the member holds.
    type Case<'a> = (&'a str, u64, Option<u64>, &'a [(u64, Payload)]);
    let cases: [Case; 4] = [
        ("few large trees", 0, None, &few[..10]),
        ("few large trees, a group open", 0, Some(40), &few[..10]),
        ("many small trees", 1_024, None, &[]),
        ("many small trees, a group open", 1_024, Some(400), &[]),
    ];
    let page = 16_384;
    for (what, files, held, mine) in cases {
        let mut leader = room_leader(83, files, held);
        let mut step =
            |k: u64, plant: Option<CopyPlant>| room_step(&mut leader, mine, plant, k * page, None);
        let fixed = |k: u64, r: Result<bool, String>| {
            r.unwrap_or_else(|e| panic!("{what}, {k} pages of room: {e}"))
        };
        assert!(!fixed(0, step(0, None)), "{what}: installed with no room");
        // The first room that installs, by halving.
        let (mut low, mut high) = (0u64, 1u64);
        while !fixed(high, step(high, None)) {
            (low, high) = (high, high * 2);
        }
        while high - low > 1 {
            let mid = (low + high) / 2;
            if fixed(mid, step(mid, None)) {
                high = mid;
            } else {
                low = mid;
            }
        }
        let first = high;
        // Page by page across it.
        for k in first.saturating_sub(24)..first + 24 {
            let installed = fixed(k, step(k, None));
            assert_eq!(installed, k >= first, "{what}, {k} pages of room");
        }
        assert!(fixed(1 << 16, step(1 << 16, None)), "{what}: plenty");
        eprintln!("{what}: the first install at {first} pages of room");
        if held.is_none() {
            continue;
        }
        for plant in [CopyPlant::RoomAfterRecord, CopyPlant::RoomOfOldTable] {
            // What each step of the window fails with, planted.
            let failed: Vec<(u64, String)> = (first.saturating_sub(24)..first + 24)
                .filter_map(|k| step(k, Some(plant)).err().map(|e| (k, e)))
                .collect();
            eprintln!("{what}, planted {plant:?}: {failed:?}");
            // Round 4's budget fails only where the installed table's floor
            // outgrows the member's: many trees. Its growth by the deficit
            // and again also leaves a refused step's page file grown.
            if plant == CopyPlant::RoomOfOldTable && files == 0 {
                continue;
            }
            let expected = match plant {
                CopyPlant::RoomAfterRecord => "the install failed",
                _ => "installed, and the open failed",
            };
            assert!(
                failed.iter().any(|(_, e)| e.contains(expected)),
                "{what}, {plant:?}: none failed with {expected}: {failed:?}"
            );
        }
    }
}

/// The re-check of #1896's round 6, finding 2, at the store: the leader's
/// state has one group open, on one file, whose row holds `held` pages,
/// forged (`apply::FORGED_HELD`): `u64::MAX` (the re-check's case), one
/// more than the most pages a page file can have, the most, and one fewer.
/// An empty member copies it and installs: refused before its record, by
/// the staged state's own checks past what a page file can have, otherwise
/// by the page file's projection of its growth, as a full disk refuses it;
/// and on a disk with room for the log's next segment alone
/// ([`room_step`]), the disk byte for byte as before, the page file not
/// grown, and the member opens again on its own state and checkpoints.
/// `40c5315df`'s install panicked at `u64::MAX` with overflow checks, in
/// that projection. Then an offer that declares as many pages: the copy is
/// not begun, and the disk is as before. Two groups whose rows add up past
/// a count: [`group_rows_whose_room_overflows_are_refused_at_an_install_and_fail_an_open`].
#[test]
fn an_install_whose_groups_hold_more_than_a_page_file_can_is_refused_before_its_record() {
    let max = crate::pagefile::MAX_FILE_PAGES;
    let segment = CONFIG.log.segment_size;
    let held_of = |leader: &Store| -> u64 {
        let rows = crate::apply::StoreTree::of(&*leader.pages)
            .and_then(|state| state.groups())
            .unwrap();
        rows.iter().map(|(_, row)| row.held).sum()
    };
    // What the group's own part holds, past the count forged.
    let part = held_of(&room_leader(81, 1, Some(0)));
    for held in [u64::MAX, max + 1, max, max - 1] {
        let mut leader = room_leader(81, 1, Some(held - part));
        assert_eq!(held_of(&leader), held);
        let (_, _, mut member) = copy_member(82, &[]);
        let to = member.server();
        leader.unpin(Some(to));
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        assert!(member
            .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
            .unwrap());
        assert!(walk_copy(&leader, &mut member, 1, 1 << 20, &mut |_| ()));
        assert_eq!(member.install_state().unwrap(), None, "{held}");
        assert!(member.stopped().is_none() && !member.copy_open(), "{held}");
        let why = member.copy_refusals().last().cloned().unwrap_or_default();
        let by = if held > max {
            "more pages than a page file can have"
        } else {
            "the room the installed state and its next open need"
        };
        assert!(why.contains(by), "{held}: {why}");
        assert_eq!(
            room_step(&mut leader, &[], None, segment, None),
            Ok(false),
            "{held}"
        );
    }
    let mut leader = room_leader(81, 1, None);
    for declared in [u64::MAX, max + 1, max, max - 1] {
        let (sim, _, mut member) = copy_member(82, &[]);
        let to = member.server();
        leader.unpin(Some(to));
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        let (image, space) = (sim.image(), member.space());
        assert!(!member
            .begin_state_copy(offered.at, offered.trees, declared, offered.digest)
            .unwrap());
        assert!(sim.image() == image, "{declared}: the disk changed");
        assert_eq!(member.space(), space, "{declared}");
        assert!(
            member.stopped().is_none() && !member.copy_open(),
            "{declared}"
        );
    }
}

/// The payloads of [`kept_log_arm`]: `copy_payloads(60)`, its entry 2 the
/// opening of group 2 on file 1.
fn kept_log_payloads() -> Vec<(u64, Payload)> {
    let mut payloads = copy_payloads(60);
    payloads[1] = (
        1,
        Payload::Change(Change {
            group: Some(Group {
                id: 2,
                step: Step::Open(vec![GroupPath {
                    file: 1,
                    path: vec![b"g".to_vec()],
                }]),
            }),
            edits: vec![Edit::leaf(vec![b"g".to_vec(), b"x".to_vec()], vec![9; 100])],
            ..Change::default()
        }),
    );
    payloads
}

/// A member store on its own disk holding `payloads`: through `published`
/// committed, published and checkpointed, a group entry 2 opens recording
/// that it holds `held` pages (`apply::FORGED_HELD`); then through
/// `durable` flushed, its committed position recorded at `committed` and
/// nothing more published.
fn kept_log_store(
    seed: u64,
    payloads: &[(u64, Payload)],
    held: u64,
    (published, durable, committed): (usize, usize, u64),
) -> (Sim, Arc<dyn Fs>, Store) {
    let sim = Sim::new(seed);
    let fs: Arc<dyn Fs> = Arc::new(sim.fs());
    Store::create_member(fs.clone(), &sim.random(), CONFIG).unwrap();
    let (mut store, _) = Store::open_member(fs.clone(), CONFIG, Fencing::Kept).unwrap();
    for (k, (file, payload)) in payloads[..published].iter().enumerate() {
        crate::apply::FORGED_HELD.with(|f| f.set((k == 1).then_some(held)));
        store.propose(1, *file, payload).unwrap();
        let durable = store.flush_member(0).unwrap();
        store.set_committed(durable.index).unwrap();
        store.publish(durable.index).unwrap();
        crate::apply::FORGED_HELD.with(|f| f.set(None));
    }
    store.checkpoint_member().unwrap();
    for (file, payload) in &payloads[published..durable] {
        store.propose(1, *file, payload).unwrap();
        store.flush_member(published as u64).unwrap();
    }
    store.set_committed(committed).unwrap();
    (sim, fs, store)
}

/// What the install of a [`kept_log_arm`] did.
#[derive(Debug)]
enum KeptLogInstall {
    /// None was asked: the member restarted once it had walked the copy.
    None,
    Installed {
        kept: bool,
    },
    Refused(String),
}

/// One arm of the sweep of a kept log's room (the fourth review by
/// experiment of #1896, finding 1): the leader holds the log of
/// [`kept_log_payloads`] through 40, published and checkpointed there; the
/// member holds the same log through 60, published and checkpointed at 12,
/// its committed position at `committed`; on both, entry 2's group holds
/// `held` pages, so that their states agree. The member walks the copy of
/// the leader's state at 40, and with `full` its disk is then given no
/// room past what its files take. With `install` it installs (a refusal
/// must leave the disk as it was and the member going on); either way it
/// restarts, opens and takes a checkpoint of its own. What the install
/// did, and the entry the open came up on, or what failed.
fn kept_log_arm(
    held: u64,
    committed: u64,
    full: bool,
    install: bool,
) -> (KeptLogInstall, Result<u64, String>) {
    let payloads = kept_log_payloads();
    let (_, _, mut leader) = kept_log_store(84, &payloads, held, (40, 40, 40));
    let (sim, fs, mut member) = kept_log_store(85, &payloads, held, (12, 60, committed));
    let to = member.server();
    let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
    assert!(member
        .begin_state_copy(offered.at, offered.trees, offered.pages, offered.digest)
        .unwrap());
    assert!(walk_copy(&leader, &mut member, 1, 1 << 20, &mut |_| ()));
    if full {
        sim.set_capacity(sim.used());
    }
    let image = sim.image();
    let what = if install {
        match member.install_state() {
            Ok(Some(i)) => KeptLogInstall::Installed { kept: i.kept_log },
            Ok(None) => {
                assert!(
                    sim.image() == image,
                    "held {held}: refused, and the disk changed"
                );
                assert!(
                    member.stopped().is_none(),
                    "held {held}: refused, and stopped"
                );
                let why = member.copy_refusals().last().cloned().unwrap_or_default();
                KeptLogInstall::Refused(why)
            }
            Err(e) => panic!("held {held}: the install failed: {e}"),
        }
    } else {
        KeptLogInstall::None
    };
    drop(member);
    sim.restart();
    let opened = Store::open_member(fs, CONFIG, Fencing::Kept)
        .map_err(|e| format!("the open: {e}"))
        .and_then(|(mut again, _)| {
            again
                .checkpoint_member()
                .map_err(|e| format!("its own checkpoint: {e}"))?;
            Ok(again.published().index)
        });
    (what, opened)
}

/// An install over a member that has committed past the state is refused
/// before its record (format section 6.8, "Before step 0"; the fourth
/// review by experiment of #1896, finding 1, its sweep). The member's log
/// holds the state's entry, so it would keep its log, and its committed
/// position, 58, lies past the state at 40: it reaches that state by its
/// own log. `5b280f03c` installed it, retiring the older checkpoint, and
/// every open after it then replayed 41 to 58 past the installed
/// checkpoint, with no room the install had set aside for them. The core
/// never asks for such an install (section 7.5, "State, as built": a member
/// publishes through its committed position in the step that records it,
/// and the core takes an offer only past its published entry), so the
/// store refuses it rather than budget for it.
///
/// Swept page by page across the room of the member's group, from 16 pages
/// below the last count at which the member opens without the install to 4
/// above it, its disk full: at no count does the member open without the
/// install, install, and then fail to open. With its committed position at
/// 58, every install is refused, nothing written, and the open after it
/// does what the open without it did. With it at its published entry, 12,
/// the shape the core asks for, the member keeps its log and installs, and
/// opens on the installed state, or is refused for the room and opens as it
/// would have. With it at the state, on a disk with room, it installs,
/// keeps its log and opens on the installed state.
#[test]
fn an_install_over_a_member_that_has_committed_past_its_state_is_refused() {
    let opens = |held| kept_log_arm(held, 58, true, false).1.is_ok();
    // The last count of the group's pages at which the member opens
    // without the install, by halving.
    assert!(opens(0), "the member opens with no group room");
    let (mut low, mut high) = (0u64, 64u64);
    while opens(high) {
        (low, high) = (high, high * 2);
    }
    while high - low > 1 {
        let mid = (low + high) / 2;
        if opens(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    let last = low;
    assert!(
        last >= 16,
        "the member opens only with {last} pages of group"
    );
    let mut rows = Vec::new();
    for held in last - 16..=last + 4 {
        for committed in [58, 12] {
            let (_, before) = kept_log_arm(held, committed, true, false);
            let (install, after) = kept_log_arm(held, committed, true, true);
            rows.push((held, committed, before, install, after));
        }
    }
    let lost: Vec<_> = rows
        .iter()
        .filter(|(_, _, before, install, after)| {
            before.is_ok() && matches!(install, KeptLogInstall::Installed { .. }) && after.is_err()
        })
        .collect();
    assert!(
        lost.is_empty(),
        "opened without the install, installed, and failed to open after it: {lost:?}"
    );
    let mut installed = 0;
    for (held, committed, before, install, after) in &rows {
        let what =
            format!("held {held}, committed {committed}: {before:?}, {install:?}, {after:?}");
        match install {
            KeptLogInstall::Refused(why) if *committed == 58 => {
                assert!(why.contains("has committed through entry 58"), "{what}");
                assert_eq!(after, before, "{what}");
            }
            KeptLogInstall::Refused(why) if *committed == 12 => {
                assert!(
                    why.contains("the room the installed state and its next open need"),
                    "{what}"
                );
                assert_eq!(after, before, "{what}");
            }
            KeptLogInstall::Installed { kept: true } if *committed == 12 => {
                assert_eq!(*after, Ok(40), "{what}");
                installed += 1;
            }
            _ => panic!("{what}"),
        }
    }
    assert!(installed > 0, "no install at its published entry: {rows:?}");
    let (install, opened) = kept_log_arm(last, 40, false, true);
    assert!(
        matches!(install, KeptLogInstall::Installed { kept: true }),
        "{install:?}"
    );
    assert_eq!(opened, Ok(40));
}

/// A copy takes no page that a read of the installed tree would refuse
/// (the fourth review by reading of #1896, a note): the copy checks each
/// page against what its parent says with the read's own checks
/// (`tree::Below`). A sender gives file 1's tree as pages whose hashes all
/// match, built so that a read refuses them:
/// - an empty leaf below a level-1 index;
/// - an overflow page one byte short of its item's stream;
/// - an overflow page stamped later than the leaf that owns it.
///
/// The member never takes the page, so the copy never completes and
/// nothing is installed. `b413de041` took each, and installed a tree that
/// fails to read.
#[test]
fn a_copy_takes_no_page_a_read_of_its_tree_would_refuse() {
    use crate::copy::{Give, Place, Row};
    use crate::page::{Builder, PageKind, KIND_VALUE, OVERFLOW_DATA, SPILL_INLINE};
    let payloads = copy_payloads(40);
    let (_, _, mut leader) = copy_member(79, &payloads);
    let at = leader.offer_state([9; 16], 1, 1).unwrap().unwrap().at.index;
    leader.unpin(None);
    // File 1's forged tree: its root's region, and the regions under it by
    // path.
    let empty_below_index = || {
        let leaf = Builder::new(PageKind::Leaf, 0, at).finish(1).unwrap();
        let mut root = Builder::new(PageKind::Index, 1, at);
        root.child(1, &leaf.hash(), at, None);
        let root = root.finish(2).unwrap();
        (root, vec![(vec![0u16], leaf)])
    };
    let spilled = |short: bool, later: bool| {
        let key = crate::tree::key::encode(&[b"r".to_vec(), vec![1]]);
        let value = vec![5u8; SPILL_INLINE + OVERFLOW_DATA + 100];
        let total = key.len() + value.len();
        let stream: Vec<u8> = key.iter().chain(&value).copied().collect();
        let rest = &stream[SPILL_INLINE..];
        let mut overflow = Vec::new();
        for (i, chunk) in rest.chunks(OVERFLOW_DATA).enumerate() {
            let last = i == rest.len().div_ceil(OVERFLOW_DATA) - 1;
            let mut page = Builder::new(
                PageKind::Overflow,
                0,
                if later && last { at } else { at - 1 },
            );
            page.data(if short && last {
                &chunk[..chunk.len() - 1]
            } else {
                chunk
            });
            overflow.push(page.finish(10 + i as u64).unwrap());
        }
        let refs: Vec<_> = overflow.iter().map(|p| (p.number(), p.hash())).collect();
        let mut leaf = Builder::new(PageKind::Leaf, 0, at - 1);
        leaf.item(
            KIND_VALUE,
            key.len(),
            value.len(),
            &stream[..SPILL_INLINE],
            &refs,
        );
        assert_eq!(total, key.len() + value.len());
        let leaf = leaf.finish(3).unwrap();
        let below = overflow
            .into_iter()
            .enumerate()
            .map(|(i, p)| (vec![i as u16], p))
            .collect();
        (leaf, below)
    };
    let cases = [
        ("an empty leaf below an index", empty_below_index()),
        ("an overflow page one byte short", spilled(true, false)),
        (
            "an overflow page stamped after its owner",
            spilled(false, true),
        ),
    ];
    let store_hash = leader
        .root_hashes()
        .into_iter()
        .find(|(n, _)| n.as_bytes() == b"store")
        .unwrap()
        .1;
    for (what, (root, below)) in cases {
        let (_, _, mut member) = copy_member(80, &payloads[..10]);
        let to = member.server();
        leader.unpin(Some(to));
        let offered = leader.offer_state(to, 1, 1).unwrap().unwrap();
        let rows = [
            Row {
                index: 0,
                name: TreeName::new(b"file:1".to_vec()).unwrap(),
                hash: root.hash(),
            },
            Row {
                index: 1,
                name: TreeName::new(b"store".to_vec()).unwrap(),
                hash: store_hash,
            },
        ];
        // A sender whose digest is of its own table.
        assert!(member
            .begin_state_copy(
                offered.at,
                2,
                offered.pages + 8,
                digest_of(offered.at, &rows)
            )
            .unwrap());
        let mut refused = 0;
        for _ in 0..40 {
            let want = member.state_want().unwrap();
            let mut give = Give::default();
            if let Some(from) = want.rows {
                give.rows = rows[from as usize..].to_vec();
            }
            for place in &want.places {
                let region = if place.tree == 1 {
                    let given = leader
                        .give_state(
                            to,
                            1,
                            &crate::copy::Want {
                                rows: None,
                                places: vec![place.clone()],
                            },
                            u64::MAX,
                        )
                        .unwrap();
                    given.pages.into_iter().next().map(|(_, r)| r)
                } else if place.path.is_empty() {
                    Some(root.region().to_vec())
                } else {
                    below
                        .iter()
                        .find(|(p, _)| *p == place.path)
                        .map(|(_, page)| page.region().to_vec())
                };
                if let Some(region) = region {
                    give.pages.push((
                        Place {
                            tree: place.tree,
                            path: place.path.clone(),
                        },
                        region,
                    ));
                }
            }
            let (taken, complete) = member.take_state(&give).unwrap().expect("going on");
            assert!(!complete, "{what}: the copy completed");
            refused += taken.refused;
        }
        assert!(refused > 0, "{what}: nothing refused");
        assert_eq!(member.published().index, 10, "{what}");
    }
}
