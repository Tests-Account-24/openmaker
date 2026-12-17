//! The same handle-relative walk as Windows backups. Only the roots are
//! trusted paths. Keep temporary directory ownership for the whole session.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::OnceLock;

use fs_at::os::windows::{FileExt, OpenOptionsExt};
use fs_at::OpenOptions;
use winx::file::AccessMode;

use super::{refused, FileKey};
pub(super) use crate::backups::{WindowsFolder as Dir, WindowsKind as Kind};
use crate::filelock::{identity, link_count};

// Reject alternate streams, DOS devices and names whose Win32 spelling
// could change during a rename. The shared folder API also checks for a
// single native component, including for external container members.
pub(super) fn plain(name: &OsStr) -> bool {
    let Some(s) = name.to_str() else { return false };
    let stem = s
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !s.ends_with([' ', '.'])
        && !s.contains([':', '/', '\\', '\0', '"', '<', '>', '*', '?', '|'])
        && !s.chars().any(char::is_control)
        && !matches!(
            stem.as_str(),
            "NUL" | "CON" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
        )
        && !stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
}

pub(super) fn open_trusted(path: &Path) -> io::Result<Dir> {
    Dir::open_following(path)
}

pub(super) fn open_folder(dir: &Dir, name: &OsStr, create: bool, _: bool) -> io::Result<Dir> {
    if !plain(name) {
        return Err(refused());
    }
    if create {
        dir.make(name)
    } else {
        dir.open(name)
    }
}

// Never adopt an existing folder, even if its name matches this session.
// A failed first open stays failed. Closing twice cannot remove a new
// occupant of the name.
#[derive(Default)]
pub(in crate::scripts::host) struct Temporary(OnceLock<io::Result<(Dir, Dir)>>);

impl Temporary {
    pub(super) fn open(&self, name: &OsStr) -> io::Result<Dir> {
        match self.0.get_or_init(|| private(name)) {
            Ok((_, dir)) => dir.duplicate(),
            Err(_) => Err(refused()),
        }
    }

    pub(super) fn remove(&mut self, name: &OsStr) {
        if let Some(Ok((parent, folder))) = self.0.take() {
            let _ = parent.remove(name, folder);
        }
    }
}

fn private(name: &OsStr) -> io::Result<(Dir, Dir)> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Security::{
        ACE_HEADER, ACL, ACL_REVISION, CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE,
        SECURITY_DESCRIPTOR, SE_DACL_PRESENT, SE_DACL_PROTECTED, SID, SID_IDENTIFIER_AUTHORITY,
    };
    use winsafe::{co::FILE_VOL, GetVolumeInformation, GetVolumePathName};

    let path = std::env::temp_dir();
    let volume = GetVolumePathName(path.to_str().ok_or_else(refused)?).map_err(|_| refused())?;
    let mut flags = FILE_VOL::default();
    GetVolumeInformation(Some(&volume), None, None, None, Some(&mut flags), None)
        .map_err(|_| refused())?;
    if !flags.has(FILE_VOL::PERSISTENT_ACLS) || !plain(name) {
        return Err(refused());
    }
    let parent = open_trusted(&path)?;
    // Create with a protected DACL, never a window of inherited access.
    // A single ACCESS_ALLOWED_ACE ends with a variable-length SID. Owner
    // Rights (S-1-3-4) has one subauthority, exactly the size of SID.
    #[repr(C)]
    struct AllowOwner {
        header: ACE_HEADER,
        mask: u32,
        sid: SID,
    }
    #[repr(C)]
    struct OwnerOnly {
        acl: ACL,
        allow: AllowOwner,
    }
    let mut access = OwnerOnly {
        acl: ACL {
            AclRevision: ACL_REVISION as u8,
            AclSize: size_of::<OwnerOnly>() as u16,
            AceCount: 1,
            Sbz1: 0,
            Sbz2: 0,
        },
        allow: AllowOwner {
            header: ACE_HEADER {
                AceType: 0, // ACCESS_ALLOWED_ACE_TYPE
                AceFlags: (CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE) as u8,
                AceSize: size_of::<AllowOwner>() as u16,
            },
            mask: AccessMode::FILE_ALL_ACCESS.bits(),
            sid: SID {
                Revision: 1,
                SubAuthorityCount: 1,
                IdentifierAuthority: SID_IDENTIFIER_AUTHORITY {
                    Value: [0, 0, 0, 0, 0, 3],
                },
                SubAuthority: [4],
            },
        },
    };
    // fs_at passes the descriptor synchronously to the create call.
    let created = OpenOptions::default()
        .create_new(true)
        .security_descriptor(SECURITY_DESCRIPTOR {
            Revision: 1,
            Sbz1: 0,
            Control: SE_DACL_PRESENT | SE_DACL_PROTECTED,
            Owner: null_mut(),
            Group: null_mut(),
            Sacl: null_mut(),
            Dacl: std::ptr::from_mut(&mut access).cast(),
        })
        .mkdir_at(&parent.handle, name)?;
    // Release the create handle's DELETE access before a rename holds
    // the parent chain against moves. Reopen through the handle itself.
    let handle = OpenOptions::default()
        .desired_access((AccessMode::FILE_READ_ATTRIBUTES | AccessMode::FILE_LIST_DIRECTORY).bits())
        .open_path_at(&created, "")?;
    Ok((parent, Dir { handle }))
}

pub(super) struct Stat {
    pub kind: Kind,
    pub links: u64,
    pub size: u64,
    pub key: FileKey,
}

pub(super) fn stat(dir: &Dir, name: &OsStr) -> io::Result<Stat> {
    let file = dir.entry(name, 0)?;
    info(&file)
}

fn info(file: &File) -> io::Result<Stat> {
    use std::os::windows::fs::MetadataExt;
    let meta = file.metadata()?;
    let kind = if meta.file_attributes() & 0x400 != 0 {
        Kind::Other
    } else if meta.is_dir() {
        Kind::Folder
    } else if meta.is_file() {
        Kind::File
    } else {
        Kind::Other
    };
    Ok(Stat {
        kind,
        links: link_count(file)?,
        size: meta.len(),
        key: identity(file)?,
    })
}

fn checked(file: File) -> io::Result<(File, FileKey)> {
    let stat = info(&file)?;
    if stat.kind != Kind::File || stat.links != 1 {
        return Err(refused());
    }
    Ok((file, stat.key))
}

pub(super) fn open_file(dir: &Dir, name: &OsStr) -> io::Result<File> {
    if !plain(name) {
        return Err(refused());
    }
    checked(dir.read_file(name)?).map(|(file, _)| file)
}

pub(super) fn open_data_file(dir: &Dir, name: &OsStr) -> io::Result<(File, FileKey)> {
    let access = AccessMode::FILE_READ_DATA | AccessMode::FILE_WRITE_DATA;
    match dir.entry(name, access.bits()) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            checked(dir.entry(name, AccessMode::FILE_READ_DATA.bits())?)
        }
        result => checked(result?),
    }
}

pub(super) fn writable(dir: &Dir, name: &OsStr) -> io::Result<()> {
    match dir.kind(name)? {
        Some(Kind::File) | None => Ok(()),
        _ => Err(refused()),
    }
}

pub(super) fn replace(dir: &Dir, name: &OsStr, bytes: &[u8], _: bool) -> io::Result<()> {
    writable(dir, name)?;
    let temp = format!(".openmaker-{}.tmp", crate::recalc::random_uuid());
    let from = OsStr::new(&temp);
    // Keep DELETE on our own new file so failed writes are cleaned up
    // by handle, never by a name that could have changed hands.
    let mut file = OpenOptions::default()
        .create_new(true)
        .write(fs_at::OpenOptionsWriteMode::Write)
        .desired_access(
            (AccessMode::FILE_WRITE_DATA | AccessMode::FILE_READ_ATTRIBUTES | AccessMode::DELETE)
                .bits(),
        )
        .open_at(&dir.handle, from)?;
    let result = file.write_all(bytes).and_then(|()| {
        let staged = stat(dir, from)?;
        if staged.key != identity(&file)? || staged.kind != Kind::File || staged.links != 1 {
            return Err(refused());
        }
        dir.replace(from, name)
    });
    if result.is_err() {
        let _ = file.delete_by_handle();
    }
    result
}

pub(super) fn remove(dir: &Dir, name: &OsStr) -> io::Result<()> {
    let (file, _) = checked(dir.entry(name, AccessMode::DELETE.bits())?)?;
    file.delete_by_handle().map_err(|(_, e)| e)
}

pub(super) fn rename(dir: &Dir, from: &OsStr, to: &OsStr) -> io::Result<()> {
    dir.rename_new(from, to)
}
