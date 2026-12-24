//! BackOtter: which inode a path of the destination, or a file open there,
//! leads to, for the restore: it writes the contents of one file to each,
//! whatever names the destination has for it (`commands::restore`'s
//! `prepare` and `files_writer`).

use std::{
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
};

/// BackOtter: an inode of the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Inode {
    /// Its device and number.
    numbers: (u64, u64),
    /// The subvolume it is in, on btrfs and bcachefs where the system says
    /// (Linux 6.10), else 0: the files and directories of a bcachefs
    /// snapshot have the device and the numbers of its origin's. On an
    /// overlay, that of the layer which has it, if that is on one of them.
    subvolume: u64,
    /// When it was made, by the clock, where the subvolume is known, else 0:
    /// on an overlay, a file of a lower layer that was opened for writing
    /// keeps its number in the upper one's subvolume, which can have a file
    /// with that number.
    born: (i64, u32),
    /// How many names it has.
    pub(crate) links: u64,
    /// Whether it is a directory.
    pub(crate) is_dir: bool,
    /// Whether it is a regular file.
    pub(crate) is_file: bool,
    /// Whether it is mounted at the path, as a file or directory can be too
    /// (a bind mount): it can't be removed there, nor another put in its
    /// place. Known on Linux only.
    pub(crate) mounted: bool,
    /// The mount that the path leads to it by, where the system says (Linux
    /// 5.8), else 0.
    pub(super) mount: u64,
}

impl Inode {
    /// What is at `path`, a symlink itself, if anything is.
    pub(crate) fn at(path: &Path) -> Option<Self> {
        Self::look(path, false)
    }

    /// What `path` leads to, through a symlink there too.
    pub(crate) fn behind(path: &Path) -> Option<Self> {
        Self::look(path, true)
    }

    fn look(path: &Path, follow: bool) -> Option<Self> {
        // BackOtter: past PATH_MAX, through a short path to it.
        let path = &*walkdir::short_path(path);
        #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
            let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
            match statx(libc::AT_FDCWD, &path, flags) {
                Ok(inode) => return Some(inode),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
                Err(_) => {}
            }
        }
        let m = if follow {
            std::fs::metadata(path)
        } else {
            std::fs::symlink_metadata(path)
        };
        Self::from_metadata(&m.ok()?)
    }

    /// A new file with one name, which `key` alone tells from others, as a
    /// restore with `--dry-run` would have made it.
    pub(crate) const fn made(key: u64) -> Self {
        Self {
            numbers: (u64::MAX, key),
            subvolume: 0,
            born: (0, 0),
            links: 1,
            is_dir: false,
            is_file: true,
            mounted: false,
            mount: 0,
        }
    }

    /// What `file` is open on.
    pub(crate) fn of(file: &File) -> Option<Self> {
        #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
        {
            use std::os::fd::AsRawFd;
            if let Ok(inode) = statx(file.as_raw_fd(), c"", libc::AT_EMPTY_PATH) {
                return Some(inode);
            }
        }
        Self::from_metadata(&file.metadata().ok()?)
    }

    /// The [`Self::entry`] of what has the name `path` in its directory,
    /// beneath what is mounted there.
    pub(crate) fn entry_beneath(path: &Path) -> Option<(u64, u64, u64)> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirEntryExt;
            let dir = path.parent()?;
            let mut entries = std::fs::read_dir(walkdir::short_path(dir)).ok()?;
            let entry = entries.find_map(|entry| {
                let entry = entry.ok()?;
                (path.file_name() == Some(&entry.file_name())).then_some(entry)
            })?;
            let (device, subvolume, _) = Self::behind(dir)?.entry();
            Some((device, subvolume, entry.ino()))
        }
        #[cfg(not(unix))]
        {
            _ = path;
            None
        }
    }

    /// What a directory on its file system and in its subvolume says of it.
    pub(crate) const fn entry(&self) -> (u64, u64, u64) {
        (self.numbers.0, self.subvolume, self.numbers.1)
    }

    /// From its metadata: before Linux 4.11, where a container refuses
    /// `statx(2)`, and on every other system.
    #[allow(clippy::unnecessary_wraps)]
    fn from_metadata(m: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                numbers: (m.dev(), m.ino()),
                subvolume: 0,
                born: (0, 0),
                links: m.nlink(),
                is_dir: m.is_dir(),
                is_file: m.is_file(),
                mounted: false,
                mount: 0,
            })
        }
        #[cfg(not(unix))]
        {
            _ = m;
            None
        }
    }

    /// A hash of what tells it from any other.
    pub(crate) fn key(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        (self.numbers, self.subvolume, self.born).hash(&mut hasher);
        hasher.finish()
    }

    /// Whether a backup takes both for one: a bcachefs snapshot's and its
    /// origin's too.
    pub(crate) fn has_numbers_of(&self, other: &Self) -> bool {
        self.numbers == other.numbers
    }

    /// Its file system, mount and subvolume: what [`Self::volume`] goes by,
    /// which is the same for the same three.
    pub(crate) const fn on(&self) -> (u64, u64, u64) {
        (self.numbers.0, self.mount, self.subvolume)
    }

    /// A hash of the volume that it is on, a directory at `path`: no hard
    /// link can be made from one to another. That is sure of two file
    /// systems, or mounts, and of two subvolumes of a bcachefs, which has one
    /// device number for all. One of btrfs has its own, and on an overlay,
    /// where the layers' subvolumes show, links are made throughout.
    pub(crate) fn volume(&self, path: &Path) -> u64 {
        let (device, mount, mut subvolume) = self.on();
        if subvolume != 0 && !on_bcachefs(path) {
            subvolume = 0;
        }
        let mut hasher = DefaultHasher::new();
        (device, mount, subvolume).hash(&mut hasher);
        hasher.finish()
    }

    /// Whether [`Self::key`] doesn't tell it, a directory at `path`, for
    /// long: on an overlay whose layers' subvolumes show, the first change in
    /// a directory of a lower one gives it another, as it is copied to the
    /// upper one. Its numbers alone stay, but others there can have them too.
    pub(crate) fn may_change(&self, path: &Path) -> bool {
        #[cfg(target_os = "linux")]
        {
            const OVERLAYFS_SUPER_MAGIC: u32 = 0x794c_7630;
            self.subvolume != 0 && fs_type(path) == Some(OVERLAYFS_SUPER_MAGIC)
        }
        #[cfg(not(target_os = "linux"))]
        {
            _ = path;
            false
        }
    }
}

/// The type of the file system `path` is on (`statfs(2)`'s `f_type`).
#[cfg(target_os = "linux")]
fn fs_type(path: &Path) -> Option<u32> {
    // BackOtter: past PATH_MAX, through a short path to it.
    super::sparse::statfs_type_path(&walkdir::short_path(path)).ok()
}

/// Whether `path` is on bcachefs.
fn on_bcachefs(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        fs_type(path) == Some(super::sparse::BCACHEFS_SUPER_MAGIC)
    }
    #[cfg(not(target_os = "linux"))]
    {
        _ = path;
        false
    }
}

/// Whether the file system `path` is on is of a type that can share a
/// file's data with a clone of it (`FICLONE`). For all that this says, it may
/// have been made without (XFS), or refuse it for a file; others can too, as
/// ZFS: only trying tells, which `--dry-run` doesn't.
pub(crate) fn may_clone(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use super::sparse::{BCACHEFS_SUPER_MAGIC, BTRFS_SUPER_MAGIC};
        const XFS_SUPER_MAGIC: u32 = 0x5846_5342;
        let can = [BTRFS_SUPER_MAGIC, BCACHEFS_SUPER_MAGIC, XFS_SUPER_MAGIC];
        fs_type(path).is_some_and(|on| can.contains(&on))
    }
    #[cfg(not(target_os = "linux"))]
    {
        _ = path;
        false
    }
}

/// `statx(2)` of `path`, in the directory `dir`, with `flags`. By its number:
/// not every libc we build with has the call.
#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
fn statx(dir: libc::c_int, path: &std::ffi::CStr, flags: libc::c_int) -> std::io::Result<Inode> {
    let wanted =
        libc::STATX_BASIC_STATS | libc::STATX_BTIME | libc::STATX_SUBVOL | libc::STATX_MNT_ID;
    let mut buf = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: `path` ends with a NUL, and the kernel fills in no more than
    // the 256 bytes that a `struct statx` always has.
    let done = unsafe {
        libc::syscall(
            libc::SYS_statx,
            dir,
            path.as_ptr(),
            flags,
            wanted,
            buf.as_mut_ptr(),
        )
    };
    if done != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: zeroed above, which is valid for its integers, and filled in.
    let there = unsafe { buf.assume_init() };
    let device = (u64::from(there.stx_dev_major) << 32) | u64::from(there.stx_dev_minor);
    let said = |what, value| if there.stx_mask & what != 0 { value } else { 0 };
    let mount_root = u64::from(libc::STATX_ATTR_MOUNT_ROOT.unsigned_abs());
    let subvolume = said(libc::STATX_SUBVOL, there.stx_subvol);
    let born = there.stx_btime;
    let born = (subvolume != 0).then_some((born.tv_sec, born.tv_nsec));
    let kind = libc::mode_t::from(there.stx_mode) & libc::S_IFMT;
    Ok(Inode {
        numbers: (device, there.stx_ino),
        subvolume,
        born: born.unwrap_or_default(),
        links: there.stx_nlink.into(),
        is_dir: kind == libc::S_IFDIR,
        is_file: kind == libc::S_IFREG,
        mounted: there.stx_attributes & mount_root != 0,
        mount: said(libc::STATX_MNT_ID, there.stx_mnt_id),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// QA 32: an inode is told from any other, is the same one under each
    /// of its names and through a handle, and a symlink is one of its own.
    #[test]
    fn inodes_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let [file, name, other, link, none] =
            ["file", "name", "other", "link", "none"].map(|name| dir.path().join(name));
        for path in [&file, &other] {
            std::fs::write(path, "data").unwrap();
        }
        std::fs::hard_link(&file, &name).unwrap();
        std::os::unix::fs::symlink("file", &link).unwrap();

        let at = |path: &Path| Inode::at(path).unwrap();
        assert_eq!(at(&file), at(&name));
        assert_eq!(at(&file), Inode::of(&File::open(&name).unwrap()).unwrap());
        assert_eq!((at(&file).links, at(&other).links), (2, 1));
        for path in [other.as_path(), &link, dir.path()] {
            assert_ne!(at(&file).key(), at(path).key(), "{}", path.display());
            assert_eq!(at(&file).volume(&file), at(path).volume(path));
        }
        assert_eq!([&file, &link].map(|path| at(path).is_dir), [false; 2]);
        assert_eq!([&file, &link].map(|path| at(path).is_file), [true, false]);
        assert!(!at(dir.path()).is_file);
        assert_eq!(Inode::behind(&link), Some(at(&file)));
        assert!(at(dir.path()).is_dir);
        assert!(!at(&file).mounted);
        assert_eq!((Inode::at(&none), Inode::behind(&none)), (None, None));

        let mut copied_up = at(&file);
        copied_up.born.0 += 1;
        assert_ne!(copied_up.key(), at(&file).key());
        assert_eq!(copied_up.volume(&file), at(&file).volume(&file));

        let mut snapshot = at(&file);
        snapshot.subvolume += 1;
        assert_ne!(snapshot.key(), at(&file).key());
        #[cfg(target_os = "linux")]
        assert_ne!(
            snapshot.volume(&file) == at(&file).volume(&file),
            on_bcachefs(&file)
        );
        assert!(snapshot.has_numbers_of(&at(&file)));
        assert!(!snapshot.has_numbers_of(&at(&other)));
    }
}
