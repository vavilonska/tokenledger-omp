use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    path::{Component, Path},
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Utc};

use super::mapper::{parse_statusline, QuotaParseError};
use crate::models::QuotaWindow;

const SNAPSHOT_PATH_ENV: &str = "ANTIGRAVITY_STATUSLINE_SNAPSHOT_PATH";
const MAX_BYTES: u64 = 64 * 1024;
const MAX_AGE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum SnapshotError {
    #[error("statusline snapshot is missing")]
    Missing,
    #[error("statusline snapshot requires a supported local path to a regular file, without symbolic links or Windows reparse points")]
    UnsafePath,
    #[error("statusline snapshot could not be read")]
    Unavailable,
    #[error("statusline snapshot exceeds 64 KiB")]
    TooLarge,
    #[error("statusline snapshot is older than five minutes")]
    Stale,
    #[error("statusline snapshot has a future modification time")]
    Future,
    #[error("statusline snapshot changed during the read")]
    Changed,
    #[error("statusline snapshot JSON has no valid quota buckets")]
    InvalidQuota,
    #[error("all statusline quota buckets have passed their reset time")]
    ExpiredWindows,
}

impl From<io::Error> for SnapshotError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::Missing,
            _ => Self::Unavailable,
        }
    }
}

pub(super) fn is_available(default_path: &Path) -> bool {
    quotas(default_path, Utc::now()).is_ok()
}

pub(super) fn quotas(
    default_path: &Path,
    now: DateTime<Utc>,
) -> Result<(Option<String>, Vec<QuotaWindow>), SnapshotError> {
    selected_quotas(
        default_path,
        std::env::var_os(SNAPSHOT_PATH_ENV).as_deref(),
        now,
    )
}

fn selected_quotas(
    default_path: &Path,
    override_path: Option<&OsStr>,
    now: DateTime<Utc>,
) -> Result<(Option<String>, Vec<QuotaWindow>), SnapshotError> {
    let bytes = read_snapshot(override_path.map_or(default_path, Path::new))?;
    parse_statusline(&bytes, now).map_err(|error| match error {
        QuotaParseError::Invalid => SnapshotError::InvalidQuota,
        QuotaParseError::Expired => SnapshotError::ExpiredWindows,
    })
}

fn read_snapshot(path: &Path) -> Result<Vec<u8>, SnapshotError> {
    let bytes = path.as_os_str().as_encoded_bytes();
    // Path components normalize trailing separators and `/.`, which are not file paths.
    let basename = bytes
        .rsplit(|&byte| byte == b'/' || (cfg!(windows) && byte == b'\\'))
        .next();
    if !path.is_absolute()
        || bytes.contains(&0)
        || matches!(basename, Some(b"" | b"."))
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(SnapshotError::UnsafePath);
    }

    let file = platform::open(path)?;
    let before = checked_metadata(&file)?;
    let mut payload = Vec::with_capacity(before.0 as usize);
    // The pre-read size is at most MAX_BYTES and caps I/O even if the file grows.
    (&file).take(before.0).read_to_end(&mut payload)?;
    let after = checked_metadata(&file)?;
    if before != after || payload.len() as u64 != before.0 {
        return Err(SnapshotError::Changed);
    }
    Ok(payload)
}

fn checked_metadata(file: &File) -> Result<(u64, SystemTime), SnapshotError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(SnapshotError::UnsafePath);
    }
    if metadata.len() > MAX_BYTES {
        return Err(SnapshotError::TooLarge);
    }
    let modified = metadata.modified()?;
    check_freshness(modified, SystemTime::now())?;
    Ok((metadata.len(), modified))
}

fn check_freshness(modified: SystemTime, now: SystemTime) -> Result<(), SnapshotError> {
    let age = now
        .duration_since(modified)
        .map_err(|_| SnapshotError::Future)?;
    if age > MAX_AGE {
        return Err(SnapshotError::Stale);
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unix_parts(
    path: &Path,
) -> Result<std::iter::Peekable<std::path::Components<'_>>, SnapshotError> {
    let mut parts = path.components().peekable();
    if path.as_os_str().as_encoded_bytes().starts_with(b"//")
        || parts.next() != Some(Component::RootDir)
        || parts.peek().is_none()
    {
        return Err(SnapshotError::UnsafePath);
    }
    Ok(parts)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn classify_unix(error: rustix::io::Errno) -> SnapshotError {
    use rustix::io::Errno;

    match error {
        Errno::NOENT => SnapshotError::Missing,
        Errno::LOOP | Errno::NOTDIR | Errno::ISDIR => SnapshotError::UnsafePath,
        _ => SnapshotError::Unavailable,
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::io::{self, BufRead, BufReader, Read};

    use rustix::{
        fd::AsFd,
        fs::{self, FileType, Mode, OFlags, PROC_SUPER_MAGIC},
        path::DecInt,
    };

    use super::{classify_unix, unix_parts, Component, File, Path, SnapshotError};

    pub(super) fn open(path: &Path) -> Result<File, SnapshotError> {
        let mut parts = unix_parts(path)?;
        let flags = OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let directories = flags | OFlags::DIRECTORY;
        let mut fd = fs::open("/", directories, Mode::empty()).map_err(classify_unix)?;
        // Keep all descriptor lookups relative to the kernel's procfs directory.
        let proc = fs::open(
            "/proc/self",
            OFlags::PATH | OFlags::CLOEXEC | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(|_| SnapshotError::Unavailable)?;
        if fs::fstatfs(&proc).map_err(classify_unix)?.f_type != PROC_SUPER_MAGIC {
            return Err(SnapshotError::UnsafePath);
        }
        let fdinfo = fs::openat(&proc, "fdinfo", directories, Mode::empty())
            .map_err(|_| SnapshotError::Unavailable)?;
        let mut info = String::new();
        let mut mount = mount_id(&fdinfo, &fd, &mut info)?;
        require_local_mount(&proc, mount, true)?;

        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(SnapshotError::UnsafePath);
            };
            let child_flags = if parts.peek().is_some() {
                directories
            } else {
                flags
            };
            // O_PATH does not open device drivers or trigger unmounted automounts.
            let child = fs::openat(&fd, name, child_flags, Mode::empty()).map_err(classify_unix)?;
            // A live parent keeps its mount ID from being reused during comparison.
            let child_mount = mount_id(&fdinfo, &child, &mut info)?;
            if child_mount != mount {
                require_local_mount(&proc, child_mount, false)?;
                mount = child_mount;
            }
            fd = child;
        }

        let stat = fs::fstat(&fd).map_err(classify_unix)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(SnapshotError::UnsafePath);
        }
        // Follow only the kernel's link to the pinned inode, not the supplied path again.
        let handles = fs::openat(&proc, "fd", directories, Mode::empty())
            .map_err(|_| SnapshotError::Unavailable)?;
        let readable = fs::openat(
            handles,
            DecInt::from_fd(&fd),
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(classify_unix)?;
        Ok(File::from(readable))
    }

    fn mount_id(fdinfo: impl AsFd, fd: impl AsFd, info: &mut String) -> Result<u64, SnapshotError> {
        let info_fd = fs::openat(
            fdinfo,
            DecInt::from_fd(fd),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| SnapshotError::Unavailable)?;
        info.clear();
        File::from(info_fd).read_to_string(info)?;
        info.lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))
            .and_then(|id| id.trim().parse().ok())
            .ok_or(SnapshotError::UnsafePath)
    }

    fn require_local_mount(
        proc: impl AsFd,
        mount: u64,
        process_root: bool,
    ) -> Result<(), SnapshotError> {
        // fstatfs on an unclassified mount may itself contact a remote filesystem.
        let fd = fs::openat(
            proc,
            "mountinfo",
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| SnapshotError::Unavailable)?;
        if !listed_local_mount(BufReader::new(File::from(fd)), mount, process_root)? {
            return Err(SnapshotError::UnsafePath);
        }
        Ok(())
    }

    fn listed_local_mount(
        mut info: impl BufRead,
        mount: u64,
        process_root: bool,
    ) -> io::Result<bool> {
        let id = DecInt::new(mount);
        let mut line = Vec::new();
        while info.read_until(b'\n', &mut line)? != 0 {
            let mut fields = line.split(u8::is_ascii_whitespace);
            if fields.next() == Some(id.as_bytes()) {
                let Some(root) = fields.nth(2) else {
                    return Ok(false);
                };
                let Some(kind) = fields
                    .find(|&field| field == b"-")
                    .and_then(|_| fields.next())
                else {
                    return Ok(false);
                };
                // A normal mount exposes its filesystem root (or its configured btrfs
                // subvolume). A bind of a subtree or individual file does not.
                let direct = process_root
                    || root == b"/"
                    || (kind == b"btrfs"
                        && fields.nth(1).is_some_and(|options| {
                            options
                                .split(|&byte| byte == b',')
                                .any(|option| option.strip_prefix(b"subvol=") == Some(root))
                        }));
                // Overlay can layer remote storage; FUSE and unknown types do not prove locality.
                return Ok(direct
                    && matches!(
                        kind,
                        b"ext2"
                            | b"ext3"
                            | b"ext4"
                            | b"btrfs"
                            | b"xfs"
                            | b"f2fs"
                            | b"zfs"
                            | b"bcachefs"
                            | b"tmpfs"
                            | b"ramfs"
                            | b"msdos"
                            | b"vfat"
                            | b"exfat"
                            | b"ntfs"
                            | b"ntfs3"
                    ));
            }
            line.clear();
        }
        Ok(false)
    }

    #[cfg(test)]
    #[test]
    fn distinguishes_local_volumes_from_mount_redirects() {
        let table = b"21 20 8:1 / /home rw shared:1 - ext4 /dev/sda1 rw\n\
                      22 20 0:2 / /network rw - nfs4 server:/mnt rw\n\
                      23 20 0:3 / /overlay rw - overlay overlay rw\n\
                      24 20 8:1 /nested /redirect rw - ext4 /dev/sda1 rw\n\
                      25 20 0:4 /@home /home rw - btrfs /dev/sda2 rw,subvolid=257,subvol=/@home\n\
                      26 20 0:4 /@home/nested /redirect rw - btrfs /dev/sda2 rw,subvolid=257,subvol=/@home\n\
                      27 20 0:5 / /tmp rw - tmpfs tmpfs rw\n\
                      28 20 0:6 / /userspace rw - fuse.sshfs server:/mnt rw\n";
        for mount in [21, 25, 27] {
            assert!(listed_local_mount(table.as_slice(), mount, false).unwrap());
        }
        for mount in [22, 23, 24, 26, 28, 29] {
            assert!(!listed_local_mount(table.as_slice(), mount, false).unwrap());
        }
        assert!(!listed_local_mount(table.as_slice(), 23, true).unwrap());
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{ffi::c_char, path::PathBuf};

    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, StatFs};

    use super::{classify_unix, unix_parts, Component, File, Path, SnapshotError};

    const MNT_LOCAL: u32 = 0x0000_1000; // Darwin sys/mount.h
    const DATA_VOLUME: &[u8] = b"/System/Volumes/Data";

    pub(super) fn open(path: &Path) -> Result<File, SnapshotError> {
        let mut parts = unix_parts(path)?;
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let directories = flags | OFlags::DIRECTORY;
        let mut fd = fs::open("/", directories, Mode::empty()).map_err(classify_unix)?;
        let mut mount = local_mount(&fd)?;
        let mut prefix = PathBuf::from("/");

        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(SnapshotError::UnsafePath);
            };
            prefix.push(name);
            let open_flags = if parts.peek().is_some() {
                directories
            } else {
                let stat =
                    fs::statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(classify_unix)?;
                if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                    return Err(SnapshotError::UnsafePath);
                }
                // A FIFO swapped in after the stat must not block; the opened
                // file type is checked again before reading from the handle.
                flags | OFlags::NONBLOCK | OFlags::NOCTTY
            };
            let child = fs::openat(&fd, name, open_flags, Mode::empty()).map_err(classify_unix)?;
            let child_mount = local_mount(&child)?;
            let requested = prefix.as_os_str().as_encoded_bytes();
            if mount.f_mntonname != child_mount.f_mntonname
                && !field_is(&child_mount.f_mntonname, requested)
                && !system_data_firmlink(&mount, &child_mount, requested)
            {
                return Err(SnapshotError::UnsafePath);
            }
            mount = child_mount;
            fd = child;
        }
        Ok(File::from(fd))
    }

    fn local_mount(fd: impl rustix::fd::AsFd) -> Result<StatFs, SnapshotError> {
        let stat = fs::fstatfs(fd).map_err(classify_unix)?;
        if stat.f_flags & MNT_LOCAL == 0
            || ![b"apfs".as_slice(), b"hfs", b"msdos", b"exfat", b"ntfs"]
                .into_iter()
                .any(|kind| field_is(&stat.f_fstypename, kind))
        {
            return Err(SnapshotError::UnsafePath);
        }
        Ok(stat)
    }

    fn system_data_firmlink(parent: &StatFs, child: &StatFs, requested: &[u8]) -> bool {
        // macOS exposes the boot volume group's user and temporary directories
        // via system APFS firmlinks. Do not accept a different destination volume.
        matches!(requested, b"/Users" | b"/private")
            && field_is(&parent.f_mntonname, b"/")
            && field_is(&parent.f_fstypename, b"apfs")
            && field_is(&child.f_mntonname, DATA_VOLUME)
            && field_is(&child.f_fstypename, b"apfs")
    }

    fn field_is(field: &[c_char], expected: &[u8]) -> bool {
        field
            .iter()
            .copied()
            .take_while(|&ch| ch != 0)
            .map(|ch| ch as u8)
            .eq(expected.iter().copied())
    }
}

#[cfg(windows)]
mod platform {
    use super::{Component, File, OsStr, Path, SnapshotError};
    use std::{
        ffi::OsString,
        fs::OpenOptions,
        io,
        mem::{size_of, size_of_val},
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, OpenOptionsExt},
            io::{AsRawHandle, FromRawHandle},
        },
        path::Prefix,
        ptr::{null, null_mut},
    };
    use windows_sys::{
        Wdk::{
            Foundation::OBJECT_ATTRIBUTES,
            Storage::FileSystem::{
                NtOpenFile, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
                FILE_SYNCHRONOUS_IO_NONALERT,
            },
        },
        Win32::{
            Foundation::{
                OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, STATUS_FILE_IS_A_DIRECTORY,
                STATUS_IO_REPARSE_TAG_NOT_HANDLED, STATUS_NOT_A_DIRECTORY,
                STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND,
                STATUS_OBJECT_PATH_NOT_FOUND, STATUS_REPARSE_POINT_ENCOUNTERED,
                STATUS_STOPPED_ON_SYMLINK, UNICODE_STRING,
            },
            Storage::FileSystem::{
                GetFileType, QueryDosDeviceW, FILE_ATTRIBUTE_DIRECTORY,
                FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_READ_ATTRIBUTES,
                FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
                FILE_TYPE_DISK, SYNCHRONIZE,
            },
            System::IO::IO_STATUS_BLOCK,
        },
    };

    const DIR_ACCESS: u32 = FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    const FILE_SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_DELETE;
    const DIR_SHARE: u32 = FILE_SHARE | FILE_SHARE_WRITE;

    pub(super) fn open(path: &Path) -> Result<File, SnapshotError> {
        let mut parts = path.components().peekable();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return Err(SnapshotError::UnsafePath);
        };
        let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
            return Err(SnapshotError::UnsafePath);
        };
        if parts.next() != Some(Component::RootDir)
            || parts.peek().is_none()
            || !parts
                .clone()
                .all(|part| matches!(part, Component::Normal(name) if valid_name(name)))
        {
            return Err(SnapshotError::UnsafePath);
        }

        let mut file = open_drive_root(drive)?;
        let mut wide_name = Vec::new();
        while let Some(Component::Normal(name)) = parts.next() {
            let directory = parts.peek().is_some();
            wide_name.clear();
            wide_name.extend(name.encode_wide());
            // Resolve only a basename against the opened parent, never the full path again.
            file = open_child(&file, &mut wide_name, directory)?;
            require_kind(&file, directory)?;
        }
        Ok(file)
    }

    fn valid_name(name: &OsStr) -> bool {
        let bytes = name.as_encoded_bytes();
        if bytes
            .last()
            .is_some_and(|&byte| matches!(byte, b'.' | b' '))
            || bytes
                .iter()
                .any(|&byte| byte < 32 || b"<>:\"/\\|?*".contains(&byte))
        {
            return false;
        }
        let stem = bytes
            .split(|&byte| byte == b'.')
            .next()
            .unwrap_or_default()
            .trim_ascii_end();
        ![
            b"CON".as_slice(),
            b"PRN",
            b"AUX",
            b"NUL",
            b"CONIN$",
            b"CONOUT$",
            b"CLOCK$",
        ]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
            && !stem.get(..3).is_some_and(|prefix| {
                (prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT"))
                    && matches!(&stem[3..], [b'0'..=b'9'] | [0xc2, 0xb9 | 0xb2 | 0xb3])
            })
    }

    fn open_drive_root(drive: u8) -> Result<File, SnapshotError> {
        let name = [u16::from(drive), u16::from(b':'), 0];
        let mut targets = [0; 1024];
        // SAFETY: name is NUL-terminated; targets is writable for its supplied length.
        let len =
            unsafe { QueryDosDeviceW(name.as_ptr(), targets.as_mut_ptr(), targets.len() as u32) };
        if len == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let target = targets[..len as usize]
            .split(|&ch| ch == 0)
            .next()
            .unwrap_or_default();
        if !is_local_volume(target) {
            return Err(SnapshotError::UnsafePath);
        }
        // Open the checked volume, not the drive alias that can be remapped to
        // a network redirector, SUBST directory or arbitrary device.
        let mut root = OsString::from(r"\\?\GLOBALROOT");
        root.push(OsString::from_wide(target));
        root.push("\\");
        let file = OpenOptions::new()
            .access_mode(DIR_ACCESS)
            .share_mode(DIR_SHARE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(root)?;
        require_kind(&file, true)?;
        Ok(file)
    }

    fn is_local_volume(target: &[u16]) -> bool {
        [
            r"\Device\HarddiskVolume",
            r"\Device\Floppy",
            r"\Device\CdRom",
            r"\Device\Ramdisk",
        ]
        .iter()
        .any(|prefix| {
            target.get(prefix.len()..).is_some_and(|suffix| {
                prefix
                    .bytes()
                    .map(u16::from)
                    .eq(target[..prefix.len()].iter().copied())
                    && (!suffix.is_empty() || *prefix == r"\Device\Ramdisk")
                    && suffix
                        .iter()
                        .all(|ch| (u16::from(b'0')..=u16::from(b'9')).contains(ch))
            })
        })
    }

    fn open_child(parent: &File, name: &mut [u16], directory: bool) -> Result<File, SnapshotError> {
        let length = u16::try_from(size_of_val(name)).map_err(|_| SnapshotError::UnsafePath)?;
        let name = UNICODE_STRING {
            Length: length,
            MaximumLength: length,
            Buffer: name.as_mut_ptr(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle(),
            ObjectName: &name,
            Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            SecurityDescriptor: null(),
            SecurityQualityOfService: null(),
        };
        let (access, share, options) = if directory {
            (DIR_ACCESS, DIR_SHARE, FILE_DIRECTORY_FILE)
        } else {
            // Permit atomic replacement, but not concurrent ordinary writer handles.
            (FILE_GENERIC_READ, FILE_SHARE, FILE_NON_DIRECTORY_FILE)
        };
        let mut status_block = IO_STATUS_BLOCK::default();
        let mut handle = null_mut();
        // SAFETY: parent, the counted name and attributes live through the
        // synchronous call; both outputs are writable.
        let status = unsafe {
            NtOpenFile(
                &mut handle,
                access,
                &attributes,
                &mut status_block,
                share,
                options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            )
        };
        match status {
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => {
                Err(SnapshotError::Missing)
            }
            STATUS_REPARSE_POINT_ENCOUNTERED
            | STATUS_IO_REPARSE_TAG_NOT_HANDLED
            | STATUS_STOPPED_ON_SYMLINK
            | STATUS_OBJECT_NAME_INVALID
            | STATUS_FILE_IS_A_DIRECTORY
            | STATUS_NOT_A_DIRECTORY => Err(SnapshotError::UnsafePath),
            status if status >= 0 && !handle.is_null() => {
                // SAFETY: successful NtOpenFile returned a newly owned handle.
                Ok(unsafe { File::from_raw_handle(handle) })
            }
            _ => Err(SnapshotError::Unavailable),
        }
    }

    fn require_kind(file: &File, directory: bool) -> Result<(), SnapshotError> {
        // SAFETY: file owns a valid handle for the duration of the call.
        if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
            return Err(SnapshotError::UnsafePath);
        }
        let attributes = file.metadata()?.file_attributes();
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (attributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        {
            return Err(SnapshotError::UnsafePath);
        }
        Ok(())
    }

    #[cfg(test)]
    #[test]
    fn accepts_only_direct_local_dos_drive_targets() {
        for target in [r"\Device\HarddiskVolume6", r"\Device\Ramdisk"] {
            assert!(is_local_volume(&target.encode_utf16().collect::<Vec<_>>()));
        }
        for target in [
            r"\Device\Mup\server\share",
            r"\Device\LanmanRedirector\server\share",
            r"\??\C:\subst",
            r"\Device\NamedPipe",
            r"\Device\HarddiskVolume6\directory",
        ] {
            assert!(!is_local_volume(&target.encode_utf16().collect::<Vec<_>>()));
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    use super::{File, Path, SnapshotError};

    pub(super) fn open(_: &Path) -> Result<File, SnapshotError> {
        Err(SnapshotError::Unavailable)
    }
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    const PRO: &[u8] = br#"{"plan_tier":"Pro","quota":{"gemini-5h":{"remaining_fraction":0.5}}}"#;
    const FREE: &[u8] = br#"{"plan_tier":"Free","quota":{"gemini-5h":{"remaining_fraction":0.5}}}"#;
    const EXPIRED: &[u8] = br#"{"quota":{"gemini-5h":{"remaining_fraction":0.5,"reset_time":"2026-01-01T00:00:00Z"}}}"#;

    fn temp_root() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        // The fixture must not ask the reader to follow a system temp alias.
        let root = fs::canonicalize(temp.path()).unwrap();
        (temp, root)
    }

    #[test]
    fn an_override_is_exclusive_even_when_unusable() {
        let (_temp, root) = temp_root();
        let default = root.join("default.json");
        let explicit = root.join("explicit.json");
        let now = "2026-01-01T00:01:00Z".parse().unwrap();
        fs::write(&default, PRO).unwrap();
        fs::write(&explicit, FREE).unwrap();

        let (plan, windows) = selected_quotas(&default, None, now).unwrap();
        assert_eq!(plan.as_deref(), Some("Pro"));
        assert_eq!(windows.len(), 1);
        assert_eq!(
            selected_quotas(&default, Some(explicit.as_os_str()), now)
                .unwrap()
                .0
                .as_deref(),
            Some("Free")
        );
        fs::write(&explicit, b"not JSON").unwrap();
        assert!(matches!(
            selected_quotas(&default, Some(explicit.as_os_str()), now),
            Err(SnapshotError::InvalidQuota)
        ));
        fs::write(&explicit, EXPIRED).unwrap();
        assert!(matches!(
            selected_quotas(&default, Some(explicit.as_os_str()), now),
            Err(SnapshotError::ExpiredWindows)
        ));
        fs::remove_file(&explicit).unwrap();
        assert!(matches!(
            selected_quotas(&default, Some(explicit.as_os_str()), now),
            Err(SnapshotError::Missing)
        ));
        for value in ["", "relative.json", "bad\0path.json"] {
            assert!(matches!(
                selected_quotas(&default, Some(OsStr::new(value)), now),
                Err(SnapshotError::UnsafePath)
            ));
        }
    }

    #[test]
    fn rejects_directories_ancestor_jumps_and_file_as_directory_spellings() {
        let (_temp, root) = temp_root();
        let path = root.join("snapshot.json");
        fs::write(&path, PRO).unwrap();
        assert_eq!(read_snapshot(&root), Err(SnapshotError::UnsafePath));
        let mut ancestor_jump = root.as_os_str().to_os_string();
        ancestor_jump.push(if cfg!(windows) {
            r"\missing\..\snapshot.json"
        } else {
            "/missing/../snapshot.json"
        });
        assert_eq!(
            read_snapshot(Path::new(&ancestor_jump)),
            Err(SnapshotError::UnsafePath)
        );
        for suffix in [
            std::path::MAIN_SEPARATOR_STR,
            if cfg!(windows) { "\\." } else { "/." },
        ] {
            let mut invalid = path.as_os_str().to_os_string();
            invalid.push(suffix);
            assert_eq!(
                read_snapshot(Path::new(&invalid)),
                Err(SnapshotError::UnsafePath)
            );
        }
    }

    #[test]
    fn accepts_64_kib_and_rejects_one_extra_byte() {
        let (_temp, root) = temp_root();
        let path = root.join("snapshot.json");
        File::create(&path).unwrap().set_len(MAX_BYTES).unwrap();
        assert_eq!(read_snapshot(&path).unwrap().len() as u64, MAX_BYTES);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert_eq!(read_snapshot(&path), Err(SnapshotError::TooLarge));
    }

    #[test]
    fn requires_recent_nonfuture_file_mtime() {
        let (_temp, root) = temp_root();
        let path = root.join("snapshot.json");
        let now = SystemTime::now();
        for (modified, expected) in [
            (
                now - MAX_AGE - Duration::from_secs(30),
                SnapshotError::Stale,
            ),
            (now + Duration::from_secs(30), SnapshotError::Future),
        ] {
            File::create(&path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(modified))
                .unwrap();
            assert_eq!(read_snapshot(&path), Err(expected));
        }
        assert_eq!(check_freshness(now - MAX_AGE, now), Ok(()));
        assert_eq!(check_freshness(now, now), Ok(()));
        // Windows FILETIME has 100 ns ticks; use a representable step on both sides.
        assert_eq!(
            check_freshness(now - MAX_AGE - Duration::from_micros(1), now),
            Err(SnapshotError::Stale)
        );
        assert_eq!(
            check_freshness(now + Duration::from_micros(1), now),
            Err(SnapshotError::Future)
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symbolic_links_at_the_leaf_and_among_ancestors() {
        use std::os::unix::fs::symlink;

        let (_temp, root) = temp_root();
        let real = root.join("real");
        fs::create_dir(&real).unwrap();
        let target = real.join("snapshot.json");
        fs::write(&target, PRO).unwrap();
        let leaf = root.join("linked.json");
        symlink(&target, &leaf).unwrap();
        let ancestor = root.join("linked-dir");
        symlink(&real, &ancestor).unwrap();
        assert_eq!(read_snapshot(&leaf), Err(SnapshotError::UnsafePath));
        assert_eq!(
            read_snapshot(&ancestor.join("snapshot.json")),
            Err(SnapshotError::UnsafePath)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rejects_fifo_without_a_writer_and_preserves_non_unicode_paths() {
        use rustix::fs::{mkfifoat, Mode, CWD};
        use std::os::unix::ffi::OsStrExt;

        let (_temp, root) = temp_root();
        let fifo = root.join("fifo");
        mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
        assert_eq!(read_snapshot(&fifo), Err(SnapshotError::UnsafePath));
        let snapshot = root.join(OsStr::from_bytes(b"snapshot-\xff.json"));
        fs::write(&snapshot, PRO).unwrap();
        assert_eq!(read_snapshot(&snapshot).unwrap(), PRO);
    }

    #[cfg(windows)]
    #[test]
    fn rejects_a_windows_junction_without_symlink_privilege() {
        use std::{
            os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
            ptr::null_mut,
        };
        use windows_sys::Win32::{
            Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
            System::IO::DeviceIoControl,
        };

        let (_temp, root) = temp_root();
        let real = root.join("real");
        let link = root.join("linked");
        fs::create_dir(&real).unwrap();
        fs::create_dir(&link).unwrap();
        fs::write(real.join("snapshot.json"), PRO).unwrap();

        // MS-FSCC mount-point reparse buffer: substitute and print names are UTF-16.
        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00a4;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xa000_0003;
        let wide: Vec<_> = real.as_os_str().encode_wide().collect();
        assert!(wide.starts_with(&[92, 92, 63, 92])); // \\?\
        let print_name = &wide[4..];
        let print_len = u16::try_from(print_name.len() * 2).unwrap();
        let substitute_len = print_len + 8;
        let data_len = 8 + substitute_len + 2 + print_len + 2;
        let mut data = Vec::with_capacity(8 + usize::from(data_len));
        data.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        for field in [
            data_len,
            0,
            0,
            substitute_len,
            substitute_len + 2,
            print_len,
        ] {
            data.extend(field.to_le_bytes());
        }
        for ch in r"\??\"
            .encode_utf16()
            .chain(print_name.iter().copied())
            .chain([0])
            .chain(print_name.iter().copied())
            .chain([0])
        {
            data.extend(ch.to_le_bytes());
        }
        let handle = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&link)
            .unwrap();
        let mut returned = 0;
        // SAFETY: handle and input buffer are live and no output buffer is needed.
        let ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                data.as_ptr().cast(),
                data.len() as u32,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        assert_ne!(ok, 0, "create junction: {}", io::Error::last_os_error());
        drop(handle);
        let linked_file = link.join("snapshot.json");
        assert_eq!(fs::read(&linked_file).unwrap(), PRO);
        assert_eq!(read_snapshot(&linked_file), Err(SnapshotError::UnsafePath));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_unc_devices_drive_relative_paths_and_streams() {
        for path in [
            r"\\server\share\snapshot.json",
            r"\\?\UNC\server\share\snapshot.json",
            r"\\.\pipe\snapshot.json",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\snapshot.json",
            r"C:snapshot.json",
            r"C:\folder\snapshot.json:stream",
            r"C:\folder\NUL.json",
            r"C:\folder\COM¹.json",
            r"C:\folder.\snapshot.json",
        ] {
            assert_eq!(
                read_snapshot(Path::new(path)),
                Err(SnapshotError::UnsafePath)
            );
        }
    }
}
