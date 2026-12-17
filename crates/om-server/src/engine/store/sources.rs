//! The source file of a store folder (docs/server-storage.md 11, "The
//! source file"): for each file the store holds, its id, the length and
//! SHA-256 of the `.fmp12` it was imported from, and the entry that last
//! changed its tree when the import ended. This server's own, outside the
//! store's replicated state: it says only what a start does with an
//! `.fmp12`.
//!
//! **On disk.** The line [`FIRST_LINE`], the id of the store it belongs to
//! (the server id its `state` holds, 16 bytes: a file's id is an entry's
//! index, which another store gives too), a count of records (4 bytes, big
//! endian), the records of [`RECORD`] bytes each (the id, the source's
//! length and the entry, 8 bytes each, big endian, and the source's
//! SHA-256 between length and entry), then the SHA-256 of everything
//! before it. Read whole with bounds ([`MAX_RECORDS`]); one that is
//! missing, cut short, damaged, of another format or of another store
//! counts as no record, and [`Read::Unknown`] says why. Written whole under [`NEW`], flushed,
//! renamed over [`FILE`] and the folder flushed ([`write`]), so a stop
//! leaves the old file or the new one.

use std::collections::BTreeMap;

use om_store::entry::ServerId;
use om_store::sys::{ErrorKind, FileOptions, Fs};

/// The file's name in the store folder.
pub(crate) const FILE: &str = "om-server-sources";
/// The name it is written under before it is renamed over [`FILE`].
pub(crate) const NEW: &str = "om-server-sources.new";
/// Its first line: the format.
pub(crate) const FIRST_LINE: &[u8] = b"om-server sources 1\n";
/// The bytes of one record.
const RECORD: usize = 8 + 8 + 32 + 8;
/// The most records read or written: far more files than a server hosts.
pub(crate) const MAX_RECORDS: usize = 65_536;
/// The largest file read: the most records, with the line, the count and
/// the hash.
const MAX_LEN: usize = FIRST_LINE.len() + 16 + 4 + MAX_RECORDS * RECORD + 32;

/// What the source file says of one file of the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Source {
    /// The length and SHA-256 of the `.fmp12` it was imported from.
    pub(crate) digest: super::Digest,
    /// The entry that last changed its tree when the import ended (its
    /// root's stamp): `None` while the import's publication is not known to
    /// be durable, to be recorded at the next hold of the file, before it is
    /// served.
    pub(crate) entry: Option<u64>,
}

/// The source file as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Read {
    /// Its records, by file id.
    Known(BTreeMap<u64, Source>),
    /// No record counts: why (missing, cut short, damaged, another format).
    Unknown(&'static str),
}

impl Read {
    /// The record of file `id`, if one counts.
    pub(crate) fn get(&self, id: u64) -> Option<Source> {
        match self {
            Read::Known(records) => records.get(&id).copied(),
            Read::Unknown(_) => None,
        }
    }
}

/// Read the source file of the store folder `fs` gives, whose store's
/// server id is `store`.
pub(crate) fn read(fs: &dyn Fs, store: &ServerId) -> Result<Read, om_store::sys::Error> {
    let file = match fs.open(FILE, FileOptions::PLAIN) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Read::Unknown("it is missing")),
        Err(e) => return Err(e),
    };
    let size = file.size()?;
    if size > MAX_LEN as u64 {
        return Ok(Read::Unknown(
            "it is larger than the most records it can hold",
        ));
    }
    let mut bytes = vec![0; size as usize];
    let mut at = 0;
    while at < bytes.len() {
        let n = file.read_at(at as u64, &mut bytes[at..])?;
        if n == 0 {
            break;
        }
        at += n;
    }
    bytes.truncate(at);
    Ok(decode(&bytes, store))
}

/// The records `bytes` hold, for the store of server id `store`, or why
/// none counts.
pub(crate) fn decode(bytes: &[u8], store: &ServerId) -> Read {
    let Some(body) = bytes.strip_prefix(FIRST_LINE) else {
        return Read::Unknown(if bytes.starts_with(b"om-server sources ") {
            "it is of another format"
        } else {
            "it does not begin with its format line"
        });
    };
    let Some((counted, sum)) = bytes.split_at_checked(bytes.len().saturating_sub(32)) else {
        return Read::Unknown("it is cut short");
    };
    if counted.len() < FIRST_LINE.len() + 16 + 4 {
        return Read::Unknown("it is cut short");
    }
    if ring::digest::digest(&ring::digest::SHA256, counted).as_ref() != sum {
        return Read::Unknown("its bytes do not match its hash: damaged or cut short");
    }
    if body[..16] != store[..] {
        return Read::Unknown("it belongs to another store");
    }
    let count = u32::from_be_bytes(body[16..20].try_into().expect("four bytes")) as usize;
    let records = &counted[FIRST_LINE.len() + 16 + 4..];
    if count > MAX_RECORDS || records.len() != count * RECORD {
        return Read::Unknown("its count of records does not match its length");
    }
    let mut known = BTreeMap::new();
    for record in records.chunks_exact(RECORD) {
        let u64_at = |at: usize| u64::from_be_bytes(record[at..at + 8].try_into().expect("eight"));
        let id = u64_at(0);
        let digest = super::Digest {
            len: u64_at(8),
            sha256: record[16..48].try_into().expect("32 bytes"),
        };
        let entry = match u64_at(48) {
            0 => None,
            entry => Some(entry),
        };
        if id == 0 || known.insert(id, Source { digest, entry }).is_some() {
            return Read::Unknown("it holds a record that cannot be right");
        }
    }
    Read::Known(known)
}

/// The bytes of a source file holding `records`, of the store of server id
/// `store`.
pub(crate) fn encode(records: &BTreeMap<u64, Source>, store: &ServerId) -> Vec<u8> {
    let mut bytes = FIRST_LINE.to_vec();
    bytes.extend_from_slice(store);
    bytes.extend_from_slice(&(records.len() as u32).to_be_bytes());
    for (id, source) in records {
        bytes.extend_from_slice(&id.to_be_bytes());
        bytes.extend_from_slice(&source.digest.len.to_be_bytes());
        bytes.extend_from_slice(&source.digest.sha256);
        bytes.extend_from_slice(&source.entry.unwrap_or(0).to_be_bytes());
    }
    let sum = ring::digest::digest(&ring::digest::SHA256, &bytes);
    bytes.extend_from_slice(sum.as_ref());
    bytes
}

/// Write the source file holding `records`, of the store of server id
/// `store`, whole: under [`NEW`], flushed, renamed over [`FILE`], the folder
/// flushed. More than [`MAX_RECORDS`] is refused, with nothing written.
pub(crate) fn write(
    fs: &dyn Fs,
    store: &ServerId,
    records: &BTreeMap<u64, Source>,
) -> Result<(), WriteError> {
    if records.len() > MAX_RECORDS {
        return Err(WriteError::TooMany);
    }
    let bytes = encode(records, store);
    match fs.remove(NEW) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(WriteError::Disk(e)),
    }
    let file = fs.create(NEW, FileOptions::PLAIN)?;
    file.write_at(0, &bytes)?;
    file.flush()?;
    drop(file);
    fs.rename(NEW, FILE)?;
    fs.flush_folder("")?;
    Ok(())
}

/// Why the source file was not written.
#[derive(Debug)]
pub(crate) enum WriteError {
    /// More records than [`MAX_RECORDS`].
    TooMany,
    Disk(om_store::sys::Error),
}

impl From<om_store::sys::Error> for WriteError {
    fn from(e: om_store::sys::Error) -> Self {
        WriteError::Disk(e)
    }
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::TooMany => write!(f, "more than {MAX_RECORDS} files to record"),
            WriteError::Disk(e) => write!(f, "{e}"),
        }
    }
}
