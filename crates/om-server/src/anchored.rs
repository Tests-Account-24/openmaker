//! A hosted file's folder and file, checked each time it is read or saved.
//!
//! A hosted file is found by its path. Each read, save, backup copy and
//! reopen opens the file's folder by that path again and does its work
//! through that one handle, by the file's name, never following a link at
//! the name (`openat` with `O_NOFOLLOW`, `renameat` and their kin), after a
//! check of what the path leads to now:
//! - a save or a backup copy checks that the name is the file the server
//!   read or last saved there (its device and inode; the store keeps them,
//!   `Store::save`), and takes the file's permissions from that same look;
//! - a reopen, which may find a file the administrator replaced, checks
//!   that the folder is the one the file was first hosted from.
//!
//! Someone who may write in a folder above the file, and swaps a folder of
//! the path for a link to other content, to an empty folder, or to a folder
//! whose entry links back to the file, cannot send the file's saves,
//! backups or reopens there
//! ([#468](https://github.com/OpenMaker-Dev/openmaker/issues/468)): they
//! fail, and a save's changes wait in memory. A folder the administrator
//! moved, with the path made to lead to it again, still holds the same
//! file: saves and backups follow it, a reopen does not. Nothing is held
//! open between uses.
//!
//! A path whose last part is a link (a file named on the command line may
//! be one) is resolved once, when the file is hosted on Unix: the file is
//! then worked on where the link led, and the link is left as it is. A
//! file the desktop opened keeps its already resolved path. On Windows a
//! hosted file named by a link is refused before it can be saved.
//!
//! On Linux the folder is opened for searching only (`O_PATH`), so a
//! folder the server may search but not list works. Elsewhere on Unix it
//! is opened for reading, and a folder the server may not read cannot hold
//! a hosted file. Windows, which has no folder handles or inode identities
//! here, goes by the path.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// A file's device and inode.
pub type FileId = (u64, u64);

/// A hosted file: the path it was given, the path it is worked on by (the
/// same, unless its last part was a link when it was hosted), and on Unix
/// the identity of the folder that path ended in then.
#[derive(Clone, Debug)]
pub struct FileAt {
    path: PathBuf,
    place: PathBuf,
    #[cfg(unix)]
    folder: FileId,
}

impl FileAt {
    /// Note where `path` leads now: on Unix a link as its last part is
    /// resolved once, here, and the folder the file is in is noted.
    pub fn open(path: &Path) -> io::Result<FileAt> {
        FileAt::new(path, cfg!(unix))
    }

    /// [`FileAt::open`] without resolving a link as `path`'s last part: for
    /// a file the desktop opened and locked by that path, whose lock check
    /// keeps to the file it opened.
    pub fn open_as_named(path: &Path) -> io::Result<FileAt> {
        FileAt::new(path, false)
    }

    fn new(path: &Path, resolve: bool) -> io::Result<FileAt> {
        let named = |p: &Path| {
            p.file_name().is_some().then_some(()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} names no file", path.display()),
                )
            })
        };
        named(path)?;
        let place = match std::fs::symlink_metadata(path) {
            Ok(m) if resolve && m.file_type().is_symlink() => std::fs::canonicalize(path)?,
            _ => path.to_path_buf(),
        };
        named(&place)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let folder = std::fs::metadata(folder_of(&place))?;
            Ok(FileAt {
                path: path.to_path_buf(),
                place,
                folder: (folder.dev(), folder.ino()),
            })
        }
        #[cfg(not(unix))]
        Ok(FileAt {
            path: path.to_path_buf(),
            place,
        })
    }

    /// The path the file was given by, for messages.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The path the file is read and saved by: [`FileAt::path`], or where
    /// a link as its last part led when the file was hosted.
    pub fn place(&self) -> &Path {
        &self.place
    }

    /// The file's name in its folder.
    pub fn name(&self) -> &OsStr {
        self.place.file_name().expect("checked by FileAt::open")
    }

    /// The file's folder, opened by the path again, for a save or a backup
    /// copy: the caller checks the file in it ([`Folder::entry`]).
    pub fn folder_now(&self) -> io::Result<Folder> {
        self.open_folder(false)
    }

    /// The file's folder, opened by the path again, for a reopen: refused
    /// unless it is the folder the file was first hosted from.
    pub fn folder(&self) -> io::Result<Folder> {
        self.open_folder(true)
    }

    fn open_folder(&self, checked: bool) -> io::Result<Folder> {
        let dir = folder_of(&self.place).to_path_buf();
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            #[cfg(target_os = "linux")]
            let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
            #[cfg(not(target_os = "linux"))]
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
            let fd = rustix::fs::open(&dir, flags, Mode::empty())?;
            if checked && identity(&rustix::fs::fstat(&fd)?) != self.folder {
                return Err(io::Error::other(format!(
                    "{} is no longer the folder {} was hosted from (it was replaced or \
                     moved); the file is not read there",
                    dir.display(),
                    self.name().to_string_lossy()
                )));
            }
            Ok(Folder { fd })
        }
        #[cfg(not(unix))]
        {
            let _ = checked;
            Ok(Folder { dir })
        }
    }
}

/// What a folder's entry is, from one look that does not follow a link.
pub struct Entry {
    /// Its device and inode (`None` on Windows).
    pub id: Option<FileId>,
    /// Whether it is a regular file (not a link, folder or other).
    pub regular: bool,
    pub permissions: std::fs::Permissions,
}

/// A hosted file's folder, opened by [`FileAt::folder`] or
/// [`FileAt::folder_now`].
pub struct Folder {
    #[cfg(not(unix))]
    dir: PathBuf,
    #[cfg(unix)]
    fd: rustix::fd::OwnedFd,
}

impl Folder {
    /// Open entry `name` for reading, never through a link, refused unless
    /// it is a regular file, and without blocking (a FIFO named as a
    /// database would hold the caller): so that a file swapped in after a
    /// check cannot be read instead.
    pub fn open_regular(&self, name: &OsStr) -> io::Result<File> {
        #[cfg(unix)]
        let file = {
            use rustix::fs::{Mode, OFlags};
            File::from(rustix::fs::openat(
                &self.fd,
                name,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?)
        };
        #[cfg(not(unix))]
        let file = {
            let path = self.dir.join(name);
            if std::fs::symlink_metadata(&path)?.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "{} is a symbolic link; name the regular database file directly",
                        path.display()
                    ),
                ));
            }
            File::open(path)?
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }

    /// Whether this process may read and write entry `name`, asked of the
    /// entry without opening it: on Unix `faccessat` by the effective ids,
    /// as a save's writes are checked ([`access_flags`]), so nothing is
    /// copied up, no lease is broken and no time changes; on Windows the
    /// entry's read-only attribute alone. The caller has read the entry's
    /// kind and identity just before without following a link
    /// ([`Folder::entry`]): it is a regular file, so there is no link to
    /// follow here. `Ok(false)` when it may not (refused, or a read-only
    /// file system); an error when that could not be asked.
    pub fn may_write(&self, name: &OsStr) -> io::Result<bool> {
        #[cfg(unix)]
        {
            use rustix::fs::Access;
            answer(rustix::fs::accessat(
                &self.fd,
                name,
                Access::READ_OK | Access::WRITE_OK,
                access_flags(same_ids())?,
            ))
        }
        #[cfg(not(unix))]
        {
            let metadata = std::fs::symlink_metadata(self.dir.join(name))?;
            Ok(!metadata.permissions().readonly())
        }
    }

    /// Whether this process may make a new entry in this folder, as a
    /// save makes its new copy: on Unix, write and search permission by
    /// its effective ids, as the save's `openat` is checked; on Windows,
    /// the right to create files in the directory. An error when that
    /// could not be asked.
    pub fn allows_new_entries(&self) -> io::Result<bool> {
        #[cfg(unix)]
        {
            may_create_in(&self.fd, Path::new("."))
        }
        #[cfg(not(unix))]
        {
            may_create_in(&self.dir)
        }
    }

    /// Create entry `name` for writing, only where nothing is: owner-only
    /// (0600) when `owner_only`, else a new file's permissions (0666), less
    /// the umask on Unix.
    // A local file lock can move to this descriptor. Copy reads need
    // the same saved file the lock names.
    pub fn create_new(&self, name: &OsStr, owner_only: bool) -> io::Result<File> {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            let owner = Mode::RUSR | Mode::WUSR;
            let mode = if owner_only {
                owner
            } else {
                owner | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH
            };
            Ok(File::from(rustix::fs::openat(
                &self.fd,
                name,
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                mode,
            )?))
        }
        #[cfg(not(unix))]
        {
            let _ = owner_only;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(self.dir.join(name))
        }
    }

    /// Entry `name` as one look sees it, a link not followed; `None` when
    /// there is no such entry.
    pub fn entry(&self, name: &OsStr) -> io::Result<Option<Entry>> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match rustix::fs::statat(&self.fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => {
                    let mode = rustix::fs::Mode::from_raw_mode(stat.st_mode);
                    Ok(Some(Entry {
                        id: Some(identity(&stat)),
                        regular: rustix::fs::FileType::from_raw_mode(stat.st_mode)
                            == rustix::fs::FileType::RegularFile,
                        permissions: std::fs::Permissions::from_mode(mode_bits(mode)),
                    }))
                }
                Err(rustix::io::Errno::NOENT) => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
        #[cfg(not(unix))]
        match std::fs::symlink_metadata(self.dir.join(name)) {
            Ok(m) => Ok(Some(Entry {
                id: None,
                regular: m.is_file(),
                permissions: m.permissions(),
            })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether the open `file` is entry `name`, the entry not followed when
    /// it is a link.
    pub fn is_entry(&self, file: &File, name: &OsStr) -> io::Result<bool> {
        #[cfg(windows)]
        match crate::filelock::same_file(file, &self.dir.join(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            result => result,
        }
        #[cfg(not(windows))]
        match (file_identity(file)?, self.entry(name)?) {
            (Some(open), Some(entry)) => Ok(entry.id == Some(open)),
            (Some(_), None) => Ok(false),
            (None, _) => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// Whether entry `name` is a regular file, not followed when it is a
    /// link.
    #[cfg(not(unix))]
    pub fn is_regular(&self, name: &OsStr) -> bool {
        self.entry(name).is_ok_and(|e| e.is_some_and(|e| e.regular))
    }

    /// Rename entry `from` over entry `to`.
    pub fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        #[cfg(unix)]
        {
            Ok(rustix::fs::renameat(&self.fd, from, &self.fd, to)?)
        }
        #[cfg(not(unix))]
        std::fs::rename(self.dir.join(from), self.dir.join(to))
    }

    /// The folder's descriptor (search-only on Linux).
    #[cfg(unix)]
    pub fn descriptor(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.fd)
    }

    /// Remove entry `name`.
    pub fn remove(&self, name: &OsStr) -> io::Result<()> {
        #[cfg(unix)]
        {
            Ok(rustix::fs::unlinkat(
                &self.fd,
                name,
                rustix::fs::AtFlags::empty(),
            )?)
        }
        #[cfg(not(unix))]
        std::fs::remove_file(self.dir.join(name))
    }

    /// Flush the folder after replacing the file in it.
    pub fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            // A search-only handle cannot be flushed: the folder itself,
            // opened for reading through it.
            let dir = rustix::fs::openat(
                &self.fd,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            Ok(rustix::fs::fsync(&dir)?)
        }
        #[cfg(windows)]
        {
            open_for_new_file(&self.dir)?.sync_all()
        }
        #[cfg(not(any(unix, windows)))]
        File::open(&self.dir).and_then(|d| d.sync_all())
    }
}

/// The device and inode of the open `file`: `None` without inode
/// identities (Windows), an error when they cannot be read (checks fail
/// closed).
pub fn file_identity(file: &File) -> io::Result<Option<FileId>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = file.metadata()?;
        Ok(Some((m.dev(), m.ino())))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(None)
    }
}

/// Whether this process may make a new entry in the folder that holds the
/// file at `path` (`.` for a bare name), as a save makes its new copy
/// there: [`Folder::allows_new_entries`], asked by the path, for the
/// desktop's host, which keeps the file open itself.
pub fn folder_allows_new_entries(path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        may_create_in(rustix::fs::CWD, folder_of(path))
    }
    #[cfg(not(unix))]
    {
        may_create_in(folder_of(path))
    }
}

/// Write and search permission on folder `path` (relative to `dir`) by the
/// effective ids, which a save's `openat` is checked with (`access` would
/// ask with the real ones).
#[cfg(unix)]
fn may_create_in(dir: impl std::os::fd::AsFd, path: &Path) -> io::Result<bool> {
    use rustix::fs::Access;
    answer(rustix::fs::accessat(
        dir,
        path,
        Access::WRITE_OK | Access::EXEC_OK,
        access_flags(same_ids())?,
    ))
}

/// The flags a permission is asked with (`faccessat`): none when the real
/// and effective user and group ids are the same, the ordinary case, where
/// the answer is the same and the plain `faccessat` call is made; a kernel
/// before 5.8 has no `faccessat2`, which any flag needs, and some seccomp
/// profiles refuse it with `EPERM`. `AT_EACCESS` only when they differ, where
/// such a kernel or profile leaves the question unanswered or refused, and
/// the file is held read-only. rustix has no `AT_EACCESS` for Android
/// (whose apps run with the same ids), so there, when the ids differ, the
/// question cannot be asked: no answer.
#[cfg(unix)]
fn access_flags(same_ids: bool) -> io::Result<rustix::fs::AtFlags> {
    if same_ids {
        return Ok(rustix::fs::AtFlags::empty());
    }
    #[cfg(target_os = "android")]
    return Err(io::ErrorKind::Unsupported.into());
    #[cfg(not(target_os = "android"))]
    Ok(rustix::fs::AtFlags::EACCESS)
}

/// Whether this process's real and effective user and group ids are the
/// same.
#[cfg(unix)]
fn same_ids() -> bool {
    use rustix::process::{getegid, geteuid, getgid, getuid};
    getuid() == geteuid() && getgid() == getegid()
}

/// What `faccessat` answered: allowed, refused (`EACCES`, `EPERM`, or a
/// read-only file system, `EROFS`), or an error saying it could not be
/// asked (`ENOSYS` from a kernel without `faccessat2` when the real and
/// effective ids differ, among others), which is no answer.
#[cfg(unix)]
fn answer(asked: rustix::io::Result<()>) -> io::Result<bool> {
    use rustix::io::Errno;
    match asked {
        Ok(()) => Ok(true),
        Err(Errno::ACCESS | Errno::PERM | Errno::ROFS) => Ok(false),
        Err(errno) => Err(errno.into()),
    }
}

/// Check the right to add a file without creating one. The directory's
/// read-only attribute does not decide this. Ask for the same right when
/// flushing after a rename. Generic write requests extra rights, including
/// creating subdirectories and writing attributes, which a save never needs.
#[cfg(windows)]
fn open_for_new_file(dir: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_ADD_FILE: u32 = 2;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    File::options()
        .access_mode(FILE_ADD_FILE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
}

#[cfg(windows)]
fn may_create_in(dir: &Path) -> io::Result<bool> {
    match open_for_new_file(dir) {
        Ok(folder) => Ok(folder.metadata()?.is_dir()),
        Err(e) => match e.kind() {
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => Ok(false),
            _ => Err(e),
        },
    }
}

#[cfg(not(any(unix, windows)))]
fn may_create_in(dir: &Path) -> io::Result<bool> {
    Ok(!std::fs::metadata(dir)?.permissions().readonly())
}

/// The folder `path` names its file in: `.` for a bare name.
fn folder_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// A mode's permission bits as `std` takes them.
#[cfg(unix)]
#[allow(clippy::useless_conversion)]
fn mode_bits(mode: rustix::fs::Mode) -> u32 {
    // `RawMode` is narrower than 32 bits on some systems (macOS).
    mode.bits().into()
}

/// A file's device and inode, as `std`'s `MetadataExt` gives them.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
fn identity(stat: &rustix::fs::Stat) -> FileId {
    // `st_dev` is narrower than 64 bits on some systems (macOS).
    (stat.st_dev as u64, stat.st_ino as u64)
}

#[cfg(all(test, windows))]
#[test]
fn a_directory_marked_read_only_can_still_hold_a_saves_copy() {
    use std::fs;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("om-folder-rights-{}-{stamp}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("file.fmp12");
    let folder = FileAt::open(&path).unwrap().folder_now().unwrap();
    let original = dir.metadata().unwrap().permissions();
    let mut marked = original.clone();
    marked.set_readonly(true);
    fs::set_permissions(&dir, marked).unwrap();
    let local = folder_allows_new_entries(&path);
    let hosted = folder.allows_new_entries();
    let created = File::create_new(&path);
    let flushed = folder.sync();
    fs::set_permissions(&dir, original).unwrap();
    drop(created.unwrap());
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
    assert!(local.unwrap());
    assert!(hosted.unwrap());
    flushed.unwrap();
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;

    /// A file named without a folder is in the current folder, as
    /// `FileAt` finds it: its folder allows a save's copy as `./` does
    /// (the review of #842 of github.com/OpenMaker-Dev/openmaker, where an
    /// empty folder held such a file read-only). The tests run in the
    /// package's folder, which they may write.
    #[test]
    fn a_bare_file_name_is_in_the_current_folder() {
        assert!(super::folder_allows_new_entries(Path::new("./Tasks.fmp12")).unwrap());
        assert!(super::folder_allows_new_entries(Path::new("Tasks.fmp12")).unwrap());
    }

    /// A permission that could not be asked is no answer, not a refusal
    /// (the second review of #842): `ENOSYS`, as a kernel without
    /// `faccessat2` answers when the real and effective ids differ, is an
    /// error; `EACCES`, `EPERM` and `EROFS` say "may not".
    #[test]
    fn a_question_that_could_not_be_asked_is_no_answer() {
        use rustix::io::Errno;
        assert!(super::answer(Ok(())).unwrap());
        for refused in [Errno::ACCESS, Errno::PERM, Errno::ROFS] {
            assert!(!super::answer(Err(refused)).unwrap());
        }
        assert!(super::answer(Err(Errno::NOSYS)).is_err());
    }

    /// The permission is asked with no flags when the real and effective
    /// ids are the same, so that the plain `faccessat` answers on a kernel
    /// before 5.8 or under a seccomp profile that refuses `faccessat2`
    /// (the directing agent's read of #842's second round); with
    /// `AT_EACCESS` only when they differ (rustix has none for Android).
    #[test]
    #[cfg(not(target_os = "android"))]
    fn the_effective_ids_are_asked_for_only_when_they_differ() {
        use rustix::fs::AtFlags;
        assert_eq!(super::access_flags(true).unwrap(), AtFlags::empty());
        assert_eq!(super::access_flags(false).unwrap(), AtFlags::EACCESS);
    }
}
