//! Each child is opened by one name relative to the held directory.
//! Inspections and deletes open the reparse point itself. Only the two
//! renames need paths. Hold the whole resolved parent chain against moves
//! for those calls, and compare its final handle with ours.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use fs_at::os::windows::{FileExt, OpenOptionsExt as _};
use fs_at::{OpenOptions, OpenOptionsWriteMode};
use winx::file::{get_file_path, AccessMode, Flags, ShareMode};

use super::{Folder, Id, Kind, MAX_ANCESTORS, MAX_REMOVE_DEPTH, MAX_TREE_ENTRIES};
pub(super) use crate::filelock::identity as file_id;

const REPARSE: u32 = 0x400;
const ATTRIBUTES: u32 = AccessMode::FILE_READ_ATTRIBUTES.bits();
const LIST: u32 = ATTRIBUTES | AccessMode::FILE_LIST_DIRECTORY.bits();
const DIRECTORY: u32 = Flags::FILE_FLAG_BACKUP_SEMANTICS.bits();
const NO_FOLLOW: u32 = Flags::FILE_FLAG_OPEN_REPARSE_POINT.bits();

// Native relative names must not contain a separator, a stream or a
// prefix. A trailing slash must not become a second, path-based spelling.
fn child(name: &OsStr) -> io::Result<&OsStr> {
    if Path::new(name).file_name() != Some(name)
        || name
            .as_encoded_bytes()
            .iter()
            .any(|b| matches!(b, b':' | b'\\' | b'/' | 0))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(name)
}

fn kind(meta: &Metadata) -> Kind {
    if meta.file_attributes() & REPARSE != 0 {
        Kind::Other
    } else if meta.is_dir() {
        Kind::Folder
    } else if meta.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

fn check(file: File, want: Kind) -> io::Result<File> {
    if kind(&file.metadata()?) != want {
        return Err(io::Error::other("unexpected entry type or reparse point"));
    }
    Ok(file)
}

fn delete(file: File) -> io::Result<()> {
    file.delete_by_handle().map_err(|(_, error)| error)
}

impl Folder {
    fn directory(handle: File) -> io::Result<Self> {
        Ok(Self {
            handle: check(handle, Kind::Folder)?,
        })
    }

    pub fn open_configured(path: &Path) -> io::Result<Self> {
        let folder = Self::open_following(path)?;
        folder.chain()?;
        Ok(folder)
    }

    pub fn open_following(path: &Path) -> io::Result<Self> {
        Self::directory(
            File::options()
                .access_mode(LIST)
                .custom_flags(DIRECTORY)
                .open(path)?,
        )
    }

    pub fn open_following_at(&self, name: &OsStr) -> io::Result<Self> {
        Self::directory(
            OpenOptions::default()
                .follow(true)
                .desired_access(LIST)
                .open_dir_at(&self.handle, child(name)?)?,
        )
    }

    pub(crate) fn entry(&self, name: &OsStr, access: u32) -> io::Result<File> {
        OpenOptions::default()
            .desired_access(access | ATTRIBUTES)
            .open_path_at(&self.handle, child(name)?)
    }

    pub fn open(&self, name: &OsStr) -> io::Result<Self> {
        Self::directory(self.entry(name, LIST)?)
    }

    pub fn make(&self, name: &OsStr) -> io::Result<Self> {
        match self.make_new(name) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => self.open(name),
            result => result,
        }
    }

    pub fn make_new(&self, name: &OsStr) -> io::Result<Self> {
        let created = OpenOptions::default()
            .create_new(true)
            .mkdir_at(&self.handle, child(name)?)?;
        // mkdir grants DELETE. Keep a listing handle instead so the
        // publication guard can exclude delete sharing later.
        Self::directory(
            OpenOptions::default()
                .desired_access(LIST)
                .open_path_at(&created, "")?,
        )
    }

    pub fn kind(&self, name: &OsStr) -> io::Result<Option<Kind>> {
        Ok(self.stat(name)?.map(|(kind, _, _)| kind))
    }

    pub fn stat(&self, name: &OsStr) -> io::Result<Option<(Kind, Id, u64)>> {
        let file = match self.entry(name, 0) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let meta = file.metadata()?;
        Ok(Some((kind(&meta), file_id(&file)?, meta.len())))
    }

    pub fn entries(&self) -> io::Result<Vec<(OsString, Kind)>> {
        let mut entries = Vec::new();
        let mut handle = self.handle.try_clone()?;
        for entry in fs_at::read_dir(&mut handle)? {
            let entry = entry?;
            let name = entry.name();
            if name == "." || name == ".." {
                continue;
            }
            if entries.len() == MAX_TREE_ENTRIES {
                return Err(io::Error::other("too many backup entries"));
            }
            if let Some(kind) = self.kind(name)? {
                entries.push((name.to_owned(), kind));
            }
        }
        Ok(entries)
    }

    pub fn read_file(&self, name: &OsStr) -> io::Result<File> {
        check(
            self.entry(name, AccessMode::FILE_READ_DATA.bits())?,
            Kind::File,
        )
    }

    pub fn create_file(&self, name: &OsStr, _mode: u32) -> io::Result<File> {
        OpenOptions::default()
            .create_new(true)
            .read(true)
            .write(OpenOptionsWriteMode::Write)
            .open_at(&self.handle, child(name)?)
    }

    pub fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        let file = self.entry(name, AccessMode::DELETE.bits())?;
        if kind(&file.metadata()?) == Kind::Folder {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        delete(file)
    }

    pub fn remove_empty(&self, name: &OsStr) -> io::Result<()> {
        delete(check(
            self.entry(name, AccessMode::DELETE.bits())?,
            Kind::Folder,
        )?)
    }

    pub fn remove(&self, name: &OsStr, folder: Folder) -> io::Result<()> {
        self.remove_at(name, folder, 0)
    }

    fn remove_at(&self, name: &OsStr, folder: Folder, depth: usize) -> io::Result<()> {
        if depth > MAX_REMOVE_DEPTH {
            return Err(io::Error::other("too many backup folders deep"));
        }
        let removing = check(self.entry(name, AccessMode::DELETE.bits())?, Kind::Folder)?;
        if file_id(&removing)? != folder.id()? {
            return Err(io::Error::other("the backup folder changed before removal"));
        }
        for (entry, kind) in folder.entries()? {
            match kind {
                Kind::Folder => folder.remove_at(&entry, folder.open(&entry)?, depth + 1)?,
                Kind::File | Kind::Other => folder.remove_file(&entry)?,
            }
        }
        drop(folder);
        delete(removing)
    }

    pub fn id(&self) -> io::Result<Id> {
        file_id(&self.handle)
    }

    // Windows does not open ".." relative to a handle. Resolve the open
    // folder, walk down from its volume root and verify where we arrived.
    fn ancestors(&self) -> io::Result<(PathBuf, Vec<File>)> {
        let path = get_file_path(&self.handle)?;
        let mut held = Vec::new();
        let mut prefix = PathBuf::new();
        for component in path.components() {
            prefix.push(component);
            match component {
                Component::Prefix(_) => continue,
                Component::RootDir | Component::Normal(_) => {}
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            }
            if held.len() == MAX_ANCESTORS {
                return Err(io::Error::other("too many folders above"));
            }
            // The rename needs write sharing on its destination directory.
            // No component may move while its descendants are being opened.
            let file = File::options()
                .access_mode(LIST)
                .custom_flags(DIRECTORY | NO_FOLLOW)
                .share_mode((ShareMode::FILE_SHARE_READ | ShareMode::FILE_SHARE_WRITE).bits())
                .open(&prefix)?;
            held.push(check(file, Kind::Folder)?);
        }
        let last = held.last().ok_or(io::ErrorKind::InvalidInput)?;
        if file_id(last)? != self.id()? {
            return Err(io::Error::other("the backup path changed"));
        }
        Ok((path, held))
    }

    pub fn chain(&self) -> io::Result<Vec<Id>> {
        self.ancestors()?.1.iter().rev().map(file_id).collect()
    }

    pub fn rename_new(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let (path, _held) = self.ancestors()?;
        let from = path.join(child(from)?);
        let to = path.join(child(to)?);
        winsafe::MoveFile(
            from.to_str().ok_or(io::ErrorKind::InvalidInput)?,
            to.to_str().ok_or(io::ErrorKind::InvalidInput)?,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.raw() as i32))
    }

    pub fn replace(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let (path, _held) = self.ancestors()?;
        std::fs::rename(path.join(child(from)?), path.join(child(to)?))
    }

    pub fn link_from(&self, _from: &Folder, _old: &OsStr, _name: &OsStr) -> io::Result<()> {
        // The backup writer falls back to a full checked copy.
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn flush_handle(&self) -> io::Result<File> {
        // An empty NT relative name reopens this directory. ReOpenFile
        // itself fails on directory handles with access denied.
        OpenOptions::default()
            .desired_access(AccessMode::FILE_ADD_FILE.bits())
            .open_path_at(&self.handle, "")
    }

    pub fn sync(&self) -> io::Result<()> {
        self.flush_handle()?.sync_all()
    }

    pub fn duplicate(&self) -> io::Result<Self> {
        Ok(Self {
            handle: self.handle.try_clone()?,
        })
    }
}
