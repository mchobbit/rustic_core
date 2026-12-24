//! BackOtter: which file of the snapshot has which place in the
//! destination.
//!
//! Two names of the snapshot can lead to one place there: to one entry,
//! where a directory is there under two paths (a bind mount) or takes two
//! names for one (a case-insensitive one), or to one file, mounted on
//! another or hard-linked where the snapshot has two files. That may have
//! been so at backup too, or not. Both names' contents written there came
//! out as a mix, or as those written last, without an error (QA 32). So a
//! place goes to the first name that leads to it, which the plan asks
//! [`Places`] for each name, and the writer asks again, by the inode it has
//! open, before it changes anything in it ([`Held`], `files_writer`).
//!
//! Whether two names of the snapshot are one file is another question, for
//! the snapshot alone to answer ([`HardlinkKey`](super::HardlinkKey)).

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
};

use jiff::Timestamp;
use walkdir::WalkDir;

use super::RestoreOptions;
use crate::backend::{
    node::{Node, generic_attributes::UNIX_BIRTHTIME},
    osattrs::{self, Inode, Mounts, may_clone},
};

fn hash_of(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// BackOtter: the key of the entry `name` in the directory with the key
/// `dir`.
fn entry_in(dir: u64, name: &OsStr) -> u64 {
    hash_of(&(dir, name))
}

/// BackOtter: what stands for the path `path` in the snapshot in
/// [`Places::link_over`].
pub(super) fn path_key(path: &Path) -> u64 {
    hash_of(&path)
}

/// BackOtter: the contents that the snapshot's files were read with, a hash
/// of its blobs' ids for each. A name of a hard-linked file may not have been
/// read ([`osattrs::unread_size`]: illumos quarantined the file before that):
/// its contents are those that another name was read with, kept here, where
/// the birth time too, which ZFS keeps there, says that both are one file.
#[derive(Debug, Default)]
pub(super) struct Contents(BTreeMap<u64, u64>);

impl Contents {
    pub(super) fn of(&self, node: &Node) -> u64 {
        if osattrs::unread_size(node).is_some() {
            let unread = Self::unread(node);
            return self.0.get(&unread).copied().unwrap_or(unread);
        }
        hash_of(&node.content.as_deref().unwrap_or_default())
    }

    /// Whether `contents` are those of the file `node`, or stand for them.
    pub(super) fn may_be(&self, contents: u64, node: &Node) -> bool {
        contents == self.of(node) || contents == Self::unread(node)
    }

    /// What stands for the contents of the file `node` where it wasn't read.
    pub(super) fn unread(node: &Node) -> u64 {
        let birth = node.meta.generic_attributes.timestamp(UNIX_BIRTHTIME);
        hash_of(&(node.meta.device_id, node.meta.inode, birth))
    }

    /// `node` is a name of a file of the snapshot, read or not.
    pub(super) fn add(&mut self, node: &Node) {
        let attrs = &node.meta.generic_attributes;
        if node.meta.links > 1
            && attrs.timestamp(UNIX_BIRTHTIME).is_some()
            && osattrs::unread_size(node).is_none()
        {
            let contents = self.of(node);
            _ = self.0.entry(Self::unread(node)).or_insert(contents);
        }
    }
}

/// BackOtter: what tells the files of the snapshot that come to one place in
/// the destination apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Source {
    /// Its [`Contents`].
    pub(super) contents: u64,
    /// Its inode number at backup, 0 if the snapshot doesn't say.
    inode: u64,
    /// A hash of its size and times then, 0 if the snapshot doesn't say.
    version: u64,
    /// Whether it was written to, or replaced, after the backup began, for
    /// all that the snapshot says.
    pub(super) late: bool,
}

impl Source {
    /// The file `node` of a snapshot whose backup began at `start`, if known.
    fn of(node: &Node, contents: &Contents, start: Option<Timestamp>) -> Self {
        let meta = &node.meta;
        let version = |ctime| hash_of(&(meta.size, meta.mtime, ctime));
        let after = |ctime| start.is_some_and(|start| ctime > start);
        Self {
            contents: contents.of(node),
            inode: meta.inode,
            version: meta.ctime.map_or(0, version),
            late: meta.ctime.is_some_and(after),
        }
    }

    /// Whether it had the inode number of `other` at backup.
    pub(super) const fn was(self, other: Self) -> bool {
        self.inode != 0 && self.inode == other.inode
    }

    /// Whether it is `other` as that was read: with the same contents then,
    /// if cut into other blobs.
    pub(super) const fn is_as(self, other: Self) -> bool {
        self.was(other) && self.version != 0 && self.version == other.version
    }
}

/// BackOtter: the [`Contents`] of the file of the snapshot that has each
/// inode of the destination, by [`Volumes::file_key`]: of those that the plan
/// came to there, and those that the writer opened.
pub(super) type Held = BTreeMap<u64, u64>;

/// BackOtter: the volumes of the destination ([`Inode::volume`]): its own,
/// and what is mounted in it. A hard-linked file is one on each that it has
/// names on: no link leads from one to another. None where [`Places`]
/// doesn't look.
#[derive(Debug, Default)]
pub(super) struct Volumes {
    /// The paths of the snapshot at which another one begins, with that: the
    /// destination's own ("") first.
    begin: BTreeMap<PathBuf, u64>,
    /// The volume by [`Inode::on`]: what file system it is takes a call.
    on: BTreeMap<(u64, u64, u64), u64>,
    /// Those that are mounted read-only, while the destination has what is
    /// there by another path too, which can be written by
    /// ([`Mounts::written_elsewhere`]); of single files all, as they may be
    /// there by a name that they weren't mounted from.
    read_only: BTreeSet<u64>,
    /// What is mounted where.
    mounts: Mounts,
}

impl Volumes {
    /// Whether a file, `there`, isn't told by its [`Inode::key`] alone: on an
    /// overlay another can have that ([`Inode::is_one`]). It has one name, so
    /// it is told by that.
    fn is_told_by_name(&self, there: &Inode) -> bool {
        there.links < 2 && !there.mounted && self.mounts.is_overlay(there)
    }

    /// Whether what is `there`, if anything, is on an overlay
    /// ([`Mounts::is_overlay`]).
    pub(super) fn is_on_overlay(&self, there: Option<Inode>) -> bool {
        there.is_some_and(|there| self.mounts.is_overlay(&there))
    }

    /// What tells the file that is at the name `path` of the snapshot by now,
    /// `there`, from any other: its key, and where that isn't enough its name,
    /// in lower case, as one that differs by case alone may lead to it too.
    /// Another path to it (a bind mount) is for the plan to know ([`Places`]).
    pub(super) fn file_key(&self, path: &Path, there: &Inode) -> u64 {
        if self.is_told_by_name(there) {
            hash_of(&(there.key(), path.to_string_lossy().to_lowercase()))
        } else {
            there.key()
        }
    }

    /// The volume that the name `path` of the snapshot is on.
    pub(super) fn of(&self, path: &Path) -> u64 {
        if self.begin.is_empty() {
            return 0;
        }
        let begins = path.ancestors().find_map(|path| self.begin.get(path));
        begins.copied().unwrap_or(0)
    }

    /// `path`, and what is below it, is on `volume`.
    fn begin(&mut self, path: &Path, volume: u64) {
        if self.begin.is_empty() || self.of(path) != volume {
            _ = self.begin.insert(path.to_path_buf(), volume);
        }
    }

    /// `path`, and what is below it, is where the directory at `target` is,
    /// or the one that a symlink there leads to, in the destination `dest`.
    fn begin_at(&mut self, path: &Path, target: &Path, dest: &Path) {
        if let Some(there) = Inode::behind(target) {
            let known = self.on.get(&there.on()).copied();
            let volume = known.unwrap_or_else(|| there.volume(target));
            if known.is_none() {
                _ = self.on.insert(there.on(), volume);
                if self.mounts.written_elsewhere(&there, dest) {
                    _ = self.read_only.insert(volume);
                }
            }
            self.begin(path, volume);
        }
    }

    /// `path` is a file mounted there, alone: `there`. No link leads to it or
    /// from it.
    fn begin_alone(&mut self, path: &Path, there: &Inode) {
        let volume = hash_of(&path);
        self.begin(path, volume);
        if self.mounts.is_read_only(there) {
            _ = self.read_only.insert(volume);
        }
    }

    /// Whether what the name `path` of the snapshot leads to can't be written
    /// by it, but may be by another path.
    pub(super) fn is_read_only(&self, path: &Path) -> bool {
        !self.read_only.is_empty() && self.read_only.contains(&self.of(path))
    }
}

/// BackOtter: what is at the place a name leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum There {
    /// No file of the snapshot.
    Nobody,
    /// This one, which has other names there: the entry is this name's own,
    /// and can be taken off it.
    Linked(Source),
    /// This one, mounted at this name, or at one that it has: then the
    /// entry is the only one of what is mounted, or was at backup.
    Mounted(Source),
    /// This one, whose entry it is.
    Same(Source),
}

/// BackOtter: the place of a name of a regular file in the destination.
#[derive(Debug, Clone, Copy)]
pub(super) struct Place {
    /// The file it is a name of.
    pub(super) source: Source,
    /// Which file of the snapshot is there.
    pub(super) there: There,
    /// Whether something was there.
    pub(super) exists: bool,
    /// What is there by now, if anything is.
    pub(super) now: Option<Inode>,
    /// Whether the entry is one that the metadata pass links to the first
    /// name of the file that is there.
    linked: bool,
    /// The key of its entry, `None` if something is mounted there, or is
    /// there by a name that isn't found.
    pub(super) entry: Option<u64>,
    /// What is mounted there, if anything is, by [`Inode::key`].
    pub(super) mounted: Option<u64>,
}

impl Place {
    /// That of the first name of the hard-linked file `source`, which waited
    /// until the walk was done: with the entry `entry`, and `now` there.
    pub(super) const fn of_first(source: Source, entry: Option<u64>, now: Option<Inode>) -> Self {
        Self {
            source,
            there: There::Nobody,
            exists: true,
            now,
            linked: false,
            entry,
            mounted: None,
        }
    }

    /// Whether a file with other names is there.
    pub(super) fn is_shared(self) -> bool {
        self.now.is_some_and(|now| now.is_file && now.links > 1)
    }

    /// Whether what is there has the name's contents, or gets them by
    /// another name.
    pub(super) fn is_right(self) -> bool {
        match self.there {
            There::Nobody => false,
            There::Linked(other) | There::Mounted(other) | There::Same(other) => {
                other.contents == self.source.contents
            }
        }
    }

    /// The file that has the place, with other contents than the name's, if
    /// it isn't only linked there.
    pub(super) fn others(self) -> Option<Source> {
        match self.there {
            There::Mounted(other) | There::Same(other) if !self.is_right() => Some(other),
            _ => None,
        }
    }

    /// Whether what is there comes with the link of another name, a later one
    /// of a hard-linked file with the same contents, or stays as it is.
    pub(super) fn gets_link(self) -> bool {
        self.is_right() && self.linked
    }

    /// Whether the file that it is a name of is there by a name that isn't
    /// linked to another: the first on another volume. [`Self::others`] has
    /// none.
    pub(super) fn has_first(self) -> bool {
        matches!(self.there, There::Same(other) if other.was(self.source)) && !self.linked
    }
}

/// BackOtter: what a restore would have removed from the destination by now,
/// to put something of the snapshot's there, but with `--dry-run` hasn't.
#[derive(Debug, Default)]
struct Gone {
    /// The entries, by their keys; and whether a clone of the file that was
    /// there is in its place (a hard link broken).
    entries: BTreeMap<u64, bool>,
    /// How many names each file lost so, by [`Inode::key`].
    names: BTreeMap<u64, u64>,
    /// Whether the files on a volume can be cloned, by [`Inode::on`].
    clones: BTreeMap<(u64, u64, u64), bool>,
}

/// BackOtter: the places of the destination that names of the snapshot came
/// to so far, in the plan's walk ([`self`]).
#[derive(Debug, Default)]
pub(super) struct Places {
    /// Whether to look: not where the destination was empty, unless the plan
    /// makes files (`--clone-from`). Nothing is mounted in it then, and no
    /// file is there before the writer makes it, which is left to see that a
    /// case-insensitive directory takes two names for one.
    on: bool,
    /// The destination's own path.
    dest: PathBuf,
    /// The directory of the last name, and what [`Self::dir_at`] says of it:
    /// the next name is mostly in it too.
    last: (PathBuf, (u64, bool)),
    /// With `--dry-run`, what would be gone: what is there is taken for what
    /// the restore would find ([`Self::by_now`]).
    gone: Option<Gone>,
    /// When the backup began, if known.
    start: Option<Timestamp>,
    pub(super) contents: Contents,
    /// The file of the snapshot that has each inode there, by [`Inode::key`].
    held: BTreeMap<u64, Source>,
    /// Those that are told by their one name ([`Volumes::is_told_by_name`]),
    /// in `entries`: what is mounted is no such entry, and may be one of
    /// them.
    named: BTreeMap<u64, Source>,
    /// Those of `held` that are mounted at one of their names.
    mounted: BTreeSet<u64>,
    /// The inodes there, by [`Inode::key`], that nothing of the snapshot's
    /// has, but names of it lead to: they stay as they are, as such a name
    /// couldn't be given a file of its own (`--exact`).
    pub(super) left: BTreeSet<u64>,
    /// Those of `held` at an entry that stays as it is: in `left` once their
    /// file has given them up ([`Self::release`]).
    left_held: BTreeSet<u64>,
    /// The file that has each entry, by its key, where its inode doesn't
    /// tell: it isn't there yet, has other names, or is on an overlay. And
    /// whether it is a later name of that.
    entries: BTreeMap<u64, (Source, bool)>,
    pub(super) volumes: Volumes,
    /// The snapshot's directories by [`Self::dir_key`]: the inode number of
    /// each at backup, and, for one that came by another path, whether it had
    /// that by each.
    dirs: BTreeMap<u64, (u64, Option<bool>)>,
    /// Under `--exact`, of each file there that had other names when the plan
    /// came to one of them, by [`Inode::key`]: how many it had, and how many
    /// of those the snapshot has or the restore removes.
    names: Option<BTreeMap<u64, (u64, u64)>>,
    /// The later names of hard-linked files, by [`path_key`], that had
    /// something at their place when the plan came to them, which the link
    /// may replace.
    pub(super) link_over: BTreeSet<u64>,
    /// What [`Self::name_there`] listed of the directory of the last name
    /// that it was for, and of those above.
    listed: Vec<Listed>,
}

/// BackOtter: a directory that takes names for one which differ by case, and
/// the names it has, by those in lower case.
type Listed = (PathBuf, BTreeMap<String, Vec<OsString>>);

impl Places {
    /// For a restore with `opts` into the destination `dest`, which has files
    /// before the writer makes any (`filled`) or hasn't.
    pub(super) fn new(dest: &Path, filled: bool, opts: RestoreOptions, dry_run: bool) -> Self {
        let mut places = Self {
            on: filled && cfg!(unix),
            dest: dest.to_path_buf(),
            gone: dry_run.then(Gone::default),
            start: opts.backup_start,
            names: opts.exact.then(BTreeMap::new),
            ..Self::default()
        };
        if places.on {
            places.volumes.mounts = Mounts::read();
            places.volumes.begin_at(Path::new(""), dest, dest);
            places.last = (dest.to_path_buf(), places.dir_at(dest));
        }
        places
    }

    /// The directory `node` of the snapshot, at `path` there, is at
    /// `target` (with `--dry-run`, would be), or where a symlink there leads
    /// to: the destination's own, or one that couldn't be replaced.
    pub(super) fn dir(&mut self, path: &Path, node: &Node, target: &Path) {
        if !self.on {
            return;
        }
        let (key, is_there) = self.dir_at(target);
        if is_there {
            self.volumes.begin_at(path, target, &self.dest);
        }
        let inode = node.meta.inode;
        _ = (self.dirs.entry(key))
            .and_modify(|(first, one)| {
                *one = Some(one.unwrap_or(true) && inode != 0 && inode == *first);
            })
            .or_insert((inode, None));
    }

    /// Whether `target` is below a directory that has another path in the
    /// destination, and had it at backup: what the snapshot has below both
    /// by one name was one entry then too.
    pub(super) fn was_one(&self, target: &Path) -> bool {
        let dirs = target.ancestors().skip(1).map(|dir| self.dir_at(dir).0);
        let mut one = dirs.filter_map(|dir| self.dirs.get(&dir)?.1).peekable();
        one.peek().is_some() && one.all(|one| one)
    }

    /// The place of the name `path` of the file `node`, `target` in the
    /// destination, which the walk saw there by that name or not (`seen`),
    /// or found there (`exists`).
    pub(super) fn of(
        &mut self,
        path: &Path,
        node: &Node,
        target: &Path,
        seen: bool,
        exists: bool,
    ) -> Place {
        let mut place = Place {
            source: Source::of(node, &self.contents, self.start),
            there: There::Nobody,
            exists,
            now: None,
            linked: false,
            entry: None,
            mounted: None,
        };
        if !self.on {
            return place;
        }
        let there = self.enter(target).filter(|there| !there.is_dir);
        if let Some(there) = there.filter(|there| there.mounted) {
            place.mounted = Some(there.key());
            self.volumes.begin_alone(path, &there);
        } else {
            place.entry = self.find_entry(target, there, seen);
        }
        place.now = self.by_now(target, there, place.entry);
        self.count_name(place.now, place.entry);
        (place.there, place.linked) = self.look(place.now, place.entry, Some(place.source));
        place
    }

    /// A name of the snapshot's leads to the entry `entry`, of the file
    /// `there`: that is one of the names the file has ([`Self::names`]),
    /// unless another name led to it before.
    fn count_name(&mut self, there: Option<Inode>, entry: Option<u64>) {
        if let (Some(names), Some(there), Some(entry)) = (&mut self.names, there, entry)
            && there.links > 1
            && !self.entries.contains_key(&entry)
        {
            names.entry(there.key()).or_insert((there.links, 0)).1 += 1;
        }
    }

    /// Under `--exact`, which of the files that are mounted at names of the
    /// snapshot's (at `mounted`) have a name that neither the snapshot has
    /// nor `--delete` removes (`extra`: what it does), one outside the
    /// destination: by [`Inode::key`], once every name that nothing is
    /// mounted at was here ([`Self::of`]). A file that has one name was
    /// mounted from that, wherever it is (a container's `/etc/hosts`): it
    /// has another only where the one it was mounted from is gone.
    pub(super) fn with_names_outside(
        &self,
        mounted: &[PathBuf],
        extra: &[(PathBuf, bool)],
    ) -> BTreeSet<u64> {
        // How many names of each aren't known, by its entry.
        let mut left = BTreeMap::new();
        let mounts = &self.volumes.mounts;
        for there in mounted.iter().filter_map(|target| self.there(target, None)) {
            let key = there.key();
            let names = match self.names.as_ref().and_then(|names| names.get(&key)) {
                Some((names, known)) => names.saturating_sub(*known),
                None if there.links > 1 => there.links,
                None if self.held.contains_key(&key) || self.named.contains_key(&key) => 0,
                None if mounts.lost_name(&there) => there.links,
                None => 0,
            };
            if names > 0 {
                _ = left.insert(there.entry(), (key, names));
            }
        }
        if left.is_empty() {
            return BTreeSet::new();
        }

        // Of those, the ones that they are mounted on themselves, and what
        // --delete removes.
        let beneath = mounted.iter();
        let beneath = beneath.filter_map(|at| Some((at.clone(), Inode::entry_beneath(at)?)));
        let extra = extra.iter().flat_map(|(path, _)| WalkDir::new(path));
        let extra = extra.filter_map(|entry| {
            let path = entry.ok()?.into_path();
            let there =
                (self.there(&path, None)).filter(|there| !there.is_dir && !there.mounted)?;
            Some((path, there.entry()))
        });
        let mut seen = BTreeSet::new();
        for (path, file) in beneath.chain(extra) {
            let entry = self.entry_key(&path);
            if let Some((_, names)) = left.get_mut(&file)
                && let Some(entry) = entry.filter(|entry| !self.entries.contains_key(entry))
                && seen.insert(entry)
            {
                *names = names.saturating_sub(1);
            }
        }
        let left = left.into_values().filter(|(_, names)| *names > 0);
        left.map(|(file, _)| file).collect()
    }

    /// Which file of the snapshot is at a place: `there`, if anything is,
    /// with the entry `entry`, for a name of `source`, if it is one. And
    /// whether that is a later name's.
    fn look(
        &self,
        there: Option<Inode>,
        entry: Option<u64>,
        source: Option<Source>,
    ) -> (There, bool) {
        if let Some((other, linked)) = entry.and_then(|entry| self.entries.get(&entry)) {
            return (There::Same(*other), *linked);
        }
        let held = there.and_then(|there| {
            let key = there.key();
            let named = || self.named.get(&key).filter(|_| entry.is_none());
            Some((there, *self.held.get(&key).or_else(named)?))
        });
        let Some((there, other)) = held else {
            return (There::Nobody, false);
        };
        let only = there.links < 2 || source.is_some_and(|source| source.was(other));
        let is = if there.mounted || only && self.mounted.contains(&there.key()) {
            There::Mounted(other)
        } else if there.links > 1 && entry.is_some() {
            There::Linked(other)
        } else {
            There::Same(other)
        };
        (is, false)
    }

    /// `place`, at `target`, is its file's from now on, as is what is there
    /// now, unless another has that. Not so where the entry is a later
    /// name's: what is there makes way for a link then.
    pub(super) fn hold(&mut self, target: &Path, place: Place) {
        if !self.on || place.linked {
            return;
        }
        let there = self.there(target, place.entry);
        let there = there.filter(|there| !there.is_dir);
        let is_named = |there| place.entry.is_some() && self.volumes.is_told_by_name(&there);
        let is_named = there.is_some_and(is_named);
        if is_named || there.is_none_or(|there| there.links > 1) {
            self.hold_entry(place, false);
        }
        if let Some(there) = there {
            _ = self.left.remove(&there.key());
            let held = if is_named {
                &mut self.named
            } else {
                &mut self.held
            };
            _ = held.entry(there.key()).or_insert(place.source);
            if there.mounted {
                _ = self.mounted.insert(there.key());
            }
        }
    }

    /// The entry of `place` is its file's from now on, whatever is there: a
    /// later name of it (`linked`) or not.
    fn hold_entry(&mut self, place: Place, linked: bool) {
        if let Some(entry) = place.entry {
            _ = self.entries.entry(entry).or_insert((place.source, linked));
        }
    }

    /// The entry of `place`, of the name `path` of the snapshot, is that of
    /// a later name of its file from now on: a link takes the place of what
    /// is there.
    pub(super) fn hold_link(&mut self, path: &Path, place: Place) {
        self.hold_entry(place, true);
        if place.now.is_some() && place.entry.is_some() {
            _ = self.link_over.insert(path_key(path));
        }
    }

    /// The entry of `place` stays as it is, for all the restore does, and
    /// what is there too, if no other name has that.
    pub(super) fn leave(&mut self, place: Place) {
        let source = match place.there {
            There::Nobody => {
                let now = place.now.map(|now| now.key());
                self.left
                    .extend(now.filter(|now| !self.held.contains_key(now)));
                place.source
            }
            There::Linked(other) => {
                self.left_held.extend(place.now.map(|now| now.key()));
                other
            }
            There::Mounted(other) | There::Same(other) => other,
        };
        self.hold_entry(Place { source, ..place }, true);
    }

    /// The file of the snapshot's that had the inode `was` ([`Inode::key`])
    /// has another now: what `was` has left are the names of others.
    pub(super) fn release(&mut self, was: Option<u64>) {
        if let Some(was) = was {
            _ = self.held.remove(&was);
            if self.left_held.remove(&was) {
                _ = self.left.insert(was);
            }
        }
    }

    /// Whether what is at `target` has the contents of a file of the
    /// snapshot, or gets them, by another name.
    pub(super) fn holds(&self, target: &Path) -> bool {
        Inode::at(target).is_some_and(|there| self.held.contains_key(&there.key()))
    }

    /// The contents that each inode there has, or gets, once the plan is
    /// done.
    pub(super) fn take_held(&mut self) -> Held {
        let held = std::mem::take(&mut self.held).into_iter();
        held.map(|(inode, file)| (inode, file.contents)).collect()
    }

    /// Whether the restore may remove what is at `path`, for `--delete` or a
    /// node of another type, and then does: not a directory or file that the
    /// snapshot has, by another path or name. What goes is one of the names
    /// its file has ([`Self::names`]).
    pub(super) fn may_go(&mut self, path: &Path) -> bool {
        if !self.on {
            return true;
        }
        let there = self.enter(path);
        let entry = self.entry_key(path);
        let Some(there) = self.by_now(path, there, entry) else {
            return !self.has_dir(path);
        };
        if there.is_dir {
            return !self.dirs.contains_key(&self.dir_key(path, &there));
        }
        let is = self.look(Some(there), entry, None).0;
        if matches!(is, There::Same(_) | There::Mounted(_)) {
            return false;
        }
        let names = self.names.as_mut();
        if let Some((_, known)) = names.and_then(|names| names.get_mut(&there.key())) {
            *known += 1;
        }
        true
    }

    /// Removes what is at `path` with `remove`, given a path to it that the
    /// system takes. With `--dry-run` nothing is removed
    /// ([`Self::would_remove`]).
    ///
    /// # Errors
    ///
    /// * If it couldn't be removed.
    pub(super) fn remove(
        &mut self,
        path: &Path,
        remove: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if self.gone.is_some() {
            return self.would_remove(path, false);
        }
        // BackOtter: past PATH_MAX, through a short path to it.
        remove(&walkdir::short_path(path))
    }

    /// With `--dry-run`, what is at `path` by now, if anything is, is gone
    /// for the rest of the plan; or a clone of the file, with one name, is
    /// there (`clone`), if it can be cloned ([`may_clone`]).
    ///
    /// # Errors
    ///
    /// * If the restore can't remove it: it is a mount point, or a directory
    ///   with something in it.
    pub(super) fn would_remove(&mut self, path: &Path, clone: bool) -> std::io::Result<()> {
        use std::io::ErrorKind::{DirectoryNotEmpty, ResourceBusy};

        let there = self.enter(path);
        let entry = self.find_entry(path, there, false);
        let there = self.by_now(path, there, entry);
        let dir = there.filter(|there| there.is_dir);
        let dir = dir.map(|_| self.dir_at(path).0);
        let (Some(there), Some(entry), Some(gone)) = (there, entry, &mut self.gone) else {
            return Ok(());
        };
        if there.mounted {
            return Err(ResourceBusy.into());
        }
        if let Some(dir) = dir {
            for left in std::fs::read_dir(walkdir::short_path(path))? {
                let left = entry_in(dir, &left?.file_name());
                if gone.entries.get(&left) != Some(&false) {
                    return Err(DirectoryNotEmpty.into());
                }
            }
        } else {
            *gone.names.entry(there.key()).or_default() += 1;
        }
        let can = clone && *(gone.clones.entry(there.on())).or_insert_with(|| may_clone(path));
        _ = gone.entries.insert(entry, can);
        Ok(())
    }

    /// Whether what the walk saw at `target`, or finds there now, is there
    /// by now.
    pub(super) fn is_left(&mut self, target: &Path) -> bool {
        if (self.gone.as_ref()).is_none_or(|gone| gone.entries.is_empty()) {
            return true;
        }
        let there = self.enter(target);
        let entry = self.find_entry(target, there, false);
        self.by_now(target, there, entry).is_some()
    }

    /// Whether the snapshot has the directory `target`, by this path or
    /// another: with `--dry-run`, one that the restore would have made too.
    pub(super) fn has_dir(&self, target: &Path) -> bool {
        self.on && self.dirs.contains_key(&self.dir_at(target).0)
    }

    /// Whether something is at `target` by now, whose place is `place`. Where
    /// this doesn't look, what the walk saw or found.
    pub(super) fn is_there(&self, target: &Path, place: &Place) -> bool {
        if self.on {
            self.there(target, place.entry).is_some()
        } else {
            place.exists
        }
    }

    /// What is at `target` by now, with the entry `entry`, if that is known.
    pub(super) fn there(&self, target: &Path, entry: Option<u64>) -> Option<Inode> {
        self.by_now(target, Inode::at(target), entry)
    }

    /// `there`, what is at `target`, with the entry `entry`, as the restore
    /// finds it by now. With `--dry-run`, what it would have removed is gone,
    /// as is all below that, and each file has the fewer names.
    fn by_now(&self, target: &Path, there: Option<Inode>, entry: Option<u64>) -> Option<Inode> {
        let Some(gone) = self.gone.as_ref().filter(|gone| !gone.entries.is_empty()) else {
            return there;
        };
        if target.parent().is_some_and(|dir| !self.dir_at(dir).1) {
            return None;
        }
        if let Some(entry) = entry.or_else(|| self.entry_key(target))
            && let Some(cloned) = gone.entries.get(&entry)
        {
            return cloned.then(|| Inode::made(entry));
        }
        let mut there = there?;
        let lost = gone.names.get(&there.key()).copied().unwrap_or(0);
        there.links = there.links.saturating_sub(lost);
        Some(there)
    }

    /// What is at `target`, in a directory that the next names are mostly in
    /// too: nothing where that isn't there, or, with `--dry-run`, by now.
    fn enter(&mut self, target: &Path) -> Option<Inode> {
        if let Some(dir) = target.parent().filter(|dir| *dir != self.last.0) {
            self.last = (dir.to_path_buf(), self.dir_at(dir));
        }
        let (_, (_, is_there)) = self.last;
        is_there.then(|| Inode::at(target)).flatten()
    }

    /// The key of the entry that `target` leads to, and `there` is, if
    /// anything: by that name, as the walk saw it (`seen`), or by one that
    /// has to be looked for ([`Self::name_there`]).
    fn find_entry(&mut self, target: &Path, there: Option<Inode>, seen: bool) -> Option<u64> {
        match there {
            Some(there) if !seen => {
                let name = self.name_there(target, there)?;
                self.entry_key(&target.with_file_name(name))
            }
            _ => self.entry_key(target),
        }
    }

    /// The key of the entry `target`, there or not by that name: its
    /// directory's, and the name.
    fn entry_key(&self, target: &Path) -> Option<u64> {
        let name = target.file_name()?;
        Some(entry_in(self.dir_at(target.parent()?).0, name))
    }

    /// The name in its directory of `there`, what `target` leads to:
    /// `target`'s own, or one that differs by case, in a directory that
    /// takes both for one; `None` if it has none such. Only such a directory
    /// is listed, and once, however many of its names this is for: they come
    /// in the order of their paths.
    fn name_there(&mut self, target: &Path, there: Inode) -> Option<OsString> {
        let (dir, name) = (target.parent()?, target.file_name()?);
        let fold = |name: &OsStr| name.to_string_lossy().to_lowercase();
        self.listed.retain(|(listed, _)| dir.starts_with(listed));
        if self.listed.last().is_none_or(|(listed, _)| listed != dir) {
            let other = swapped(name).and_then(|name| Inode::at(&dir.join(name)));
            if other.is_none_or(|other| other.key() != there.key()) {
                return Some(name.to_os_string());
            }
            let mut names = BTreeMap::<_, Vec<_>>::new();
            for entry in std::fs::read_dir(walkdir::short_path(dir)).ok()? {
                let name = entry.ok()?.file_name();
                names.entry(fold(&name)).or_default().push(name);
            }
            self.listed.push((dir.to_path_buf(), names));
        }
        let names = self.listed.last()?.1.get(&fold(name))?;
        let own = names.iter().find(|there| *there == name);
        own.or_else(|| names.last()).cloned()
    }

    /// A key for the directory `dir`, or the one that a symlink there leads
    /// to: its inode's, or, while nothing is there (with `--dry-run`, by
    /// now), its entry's. And whether it is there.
    fn dir_at(&self, dir: &Path) -> (u64, bool) {
        if dir == self.last.0 {
            return self.last.1;
        }
        let above = || Some((self.dir_at(dir.parent()?), dir.file_name()?));
        let entry = |((above, _), name)| entry_in(above, name);
        let mut known = None;
        if let Some(gone) = &self.gone
            && !gone.entries.is_empty()
            && dir != self.dest
        {
            known = above();
            if let Some(known) = known
                && (!known.0.1 || gone.entries.contains_key(&entry(known)))
            {
                return (entry(known), false);
            }
        }
        if let Some(there) = Inode::behind(dir).filter(|there| there.is_dir) {
            return (self.dir_key(dir, &there), true);
        }
        let key = known.or_else(above).map_or_else(|| hash_of(&dir), entry);
        (key, false)
    }

    /// The key of the directory `there`, at `dir`, which stays the same
    /// whatever the restore does in it: its inode's, or on an overlay
    /// ([`Mounts::is_overlay`]) its path's in that.
    fn dir_key(&self, dir: &Path, there: &Inode) -> u64 {
        let mounts = Some(&self.volumes.mounts).filter(|mounts| mounts.is_overlay(there));
        let path = mounts.and_then(|mounts| mounts.path_in(there, dir));
        path.map_or_else(|| there.key(), |path| hash_of(&path))
    }
}

/// BackOtter: a name that differs from `name` by case alone: that of its
/// ASCII letters, or, if it has none, of the others. `None` if it has no
/// letter with a case.
fn swapped(name: &OsStr) -> Option<OsString> {
    let name = name.to_str()?;
    let swap = |c: char| match c {
        'a'..='z' => c.to_ascii_uppercase(),
        _ => c.to_ascii_lowercase(),
    };
    let others = [
        name.chars().map(swap).collect(),
        name.to_uppercase(),
        name.to_lowercase(),
    ];
    let other = others.into_iter().find(|other| other != name);
    other.map(OsString::from)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{ffi::OsStr, fs, os::unix::fs::symlink};

    use super::*;
    use crate::backend::node::{Metadata, NodeType};

    fn node(typ: NodeType, inode: u64) -> Node {
        let meta = Metadata {
            inode,
            ..Metadata::default()
        };
        Node::new_node(OsStr::new("name"), typ, meta)
    }

    /// QA 32: two names were one file at backup only where both have one
    /// inode number, and it is known, and one version of it only where all
    /// its figures agree.
    #[test]
    fn sources_told_apart() {
        let source = |inode, seconds: Option<i64>| {
            let mut node = node(NodeType::File, inode);
            node.meta.ctime = seconds.map(|s| Timestamp::from_second(s).unwrap());
            Source::of(&node, &Contents::default(), None)
        };
        let first = source(5, Some(9));
        for (other, was, is_as) in [
            (source(5, Some(9)), true, true),
            (source(5, Some(8)), true, false),
            (source(6, Some(9)), false, false),
        ] {
            assert_eq!((other.was(first), other.is_as(first)), (was, is_as));
        }
        let (unknown, no_times) = (source(0, Some(9)), source(5, None));
        assert!(!unknown.was(unknown) && !unknown.is_as(unknown));
        assert!(no_times.was(no_times) && !no_times.is_as(no_times));
    }

    /// QA 32: a name whose contents weren't backed up has those that another
    /// was read with only where both have one birth time, and it is known.
    #[test]
    fn contents_of_a_name_not_read() {
        let node = |birth: Option<i64>| {
            let mut node = node(NodeType::File, 5);
            node.meta.links = 2;
            if let Some(birth) = birth {
                let birth = Timestamp::from_second(birth).unwrap();
                let attrs = &mut node.meta.generic_attributes;
                attrs.set_timestamp(UNIX_BIRTHTIME, birth);
            }
            node
        };
        for (births, is_one) in [
            ([Some(1), Some(1)], true),
            ([Some(1), Some(2)], false),
            ([Some(1), None], false),
            ([None, None], false),
        ] {
            let [read, mut unread] = births.map(node);
            let attrs = &mut unread.meta.generic_attributes;
            attrs.set_u64("illumos.unread_size", 9);
            let mut contents = Contents::default();
            contents.add(&unread);
            contents.add(&read);
            let is = contents.of(&unread) == contents.of(&read);
            assert_eq!(is, is_one, "{births:?}");
        }
    }

    /// QA 32: an entry is found by its own name, beside one that differs in
    /// case too, or else by such a one, where the directory takes both for
    /// one (here they are links to one file). Only then it is listed, once.
    #[test]
    fn an_entry_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        fs::write(path("log"), "").unwrap();
        if fs::exists(path("LOG")).unwrap() {
            return; // They are one here.
        }
        fs::write(path("LOG"), "").unwrap();
        fs::write(path("data"), "").unwrap();
        fs::hard_link(path("data"), path("DATA")).unwrap();
        let mut places = Places::default();
        let mut name_there = |name: &Path, there: &str| {
            let there = Inode::at(&path(there)).unwrap();
            let name = places.name_there(name, there);
            (name, places.listed.len())
        };
        let is = |name: &str| Some(OsString::from(name));
        for (name, there) in [("log", "log"), ("LOG", "LOG"), ("1", "log")] {
            assert_eq!(name_there(&path(name), there), (is(name), 0));
        }
        for name in ["data", "DATA", "log"] {
            assert_eq!(name_there(&path(name), "data"), (is(name), 1));
        }
        let (name, _) = name_there(&path("Data"), "data");
        assert_eq!(name.unwrap().to_ascii_lowercase(), "data");
        fs::write(path("since"), "").unwrap();
        assert_eq!(name_there(&path("since"), "since"), (None, 1));
        assert_eq!(name_there(Path::new("/f"), "log"), (is("f"), 0));
    }

    #[test]
    fn a_name_in_another_case() {
        for (name, other) in [
            ("Log.1", Some("lOG.1")),
            ("\u{e9}a", Some("\u{e9}A")),
            ("\u{e9}", Some("\u{c9}")),
            ("\u{c9}", Some("\u{e9}")),
            ("1.\u{65e5}", None),
        ] {
            let is = swapped(OsStr::new(name));
            assert_eq!(is.as_deref(), other.map(OsStr::new), "{name}");
        }
    }

    /// QA 32: a name below a directory with two paths in the destination
    /// (a bind mount, here a symlink above it) was in one place at backup
    /// only where each such directory above it had one inode number by all
    /// its paths then, and it is known.
    #[test]
    fn directories_that_were_one() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path();
        fs::create_dir_all(top.join("d/e")).unwrap();
        for link in ["m", "n"] {
            symlink(top, top.join(link)).unwrap();
        }
        for (inodes, in_d, in_e) in [
            ([[5, 7], [5, 7], [5, 7]], true, true),
            ([[5, 7], [5, 8], [5, 7]], true, false),
            ([[5, 7], [6, 7], [5, 7]], false, false),
            ([[0, 0], [0, 0], [0, 0]], false, false),
        ] {
            let mut places = Places::new(top, true, RestoreOptions::default(), false);
            for (path, [d, e]) in ["", "m", "n"].iter().zip(inodes) {
                for (name, inode) in [("d", d), ("d/e", e)] {
                    let path = Path::new(path).join(name);
                    places.dir(&path, &node(NodeType::Dir, inode), &top.join(&path));
                }
                if path.is_empty() {
                    assert!(!places.was_one(&top.join("d/e/f")), "one path");
                }
            }
            for (name, one) in [("d/f", in_d), ("d/e/f", in_e), ("f", false)] {
                assert_eq!(places.was_one(&top.join(name)), one, "{name} {inodes:?}");
            }
        }
    }

    /// QA 32: a hard-linked file that is there by a name that can't be told
    /// (the directory takes names for one that differ by case, and can't be
    /// read) keeps it: it may be another's.
    #[test]
    fn a_name_not_found_is_no_link_to_remove() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let (sub, target) = (dir.path().join("d"), dir.path().join("d/f"));
        fs::create_dir(&sub).unwrap();
        fs::write(&target, "").unwrap();
        for link in ["g", "d/F"] {
            _ = fs::hard_link(&target, dir.path().join(link));
        }
        let mut places = Places::new(dir.path(), true, RestoreOptions::default(), false);
        let [first, mut second] = [1, 2].map(|inode| node(NodeType::File, inode));
        second.content = Some(vec![crate::blob::DataId::default()]);
        let place = places.of(Path::new("g"), &first, &dir.path().join("g"), true, true);
        assert_eq!(place.there, There::Nobody);
        places.hold(&dir.path().join("g"), place);
        for (mode, is_linked) in [(0o300, false), (0o700, true)] {
            fs::set_permissions(&sub, fs::Permissions::from_mode(mode)).unwrap();
            if !is_linked && fs::read_dir(&sub).is_ok() {
                continue; // As root.
            }
            let place = places.of(Path::new("d/f"), &second, &target, false, true);
            assert_eq!(matches!(place.there, There::Linked(_)), is_linked);
            assert_eq!(place.others().is_none(), is_linked);
        }
    }

    /// QA 32: with `--dry-run`, what the restore would have removed by now
    /// isn't there, nor what is below it, its file has a name fewer, and one
    /// that was cloned is a new file. And all of it is left.
    #[test]
    fn gone_by_now() {
        use std::io::ErrorKind::DirectoryNotEmpty;

        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        fs::create_dir(path("d")).unwrap();
        fs::write(path("d/f"), "").unwrap();
        fs::hard_link(path("d/f"), path("g")).unwrap();
        symlink("d", path("s")).unwrap();
        let mut places = Places::new(dir.path(), true, RestoreOptions::default(), true);
        let names = ["d", "d/f", "g", "s", "s/f"];
        let left = |places: &mut Places| names.map(|name| places.is_left(&path(name)));
        let links = |places: &Places| places.there(&path("g"), None).unwrap().links;
        assert_eq!((left(&mut places), links(&places)), ([true; 5], 2));

        places.would_remove(&path("s"), false).unwrap();
        assert_eq!(left(&mut places), [true, true, true, false, false]);
        let full = places.would_remove(&path("d"), false).unwrap_err();
        assert_eq!((full.kind(), links(&places)), (DirectoryNotEmpty, 2));
        places.would_remove(&path("d/f"), false).unwrap();
        assert_eq!(links(&places), 1);
        places.would_remove(&path("d"), false).unwrap();
        assert_eq!(left(&mut places), [false, false, true, false, false]);

        let was = Inode::at(&path("g")).unwrap();
        for clones in [true, false] {
            let gone = places.gone.as_mut().unwrap();
            _ = gone.clones.insert(was.on(), clones);
            places.would_remove(&path("g"), true).unwrap();
            let there = places.there(&path("g"), None);
            assert_eq!(there.map(|there| there.links), clones.then_some(1));
            assert_ne!(there.map(|there| there.key()), Some(was.key()));
        }
        for name in names {
            assert!(fs::symlink_metadata(path(name)).is_ok(), "{name}");
        }
    }

    /// QA 32: a destination given by a symlink is where that leads to: its
    /// own names and those in its directories are on one volume, wherever
    /// the symlink is, and it is the same by another path. Also where the
    /// snapshot has a node for it, at no path.
    #[test]
    fn destination_behind_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        // Mostly on another file system than the temporary directory.
        symlink("/dev", &link).unwrap();
        let mut places = Places::new(&link, true, RestoreOptions::default(), false);
        let there = Inode::at(Path::new("/dev")).unwrap();
        for _ in 0..2 {
            let volume = there.volume(Path::new("/dev"));
            assert_eq!(places.volumes.of(Path::new("name")), volume);
            let key = |path: &Path| places.entry_key(&path.join("name"));
            assert_eq!(key(&link), key(Path::new("/dev")));
            assert_ne!(key(&link), key(dir.path()));
            places.dir(Path::new(""), &node(NodeType::Dir, 5), &link);
        }
    }
}
