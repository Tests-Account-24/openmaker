//! Record writes (spec `docs/re/write-path.md`): creating records (op71),
//! serial numbers (op72), staging uploads (op14), committing them (op70),
//! locks (op60, op61, op62, op65; also Manage Database's,
//! `docs/re/schema-path.md` 4) and the change notifications other clients
//! receive.
//!
//! op70, op71, op72, the lock requests, a server script's commit
//! ([`commit_records`]) and its Set Next Serial Value are operations of the
//! engine interface ([`crate::engine`]): the functions here are their work,
//! which [`crate::engine::run`] calls against a transaction and the lock
//! table, and the engine saves. Staging (op14) works on the session's
//! temporary area, not on the file.
//!
//! Locks on shared state are always taken in one order: the file's store,
//! then its lock table, then its registrations, then the mailboxes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use log::{info, warn};
use om_hbam::slot::uint_segment;
use om_hbam::tree::{memory, read_owned};
use om_hbam::{serial, OwnedNode, SlotReader};
use om_protocol::write::{
    attention, record_message, Conflict, CreateRecordReply, GetSerial, GetSerialReply, KeyPath,
    LockReply, Notification, COMMIT_DELETED, COMMIT_NEW, LOCK_CONFLICT, LOCK_WRITE,
    SERIAL_INCREMENT, SERIAL_REPLACE,
};

use crate::connection::ACCESS_DENIED;
use crate::engine::records::RecordWrites;
use crate::engine::{
    CommitRecords, CommitReply, CommitScriptRecords, Environment, Locks, ReadError, ReleaseLock,
    ReleaseLocks, ReserveRecordIds, SetNextSerial, Staged, TakeLock, Transaction, UpgradeLock,
    View, NO_LIMIT,
};
use crate::hosting::Hosted;
use crate::library::BinaryData;
use crate::locks::LockUser;
use crate::modcount;
use crate::store::keys::{FIELDS, FIELD_DEFINITIONS, LAST_RECORD_ID, SERIAL_VALUE};
use crate::uploads::Charge;

/// Key of a table's records, `[T, 05]`.
const RECORDS: &[u8] = &[0x05];

/// FileMaker errors for a missing record, table and field, and a record
/// another user holds.
const RECORD_MISSING: u32 = 101;
const TABLE_MISSING: u32 = 106;
const FIELD_MISSING: u32 = 102;
const RECORD_IN_USE: u16 = 301;

/// The most record ids one op71 may reserve (OpenMaker's choice). FileMaker
/// Pro asks for 1 or 25 (write-path.md 3.1), OpenMaker's client and server
/// scripts for 1. What FileMaker Pro asks for while it imports into a
/// hosted file is unmeasured, so the cap leaves room above 25.
const MAX_CREATE_COUNT: u32 = 1_000;

/// The most locks one connection's requests may hold, over all its files
/// (OpenMaker's choice; FileMaker Server's limit is unmeasured). A user
/// editing a record holds one, and one per unique field it checks (1.3); a
/// new record the block op71 reserved, 25 at most from FileMaker Pro;
/// Manage Database `[08]`, the catalogs it edits and a table lock per
/// table whose fields changed (schema-path.md 4); a script transaction in
/// the client one per record it changes, until it commits. A lock taken
/// again by its holder counts once. Server scripts run under lock users of
/// their own and are not held to it.
pub const MAX_LOCKS: usize = 100_000;

/// The room of a lock user no cap applies to: a server script's session
/// rather than a client's connection.
pub const UNCAPPED: usize = usize::MAX;

/// The most notifications that may wait for one connection (OpenMaker's
/// choice; FileMaker Server's queue is unmeasured). Past it, or past
/// [`MAX_QUEUED_BYTES`], the queue is combined ([`Mailboxes`]).
pub const MAX_QUEUED: usize = 50_000;

/// The most bytes the notifications waiting for one connection may take in
/// a backchannel: what one reply with the largest `maxreturn` carries
/// (network-protocol.md 5.6.2), so a client that asks for that much takes
/// the whole queue at once.
pub const MAX_QUEUED_BYTES: usize = 0x20_0000;

/// The status for a refused request whose code FileMaker does not define
/// (FileMaker error 3, "command is unavailable"; OpenMaker's choice).
pub(crate) const UNAVAILABLE: u32 = 3;
/// [`UNAVAILABLE`] as a lock reply's status, which is a u16.
pub(crate) const LOCK_UNAVAILABLE: u16 = 3;
/// FileMaker error 6, "File is read-only": what a server script's step
/// that would change a file hosted read-only answers (script-runtime.md
/// 13.28).
pub(crate) const FILE_READ_ONLY: u32 = 6;

/// One applied change, to notify other clients of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// `[T, 05, R]`.
    pub path: KeyPath,
    /// The attention code: add, modify or delete, of a record.
    pub code: u32,
}

/// The notifications waiting for each connection, delivered in the
/// backchannel of its Perform replies in the order they were queued
/// (write-path.md 6.4), as much of the queue as each reply's `maxreturn`
/// leaves room for.
///
/// A queue that grows past [`MAX_QUEUED`] notifications or
/// [`MAX_QUEUED_BYTES`] (a client that has not sent a Perform for a while,
/// FileMaker Pro tickling while its user is away, or a bulk change by a
/// script) is combined, losing nothing a client needs to read the file
/// again: of notifications alike only the latest is kept, and those of
/// records `[T, 05, R]` become one of the table's records `[T, 05]` with
/// the same code, the path FileMaker Pro itself gives other clients when
/// Manage Database changed a table's fields (schema-path.md 9). When that
/// does not halve the queue, the connection is closed
/// ([`Mailboxes::overflowed`]): its client cannot miss that, and reads the
/// file again when it reconnects. These are OpenMaker's choices.
#[derive(Debug, Default)]
pub struct Mailboxes(Mutex<HashMap<u32, Mailbox>>);

/// One connection's queue.
#[derive(Debug, Default)]
pub(crate) struct Mailbox {
    queue: VecDeque<Queued>,
    /// What the queue takes in a backchannel ([`Queued::size`]).
    bytes: usize,
    /// Still past half its bounds once combined: the connection is to be
    /// closed, and nothing more is queued for it.
    overflowed: bool,
}

/// A notification waiting for a connection: the change, and how the
/// connection's registration on `file` addresses it (write-path.md 6.1).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Queued {
    file: u32,
    address: u32,
    client_file: i32,
    code: u32,
    path: KeyPath,
}

impl Queued {
    /// The marshalled message (write-path.md 6.3).
    fn notification(&self) -> Notification {
        Notification {
            code: self.code,
            message: record_message(self.address, self.code, self.client_file, &self.path),
        }
    }

    /// Its bytes in a backchannel: the code and length (6), the message
    /// header (16), the client file id item (4 + 2) and the path item (its
    /// length byte, the segments with theirs, and 2).
    fn size(&self) -> usize {
        6 + 16 + 6 + 1 + self.path.iter().map(|s| 1 + s.len()).sum::<usize>() + 2
    }

    /// A record's notification as one of its table's records.
    fn widen(&mut self) {
        let record = self.code & 0xff == attention::RECORD;
        if record && self.path.len() == 3 && self.path[1] == RECORDS {
            self.path.truncate(2);
        }
    }
}

impl Mailbox {
    fn over(&self, entries: usize, bytes: usize) -> bool {
        self.queue.len() > entries || self.bytes > bytes
    }

    /// Combine the queue ([`Mailboxes`]), keeping the order of what is
    /// kept.
    fn combine(&mut self) {
        let mut queued: Vec<Queued> = std::mem::take(&mut self.queue).into();
        queued.iter_mut().for_each(Queued::widen);
        let latest: Vec<bool> = {
            let mut seen = HashSet::new();
            let mut latest: Vec<bool> = queued.iter().rev().map(|q| seen.insert(q)).collect();
            latest.reverse();
            latest
        };
        self.queue = queued
            .into_iter()
            .zip(latest)
            .filter_map(|(q, latest)| latest.then_some(q))
            .collect();
        self.bytes = self.queue.iter().map(Queued::size).sum();
    }
}

impl Mailboxes {
    /// Every connection's mailbox, also after a thread panicked holding
    /// them: each change is one push, pop, retain, remove or a combining
    /// that replaces the queue whole, which leaves them whole, and a
    /// session's end must still close its own.
    pub(crate) fn boxes(&self) -> MutexGuard<'_, HashMap<u32, Mailbox>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn post(&self, connection: u32, queued: Queued) {
        let mut boxes = self.boxes();
        let mailbox = boxes.entry(connection).or_default();
        if mailbox.overflowed {
            return;
        }
        mailbox.bytes += queued.size();
        mailbox.queue.push_back(queued);
        if !mailbox.over(MAX_QUEUED, MAX_QUEUED_BYTES) {
            return;
        }
        let before = mailbox.queue.len();
        mailbox.combine();
        if mailbox.over(MAX_QUEUED / 2, MAX_QUEUED_BYTES / 2) {
            warn!(
                "connection 0x{connection:08x}: {} notifications ({} bytes) wait for it after \
                 combining {before}; closing it so that its client reads the files again",
                mailbox.queue.len(),
                mailbox.bytes
            );
            *mailbox = Mailbox {
                overflowed: true,
                ..Mailbox::default()
            };
        } else {
            info!(
                "connection 0x{connection:08x}: combined {before} waiting notifications into {}",
                mailbox.queue.len()
            );
        }
    }

    /// The notifications waiting for `connection` that fit, from the
    /// first, in a backchannel of at most `room` bytes; the rest wait for
    /// the next reply.
    pub fn take(&self, connection: u32, room: usize) -> Vec<Notification> {
        let mut boxes = self.boxes();
        let Some(mailbox) = boxes.get_mut(&connection) else {
            return Vec::new();
        };
        // The backchannel's `ff 00`.
        let mut used = 2;
        let mut taken = Vec::new();
        while let Some(size) = mailbox.queue.front().map(Queued::size) {
            if used + size > room {
                break;
            }
            let Some(queued) = mailbox.queue.pop_front() else {
                break;
            };
            used += size;
            mailbox.bytes = mailbox.bytes.saturating_sub(size);
            let notification = queued.notification();
            debug_assert_eq!(6 + notification.message.len(), size);
            taken.push(notification);
        }
        taken
    }

    /// Whether the notifications waiting for `connection` grew past what
    /// combining them can bound: the connection is then to be closed.
    pub fn overflowed(&self, connection: u32) -> bool {
        self.boxes().get(&connection).is_some_and(|m| m.overflowed)
    }

    /// Discard notifications for one file while its registration is locked.
    pub fn clear_file(&self, connection: u32, file: u32) {
        if let Some(mailbox) = self.boxes().get_mut(&connection) {
            mailbox.queue.retain(|q| q.file != file);
            mailbox.bytes = mailbox.queue.iter().map(Queued::size).sum();
        }
    }

    /// Forget a connection that ended.
    pub fn close(&self, connection: u32) {
        self.boxes().remove(&connection);
    }
}

/// A one-segment key's segment.
fn single(key: &KeyPath) -> Option<&[u8]> {
    match key.as_slice() {
        [segment] => Some(segment),
        _ => None,
    }
}

/// The reply of an op71 that reserved nothing.
pub(crate) fn refused_ids(status: u32) -> CreateRecordReply {
    CreateRecordReply {
        conflict: None,
        status,
        record: vec![vec![0x00]],
    }
}

/// op71: reserve `count` record ids after the table's last issued id and
/// lock them for the transaction (write-path.md 3.1). `room` is how many
/// more locks the lock user's connection may hold ([`MAX_LOCKS`]): more ids
/// than that are refused as a lock conflict is, before any is reserved.
/// A client's op71 is `durable`: the engine saves the new last issued id
/// before the reply hands the ids out (#927), as a client keeps a new
/// record's id across a server restart and commits it later, and op70's
/// reply cannot report a record it leaves out (write-path.md 3.4), so an id
/// it was given must be one the file counts as issued. A reservation the
/// file cannot save is taken back, byte for byte, with the locks it took,
/// and refused with the save's error ([`crate::hosting::save_error`]): no
/// id is issued that a restart could hand out again. The server's own
/// scripts and imports reserve without it: they end with the server, so no
/// id of theirs outlives a restart, and their commit saves the file once
/// rather than once per record; the script's end saves the ids of records
/// it did not commit (`engine::Operation::SaveFile`).
pub(crate) fn create_record(
    op: ReserveRecordIds,
    file: &str,
    tx: &mut Transaction<'_>,
    locks: &mut Locks<'_>,
) -> CreateRecordReply {
    let ReserveRecordIds {
        user,
        holder,
        request: req,
        room,
        durable: _,
    } = op;
    if tx.is_read_only() {
        return refused_ids(u32::from(ACCESS_DENIED));
    }
    let Some(table) = single(&req.table).filter(|t| tx.derived().has_table(t)) else {
        return refused_ids(TABLE_MISSING);
    };
    // Each refusal comes before anything changes, in this order: the count,
    // the connection's lock room, then the reservation's own (a count of 0,
    // ids past the largest, a table node the last issued id cannot go
    // beneath; `reserve_record_ids`), then (`durable`) the engine's
    // save of the new last issued id, which a refusal takes back. Only a
    // lock another user holds on a reserved id refuses after the ids are
    // reserved, as FileMaker Server does (write-path.md 3.1, step 4).
    if req.count == 0 || req.count > MAX_CREATE_COUNT {
        return refused_ids(UNAVAILABLE);
    }
    if usize::try_from(req.count).map_or(true, |count| count > room) {
        warn!(
            "{file:?}: {holder} may not lock {} more record id(s): its connection holds \
             {MAX_LOCKS} locks at most",
            req.count
        );
        return refused_ids(u32::from(LOCK_CONFLICT));
    }
    let Some(first) = reserve_record_ids(tx, file, table, req.count) else {
        return refused_ids(UNAVAILABLE);
    };
    // Inclusive: the last id may be the largest a serial key holds.
    for id in first..=first - 1 + u64::from(req.count) {
        let path = vec![table.to_vec(), RECORDS.to_vec(), serial::encode(id)];
        if locks.lock(&path, user, LOCK_WRITE, &holder).is_err() {
            return refused_ids(u32::from(LOCK_CONFLICT));
        }
    }
    tx.once_stored(format!(
        "{file:?}: reserved {} record id(s) from {first} in table {table:02x?}",
        req.count
    ));
    CreateRecordReply {
        conflict: None,
        status: 0,
        record: vec![serial::encode(first)],
    }
}

/// op72: read a field's next serial value, replacing or advancing it as the
/// flags ask (write-path.md 3.2).
pub(crate) fn get_serial(req: &GetSerial, file: &str, tx: &mut Transaction<'_>) -> GetSerialReply {
    if tx.is_read_only() {
        return GetSerialReply {
            conflict: None,
            status: u32::from(ACCESS_DENIED),
            value: String::new(),
        };
    }
    let value = match (single(&req.table), single(&req.field)) {
        (Some(table), Some(field)) => serial_value(
            tx,
            file,
            table,
            field,
            (req.flags & SERIAL_REPLACE != 0).then_some(req.value.as_str()),
            (req.flags & SERIAL_INCREMENT != 0).then_some(req.increment),
        ),
        _ => None,
    };
    match value {
        Some(value) => GetSerialReply {
            conflict: None,
            status: 0,
            value,
        },
        None => GetSerialReply {
            conflict: None,
            status: FIELD_MISSING,
            value: String::new(),
        },
    }
}

/// A server script's Set Next Serial Value
/// ([`crate::engine::SetNextSerial`]): replace a field's next serial value
/// within a commit, which the engine saves before it counts and takes back
/// when it cannot, as a record commit. 102 for a table without the field,
/// which changes nothing; 6, "File is read-only", on a file hosted
/// read-only, as the script host answers when the file was read-only
/// before the step (inferred for this step: FileMaker Server's answer is
/// unmeasured), before anything is written or a commit begun, so no save
/// is tried and none fails.
pub(crate) fn set_next_serial(
    op: SetNextSerial,
    file: &str,
    tx: &mut Transaction<'_>,
) -> Result<(), u32> {
    if tx.is_read_only() {
        return Err(FILE_READ_ONLY);
    }
    let SetNextSerial {
        table,
        field,
        value,
    } = op;
    serial_value(tx, file, &table, &field, Some(&value), None).ok_or(FIELD_MISSING)?;
    // Saved as a commit, as a record's is (`Save::Commit`).
    tx.begin_commit();
    Ok(())
}

/// The last record id issued in `table` (`[T, 00]`), 0 when none is.
fn last_record_id(view: &dyn View, table: &[u8]) -> u64 {
    last_issued(view, table).unwrap_or(0)
}

/// [`last_record_id`], a read that fails returned.
fn last_issued(view: &dyn View, table: &[u8]) -> Result<u64, ReadError> {
    Ok(view
        .node(&[table, &[LAST_RECORD_ID]])?
        .and_then(|head| head.value)
        .as_deref()
        .and_then(<[u8]>::split_first)
        .filter(|(&len, segment)| usize::from(len) == segment.len())
        .and_then(|(_, segment)| serial::decode(segment))
        .unwrap_or(0))
}

/// Reserve `count` record ids in `table` (op71): returns the first and
/// stores the new last issued id. `None`, changing nothing, for a count of
/// 0, when the ids would pass the largest a serial key holds (the last
/// issued id comes from the file, and a catalog upload can set it: ids must
/// not wrap around to those records have), and when the table's node holds
/// a value, which the id cannot go beneath (the transaction refuses the
/// write). The reservation is not a commit: the engine saves it before the
/// ids are answered, or takes it back byte for byte when the save fails.
fn reserve_record_ids(
    tx: &mut Transaction<'_>,
    file: &str,
    table: &[u8],
    count: u32,
) -> Option<u64> {
    if count == 0 {
        return None;
    }
    let last = last_record_id(tx, table);
    let Some(new_last) = last.checked_add(u64::from(count)) else {
        warn!(
            "{file}: no record ids reserved: {count} do not fit after the last issued id \
             {last} of table {table:02x?}"
        );
        return None;
    };
    let segment = serial::encode(new_last);
    let mut value = vec![segment.len() as u8];
    value.extend(segment);
    let path = vec![table.to_vec(), vec![LAST_RECORD_ID]];
    if let Err(reason) = tx.put(path, OwnedNode::leaf(Vec::new(), value)) {
        warn!("{file}: no record ids reserved: {reason}");
        return None;
    }
    tx.reserved_ids();
    // At most `new_last`, as `count` is at least 1.
    Some(last + 1)
}

/// A field's next serial value (op72, Set Next Serial Value), read and
/// possibly replaced or advanced; returns the value before the update.
/// `None` when the field does not exist, or when the new value cannot go
/// beneath its definition as the tree is (a definition that holds a
/// value), which changes nothing. Only an existing field definition gets a
/// serial node.
fn serial_value(
    tx: &mut Transaction<'_>,
    file: &str,
    table: &[u8],
    field: &[u8],
    replace: Option<&str>,
    increment: Option<i32>,
) -> Option<String> {
    tx.derived().field_type(table, field)?;
    let path: [&[u8]; 5] = [
        table,
        &[FIELDS],
        &[FIELD_DEFINITIONS],
        field,
        &[SERIAL_VALUE],
    ];
    // The node whole, as the value may be stored in pieces: the file
    // engine holds it in memory already.
    let current = tx
        .subtree(&path, NO_LIMIT)
        .ok()
        .flatten()
        .and_then(|node| crate::derived::cell_text(&node))
        .unwrap_or_else(|| "1".to_string());
    let next = match (replace, increment) {
        (Some(value), _) => Some(value.to_string()),
        (None, Some(by)) => Some(crate::store::increment_serial(&current, by)),
        (None, None) => None,
    };
    if let Some(next) = next {
        if View::node(tx, &path[..4]).ok().flatten().is_some() {
            let at = path.iter().map(|segment| segment.to_vec()).collect();
            let leaf = OwnedNode::leaf(Vec::new(), om_scsu::encode_scsu(&next));
            if let Err(reason) = tx.put(at, leaf) {
                warn!("{file}: serial value not set: {reason}");
                return None;
            }
        }
    }
    Some(current)
}

/// One file's temporary area on a connection (write-path.md 3.3): the
/// records op14 uploaded that op70 has not committed, and the memory they
/// take, charged to the server's budget for clients' upload trees
/// ([`crate::uploads`]). What records leave the area gives back, and so
/// does dropping the area, however its session ends.
pub struct TempArea {
    root: OwnedNode,
    /// [`memory`] of the nodes below `root`, and the charge of `lost`.
    held: Charge,
    /// The records whose upload a commit on this connection took and did
    /// not store (its save failed and was taken back, or the engine gave no
    /// commit's answer), by record and that commit's transaction, each with
    /// what it is charged: a commit of the transaction that names one again
    /// with nothing staged is refused ([`unstorable`]), where it would be
    /// answered done with nothing stored (#839 of
    /// github.com/OpenMaker-Dev/openmaker). An entry goes only when a
    /// commit of its transaction that stores an upload of the record is
    /// saved; when its transaction is given up (op65 for it, or the op65
    /// that releases everything); when a commit of its transaction that
    /// names the record for deletion is saved; and with the area. Staging
    /// the record again forgets nothing: that upload can be lost too, to
    /// another transaction's failed save, before it is stored (#1113 of
    /// github.com/OpenMaker-Dev/openmaker). An op62 forgets nothing either:
    /// refusing too long is the safe side. Each is charged [`lost_memory`],
    /// at most what its record was, so they are bounded as the staged
    /// records they replace were.
    lost: BTreeMap<(KeyPath, u32), usize>,
}

/// What became of the records a commit took ([`TempArea::settle`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// The commit of transaction `txn` stored them.
    Stored { txn: u32 },
    /// The commit of transaction `txn` did not store them: its save failed
    /// and was taken back, or the engine gave no commit's answer.
    Lost { txn: u32 },
}

/// About the memory an entry of [`TempArea`]'s lost records takes: its key
/// path and the map's entry.
fn lost_memory(path: &KeyPath) -> usize {
    std::mem::size_of::<((KeyPath, u32), usize)>()
        + path
            .iter()
            .map(|segment| std::mem::size_of::<Vec<u8>>() + segment.capacity())
            .sum::<usize>()
}

impl TempArea {
    /// An empty area, its records charged to `held` (a charge of nothing).
    pub fn new(held: Charge) -> Self {
        Self {
            root: OwnedNode::default(),
            held,
            lost: BTreeMap::new(),
        }
    }

    /// The records commit `list` names whose upload an earlier commit of
    /// transaction `txn` on this connection took and did not store, and
    /// that were not staged again since ([`Taken::Lost`]).
    pub fn lost_named(&self, list: &OwnedNode, txn: u32) -> BTreeSet<KeyPath> {
        if self.lost.is_empty() {
            return BTreeSet::new();
        }
        let mut named = BTreeSet::new();
        for table in &list.children {
            let Some(records) = table.child(RECORDS) else {
                continue;
            };
            for entry in &records.children {
                let path = vec![
                    table.segment.clone(),
                    RECORDS.to_vec(),
                    entry.segment.clone(),
                ];
                let key = (path, txn);
                if self.lost.contains_key(&key) {
                    named.insert(key.0);
                }
            }
        }
        named
    }

    /// Forget that a commit of transaction `txn` lost the upload of the
    /// record at `path`: a commit of the transaction deleted it.
    pub fn forget_lost(&mut self, path: &KeyPath, txn: u32) {
        if let Some(charge) = self.lost.remove(&(path.clone(), txn)) {
            self.held
                .shrink_to(self.held.bytes().saturating_sub(charge));
        }
    }

    /// The records commit `list` names for deletion whose upload an earlier
    /// commit of transaction `txn` lost: forgotten once the commit is
    /// saved ([`TempArea::forget_lost`]).
    pub fn lost_deleted(&self, list: &OwnedNode, txn: u32) -> Vec<KeyPath> {
        if self.lost.is_empty() {
            return Vec::new();
        }
        let mut deleted = Vec::new();
        for table in &list.children {
            let Some(records) = table.child(RECORDS) else {
                continue;
            };
            for entry in &records.children {
                if entry.push || entry.value.as_deref() != Some(&[COMMIT_DELETED]) {
                    continue;
                }
                let path = vec![
                    table.segment.clone(),
                    RECORDS.to_vec(),
                    entry.segment.clone(),
                ];
                let key = (path, txn);
                if self.lost.contains_key(&key) {
                    deleted.push(key.0);
                }
            }
        }
        deleted
    }

    /// Forget the lost uploads of transaction `txn`, or of every
    /// transaction (`None`): op65 gave the transaction up.
    pub fn forget_lost_of(&mut self, txn: Option<u32>) {
        let mut freed = 0;
        self.lost.retain(|(_, lost), charge| {
            let keep = txn.is_some_and(|txn| *lost != txn);
            if !keep {
                freed += *charge;
            }
            keep
        });
        self.held.shrink_to(self.held.bytes().saturating_sub(freed));
    }

    /// The memory the staged records take, as [`memory`] counts it.
    pub fn held(&self) -> usize {
        self.held.bytes()
    }

    /// Take out the records op70's commit `list` names (`[T, 05, R]`) for
    /// its operation to own ([`crate::engine::CommitRecords`]). They stay
    /// charged to the area until [`TempArea::settle`] gives back what the
    /// commit took.
    ///
    /// The list may name a record more than once, out of key order, or not
    /// staged at all. Each named record is found as [`places`] finds it,
    /// and a table's are taken out together: the records after the first
    /// move once, where taking them out one at a time moved every later
    /// record each time (#693). Records before the first named one are not
    /// read.
    pub fn lend(&mut self, list: &OwnedNode) -> (Staged, Lent) {
        let mut named: BTreeMap<&[u8], Vec<&[u8]>> = BTreeMap::new();
        for table in &list.children {
            let Some(records) = table.child(RECORDS) else {
                continue;
            };
            named.entry(table.segment.as_slice()).or_default().extend(
                records
                    .children
                    .iter()
                    .map(|entry| entry.segment.as_slice()),
            );
        }
        let mut staged = Staged::new();
        let mut lent = Vec::new();
        for (table, mut names) in named {
            let Some(records) = self.root.at_mut(&[table, RECORDS]) else {
                continue;
            };
            names.sort_unstable();
            names.dedup();
            // The area's lists are in key order with each key once, as
            // `OwnedNode::put` keeps them: a name's place holds its record
            // or none does.
            let found: Vec<usize> = places(&records.children, names.iter().copied())
                .into_iter()
                .zip(&names)
                .filter(|&(place, name)| {
                    records
                        .children
                        .get(place)
                        .is_some_and(|record| record.segment == *name)
                })
                .map(|(place, _)| place)
                .collect();
            let (Some(&first), Some(&last)) = (found.first(), found.last()) else {
                continue;
            };
            // `extract_if` visits the span in order, moving each record it
            // keeps once.
            let mut found = found.into_iter().peekable();
            let mut place = first;
            let taken = records.children.extract_if(first..=last, |_| {
                let take = found.next_if_eq(&place).is_some();
                place += 1;
                take
            });
            for record in taken {
                let path = vec![table.to_vec(), RECORDS.to_vec(), record.segment.clone()];
                // About, not exactly: records staged inside another one
                // grow its child list, which counting it then includes.
                lent.push((path.clone(), memory(&record)));
                staged.insert(path, record);
            }
        }
        (staged, Lent(lent))
    }

    /// After the commit [`TempArea::lend`] lent to: the records it did not
    /// take (`unused`) go back where they were, and what those it took held
    /// is given back. Those of each list go back together ([`put_back`]).
    /// Those it took are recorded as lost unless it stored them (`taken`):
    /// called once the commit's outcome is known, its save done or taken
    /// back, so that each record it lent is either staged again, stored, or
    /// lost. Each one it stored is no longer lost to its transaction.
    pub fn settle(&mut self, lent: Lent, mut unused: Staged, taken: Taken) {
        let mut held = self.held.bytes();
        let mut back: BTreeMap<KeyPath, Vec<OwnedNode>> = BTreeMap::new();
        for (mut path, size) in lent.0 {
            let Some(mut record) = unused.remove(&path) else {
                held = held.saturating_sub(size);
                match taken {
                    Taken::Lost { txn } => {
                        let charge = lost_memory(&path).min(size);
                        held += charge;
                        if let Some(old) = self.lost.insert((path, txn), charge) {
                            held = held.saturating_sub(old);
                        }
                    }
                    Taken::Stored { txn } => {
                        if let Some(charge) = self.lost.remove(&(path, txn)) {
                            held = held.saturating_sub(charge);
                        }
                    }
                }
                continue;
            };
            if let Some(segment) = path.pop() {
                record.segment = segment;
                back.entry(path).or_default().push(record);
            }
        }
        for (parents, records) in back {
            let parents: Vec<&[u8]> = parents.iter().map(Vec::as_slice).collect();
            put_back(self.root.ensure(&parents), records);
        }
        self.held.shrink_to(held);
    }
}

/// The records [`TempArea::lend`] lent, in key order, with the memory each
/// held.
#[derive(Debug)]
pub struct Lent(Vec<(KeyPath, usize)>);

/// Where each of `keys`, in key order, is among `children`, in key order
/// with each key once, or would go: the index of the first child whose key
/// is not before it. A few keys among many children are found by a binary
/// search each, from the previous key's place on, which compares no more
/// than looking each one up; more keys by one walk through both, linear in
/// both (#693).
fn places<'k>(children: &[OwnedNode], keys: impl ExactSizeIterator<Item = &'k [u8]>) -> Vec<usize> {
    // A binary search compares about log2(n) + 1 times, the walk n + k.
    let search = children
        .len()
        .checked_ilog2()
        .map_or(1, |log| log as usize + 1);
    let search = keys.len().saturating_mul(search) < children.len();
    let mut at = 0;
    keys.map(|key| {
        let rest = children.get(at..).unwrap_or_default();
        at += if search {
            rest.partition_point(|child| child.segment.as_slice() < key)
        } else {
            rest.iter()
                .take_while(|child| child.segment.as_slice() < key)
                .count()
        };
        at
    })
    .collect()
}

/// Put `records`, no two with one key, among `list`'s children, which are
/// in key order with each key once: what [`OwnedNode::set_child`] does for
/// each in turn (a record replaces the child with its key), within the
/// room the list already has when the records came out of it (#693). Each
/// record's place is found as [`places`] finds it; the children from the
/// first place on move once, and those before it are not read, where
/// inserting the records one at a time moved every later child each time.
fn put_back(list: &mut OwnedNode, mut records: Vec<OwnedNode>) {
    if records.is_empty() {
        return;
    }
    list.push = true;
    records.sort_unstable_by(|a, b| a.segment.cmp(&b.segment));
    let children = &mut list.children;
    let at = places(children, records.iter().map(|r| r.segment.as_slice()));
    // Whether `record` takes the place of the child at `place`, which is
    // one of the first `kept` children: those that have not moved.
    let replaces = |children: &[OwnedNode], kept: usize, record: &OwnedNode, place: usize| {
        place < kept && children[place].segment == record.segment
    };
    let mut kept = children.len();
    let added = records
        .iter()
        .zip(&at)
        .filter(|&(record, &place)| !replaces(children, kept, record, place))
        .count();
    children.resize_with(kept + added, OwnedNode::default);
    // From the back, into the places made at the end, which lie between
    // `kept` and `end`, one for each record still to add: the children
    // after a record's place move once, together, past those places.
    let mut end = children.len();
    for (record, place) in records.into_iter().zip(at).rev() {
        let replacing = replaces(children, kept, &record, place);
        let after = place + usize::from(replacing);
        let (moving, free) = (kept - after, end - kept);
        if moving <= free {
            let (before, places) = children.split_at_mut(after + free);
            before[after..kept].swap_with_slice(&mut places[..moving]);
        } else {
            children[after..end].rotate_right(free);
        }
        kept = after;
        end = after + free;
        if replacing {
            children[place] = record;
        } else {
            end -= 1;
            children[end] = record;
        }
    }
}

/// The memory of the nodes `OwnedNode::put` creates for `path` below
/// `root`: those it does not have yet.
fn missing(root: &OwnedNode, path: &[&[u8]]) -> usize {
    let mut node = Some(root);
    path.iter()
        .map(|segment| {
            node = node.and_then(|n| n.child(segment));
            match node {
                Some(_) => 0,
                None => memory(&OwnedNode::list(segment.to_vec(), Vec::new())),
            }
        })
        .sum()
}

/// Why an uploaded list was not read or staged.
#[derive(Debug)]
pub enum StageError {
    /// The upload is not a slot list.
    Malformed(String),
    /// Reading or staging it would take more memory than was reserved for
    /// it, or than the client may still hold ([`crate::uploads`]).
    Full,
}

/// Read an uploaded slot list (op14's records, an op70 commit list, an
/// op13 subtree) into a tree, unless the tree would take more than `limit`
/// bytes of memory: what was reserved for it ([`crate::uploads`]). A list
/// of short keys takes tens of times its size as a tree, so it is refused
/// as it is read rather than after (`om_hbam::tree::read_owned`).
pub fn read_upload(payload: &[u8], limit: usize) -> Result<OwnedNode, StageError> {
    // FileMaker Pro sends op14's records closed by the destination's `40`,
    // without the `80` that opens it; the slot reader skips an `80` anyway.
    read_owned(SlotReader::new(payload), limit).map_err(|e| match e {
        om_hbam::Error::TooLarge { .. } => StageError::Full,
        e => StageError::Malformed(e.to_string()),
    })
}

/// op14: unpack an uploaded slot list into a file's temporary area under
/// `dest` (write-path.md 3.3), reading it within what `reading` reserved
/// and moving what the staged records take from it into the area's charge.
/// When it does not fit, the area is left as it was. Returns how many
/// records it held.
pub fn stage_upload(
    area: &mut TempArea,
    dest: &KeyPath,
    payload: &[u8],
    reading: &mut Charge,
) -> Result<usize, StageError> {
    let records = match read_upload(payload, reading.bytes()) {
        Ok(tree) => tree.children,
        Err(StageError::Malformed(e)) => {
            return Err(StageError::Malformed(format!(
                "upload is not a slot list: {e}"
            )))
        }
        Err(full) => return Err(full),
    };
    let parents: Vec<&[u8]> = dest.iter().map(Vec::as_slice).collect();
    // The destination's nodes the area lacks, and the records, less those
    // they replace.
    let created = missing(&area.root, &parents);
    let existing = area.root.at(&parents);
    let (added, replaced) = records
        .iter()
        .fold((created, 0), |(added, replaced), record| {
            let old = existing.and_then(|parent| parent.child(&record.segment));
            (added + memory(record), replaced + old.map_or(0, memory))
        });
    // The destination's new nodes are not in the tree that was read: what
    // they add beyond the reservation is reserved now.
    let needed = added.saturating_sub(replaced);
    if needed > reading.bytes() && !reading.grow(needed - reading.bytes()) {
        return Err(StageError::Full);
    }
    let before = area.held();
    let mut held = before + created;
    let count = records.len();
    for record in records {
        let segment = record.segment.clone();
        let mut path = parents.clone();
        path.push(&segment);
        held += memory(&record);
        if let Some(old) = area.root.remove(&path) {
            held = held.saturating_sub(memory(&old));
        }
        area.root.put(&path, record);
    }
    // At most `needed`: a record the upload holds twice replaces itself.
    if held > before {
        reading.move_into(&mut area.held, held - before);
    } else {
        area.held.shrink_to(held);
    }
    Ok(count)
}

/// op70: commit the listed records the session staged (`staged`, lent by
/// its temporary area) into the file (write-path.md 3.4, 5). It stores
/// every record it names or none: each is checked under the write lock
/// before anything is written ([`unstorable`], as [`commit_records`] checks
/// a server script's), and a commit naming one it cannot store (a table the
/// file does not have, a record another lock user holds, rather than
/// half-applied as FileMaker Server does, a new record whose id was not
/// issued or a record already has, so it never replaces one, a staged
/// record whose modification count is not a count, 5.4) is refused whole
/// as [`CommitError::Refused`], its staged records left staged. So is a
/// commit naming a record whose upload an earlier commit of its
/// transaction took and could not save, or a new record with nothing
/// uploaded ([`unstorable`]); a record named in the edit form with nothing
/// staged otherwise asks for nothing, as the deletion of one that is not
/// there does. The commit counts once the engine saved it:
/// when it cannot be, every record is put back, the records stay locked
/// and the save's error is returned as [`CommitError::NotSaved`], which
/// fails the op70; the uploads it took are then lost, and the connection
/// records them as such ([`TempArea::settle`]). `account` and `access` are
/// the account the session logged in as and its privilege set then.
/// Returns the reply, with the staged records the commit did not take, and
/// the changes applied.
pub(crate) fn commit(
    op: CommitRecords,
    file: &str,
    tx: &mut Transaction<'_>,
    locks: &mut Locks<'_>,
    environment: &dyn Environment,
) -> (CommitReply, Vec<Change>) {
    let CommitRecords {
        user,
        account,
        access,
        list,
        mut staged,
        lost,
        withheld,
    } = op;
    // A file found read-only here, under the write lock (it can become so
    // after the request was admitted), takes nothing of the commit: the
    // staged records go back to the session, as a refusal at admission
    // leaves them, and the commit is answered as not stored.
    if tx.is_read_only() {
        let refused = CommitError::NotSaved(
            "commit refused: the file is hosted read-only; nothing was taken from staging".into(),
        );
        return (
            CommitReply {
                result: Err(refused),
                unused: staged,
            },
            Vec::new(),
        );
    }
    let mut record_environment = || crate::recalc::record_environment_in(&account, environment);
    let derived = tx.derived();
    let refused = {
        let view: &dyn View = tx;
        refused_action(
            view,
            &derived,
            &staged,
            &list,
            &access,
            &mut record_environment,
            &withheld,
        )
    };
    let unstored = match refused {
        Ok(Some((table, action))) => Some(CommitError::Refused(format!(
            "commit refused: the account's privilege set does not allow {action:?} of a record of \
             table {table:02x?}"
        ))),
        Ok(None) => match unstorable(user, locks, &staged, &lost, &list, tx, &derived) {
            Ok(Some(why)) => Some(CommitError::Refused(format!(
                "commit refused: {why}; nothing was written, and the staged records stay staged"
            ))),
            Ok(None) => None,
            Err(error) => Some(read_failed(&error)),
        },
        Err(error) => Some(read_failed(&error)),
    };
    if let Some(refused) = unstored {
        return (
            CommitReply {
                result: Err(refused),
                unused: staged,
            },
            Vec::new(),
        );
    }
    // A field without access keeps its stored value whatever an edit
    // uploads for it: the client never had it (`views::keep_hidden`).
    let hidden = crate::views::hidden_fields(&derived, &access);
    tx.begin_commit();
    let written = tx.guarded(|tx| {
        let mut writes = RecordWrites::default();
        let (changes, failed) = commit_list(
            file,
            user,
            locks,
            &mut staged,
            &list,
            tx,
            &hidden,
            &mut writes,
        );
        match failed.and_then(|()| writes.finish(tx)) {
            Ok(()) => Ok(changes),
            // Nothing written or refused yet, as the journal says:
            // refused as `unstorable` refuses a commit, every upload still
            // staged.
            Err(error) if !tx.past_first_write() => {
                tx.withdraw_commit();
                Err(read_failed(&error))
            }
            Err(error) => {
                tx.refuse(format!("a read of the file failed: {error}"));
                Ok(changes)
            }
        }
    });
    let changes = match written {
        Ok(changes) => changes,
        Err(refused) => {
            return (
                CommitReply {
                    result: Err(refused),
                    unused: staged,
                },
                Vec::new(),
            )
        }
    };
    for change in &changes {
        locks.release_once_stored(change.path.clone(), user);
        tx.once_stored(change_line(file, "", change));
    }
    (
        CommitReply {
            result: Ok(()),
            unused: staged,
        },
        changes,
    )
}

/// A commit refused before its first write because a read of the file
/// failed (the file engine's reads never fail): refused as [`unstorable`]
/// refuses one, nothing written and the staged records left staged. Before
/// the first write is decided by what the transaction's journal holds
/// ([`Transaction::past_first_write`]), wherever the read is: in the checks
/// before the commit begins, or among its writes before the first. A
/// record whose write was refused counts as a write: the commit is then
/// taken back with the refusal's reason, as a refused write's is.
/// OpenMaker's own rule: FileMaker has no such failure to compare.
fn read_failed(error: &om_hbam::Error) -> CommitError {
    CommitError::Refused(format!(
        "commit refused: a read of the file failed ({error}); nothing was written, and the staged \
         records stay staged"
    ))
}

/// Why an op70 [`commit`] wrote nothing, each with its log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitError {
    /// The account's privilege set refuses a record's action, or a record
    /// the commit names cannot be stored ([`unstorable`]). Nothing was
    /// written.
    Refused(String),
    /// The file could not be saved: the commit was taken back and its
    /// records stay locked; or the save could not be confirmed on disk,
    /// and the file, which keeps the commit, takes no more changes.
    NotSaved(String),
}

/// The first record of commit `list` whose action the account's set
/// `access` refuses, with its table: decided by what `store` holds under
/// the write lock, as [`commit_list`] writes it. Only an entry marked new
/// creates a record; an entry in the edit form for a record that does not
/// exist creates nothing and is refused by [`unstorable`], so it has no
/// action to check here; a deletion of one that does not exist writes
/// nothing. An action limited by a formula is decided by
/// the formula on the record: the stored one for an edit or a deletion,
/// the uploaded one in `staged` for a new record (which state FileMaker
/// evaluates is unmeasured); a formula that cannot be built or evaluated
/// refuses. An edit of a stored record its view formula is not true on is
/// refused too, as the client never had that record's values. The
/// formulas read the account's `environment`, made the first time a record
/// is checked.
fn refused_action(
    view: &dyn View,
    derived: &crate::derived::Derived,
    staged: &Staged,
    list: &OwnedNode,
    access: &om_data::host::security::SetAccess,
    environment: &mut dyn FnMut() -> om_data::rules::RecordEnvironment,
    withheld: &crate::views::Withheld,
) -> Result<Option<(Vec<u8>, om_data::host::security::RecordAction)>, om_hbam::Error> {
    use om_data::host::security::RecordAction;
    let mut made = None;
    for table in &list.children {
        let t = table.segment.as_slice();
        let Some(records) = table.child(RECORDS) else {
            continue;
        };
        for entry in &records.children {
            let path: [&[u8]; 3] = [t, RECORDS, &entry.segment];
            let exists = match serial::decode(&entry.segment) {
                Some(id) => view.node(&[t, RECORDS, &serial::encode(id)])?.is_some(),
                None => false,
            };
            let marked_new = !entry.push && entry.value.as_deref() == Some(&[COMMIT_NEW]);
            let action = if !entry.push && entry.value.as_deref() == Some(&[COMMIT_DELETED]) {
                if !exists {
                    continue;
                }
                RecordAction::Delete
            } else if exists {
                RecordAction::Edit
            } else if marked_new {
                RecordAction::Create
            } else {
                // An edit of a record that is not there ([`unstorable`]).
                continue;
            };
            let record_environment = made.get_or_insert_with(&mut *environment);
            // An edit of a record the account may not view, or that this
            // session was ever served without its values, whatever its edit
            // access: the client may hold that record without its values
            // (`views::ViewFilter`), so its upload, which replaces the
            // stored record, would erase them (#670). Being viewable now is
            // not enough: a formula may have turned true since the download.
            if action == RecordAction::Edit && withheld.contains(t, &entry.segment) {
                return Ok(Some((t.to_vec(), action)));
            }
            if action == RecordAction::Edit {
                use om_data::host::security::RecordView;
                let viewable = match access.record_view(t) {
                    RecordView::All => true,
                    RecordView::Never => false,
                    RecordView::Where(code) => match view.subtree(&path, NO_LIMIT)? {
                        Some(record) => crate::derived::record_limit(view, derived, t, code)?
                            .is_ok_and(|limit| {
                                limit.allows(&crate::recalc::texts(&record), record_environment)
                            }),
                        None => false,
                    },
                };
                if !viewable {
                    return Ok(Some((t.to_vec(), action)));
                }
            }
            if access.may(t, action) {
                continue;
            }
            let Some(code) = access.limit(t, action) else {
                return Ok(Some((t.to_vec(), action)));
            };
            let stored;
            let record = match action {
                RecordAction::Create => {
                    staged.get(&vec![t.to_vec(), RECORDS.to_vec(), entry.segment.clone()])
                }
                _ => {
                    stored = view.subtree(&path, NO_LIMIT)?;
                    stored.as_deref()
                }
            };
            let allowed = match record {
                Some(record) => {
                    crate::derived::record_limit(view, derived, t, code)?.is_ok_and(|limit| {
                        limit.allows(&crate::recalc::texts(record), record_environment)
                    })
                }
                None => false,
            };
            if !allowed {
                return Ok(Some((t.to_vec(), action)));
            }
        }
    }
    Ok(None)
}

/// Why commit `list` cannot store every record it names, checked before
/// [`commit_list`] writes any: the first entry it would have to leave out
/// (see [`commit`]). The deletion of a record that is not there asks for
/// nothing and passes. An entry other than a deletion with nothing staged
/// for it is refused when its upload was taken by an earlier commit of the
/// same transaction whose save failed (`lost`, [`TempArea::settle`]):
/// answered done, the same commit sent again would say stored what is not
/// (#839 of github.com/OpenMaker-Dev/openmaker); and when it is marked new,
/// asking for a record nothing makes. An entry in the edit form with
/// nothing staged otherwise asks for nothing and passes, as before: what
/// FileMaker Server answers such an entry, and what FileMaker Pro sends
/// when it leaves a record it locked unchanged, are unmeasured
/// (docs/server-storage.md 5). Only an entry marked new (`01`) creates a
/// record, and only one whose id was issued and is free; an entry in the
/// edit form for a record the file does not hold is refused, whatever its
/// id (#840 of github.com/OpenMaker-Dev/openmaker: OpenMaker's choice until
/// FileMaker Server is measured, write-path.md 3.4). It never brings back a
/// record another session deleted, nor plants a record under an id an
/// honest client's later new record would get.
fn unstorable(
    user: LockUser,
    locks: &mut Locks<'_>,
    staged: &Staged,
    lost: &BTreeSet<KeyPath>,
    list: &OwnedNode,
    view: &dyn View,
    derived: &crate::derived::Derived,
) -> Result<Option<String>, om_hbam::Error> {
    for table in &list.children {
        let t = table.segment.as_slice();
        let Some(records) = table.child(RECORDS) else {
            continue;
        };
        for entry in &records.children {
            let path = vec![t.to_vec(), RECORDS.to_vec(), entry.segment.clone()];
            let id = serial::decode(&entry.segment).filter(|_| derived.has_table(t));
            let held = |id: u64| -> Result<bool, ReadError> {
                Ok(view.node(&[t, RECORDS, &serial::encode(id)])?.is_some())
            };
            let value = entry.value.as_deref();
            if !entry.push && value == Some(&[COMMIT_DELETED]) {
                let Some(id) = id else {
                    continue;
                };
                if !held(id)? {
                    continue;
                }
                if locks.held_by_other(&path, user) {
                    return Ok(Some(format!(
                        "another session holds record {id}, to be deleted"
                    )));
                }
                continue;
            }
            let Some(record) = staged.get(&path) else {
                // Nothing staged asks for nothing, as on main before #839 of
                // github.com/OpenMaker-Dev/openmaker, but for two entries:
                // one whose upload an earlier commit of this transaction
                // took and could not save, which answered done would say
                // stored what is not, and one marked new, which asks for a
                // record that nothing makes, so that done cannot be true
                // (OpenMaker's choice; FileMaker Server unmeasured).
                if lost.contains(&path) {
                    return Ok(Some(match id {
                        Some(id) => format!(
                            "record {id}'s upload was taken by an earlier commit of this session \
                             whose save failed; it must be uploaded again"
                        ),
                        None => format!(
                            "{path:02x?}'s upload was taken by an earlier commit of this session \
                             whose save failed; it must be uploaded again"
                        ),
                    }));
                }
                if !entry.push && value == Some(&[COMMIT_NEW]) {
                    return Ok(Some(match id {
                        Some(id) => format!(
                            "new record {id} was named with no upload; a commit creates a record \
                             only from its upload"
                        ),
                        None => format!(
                            "{path:02x?} was named as a new record with no upload; a commit \
                             creates a record only from its upload"
                        ),
                    }));
                }
                continue;
            };
            let Some(id) = id else {
                return Ok(Some(format!(
                    "{path:02x?} is no record of a table the file has"
                )));
            };
            if locks.held_by_other(&path, user) {
                return Ok(Some(format!("another session holds record {id}")));
            }
            if !entry.push && value == Some(&[COMMIT_NEW]) {
                if id > last_issued(view, t)? {
                    return Ok(Some(format!("new record {id} is past the last issued id")));
                }
                if held(id)? {
                    return Ok(Some(format!("new record {id}: a record has that id")));
                }
            } else if !held(id)? {
                return Ok(Some(format!(
                    "record {id} is not in the file: an edit creates no record (deleted, or \
                     never created)"
                )));
            }
            if !modcount::counted(record) {
                return Ok(Some(format!("record {id}'s modification count is not one")));
            }
        }
    }
    Ok(None)
}

/// op70's writes of the records `list` names (see [`commit`]), taking them
/// out of `staged`, through `writes`; an edited record keeps its stored
/// values of the `hidden` fields. Every entry passed [`unstorable`]: what
/// it leaves out below asked for nothing. Returns the changes made, and a
/// read that failed, which ends the writes: a record taken out of `staged`
/// and not written goes back while the commit has written nothing, so that
/// a refusal then leaves every upload staged.
#[allow(clippy::too_many_arguments)]
fn commit_list(
    file: &str,
    user: LockUser,
    locks: &mut Locks<'_>,
    staged: &mut Staged,
    list: &OwnedNode,
    tx: &mut Transaction<'_>,
    hidden: &crate::views::HiddenFields,
    writes: &mut RecordWrites,
) -> (Vec<Change>, Result<(), om_hbam::Error>) {
    let mut changes = Vec::new();
    let derived = tx.derived();
    for table in &list.children {
        let t = table.segment.as_slice();
        let Some(records) = table.child(RECORDS) else {
            continue;
        };
        for entry in &records.children {
            let path = vec![t.to_vec(), RECORDS.to_vec(), entry.segment.clone()];
            match commit_entry(
                file, user, locks, staged, tx, hidden, writes, &derived, entry, &path,
            ) {
                Ok(Some(code)) => changes.push(Change {
                    path,
                    code: code | attention::RECORD,
                }),
                Ok(None) => {}
                Err(error) => return (changes, Err(error)),
            }
        }
    }
    (changes, Ok(()))
}

/// One entry of [`commit_list`], record `path`: the attention code of the
/// change it made, `None` for none.
#[allow(clippy::too_many_arguments)]
fn commit_entry(
    file: &str,
    user: LockUser,
    locks: &mut Locks<'_>,
    staged: &mut Staged,
    tx: &mut Transaction<'_>,
    hidden: &crate::views::HiddenFields,
    writes: &mut RecordWrites,
    derived: &crate::derived::Derived,
    entry: &OwnedNode,
    path: &[Vec<u8>],
) -> Result<Option<u32>, om_hbam::Error> {
    let t = path[0].as_slice();
    let Some(id) = serial::decode(&entry.segment).filter(|_| derived.has_table(t)) else {
        warn!("{file:?}: commit of unknown record {path:02x?}");
        return Ok(None);
    };
    if locks.held_by_other(path, user) {
        warn!("{file:?}: commit of record {id} refused: another session holds it");
        return Ok(None);
    }
    let held = |tx: &Transaction<'_>| -> Result<bool, ReadError> {
        Ok(tx.node(&[t, RECORDS, &serial::encode(id)])?.is_some())
    };
    let value = entry.value.as_deref();
    if !entry.push && value == Some(&[COMMIT_DELETED]) {
        if !held(tx)? {
            return Ok(None);
        }
        writes.write(tx, t, id, None)?;
        return Ok(Some(attention::DELETE));
    }
    let new = !entry.push && value == Some(&[COMMIT_NEW]);
    if !new && !held(tx)? {
        warn!("{file:?}: commit of an edit of record {id}, which is not there, refused");
        return Ok(None);
    }
    if new && id > last_issued(tx, t)? {
        warn!("{file:?}: commit of new record {id} beyond the last issued id refused");
        return Ok(None);
    }
    if new && held(tx)? {
        warn!("{file:?}: commit of new record {id} refused: a record has that id");
        return Ok(None);
    }
    let Some(mut record) = staged.remove(path) else {
        warn!("{file:?}: commit of record {id} skipped: nothing is staged for it");
        return Ok(None);
    };
    if !modcount::counted(&record) {
        warn!("{file:?}: commit of record {id} refused: its modification count is not one");
        return Ok(None);
    }
    // The upload as it came, to go back to `staged` if a read fails before
    // the commit's first write (`commit`): copied only until then.
    let upload = (!tx.past_first_write()).then(|| record.clone());
    let written = (|| {
        if let Some(fields) = hidden.get(t) {
            let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
            if let Some(stored) = tx.subtree(&segments, NO_LIMIT)? {
                let stored = stored.into_owned();
                crate::views::keep_hidden(&mut record, &stored, fields);
            }
        }
        writes.write(tx, t, id, Some(record))
    })();
    if let Err(error) = written {
        if let Some(upload) = upload.filter(|_| !tx.past_first_write()) {
            staged.insert(path.to_vec(), upload);
        }
        return Err(error);
    }
    // An edit is of a record there, a new record of none: both were read
    // just above, and nothing was written since.
    Ok(Some(if new {
        attention::ADD
    } else {
        attention::MODIFY
    }))
}

/// The log line of a committed change of a record of `file` (`by` names a
/// script's).
fn change_line(file: &str, by: &str, change: &Change) -> String {
    let done = match change.code & !attention::RECORD {
        attention::ADD => "created",
        attention::MODIFY => "modified",
        _ => "deleted",
    };
    let id = change
        .path
        .get(2)
        .and_then(|r| serial::decode(r))
        .unwrap_or(0);
    let table = change.path.first().map_or(&[][..], Vec::as_slice);
    format!("{file:?}: {by}{done} record {id} of table {table:02x?}")
}

/// One record of a server script's commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordWrite {
    pub table: u64,
    pub id: u64,
    /// The whole record as it will be stored; `None` deletes it.
    pub record: Option<OwnedNode>,
    /// Created since the file last saw it (its id reserved by op71).
    pub new: bool,
    /// Container data the script set, by cell: stored in the table's
    /// library with the commit, the cell then naming its member
    /// (containers.md 1.4, 3.4).
    pub uploads: Vec<(u64, BinaryData)>,
}

/// A server script's commit ([`crate::engine::CommitScriptRecords`]), as
/// one commit (write-path.md 3.4, 5) under one hold of the store and of the
/// lock table, taken from its start: every record is checked first (its
/// table exists, no other lock user holds it, a new record's id was issued
/// and is free, a changed or deleted record still exists, its modification
/// count is a count, [`modcount::counted`]) and nothing is written unless
/// all pass. The engine saves the commit (`Hosted::save_change`); when it
/// cannot, the records are put back and the commit fails with the save's
/// FileMaker error ([`crate::hosting::save_error`]), the records still
/// locked. Otherwise their locks are released, as op70 releases them. A
/// new container member's unique id comes from `environment`. Returns the
/// result, a FileMaker error and why, and the changes to tell the other
/// clients of.
pub(crate) fn commit_records(
    op: CommitScriptRecords,
    file: &str,
    tx: &mut Transaction<'_>,
    locks: &mut Locks<'_>,
    environment: &dyn Environment,
) -> (Result<(), (u32, String)>, Vec<Change>) {
    let CommitScriptRecords {
        user,
        records,
        bulk_delete,
    } = op;
    locks.hold();
    let path = |r: &RecordWrite| {
        vec![
            uint_segment(r.table),
            RECORDS.to_vec(),
            serial::encode(r.id),
        ]
    };
    let refused = |code: u32, reason: String| (Err((code, reason)), Vec::new());
    let derived = tx.derived();
    for record in &records {
        let path = path(record);
        let table = &path[0];
        if !derived.has_table(table) {
            return refused(TABLE_MISSING, format!("no table {table:02x?}"));
        }
        if locks.held_by_other(&path, user) {
            return refused(
                u32::from(RECORD_IN_USE),
                format!("another session holds record {}", record.id),
            );
        }
        // A read of the file that fails refuses the commit before it
        // writes anything, with 802, as a failed read ends a script run
        // (docs/server-storage.md 5, "A read that fails ends the run"):
        // OpenMaker's own rule, the file engine's reads never fail.
        let read = |error: ReadError| (802, format!("a read of the file failed: {error}"));
        let exists = match tx.node(&[table, RECORDS, &path[2]]) {
            Ok(head) => head.is_some(),
            Err(error) => return (Err(read(error)), Vec::new()),
        };
        let last = match last_issued(tx, table) {
            Ok(last) => last,
            Err(error) => return (Err(read(error)), Vec::new()),
        };
        if record.new && (exists || record.id > last) {
            return refused(
                UNAVAILABLE,
                format!("record {} was not reserved", record.id),
            );
        }
        if !record.new && !exists {
            return refused(RECORD_MISSING, format!("record {} is gone", record.id));
        }
        if record
            .record
            .as_ref()
            .is_some_and(|r| !modcount::counted(r))
        {
            return refused(
                UNAVAILABLE,
                format!("record {}'s modification count is not one", record.id),
            );
        }
    }
    let tables: std::collections::BTreeSet<u64> = records.iter().map(|r| r.table).collect();
    // The commit is saved even when it writes nothing, as it always was,
    // unless a read fails before its first write, which refuses it.
    tx.begin_commit();
    let written = tx.guarded(|tx| {
        let mut writes = RecordWrites::default();
        let (changes, failed) = write_records(tx, records, environment, &mut writes);
        let done = failed.and_then(|()| {
            writes.release_deleted_record_containers(tx)?;
            // Delete All Records and Truncate Table that leave a table
            // empty take its library with them.
            if bulk_delete {
                for table in &tables {
                    writes.drop_emptied_library(tx, &uint_segment(*table))?;
                }
            }
            writes.finish(tx)
        });
        match done {
            Ok(()) => Ok(changes),
            // Nothing written or refused yet, as the journal says:
            // refused with 802, as a read that fails before the commit
            // begins refuses it.
            Err(error) if !tx.past_first_write() => {
                tx.withdraw_commit();
                Err((802, format!("a read of the file failed: {error}")))
            }
            // A read that fails once the commit wrote refuses it: the
            // engine takes it back, and the step fails with the save's
            // error.
            Err(error) => {
                tx.refuse(format!("a read of the file failed: {error}"));
                Ok(changes)
            }
        }
    });
    let changes = match written {
        Ok(changes) => changes,
        Err(refused) => return (Err(refused), Vec::new()),
    };
    for change in &changes {
        locks.release_once_stored(change.path.clone(), user);
        tx.once_stored(change_line(file, "script ", change));
    }
    (Ok(()), changes)
}

/// The writes of [`commit_records`], checked, through `writes`; a read
/// that failed ends them.
fn write_records(
    tx: &mut Transaction<'_>,
    records: Vec<RecordWrite>,
    environment: &dyn Environment,
    writes: &mut RecordWrites,
) -> (Vec<Change>, Result<(), om_hbam::Error>) {
    let path = |r: &RecordWrite| {
        vec![
            uint_segment(r.table),
            RECORDS.to_vec(),
            serial::encode(r.id),
        ]
    };
    let mut unique_id = || {
        let mut id = [0u8; 16];
        environment.fill_random(&mut id);
        id
    };
    let mut changes = Vec::with_capacity(records.len());
    for mut record in records {
        let path = path(&record);
        let code = match (&record.record, record.new) {
            (None, _) => attention::DELETE,
            (Some(_), true) => attention::ADD,
            (Some(_), false) => attention::MODIFY,
        };
        let written = (|| -> Result<(), om_hbam::Error> {
            // Data the script put into container fields goes into the
            // library, as op88 stores a client's (counting the reference),
            // and the cell names its member.
            let mut counted = Vec::new();
            if let Some(node) = record.record.as_mut() {
                for (cell, data) in std::mem::take(&mut record.uploads) {
                    let member = writes.store_container(tx, &path[0], data, &mut unique_id)?;
                    let reference = om_data::containers::reference_text(&member);
                    node.set_child(om_scripts::text_node(&uint_segment(cell), &reference));
                    counted.push(member);
                }
            }
            // The record's container references, counted as FileMaker Pro's
            // op87 counts a client's: a deleted record releases its values,
            // a new one takes a reference to those it copied.
            let old = match record.new {
                true => None,
                false => tx
                    .subtree(&[&path[0], RECORDS, &path[2]], NO_LIMIT)?
                    .map(std::borrow::Cow::into_owned),
            };
            writes.count_containers(
                tx,
                &path[0],
                old.as_ref(),
                record.record.as_ref(),
                &counted,
            )?;
            writes.write(tx, &path[0], record.id, record.record.take())?;
            Ok(())
        })();
        if let Err(error) = written {
            return (changes, Err(error));
        }
        changes.push(Change {
            path,
            code: code | attention::RECORD,
        });
    }
    (changes, Ok(()))
}

/// Queue a notification of each change for every other connection
/// registered on the file (write-path.md 6.2-6.3).
pub fn notify(hosted: &Hosted, mailboxes: &Mailboxes, from: u32, changes: &[Change]) {
    let registrations = hosted.registrations();
    for change in changes {
        for reg in registrations
            .iter()
            .filter(|r| r.connection != from && r.mask & change.code != 0)
        {
            mailboxes.post(
                reg.connection,
                Queued {
                    file: hosted.id,
                    address: reg.address,
                    client_file: reg.client_file,
                    code: change.code,
                    path: change.path.clone(),
                },
            );
        }
    }
}

/// The refusal of a lock that would take a connection past [`MAX_LOCKS`]:
/// a lock conflict with the requesting session itself, which the client
/// reports as it reports any other (write-path.md 4.2).
fn over_cap(file: &str, holder: &str, path: &[Vec<u8>]) -> LockReply {
    warn!(
        "{file:?}: lock of {path:02x?} refused: {holder} holds {MAX_LOCKS} locks, the most a \
         connection may"
    );
    LockReply::Refused {
        status: LOCK_CONFLICT,
        conflict: Conflict {
            self_conflict: true,
            users: holder.to_string(),
        },
    }
}

/// op60: take a lock without waiting, answering with the locked node's
/// modification count `view` reads when asked (write-path.md 4.2,
/// schema-path.md 4.1). The grant is framed before the lock is taken, so a
/// lock is only held by a client the reply tells of it: a grant that cannot
/// be framed (a count longer than 255 bytes, which [`mod_count`] does not
/// return) is refused with error 3 and takes nothing. A new lock
/// is refused when `room`, the locks the connection may still take
/// ([`MAX_LOCKS`]), is 0.
pub(crate) fn lock(op: TakeLock, file: &str, view: &dyn View, locks: &mut Locks<'_>) -> LockReply {
    let TakeLock {
        user,
        holder,
        request: req,
        room,
    } = op;
    let unavailable = || LockReply::Refused {
        status: LOCK_UNAVAILABLE,
        conflict: Conflict {
            self_conflict: false,
            users: String::new(),
        },
    };
    let mod_count = match req.want_mod_count.then(|| mod_count(view, file, &req.path)) {
        None => None,
        Some(Ok(count)) => Some(count),
        Some(Err(error)) => {
            warn!(
                "{file:?}: lock of {:02x?} refused: its modification count cannot be read: \
                 {error}",
                req.path
            );
            return unavailable();
        }
    };
    let granted = LockReply::Granted { mod_count };
    if let Err(e) = granted.to_result() {
        warn!(
            "{file:?}: lock of {:02x?} refused: its modification count cannot be sent: {e}",
            req.path
        );
        return unavailable();
    }
    if room == 0 && !locks.holds(&req.path, user, req.lock_type) {
        return over_cap(file, &holder, &req.path);
    }
    match locks.lock(&req.path, user, req.lock_type, &holder) {
        Ok(()) => granted,
        Err(conflict) => LockReply::Refused {
            status: LOCK_CONFLICT,
            conflict,
        },
    }
}

/// The modification count of the node at `path` as op60 returns it: its
/// `fc` child, `01 00` when it has none, empty when the node does not
/// exist. A record (`[T, 05, R]`, write-path.md 4.2, 5.4), a layout or a
/// catalog index alike (schema-path.md 4.1). An `fc` that is not a count
/// (`modcount::is_count`: a file written before commits were checked, or
/// by another program) is `01 00` too, the 0 the server's scripts read for
/// it; so the value is at most 10 bytes and op60's reply can always carry
/// it.
fn mod_count(view: &dyn View, file: &str, path: &[Vec<u8>]) -> Result<Vec<u8>, ReadError> {
    let mut segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
    if view.node(&segments)?.is_none() {
        return Ok(Vec::new());
    }
    segments.push(&[modcount::MOD_COUNT]);
    let Some(count) = view.node(&segments)? else {
        return Ok(modcount::key_string(0));
    };
    match count.value.filter(|_| !count.list) {
        Some(value) if modcount::parse(&value).is_some() => Ok(value.into_owned()),
        _ => {
            warn!(
                "{file}: {path:02x?} holds a modification count that is not one; reported as none"
            );
            Ok(modcount::key_string(0))
        }
    }
}

/// op61: change the type of a lock the transaction holds, as Manage
/// Database does to replace a catalog (schema-path.md 4.2). One it does not
/// hold is taken, unless `room` is 0 ([`lock`]).
pub(crate) fn upgrade(op: UpgradeLock, file: &str, locks: &mut Locks<'_>) -> LockReply {
    let UpgradeLock {
        user,
        holder,
        request: req,
        room,
    } = op;
    let held = [req.current_type, req.new_type]
        .into_iter()
        .any(|lock_type| locks.holds(&req.path, user, lock_type));
    if room == 0 && !held {
        return over_cap(file, &holder, &req.path);
    }
    match locks.upgrade(&req.path, user, req.current_type, req.new_type, &holder) {
        Ok(()) => LockReply::Granted { mod_count: None },
        Err(conflict) => LockReply::Refused {
            status: LOCK_CONFLICT,
            conflict,
        },
    }
}

/// Whether an attention code names a change, and nothing else: its low byte
/// a scope from a record (1) to a layout object (7), its other bits only
/// add, modify and delete (write-path.md 6.2). Session events (a message,
/// closing a file, disconnecting) and the host serial, local and logout
/// flags are not changes a client may announce to the others.
fn names_a_change(code: u32) -> bool {
    let kinds = attention::ADD | attention::MODIFY | attention::DELETE;
    (1..=7).contains(&(code & 0xff)) && code & !(kinds | 0xff) == 0
}

/// op62: release one lock. A release with an attention code naming a change
/// ([`names_a_change`]) tells the other clients registered on the file,
/// which the returned change is for: Manage Database releases each catalog
/// it saved with `2` and the tables whose fields changed with `0x201`
/// (schema-path.md 9). Only a release of a lock the transaction held tells
/// anyone, so one op62 makes each other client receive at most one
/// notification, about a path the sender had locked, no longer than a key
/// (255 bytes). FileMaker Pro also sends op62 with an empty path to end a
/// notification lock, which needs nothing here.
pub(crate) fn unlock(op: ReleaseLock, locks: &mut Locks<'_>) -> Vec<Change> {
    let ReleaseLock {
        connection,
        request: req,
    } = op;
    if req.path.is_empty() {
        return Vec::new();
    }
    let user = LockUser {
        connection,
        txn: req.txn,
    };
    let released = locks.unlock(&req.path, user, req.lock_type);
    if released && names_a_change(req.attention_mask) {
        return vec![Change {
            path: req.path,
            code: req.attention_mask,
        }];
    }
    Vec::new()
}

/// op65: release a transaction's locks, or all of the connection's.
pub(crate) fn kill_all_locks(op: ReleaseLocks, locks: &mut Locks<'_>) {
    let ReleaseLocks {
        connection,
        request: req,
    } = op;
    if req.all {
        locks.release_connection(connection);
    } else {
        locks.release_txn(LockUser {
            connection,
            txn: req.txn,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #670: #137's `limited` set (`[23, 2, 5, 4]`) with its edit limit
    /// lifted, so Contacts' records are viewable only where First Name =
    /// "Allowed" and editable outright. An edit of "Denied", whose values
    /// the client never had, is refused; one of "Allowed" is not, unless
    /// the session was served "Allowed" without its values (as when the
    /// formula was not true then).
    #[test]
    #[ignore = "requires the FileMaker-made fixture of #137 (OM_CUSTOM_SETS_FIXTURE, or re/work/137-custom-sets/Contacts-custom.fmp12; not in git)"]
    fn an_edit_of_a_record_the_account_may_not_view_is_refused() {
        use om_data::host::privilege_set::Allow;
        use om_data::host::security::{set_access, RecordAction, SetAccess};
        let path = std::env::var_os("OM_CUSTOM_SETS_FIXTURE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../re/work/137-custom-sets/Contacts-custom.fmp12")
            });
        let file = om_hbam::HbamFile::open(&path).unwrap();
        let store = crate::store::Store::load(&file, "Contacts-custom.fmp12").unwrap();
        let view = store.tree_view();
        let derived = store.derived().clone();
        let refused_action = |staged: &Staged,
                              list: &OwnedNode,
                              access: &SetAccess,
                              environment: &mut dyn FnMut()
            -> om_data::rules::RecordEnvironment,
                              withheld: &crate::views::Withheld| {
            super::refused_action(&view, &derived, staged, list, access, environment, withheld)
                .unwrap()
        };
        let sets = file.subtree(&[&[23], &[2], &[5]]).unwrap().unwrap();
        let SetAccess::Custom(mut rules) = set_access(sets.child(&[4]).unwrap()).unwrap() else {
            panic!("`limited` is a custom set");
        };
        let contacts = uint_segment(0x8002);
        rules.tables.get_mut(&contacts).unwrap().actions.edit = Allow::Yes;
        let access = SetAccess::Custom(rules);
        let staged = Staged::new();
        let mut environment =
            || crate::recalc::record_environment("limited", crate::recalc::random_uuid());
        let mut refused = std::collections::BTreeMap::new();
        let mut was_withheld = crate::views::Withheld::default();
        for record in &store.node(&[&contacts, RECORDS]).unwrap().children {
            let first_name = crate::recalc::texts(record).remove(&1).unwrap_or_default();
            let entry = OwnedNode {
                segment: record.segment.clone(),
                value: Some(Vec::new()),
                ..OwnedNode::default()
            };
            let records = OwnedNode {
                segment: RECORDS.to_vec(),
                push: true,
                children: vec![entry],
                ..OwnedNode::default()
            };
            let list = OwnedNode {
                push: true,
                children: vec![OwnedNode {
                    segment: contacts.clone(),
                    push: true,
                    children: vec![records],
                    ..OwnedNode::default()
                }],
                ..OwnedNode::default()
            };
            let none = crate::views::Withheld::default();
            let action = refused_action(&staged, &list, &access, &mut environment, &none);
            was_withheld.mark(&contacts, &record.segment);
            let after = refused_action(&staged, &list, &access, &mut environment, &was_withheld);
            refused.insert(first_name, (action.map(|(_, a)| a), after.map(|(_, a)| a)));
        }
        let edit = Some(RecordAction::Edit);
        assert_eq!(
            refused,
            std::collections::BTreeMap::from([
                ("Allowed".to_owned(), (None, edit)),
                ("Denied".to_owned(), (edit, edit)),
            ])
        );
        // A table whose records may never be viewed: every edit is refused.
        let SetAccess::Custom(mut rules) = access else {
            unreachable!()
        };
        rules.tables.get_mut(&contacts).unwrap().actions.view = Allow::No;
        let access = SetAccess::Custom(rules);
        for record in &store.node(&[&contacts, RECORDS]).unwrap().children {
            let entry = OwnedNode {
                segment: record.segment.clone(),
                value: Some(Vec::new()),
                ..OwnedNode::default()
            };
            let list = OwnedNode {
                push: true,
                children: vec![OwnedNode {
                    segment: contacts.clone(),
                    push: true,
                    children: vec![OwnedNode {
                        segment: RECORDS.to_vec(),
                        push: true,
                        children: vec![entry],
                        ..OwnedNode::default()
                    }],
                    ..OwnedNode::default()
                }],
                ..OwnedNode::default()
            };
            let none = crate::views::Withheld::default();
            let action = refused_action(&staged, &list, &access, &mut environment, &none);
            assert_eq!(action.map(|(_, a)| a), edit);
        }
    }

    /// What a temporary area holds is counted as records are staged,
    /// replaced and committed, without drifting: a client that commits what
    /// it stages never nears `MAX_STAGED`. Staging beyond the room changes
    /// nothing.
    #[test]
    fn staged_records_are_counted_without_drift() {
        let dest: KeyPath = vec![vec![0x80, 0x01], vec![0x05]];
        let upload = |id: u8, value: &[u8]| {
            let record = OwnedNode::list(vec![id], vec![OwnedNode::leaf(vec![0x02], value)]);
            om_protocol::write::upload_payload(vec![record]).unwrap()
        };
        let records = |area: &TempArea| {
            area.root
                .at(&[&[0x80, 0x01], &[0x05]])
                .map_or(0, |records| {
                    records.children.iter().map(memory).sum::<usize>()
                })
        };
        let parents = memory(&OwnedNode::list(vec![0x80, 0x01], Vec::new()))
            + memory(&OwnedNode::list(vec![0x05], Vec::new()));
        let budget = crate::uploads::UploadMemory::new(usize::MAX);
        let client: std::net::IpAddr = [192, 0, 2, 1].into();
        let reserve = |bytes| budget.reserve(client, bytes).unwrap();
        let mut area = TempArea::new(Charge::none(&budget, client));
        stage_upload(&mut area, &dest, &upload(1, b"abc"), &mut reserve(1 << 20)).unwrap();
        assert_eq!(area.held(), parents + records(&area));
        // The same record again replaces it.
        stage_upload(
            &mut area,
            &dest,
            &upload(1, b"abcdef"),
            &mut reserve(1 << 20),
        )
        .unwrap();
        assert_eq!(area.held(), parents + records(&area));
        // No room for another record: refused, and the area is unchanged.
        let held = area.held();
        let refused = stage_upload(&mut area, &dest, &upload(2, b"x"), &mut reserve(16));
        assert!(matches!(refused, Err(StageError::Full)), "{refused:?}");
        assert_eq!(area.held(), held);
        assert!(area.root.at(&[&[0x80, 0x01], &[0x05], &[2]]).is_none());
        // What the readings did not use went back; the area's charge stays.
        assert_eq!(budget.in_use(), area.held());
        // A commit lends the records its list names: one it does not take
        // goes back as it was, still charged.
        let records = OwnedNode::list(vec![0x05], vec![OwnedNode::leaf(vec![1], vec![COMMIT_NEW])]);
        let list = OwnedNode::list(
            Vec::new(),
            vec![OwnedNode::list(vec![0x80, 0x01], vec![records])],
        );
        let before = area.root.clone();
        let (staged, lent) = area.lend(&list);
        assert_eq!(staged.len(), 1);
        area.settle(lent, staged, Taken::Stored { txn: 7 });
        assert_eq!((&area.root, area.held()), (&before, held));
        // Committing it leaves the destination's own nodes.
        let (_, lent) = area.lend(&list);
        area.settle(lent, Staged::new(), Taken::Stored { txn: 7 });
        assert_eq!(area.held(), parents);
        // A commit that took it and did not store it keeps it as lost, for
        // its transaction alone, charged no more than the record was, until
        // the transaction's locks are released.
        stage_upload(&mut area, &dest, &upload(1, b"abc"), &mut reserve(1 << 20)).unwrap();
        let staged = area.held();
        let (_, lent) = area.lend(&list);
        area.settle(lent, Staged::new(), Taken::Lost { txn: 7 });
        assert!(area.held() > parents && area.held() < staged);
        assert_eq!(area.lost_named(&list, 7).len(), 1);
        assert!(area.lost_named(&list, 8).is_empty());
        area.forget_lost_of(Some(7));
        assert_eq!(area.held(), parents);
        assert!(area.lost_named(&list, 7).is_empty());
        drop(area);
        assert_eq!(budget.in_use(), 0);
    }

    /// A temporary area lends and takes back each table's records together
    /// (#693), and that takes, leaves and puts back what taking out and
    /// putting back one record at a time did (the code it replaced, kept
    /// here): for lists naming all of the staged records, none, every other
    /// one, a prefix, a suffix, some out of order, some twice, some not
    /// staged, records of two tables with one listed twice, a table without
    /// a record list, a table with nothing staged, and one record alone at
    /// the start, in the middle or at the end of the list or not staged;
    /// then for commits taking all of them, none, or every other one, with a
    /// record staged again between the lending and the settling or not.
    #[test]
    fn staged_records_are_lent_and_taken_back_as_one_at_a_time() {
        fn lend_each(area: &mut TempArea, list: &OwnedNode) -> (Staged, Vec<(KeyPath, usize)>) {
            let mut staged = Staged::new();
            let mut lent = Vec::new();
            for table in &list.children {
                let Some(records) = table.child(RECORDS) else {
                    continue;
                };
                for entry in &records.children {
                    let path = vec![
                        table.segment.clone(),
                        RECORDS.to_vec(),
                        entry.segment.clone(),
                    ];
                    if staged.contains_key(&path) {
                        continue;
                    }
                    let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
                    if let Some(record) = area.root.remove(&segments) {
                        lent.push((path.clone(), memory(&record)));
                        staged.insert(path, record);
                    }
                }
            }
            (staged, lent)
        }
        fn settle_each(area: &mut TempArea, lent: Vec<(KeyPath, usize)>, mut unused: Staged) {
            let mut held = area.held.bytes();
            for (path, size) in lent {
                match unused.remove(&path) {
                    Some(record) => {
                        let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
                        area.root.put(&segments, record);
                    }
                    None => held = held.saturating_sub(size),
                }
            }
            area.held.shrink_to(held);
        }
        let tables = [vec![0x80, 0x01], vec![0x80, 0x02], vec![0x80, 0x03]];
        let budget = crate::uploads::UploadMemory::new(usize::MAX);
        let client: std::net::IpAddr = [192, 0, 2, 1].into();
        // Records `ids` of table `table`, each holding a cell of `len` bytes.
        let stage = |area: &mut TempArea, table: usize, ids: &[u8], len: usize| {
            let records = ids
                .iter()
                .map(|&id| OwnedNode::list(vec![id], vec![OwnedNode::leaf(vec![2], vec![id; len])]))
                .collect();
            let payload = om_protocol::write::upload_payload(records).unwrap();
            let dest = vec![tables[table].clone(), RECORDS.to_vec()];
            let mut reading = budget.reserve(client, 1 << 20).unwrap();
            stage_upload(area, &dest, &payload, &mut reading).unwrap();
        };
        // Records 2, 4, .., 250 of the first two tables: enough that a few
        // names are looked up, and many walked to (`places`).
        let even: Vec<u8> = (1..=125).map(|i| 2 * i).collect();
        let staged_area = || {
            let mut area = TempArea::new(Charge::none(&budget, client));
            stage(&mut area, 0, &even, 3);
            stage(&mut area, 1, &even, 3);
            area
        };
        // A commit list of one table node per group, in the groups' order.
        let list = |groups: &[(usize, Vec<u8>)]| {
            let tables = groups.iter().map(|(table, ids)| {
                let entries = ids
                    .iter()
                    .map(|&id| OwnedNode::leaf(vec![id], vec![COMMIT_NEW]))
                    .collect();
                let records = OwnedNode::list(RECORDS.to_vec(), entries);
                OwnedNode::list(tables[*table].clone(), vec![records])
            });
            OwnedNode::list(Vec::new(), tables.collect())
        };
        let unlisted = OwnedNode::list(
            tables[0].clone(),
            vec![OwnedNode::leaf(vec![0x01], Vec::new())],
        );
        let cases = [
            ("all", list(&[(0, even.clone())])),
            ("none", list(&[(0, Vec::new())])),
            ("no table", list(&[])),
            (
                "every other",
                list(&[(0, even.iter().copied().step_by(2).collect())]),
            ),
            ("a prefix", list(&[(0, even[..5].to_vec())])),
            ("a suffix", list(&[(0, even[7..].to_vec())])),
            ("out of order", list(&[(0, vec![24, 2, 14, 8, 20])])),
            ("repeated", list(&[(0, vec![4, 4, 10, 4, 10])])),
            ("not staged", list(&[(0, vec![0, 1, 3, 4, 13, 25, 255])])),
            (
                "two tables",
                list(&[(1, vec![6, 2, 30]), (0, even.clone()), (1, vec![2, 22, 12])]),
            ),
            (
                "no record list",
                OwnedNode::list(Vec::new(), vec![unlisted]),
            ),
            ("nothing staged", list(&[(2, vec![2, 4])])),
            ("the first alone", list(&[(0, vec![2])])),
            ("one in the middle alone", list(&[(0, vec![126])])),
            ("the last alone", list(&[(0, vec![250])])),
            ("one not staged alone", list(&[(0, vec![127])])),
        ];
        // Whether a commit leaves the `i`th record it was lent unused.
        type Leaves = fn(usize) -> bool;
        let commits: [(&str, Leaves); 3] = [
            ("taken", |_| false),
            ("refused", |_| true),
            ("partly taken", |i| i % 2 == 1),
        ];
        for (case, list) in &cases {
            for (commit, leaves) in commits {
                for restaged in [false, true] {
                    let at = format!("{case}, {commit}, staged again: {restaged}");
                    let (mut each, mut once) = (staged_area(), staged_area());
                    let (each_staged, each_lent) = lend_each(&mut each, list);
                    let (once_staged, once_lent) = once.lend(list);
                    // Lent in key order rather than the list's: nothing
                    // reads its order.
                    let mut sorted = each_lent.clone();
                    sorted.sort();
                    assert_eq!(once_staged, each_staged, "{at}");
                    assert_eq!(once_lent.0, sorted, "{at}");
                    assert_eq!(once.root, each.root, "{at}");
                    // Another upload of record 4, which a record lent
                    // back replaces, and of record 5.
                    if restaged {
                        stage(&mut each, 0, &[4, 5], 5);
                        stage(&mut once, 0, &[4, 5], 5);
                    }
                    let unused = |staged: Staged| -> Staged {
                        let records = staged.into_iter().enumerate();
                        records
                            .filter(|(i, _)| leaves(*i))
                            .map(|(_, r)| r)
                            .collect()
                    };
                    settle_each(&mut each, each_lent, unused(each_staged));
                    once.settle(once_lent, unused(once_staged), Taken::Stored { txn: 7 });
                    assert_eq!(once.root, each.root, "{at}");
                    assert_eq!(once.held(), each.held(), "{at}");
                }
            }
        }
    }
}
