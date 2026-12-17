//! The store's `state` file (`docs/server-storage.md` section 6.1): this
//! server's id, its start count, its term and vote, its log segments, the
//! marker and the cut count (section 6.3) and the repair record (section
//! 7.5), whose required end can be not yet known. The byte format is
//! section 1 of `docs/server-storage-format.md`.
//!
//! The file holds two copies in fixed slots, each with a number and a
//! SHA-256 hash. The valid copy with the highest number counts.
//!
//! - **A marker advance** (only the marker changes, and neither its index
//!   nor its committed position goes down) writes the next number into the
//!   slot that does not hold the current copy, in place, and flushes: one
//!   write of the copy's 252 bytes (version 5: a 24-byte header, a 196-byte
//!   body and the 32-byte hash) and one flush, since the marker moves once
//!   per commit batch.
//! - **Every other update** (the term, the vote, the segments, the cut
//!   count, the repair record, the install record, a marker that goes
//!   back) and the start count
//!   raised by an
//!   open are written twice before they count: as the next number into the
//!   other slot, flushed, then as the number after into the first slot,
//!   flushed. So what such an update confirmed is in both slots, and
//!   losing either slot later loses none of it. Losing a slot can cost
//!   one marker advance, which recovery re-establishes from the log when
//!   its tail is whole (section 6.7).
//!
//! A crash during a write leaves the copy before it in the other slot, so
//! the copy read is the last one confirmed or a later one that was being
//! written.
//!
//! **A copy passed over** (damaged, or not readable) may have held a newer
//! marker, which the open cannot tell (section 6.1). After flushing the copy
//! it read, unchanged, the open writes the next copy, which carries a
//! [`Mark`], into the slot it passed over and flushes it, then the same
//! into the first slot: one durable copy exists at every point, and every
//! later open finds the mark, however whole the two copies then are, until
//! the update that settles it, which clears it in both slots. Only an open
//! sets a mark; the log settles it (the marker moved over the whole batch
//! that followed it) or the store does, once it has recorded that the last
//! batch confirmed may be lost (a single server) or that the member is in
//! repair (a cluster member, section 7.5).
//!
//! The file is made once, by [`State::create`], under another name and
//! renamed into place, so that `state` exists only complete.
//!
//! An open does not trust that what it reads is on the device: an earlier
//! process may have stopped between a write and its flush, or seen a flush
//! fail, and the system's cache then shows bytes the device may not hold
//! (section 6.12). So it flushes the store folder (for `state`'s own name)
//! and writes the copy it read back into its slot and flushes it before it
//! writes anything over the other slot. It writes it back as the very
//! bytes it read, so that a write cut short leaves it as it was, and a copy
//! of an older version reaches the newer form only as new copies. It reads
//! the slots one at a time, each up to [`READ_ATTEMPTS`] times: one that
//! cannot be read does not keep it from the other.
//!
//! A [`State`] holds the store folder's lock for as long as it lives, so
//! that one lock makes one writer. After a write or flush of `state` fails
//! it refuses further updates: what reached the device is unknown, and
//! the store must stop and be opened again (section 6.12).

use std::fmt;

use ring::digest;

use crate::sys::{self, ErrorKind, File, FileOptions, FolderLock, Fs, Random};

/// The file's name in the store folder.
pub const FILE: &str = "state";

/// The name a new `state` is written under before it is renamed into
/// place.
pub const NEW_FILE: &str = "state.new";

/// The format version this code writes, and the newest it reads. Version
/// 1, without the cut count, is read as a cut count of 0; versions 1 and 2,
/// without the mark, as no mark; versions 1 to 3 have no repair whose
/// required end is not yet known; versions 1 to 4, without the install
/// record, as no install under way (format section 1.2).
pub const VERSION: u16 = 5;

/// The size of each copy's slot. A copy never exceeds it.
pub const SLOT: usize = 4096;

/// The bytes of a copy this code writes that its hash covers, with the
/// hash: the rest of the slot is padding.
pub const COPY: usize = HEADER + BODY_V5 + HASH;

const MAGIC: [u8; 8] = *b"OMSTATE\0";
const HEADER: usize = 24;
const HASH: usize = 32;
/// The body of a version 1 copy.
const BODY_V1: usize = 122;
/// The body of a version 2 copy: version 1's, then the cut count.
const BODY_V2: usize = BODY_V1 + 8;
/// The body of a version 3 copy: version 2's, then the mark.
const BODY_V3: usize = BODY_V2 + 9;
/// The body of a version 4 copy: version 3's, its repair flag taking 2 as
/// well (a required end not yet known).
const BODY_V4: usize = BODY_V3;
/// The body of a version 5 copy: version 4's, then the install record.
const BODY_V5: usize = BODY_V4 + 57;

/// A server's id: 16 random bytes drawn when its store is created.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServerId(pub [u8; 16]);

/// The log's segments: numbered files, used as a contiguous run that is
/// retired from the front and cut from the back (section 6.3), so the list
/// is held as its first number and its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segments {
    /// The number of the oldest segment in use; with none in use, the
    /// number the next one gets.
    pub first: u64,
    pub count: u64,
}

/// The marker (section 6.3): the last entry a flushed batch holds, and the
/// committed position: the last entry of this server's log known to be
/// committed, never past the marker's index in a copy the log writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Marker {
    pub index: u64,
    pub hash: [u8; 32],
    pub committed: u64,
}

/// The repair record (section 7.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Repair {
    /// The index through which the server must hold its leader's log before
    /// it leaves repair: the last entry of a leader's log a leader's answer
    /// gave, or `None` while it is not yet known, a state of its own, not
    /// an index (a server that may have lost what it acknowledged without
    /// its marker showing it). Once known it is never forgotten; only a
    /// later answer lowers it (the server's rule, not this file's).
    pub required_end: Option<u64>,
}

/// An install of a copied state under way (server-storage.md 7.5, "State,
/// as built"; format sections 1.2 and 6.8): recorded before the install's
/// checkpoint, cleared by its last update of `state`. It names that
/// checkpoint by its number, which the page file gives no other checkpoint.
/// An open that finds it with the newest checkpoint of that number
/// finishes the install as the record says; with any other checkpoint the
/// newest, the install never took effect, and the open clears it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Install {
    /// The number of the checkpoint the install writes, reserved for it
    /// before the record (`PageFile::reserve_checkpoint_number`).
    pub checkpoint: u64,
    /// The state's entry: its index, term and hash.
    pub index: u64,
    pub term: u64,
    pub hash: [u8; 32],
    /// The log holds that entry, durable, with that hash, and is kept;
    /// otherwise it is discarded.
    pub keep_log: bool,
}

/// The mark an open leaves when it passed over a copy (module docs): the
/// marker's index in the copy it read, which may be one advance behind what
/// the server confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub marker: u64,
}

/// What a copy of `state` holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Values {
    pub server_id: ServerId,
    /// The start count: raised by one at each open, its creation counting
    /// as 1, so that no two starts share one. An open that is cut short
    /// can leave a value no start used.
    pub start_count: u64,
    pub term: u64,
    /// The server voted for in `term`.
    pub vote: Option<ServerId>,
    pub segments: Segments,
    pub marker: Marker,
    /// How many times the log was cut back over entries the marker covered
    /// (section 6.3). It never goes down. Every batch the log writes
    /// carries it, so that what was written before a cut is never read
    /// after it.
    pub cut_count: u64,
    /// Present while the server is in repair.
    pub repair: Option<Repair>,
    /// Present from an open that passed over a copy until the update that
    /// settles it (module docs).
    pub mark: Option<Mark>,
    /// Present while an install of a copied state is under way.
    pub install: Option<Install>,
}

impl Values {
    /// Whether going from `self` to `next` is a marker advance, written
    /// once (module docs): only the marker changes, its index and
    /// committed position do not go down, and an entry at the same index
    /// keeps its hash.
    pub fn advances_marker_to(&self, next: &Values) -> bool {
        let (was, now) = (self.marker, next.marker);
        Values {
            marker: was,
            ..*next
        } == *self
            && now.index >= was.index
            && now.committed >= was.committed
            && (now.index > was.index || now.hash == was.hash)
    }
}

/// Why a copy is not valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    /// The file ends before the copy does.
    Short,
    /// It does not begin with the format's mark.
    Magic,
    /// Its stated length does not fit its slot.
    Length,
    /// Its hash does not match its content.
    Hash,
    /// The hash matches, but the content breaks the format.
    Malformed,
}

impl Invalid {
    fn words(self) -> &'static str {
        match self {
            Invalid::Short => "the file ends before it",
            Invalid::Magic => "it does not begin as a copy does",
            Invalid::Length => "its length does not fit",
            Invalid::Hash => "its hash does not match",
            Invalid::Malformed => "its content breaks the format",
        }
    }
}

/// Why a slot gave no valid copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotFault {
    /// It was read, and holds no valid copy.
    Invalid(Invalid),
    /// It could not be read.
    Unreadable(ErrorKind),
}

impl SlotFault {
    fn words(self) -> String {
        match self {
            SlotFault::Invalid(invalid) => invalid.words().to_owned(),
            SlotFault::Unreadable(kind) => format!("it could not be read ({kind:?})"),
        }
    }
}

/// What an open read, for the server's log. What a confirmed update recorded
/// is in both slots; whether the other slot was passed over is in the mark
/// the open wrote ([`Values::mark`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
    /// The number of the copy it read.
    pub number: u64,
    /// The slot that copy was in.
    pub slot: usize,
    /// The other slot: its copy's number, or why it gave none (passed
    /// over).
    pub other: Result<u64, SlotFault>,
    /// The mark the copy read carried: an earlier open passed over a copy,
    /// and nothing has settled it yet.
    pub mark_read: Option<Mark>,
}

/// Why `state` could not be opened, created or updated.
#[derive(Debug)]
pub enum StateError {
    /// The store folder has no `state`: it was never set up, or the file
    /// was lost.
    Missing,
    /// Both slots were read and neither holds a valid copy: the server
    /// does not know what it confirmed.
    NoValidCopy { first: Invalid, second: Invalid },
    /// No slot gave a valid copy and at least one could not be read: the
    /// device failed, and what it holds is not known.
    Unreadable { first: SlotFault, second: SlotFault },
    /// A copy is of a format newer than this code reads.
    NewerFormat { version: u16 },
    /// The disk failed.
    Disk(sys::Error),
    /// An earlier write or flush of `state` failed.
    Failed,
    /// The call breaks a rule (nothing was written).
    Refused(&'static str),
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateError::Missing => f.write_str(
                "the store folder has no state file: it was never set up, or the file was lost",
            ),
            StateError::NoValidCopy { first, second } => write!(
                f,
                "neither copy of the state file is valid (the first: {}; the second: {}), so \
                 this server does not know what it confirmed and does not start; restore the \
                 store from a backup, or add the server to its cluster again as a new server",
                first.words(),
                second.words()
            ),
            StateError::Unreadable { first, second } => write!(
                f,
                "no copy of the state file could be used (the first: {}; the second: {}): the \
                 disk failed to read it, so this server does not start",
                first.words(),
                second.words()
            ),
            StateError::NewerFormat { version } => write!(
                f,
                "the state file has format version {version}, newer than this server reads \
                 ({VERSION})"
            ),
            StateError::Disk(e) => write!(f, "{e}"),
            StateError::Failed => f.write_str(
                "an earlier write or flush of the state file failed; the store must stop and be \
                 opened again",
            ),
            StateError::Refused(why) => write!(f, "state refused: {why}"),
        }
    }
}

impl std::error::Error for StateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StateError::Disk(e) => Some(e),
            _ => None,
        }
    }
}

impl From<sys::Error> for StateError {
    fn from(e: sys::Error) -> Self {
        StateError::Disk(e)
    }
}

/// The open `state` file (module docs).
pub struct State {
    file: Box<dyn File>,
    /// The store folder's lock, held while the state can be written.
    _lock: FolderLock,
    values: Values,
    /// The current copy's number and slot.
    number: u64,
    slot: usize,
    opened: Option<Opened>,
    /// A write or flush failed: nothing more is written.
    failed: bool,
    /// A planted defect of the cluster simulator (`consensus::Plant`): a
    /// change of the term or the vote alone is written to one slot, as a
    /// marker advance is.
    #[cfg(test)]
    pub(crate) term_once: bool,
}

impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("State")
            .field("values", &self.values)
            .field("number", &self.number)
            .field("slot", &self.slot)
            .field("opened", &self.opened)
            .field("failed", &self.failed)
            .finish()
    }
}

/// Refuse a lock that is not `fs`'s own, or no longer held.
fn check_lock(fs: &dyn Fs, lock: &FolderLock) -> Result<(), StateError> {
    if fs.owns(lock) {
        Ok(())
    } else {
        Err(StateError::Refused(
            "the lock given is not this store folder's, or is no longer held",
        ))
    }
}

impl State {
    /// Set up `state` in a store folder that has none, for a new server
    /// with an id drawn from `random`. The creation counts as the first
    /// start. The state keeps `lock`, the store folder's, while it lives;
    /// on an error the lock is released with it.
    ///
    /// It writes both copies to [`NEW_FILE`], flushes, renames it to
    /// [`FILE`] and flushes the folder, so that `state` never exists
    /// incomplete. A [`NEW_FILE`] left by a creation that did not finish
    /// is replaced. An existing `state` fails with
    /// [`sys::ErrorKind::AlreadyExists`].
    pub fn create(fs: &dyn Fs, random: &dyn Random, lock: FolderLock) -> Result<Self, StateError> {
        check_lock(fs, &lock)?;
        match fs.open(FILE, FileOptions::PLAIN) {
            Ok(_) => {
                return Err(StateError::Disk(sys::Error::new(
                    ErrorKind::AlreadyExists,
                    sys::Op::Create,
                    FILE,
                )))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        match fs.remove(NEW_FILE) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut id = [0u8; 16];
        random.fill(&mut id)?;
        let values = Values {
            server_id: ServerId(id),
            start_count: 1,
            term: 0,
            vote: None,
            segments: Segments { first: 1, count: 0 },
            marker: Marker {
                index: 0,
                hash: [0; 32],
                committed: 0,
            },
            cut_count: 0,
            repair: None,
            mark: None,
            install: None,
        };
        let mut bytes = encode(1, &values);
        bytes.resize(SLOT, 0);
        bytes.extend_from_slice(&encode(2, &values));
        bytes.resize(2 * SLOT, 0);
        let file = fs.create(NEW_FILE, FileOptions::PLAIN)?;
        file.write_at(0, &bytes)?;
        file.flush()?;
        drop(file);
        fs.rename(NEW_FILE, FILE)?;
        fs.flush_folder("")?;
        let file = fs.open(FILE, FileOptions::PLAIN)?;
        Ok(Self {
            file,
            _lock: lock,
            values,
            number: 2,
            slot: 1,
            opened: None,
            failed: false,
            #[cfg(test)]
            term_once: false,
        })
    }

    /// Open `state` (module docs): flush the store folder, read the slots
    /// one at a time, take the valid copy with the highest number (the
    /// first slot between equal numbers), write it back into its slot and
    /// flush, then write it with the start count raised by one into the
    /// other slot and then its own, flushing each, before returning. When
    /// the other slot gave no valid copy (it was passed over), what it
    /// writes carries a [`Mark`] (the copy read's own, when it carried one):
    /// so the mark is in the slot passed over before the copy read is
    /// written over. The state keeps `lock`, the store folder's, while it
    /// lives; on an error the lock is released with it.
    pub fn open(fs: &dyn Fs, lock: FolderLock) -> Result<Self, StateError> {
        check_lock(fs, &lock)?;
        let file = match fs.open(FILE, FileOptions::PLAIN) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(StateError::Missing),
            Err(e) => return Err(e.into()),
        };
        fs.flush_folder("")?;
        let slots = [read_slot(&*file, 0)?, read_slot(&*file, 1)?];
        for slot in &slots {
            if let Err(Err(version)) = slot {
                return Err(StateError::NewerFormat { version: *version });
            }
        }
        let fault = |i: usize| match &slots[i] {
            Err(Ok(fault)) => *fault,
            _ => SlotFault::Invalid(Invalid::Short),
        };
        let number = |i: usize| {
            slots[i]
                .as_ref()
                .map(|(number, _, _)| *number)
                .map_err(|_| fault(i))
        };
        // The highest number; between equal ones, the first slot.
        let chosen = match (number(0), number(1)) {
            (Ok(a), Ok(b)) if b > a => 1,
            (Ok(_), _) => 0,
            (Err(_), Ok(_)) => 1,
            (Err(first), Err(second)) => {
                return Err(match (first, second) {
                    (SlotFault::Invalid(first), SlotFault::Invalid(second)) => {
                        StateError::NoValidCopy { first, second }
                    }
                    (first, second) => StateError::Unreadable { first, second },
                })
            }
        };
        let Ok((read_number, values, read_bytes)) = &slots[chosen] else {
            unreachable!("chosen among the valid copies");
        };
        let (read_number, values) = (*read_number, *values);
        let other = number(1 - chosen);
        // A copy passed over may have held a newer marker: mark it, keeping
        // the mark of an earlier open that has not been settled.
        let mark = match (values.mark, other) {
            (Some(mark), _) => Some(mark),
            (None, Err(_)) => Some(Mark {
                marker: values.marker.index,
            }),
            (None, Ok(_)) => None,
        };
        let start_count = values
            .start_count
            .checked_add(1)
            .ok_or(StateError::Refused("the start count is at its limit"))?;
        // The copy read, back into its slot and onto the device, as the very
        // bytes that were read: a write cut short then leaves the copy as it
        // was, whatever version it is of. A copy of an older version reaches
        // the newer form only as new copies, in the two writes below.
        file.write_at((chosen * SLOT) as u64, read_bytes)?;
        file.flush()?;
        let mut state = Self {
            file,
            _lock: lock,
            values,
            number: read_number,
            slot: chosen,
            opened: Some(Opened {
                number: read_number,
                slot: chosen,
                other,
                mark_read: values.mark,
            }),
            failed: false,
            #[cfg(test)]
            term_once: false,
        };
        // The other slot first: when it was passed over, the mark is there
        // before the copy read is written over.
        state.write(
            Values {
                start_count,
                mark,
                ..values
            },
            true,
        )?;
        Ok(state)
    }

    /// The values of the current copy.
    pub fn values(&self) -> &Values {
        &self.values
    }

    /// The current copy's number and slot.
    pub fn copy(&self) -> (u64, usize) {
        (self.number, self.slot)
    }

    /// What the open read (`None` after [`State::create`]).
    pub fn opened(&self) -> Option<&Opened> {
        self.opened.as_ref()
    }

    /// Whether the store folder's lock this state holds is `fs`'s own and
    /// still held. What writes the store's other files (the log) checks it,
    /// so that the one lock makes one writer of all of them.
    pub fn holds_lock_of(&self, fs: &dyn Fs) -> bool {
        fs.owns(&self._lock)
    }

    /// The store folder's lock this state holds, for the other files of the
    /// store that check it is held when they are opened (the page file).
    pub fn folder_lock(&self) -> &FolderLock {
        &self._lock
    }

    /// Change the values with `change` and make the result durable: a
    /// marker advance in one slot, anything else in both (module docs); a
    /// change that changes nothing writes nothing.
    /// Refused, with nothing written, when the result changes the server id
    /// or the start count, lowers the term or the cut count, changes a vote
    /// already cast in the term, makes a known required end of a repair not
    /// yet known again, or sets or changes a mark (only an open sets one;
    /// an update clears it, in both slots, to settle it). After an error
    /// other than a refusal, every later update fails with
    /// [`StateError::Failed`].
    pub fn update(&mut self, change: impl FnOnce(&mut Values)) -> Result<(), StateError> {
        if self.failed {
            return Err(StateError::Failed);
        }
        let before = self.values;
        let mut after = before;
        change(&mut after);
        check(&before, &after)?;
        if after == before {
            return Ok(());
        }
        let twice = !before.advances_marker_to(&after);
        // Planted: a term or a vote recorded alone in one slot.
        #[cfg(test)]
        let twice = twice
            && !(self.term_once
                && Values {
                    term: after.term,
                    vote: after.vote,
                    ..before
                } == after);
        self.write(after, twice)
    }

    /// Write `values` as the next copy into the slot the current one is not
    /// in, and flush; with `twice`, then as the copy after into the current
    /// one's slot, and flush.
    fn write(&mut self, values: Values, twice: bool) -> Result<(), StateError> {
        let copies = if twice { 2 } else { 1 };
        if self.number.checked_add(copies).is_none() {
            return Err(StateError::Refused("the copy number is at its limit"));
        }
        let mut slot = self.slot;
        let mut number = self.number;
        for _ in 0..copies {
            number += 1;
            slot = 1 - slot;
            let written = self
                .file
                .write_at((slot * SLOT) as u64, &encode(number, &values))
                .and_then(|()| self.file.flush());
            if let Err(e) = written {
                self.failed = true;
                return Err(e.into());
            }
        }
        self.number = number;
        self.slot = slot;
        self.values = values;
        Ok(())
    }
}

/// What a slot holds: a valid copy, or why it gave none, or (as the inner
/// error) a copy of a newer format.
/// The copy's bytes are those its hash covers, and the hash.
type SlotRead = Result<(u64, Values, Vec<u8>), Result<SlotFault, u16>>;

/// How many times a slot is read before the device's failures to read it
/// count as the slot's fault: a read that fails once may succeed again, and
/// a slot passed over loses its copy (it is written over before the open
/// returns).
pub const READ_ATTEMPTS: usize = 3;

/// Read slot `slot` of `file`. A slot the device fails to read
/// [`READ_ATTEMPTS`] times is a fault of that slot; an error of anything
/// else (the process stopping) is the open's.
fn read_slot(file: &dyn File, slot: usize) -> Result<SlotRead, StateError> {
    let mut bytes = vec![0u8; SLOT];
    let mut attempt = 0;
    let n = loop {
        attempt += 1;
        match file.read_at((slot * SLOT) as u64, &mut bytes) {
            Ok(n) => break n,
            Err(e) if e.kind() == ErrorKind::Read && attempt < READ_ATTEMPTS => {}
            Err(e) if e.kind() == ErrorKind::Read => {
                return Ok(Err(Ok(SlotFault::Unreadable(e.kind()))))
            }
            Err(e) => return Err(e.into()),
        }
    };
    Ok(match decode(&bytes[..n]) {
        Ok(Decoded::Valid(number, values, len)) => Ok((number, *values, bytes[..len].to_vec())),
        Ok(Decoded::Newer(version)) => Err(Err(version)),
        Err(invalid) => Err(Ok(SlotFault::Invalid(invalid))),
    })
}

/// The rules an update keeps (see [`State::update`]).
fn check(before: &Values, after: &Values) -> Result<(), StateError> {
    if after.server_id != before.server_id {
        return Err(StateError::Refused("the server id never changes"));
    }
    if after.start_count != before.start_count {
        return Err(StateError::Refused(
            "the start count is raised only by an open",
        ));
    }
    if after.term < before.term {
        return Err(StateError::Refused("the term never goes back"));
    }
    if after.cut_count < before.cut_count {
        return Err(StateError::Refused("the cut count never goes back"));
    }
    if after.term == before.term && before.vote.is_some() && after.vote != before.vote {
        return Err(StateError::Refused("a vote cast in a term stays"));
    }
    if after.mark.is_some() && after.mark != before.mark {
        return Err(StateError::Refused("a mark is set only by an open"));
    }
    if let (
        Some(Repair {
            required_end: Some(_),
        }),
        Some(Repair { required_end: None }),
    ) = (before.repair, after.repair)
    {
        return Err(StateError::Refused(
            "a known required end of a repair is not forgotten until the repair ends",
        ));
    }
    if after
        .segments
        .first
        .checked_add(after.segments.count)
        .is_none()
    {
        return Err(StateError::Refused("the segment numbers overflow"));
    }
    Ok(())
}

/// A copy, or a copy of a newer format.
#[derive(Debug)]
enum Decoded {
    /// The copy's number, its values, and how many bytes it takes with its
    /// hash. The values are boxed: with the install record they are far
    /// larger than the other variant.
    Valid(u64, Box<Values>, usize),
    Newer(u16),
}

/// A copy with `number` and `values`: the bytes its hash covers, and the
/// hash. An update writes just these at the start of a slot; what follows
/// them in the slot is not read.
fn encode(number: u64, values: &Values) -> Vec<u8> {
    let mut out = Vec::with_capacity(COPY);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(BODY_V5 as u32).to_le_bytes());
    out.extend_from_slice(&number.to_le_bytes());
    out.extend_from_slice(&values.server_id.0);
    out.extend_from_slice(&values.start_count.to_le_bytes());
    out.extend_from_slice(&values.term.to_le_bytes());
    out.push(u8::from(values.vote.is_some()));
    out.extend_from_slice(&values.vote.map_or([0; 16], |id| id.0));
    out.extend_from_slice(&values.segments.first.to_le_bytes());
    out.extend_from_slice(&values.segments.count.to_le_bytes());
    out.extend_from_slice(&values.marker.index.to_le_bytes());
    out.extend_from_slice(&values.marker.hash);
    out.extend_from_slice(&values.marker.committed.to_le_bytes());
    let (flag, required_end) = match values.repair {
        None => (0u8, 0),
        Some(Repair {
            required_end: Some(end),
        }) => (1, end),
        Some(Repair { required_end: None }) => (2, 0),
    };
    out.push(flag);
    out.extend_from_slice(&required_end.to_le_bytes());
    out.extend_from_slice(&values.cut_count.to_le_bytes());
    out.push(u8::from(values.mark.is_some()));
    out.extend_from_slice(&values.mark.map_or(0, |m| m.marker).to_le_bytes());
    let (flag, install) = match values.install {
        None => (0u8, (0, 0, 0, [0u8; 32])),
        Some(i) => (
            if i.keep_log { 1 } else { 2 },
            (i.checkpoint, i.index, i.term, i.hash),
        ),
    };
    out.push(flag);
    out.extend_from_slice(&install.0.to_le_bytes());
    out.extend_from_slice(&install.1.to_le_bytes());
    out.extend_from_slice(&install.2.to_le_bytes());
    out.extend_from_slice(&install.3);
    debug_assert_eq!(out.len(), HEADER + BODY_V5);
    let hash = digest::digest(&digest::SHA256, &out);
    out.extend_from_slice(hash.as_ref());
    out
}

/// Read the copy at the start of `slot` (which may be shorter than a slot
/// when the file is).
fn decode(slot: &[u8]) -> Result<Decoded, Invalid> {
    if slot.len() < HEADER {
        return Err(
            if slot.len() >= MAGIC.len() && slot[..MAGIC.len()] != MAGIC {
                Invalid::Magic
            } else {
                Invalid::Short
            },
        );
    }
    if slot[..MAGIC.len()] != MAGIC {
        return Err(Invalid::Magic);
    }
    let length = u32::from_le_bytes(slot[12..16].try_into().expect("4 bytes")) as usize;
    if length > SLOT - HEADER - HASH {
        return Err(Invalid::Length);
    }
    let end = HEADER + length;
    if slot.len() < end + HASH {
        return Err(Invalid::Short);
    }
    let hash = digest::digest(&digest::SHA256, &slot[..end]);
    if hash.as_ref() != &slot[end..end + HASH] {
        return Err(Invalid::Hash);
    }
    let version = u16::from_le_bytes([slot[8], slot[9]]);
    if version > VERSION {
        return Ok(Decoded::Newer(version));
    }
    let body_len = match version {
        1 => BODY_V1,
        2 => BODY_V2,
        3 => BODY_V3,
        4 => BODY_V4,
        5 => BODY_V5,
        _ => return Err(Invalid::Malformed),
    };
    if slot[10..12] != [0, 0] || length != body_len {
        return Err(Invalid::Malformed);
    }
    let number = u64::from_le_bytes(slot[16..24].try_into().expect("8 bytes"));
    let body = &slot[HEADER..end];
    let u64_at = |at: usize| u64::from_le_bytes(body[at..at + 8].try_into().expect("8 bytes"));
    let id_at = |at: usize| ServerId(body[at..at + 16].try_into().expect("16 bytes"));
    let vote = match body[32] {
        0 if body[33..49] == [0; 16] => None,
        1 => Some(id_at(33)),
        _ => return Err(Invalid::Malformed),
    };
    let repair = match body[113] {
        0 if u64_at(114) == 0 => None,
        1 => Some(Repair {
            required_end: Some(u64_at(114)),
        }),
        // Not yet known: versions 4 and 5 only (format section 1.2).
        2 if version >= 4 && u64_at(114) == 0 => Some(Repair { required_end: None }),
        _ => return Err(Invalid::Malformed),
    };
    let mark = match version {
        1 | 2 => None,
        _ => match body[130] {
            0 if u64_at(131) == 0 => None,
            1 => Some(Mark {
                marker: u64_at(131),
            }),
            _ => return Err(Invalid::Malformed),
        },
    };
    // The install record: version 5 only; 1 keeping the log, 2 discarding
    // it; zeros with no record.
    let install = match version {
        1..=4 => None,
        _ => match body[139] {
            0 if u64_at(140) == 0
                && u64_at(148) == 0
                && u64_at(156) == 0
                && body[164..196] == [0; 32] =>
            {
                None
            }
            flag @ (1 | 2) => Some(Install {
                checkpoint: u64_at(140),
                index: u64_at(148),
                term: u64_at(156),
                hash: body[164..196].try_into().expect("32 bytes"),
                keep_log: flag == 1,
            }),
            _ => return Err(Invalid::Malformed),
        },
    };
    let values = Values {
        server_id: id_at(0),
        start_count: u64_at(16),
        term: u64_at(24),
        vote,
        segments: Segments {
            first: u64_at(49),
            count: u64_at(57),
        },
        marker: Marker {
            index: u64_at(65),
            hash: body[73..105].try_into().expect("32 bytes"),
            committed: u64_at(105),
        },
        cut_count: if version >= 2 { u64_at(122) } else { 0 },
        repair,
        mark,
        install,
    };
    if values
        .segments
        .first
        .checked_add(values.segments.count)
        .is_none()
    {
        return Err(Invalid::Malformed);
    }
    Ok(Decoded::Valid(number, Box::new(values), end + HASH))
}

/// What each slot of a `state` file's bytes holds: its copy's number and
/// values, when it holds a valid copy this code reads (for the cluster
/// simulator, which damages copies on a member's disk).
#[cfg(test)]
pub(crate) fn copies_in(bytes: &[u8]) -> [Option<(u64, Values)>; 2] {
    let slot = |i: usize| {
        let from = (i * SLOT).min(bytes.len());
        let to = ((i + 1) * SLOT).min(bytes.len());
        match decode(&bytes[from..to]) {
            Ok(Decoded::Valid(number, values, _)) => Some((number, *values)),
            _ => None,
        }
    };
    [slot(0), slot(1)]
}

#[cfg(test)]
mod tests;
