//! BackOtter: what a restore keeps of the destination while it plans and
//! prepares it (`collect_and_prepare`), and how it removes what is in its
//! way: the directories it hasn't changed yet and the XFS options it took
//! off them, the hard-linked files it replaced a name of, the snapshot's
//! entries found under another name, and the removals past restricting
//! flags.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroI64,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError, RwLock, RwLockReadGuard},
};

use jiff::Timestamp;
use log::{debug, error, info, trace, warn};
use walkdir::{DirEntry, WalkDir};

use super::{
    AddFileResult, FileDirStats, FileMatch, HardlinkKey, RestoreOptions, RestorePlan, RestoreStats,
    exact, hardlink_key,
};
use crate::{
    backend::{
        local_destination::LocalDestination,
        node::{
            Node, NodeType,
            generic_attributes::{UNIX_BIRTHTIME, XfsOptions},
        },
        osattrs,
    },
    error::{ErrorKind, RusticError, RusticResult},
    repository::{IndexedFull, Repository},
};

/// BackOtter: the existing directories whose XFS options came off before the
/// restore put entries in them ([`XfsCleared::clear`]), by path in the
/// snapshot ("" for the destination itself), with their target and the
/// options they had. The late pass takes each it sets the options of
/// ([`XfsCleared::take`]); the rest get theirs back as they were: the
/// destination, which keeps its own metadata, at the end of the late pass,
/// and every one when the restore stops early (an error, a plan that isn't
/// restored, as with `--dry-run-warmup`), as the snapshot may say nothing
/// about them (a node without options), when this is dropped, or on an
/// interrupt, which exits without dropping it ([`put_back_xfs_options`]).
/// Best effort: what fails is a warning.
#[derive(Debug, Default)]
pub(super) struct XfsCleared(BTreeMap<PathBuf, (PathBuf, XfsOptions)>);

/// BackOtter: the targets of every [`XfsCleared`] in this process, with the
/// options they had, for [`put_back_xfs_options`]; `None` once that ran, and
/// no directory loses its options after.
static XFS_PENDING: Mutex<Option<BTreeMap<PathBuf, XfsOptions>>> =
    Mutex::new(Some(BTreeMap::new()));

impl XfsCleared {
    /// Takes the XFS options off the directory `target`, at `path` in the
    /// snapshot, and keeps those it had, unless it was cleared already.
    // The lock is held throughout, so that an interrupt's put-back
    // (put_back_xfs_options) sees each directory cleared or not, and comes
    // before or after this.
    #[allow(clippy::significant_drop_tightening)]
    fn clear(&mut self, path: &Path, target: &Path) {
        let mut pending = XFS_PENDING.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pending) = pending.as_mut() else {
            return;
        };
        if self.0.contains_key(path) {
            return;
        }
        if let Some(had) = osattrs::clear_dir_xfs_options(target) {
            _ = pending.insert(target.to_path_buf(), had);
            _ = self
                .0
                .insert(path.to_path_buf(), (target.to_path_buf(), had));
        }
    }

    /// The options the directory at `path` had, if they came off.
    pub(super) fn had(&self, path: &Path) -> Option<XfsOptions> {
        self.0.get(path).map(|(_, had)| *had)
    }

    /// The late pass sets the options of the directory at `path`.
    pub(super) fn take(&mut self, path: &Path) {
        if let Some((target, _)) = self.0.remove(path)
            && let Some(pending) = XFS_PENDING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
        {
            _ = pending.remove(&target);
        }
    }

    /// Puts back the options of every directory left, calling `failed`
    /// with its path in the snapshot and the error where that fails.
    // The lock is held throughout, so that an interrupt's put-back
    // (put_back_xfs_options) sees each directory cleared or not, and comes
    // before or after this.
    #[allow(clippy::significant_drop_tightening)]
    pub(super) fn put_back(&mut self, mut failed: impl FnMut(&Path, &std::io::Error)) {
        let left = std::mem::take(&mut self.0);
        let mut pending = XFS_PENDING.lock().unwrap_or_else(PoisonError::into_inner);
        // An interrupt put them back already.
        let Some(pending) = pending.as_mut() else {
            return;
        };
        for (path, (target, had)) in left {
            _ = pending.remove(&target);
            debug!("putting back XFS options {}: {had:?}", target.display());
            if let Err(err) = osattrs::restore_xfs_options(&target, &NodeType::Dir, &had) {
                failed(&path, &err);
            }
        }
    }
}

impl Drop for XfsCleared {
    fn drop(&mut self) {
        self.put_back(|path, err| {
            warn!(
                "restore {}: XFS options not put back: {err}",
                path.display()
            );
        });
    }
}

/// BackOtter: the existing directories, by target, that the restore hasn't
/// changed yet: each keeps its restricting flags and XFS options until the
/// restore is about to make, remove or rename an entry in it
/// ([`Self::change`]), so that one it leaves as it is, and whose metadata
/// already match under `--exact`, keeps its inode's change time, which a
/// btrfs snapshot then still shares. As in BackOtter's restic
/// (`changeDir`). Then the XFS options come off until the late pass
/// ([`XfsCleared`]).
#[derive(Debug, Default)]
pub(super) struct DirChanges {
    /// The directories not changed yet, by target: their path in the
    /// snapshot, and whether their nodes say which flags they had
    /// (`osattrs::node_sets_flags`).
    untouched: BTreeMap<PathBuf, (PathBuf, bool)>,
    /// The XFS options taken off the directories changed.
    pub(super) xfs: XfsCleared,
}

impl DirChanges {
    /// The directory `target`, at `path` in the snapshot, was there
    /// already; `sets_flags` as [`osattrs::node_sets_flags`] says for its
    /// node.
    pub(super) fn note(&mut self, target: &Path, path: &Path, sets_flags: bool) {
        _ = self
            .untouched
            .insert(target.to_path_buf(), (path.to_path_buf(), sets_flags));
    }

    /// Readies the directory `dir` (a target), which the restore is about to
    /// make, remove or rename an entry in, if it was there and hasn't been
    /// changed yet: it loses the restricting flags that would refuse that,
    /// where its node says what they are, and its XFS options, so that the
    /// entries the restore makes in it inherit none of them; the late pass
    /// gives it its node's.
    pub(super) fn change(&mut self, dir: &Path) {
        if let Some((path, sets_flags)) = self.untouched.remove(dir) {
            if sets_flags {
                osattrs::clear_restricting_flags(dir);
            }
            self.xfs.clear(&path, dir);
        }
    }

    /// [`Self::change`] for the directory of `target`.
    pub(super) fn change_parent(&mut self, target: &Path) {
        if let Some(dir) = target.parent() {
            self.change(dir);
        }
    }
}

/// BackOtter: under `--exact`, a hard-linked file of the snapshot whose
/// first name in the destination is a file with other names: it is left
/// alone, inode and all, when its names there are already exactly the
/// snapshot's ([`Self::kept`]), and otherwise gets a name of its own, once
/// the walk has seen them all. As in BackOtter's restic (`linkGroup`).
#[derive(Debug)]
struct LinkGroup {
    /// The first name, in the snapshot.
    path: PathBuf,
    /// Its node.
    node: Node,
    /// The first name, in the destination.
    target: PathBuf,
    /// The targets of the snapshot's other names for it.
    others: Vec<PathBuf>,
}

impl LinkGroup {
    /// Whether the names the destination has for the file are exactly the
    /// snapshot's, as one file: the file at the first name has a link for
    /// each of them and no more (none outside the destination), and every
    /// other name is that file. Then nothing of the restore can reach a
    /// name the snapshot hasn't got: its contents, if they differ, are
    /// written into it, as into one file of its own.
    fn kept(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::symlink_metadata(walkdir::short_path(&self.target))
                .is_ok_and(|m| m.is_file() && m.nlink() == 1 + self.others.len() as u64)
                && self
                    .others
                    .iter()
                    .all(|other| exact::same_file(&self.target, other))
        }
        #[cfg(not(unix))]
        false
    }
}

/// BackOtter: the first name of a hard-linked file of the snapshot, which
/// the restore links its other names to, and what tells whether its device
/// and inode numbers are another file's too ([`Self::several`]). A tree can
/// have millions of these files: no more than that is kept of each.
#[derive(Debug)]
pub(super) struct FirstName {
    /// The name, in the snapshot.
    pub(super) path: Box<Path>,
    /// Its contents ([`content_hash`]).
    content: u64,
    /// Its size and mtime ([`unwritten`]).
    unwritten: u64,
    /// When its inode last changed, and was made, where recorded.
    changed: Option<NonZeroI64>,
    born: Option<NonZeroI64>,
    /// How many names the walk has seen with the numbers, from this one on
    /// (an entry the destination has under two of them once), and the most
    /// links one of them had.
    names: u32,
    links: u32,
}

impl FirstName {
    /// The name `path` in the snapshot, whose node is `node`.
    pub(super) fn new(path: &Path, node: &Node) -> Self {
        Self {
            path: path.into(),
            content: content_hash(node),
            unwritten: unwritten(node, blobs(node) > 1),
            changed: nanos(node.meta.ctime).and_then(NonZeroI64::new),
            born: born(node),
            names: 1,
            links: links(node),
        }
    }

    /// Whether the numbers are more than one file's: a bcachefs snapshot's
    /// and its origin's, or those of an inode freed and used again while a
    /// live system was backed up. They are where a name with other contents
    /// has them (`node`), and
    ///
    /// * more names have them than the file has links, or
    /// * the two have another birth time, or
    /// * they have another change time, which no write while the backup ran
    ///   (since `start`, if known) explains: one after the first name was
    ///   read would have given `node` its time, as change time and mtime.
    ///   With the first name's size and mtime, nothing wrote to it: its
    ///   blobs are cut otherwise (`--set-chunk-size` between two backups)
    ///   and its mode or links changed since, unless each is one blob.
    ///
    /// In doubt they are one file's, as in stock rustic: written to between
    /// the reads of its names (a live log), or its blobs cut otherwise. So
    /// they are where only the mode or owner differ too, which can change
    /// then as well, and where the clock was set back. A minute is allowed
    /// for clocks that differ a little.
    fn several(&self, node: &Node, start: Option<Timestamp>) -> bool {
        let other_birth = |first| born(node).is_some_and(|born| born != first);
        if self.names > self.links || self.born.is_some_and(other_birth) {
            return true;
        }
        let first = self.changed.map(NonZeroI64::get);
        let (Some(first), Some(later)) = (first, nanos(node.meta.ctime)) else {
            return false;
        };
        let start = nanos(start).unwrap_or(i64::MIN);
        let written = nanos(node.meta.mtime).unwrap_or(later);
        let before = |t: i64, read: i64| t < read.saturating_sub(60_000_000_000);
        let cut_otherwise = self.unwritten == unwritten(node, true)
            || (blobs(node) > 1 && self.unwritten == unwritten(node, false));
        (later != first && before(later, start))
            || (later > first && before(written, first.max(start)) && !cut_otherwise)
    }

    /// The numbers are one file's, whatever its names say: two of them,
    /// read with different contents, are one entry of the destination.
    const fn take_for_one(&mut self) {
        (self.changed, self.born, self.links) = (None, None, u32::MAX);
    }
}

/// `t` in nanoseconds since 1970, where they fit (1677 to 2262).
fn nanos(t: Option<Timestamp>) -> Option<i64> {
    i64::try_from(t?.as_nanosecond()).ok()
}

/// The birth time of the file `node`, where its system records one.
fn born(node: &Node) -> Option<NonZeroI64> {
    let born = node.meta.generic_attributes.timestamp(UNIX_BIRTHTIME);
    nanos(born).and_then(NonZeroI64::new)
}

/// How many links the file `node` had.
fn links(node: &Node) -> u32 {
    u32::try_from(node.meta.links).unwrap_or(u32::MAX)
}

/// How many blobs the contents of the file `node` are.
fn blobs(node: &Node) -> usize {
    node.content.as_ref().map_or(0, Vec::len)
}

/// What the file `node` keeps while nothing writes to it, its size and
/// mtime, hashed with whether its contents are several blobs (`cut`).
fn unwritten(node: &Node, cut: bool) -> u64 {
    hash_of((node.meta.size, node.meta.mtime, cut))
}

/// A hash of `what`.
fn hash_of(what: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    what.hash(&mut hasher);
    hasher.finish()
}

/// The contents of the file `node`: a hash of its list of blobs, never 0,
/// which is for contents that weren't backed up ([`osattrs::unread_size`]).
fn content_hash(node: &Node) -> u64 {
    if osattrs::unread_size(node).is_some() {
        return 0;
    }
    let mut hasher = DefaultHasher::new();
    let blobs = node.content.as_deref().unwrap_or_default();
    blobs.hash(&mut hasher);
    hasher.finish().max(1)
}

/// BackOtter: which hard-linked file of the snapshot, of those in `files`,
/// `node` is a name of: where its numbers are more than one file's, the one
/// with its contents, else the first (only) one.
pub(super) fn linked_file(
    files: &BTreeMap<HardlinkKey, FirstName>,
    node: &Node,
) -> Option<HardlinkKey> {
    let first = hardlink_key(node)?;
    let other = HardlinkKey {
        other: content_hash(node),
        ..first
    };
    Some(if files.contains_key(&other) {
        other
    } else {
        first
    })
}

/// BackOtter: a name of a hard-linked file with other contents than the
/// first with its numbers, or whose contents weren't backed up, seen before
/// any whose were: which file's it is is known once the walk has seen every
/// name ([`Prepare::plan_waiting`]).
#[derive(Debug)]
struct WaitingName {
    /// Its file, should it be another than the first with its numbers.
    key: HardlinkKey,
    /// Its node.
    node: Node,
    /// The name, in the destination.
    target: PathBuf,
    /// Whether it is there.
    exists: bool,
}

/// BackOtter: the directories the walk has found names of hard-linked files
/// in, to know one that the destination has under two paths, as a bind mount
/// does: each entry in it is there twice, and was read twice by a backup of
/// such a tree.
#[derive(Debug, Default)]
struct LinkDirs {
    /// The path in the snapshot each was first found at, by [`dir_there`]'s
    /// hash.
    paths: BTreeMap<u64, Box<Path>>,
    /// The last one asked for, by its path, and its first one if that is
    /// another.
    last: Option<(PathBuf, Option<PathBuf>)>,
    /// The names found, each hashed as one in its directory's first path.
    names: BTreeSet<u64>,
}

/// BackOtter: the directory `dir` of the destination, or with `--dry-run`,
/// where it may not be there yet, the nearest one above it that is; and a
/// hash of what tells `dir` from any other: that one's device and inode, and
/// the path from there.
fn dir_there(dir: &Path) -> Option<(&Path, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        dir.ancestors().find_map(|there| {
            let m = std::fs::symlink_metadata(walkdir::short_path(there)).ok()?;
            let below = dir.strip_prefix(there).ok()?;
            m.is_dir()
                .then(|| (there, hash_of((m.dev(), m.ino(), below))))
        })
    }
    #[cfg(not(unix))]
    {
        _ = dir;
        None
    }
}

/// BackOtter: the files with other names, by device and inode, a name of
/// which the restore removed or renamed another file over, clearing their
/// restricting flags for that ([`remove_held`]): they were the restore's to
/// manage, and `--delete` clears them again for an unexpected name of such
/// a file ([`remove_extra`]). A bcachefs snapshot can share the device and
/// inode numbers of its origin's files, so a name there of another file
/// may count too: `--delete` removes it all the same, only past its
/// restricting flags. As in BackOtter's restic (`replacedLinks`).
#[derive(Debug, Default)]
pub(super) struct Replaced(BTreeSet<(u64, u64)>);

/// BackOtter: the device and inode of what is at `path`, and whether it has
/// other names; `None` for a directory, or nothing there.
fn file_id(path: &Path) -> Option<((u64, u64), bool)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(walkdir::short_path(path))
            .ok()
            .filter(|m| !m.is_dir())
            .map(|m| ((m.dev(), m.ino()), m.nlink() > 1))
    }
    #[cfg(not(unix))]
    {
        _ = path;
        None
    }
}

/// BackOtter: removes the name `target` with `remove` (or renames another
/// file over it: a hard link broken), past the restricting flags that would
/// refuse that, where its node says what they are (`sets_flags`): they come
/// off held ([`osattrs::clear_restricting_flags_held`]) and go back on the
/// file it was, through the descriptor held since, whether the name is
/// gone or not, so that its other names, outside the destination too, keep
/// them. A file with other names whose name is gone is noted in
/// `replaced`, for `--delete`. Returns what `remove` returned, and whether
/// the flags went back.
pub(super) fn remove_held(
    target: &Path,
    sets_flags: bool,
    replaced: &mut Replaced,
    remove: impl FnOnce(&Path, &mut Replaced) -> std::io::Result<()>,
) -> (std::io::Result<()>, std::io::Result<()>) {
    // BackOtter: past PATH_MAX, `remove` and the calls here take a short
    // path to it each (walkdir::short_path), and their messages name
    // `target`.
    if !sets_flags {
        return (remove(target, replaced), Ok(()));
    }
    let id = file_id(target);
    let held = osattrs::clear_restricting_flags_held(target);
    let removed = remove(target, replaced);
    let gone = removed
        .as_ref()
        .map_or_else(|err| err.kind() == std::io::ErrorKind::NotFound, |()| true);
    if gone && let Some((id, true)) = id {
        _ = replaced.0.insert(id);
    }
    (removed, held.put_back())
}

/// BackOtter: removes the file `path`, which `--delete` removes: a name of a
/// file the restore replaced another name of ([`Replaced`]) loses its
/// restricting flags first, held, and the file's other names get them back
/// once it is gone; any other keeps its flags, as in stock rustic, and
/// what they refuse fails with its error.
///
/// # Errors
///
/// * If it couldn't be removed, or the flags couldn't be put back.
fn remove_extra(path: &Path, replaced: &Replaced) -> std::io::Result<()> {
    // BackOtter: past PATH_MAX, through a short path to it.
    let path = &*walkdir::short_path(path);
    if !file_id(path).is_some_and(|(id, _)| replaced.0.contains(&id)) {
        return std::fs::remove_file(path);
    }
    let held = osattrs::clear_restricting_flags_held(path);
    let removed = std::fs::remove_file(path);
    removed_and_put_back(removed, held.put_back())
}

/// BackOtter: what [`remove_extra`] says of a removal past restricting
/// flags, held, and of their put-back: the removal's error, and the
/// put-back's too when that failed as well, since the file then stays
/// under all its names, outside the destination too, without the flags it
/// had (as `break_shared` reports it); a put-back that failed after the
/// name went is an error of its own.
fn removed_and_put_back(
    removed: std::io::Result<()>,
    put_back: std::io::Result<()>,
) -> std::io::Result<()> {
    match (removed, put_back) {
        (removed, Ok(())) => removed,
        (Ok(()), Err(err)) => Err(std::io::Error::new(
            err.kind(),
            format!("removed, but restricting flags not put back on its other names: {err}"),
        )),
        (Err(err), Err(perr)) => Err(std::io::Error::new(
            err.kind(),
            format!("{err}; its restricting flags not set back: {perr}"),
        )),
    }
}

/// BackOtter: reports how the early removal of `target` went, a later name
/// of a hard-linked file in the way of the link the metadata pass makes
/// (`removal`: what [`remove_held`] returned). A name that stays is no
/// error yet: the metadata pass tries again and reports it. Flags that
/// didn't go back on the file's other names are reported here
/// (`put_back_failed`), whether the name went or not: the metadata pass
/// finds them off already, so its own put-back has nothing to fail on.
fn report_early_removal(
    target: &Path,
    removal: (std::io::Result<()>, std::io::Result<()>),
    put_back_failed: impl FnOnce(&Path, &std::io::Error),
) {
    let (removed, put_back) = removal;
    if let Err(err) = removed {
        debug!("{} not removed early: {err}", target.display());
    }
    if let Err(err) = put_back {
        put_back_failed(target, &err);
    }
}

/// BackOtter: the snapshot targets (files and directories) a restore found
/// under another name than the walk of the destination saw, as in a
/// case-insensitive directory, where `SAME` is the snapshot's `same`, and
/// every target below a directory so found, by their paths with letters
/// folded to lower case ([`Self::key`]): `--delete` leaves such an entry,
/// which is the snapshot's ([`remove_unexpected`]). Removing it once the
/// walk was done removed a file the restore had planned, which it then
/// failed to read: a panic, the rest of the restore not done
/// (rustic-bko 0.11.4+backotter.14). Folding letters, not Unicode
/// normalization: a name the file system takes as another only by its
/// normal form is still removed.
#[derive(Debug, Default)]
struct Aliases(BTreeMap<String, PathBuf>);

impl Aliases {
    fn key(path: &Path) -> String {
        path.to_string_lossy().to_lowercase()
    }

    fn add(&mut self, target: &Path) {
        _ = self.0.insert(Self::key(target), target.to_path_buf());
    }

    /// Whether the directory of `target` is one of them.
    fn below_alias(&self, target: &Path) -> bool {
        !self.0.is_empty()
            && target
                .parent()
                .is_some_and(|dir| self.0.contains_key(&Self::key(dir)))
    }

    /// The target that the entry at `path` is, if it is one of them: the
    /// same entry (device and inode).
    fn target_of(&self, path: &Path) -> Option<&Path> {
        self.0
            .get(&Self::key(path))
            .map(PathBuf::as_path)
            .filter(|target| exact::same_entry(path, target))
    }
}

/// BackOtter: whether each component of `rel`, below `dest`, is a
/// directory, not a symlink to one: what a canonical path shows, for a path
/// past `PATH_MAX`, which has none (`process_node`'s `no_symlink_to`).
fn no_symlink_below(dest: &Path, rel: &Path) -> bool {
    let mut path = dest.to_path_buf();
    rel.components().all(|c| {
        path.push(c);
        matches!(c, std::path::Component::Normal(_))
            && std::fs::symlink_metadata(walkdir::short_path(&path)).is_ok_and(|m| m.is_dir())
    })
}

/// BackOtter: removes what `--delete` removes at `path` (a directory if
/// `is_dir`), unless it is a snapshot target under another name
/// ([`Aliases`]): a file then stays, and a directory loses only what is
/// unexpected below it, each entry in it as `path` is, its name taken as
/// the target's. Nothing there is no error: it went as such a target of
/// another type. Past what fails: the error is the first.
///
/// # Errors
///
/// * If some of it couldn't be removed.
fn remove_unexpected(
    path: &Path,
    is_dir: bool,
    aliases: &Aliases,
    dirs: &mut DirChanges,
    replaced: &Replaced,
) -> std::io::Result<()> {
    if std::fs::symlink_metadata(walkdir::short_path(path))
        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    // This process's own links' directory, an entry of a directory that is
    // such a target (the plan's walk hands none in): it stays, as there.
    if is_dir && walkdir::is_short_path_dir(path) {
        debug!(
            "{} left: this process's links to paths past PATH_MAX",
            path.display()
        );
        return Ok(());
    }
    let Some(target) = aliases.target_of(path) else {
        // Only a directory an entry goes from changes: one left as it is
        // keeps its flags and change time (DirChanges).
        dirs.change_parent(path);
        return if is_dir {
            remove_tree(path, replaced)
        } else {
            remove_extra(path, replaced)
        };
    };
    debug!("{} left: it is {}", path.display(), target.display());
    // A directory the walk saw there may since have been replaced by the
    // snapshot's file of that name: that stays, as a whole.
    if !is_dir || !std::fs::symlink_metadata(walkdir::short_path(target)).is_ok_and(|m| m.is_dir())
    {
        return Ok(());
    }
    let mut first = None;
    for entry in std::fs::read_dir(walkdir::short_path(target))? {
        let removed = entry.and_then(|entry| {
            let child = target.join(entry.file_name());
            let child_dir = entry.file_type()?.is_dir();
            remove_unexpected(&child, child_dir, aliases, dirs, replaced).map_err(|err| {
                std::io::Error::new(err.kind(), format!("{}: {err}", child.display()))
            })
        });
        if let Err(err) = removed {
            _ = first.get_or_insert(err);
        }
    }
    first.map_or(Ok(()), Err)
}

/// BackOtter: whether `entry` of a walk is this process's own links'
/// directory (paths past `PATH_MAX`: `walkdir::is_short_path_dir`) or
/// below it, by the entry and each directory above it in the walk: no
/// system call for an entry whose path has no such name in it.
fn in_links_dir(entry: &DirEntry) -> bool {
    entry
        .path()
        .ancestors()
        .take(entry.depth() + 1)
        .any(walkdir::is_short_path_dir)
}

/// BackOtter: removes the directory `dir` and all below it, which `--delete`
/// removes, each file as [`remove_extra`] does, one at a time, and past
/// what it can't remove: the error then says what failed first, and how
/// much was and wasn't removed. As in BackOtter's restic, which reports what
/// a partial removal deleted.
///
/// All but this process's own links' directory and its links, there when
/// `$TMPDIR` is in `dir`: they stay, not counted, and so do the directories
/// above them, each an error ("Directory not empty"), as is `dir` if it is
/// the links' directory itself. Each entry is asked ([`in_links_dir`]), as
/// the walk gives a directory after its contents: walkdir's `filter_entry`
/// then held back the directory alone, its links removed before it, and
/// skipped what the walk had left of the directory above it, neither
/// removed nor counted (ForkAudit1 G7-01).
///
/// # Errors
///
/// * If some of it couldn't be removed.
fn remove_tree(dir: &Path, replaced: &Replaced) -> std::io::Result<()> {
    let (mut removed, mut failed) = (0_u64, 0_u64);
    let mut first = None;
    for entry in WalkDir::new(dir).follow_links(false).contents_first(true) {
        let own = entry.as_ref().is_ok_and(in_links_dir);
        if own && entry.as_ref().is_ok_and(|entry| entry.depth() > 0) {
            continue;
        }
        let result = match &entry {
            Err(err) => Err(std::io::Error::other(err.to_string())),
            Ok(_) if own => Err(std::io::Error::other(
                "this process's links to paths past PATH_MAX are in it",
            )),
            Ok(entry) if entry.file_type().is_dir() => {
                std::fs::remove_dir(walkdir::short_path(entry.path()))
            }
            Ok(entry) => remove_extra(entry.path(), replaced),
        };
        match result {
            Ok(()) => removed += 1,
            Err(err) => {
                failed += 1;
                if first.is_none() {
                    let path = entry.as_ref().map_or_else(
                        |err| err.path().unwrap_or(dir).to_path_buf(),
                        |entry| entry.path().to_path_buf(),
                    );
                    first = Some((path, err));
                }
            }
        }
    }
    match first {
        None => Ok(()),
        Some((path, err)) => Err(std::io::Error::new(
            err.kind(),
            format!(
                "{failed} entries not removed, the first {}: {err}; {removed} removed",
                path.display()
            ),
        )),
    }
}

/// BackOtter: held (shared) by a restore while it makes an entry in the
/// destination, or writes to one ([`making_entries`]); [`put_back_xfs_options`]
/// takes it for good, so that nothing is made after it in a directory whose
/// options are back, to inherit them (realtime, an extent size hint, which
/// XFS changes on no file with data).
static MAKING_ENTRIES: RwLock<()> = RwLock::new(());

/// BackOtter: for a restore about to make an entry in the destination, or
/// write to one: it waits for the exit once [`put_back_xfs_options`] ran.
pub(crate) fn making_entries() -> RwLockReadGuard<'static, ()> {
    MAKING_ENTRIES
        .read()
        .unwrap_or_else(PoisonError::into_inner)
}

/// BackOtter: puts back, as they were, the XFS options a restore in this
/// process took off existing directories and hasn't put back yet.
///
/// For a program about to exit on an interrupt, which leaves a restore
/// stopped where it is, without its late pass: call it once, before exiting.
/// Once the entries being made are, no restore in this process makes or
/// writes one ([`making_entries`]: its threads wait for the exit) or takes a
/// directory's options off. Best effort: what fails is a warning.
pub fn put_back_xfs_options() {
    if XFS_PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_none()
    {
        return;
    }
    std::mem::forget(
        MAKING_ENTRIES
            .write()
            .unwrap_or_else(PoisonError::into_inner),
    );
    let Some(pending) = XFS_PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    else {
        return;
    };
    for (target, had) in pending {
        debug!("putting back XFS options {}: {had:?}", target.display());
        if let Err(err) = osattrs::restore_xfs_options(&target, &NodeType::Dir, &had) {
            warn!(
                "restore {}: XFS options not put back: {err}",
                target.display()
            );
        }
    }
}

/// BackOtter: whether `err`, from the walk of the destination, counts as an
/// error of the restore: restic walks the destination only for `--delete`
/// (`delete`), and fails then; a destination that isn't there yet holds
/// nothing to delete.
pub(super) fn walk_error_counts(err: &walkdir::Error, delete: bool) -> bool {
    let missing_root = err.depth() == 0
        && err
            .io_error()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    delete && !missing_root
}

/// BackOtter: what `collect_and_prepare` keeps of our own while it plans a
/// restore, and what it does to the destination that stock rustic doesn't,
/// as its walk of the snapshot's nodes and the destination's entries comes
/// to each (the methods, in the order the walk calls them) and once it is
/// done ([`Self::finish`]). Upstream's loop and closures stay in
/// `collect_and_prepare`, and call these.
#[derive(Debug)]
pub(super) struct Prepare<'a> {
    opts: RestoreOptions,
    dest: &'a LocalDestination,
    /// The destination's own path.
    dest_path: &'a Path,
    dry_run: bool,
    /// How `--exact` compares an entry with its node.
    how: exact::Compared,
    /// Whether the restore runs as root.
    root: bool,
    /// The existing directories the restore hasn't changed yet, which keep
    /// their restricting flags and XFS options until it does; the
    /// destination itself too, also where it keeps its own metadata (no
    /// node of its own, "" in the snapshot).
    pub(super) dirs: DirChanges,
    /// The files with other names a name of which the restore removed.
    replaced: Replaced,
    /// The files left shared whose hard link couldn't be broken, by their
    /// paths in the snapshot.
    unbroken: BTreeSet<PathBuf>,
    /// The failures restic counts as errors (`RestoreStats::errors`).
    errors: u64,
    /// The files planned: to restore, unchanged, verified, to modify.
    files: FileDirStats,
    /// Whether the destination held something, so that a node's entry may
    /// be there under another name the walk saw: in a case-insensitive
    /// directory (ext4 or tmpfs casefolding, APFS, ZFS
    /// casesensitivity=insensitive) `SAME` is the snapshot's `same`. It is
    /// the snapshot's file or directory (restored as one there, or replaced
    /// by one, as for any type that differs), so `--delete`, which sees the
    /// name `SAME` as unexpected, leaves it: the snapshot targets found
    /// under another name, and those below a directory so found, by their
    /// names folded (`aliases`). Only where nothing between the destination
    /// and the entry is a symlink: what is reached through one isn't the
    /// destination's.
    may_alias: bool,
    /// The destination's canonical path, where an entry may be an alias.
    canonical_dest: Option<PathBuf>,
    aliases: Aliases,
    /// The names of hard-linked files left until the walk has seen them all,
    /// by their paths in the snapshot.
    waiting: BTreeMap<PathBuf, Box<WaitingName>>,
    /// The directories such names are in, unless the destination was empty,
    /// with no mount point in it.
    link_dirs: Option<LinkDirs>,
    /// Under `--exact`, the hard-linked files whose first name is a file
    /// with other names, decided once the walk has seen all their names
    /// ([`LinkGroup`]), by what those have in common ([`HardlinkKey`]).
    groups: Vec<LinkGroup>,
    group_of: BTreeMap<HardlinkKey, usize>,
    /// Under `--delete`, the later names of hard-linked files in the way of
    /// the link the metadata pass makes, with other names themselves
    /// (removed early).
    in_the_way: Vec<(PathBuf, HardlinkKey)>,
}

impl<'a> Prepare<'a> {
    /// For a restore with `opts` into `dest`, whose own path is
    /// `dest_path`; with `dry_run`, nothing there is made, removed or
    /// changed.
    pub(super) fn new(
        opts: RestoreOptions,
        dest: &'a LocalDestination,
        dest_path: &'a Path,
        dry_run: bool,
    ) -> Self {
        let mut dirs = DirChanges::default();
        if !dry_run && std::fs::symlink_metadata(dest_path).is_ok_and(|m| m.is_dir()) {
            dirs.note(dest_path, Path::new(""), false);
        }
        let how = super::compared(opts);
        let root = osattrs::is_root();
        let held = std::fs::read_dir(dest_path).is_ok_and(|mut d| d.next().is_some());
        let may_alias = !dry_run && held;
        let canonical_dest = may_alias.then(|| dest_path.canonicalize().ok()).flatten();
        Self {
            opts,
            dest,
            dest_path,
            dry_run,
            how,
            root,
            dirs,
            replaced: Replaced::default(),
            unbroken: BTreeSet::new(),
            errors: 0,
            files: FileDirStats::default(),
            may_alias,
            canonical_dest,
            aliases: Aliases::default(),
            waiting: BTreeMap::new(),
            link_dirs: held.then(LinkDirs::default),
            groups: Vec::new(),
            group_of: BTreeMap::new(),
            in_the_way: Vec::new(),
        }
    }

    /// Whether the snapshot is BackOtter's: a node's missing attributes
    /// mean none.
    const fn known_bko(&self) -> bool {
        self.opts.origin.known_bko()
    }

    /// One more failure restic counts as an error.
    const fn count(&mut self) {
        self.errors += 1;
    }

    /// Flags that go on before entries or contents couldn't be set, which
    /// counts unless the file system doesn't support them.
    fn prepare_failed(&mut self, path: &Path, err: &std::io::Error) {
        warn!("restore {}: {err}", path.display());
        if osattrs::restore_error_counts(err, osattrs::NotRoot::Counted, self.root) {
            self.count();
        }
    }

    /// Restricting flags couldn't be put back on the other names of a file
    /// whose name the restore removed ([`remove_held`]).
    fn put_back_failed(&mut self, path: &Path, err: &std::io::Error) {
        error!(
            "restore {}: restricting flags not put back on its other names: {err}",
            path.display()
        );
        self.count();
    }

    /// A node's path in the destination; one that would leave it (`..`, an
    /// absolute path) is an error. Every path this restore touches outside
    /// `LocalDestination`'s own calls is taken from here, so that it is
    /// checked too.
    pub(super) fn target_of(&self, path: &Path) -> RusticResult<PathBuf> {
        self.dest.path(path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Invalid path in snapshot for restore destination: `{path}`.",
                err,
            )
            .attach_context("path", path.display().to_string())
        })
    }

    /// What has a node's name but another type, and any special file, is
    /// removed first, with or without `--delete`, as BackOtter's restic
    /// does: a directory is restored as a directory, not through a symlink
    /// to wherever that points, and a file or special file is made anew.
    /// Without `--delete` a directory only goes if it is empty. It loses
    /// the restricting flags that would refuse that first, where its node
    /// says what they are (`sets`), and a file with other names gets them
    /// back once this name is gone ([`remove_held`]). Whether the old one
    /// is gone.
    fn remove_in_the_way(&mut self, path: &Path, is_dir: bool, sets: bool) -> bool {
        self.dirs.change_parent(path);
        let delete = self.opts.delete;
        // BackOtter: nothing below a directory loses its flags: what
        // refuses removal stays, as with --delete.
        let (removed, put_back) = remove_held(path, sets, &mut self.replaced, |path, replaced| {
            match (is_dir, delete) {
                (false, _) => std::fs::remove_file(walkdir::short_path(path)),
                (true, true) => remove_tree(path, replaced),
                (true, false) => std::fs::remove_dir(walkdir::short_path(path)),
            }
        });
        if let Err(err) = put_back {
            self.put_back_failed(path, &err);
        }
        removed
            .map_err(|err| {
                error!("error removing {}: {err}", path.display());
                self.count();
            })
            .is_ok()
    }

    /// [`Self::remove_in_the_way`] for `entry` of the walk `walker`, which
    /// is in the way of `node`: returns the next entry (`next_entry`'s) and
    /// whether the old one is gone.
    ///
    /// What the restore finds in its way loses the flags that would refuse
    /// its being rewritten, replaced or given its metadata (immutable,
    /// append-only, undeletable), as in BackOtter's restic, where its node
    /// says which flags it had, and only as the restore changes it
    /// ([`DirChanges`], [`remove_held`], [`Self::plan_file`], the metadata
    /// pass): the late flags pass sets those. Elsewhere they stay, as in
    /// stock rustic, and what they refuse fails with its error.
    pub(super) fn replace_existing(
        &mut self,
        walker: &mut walkdir::IntoIter,
        entry: &DirEntry,
        node: &Node,
        next_entry: impl Fn(&mut walkdir::IntoIter) -> Option<DirEntry>,
    ) -> (Option<DirEntry>, bool) {
        let sets = osattrs::node_sets_flags(node, self.known_bko());
        if entry.depth() == 0 {
            return (next_entry(walker), false);
        }
        let is_dir = entry.file_type().is_dir();
        let removed = if self.dry_run {
            info!("would have replaced {}", entry.path().display());
            true
        } else {
            self.remove_in_the_way(entry.path(), is_dir, sets)
        };
        if is_dir {
            walker.skip_current_dir();
        }
        (next_entry(walker), removed)
    }

    /// Whether `target`, the path of `node`, is there (`exists`: as the
    /// walk saw it), under another name too (`may_alias`): an entry found
    /// under another name is the snapshot's if its type is the node's, and
    /// is removed as in the way otherwise ([`Self::remove_in_the_way`]).
    pub(super) fn found_under_another_name(
        &mut self,
        target: &Path,
        node: &Node,
        exists: bool,
    ) -> bool {
        let mut exists = exists;
        if self.may_alias && !exists && matches!(node.node_type, NodeType::Dir | NodeType::File) {
            let below = self.aliases.below_alias(target);
            if let Ok(meta) = std::fs::symlink_metadata(walkdir::short_path(target))
                && (below || self.no_symlink_to(target))
            {
                debug!("{} is there under another name", target.display());
                let right_type = if node.is_dir() {
                    meta.is_dir()
                } else {
                    meta.is_file()
                };
                exists = right_type
                    || !self.remove_in_the_way(
                        target,
                        meta.is_dir(),
                        osattrs::node_sets_flags(node, self.known_bko()),
                    );
                self.aliases.add(target);
            } else if below {
                self.aliases.add(target);
            }
        }
        exists
    }

    /// Whether nothing between the destination and `target` is a symlink.
    fn no_symlink_to(&self, target: &Path) -> bool {
        let (Some(canonical), Some(parent)) = (&self.canonical_dest, target.parent()) else {
            return false;
        };
        parent
            .strip_prefix(self.dest_path)
            .is_ok_and(|rel| match parent.canonicalize() {
                Ok(c) => c == canonical.join(rel),
                // BackOtter: past PATH_MAX, which no canonical path is given
                // for (ENAMETOOLONG): each directory below the destination
                // looked at, through a short path to it.
                Err(err) if err.kind() == std::io::ErrorKind::InvalidFilename => {
                    no_symlink_below(self.dest_path, rel)
                }
                Err(_) => false,
            })
    }

    /// The directory `node`, at `path` in the snapshot, is there, at
    /// `target`.
    ///
    /// A directory there keeps its restricting flags and XFS options until
    /// the restore makes, removes or renames an entry in it
    /// ([`DirChanges`]), so that one it leaves as it is keeps its inode's
    /// change time. Then the XFS options come off until the late pass, so
    /// that the entries the restore makes in it inherit none of them (as in
    /// one it creates, which gets them last): realtime inheritance would
    /// make its new regular files realtime, on an XFS with a realtime
    /// device, for good once they have data.
    ///
    /// An empty directory (a mount point, the destination of
    /// `SNAP:subfolder`) gets the flags that go on before entries as one
    /// the restore creates, unless its metadata already match (`--exact`).
    pub(super) fn existing_dir(&mut self, path: &Path, node: &Node, target: &Path) {
        let is_dir =
            std::fs::symlink_metadata(walkdir::short_path(target)).is_ok_and(|m| m.is_dir());
        if !self.dry_run && is_dir {
            self.dirs.note(
                target,
                path,
                osattrs::node_sets_flags(node, self.known_bko()),
            );
        }
        if !self.dry_run
            && is_dir
            && std::fs::read_dir(walkdir::short_path(target))
                .is_ok_and(|mut dir| dir.next().is_none())
            && !(self.opts.exact && exact::already_matches(target, node, self.how))
        {
            self.dirs.change(target);
            if let Err(err) = osattrs::prepare_dir(target, node, self.known_bko()) {
                self.prepare_failed(path, &err);
            }
        }
    }

    /// The restore made the directory `node`, at `path` in the snapshot, at
    /// `target`: flags a file system only takes on an empty directory
    /// (casefolding) go on before its entries, or come off if it inherited
    /// them where the node says it had none (a snapshot of BackOtter's);
    /// without a word on them, it keeps what it inherited.
    pub(super) fn created_dir(&mut self, path: &Path, node: &Node, target: &Path) {
        if let Err(err) = osattrs::prepare_dir(target, node, self.known_bko()) {
            self.prepare_failed(path, &err);
        }
    }

    /// The name under which the walk has come before to the entry of the
    /// destination that the name `path` of a hard-linked file is, if it has:
    /// the one in the first path of its directory ([`LinkDirs`]). Asked for
    /// each such name, in the walk's order.
    pub(super) fn name_before(&mut self, path: &Path) -> Option<PathBuf> {
        let dest = self.dest;
        let LinkDirs { paths, last, names } = self.link_dirs.as_mut()?;
        let (dir, name) = (path.parent()?, path.file_name()?);
        if last.as_ref().is_none_or(|(last, _)| last != dir) {
            let target = dest.path(dir).ok()?;
            let before = dir_there(&target).and_then(|(there, hash)| match paths.entry(hash) {
                Entry::Vacant(entry) => {
                    _ = entry.insert(dir.into());
                    None
                }
                Entry::Occupied(entry) => {
                    let first = &**entry.get();
                    let one = first != dir
                        && dest.path(first).is_ok_and(|first| {
                            dir_there(&first).is_some_and(|(first, _)| exact::one_dir(first, there))
                        });
                    one.then(|| first.to_path_buf())
                }
            });
            *last = Some((dir.to_path_buf(), before));
        }
        let before = last.as_ref()?.1.as_ref().map(|first| first.join(name));
        let new = names.insert(hash_of(before.as_deref().unwrap_or(path)));
        before.filter(|_| !new)
    }

    /// The walk is at the name `path` of the hard-linked file `node`, which
    /// isn't the first with its numbers (`entry`), or whose contents weren't
    /// backed up; it is there or not (`exists`), at `target`. It is a later
    /// name of that first one's file, or left waiting ([`WaitingName`]).
    ///
    /// An entry the walk has come to before, as the name `before`
    /// ([`Self::name_before`]) or as the first one ([`Self::one_entry`]),
    /// counts once. It is one file under both names: where they were read
    /// with different contents, which would both go into it, the numbers
    /// are one file's, as in stock rustic.
    pub(super) fn later_name(
        &mut self,
        entry: Entry<'_, HardlinkKey, FirstName>,
        path: &Path,
        node: &Node,
        target: PathBuf,
        exists: bool,
        before: Option<&Path>,
    ) {
        let key = *entry.key();
        let content = content_hash(node);
        if let Entry::Occupied(mut entry) = entry {
            let first = entry.get_mut();
            first.links = first.links.max(links(node));
            // 0 for the first one's contents, as where none were backed up.
            let firsts = first.content;
            let read = |content| if content == firsts { 0 } else { content };
            let now = read(content);
            let before = match before.map(|before| self.waiting.get(before)) {
                Some(name) => Some(name.map_or(0, |name| read(name.key.other))),
                None => (now != 0 && self.one_entry(&first.path, &target)).then_some(0),
            };
            match before {
                None => first.names = first.names.saturating_add(1),
                Some(before) if before == now => {}
                Some(_) => first.take_for_one(),
            }
            if now == 0 {
                self.later_link_name(key, node, target, exists);
                return;
            }
        }
        let name = WaitingName {
            key: HardlinkKey {
                other: content,
                ..key
            },
            node: node.clone(),
            target,
            exists,
        };
        _ = self.waiting.insert(path.to_path_buf(), Box::new(name));
    }

    /// Whether `target` is the entry of the destination that the snapshot's
    /// name `first` is, as in a case-insensitive directory: its file, which
    /// has no other name.
    fn one_entry(&self, first: &Path, target: &Path) -> bool {
        self.dest
            .path(first)
            .is_ok_and(|first| exact::one_file(&first, target))
            && !exact::has_other_names(target)
    }

    /// `target` is a later name of the hard-linked file `node` (`key`),
    /// which the metadata pass links to its first name; it is there or not
    /// (`exists`). A name of a [`LinkGroup`]'s is in the way too, when the
    /// group gets a file of its own, as in BackOtter's restic
    /// (`linkedInTheWay`).
    pub(super) fn later_link_name(
        &mut self,
        key: HardlinkKey,
        node: &Node,
        target: PathBuf,
        exists: bool,
    ) {
        if let Some(&g) = self.group_of.get(&key) {
            self.groups[g].others.push(target.clone());
        }
        if self.opts.delete
            && !self.dry_run
            && exists
            && osattrs::node_sets_flags(node, self.known_bko())
            && file_id(&target).is_some_and(|(_, linked)| linked)
        {
            self.in_the_way.push((target, key));
        }
    }

    /// Plans the regular file `node`, at `path` in the snapshot and
    /// `target` in the destination, there or not (`exists`): a first name,
    /// or a file without other names in the snapshot.
    ///
    /// A file whose contents weren't backed up (one illumos quarantined) is
    /// restored empty, with the rest of its metadata, its system attributes
    /// last as for any file; one warning for it, not for each of its hard
    /// links. It goes into a new, empty file, as in BackOtter's restic: a
    /// file there may be quarantined, which keeps its contents and extended
    /// attributes closed to the restore too.
    ///
    /// Under `--exact`, a file there with other names gets one of its own
    /// before the restore writes to it, so that nothing reaches them,
    /// unless its names are already exactly the snapshot's ([`LinkGroup`]):
    /// that is known once the walk has seen them all ([`Self::finish`]).
    ///
    /// # Errors
    ///
    /// * If the file could not be matched against what is there.
    pub(super) fn plan_node_file<S: IndexedFull>(
        &mut self,
        plan: &mut RestorePlan,
        repo: &Repository<S>,
        path: &Path,
        node: &Node,
        target: &Path,
        exists: bool,
    ) -> RusticResult<()> {
        if let Some(size) = osattrs::unread_size(node) {
            warn!(
                "{}: contents were not backed up (av_quarantined at backup, {size} bytes)",
                target.display()
            );
            if !self.dry_run
                && std::fs::symlink_metadata(walkdir::short_path(target)).is_ok_and(|m| m.is_file())
            {
                self.dirs.change_parent(target);
                let sets = osattrs::node_sets_flags(node, self.known_bko());
                let (removed, put_back) = remove_held(target, sets, &mut self.replaced, |t, _| {
                    std::fs::remove_file(walkdir::short_path(t))
                });
                if let Err(err) = removed {
                    warn!("restore {}: {err}", path.display());
                    self.count();
                }
                if let Err(err) = put_back {
                    self.put_back_failed(target, &err);
                }
            }
        }
        if self.opts.exact && exists && !self.dry_run && exact::has_other_names(target) {
            if let Some(key) = linked_file(&plan.hardlink_candidates, node) {
                _ = self.group_of.insert(key, self.groups.len());
                self.groups.push(LinkGroup {
                    path: path.to_path_buf(),
                    node: node.clone(),
                    target: target.to_path_buf(),
                    others: Vec::new(),
                });
                return Ok(());
            }
            if !self.break_shared(path, node, target, true) {
                return Ok(());
            }
        }
        self.plan_file(plan, repo, path, node, target, exists)
    }

    /// Whether `target`, a name of the hard-linked file `key`, is in the
    /// destination a name of another file of the snapshot's with the same
    /// numbers: an earlier restore linked them by those alone, as stock
    /// rustic does. Not where only the numbers are the same there too, as a
    /// bcachefs snapshot's and its origin's are ([`exact::one_file`]).
    fn linked_by_numbers(&self, plan: &RestorePlan, key: HardlinkKey, target: &Path) -> bool {
        let files = HardlinkKey { other: 0, ..key }..=HardlinkKey {
            other: u64::MAX,
            ..key
        };
        plan.hardlink_candidates
            .range(files)
            .filter(|(file, _)| **file != key)
            .filter_map(|(_, first)| self.dest.path(&first.path).ok())
            .any(|other| exact::one_file(&other, target))
    }

    /// Under `--exact`, the existing file `target`, which has other names,
    /// gets a name of its own before the restore writes to it or sets its
    /// metadata, so that nothing reaches them (`exact::break_link`); with or
    /// without it, a name of another file of the snapshot's
    /// ([`Self::linked_by_numbers`]) is removed instead (`clone` false). Its
    /// restricting flags come off first, where its node says what they
    /// are, for the rename or removal, and go back on the file it was,
    /// which its other names still are, through a descriptor held open
    /// ([`remove_held`]). One whose link can't be broken is an error, and
    /// is left exactly as it is (`unbroken`): no contents, no holes filled,
    /// no metadata, nor any of the snapshot's other names for it linked to
    /// it. True if it was broken.
    fn break_shared(&mut self, path: &Path, node: &Node, target: &Path, clone: bool) -> bool {
        self.dirs.change_parent(target);
        let sets = osattrs::node_sets_flags(node, self.known_bko());
        let (broken, put_back) = remove_held(target, sets, &mut self.replaced, |target, _| {
            if !clone {
                return std::fs::remove_file(walkdir::short_path(target));
            }
            exact::break_link(target).map(|cloned| {
                debug!("hard link of {} broken, cloned: {cloned}", target.display());
            })
        });
        match broken {
            Ok(()) => {
                if let Err(err) = put_back {
                    self.put_back_failed(target, &err);
                }
                true
            }
            Err(err) => {
                let err = match put_back {
                    Ok(()) => err.to_string(),
                    Err(perr) => format!("{err}; its restricting flags not set back: {perr}"),
                };
                error!(
                    "restore {}: left as it is, its hard link not broken: {err}",
                    path.display()
                );
                self.count();
                _ = self.unbroken.insert(path.to_path_buf());
                false
            }
        }
    }

    /// Plans the contents of the file `node` at `target`, which was there
    /// (`exists`) or not: what is there, of its size, is matched blob by
    /// blob, and what differs is written, or cloned whole from a file
    /// restored elsewhere (`--clone-from`). A file there loses the
    /// restricting flags that would refuse its being rewritten (immutable,
    /// append-only), where its node says what they are, only as the restore
    /// changes it: before it is written, cloned over, or its holes filled;
    /// one whose contents are right keeps them, and its inode its change
    /// time. The late flags pass sets the node's.
    ///
    /// Upstream's match on what `add_file` found (here
    /// [`RestorePlan::match_file`] and [`RestorePlan::push_file`]), with
    /// its counts of files unchanged, verified, to modify and to restore.
    fn plan_file<S: IndexedFull>(
        &mut self,
        plan: &mut RestorePlan,
        repo: &Repository<S>,
        path: &Path,
        node: &Node,
        target: &Path,
        exists: bool,
    ) -> RusticResult<()> {
        let (opts, dry_run) = (self.opts, self.dry_run);
        let sets = osattrs::node_sets_flags(node, self.known_bko());
        // BackOtter: whether the file goes into a new, empty file,
        // which can be restored sparse (write_sparse): nothing is
        // there now, seen by the walk of the destination or not (a
        // file below a symlinked directory), or left there by
        // a hard link broken, or a file in the way removed.
        let fresh = if dry_run {
            !exists
        } else {
            matches!(std::fs::symlink_metadata(walkdir::short_path(target)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound)
        };
        if fresh && !dry_run {
            self.dirs.change_parent(target);
        }
        let sparse = super::write_sparse(opts.sparse, node, fresh);
        // BackOtter: a file left as it is, which had no holes at
        // backup, gets its holes allocated (a swap file left with
        // holes by an interrupted restore): only where the snapshot
        // says so (fills_holes). Whether it did (with --dry-run:
        // would), which makes it a file modified, as in BackOtter's
        // restic. One to fill loses the flags that would refuse that
        // first.
        let fill_holes = || {
            if !super::fills_holes(opts, node) {
                return false;
            }
            if dry_run {
                return osattrs::holes_to_fill(target, node.meta.size);
            }
            if sets && osattrs::holes_to_fill(target, node.meta.size) {
                osattrs::clear_restricting_flags(target);
            }
            let filled = osattrs::fill_holes(target, node.meta.size);
            if let Some(err) = &filled.error {
                warn!("restore {}: holes not filled: {err}", path.display());
            }
            filled.changed
        };
        // BackOtter: with --dry-run, a name the restore would remove first
        // (plan_waiting) is there, and nothing of it would be kept.
        let gone = dry_run
            && exists
            && linked_file(&plan.hardlink_candidates, node)
                .is_some_and(|key| self.linked_by_numbers(plan, key, target));
        // collect blobs needed for restoring
        let matched = match plan.match_file(
            (!gone).then_some(self.dest),
            node,
            path.to_path_buf(),
            repo,
            opts.verify_existing,
        )? {
            FileMatch::Existing => {
                // Note that exists = false and Existing can happen if the file is changed between scanning the dir
                // and calling match_file. So we don't care about exists but trust match_file here.
                trace!("identical file: {}", path.display());
                if fill_holes() {
                    self.files.modify += 1;
                } else {
                    self.files.unchanged += 1;
                }
                return Ok(());
            }
            FileMatch::Blobs(matched) => matched,
        };
        if matched.changes() && !dry_run {
            if !fresh && sets {
                osattrs::clear_restricting_flags(target);
            }
            if self.cloned(plan, path, node, target, exists) {
                return Ok(());
            }
        }
        match plan.push_file(matched, sparse) {
            AddFileResult::Verified => {
                trace!("verified identical file: {}", path.display());
                if fill_holes() {
                    self.files.modify += 1;
                } else {
                    self.files.verified += 1;
                }
            }
            // TODO: The differentiation between files to modify and files to create could be done only by add_file
            // Currently, add_file never returns Modify, but always New, so we differentiate based on exists
            AddFileResult::Modify if exists && !fresh => {
                self.files.modify += 1;
                debug!("to modify: {}", path.display());
            }
            AddFileResult::Modify => {
                if exists {
                    self.files.modify += 1;
                } else {
                    self.files.restore += 1;
                }
                debug!("to restore: {}", path.display());
                // BackOtter: flags a file system only takes on an
                // empty file (btrfs's no-copy-on-write) go on before
                // the contents.
                if !dry_run && let Err(err) = osattrs::prepare_file(target, node) {
                    self.prepare_failed(path, &err);
                }
            }
        }
        Ok(())
    }

    /// Under `--exact`, a file restored elsewhere with the same contents
    /// (`--clone-from`) is cloned, not written; a clone that fails leaves
    /// the file as it was, for the restore to write only what differs.
    /// Whether the file `node` at `target` was cloned, and so counted (to
    /// modify if it was there, `exists`, else to restore).
    fn cloned(
        &mut self,
        plan: &mut RestorePlan,
        path: &Path,
        node: &Node,
        target: &Path,
        exists: bool,
    ) -> bool {
        let clone = (self.opts.exact && exact::clone_ok(node))
            .then(|| {
                node.content
                    .as_deref()
                    .and_then(|c| self.dest.clone_source(c))
            })
            .flatten();
        let Some(src) = clone else {
            return false;
        };
        self.dirs.change_parent(target);
        match exact::clone_file(&src, target, node.meta.size) {
            Ok(()) => {
                plan.cloned_size += node.meta.size;
                if exists {
                    self.files.modify += 1;
                } else {
                    self.files.restore += 1;
                }
                debug!("cloned: {}", path.display());
                true
            }
            Err(err @ exact::CloneFailed::TempLeft { .. }) => {
                warn!(
                    "restore {}: not cloned from {}: {err}",
                    path.display(),
                    src.display()
                );
                false
            }
            Err(err) => {
                debug!("not cloned from {}: {err}", src.display());
                false
            }
        }
    }

    /// Plans the names of hard-linked files the walk left waiting
    /// ([`WaitingName`]), now that it has seen them all. Where the numbers
    /// are more than one file's ([`FirstName::several`]), names with the
    /// same contents are one file; elsewhere all are later names of the
    /// first, whose contents the file gets. So is one whose contents weren't
    /// backed up, unless no name's were.
    ///
    /// Another file's name that an earlier restore linked to the first's
    /// ([`Self::linked_by_numbers`]) is removed here, and that file restored
    /// whole: the first is left with its own names, all of them
    /// ([`LinkGroup::kept`]), and neither gets the other's contents.
    fn plan_waiting<S: IndexedFull>(
        &mut self,
        plan: &mut RestorePlan,
        repo: &Repository<S>,
    ) -> RusticResult<()> {
        let waiting = std::mem::take(&mut self.waiting);
        let first_of = |key| HardlinkKey { other: 0, ..key };
        let several: BTreeSet<_> = waiting
            .values()
            .filter(|name| {
                name.key.other != 0
                    && plan
                        .hardlink_candidates
                        .get(&first_of(name.key))
                        .is_some_and(|first| first.several(&name.node, self.opts.backup_start))
            })
            .map(|name| first_of(name.key))
            .collect();

        for (path, name) in waiting {
            let WaitingName {
                mut key,
                node,
                target,
                exists,
            } = *name;
            if !several.contains(&first_of(key)) {
                key.other = 0;
            }
            // One whose first name couldn't be removed stays with it.
            let first = plan.hardlink_candidates.get(&key);
            let stays = first.is_some_and(|first| self.unbroken.contains(&*first.path));
            let left = exists
                && !self.dry_run
                && !stays
                && self.linked_by_numbers(plan, key, &target)
                && !self.break_shared(&path, &node, &target, false);
            match plan.hardlink_candidates.entry(key) {
                Entry::Vacant(entry) => {
                    _ = entry.insert(FirstName::new(&path, &node));
                    if !left {
                        self.plan_node_file(plan, repo, &path, &node, &target, exists)?;
                    }
                }
                Entry::Occupied(_) if left => {}
                Entry::Occupied(_) => self.later_link_name(key, &node, target, exists),
            }
        }
        Ok(())
    }

    /// What waits until the walk has seen every name, in this order.
    ///
    /// The names of hard-linked files left waiting are planned
    /// ([`Self::plan_waiting`]).
    ///
    /// Under `--exact`, each hard-linked file whose names in the
    /// destination, all seen now, are exactly the snapshot's keeps its
    /// inode; any other gets a name of its own, to be linked to in the
    /// metadata pass.
    ///
    /// What the metadata pass links over that has other names goes now, so
    /// that `--delete` knows them ([`Replaced`]). What can't be removed is
    /// left for the metadata pass, which tries again and reports it.
    ///
    /// `--delete` (`extra`: what it removes, as the walk found it), past
    /// what it can't remove, each an error: a name of a file the restore
    /// replaced another name of loses its restricting flags first, held,
    /// which the file's other names get back (`remove_extra`). What is a
    /// snapshot target under another name stays, and only what is
    /// unexpected below it goes ([`Aliases`]); what is gone already
    /// (replaced as such a target) is no error.
    ///
    /// # Errors
    ///
    /// * If a file could not be matched against what is there.
    pub(super) fn finish<S: IndexedFull>(
        &mut self,
        plan: &mut RestorePlan,
        repo: &Repository<S>,
        extra: Vec<(PathBuf, bool)>,
    ) -> RusticResult<()> {
        self.plan_waiting(plan, repo)?;

        for group in std::mem::take(&mut self.groups) {
            if !group.kept() && !self.break_shared(&group.path, &group.node, &group.target, true) {
                continue;
            }
            self.plan_file(plan, repo, &group.path, &group.node, &group.target, true)?;
        }

        for (target, key) in std::mem::take(&mut self.in_the_way) {
            let Some(FirstName { path, .. }) = plan.hardlink_candidates.get(&key) else {
                continue;
            };
            if self.unbroken.contains(&**path)
                || self
                    .dest
                    .path(path)
                    .is_ok_and(|c| exact::same_file(&c, &target))
            {
                continue;
            }
            self.dirs.change_parent(&target);
            let removal = remove_held(&target, true, &mut self.replaced, |t, _| {
                std::fs::remove_file(walkdir::short_path(t))
            });
            report_early_removal(&target, removal, |path, err| {
                self.put_back_failed(path, err);
            });
        }

        for (path, is_dir) in extra {
            if let Err(err) =
                remove_unexpected(&path, is_dir, &self.aliases, &mut self.dirs, &self.replaced)
            {
                error!("error removing {}: {err}", path.display());
                self.count();
            }
        }
        Ok(())
    }

    /// Hands `plan` what the rest of the restore goes on with (the
    /// directories not changed yet and the XFS options taken off, the files
    /// whose hard link wasn't broken), and `stats` the errors counted and
    /// the files planned.
    pub(super) fn into_plan(self, plan: &mut RestorePlan, stats: &mut RestoreStats) {
        plan.unbroken = self.unbroken;
        plan.dirs = self.dirs;
        stats.errors += self.errors;
        stats.files.restore += self.files.restore;
        stats.files.unchanged += self.files.unchanged;
        stats.files.verified += self.files.verified;
        stats.files.modify += self.files.modify;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name of a hard-linked file with the contents `blobs`.
    fn hard_link(blobs: &[u8]) -> Node {
        use crate::{backend::node::Metadata, crypto::hasher::hash};

        let meta = Metadata {
            device_id: 9,
            inode: 7,
            links: 2,
            ..Metadata::default()
        };
        let mut node = Node::new_node("f".as_ref(), NodeType::File, meta);
        node.content = Some(blobs.iter().map(|b| hash(&[*b]).into()).collect());
        node
    }

    /// QA 32: numbers are more than one file's only where no write while the
    /// backup ran explains the later name's other contents, by its change
    /// time and mtime and the first name's change time, all in seconds since
    /// the backup began; whether they are is given with that start known,
    /// and with it unknown.
    #[test]
    fn files_told_apart_by_their_times() {
        const START: i64 = 1_700_000_000;
        let at = |secs: Option<i64>| Timestamp::from_second(START + secs?).ok();
        let (old, older, before, during) = (Some(-9000), Some(-9500), Some(-500), Some(5));
        let (a_little, future, y1970) = (Some(-30), Some(9000), Some(-START));

        for (first, later, mtime, several) in [
            // Written to between the reads, once or again, or cut otherwise.
            (old, during, during, [false, false]),
            (during, Some(9), Some(9), [false, false]),
            (old, old, older, [false, false]),
            // The same, with the clock set back before the backup.
            (future, during, during, [false, false]),
            (future, during, older, [false, false]),
            // An inode used again by an older file, as a package's is.
            (old, during, older, [true, true]),
            (old, during, y1970, [true, true]),
            (old, during, before, [true, false]),
            // The later file from before the backup, or both.
            (old, before, before, [true, false]),
            (before, old, old, [true, false]),
            (during, old, old, [true, false]),
            // Clocks can differ a little.
            (old, a_little, a_little, [false, false]),
            (old, during, a_little, [false, false]),
            (during, a_little, a_little, [false, false]),
            // Not every time is known.
            (None, during, older, [false, false]),
            (old, None, older, [false, false]),
            (old, during, None, [false, false]),
            (old, before, None, [true, false]),
        ] {
            let (mut first_node, mut node) = (hard_link(&[1]), hard_link(&[2]));
            first_node.meta.ctime = at(first);
            (node.meta.ctime, node.meta.mtime) = (at(later), at(mtime));
            let first_name = FirstName::new("a".as_ref(), &first_node);
            let found = [at(Some(0)), None].map(|start| first_name.several(&node, start));
            assert_eq!(found, several, "{first:?}, {later:?}, {mtime:?}");
        }
    }

    /// QA 32: they aren't where nothing wrote to the file, by its size and
    /// mtime, and its blobs were only cut otherwise when its mode or links
    /// had changed after its first name was read; but they are where each
    /// has one blob, which is cut no other way.
    #[test]
    fn files_not_told_apart_by_how_they_are_cut() {
        let at = |secs: i64| Timestamp::from_second(1_700_000_000 + secs).ok();
        let node = |blobs: &[u8], size, mtime, ctime| {
            let mut node = hard_link(blobs);
            (node.meta.size, node.meta.mtime) = (size, at(mtime));
            node.meta.ctime = at(ctime);
            node
        };
        for (first, later, size, mtime, several) in [
            (&[1, 2][..], &[1, 3, 4][..], 9, -9000, false),
            (&[1, 2], &[3], 9, -9000, false),
            (&[3], &[1, 2], 9, -9000, false),
            (&[1], &[2], 9, -9000, true),
            (&[1, 2], &[1, 3, 4], 8, -9000, true),
            (&[1, 2], &[1, 3, 4], 9, -9001, true),
        ] {
            let mut first_name = FirstName::new("a".as_ref(), &node(first, 9, -9000, -8000));
            let later = node(later, size, mtime, 5);
            for start in [at(0), None] {
                assert_eq!(first_name.several(&later, start), several, "{later:?}");
            }
            first_name.names = 3;
            assert!(first_name.several(&later, at(0)), "{later:?}");
        }
    }

    /// QA 32: they are too where there are more names than links, or two
    /// birth times, but not where only the mode or owner differ.
    #[test]
    fn files_told_apart_by_their_links_and_birth() {
        let born = |secs: Option<i64>| {
            let mut node = hard_link(&[1]);
            if let Some(born) = secs.and_then(|secs| Timestamp::from_second(secs).ok()) {
                let attrs = &mut node.meta.generic_attributes;
                attrs.set_timestamp(UNIX_BIRTHTIME, born);
            }
            node
        };
        for (first, later, several) in [
            (Some(1000), Some(1001), true),
            (Some(1000), Some(1000), false),
            (Some(1000), None, false),
            (None, Some(1000), false),
        ] {
            let first_name = FirstName::new("a".as_ref(), &born(first));
            assert_eq!(first_name.several(&born(later), None), several);
        }

        let mut node = hard_link(&[2]);
        (node.meta.mode, node.meta.uid) = (Some(0o600), Some(5));
        let mut first = FirstName::new("a".as_ref(), &hard_link(&[1]));
        first.names = 2;
        assert!(!first.several(&node, None));
        first.names = 3;
        assert!(first.several(&node, None));
    }

    /// QA 32: a name is of the first file with its numbers unless another
    /// with its contents was found. A name whose contents weren't backed up
    /// is always of the first.
    #[test]
    fn linked_file_goes_by_contents_where_there_are_several() {
        let node = hard_link(&[1, 2]);
        let first = hardlink_key(&node).unwrap();
        let mut unread = hard_link(&[]);
        assert_ne!(content_hash(&unread), 0);
        unread.content = None;
        assert_eq!(content_hash(&unread), content_hash(&hard_link(&[])));
        osattrs::keep_unread("f".as_ref(), &mut unread);
        assert_eq!(content_hash(&unread), 0);

        let mut files = BTreeMap::from([(first, FirstName::new("a".as_ref(), &node))]);
        let others = [&[1, 3][..], &[2, 1], &[1], &[]].map(hard_link);
        for other in &others {
            assert_ne!(content_hash(other), content_hash(&node));
            assert_eq!(linked_file(&files, other), Some(first));
        }
        for other in &others {
            let key = HardlinkKey {
                other: content_hash(other),
                ..first
            };
            _ = files.insert(key, FirstName::new("b".as_ref(), other));
            assert_eq!(linked_file(&files, other), Some(key));
        }
        assert_eq!(files.len(), 1 + others.len());
        assert_eq!(linked_file(&files, &node), Some(first));
        assert_eq!(linked_file(&files, &unread), Some(first));

        let mut one_name = node;
        one_name.meta.links = 1;
        assert_eq!(linked_file(&files, &one_name), None);
    }

    /// ForkAudit1 G6-03: restricting flags that didn't go back on the
    /// other names of a file removed early are reported whether its name
    /// went or not; a name that stays, its flags back, is left to the
    /// metadata pass.
    #[test]
    fn early_removal_reports_a_failed_put_back() {
        let failed = |msg: &str| Err(std::io::Error::other(msg.to_string()));
        let reported = |removed, put_back| {
            let mut said = None;
            report_early_removal(Path::new("d/b"), (removed, put_back), |path, err| {
                said = Some(format!("{}: {err}", path.display()));
            });
            said
        };
        assert_eq!(reported(Ok(()), Ok(())), None);
        assert_eq!(reported(failed("busy"), Ok(())), None);
        assert_eq!(
            reported(Ok(()), failed("EIO")),
            Some("d/b: EIO".to_string())
        );
        // Both failed: this one was dropped.
        assert_eq!(
            reported(failed("busy"), failed("EIO")),
            Some("d/b: EIO".to_string())
        );
    }

    /// ForkAudit1 G6-04: `--delete` removing a name past restricting flags
    /// says so when the flags didn't go back, with the removal's error too
    /// when the name stayed.
    #[test]
    fn removal_and_put_back_errors_both_reported() {
        use std::io::{Error, ErrorKind};

        let busy = || Err(Error::new(ErrorKind::ResourceBusy, "busy"));
        let eio = || Err(Error::other("EIO"));
        assert!(removed_and_put_back(Ok(()), Ok(())).is_ok());
        let err = removed_and_put_back(busy(), Ok(())).unwrap_err();
        assert_eq!(
            (err.kind(), err.to_string()),
            (ErrorKind::ResourceBusy, "busy".to_string())
        );
        let err = removed_and_put_back(Ok(()), eio()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "removed, but restricting flags not put back on its other names: EIO"
        );
        // Both failed: the put-back's error was dropped.
        let err = removed_and_put_back(busy(), eio()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ResourceBusy);
        assert_eq!(
            err.to_string(),
            "busy; its restricting flags not set back: EIO"
        );
    }

    /// BackOtter: once `put_back_xfs_options` ran (an interrupt, about to
    /// exit), a restore makes no entry: it waits for the exit, so that
    /// nothing inherits the options put back. In a child of this test
    /// binary, as it holds every restore in the process for good.
    #[test]
    fn no_entry_after_put_back() {
        const CHILD: &str = "BKO_TEST_PUT_BACK_CHILD";
        let name = format!(
            "{}::no_entry_after_put_back",
            module_path!().split_once("::").unwrap().1
        );
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--test-threads=1"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{name} in a child: {status}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let dest = LocalDestination::new(dir.path().to_str().unwrap(), false, false).unwrap();
        dest.create_dir("before").unwrap();
        assert!(dir.path().join("before").is_dir());
        put_back_xfs_options();
        // A second call (none should come) returns.
        put_back_xfs_options();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        _ = std::thread::spawn(move || {
            _ = dest.set_length("after", 1, false);
            _ = tx.send(());
        });
        // The plan's own creation of a file that takes a flag before its
        // data (btrfs's no-copy-on-write), on the main thread.
        let early = dir.path().join("early");
        let mut nocow = Node::default();
        nocow.meta.generic_attributes.set_u64(
            crate::backend::node::generic_attributes::LINUX_INODE_FLAGS,
            0x0080_0000,
        );
        let path = early.clone();
        _ = std::thread::spawn(move || {
            _ = osattrs::prepare_file(&path, &nocow);
            _ = tx2.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(500))
                .is_err(),
            "a file was made after the put-back"
        );
        assert!(!dir.path().join("after").exists());
        assert!(!early.exists());
    }

    /// BackOtter (RustAudit1 XR1-02): what a removal past `PATH_MAX` can't
    /// remove is named by its own path, not by the short one it was reached
    /// through (in `$TMPDIR/.bko-longpath-PID-N`, gone at exit), which
    /// rustic-bko 0.11.4+backotter.20's `remove_held` named.
    #[cfg(target_os = "linux")]
    #[test]
    fn removal_past_path_max_names_the_long_path() {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;

        if nix::unistd::geteuid().is_root() {
            eprintln!("root removes it anyway");
            return;
        }
        let top = tempfile::tempdir().unwrap();
        let mut deep = top.path().to_path_buf();
        for i in 0..110 {
            deep.push(format!("d{i:03}{}", "x".repeat(36)));
            fs::create_dir(walkdir::short_path(&deep)).unwrap();
        }
        let held = deep.join("held");
        fs::create_dir(walkdir::short_path(&held)).unwrap();
        fs::write(walkdir::short_path(&held.join("f")), b"x").unwrap();
        fs::set_permissions(walkdir::short_path(&held), Permissions::from_mode(0o555)).unwrap();
        assert!(held.as_os_str().len() > 4096);
        let mut replaced = Replaced::default();
        let (removed, put_back) = remove_held(&deep, false, &mut replaced, |path, replaced| {
            remove_tree(path, replaced)
        });
        fs::set_permissions(walkdir::short_path(&held), Permissions::from_mode(0o755)).unwrap();
        assert!(put_back.is_ok());
        let msg = removed.unwrap_err().to_string();
        assert!(msg.contains(&*held.join("f").to_string_lossy()), "{msg}");
        assert!(!msg.contains(".bko-longpath"), "{msg}");
    }

    /// In the child process, the directory its parent made for it, whose
    /// `extra/tmp` is its `$TMPDIR`. In the parent, `None`, after it ran the
    /// test `name` of this module again, alone in such a child process, and
    /// checked that it ran and passed: a process decides where its links
    /// are once, and other tests of this binary shorten paths too.
    #[cfg(target_os = "linux")]
    fn in_child_with_tmpdir(name: &str) -> Option<PathBuf> {
        const BASE: &str = "BKO_PREPARE_TEST_BASE";

        if let Some(base) = std::env::var_os(BASE) {
            return Some(PathBuf::from(base));
        }
        let base = tempfile::tempdir().unwrap();
        let base_path = std::fs::canonicalize(base.path()).unwrap();
        let tmp = base_path.join("extra/tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let child_test = format!("commands::restore::prepare::tests::{name}");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &child_test, "--nocapture", "--test-threads=1"])
            .env(BASE, &base_path)
            .env("TMPDIR", &tmp)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{text}");
        assert!(text.contains("test result: ok. 1 passed"), "{text}");
        None
    }

    /// The names in `dir`, in the order a walk of it gives them.
    #[cfg(target_os = "linux")]
    fn listed(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// The entries of `dir`, sorted: each one's name, inode and change
    /// time, which an entry removed and made again hasn't kept.
    #[cfg(target_os = "linux")]
    fn entries_of(dir: &Path) -> Vec<(String, u64, i64, i64)> {
        use std::os::unix::fs::MetadataExt;

        let mut entries: Vec<_> = listed(dir)
            .into_iter()
            .map(|name| {
                let m = std::fs::symlink_metadata(dir.join(&name)).unwrap();
                (name, m.ino(), m.ctime(), m.ctime_nsec())
            })
            .collect();
        entries.sort();
        entries
    }

    /// BackOtter (ForkAudit1 G7-01): `--delete`'s removal of a directory
    /// that holds `$TMPDIR` leaves this process's links' directory there
    /// with every link in it, removes every other entry of `$TMPDIR`,
    /// wherever the directory's listing has it, before the links' directory
    /// or after, and counts what it removed and what stayed (`$TMPDIR` and
    /// the directory above it, not empty). The first fix (8ff6881) put
    /// walkdir's `filter_entry` on the walk, contents first: the links went
    /// (the links' directory alone stayed, empty), and what the listing of
    /// `$TMPDIR` had after the links' directory stayed, uncounted. The same
    /// for `$TMPDIR` as a snapshot's directory under another name
    /// (`Aliases`), whose links' directory was removed links first, as one
    /// more of its entries.
    #[cfg(target_os = "linux")]
    #[test]
    fn removal_leaves_the_links_directory_and_its_links() {
        use std::fs;

        let Some(base) = in_child_with_tmpdir("removal_leaves_the_links_directory_and_its_links")
        else {
            return;
        };
        let extra = base.join("extra");
        let tmp = extra.join("tmp");
        assert_eq!(std::env::temp_dir(), tmp);
        // What `make` makes in $TMPDIR: four files and a directory with a
        // file in it, six entries to remove.
        let fill = |made: &str| {
            for i in 0..4 {
                fs::write(tmp.join(format!("{made}-{i}")), b"x").unwrap();
            }
            fs::create_dir(tmp.join(format!("{made}-dir"))).unwrap();
            fs::write(tmp.join(format!("{made}-dir/f")), b"x").unwrap();
        };
        // Entries older than the links' directory, the links (to prefixes
        // of a path of 6 KB, which needn't be there), and newer ones.
        fill("old");
        let mut deep = base.join("deep");
        for i in 0..30 {
            deep.push(format!("d{i:02}{}", "x".repeat(197)));
        }
        assert!(walkdir::try_short_path(&deep).unwrap().as_os_str().len() < 4096);
        fill("new");
        let name = listed(&tmp)
            .into_iter()
            .find(|n| n.starts_with(".bko-longpath-"))
            .unwrap();
        let links = tmp.join(&name);
        assert!(walkdir::is_short_path_dir(&links));
        // Entries on both sides of it in the listing, whatever order the
        // file system lists in (by age, one way or the other, as tmpfs and
        // a small XFS directory do; ext4 by a hash of the name).
        let mut more = 0;
        let sides = |names: &[String]| {
            let at = names.iter().position(|n| *n == name).unwrap();
            (at, names.len() - 1 - at)
        };
        while matches!(sides(&listed(&tmp)), (0, _) | (_, 0)) {
            assert!(more < 256, "{:?}", listed(&tmp));
            fs::write(tmp.join(format!("more-{more}")), b"x").unwrap();
            more += 1;
        }
        let before = entries_of(&links);
        assert!(!before.is_empty());
        // A link made again in the same tick of the clock would keep its
        // change time.
        std::thread::sleep(std::time::Duration::from_millis(20));

        // Twelve entries and those of `more` go; $TMPDIR and the directory
        // above it stay, not empty.
        let err = remove_tree(&extra, &Replaced::default()).unwrap_err();
        let msg = err.to_string();
        assert_eq!(entries_of(&links), before, "{msg}");
        assert_eq!(listed(&tmp), std::slice::from_ref(&name), "{msg}");
        assert_eq!(err.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{msg}");
        let start = format!("2 entries not removed, the first {}: ", tmp.display());
        assert!(msg.starts_with(&start), "{msg}");
        assert!(msg.ends_with(&format!("; {} removed", 12 + more)), "{msg}");

        // The links' directory itself: an error, and nothing goes.
        let err = remove_tree(&links, &Replaced::default()).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("1 entries not removed, the first "),
            "{err}"
        );
        assert!(err.to_string().ends_with("; 0 removed"), "{err}");
        assert_eq!(entries_of(&links), before);

        // $TMPDIR as a snapshot's directory found under another name: what
        // is in it goes, but for the links' directory, which is no error.
        fill("alias");
        let mut aliases = Aliases::default();
        aliases.add(&tmp);
        let (mut dirs, replaced) = (DirChanges::default(), Replaced::default());
        remove_unexpected(&tmp, true, &aliases, &mut dirs, &replaced).unwrap();
        assert_eq!(entries_of(&links), before);
        assert_eq!(listed(&tmp), [name]);
    }
}
