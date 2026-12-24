//! BackOtter: what a restore keeps of the destination while it plans and
//! prepares it (`collect_and_prepare`), and how it removes what is in its
//! way: the directories it hasn't changed yet and the XFS options it took
//! off them, the hard-linked files it replaced a name of, the snapshot's
//! entries found under another name, and the removals past restricting
//! flags. Which file has which place there is in `places`.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError, RwLock, RwLockReadGuard},
};

use log::{debug, error, info, trace, warn};
use walkdir::{DirEntry, WalkDir};

use super::{
    AddFileResult, FileDirStats, FileMatch, HardlinkKey, RestoreOptions, RestorePlan, RestoreStats,
    exact,
    places::{Contents, Place, Places, Source, There},
};
use crate::{
    backend::{
        local_destination::LocalDestination,
        node::{Node, NodeType, generic_attributes::XfsOptions},
        osattrs::{self, Inode},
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
/// snapshot's ([`Self::kept`]), or when it is mounted at one of them, where
/// nothing can take its place, and has none outside the destination, and
/// otherwise gets a name of its own, once the walk has seen them all. As in
/// BackOtter's restic (`linkGroup`), but for what is mounted.
#[derive(Debug, Default)]
struct LinkGroup {
    /// The first names on each volume of the destination ([`Places`]) that
    /// are such a file.
    firsts: Vec<FirstName>,
    /// The snapshot's other names for it.
    others: Vec<PathBuf>,
}

/// BackOtter: a first name of a [`LinkGroup`]: in the snapshot, its node, and
/// what its place in the destination is made of ([`Place::of_first`]). Every
/// hard-linked file of the snapshot can have one, until the walk is done.
#[derive(Debug)]
struct FirstName {
    path: PathBuf,
    node: Node,
    source: Source,
    entry: Option<u64>,
}

/// BackOtter: puts `item` in `list`, one of many that mostly have a single
/// one: the first makes room for itself alone, not for four.
fn push_one<T>(list: &mut Vec<T>, item: T) {
    if list.is_empty() {
        list.reserve_exact(1);
    }
    list.push(item);
}

impl LinkGroup {
    /// Whether the names the destination has for the file, on the volume of
    /// `first`, are exactly the snapshot's, as one file: `file`, there, has
    /// a link for each name of the snapshot's that it is, and no more (none
    /// outside the destination), and every other name on the volume is that
    /// file. Then nothing of the restore can reach a name the snapshot
    /// hasn't got: its contents, if they differ, are written into it, as
    /// into one file of its own.
    fn kept(
        &self,
        first: &FirstName,
        file: Inode,
        places: &Places,
        dest: &LocalDestination,
    ) -> bool {
        let volume = places.volumes.of(&first.path);
        let firsts = (self.firsts.iter()).filter(|name| !std::ptr::eq(*name, first));
        let firsts = firsts.map(|name| (&name.path, name.entry));
        let others = self.others.iter().map(|path| (path, None));
        let mut names = 1;
        for (path, entry) in firsts.chain(others) {
            let there = dest.path(path).ok();
            let there = there.and_then(|target| places.there(&target, entry));
            if there.is_some_and(|there| there.key() == file.key()) {
                names += 1;
            } else if places.volumes.of(path) == volume {
                return false;
            }
        }
        file.links == names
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
fn remove_extra(path: &Path, places: &mut Places, replaced: &Replaced) -> std::io::Result<()> {
    places.remove(path, |path| {
        if !file_id(path).is_some_and(|(id, _)| replaced.0.contains(&id)) {
            return std::fs::remove_file(path);
        }
        let held = osattrs::clear_restricting_flags_held(path);
        let removed = std::fs::remove_file(path);
        removed_and_put_back(removed, held.put_back())
    })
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
/// the target's. What is the snapshot's by another path
/// ([`Places::may_go`]) stays too. Nothing there is no error: it went as
/// such a target of another type. Past what fails: the error is the first.
///
/// # Errors
///
/// * If some of it couldn't be removed.
fn remove_unexpected(
    path: &Path,
    is_dir: bool,
    aliases: &Aliases,
    places: &mut Places,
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
        if !places.may_go(path) {
            debug!(
                "{} left: the snapshot has it by another path",
                path.display()
            );
            return Ok(());
        }
        // Only a directory an entry goes from changes: one left as it is
        // keeps its flags and change time (DirChanges).
        dirs.change_parent(path);
        return if is_dir {
            remove_tree(path, places, replaced)
        } else {
            remove_extra(path, places, replaced)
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
            remove_unexpected(&child, child_dir, aliases, places, dirs, replaced).map_err(|err| {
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
/// removed nor counted (ForkAudit1 G7-01). What is the snapshot's by another
/// path ([`Places::may_go`]: a bind mount leads there) stays too, not
/// counted.
///
/// # Errors
///
/// * If some of it couldn't be removed.
fn remove_tree(dir: &Path, places: &mut Places, replaced: &Replaced) -> std::io::Result<()> {
    let (mut removed, mut failed) = (0_u64, 0_u64);
    let mut first = None;
    for entry in WalkDir::new(dir).follow_links(false).contents_first(true) {
        let own = entry.as_ref().is_ok_and(in_links_dir);
        if own && entry.as_ref().is_ok_and(|entry| entry.depth() > 0) {
            continue;
        }
        if (entry.as_ref()).is_ok_and(|entry| !places.may_go(entry.path())) {
            continue;
        }
        let result = match &entry {
            Err(err) => Err(std::io::Error::other(err.to_string())),
            Ok(_) if own => Err(std::io::Error::other(
                "this process's links to paths past PATH_MAX are in it",
            )),
            Ok(entry) if entry.file_type().is_dir() => {
                places.remove(entry.path(), |path| std::fs::remove_dir(path))
            }
            Ok(entry) => remove_extra(entry.path(), places, replaced),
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
    /// The files the restore leaves as they are, by their paths in the
    /// snapshot: whose hard link couldn't be broken, or whose place is
    /// another file's.
    left_alone: BTreeSet<PathBuf>,
    /// Those of them that had a warning alone ([`Self::place`]).
    as_read: BTreeSet<PathBuf>,
    /// The later names of hard-linked files that are linked to the first by
    /// another path to their place.
    linked_elsewhere: BTreeSet<PathBuf>,
    /// Which file of the snapshot has which place in the destination.
    pub(super) places: Places,
    /// The files whose contents weren't backed up, with whether the walk
    /// saw them there ([`Self::waits`]). `None` once it is their turn.
    pub(super) unread: Option<Vec<(PathBuf, Node, bool)>>,
    /// Those that can't be written by their path, but by another
    /// ([`Volumes::is_read_only`](super::places::Volumes::is_read_only)).
    /// `None` once it is their turn, after those.
    pub(super) read_only: Option<Vec<(PathBuf, Node, bool)>>,
    /// Those that, under `--exact`, another file is mounted on. `None` once
    /// it is their turn, the last.
    pub(super) mounted: Option<Vec<(PathBuf, Node, bool)>>,
    /// Those files ([`Inode::key`]) that have a name which the restore
    /// mustn't reach ([`Places::with_names_outside`]).
    outside: BTreeSet<u64>,
    /// The failures restic counts as errors (`RestoreStats::errors`).
    errors: u64,
    /// The names left out with an error ([`Self::place`]).
    left_out: usize,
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
    /// The hard-linked files that have the first name of another volume
    /// ([`Self::joins`]).
    joined: BTreeSet<HardlinkKey>,
    /// Under `--exact`, the hard-linked files whose first name is a file
    /// with other names, decided once the walk has seen all their names
    /// ([`LinkGroup`]), by what they have in common in the snapshot, on any
    /// volume (0).
    groups: BTreeMap<HardlinkKey, LinkGroup>,
    /// Under `--delete`, the later names of hard-linked files in the way of
    /// the link the metadata pass makes, with other names themselves
    /// ([`Self::finish`]).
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
        // What can't be listed can have something in it: a directory that may
        // only be entered. And a file is something.
        let filled = std::fs::read_dir(dest_path).map_or_else(
            |err| err.kind() != std::io::ErrorKind::NotFound,
            |mut dir| dir.next().is_some(),
        );
        let may_alias = filled;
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
            left_alone: BTreeSet::new(),
            as_read: BTreeSet::new(),
            linked_elsewhere: BTreeSet::new(),
            places: Places::new(dest_path, filled || dest.clones(), opts, dry_run),
            unread: Some(Vec::new()),
            read_only: Some(Vec::new()),
            mounted: opts.exact.then(Vec::new),
            outside: BTreeSet::new(),
            errors: 0,
            left_out: 0,
            files: FileDirStats::default(),
            may_alias,
            canonical_dest,
            aliases: Aliases::default(),
            joined: BTreeSet::new(),
            groups: BTreeMap::new(),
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

    /// [`remove_held`] for `target`, whose directory changes with it. With
    /// `--dry-run` neither does, and no flags come off.
    fn remove_held(
        &mut self,
        target: &Path,
        sets_flags: bool,
        remove: impl FnOnce(&Path, &mut Places, &mut Replaced) -> std::io::Result<()>,
    ) -> (std::io::Result<()>, std::io::Result<()>) {
        self.dirs.change_parent(target);
        let (sets_flags, places) = (sets_flags && !self.dry_run, &mut self.places);
        remove_held(target, sets_flags, &mut self.replaced, |path, replaced| {
            remove(path, places, replaced)
        })
    }

    /// What has a node's name but another type, and any special file, is
    /// removed first, with or without `--delete`, as BackOtter's restic
    /// does: a directory is restored as a directory, not through a symlink
    /// to wherever that points, and a file or special file is made anew.
    /// Without `--delete` a directory only goes if it is empty. It loses
    /// the restricting flags that would refuse that first, where its node
    /// says what they are (`sets`), and a file with other names gets them
    /// back once this name is gone ([`remove_held`]). What is there may be
    /// the snapshot's by another path ([`Places::may_go`]): that stays, an
    /// error. Whether the old one is gone.
    fn remove_in_the_way(&mut self, path: &Path, is_dir: bool, sets: bool) -> bool {
        if !self.places.may_go(path) {
            error!(
                "error removing {}: the snapshot has it by another path",
                path.display()
            );
            self.count();
            return false;
        }
        let delete = self.opts.delete;
        // BackOtter: nothing below a directory loses its flags: what
        // refuses removal stays, as with --delete.
        let remove =
            |path: &Path, places: &mut Places, replaced: &mut Replaced| match (is_dir, delete) {
                (false, _) => places.remove(path, |path| std::fs::remove_file(path)),
                (true, true) => remove_tree(path, places, replaced),
                (true, false) => places.remove(path, |path| std::fs::remove_dir(path)),
            };
        let (removed, put_back) = self.remove_held(path, sets, remove);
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
        // With --dry-run, the restore would have replaced it by another path
        // by now, with the snapshot's directory there.
        if node.is_dir() && !self.places.is_left(entry.path()) {
            return (next_entry(walker), true);
        }
        let is_dir = entry.file_type().is_dir();
        let removed = self.remove_in_the_way(entry.path(), is_dir, sets);
        if removed && self.dry_run {
            info!("would have replaced {}", entry.path().display());
        }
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
        // With --dry-run, the restore may have removed it by another path by
        // now, or made it.
        let mut exists = exists && self.places.is_left(target);
        if self.dry_run && !exists && node.is_dir() && self.places.has_dir(target) {
            return true;
        }
        if self.may_alias && !exists && matches!(node.node_type, NodeType::Dir | NodeType::File) {
            let below = self.aliases.below_alias(target);
            if let Ok(meta) = std::fs::symlink_metadata(walkdir::short_path(target))
                && self.places.is_left(target)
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

    /// Whether the regular file `node`, at `path` in the snapshot and
    /// `target` in the destination, which the walk saw there or not
    /// (`seen`), has its turn once the walk has seen every name: one whose
    /// contents weren't backed up never takes a place from a name that has
    /// some, and is linked to one that is its own. Nor does one that can't be
    /// written by its path take it from one that leads there by another.
    pub(super) fn waits(&mut self, path: &Path, node: &Node, seen: bool) -> bool {
        self.places.contents.add(node);
        let unread = self.unread.as_mut();
        let unread = unread.filter(|_| osattrs::unread_size(node).is_some());
        let read_only = self.read_only.as_mut();
        let read_only = read_only.filter(|_| self.places.volumes.is_read_only(path));
        let Some(waiting) = unread.or(read_only) else {
            return false;
        };
        waiting.push((path.to_path_buf(), node.clone(), seen));
        true
    }

    /// The place of the name `path` of the regular file `node`, `target` in
    /// the destination, which the walk saw there or not (`seen`), or found
    /// there (`exists`). `None` if it isn't to be restored, or not now.
    ///
    /// Under `--exact`, what is mounted at a name may be a file of the
    /// snapshot's, which keeps its inode or not ([`Self::break_links`]): no
    /// link leads from it, so it takes what that leaves it, once that is
    /// known.
    ///
    /// Another name, read with other contents, may have that place. This one
    /// is left out then: an error, or a warning where the snapshot says that
    /// they had one place at backup too (a bind mount), and that what is
    /// there was written to, or replaced, while the backup ran; or that they
    /// were one file of one size and time, cut into other blobs for one path
    /// (a new one, after `--set-chunk-size`).
    pub(super) fn place(
        &mut self,
        path: &Path,
        node: &Node,
        target: &Path,
        seen: bool,
        exists: bool,
    ) -> Option<Place> {
        let place = self.places.of(path, node, target, seen, exists);
        if place.mounted.is_some()
            && let Some(mounted) = &mut self.mounted
        {
            mounted.push((path.to_path_buf(), node.clone(), seen));
            return None;
        }
        // What is mounted alone, at this name, is known by now.
        if self.waits(path, node, seen) {
            return None;
        }
        let Some(other) = place.others() else {
            return Some(place);
        };
        let was_one = match place.there {
            There::Mounted(_) => place.source.was(other),
            _ => self.places.was_one(target),
        };
        let why = if was_one && (place.source.late || other.late) {
            Some("changed while it was backed up")
        } else {
            (place.source.is_as(other)).then_some("cut into other blobs, unchanged")
        };
        if let Some(why) = why {
            warn!(
                "restore {}: {why}: left as it was read by another path",
                path.display()
            );
            _ = self.as_read.insert(path.to_path_buf());
        } else {
            error!(
                "restore {}: left out: its place is another file's of the snapshot, with other contents",
                path.display()
            );
            self.count();
            self.left_out += 1;
        }
        self.leave(path, place);
        None
    }

    /// The name `path`, whose place is `place`, is left as it is there: the
    /// rest of the restore, and `--delete` by another path, keep off it.
    fn leave(&mut self, path: &Path, place: Place) {
        self.places.leave(place);
        _ = self.left_alone.insert(path.to_path_buf());
    }

    /// Whether the names of the hard-linked file `key` are to be linked to
    /// the one whose place is `place`: it is the file's first name on
    /// another volume, by another path, so that they are one file on both.
    /// One such name, as the others there are linked to that first already.
    pub(super) fn joins(&mut self, key: HardlinkKey, place: Place) -> bool {
        place.has_first() && self.joined.insert(key)
    }

    /// `target`, whose place is `place`, is `path` in the snapshot, a later
    /// name of the hard-linked file `node` (`key`), which the metadata pass
    /// links to its first name, unless another name has that place. A name
    /// of a [`LinkGroup`]'s is in the way of its link too, when the group
    /// gets a file of its own, as in BackOtter's restic (`linkedInTheWay`).
    pub(super) fn later_link_name(
        &mut self,
        key: HardlinkKey,
        path: &Path,
        node: &Node,
        target: PathBuf,
        place: Place,
    ) {
        if matches!(place.there, There::Same(_)) {
            self.places.leave(place);
            _ = self.linked_elsewhere.insert(path.to_path_buf());
            return;
        }
        self.places.hold_link(path, place);
        if let Some(group) = self.groups.get_mut(&HardlinkKey { volume: 0, ..key }) {
            push_one(&mut group.others, path.to_path_buf());
        }
        if self.opts.delete
            && !self.dry_run
            && place.exists
            && osattrs::node_sets_flags(node, self.known_bko())
            && file_id(&target).is_some_and(|(_, linked)| linked)
        {
            self.in_the_way.push((target, key));
        }
    }

    /// Plans the regular file `node`, at `path` in the snapshot and
    /// `target` in the destination, whose place is `place`: a first name,
    /// or a file without other names in the snapshot. Its contents come
    /// with another name of what is there where that has the same. Where
    /// that has others, and is only linked there (by an earlier restore, or
    /// since), this name is removed, and restored as a file of its own.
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
    /// that is known once the walk has seen them all
    /// ([`Self::break_links`]). One that is mounted there keeps its place,
    /// as nothing can take it: it is left as it is, an error, where it has a
    /// name that nothing may reach ([`Self::outside`]).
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
        mut place: Place,
    ) -> RusticResult<()> {
        if place.is_right() {
            // --exact gives what is only linked there a file of its own
            // below. And on an overlay two files can have one key: so the
            // contents are compared by this name too, and written if need be.
            let own = matches!(place.there, There::Mounted(_) | There::Same(_));
            if own || !(self.opts.exact || self.places.volumes.is_on_overlay(place.now)) {
                // Where the link isn't made, the metadata pass has to know
                // whether what is there is right already. A name on a
                // read-only mount may come before the link, and nothing can
                // be set on it by this path.
                if place.gets_link()
                    && !self.dry_run
                    && !self.places.volumes.is_read_only(path)
                    && !plan.is_there(self.dest, node, path, repo, self.opts)?
                {
                    _ = self.linked_elsewhere.insert(path.to_path_buf());
                }
                self.places.hold(target, place);
                return Ok(());
            }
        } else if let There::Linked(_) = place.there {
            if !self.break_shared(path, node, target, place, false) {
                return Ok(());
            }
            place.now = None;
        }
        if let Some(size) = osattrs::unread_size(node) {
            place.source.contents = Contents::unread(node);
            warn!(
                "{}: contents were not backed up (av_quarantined at backup, {size} bytes)",
                target.display()
            );
            if std::fs::symlink_metadata(walkdir::short_path(target)).is_ok_and(|m| m.is_file())
                && self.places.is_there(target, &place)
            {
                let sets = osattrs::node_sets_flags(node, self.known_bko());
                let (removed, put_back) = self.remove_held(target, sets, |target, places, _| {
                    places.remove(target, |target| std::fs::remove_file(target))
                });
                match removed {
                    Ok(()) => place.now = None,
                    Err(err) => {
                        warn!("restore {}: {err}", path.display());
                        self.count();
                    }
                }
                if let Err(err) = put_back {
                    self.put_back_failed(target, &err);
                }
            }
        }
        let others = match place.mounted {
            Some(file) => self.outside.contains(&file),
            None => place.is_shared(),
        };
        if self.opts.exact && others {
            if let Some(key) = super::hardlink_key(node, &self.places.contents, 0)
                && self.mounted.is_some()
            {
                let first = FirstName {
                    path: path.to_path_buf(),
                    node: node.clone(),
                    source: place.source,
                    entry: place.entry,
                };
                push_one(&mut self.groups.entry(key).or_default().firsts, first);
                self.places.hold(target, place);
                return Ok(());
            }
            if !self.break_shared(path, node, target, place, true) {
                return Ok(());
            }
        }
        self.plan_file(plan, repo, path, node, target, place)?;
        self.places.hold(target, place);
        Ok(())
    }

    /// The existing file `target`, which has other names, gets a name of
    /// its own before the restore writes to it or sets its metadata, so
    /// that nothing reaches them: under `--exact` with a clone of what it
    /// has, if it can (`exact::break_link`), else (not `clone`) with nothing
    /// yet, the name removed. Its restricting flags come off first, where
    /// its node says what they are, for the rename or removal, and go back
    /// on the file it was, which its other names still are, through a
    /// descriptor held open ([`remove_held`]). One whose link can't be
    /// broken is an error, and is left exactly as it is (`left_alone`): no
    /// contents, no holes filled, no metadata, nor any of the snapshot's
    /// other names for it linked to it. True if it was broken.
    fn break_shared(
        &mut self,
        path: &Path,
        node: &Node,
        target: &Path,
        place: Place,
        clone: bool,
    ) -> bool {
        let (sets, dry_run) = (
            osattrs::node_sets_flags(node, self.known_bko()),
            self.dry_run,
        );
        let (broken, put_back) = self.remove_held(target, sets, |target, places, _| {
            if !clone {
                return places.remove(target, |target| std::fs::remove_file(target));
            }
            if dry_run {
                return places.would_remove(target, true);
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
                self.leave(path, place);
                false
            }
        }
    }

    /// Plans the contents of the file `node` at `target`, whose place is
    /// `place`: what is there, of its size, is matched blob by blob, and
    /// what differs is written, or cloned whole from a file restored
    /// elsewhere (`--clone-from`). A file there loses the restricting flags
    /// that would refuse its being rewritten (immutable, append-only), where
    /// its node says what they are, only as the restore changes it: before
    /// it is written, cloned over, or its holes filled; one whose contents
    /// are right keeps them, and its inode its change time. The late flags
    /// pass sets the node's.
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
        place: Place,
    ) -> RusticResult<()> {
        let (opts, dry_run, exists) = (self.opts, self.dry_run, place.exists);
        let sets = osattrs::node_sets_flags(node, self.known_bko());
        // BackOtter: whether the file goes into a new, empty file,
        // which can be restored sparse (write_sparse): nothing is
        // there now, seen by the walk of the destination or not (a
        // file below a symlinked directory), or left there by
        // a hard link broken, or a file in the way removed.
        let fresh = if dry_run {
            !self.places.is_there(target, &place)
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
        // collect blobs needed for restoring
        let matched = match plan.match_file(
            (!fresh).then_some(self.dest),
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
            // BackOtter: an overlay gives a file with other names in a lower
            // layer an inode of its own once it is opened for writing, and
            // they keep the old one: before the plan comes to them.
            if !fresh && Inode::at(target).is_some_and(|there| there.links > 1) {
                _ = self.dest.open_for_write(path);
            }
            if self.cloned(plan, path, node, target, place) {
                return Ok(());
            }
        }
        match plan.push_file(matched, place.source.contents, sparse) {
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
    /// Whether the file `node` at `target`, whose place is `place`, was
    /// cloned, and so counted (to modify if it was there, else to restore).
    fn cloned(
        &mut self,
        plan: &mut RestorePlan,
        path: &Path,
        node: &Node,
        target: &Path,
        place: Place,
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
                if place.exists {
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

    /// Under `--exact`, each hard-linked file whose names in the
    /// destination, all seen now, are exactly the snapshot's keeps its
    /// inode; any other gets a name of its own, to be linked to in the
    /// metadata pass. One that is mounted at a name that waits
    /// ([`Self::waits`]), and was at backup, keeps it too, unless it has a
    /// name that nothing may reach: neither the snapshot's nor one that
    /// `--delete` removes (`extra`: what it does, as the walk found it).
    ///
    /// # Errors
    ///
    /// * If a file could not be matched against what is there.
    pub(super) fn break_links<S: IndexedFull>(
        &mut self,
        plan: &mut RestorePlan,
        repo: &Repository<S>,
        extra: &[(PathBuf, bool)],
    ) -> RusticResult<()> {
        let (mut targets, mut mounted) = (Vec::new(), BTreeSet::new());
        for (path, node, _) in self.mounted.iter().flatten() {
            if let Ok(target) = self.dest.path(path)
                && let Some(there) = self.places.there(&target, None)
            {
                targets.push(target);
                _ = mounted.insert((there.key(), node.meta.inode));
            }
        }
        self.outside = self.places.with_names_outside(&targets, extra);
        mounted.retain(|(there, _)| !self.outside.contains(there));
        for group in std::mem::take(&mut self.groups).into_values() {
            let mut kept = BTreeSet::new();
            for first in &group.firsts {
                let (path, node) = (&first.path, &first.node);
                let target = &*self.target_of(path)?;
                let file = self.places.there(target, first.entry);
                let place = Place::of_first(first.source, first.entry, file);
                let there = file.map(|file| file.key());
                let stays = there.is_some_and(|key| mounted.contains(&(key, node.meta.inode)));
                let is_kept = |file| group.kept(first, file, &self.places, self.dest);
                if stays || file.is_some_and(is_kept) {
                    // Planned already, by its first name on another volume.
                    if !kept.insert(there) {
                        continue;
                    }
                } else {
                    // This name gets another file, or stays as it is: what is
                    // there gets no contents by it.
                    if !kept.contains(&there) {
                        self.places.release(there);
                    }
                    if !self.break_shared(path, node, target, place, true) {
                        continue;
                    }
                }
                self.plan_file(plan, repo, path, node, target, place)?;
                self.places.hold(target, place);
            }
        }
        Ok(())
    }

    /// What waits until every file is planned.
    ///
    /// What the metadata pass links over that has other names goes now, so
    /// that `--delete` knows them ([`Replaced`]). What can't be removed is
    /// left for the metadata pass, which tries again and reports it. So is
    /// one that is no other file's of the snapshot, but counted now: if the
    /// first name can't be restored, it stays, and may be the last to have
    /// the contents.
    ///
    /// `--delete` (`extra`: what it removes, as the walk found it), past
    /// what it can't remove, each an error: a name of a file the restore
    /// replaced another name of loses its restricting flags first, held,
    /// which the file's other names get back (`remove_extra`). What is a
    /// snapshot target under another name stays, and only what is
    /// unexpected below it goes ([`Aliases`]); what is gone already
    /// (replaced as such a target) is no error.
    pub(super) fn finish(&mut self, plan: &RestorePlan, extra: Vec<(PathBuf, bool)>) {
        for (target, key) in std::mem::take(&mut self.in_the_way) {
            let Some(canonical) = plan.hardlink_candidates.get(&key) else {
                continue;
            };
            if self.left_alone.contains(canonical)
                || self
                    .dest
                    .path(canonical)
                    .is_ok_and(|c| exact::same_file(&c, &target))
            {
                continue;
            }
            if !self.places.holds(&target) {
                self.replaced.0.extend(file_id(&target).map(|(id, _)| id));
                continue;
            }
            let removal = self.remove_held(&target, true, |target, places, _| {
                places.remove(target, |target| std::fs::remove_file(target))
            });
            report_early_removal(&target, removal, |path, err| {
                self.put_back_failed(path, err);
            });
        }

        for (path, is_dir) in extra {
            if let Err(err) = remove_unexpected(
                &path,
                is_dir,
                &self.aliases,
                &mut self.places,
                &mut self.dirs,
                &self.replaced,
            ) {
                error!("error removing {}: {err}", path.display());
                self.count();
            }
        }
    }

    /// Hands `plan` what the rest of the restore goes on with (the
    /// directories not changed yet and the XFS options taken off, the files
    /// left alone, and which file has each inode there), and `stats` the
    /// errors counted and the files planned.
    pub(super) fn into_plan(mut self, plan: &mut RestorePlan, stats: &mut RestoreStats) {
        plan.left_alone = self.left_alone;
        plan.as_read = self.as_read;
        plan.linked_elsewhere = self.linked_elsewhere;
        plan.left = std::mem::take(&mut self.places.left);
        plan.left_out = self.left_out;
        plan.held = self.places.take_held();
        plan.contents = self.places.contents;
        plan.volumes = self.places.volumes;
        plan.link_over = self.places.link_over;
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

    /// QA 32: under `--exact` each hard-linked file of the snapshot has a
    /// [`LinkGroup`] until the walk is done: with room for what is in it, and
    /// little of a first name but its path and node.
    #[test]
    fn link_groups_take_what_they_need() {
        let mut names = Vec::new();
        push_one(&mut names, PathBuf::from("name"));
        assert_eq!(names.capacity(), 1);
        let rest = size_of::<FirstName>() - size_of::<(PathBuf, Node)>();
        assert!(rest <= 48, "{rest}");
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
            _ = dest.open_for_write("after");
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
            remove_tree(path, &mut Places::default(), replaced)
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
        let (mut places, replaced) = (Places::default(), Replaced::default());
        let err = remove_tree(&extra, &mut places, &replaced).unwrap_err();
        let msg = err.to_string();
        assert_eq!(entries_of(&links), before, "{msg}");
        assert_eq!(listed(&tmp), std::slice::from_ref(&name), "{msg}");
        assert_eq!(err.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{msg}");
        let start = format!("2 entries not removed, the first {}: ", tmp.display());
        assert!(msg.starts_with(&start), "{msg}");
        assert!(msg.ends_with(&format!("; {} removed", 12 + more)), "{msg}");

        // The links' directory itself: an error, and nothing goes.
        let err = remove_tree(&links, &mut places, &replaced).unwrap_err();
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
        let mut dirs = DirChanges::default();
        remove_unexpected(&tmp, true, &aliases, &mut places, &mut dirs, &replaced).unwrap();
        assert_eq!(entries_of(&links), before);
        assert_eq!(listed(&tmp), [name]);
    }
}
