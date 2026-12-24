//! BackOtter: what is mounted where, for the restore, on Linux: a directory
//! or file of the destination can be there by two paths (a bind mount), and
//! what is done by one of them shows by the other (`commands::restore`'s
//! `places`).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use super::Inode;

/// BackOtter: the mounts that this process sees, by their ids
/// ([`Inode`]'s), as `/proc/self/mountinfo` says (`proc_pid_mountinfo(5)`);
/// none on another system, or where that can't be read.
#[derive(Debug, Default)]
pub(crate) struct Mounts(BTreeMap<u64, Mount>);

/// BackOtter: a mount.
#[derive(Debug, PartialEq, Eq)]
struct Mount {
    /// The device number of its file system (`8:1`).
    device: Vec<u8>,
    /// What of that is mounted: a directory or file, by its path there.
    root: PathBuf,
    /// Where it is mounted.
    at: PathBuf,
    /// Whether it is mounted read-only.
    read_only: bool,
    /// Whether it is an overlay, of a file system type of that name.
    overlay: bool,
}

impl Mounts {
    /// Those that there are now.
    pub(crate) fn read() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::parse(&std::fs::read("/proc/self/mountinfo").unwrap_or_default())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::default()
        }
    }

    /// Those of `text`, a mountinfo's.
    #[cfg(target_os = "linux")]
    fn parse(text: &[u8]) -> Self {
        let mounts = text.split(|byte| *byte == b'\n').filter_map(|line| {
            let mut fields = line.split(|byte| *byte == b' ');
            let id = str::from_utf8(fields.next()?).ok()?.parse().ok()?;
            let mount = Mount {
                device: fields.nth(1)?.to_vec(),
                root: unescaped(fields.next()?),
                at: unescaped(fields.next()?),
                read_only: (fields.next()?.split(|byte| *byte == b',')).any(|opt| opt == b"ro"),
                // After what it shares with others, any number of fields.
                overlay: fields.skip_while(|field| field != b"-").nth(1) == Some(b"overlay"),
            };
            Some((id, mount))
        });
        Self(mounts.collect())
    }

    /// Whether the name that the file `there` is mounted from has gone, or
    /// has another file since: any that it has is another.
    pub(crate) fn lost_name(&self, there: &Inode) -> bool {
        let mount = self.0.get(&there.mount);
        mount.is_some_and(|mount| {
            let root = mount.root.as_os_str().as_encoded_bytes();
            root.ends_with(b"//deleted")
        })
    }

    /// What tells the directory `there`, at `dir`, or where a symlink there
    /// leads to, from any other as long as none is renamed: its file system's
    /// device number, and its path in that. `None` if its mount isn't known.
    pub(crate) fn path_in(&self, there: &Inode, dir: &Path) -> Option<(&[u8], PathBuf)> {
        let mount = self.0.get(&there.mount)?;
        let dir = dir.canonicalize().ok()?;
        let below = dir.strip_prefix(&mount.at).ok()?;
        Some((&mount.device, mount.root.join(below)))
    }

    /// Whether `there` is on an overlay (Linux 5.8): what it is known by there
    /// changes as the first write to it, or the first change in a directory,
    /// copies it from a lower layer to the upper one, and it can have the
    /// numbers of another file.
    pub(crate) fn is_overlay(&self, there: &Inode) -> bool {
        (self.0.get(&there.mount)).is_some_and(|mount| mount.overlay)
    }

    /// Whether `there` can't be written by the path that leads to it here, as
    /// that is mounted read-only.
    pub(crate) fn is_read_only(&self, there: &Inode) -> bool {
        (self.0.get(&there.mount)).is_some_and(|mount| mount.read_only)
    }

    /// Whether the directory `there` is read-only here
    /// ([`Self::is_read_only`]), but is in the directory `dest` by another
    /// path too, or some of it is, which can be written by.
    pub(crate) fn written_elsewhere(&self, there: &Inode, dest: &Path) -> bool {
        let this = self.0.get(&there.mount);
        let Some(this) = this.filter(|this| this.read_only) else {
            return false;
        };
        let Ok(dest) = dest.canonicalize() else {
            return false;
        };
        let others = self.0.iter();
        let mut others = others
            .filter_map(|(id, other)| Some((id, other.path_of(this)?)))
            .filter(|(_, at)| at.starts_with(&dest));
        // Something else may be mounted there, over it.
        others.any(|(id, at)| Inode::at(&at).is_some_and(|there| there.mount == *id))
    }
}

impl Mount {
    /// Where this one, not read-only, has what `other` shows, or the part of
    /// it that it has.
    fn path_of(&self, other: &Self) -> Option<PathBuf> {
        if self.read_only || self.device != other.device {
            return None;
        }
        match other.root.strip_prefix(&self.root) {
            Ok(below) if below != Path::new("") => Some(self.at.join(below)),
            Err(_) if !self.root.starts_with(&other.root) => None,
            _ => Some(self.at.clone()),
        }
    }
}

/// BackOtter: a path of a mountinfo, which has blanks and backslashes in
/// octal (`\040`).
#[cfg(target_os = "linux")]
fn unescaped(mut text: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;

    let mut path = Vec::with_capacity(text.len());
    while let [byte, rest @ ..] = text {
        let octal = rest.get(..3).filter(|_| *byte == b'\\');
        let octal = octal.and_then(|octal| str::from_utf8(octal).ok());
        let octal = octal.and_then(|octal| u8::from_str_radix(octal, 8).ok());
        path.push(octal.unwrap_or(*byte));
        text = if octal.is_some() { &rest[3..] } else { rest };
    }
    PathBuf::from(std::ffi::OsString::from_vec(path))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// QA 32: what is mounted where, read-only or not, by the mount's own
    /// options, not its file system's, and what is an overlay, whatever else
    /// is said of it.
    #[test]
    fn mountinfo_read() {
        let mounts = Mounts::parse(
            b"36 1 8:1 / / rw,noatime shared:1 - ext4 /dev/sda1 rw\n\
              40 36 8:1 /usr /srv/a\\040root/usr ro,noatime master:2 - ext4 /dev/sda1 rw\n\
              41 36 8:1 /etc/hosts//deleted /srv/hosts rw,relatime - ext4 /dev/sda1 ro\n\
              42 36 0:9 / /ov rw shared:3 master:1 - overlay none rw,lowerdir=/a\n\
              43 36 0:8 /overlay /ov/d rw - fuse.x overlay rw\n\
              no mount\n",
        );
        let mount = |device: &str, root: &str, at: &str| Mount {
            device: device.into(),
            root: root.into(),
            at: at.into(),
            read_only: at.ends_with("usr"),
            overlay: at == "/ov",
        };
        let expected = [
            (36, mount("8:1", "/", "/")),
            (40, mount("8:1", "/usr", "/srv/a root/usr")),
            (41, mount("8:1", "/etc/hosts//deleted", "/srv/hosts")),
            (42, mount("0:9", "/", "/ov")),
            (43, mount("0:8", "/overlay", "/ov/d")),
        ];
        assert_eq!(mounts.0, BTreeMap::from(expected));
        for (text, path) in [
            ("/a\\134\\011b", "/a\\\tb"),
            ("/a\\04", "/a\\04"),
            ("\\", "\\"),
        ] {
            assert_eq!(unescaped(text.as_bytes()), Path::new(path));
        }
    }

    /// QA 32: a directory is told from others by its path in its file system,
    /// whatever path leads to it here.
    #[test]
    fn directories_by_their_paths() {
        let scratch = tempfile::tempdir().unwrap();
        let [below, link] = ["a/b", "link"].map(|name| scratch.path().join(name));
        std::fs::create_dir_all(&below).unwrap();
        std::os::unix::fs::symlink("a", &link).unwrap();
        let mounts = Mounts::read();
        let path_in = |dir: &Path| mounts.path_in(&Inode::behind(dir)?, dir);
        // Before Linux 5.8 a directory doesn't say on which mount it is.
        let Some((device, top)) = path_in(scratch.path()) else {
            assert_eq!(Inode::at(&below).unwrap().mount, 0);
            return;
        };
        let expected = Some((device, top.join("a/b")));
        assert_eq!(path_in(&below), expected);
        assert_eq!(path_in(&link.join("b")), expected);
    }

    /// QA 32: where one mount has what another shows: the same, what is
    /// below its own, or a part of it.
    #[test]
    fn one_mount_in_another() {
        let mount = |device: &str, root: &str, read_only| Mount {
            device: device.into(),
            root: root.into(),
            at: "/m".into(),
            read_only,
            overlay: false,
        };
        let shows = mount("8:1", "/usr/share", true);
        for (other, at) in [
            (mount("8:1", "/usr/share", false), Some("/m")),
            (mount("8:1", "/", false), Some("/m/usr/share")),
            (mount("8:1", "/usr/share/doc", false), Some("/m")),
            (mount("8:1", "/usr/sharedoc", false), None),
            (mount("8:1", "/usr", true), None),
            (mount("8:2", "/", false), None),
        ] {
            assert_eq!(other.path_of(&shows).as_deref(), at.map(Path::new));
        }
    }
}
