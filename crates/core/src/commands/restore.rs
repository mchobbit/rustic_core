//! `restore` subcommand

use derive_setters::Setters;
use jiff::Timestamp;
use log::{debug, error, info, trace, warn};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use std::{
    cell::Cell,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use itertools::Itertools;
use rayon::ThreadPoolBuilder;
use walkdir::{DirEntry, WalkDir};

use crate::{
    backend::{
        decrypt::DecryptReadBackend,
        local_destination::{self, LocalDestination},
        node::{ExtendedAttribute, Node, NodeType, generic_attributes::XfsOptions},
        osattrs::{self, Inode, NotRoot},
    },
    blob::{BlobLocation, BlobLocations, DataId},
    crypto::hasher,
    error::{ErrorKind, RusticError, RusticResult},
    progress::Progress,
    repofile::{SnapshotFile, packfile::PackId},
    repository::{IndexedFull, IndexedTree, Open, Repository},
};

mod exact;
pub use exact::CloneSources;
// BackOtter: one handle per file while it has blobs to come.
mod files_writer;
// BackOtter: our own parts of the restore, in files of ours: whether the
// destination is fresh, the bytes held at once, the reads of packs that
// fail, which file has which place in the destination, and what the plan
// keeps of the destination and removes from it.
mod budget;
mod fresh;
mod pack_reads;
mod places;
mod prepare;
use files_writer::{PlannedFile, lock};
pub use fresh::restore_target_is_fresh;
use places::{Contents, Held, Volumes};
pub(crate) use prepare::making_entries;
pub use prepare::put_back_xfs_options;
use prepare::{DirChanges, Prepare, Replaced, remove_held};
#[cfg(test)]
pub(crate) mod test_log;

pub(crate) mod constants {
    /// The maximum number of reader threads to use for restoring.
    pub(crate) const MAX_READER_THREADS_NUM: usize = 20;
    /// BackOtter: the reader threads per CPU, up to [`MAX_READER_THREADS_NUM`]:
    /// a small machine gets fewer packs read and written at once.
    pub(crate) const READER_THREADS_PER_CPU: usize = 4;
    /// BackOtter: the most bytes of pack data a restore holds at once, read
    /// and decrypted, until every write of it is done. Without it the 20
    /// readers each held a whole coalesced read (up to 40 MiB) and its
    /// decrypted blobs while their writes queued, and rustic-bko grew to
    /// ~1.7 GB and was killed in the OpenBSD rescue image, which has 3 GiB
    /// and no swap.
    pub(crate) const MAX_RESTORE_BYTES_IN_FLIGHT: u64 = 256 * 1024 * 1024;
    /// BackOtter: how often a pack's part is read before each of its blobs is
    /// read alone (a backend error that outlasts the backend's own retries, a
    /// bad sector); once when as many parts in a row have failed.
    pub(crate) const PACK_READ_TRIES: u32 = 3;
    /// BackOtter: the wait before the second read of a pack's part; it
    /// doubles before each further one.
    pub(crate) const PACK_READ_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);
    /// BackOtter: how long the restore waits for a backend that doesn't answer
    /// (a server that restarts, a network that is down).
    pub(crate) const READ_PATIENCE: std::time::Duration = std::time::Duration::from_mins(5);
    /// BackOtter: how long nothing can be read from a backend that answers
    /// before each part left is tried once only (a server whose disk has
    /// failed), if [`PACK_READ_TRIES`] parts in a row failed. The blobs of
    /// the first two of them are read on until [`HOPELESS_PARTS`] did.
    pub(crate) const READ_HOPE: std::time::Duration = std::time::Duration::from_mins(15);
    /// BackOtter: see [`READ_HOPE`].
    pub(crate) const HOPELESS_PARTS: u32 = 20;
}

type Filenames = Vec<PathBuf>;
// BackOtter: each blob with its id, which its contents are checked against
// before they are written (restore_contents).
type RestoreInfo = BTreeMap<(PackId, BlobLocation, DataId), SmallVec<[FileLocation; 1]>>;

#[allow(clippy::struct_excessive_bools)]
#[cfg_attr(feature = "clap", derive(clap::Parser))]
#[derive(Debug, Copy, Clone, Default, Setters)]
#[setters(into)]
#[non_exhaustive]
/// Options for the `restore` command
pub struct RestoreOptions {
    /// Remove all files/dirs in destination which are not contained in snapshot.
    ///
    /// # Warning
    ///
    /// * Use with care, maybe first try this with `--dry-run`?
    #[cfg_attr(feature = "clap", clap(long))]
    pub delete: bool,

    /// Use numeric ids instead of user/group when restoring uid/gui
    #[cfg_attr(feature = "clap", clap(long))]
    pub numeric_id: bool,

    // BackOtter: names are the default, as in stock rustic; --by-name (and
    // --ownership-by-name, restic's name for it) says so explicitly.
    /// Look the owners up by user/group name, falling back to the saved uid/gid (the default)
    #[cfg_attr(
        feature = "clap",
        clap(
            long,
            visible_alias = "ownership-by-name",
            conflicts_with = "numeric_id"
        )
    )]
    pub by_name: bool,

    /// Don't restore ownership (user/group)
    #[cfg_attr(
        feature = "clap",
        clap(long, conflicts_with = "numeric_id", conflicts_with = "by_name")
    )]
    pub no_ownership: bool,

    /// Always read and verify existing files (don't trust correct modification time and file size)
    #[cfg_attr(feature = "clap", clap(long))]
    pub verify_existing: bool,

    // BackOtter: for bko-holt's btrfs snapshots, each a snapshot of a tree
    // restored before (commands/restore/exact.rs).
    /// Make the destination exactly the snapshot, writing only what differs: implies --delete and --verify-existing; a file with other names gets a name of its own first; an entry whose metadata already matches is left untouched
    #[cfg_attr(feature = "clap", clap(long))]
    pub exact: bool,

    // BackOtter: new files that had holes ("unix.sparse") are restored
    // sparse anyway, see write_sparse.
    /// Restore sparse files: by-content makes holes for zero runs in every new file [default: only in new files that had holes]
    #[cfg_attr(feature = "clap", clap(long))]
    pub sparse: Option<SparseRestore>,

    // BackOtter: not an option, but what the snapshot says: the caller sets
    // it from the snapshot it restores ([`SnapshotOrigin::of`]).
    /// What wrote the snapshot restored, which says what a node's missing attributes mean
    #[cfg_attr(feature = "clap", clap(skip))]
    pub origin: SnapshotOrigin,

    // BackOtter: nor is this ([`RestoreOptions::for_snapshot`] sets both).
    /// When the backup of the snapshot restored began, if known: a file changed since may have been written to while it ran
    #[cfg_attr(feature = "clap", clap(skip))]
    pub backup_start: Option<Timestamp>,
}

/// BackOtter: what wrote the snapshot a restore restores, by its
/// `program_version`, which says what a node's missing attributes mean.
///
/// BackOtter's restic and rustic (`+backotter` in the version) record
/// everything they can, so a missing attribute means zero or none at backup
/// time: no file flags, no project ID, no holes worth keeping. In any other
/// snapshot a missing attribute means unknown, and the restore leaves the
/// destination as it is, as stock rustic does. Stock restic leaves a mode
/// of 0 out (Go's `omitempty`), so a regular file of a Unix file system
/// without a mode had mode 0 there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnapshotOrigin {
    /// Stock rustic, or not known: missing attributes are unknown
    #[default]
    Other,
    /// Stock restic: a missing mode is 0, other missing attributes unknown
    Restic,
    /// BackOtter's restic or rustic: missing attributes are zero or none
    BackOtter,
    /// An older BackOtter's: the same, but a missing illumos ACL is unknown
    OlderBackOtter,
}

/// The last versions of BackOtter's restic and rustic whose backups left out
/// illumos ACLs that aren't the mode's (QA 33), without a warning: as a
/// snapshot's `program_version` has them, rustic's own, not this crate's.
/// BackOtter's restic has the same (`lastLeavingACLsOut`). Should a later
/// version come out without that fix, it belongs here in its place.
const LAST_LEAVING_ACLS_OUT: [(&str, [u32; 4]); 2] =
    [("restic", [0, 20, 0, 4]), ("rustic", [0, 12, 0, 10])];

/// Whether BackOtter's `program_version` is later than that program's in
/// [`LAST_LEAVING_ACLS_OUT`], by its numbers (0, 12, 0 and 10 of `rustic
/// v0.12.0+backotter.10`). Not if it isn't made of numbers.
fn records_every_acl(program_version: &str) -> bool {
    let Some((program, version)) = program_version.split_once(' ') else {
        return false;
    };
    let numbers: Option<Vec<u32>> = version
        .trim_start_matches('v')
        .replace("+backotter", "")
        .split('.')
        .map(|n| n.parse().ok())
        .collect();
    LAST_LEAVING_ACLS_OUT.iter().any(|(name, last)| {
        *name == program && numbers.as_deref().is_some_and(|n| n > last.as_slice())
    })
}

impl RestoreOptions {
    /// BackOtter: the options as the restore applies them: `exact` implies
    /// `delete` and `verify_existing`.
    #[must_use]
    pub const fn resolved(mut self) -> Self {
        if self.exact {
            self.delete = true;
            self.verify_existing = true;
        }
        self
    }

    /// BackOtter: the options to restore the snapshot `snap` with, which
    /// says what wrote it (`origin`) and when its backup began
    /// (`backup_start`). A snapshot merged from others says when it was
    /// merged, and one whose backup ended before it began had its clock set
    /// back meanwhile: unknown. A summary without a start reads as now, but
    /// the snapshot has its own time from when its backup began.
    #[must_use]
    pub fn for_snapshot(self, snap: &SnapshotFile) -> Self {
        let start = snap.summary.as_ref().and_then(|summary| {
            let merged = summary.command.split(' ').any(|word| word == "merge");
            (!merged && summary.backup_start <= summary.backup_end)
                .then(|| (&summary.backup_start).min(&snap.time).timestamp())
        });
        self.origin(SnapshotOrigin::of(snap)).backup_start(start)
    }
}

impl SnapshotOrigin {
    /// The origin of a snapshot written by the program `program_version`
    /// (`restic 0.18.1`, `rustic 0.11.4+backotter.3`). None (empty) is
    /// restic's before 0.16, which wrote none: stock rustic always writes
    /// `rustic VERSION`.
    #[must_use]
    pub fn from_program_version(program_version: &str) -> Self {
        if program_version.contains("+backotter") {
            if records_every_acl(program_version) {
                Self::BackOtter
            } else {
                Self::OlderBackOtter
            }
        } else if program_version.is_empty() || program_version.starts_with("restic ") {
            // restic before 0.16 wrote no program version; rustic always has.
            Self::Restic
        } else {
            Self::Other
        }
    }

    /// The origin of the snapshot `snap`.
    #[must_use]
    pub fn of(snap: &SnapshotFile) -> Self {
        Self::from_program_version(&snap.program_version)
    }

    /// Whether a missing attribute means zero or none at backup time:
    /// a snapshot of BackOtter's restic or rustic.
    #[must_use]
    pub const fn known_bko(self) -> bool {
        matches!(self, Self::BackOtter | Self::OlderBackOtter)
    }

    /// Whether a node may lack an illumos ACL that its file had and that
    /// BackOtter records now: in any snapshot but one of a version that did.
    #[must_use]
    pub const fn may_lack_acls(self) -> bool {
        !matches!(self, Self::BackOtter)
    }

    /// Whether a regular file read from a Unix file system without a mode
    /// had mode 0: restic (any) leaves a mode of 0 out, and so did
    /// BackOtter's rustic before it wrote `"mode":0`.
    #[must_use]
    pub const fn omits_zero_mode(self) -> bool {
        matches!(self, Self::Restic | Self::BackOtter | Self::OlderBackOtter)
    }
}

/// Which files to restore sparse (BackOtter: new files that had holes are,
/// anyway)
#[derive(Serialize, Default, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
pub enum SparseRestore {
    /// Only new files that had holes
    #[default]
    No,
    /// Every new file: its zero runs as holes
    ByContent,
}

#[derive(Default, Debug, Clone, Copy)]
#[non_exhaustive]
/// Statistics for files or directories
pub struct FileDirStats {
    /// Number of files or directories to restore
    pub restore: u64,
    /// Number of files or directories which are unchanged (determined by date, but not verified)
    pub unchanged: u64,
    /// Number of files or directories which are verified and unchanged
    pub verified: u64,
    /// Number of files or directories which are modified
    pub modify: u64,
    /// Number of additional entries
    pub additional: u64,
}

#[derive(Default, Debug, Clone, Copy)]
#[non_exhaustive]
/// Restore statistics
pub struct RestoreStats {
    /// file statistics
    pub files: FileDirStats,
    /// directory statistics
    pub dirs: FileDirStats,
    /// BackOtter: failures while collecting and preparing (walking the
    /// destination for `--delete`, removing what `--delete` or a node of
    /// another type wants gone, flags that go on before entries or
    /// contents), warned about each, which BackOtter's restic counts as
    /// errors (exit 1)
    pub errors: u64,
}

#[derive(Default, Debug, Clone, Copy)]
#[non_exhaustive]
/// BackOtter: what restoring a plan couldn't do and only warned about.
///
/// Metadata not set for a reason other than the target not supporting it,
/// and special files not made. BackOtter's restic counts each as an error
/// (exit 1).
pub struct RestoreOutcome {
    /// Number of such failures
    pub errors: u64,
}

/// BackOtter: the failures of setting metadata that the restore warns about
/// and BackOtter's restic counts as errors (exit 1), by the same rules
/// (`osattrs::restore_error_counts`, `LocalDestination::error_counts`).
#[derive(Debug)]
struct RestoreTally {
    /// How many.
    errors: u64,
    /// Whether the restore runs as root.
    root: bool,
}

impl RestoreTally {
    fn new() -> Self {
        Self {
            errors: 0,
            root: osattrs::is_root(),
        }
    }

    /// Warns about `err` restoring the metadata of `path`
    /// (`osattrs::warn_restore`), and counts it if restic would;
    /// `not_root` says whether the step is one restic's restore not
    /// running as root doesn't count a permission refused for.
    fn io(&mut self, path: &Path, err: &std::io::Error, not_root: NotRoot) {
        osattrs::warn_restore(path, err);
        self.count(err, not_root);
    }

    /// Counts `err`, warned about already, if restic would.
    fn count(&mut self, err: &std::io::Error, not_root: NotRoot) {
        if osattrs::restore_error_counts(err, not_root, self.root) {
            self.errors += 1;
        }
    }

    /// Counts `err`, from the destination and warned about already, if
    /// restic would.
    fn dest(&mut self, err: &local_destination::LocalDestinationErrorKind) {
        if LocalDestination::error_counts(err, self.root) {
            self.errors += 1;
        }
    }

    /// Counts a failure restic always counts (a special file not made).
    const fn always(&mut self) {
        self.errors += 1;
    }
}

/// BackOtter: what the names of a hard-linked file have in common in a
/// snapshot: the device and inode numbers, as in stock rustic, and the
/// contents they were read with. By the numbers alone, a file that had the
/// inode after another was removed (a package replaced while the backup
/// ran), or that has the numbers of its counterpart in a bcachefs snapshot,
/// came back as a link to that other, its own contents lost (QA 32). Names
/// read with other contents may still be one file, written to between the
/// reads, or its blobs cut otherwise for a name (`--set-chunk-size`):
/// nothing that a node says is sure to tell, and taken for two files each
/// has the contents it was read with, and loses the link alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct HardlinkKey {
    device_id: u64,
    inode: u64,
    /// BackOtter: [`Contents`].
    contents: u64,
    /// BackOtter: the volume of the destination that the name is on
    /// ([`Volumes`]).
    volume: u64,
}

/// BackOtter: what the metadata pass has to know of the files' contents,
/// once they are written.
#[derive(Debug, Default)]
struct Written {
    /// The files whose contents couldn't be restored, by their paths in the
    /// snapshot.
    failed: BTreeSet<PathBuf>,
    /// The inodes ([`Inode::key`]) those have, for their other names; none
    /// for one that isn't there, as it was never opened: its data couldn't
    /// be had.
    failed_inodes: BTreeSet<u64>,
    /// The files the restore leaves exactly as they are: the plan's
    /// ([`RestorePlan`]), and those whose place the writer found to be
    /// another file's.
    left_alone: BTreeSet<PathBuf>,
    /// The blobs of the latter, as far as they could be read, for their other
    /// names ([`restore_name`]).
    refused: BTreeMap<PathBuf, RestoreInfo>,
    /// The plan's ([`RestorePlan`]).
    as_read: BTreeSet<PathBuf>,
    /// Which contents each inode of the destination has.
    held: Held,
    /// The plan's ([`RestorePlan`]).
    left: BTreeSet<u64>,
    linked_elsewhere: BTreeSet<PathBuf>,
    contents: Contents,
    volumes: Volumes,
    apart: Vec<(PathBuf, PathBuf)>,
    link_over: BTreeSet<u64>,
}

impl Written {
    /// What the name `path` of the file `node` has in common with the names
    /// it is linked to, if the file has other names.
    fn hardlink_key(&self, path: &Path, node: &Node) -> Option<HardlinkKey> {
        hardlink_key(node, &self.contents, self.volumes.of(path))
    }
}

/// Restore the repository to the given destination.
///
/// # Type Parameters
///
/// * `P` - The progress bar type
/// * `S` - The type of the indexed tree
///
/// # Arguments
///
/// * `file_infos` - The restore information
/// * `repo` - The repository to restore
/// * `opts` - The restore options
/// * `node_streamer` - The node streamer to use
/// * `dest` - The destination to restore to
///
/// # Errors
///
/// * If the restore failed.
///
/// # Returns
///
/// BackOtter: what it couldn't do and only warned about ([`RestoreOutcome`]).
pub(crate) fn restore_repository<S: IndexedTree>(
    mut file_infos: RestorePlan,
    repo: &Repository<S>,
    opts: RestoreOptions,
    node_streamer: impl Iterator<Item = RusticResult<(PathBuf, Node)>>,
    dest: &LocalDestination,
) -> RusticResult<RestoreOutcome> {
    repo.warm_up_wait(file_infos.to_packs().into_iter())?;
    let p = repo.progress_bytes("restoring file contents...");
    p.set_length(file_infos.restore_size);
    let mut written = restore_contents(
        repo,
        dest,
        &file_infos.names,
        file_infos.file_lengths,
        &file_infos.files,
        file_infos.held,
        &file_infos.volumes,
        file_infos.r,
        &p,
    )?;
    p.finish();
    written.left_alone.extend(file_infos.left_alone);
    written.as_read = file_infos.as_read;
    written.left = file_infos.left;
    written.linked_elsewhere = file_infos.linked_elsewhere;
    written.contents = file_infos.contents;
    written.volumes = file_infos.volumes;
    written.apart = file_infos.apart;
    written.link_over = file_infos.link_over;

    let p = repo.progress_spinner("setting metadata...");
    let errors = restore_metadata(
        repo,
        without_sockets(node_streamer),
        &mut file_infos.hardlink_candidates,
        &written,
        file_infos.dirs,
        opts,
        dest,
    )?;
    p.finish();

    // BackOtter (QA 32): a hard link may be lost there. Once for them all: a
    // bcachefs snapshot can have thousands.
    if let Some((count, first)) = numbers_of_another(&file_infos.hardlink_candidates) {
        warn!(
            "restored as files of their own, not hard links, as another name with their inode number has other contents: {count} (the first: {})",
            first.display()
        );
    }

    // BackOtter: files whose contents couldn't be written fail the restore,
    // as in BackOtter's restic (exit 1), once everything else is restored;
    // so do those that the plan left out (QA 32).
    let failed = written.failed.len() + file_infos.left_out;
    if failed > 0 {
        return Err(RusticError::new(
            ErrorKind::InputOutput,
            "The contents of `{count}` files could not be restored; see the errors above.",
        )
        .attach_context("count", failed.to_string()));
    }

    Ok(RestoreOutcome { errors })
}

/// Collect restore information, scan existing files, create needed dirs and remove superfluous files
///
/// # Type Parameters
///
/// * `P` - The progress bar type.
/// * `S` - The type of the indexed tree.
///
/// # Arguments
///
/// * `repo` - The repository to restore.
/// * `node_streamer` - The node streamer to use.
/// * `dest` - The destination to restore to.
/// * `dry_run` - If true, don't actually restore anything, but only print out what would be done.
///
/// # Errors
///
/// * If a directory could not be created.
/// * If the restore information could not be collected.
#[allow(clippy::too_many_lines)]
pub(crate) fn collect_and_prepare<S: IndexedFull>(
    repo: &Repository<S>,
    opts: RestoreOptions,
    node_streamer: impl Iterator<Item = RusticResult<(PathBuf, Node)>>,
    dest: &LocalDestination,
    dry_run: bool,
) -> RusticResult<RestorePlan> {
    let mut node_streamer = without_sockets(node_streamer);
    let p = repo.progress_spinner("collecting file information...");
    let dest_path = dest.path("").map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to resolve destination base path.",
            err,
        )
    })?;

    let mut stats = RestoreStats::default();
    let mut restore_infos = RestorePlan::default();
    let mut additional_existing = false;
    // BackOtter: what the plan keeps of our own, and does to the destination
    // that stock rustic doesn't, is in restore/prepare.rs (Prepare), which
    // the closures and the loop below call. What --delete removes is removed
    // once the walk is done, so that every file the restore replaces a name
    // of is known by then (Replaced), whatever order the names come in. The
    // walk's errors that count are counted here: a Cell, as next_entry is
    // used by the loop and by process_existing.
    let mut prep = Prepare::new(opts, dest, &dest_path, dry_run);
    let mut extra = Vec::new();
    let walk_errors = Cell::new(0_u64);

    let next_entry = |walker: &mut walkdir::IntoIter| -> Option<DirEntry> {
        walker
            .inspect(|r| {
                if let Err(err) = r {
                    error!("Error during collection of files: {err:?}");
                    if prepare::walk_error_counts(err, opts.delete) {
                        walk_errors.set(walk_errors.get() + 1);
                    }
                }
            })
            .find_map(Result::ok)
    };

    let mut process_existing =
        |walker: &mut walkdir::IntoIter, entry: &DirEntry| -> RusticResult<Option<DirEntry>> {
            if entry.depth() == 0 {
                // don't process the root dir which should be existing
                return Ok(next_entry(walker));
            }

            // BackOtter: this process's own links' directory (paths past
            // PATH_MAX), there when $TMPDIR is in the destination, is no
            // entry of it: not counted, and never removed (--delete removed
            // it, and the files past PATH_MAX were then written inside
            // $TMPDIR and lost: ForkAudit1 G7-01).
            if entry.file_type().is_dir() && walkdir::is_short_path_dir(entry.path()) {
                walker.skip_current_dir();
                return Ok(next_entry(walker));
            }

            debug!("additional {}", entry.path().display());
            let is_dir = entry.file_type().is_dir();
            if is_dir {
                stats.dirs.additional += 1;
            } else {
                stats.files.additional += 1;
            }
            match (opts.delete, dry_run, is_dir) {
                (true, true, true) => {
                    info!(
                        "would have removed the additional dir: {}",
                        entry.path().display()
                    );
                }
                (true, true, false) => {
                    info!(
                        "would have removed the additional file: {}",
                        entry.path().display()
                    );
                }
                (true, false, _) => {}
                (false, _, _) => {
                    additional_existing = true;
                }
            }
            if opts.delete {
                extra.push((entry.path().to_path_buf(), is_dir));
            }

            // don't descend into extra dirs
            if is_dir {
                walker.skip_current_dir();
            }
            Ok(next_entry(walker))
        };

    let mut process_node = |restore_infos: &mut RestorePlan,
                            prep: &mut Prepare<'_>,
                            path: &PathBuf,
                            node: &Node,
                            exists: bool|
     -> RusticResult<_> {
        // BackOtter: the node's path in the destination, checked, and
        // whether it is there under another name (a case-insensitive
        // directory).
        let target = prep.target_of(path)?;
        let seen = exists;
        let exists = prep.found_under_another_name(&target, node, seen);
        match node.node_type {
            NodeType::Dir => {
                if exists {
                    stats.dirs.modify += 1;
                    trace!("existing dir {}", path.display());
                    prep.existing_dir(path, node, &target);
                } else {
                    stats.dirs.restore += 1;
                    debug!("to restore: {}", path.display());
                    if !dry_run {
                        prep.dirs.change_parent(&target);
                        dest.create_dir(path)
                            .map_err(|err| {
                                RusticError::with_source(
                                    ErrorKind::InputOutput,
                                    "Failed to create the directory `{path}`. Please check the path and try again.",
                                    err
                                )
                                .attach_context("path", path.display().to_string())
                            })?;
                        prep.created_dir(path, node, &target);
                    }
                }
                prep.places.dir(path, node, &target);
            }
            NodeType::File => {
                // BackOtter: some have their turn after the walk, and one
                // whose place is another file's isn't restored.
                if prep.waits(path, node, seen) {
                    return Ok(());
                }
                let Some(place) = prep.place(path, node, &target, seen, exists) else {
                    return Ok(());
                };
                let volume = prep.places.volumes.of(path);
                if let Some(key) = hardlink_key(node, &prep.places.contents, volume) {
                    let candidates = &mut restore_infos.hardlink_candidates;
                    // BackOtter: its first name on another volume, which
                    // no link leads from to this one.
                    let on = |volume| HardlinkKey { volume, ..key };
                    let others = candidates.range(on(0)..=on(u64::MAX));
                    let apart = others.map(|(_, first)| first).min();
                    let apart = apart.map(|first| (path.clone(), first.clone()));
                    match candidates.entry(key) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            trace!("Adding hardlink candidate {}", path.display());
                            _ = entry.insert(path.clone());
                            _ = prep.joins(key, place);
                            restore_infos.apart.extend(apart);
                        }
                        // this is a hardlink to an existing candidate, will be processed later while setting metadata
                        std::collections::btree_map::Entry::Occupied(mut first) => {
                            if prep.joins(key, place) {
                                _ = first.insert(path.clone());
                            } else {
                                prep.later_link_name(key, path, node, target, place);
                            }
                            return Ok(());
                        }
                    }
                }
                // collect blobs needed for restoring
                // BackOtter: upstream's match on what add_file found, with
                // its counts, is Prepare::plan_file.
                prep.plan_node_file(restore_infos, repo, path, node, &target, place)?;
            }
            _ => {} // nothing to do for symlink, device, etc.
        }
        Ok(())
    };

    let mut walker = WalkDir::new(&dest_path)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();

    let mut next_dst = next_entry(&mut walker);

    let mut next_node = node_streamer.next().transpose()?;

    loop {
        match (&next_dst, &next_node) {
            (None, None) => break,

            (Some(destination), None) => {
                next_dst = process_existing(&mut walker, destination)?;
            }
            (Some(destination), Some((path, node))) => {
                let target_path = dest.path(path).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Invalid path in snapshot for restore destination: `{path}`.",
                        err,
                    )
                    .attach_context("path", path.display().to_string())
                })?;
                match destination.path().cmp(&target_path) {
                    Ordering::Less => {
                        next_dst = process_existing(&mut walker, destination)?;
                    }
                    Ordering::Equal => {
                        // process existing node
                        // BackOtter: a special file that is already the
                        // same (a symlink to the same target, a device node
                        // with the same numbers, a FIFO) stays: under
                        // --exact so that it stays shared, and always so
                        // that a restore stopped before its metadata pass
                        // (an abort, a power loss) leaves an installed
                        // system its /lib and /bin links. One that differs
                        // is removed here and made in the metadata pass.
                        let kept_special =
                            node.is_special() && exact::same_type(destination.path(), node);
                        if (node.is_dir() && !destination.file_type().is_dir())
                            || (node.is_file() && !destination.file_type().is_file())
                            || (node.is_special() && !kept_special)
                        {
                            // if types do not match, first remove the existing file
                            // BackOtter: removed as in the way, with or
                            // without --delete (Prepare::replace_existing).
                            let removed;
                            (next_dst, removed) =
                                prep.replace_existing(&mut walker, destination, node, next_entry);
                            process_node(&mut restore_infos, &mut prep, path, node, !removed)?;
                        } else {
                            next_dst = next_entry(&mut walker);
                            process_node(&mut restore_infos, &mut prep, path, node, true)?;
                        }
                        next_node = node_streamer.next().transpose()?;
                    }
                    Ordering::Greater => {
                        process_node(&mut restore_infos, &mut prep, path, node, false)?;
                        next_node = node_streamer.next().transpose()?;
                    }
                }
            }
            (None, Some((path, node))) => {
                process_node(&mut restore_infos, &mut prep, path, node, false)?;
                next_node = node_streamer.next().transpose()?;
            }
        }
    }

    // BackOtter: what waits until the walk has seen every name: the files
    // whose contents weren't backed up, those that another path can be
    // written by, --exact's hard-linked files and those mounted on another,
    // the later names in the way of their links, and what --delete removes.
    for (path, node, seen) in prep.unread.take().into_iter().flatten() {
        process_node(&mut restore_infos, &mut prep, &path, &node, seen)?;
    }
    for (path, node, seen) in prep.read_only.take().into_iter().flatten() {
        process_node(&mut restore_infos, &mut prep, &path, &node, seen)?;
    }
    prep.break_links(&mut restore_infos, repo, &extra)?;
    for (path, node, seen) in prep.mounted.take().into_iter().flatten() {
        process_node(&mut restore_infos, &mut prep, &path, &node, seen)?;
    }
    prep.finish(&restore_infos, extra);

    if additional_existing {
        warn!("Note: additional entries exist in destination");
    }

    // BackOtter: the errors restic counts (RestoreStats::errors) and the
    // files planned, with what the rest of the restore goes on with.
    stats.errors = walk_errors.get();
    prep.into_plan(&mut restore_infos, &mut stats);
    restore_infos.stats = stats;
    p.finish();

    Ok(restore_infos)
}

/// BackOtter: the nodes to restore, without sockets, which restic doesn't
/// restore either. A backup skips them now; older rustic snapshots have them.
fn without_sockets(
    node_streamer: impl Iterator<Item = RusticResult<(PathBuf, Node)>>,
) -> impl Iterator<Item = RusticResult<(PathBuf, Node)>> {
    node_streamer.filter(|item| {
        let Ok((path, node)) = item else { return true };
        let socket = matches!(node.node_type, NodeType::Socket);
        if socket {
            debug!("{} is a socket, not restored", path.display());
        }
        !socket
    })
}

/// Restore the metadata of the files and directories.
///
/// # Arguments
///
/// * `repo` - The repository to restore
/// * `node_streamer` - The node streamer to use
/// * `opts` - The restore options to use
/// * `dest` - The destination to restore to
///
/// # Errors
///
/// * If the restore failed.
///
/// # Returns
///
/// BackOtter: how many failures it warned about that BackOtter's restic
/// counts as errors (exit 1).
#[allow(clippy::too_many_lines)]
fn restore_metadata<S: Open>(
    repo: &Repository<S>,
    mut node_streamer: impl Iterator<Item = RusticResult<(PathBuf, Node)>>,
    hardlink_candidates: &mut BTreeMap<HardlinkKey, PathBuf>,
    written: &Written,
    dirs: DirChanges,
    opts: RestoreOptions,
    dest: &LocalDestination,
) -> RusticResult<u64> {
    // BackOtter: file flags go on last of all (osattrs), once per file:
    // they belong to the file, not each of its names, and an immutable file
    // (on illumos) refuses having them set again. ZFS's DOS flags (Linux)
    // just before them.
    let mut pass = MetadataPass {
        dirs,
        late: LatePass::default(),
        tally: RestoreTally::new(),
        first_names: hardlink_candidates,
        copies: BTreeMap::new(),
        made: Held::new(),
    };
    let how = compared(opts);
    let known_bko = opts.origin.known_bko();
    let inode_of = |path: &Path| Inode::at(&dest.path(path).ok()?);
    // BackOtter (QA 32): whether the name `path` of the file `node` is left
    // as it is, by this path or another: what is there is nobody's, or
    // another file's. That can only be where the plan or the writer left
    // something, or (QA 32+62) a file couldn't be restored, or a link not
    // made (`not_linked`), and what was at its place stays.
    let is_left = |path: &Path, node: &Node, not_linked: &BTreeSet<u64>| {
        if written.left_alone.is_empty() && written.failed.is_empty() && not_linked.is_empty() {
            return false;
        }
        written.left_alone.contains(path)
            || inode_of(path).is_some_and(|there| {
                let held = written.held.get(&written.volumes.file_key(path, &there));
                written.left.contains(&there.key())
                    || held.is_some_and(|held| !written.contents.may_be(*held, node))
            })
    };
    // BackOtter (QA 32): whether the contents of what is at the name `path`
    // couldn't be restored by another path, or nothing is there. Windows
    // doesn't say either.
    let is_lost = |path: &Path| {
        let failed = |there: Inode| written.failed_inodes.contains(&there.key());
        !written.failed.is_empty() && inode_of(path).map_or(cfg!(unix), failed)
    };
    // BackOtter (QA 32+62): whether the file `path` couldn't be restored and
    // isn't there. What is at its place then came there since, by another
    // name of the snapshot's (a hard link or a symlink, in a case-insensitive
    // directory), and nothing of this file's is set on it or linked to it:
    // through a symlink, a mode would go to a file outside the destination.
    let is_gone = |path: &Path| {
        let own = |there: Inode| written.failed_inodes.contains(&there.key());
        written.failed.contains(path) && !inode_of(path).map_or(cfg!(not(unix)), own)
    };
    // BackOtter (QA 32+62): whether the contents of the file `path` were to
    // come with the link of another name to its place, which wasn't made, and
    // what is there hasn't got them: no file of the snapshot's that was
    // restored with them.
    let has_no_link = |path: &Path, node: &Node, not_linked: &BTreeSet<u64>| {
        let is_right = |there: &Inode| {
            let held = written.held.get(&written.volumes.file_key(path, there));
            held.is_some_and(|held| written.contents.may_be(*held, node))
                && !written.failed_inodes.contains(&there.key())
        };
        written.linked_elsewhere.contains(path)
            && inode_of(path)
                .is_none_or(|there| not_linked.contains(&there.key()) && !is_right(&there))
    };
    // BackOtter: whether the name `path` is one of the file `first` already.
    let is_linked = |path: &Path, first: &Path| {
        matches!((dest.path(first), dest.path(path)),
            (Ok(first), Ok(there)) if exact::same_file(&first, &there))
    };
    // BackOtter (QA 32+62): whether something is at the name `path`, a later
    // one of the file `first`, whose contents couldn't be restored in full. It
    // stays as it is: it may have them, and be all there is that does (what
    // the repository has of them is damaged).
    let outlives = |path: &Path, first: &Path| {
        (written.failed.contains(first) || is_lost(first))
            && !is_linked(path, first)
            && (dest.path(path))
                .is_ok_and(|there| std::fs::symlink_metadata(walkdir::short_path(&there)).is_ok())
    };
    // BackOtter (QA 32): the later names of hard-linked files that are linked
    // by another path to their place, with the first, and the inodes that are
    // at places where no link could be made.
    let (mut elsewhere, mut not_linked) = (Vec::new(), BTreeSet::new());
    let finish = |pass: &mut MetadataPass<'_>, path: &PathBuf, node: &Node| {
        let MetadataPass {
            dirs,
            late,
            tally,
            first_names,
            ..
        } = pass;
        // BackOtter: a directory whose XFS options came off before its
        // entries went in gets those it had back, last, where its node has
        // none, and wherever nothing else is set on it here. It stays in
        // xfs_cleared until the late pass sets them: a restore that stops
        // before puts them back.
        let had_xfs = if node.is_dir() {
            dirs.xfs.had(path)
        } else {
            None
        };
        let only_had_xfs = LateAttrs {
            flags: None,
            dos_flags: None,
            fat_attrs: None,
            xfs_options: had_xfs,
        };
        // BackOtter: under --exact, an entry whose metadata already matches
        // is left untouched, its restricting flags too: setting it again
        // would change its inode (the change time), which a btrfs snapshot
        // then no longer shares. On NetBSD one whose atime alone differs
        // (the restore's own reads moved it) gets it back alone, which
        // leaves its change time.
        let attrs = if opts.exact
            && dest.path(path).is_ok_and(|t| {
                exact::already_matches(&t, node, how) || exact::atime_put_back(&t, node, how)
            }) {
            trace!("metadata already matches: {}", path.display());
            only_had_xfs
        } else {
            // BackOtter: a special file kept by the plan, the same as the
            // node's (Ordering::Equal in collect_and_prepare), isn't made
            // again: it gets its metadata where it is.
            let create =
                !(node.is_special() && dest.path(path).is_ok_and(|t| exact::same_type(&t, node)));
            // BackOtter: a special file made anew is an entry made in its
            // directory (DirChanges); anything else there loses the flags
            // that would refuse its metadata, where its node says what they
            // are. The late flags pass sets the node's.
            if let Ok(target) = dest.path(path) {
                if create && node.is_special() {
                    dirs.change_parent(&target);
                } else if osattrs::node_sets_flags(node, known_bko) {
                    osattrs::clear_restricting_flags(&target);
                }
            }
            // BackOtter: a file whose contents couldn't be restored, by
            // any of its names (a hard link's later names aren't in the
            // plan: their first name is; nor is another path to its place,
            // an error too), gets no times (set_metadata).
            let mut failed = false;
            if !written.failed.is_empty() && node.is_file() {
                let first = (written.hardlink_key(path, node))
                    .and_then(|key| first_names.get(&key))
                    .unwrap_or(path);
                failed = written.failed.contains(path) || written.failed.contains(first);
                if !failed && is_lost(path) {
                    failed = true;
                    if first == path {
                        lost_elsewhere(path, tally);
                    }
                }
            }
            if set_metadata(dest, opts, path, node, create, failed, tally) {
                LateAttrs {
                    flags: osattrs::file_flags(node),
                    dos_flags: osattrs::zfs_dos_flags(node),
                    fat_attrs: osattrs::fat_attrs(node),
                    xfs_options: osattrs::xfs_options(node).or(had_xfs),
                }
            } else {
                only_had_xfs
            }
        };
        if attrs.any()
            && (written.hardlink_key(path, node).is_none()
                || inode_of(path).is_none_or(|there| late.flags_linked.insert(there.key())))
        {
            late.file_flags.push((
                path.clone(),
                node.node_type.clone(),
                attrs,
                osattrs::flags_xattrs(node),
            ));
        }
    };

    let mut dir_stack = Vec::new();
    // BackOtter: a failure to read the snapshot's nodes stops the pass, but
    // not the late flags pass, which puts back what came off (E1).
    let mut stream_err = None;
    loop {
        let (path, node) = match node_streamer.next() {
            None => break,
            Some(Ok(item)) => item,
            Some(Err(err)) => {
                stream_err = Some(err);
                break;
            }
        };
        // BackOtter: a file whose hard link couldn't be broken, or whose
        // place is another file's, is left exactly as it is, and the
        // snapshot's other names for it aren't linked to it: an error each.
        if written.left_alone.contains(&path) {
            if written.as_read.contains(&path) && is_lost(&path) {
                lost_elsewhere(&path, &mut pass.tally);
            }
            continue;
        }
        if is_gone(&path) {
            continue;
        }
        // Create hardlink directly, if this is one.
        if let Some(key) = written.hardlink_key(&path, &node)
            && let Some(canonical) = pass.first_names.get(&key).cloned()
            && canonical != path
        {
            // BackOtter (QA 32): the first name's place may be another
            // file's, as the writer found. All its blobs are known then: the
            // first name after it that can gets them in a file of its own,
            // and is the first for the rest.
            let refused = written.refused.get(&canonical).filter(|refused| {
                refused.values().flatten().count() == node.content.iter().flatten().count()
            });
            let canonical = &*canonical;
            let gone = is_gone(canonical)
                || has_no_link(canonical, &node, &not_linked)
                || outlives(&path, canonical);
            if refused.is_none() && (gone || is_left(canonical, &node, &not_linked)) {
                error!(
                    "restore {}: not linked to {}, which {}",
                    path.display(),
                    canonical.display(),
                    if gone {
                        "couldn't be restored"
                    } else {
                        "was left as it is"
                    }
                );
                pass.tally.always();
                not_linked.extend(inode_of(&path).map(|there| there.key()));
                continue;
            }
            // On a read-only mount only another path can make the link, and
            // may not have come to either name yet.
            if written.linked_elsewhere.contains(&path) || written.volumes.is_read_only(&path) {
                elsewhere.push((path, key));
                continue;
            }
            if let Some(refused) = refused {
                let made =
                    restore_name(repo, dest, opts, &path, &node, refused, written, &mut pass);
                if let Err(err) = made {
                    error!(
                        "restore {}: not linked to {}, whose place is another file's, nor restored on its own: {err}",
                        path.display(),
                        canonical.display()
                    );
                    pass.tally.always();
                    not_linked.extend(inode_of(&path).map(|there| there.key()));
                    continue;
                }
                debug!(
                    "restored {} on its own: another file has the place of {}",
                    path.display(),
                    canonical.display()
                );
                _ = pass.first_names.insert(key, path.clone());
            } else if !is_linked(&path, canonical) {
                // BackOtter: a name already of that file stays.
                debug!(
                    "restoring hardlink {} -> {}",
                    path.display(),
                    canonical.display()
                );
                // BackOtter: one that can't be made is an error of its own,
                // and the restore goes on: the rest gets its metadata, and
                // the late flags pass puts back what came off (E1).
                let linked = link_or_copy(dest, opts, canonical, &path, &node, written, &mut pass);
                if let Err(err) = linked {
                    error!(
                        "restore {}: hard link to {} not made: {err}",
                        path.display(),
                        canonical.display()
                    );
                    pass.tally.always();
                    not_linked.extend(inode_of(&path).map(|there| there.key()));
                    continue;
                }
            }
        } else if node.is_file() && is_left(&path, &node, &not_linked) {
            // BackOtter (QA 32): nor does a name get anything that leads to
            // such a file by another path.
            error!(
                "restore {}: left as it is, its hard link not broken by another path to it",
                path.display()
            );
            pass.tally.always();
            continue;
        } else if node.is_file() && has_no_link(&path, &node, &not_linked) {
            // BackOtter (QA 32+62): what is there is an old file, and gets no
            // times by which the next restore would take it for this one.
            lost_elsewhere(&path, &mut pass.tally);
            continue;
        }

        match node.node_type {
            NodeType::Dir => {
                // set metadata for all non-parent paths in stack
                while let Some((stackpath, _)) = dir_stack.last() {
                    if path.starts_with(stackpath) {
                        break;
                    }
                    let (path, node) = dir_stack.pop().unwrap();
                    finish(&mut pass, &path, &node);
                }
                // push current path to the stack
                dir_stack.push((path, node));
            }
            _ => finish(&mut pass, &path, &node),
        }
    }

    // empty dir stack and set metadata
    for (path, node) in dir_stack.into_iter().rev() {
        finish(&mut pass, &path, &node);
    }

    let MetadataPass {
        mut dirs,
        late,
        mut tally,
        first_names,
        ..
    } = pass;
    for (path, node_type, late_attrs, xattrs) in late.file_flags {
        // set_metadata made it, so its path is in the destination.
        let Ok(target) = dest.path(&path) else {
            continue;
        };
        // BackOtter: these count as errors as root and not (restic's late
        // flags pass), unless the file system doesn't support them.
        if let Some(attrs) = late_attrs.fat_attrs {
            osattrs::restore_fat_attrs(&target, &node_type, attrs)
                .unwrap_or_else(|err| tally.io(&path, &err, NotRoot::Counted));
        }
        if let Some(xfs) = &late_attrs.xfs_options {
            osattrs::restore_xfs_options(&target, &node_type, xfs)
                .unwrap_or_else(|err| tally.io(&path, &err, NotRoot::Counted));
            // BackOtter: a directory's options, cleared before its entries
            // went in or not, are its node's or those it had now.
            if node_type == NodeType::Dir {
                dirs.xfs.take(&path);
            }
        }
        let (flags, dos_flags) = (late_attrs.flags, late_attrs.dos_flags);
        if let Some(dos_flags) = dos_flags {
            osattrs::restore_zfs_dos_flags(&target, &node_type, dos_flags)
                .unwrap_or_else(|err| tally.io(&path, &err, NotRoot::Counted));
        }
        if let Some(flags) = flags {
            osattrs::restore_file_flags(&target, &node_type, flags, &xattrs)
                .unwrap_or_else(|err| tally.io(&path, &err, NotRoot::Counted));
        }
    }
    // BackOtter: the directories cleared whose options the late pass didn't
    // set (the destination, which keeps its own metadata) get back those
    // they had.
    dirs.xfs
        .put_back(|path, err| tally.io(path, err, NotRoot::Counted));
    // BackOtter: how many files had metadata the file system doesn't
    // support, warned about once; the SELinux labels an active SELinux
    // kept (--exact), one error for them all.
    osattrs::report_unsupported();
    if osattrs::report_labels_kept() {
        tally.always();
    }
    if let Some(err) = stream_err {
        return Err(err);
    }
    // BackOtter (QA 32): a name whose link was left to another path to its
    // place, but not made by that, or not possible as that was left as it is.
    for (path, key) in elsewhere {
        if is_linked(&path, &first_names[&key]) {
            continue;
        }
        let there = inode_of(&path).map(|there| there.key());
        if is_lost(&path) {
            lost_elsewhere(&path, &mut tally);
        } else if there
            .is_none_or(|there| not_linked.contains(&there) || written.left.contains(&there))
            || written.volumes.is_read_only(&path)
        {
            error!(
                "restore {}: hard link not made by another path to it",
                path.display()
            );
            tally.always();
        }
    }
    // BackOtter: a hard-linked file with names on two volumes of the
    // destination is two files there, unless it is mounted at both (a bind
    // mount), or they are a bcachefs snapshot's and its origin's, as they
    // may have been at backup.
    for (path, first) in &written.apart {
        let there = inode_of(path).zip(inode_of(first));
        if !there.is_some_and(|(there, first)| there.has_numbers_of(&first))
            && !written.left_alone.contains(path)
        {
            error!(
                "restore {}: not linked to {}, which is on another file system, subvolume or mount",
                path.display(),
                first.display()
            );
            tally.always();
        }
    }

    Ok(tally.errors)
}

/// BackOtter (QA 32): the name `path` leads to a place whose contents couldn't
/// be restored by another path to it: an error by this one too.
fn lost_elsewhere(path: &Path, tally: &mut RestoreTally) {
    error!(
        "restore {}: contents not restored by another path to it",
        path.display()
    );
    tally.always();
}

/// BackOtter: what the metadata pass leaves for the late flags pass: each
/// file's late attributes, once per file (`flags_linked`: the hard-linked
/// files', by [`Inode::key`]).
#[derive(Debug, Default)]
struct LatePass {
    file_flags: Vec<(PathBuf, NodeType, LateAttrs, Vec<ExtendedAttribute>)>,
    flags_linked: BTreeSet<u64>,
}

/// BackOtter: what the metadata pass keeps as it goes: the existing
/// directories the restore hasn't changed yet ([`DirChanges`]), what it
/// leaves for the late flags pass, the failures it counts, the first name of
/// each hard-linked file, the last names of each that have a file of their
/// own, as no link could be made ([`link_or_copy`]), and which contents the
/// inodes have that it made.
#[derive(Debug)]
struct MetadataPass<'a> {
    dirs: DirChanges,
    late: LatePass,
    tally: RestoreTally,
    first_names: &'a mut BTreeMap<HardlinkKey, PathBuf>,
    copies: BTreeMap<HardlinkKey, Vec<PathBuf>>,
    made: Held,
}

/// BackOtter: how many such names of a file another is tried to be linked
/// to: a few, as a file system without hard links refuses each.
const COPIES_TRIED: usize = 8;

/// BackOtter: links the name `path` of the hard-linked file `node` to its
/// first name, `canonical` ([`link_name`]). The system can refuse that, for
/// all that the plan knew ([`Volumes`]): into a directory with another
/// project ID or encryption policy, on a file system without hard links, for
/// one more than it takes. Then the name is linked to one that this did the
/// same for before (one of the last [`COPIES_TRIED`]), or gets the contents
/// that `canonical` has in a file of its own: an error, as the link is lost.
/// What is in the way, where that can't be removed, stays.
///
/// # Errors
///
/// * If the name got no file.
fn link_or_copy(
    dest: &LocalDestination,
    opts: RestoreOptions,
    canonical: &Path,
    path: &Path,
    node: &Node,
    written: &Written,
    pass: &mut MetadataPass<'_>,
) -> std::io::Result<()> {
    let sets = osattrs::node_sets_flags(node, opts.origin.known_bko());
    let Err(refused) = link_name(dest, canonical, path, node, sets, written, pass) else {
        return Ok(());
    };
    let (Ok(target), Some(key)) = (dest.path(path), written.hardlink_key(path, node)) else {
        return Err(refused);
    };
    let target = &*walkdir::short_path(&target);
    if std::fs::symlink_metadata(target).is_ok() || written.failed.contains(canonical) {
        return Err(refused);
    }
    let copies = pass.copies.get(&key).cloned().unwrap_or_default();
    for copy in copies.iter().rev() {
        if link_name(dest, copy, path, node, sets, written, pass).is_ok() {
            return Ok(());
        }
    }
    if let Err(err) = osattrs::prepare_file(target, node) {
        pass.tally.io(path, &err, NotRoot::Counted);
    }
    let sparse = write_sparse(opts.sparse, node, true);
    if let Err(err) = dest.copy_file(canonical, path, sparse) {
        _ = std::fs::remove_file(target);
        return Err(std::io::Error::other(format!(
            "{refused}; nor copied: {err}"
        )));
    }
    error!(
        "restore {}: hard link to {} not made, restored as a file of its own: {refused}",
        path.display(),
        canonical.display()
    );
    pass.tally.always();
    let there = Inode::at(target).map(|there| written.volumes.file_key(path, &there));
    pass.made.extend(there.map(|there| (there, key.contents)));
    let copies = pass.copies.entry(key).or_default();
    if copies.len() == COPIES_TRIED {
        _ = copies.remove(0);
    }
    copies.push(path.to_path_buf());
    Ok(())
}

/// BackOtter (QA 32): restores the contents of the hard-linked file `node`,
/// all its blobs (`refused`), to its name `path`, in a file of its own: its
/// first name's place is another file's, by a name that differs in case (a
/// case-insensitive directory), and its contents came nowhere. What is in the
/// way goes, but where that is another file's place too ([`take_place`]).
///
/// # Errors
///
/// * If the name got no file.
#[allow(clippy::too_many_arguments)]
fn restore_name<S: Open>(
    repo: &Repository<S>,
    dest: &LocalDestination,
    opts: RestoreOptions,
    path: &Path,
    node: &Node,
    refused: &RestoreInfo,
    written: &Written,
    pass: &mut MetadataPass<'_>,
) -> std::io::Result<()> {
    let place = dest.path(path).map_err(std::io::Error::other)?;
    let target = &*walkdir::short_path(&place);
    let make_room = || match std::fs::remove_file(target) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    };
    let sets = osattrs::node_sets_flags(node, opts.origin.known_bko());
    take_place(&place, path, node, sets, written, pass, make_room)?;
    if let Err(err) = osattrs::prepare_file(target, node) {
        pass.tally.io(path, &err, NotRoot::Counted);
    }
    let file = PlannedFile {
        sparse: write_sparse(opts.sparse, node, true),
        contents: written.contents.of(node),
    };
    let length = (refused.iter())
        .map(|((_, blob, _), at)| u64::from(blob.data_length()) * at.len() as u64)
        .sum();
    let restored = restore_contents(
        repo,
        dest,
        &vec![path.to_path_buf()],
        vec![length],
        &[file],
        Held::new(),
        &written.volumes,
        refused.clone(),
        &repo.progress_hidden(),
    )
    .map_err(std::io::Error::other)?;
    if !restored.failed.is_empty() {
        _ = std::fs::remove_file(target);
        return Err(std::io::Error::other("the error is above"));
    }
    pass.made.extend(restored.held);
    Ok(())
}

/// BackOtter: links the name `path` of the hard-linked file `node` to its
/// first name, `canonical`, as the metadata pass does
/// (`LocalDestination::hard_link`): an entry made in its directory
/// ([`DirChanges`]). Where its node says which flags it had, the file loses
/// those that would refuse a link to it (immutable, append-only), which the
/// late flags pass puts back on it, and what is in the way loses those that
/// would refuse its removal, held: its other names get them back once this
/// name is gone ([`remove_held`]).
///
/// What is another file's place stays ([`take_place`]).
///
/// # Errors
///
/// * If the link couldn't be made.
fn link_name(
    dest: &LocalDestination,
    canonical: &Path,
    path: &Path,
    node: &Node,
    sets: bool,
    written: &Written,
    pass: &mut MetadataPass<'_>,
) -> std::io::Result<()> {
    let link = || {
        dest.hard_link(canonical, path)
            .map_err(std::io::Error::other)
    };
    let (Ok(first), Ok(target)) = (dest.path(canonical), dest.path(path)) else {
        return link();
    };
    let late = &mut pass.late;
    if sets {
        osattrs::clear_restricting_flags(&first);
        if osattrs::file_flags(node).is_some()
            && Inode::at(&first).is_none_or(|first| late.flags_linked.insert(first.key()))
        {
            late.file_flags.push((
                canonical.to_path_buf(),
                node.node_type.clone(),
                LateAttrs {
                    flags: osattrs::file_flags(node),
                    dos_flags: None,
                    fat_attrs: None,
                    xfs_options: None,
                },
                osattrs::flags_xattrs(node),
            ));
        }
    }
    take_place(&target, path, node, sets, written, pass, link)
}

/// BackOtter: makes the name `path` of the hard-linked file `node`, `target`
/// in the destination, with `make`, which removes what is in the way:
/// [`link_name`] says what else to do for that. It stays where it is another
/// file of the snapshot's and wasn't there when the plan was made: this
/// restore made it, by `written` or in the metadata pass, under a name that
/// differs in case (a case-insensitive directory), and this name has no place
/// then.
///
/// # Errors
///
/// * If `make` failed, or the place is another file's.
fn take_place(
    target: &Path,
    path: &Path,
    node: &Node,
    sets: bool,
    written: &Written,
    pass: &mut MetadataPass<'_>,
    make: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let there = Inode::at(target).map(|there| written.volumes.file_key(path, &there));
    let is_others = |held: &Held| {
        let there = there.and_then(|there| held.get(&there));
        there.is_some_and(|there| *there != written.contents.of(node))
    };
    if is_others(&pass.made)
        || is_others(&written.held) && !written.link_over.contains(&places::path_key(path))
    {
        return Err(std::io::Error::other(
            "its place is another file's of the snapshot, with other contents",
        ));
    }
    let MetadataPass { dirs, tally, .. } = pass;
    dirs.change_parent(target);
    let in_the_way = std::fs::symlink_metadata(walkdir::short_path(target)).is_ok();
    let mut replaced = Replaced::default();
    let (linked, put_back) = remove_held(target, sets && in_the_way, &mut replaced, |_, _| make());
    if let Err(err) = put_back {
        error!(
            "restore {}: restricting flags not put back on its other names: {err}",
            target.display()
        );
        tally.always();
    }
    linked
}

/// BackOtter: the metadata the restore sets last, once every file has
/// everything else: file flags, and before them ZFS's DOS flags, FAT's
/// attributes and XFS's options (Linux).
#[derive(Debug)]
struct LateAttrs {
    flags: Option<u32>,
    dos_flags: Option<u64>,
    fat_attrs: Option<u32>,
    xfs_options: Option<XfsOptions>,
}

impl LateAttrs {
    /// Whether there is any.
    const fn any(&self) -> bool {
        self.flags.is_some()
            || self.dos_flags.is_some()
            || self.fat_attrs.is_some()
            || self.xfs_options.is_some()
    }
}

/// BackOtter: whether to restore the file `node` sparse: one that had holes
/// (`unix.sparse`), or any with `--sparse by-content`, and only into a new,
/// empty file (`fresh`), which the restore sizes without allocating, and
/// where it leaves the all-zero parts of each blob, block by block of the
/// file system, unwritten (`LocalDestination::write_sparse_at`), as
/// BackOtter's restic does. In a
/// file that existed, a hole would keep its old contents. Any other file is
/// allocated in full (preallocated, where the system can) and written out,
/// zeros and all: a swap file, a preallocated file.
fn write_sparse(sparse: Option<SparseRestore>, node: &Node, fresh: bool) -> bool {
    fresh && (sparse == Some(SparseRestore::ByContent) || osattrs::is_sparse(node))
}

/// BackOtter: whether a regular file `node` that the restore leaves as it is
/// (its contents match) gets its holes filled: only in a snapshot of
/// BackOtter's, where a file without `unix.sparse` had no holes at backup,
/// and not with `--sparse by-content`. In any other snapshot no file is
/// marked, and a file with holes there may have had them at backup too: it
/// stays as it is, as in stock rustic.
fn fills_holes(opts: RestoreOptions, node: &Node) -> bool {
    opts.origin.known_bko()
        && opts.sparse != Some(SparseRestore::ByContent)
        && !osattrs::is_sparse(node)
}

/// BackOtter: how a restore sets owners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ownership {
    /// Not at all (`--no-ownership`).
    None,
    /// The saved uid and gid (`--numeric-id`), as restic does.
    Numeric,
    /// By user and group name, falling back to the saved ids (the default,
    /// as in stock rustic; `--by-name`).
    ByName,
}

/// BackOtter: how `opts` say to set owners: by name unless numeric ids are
/// asked for (`--numeric-id`), as in stock rustic.
const fn ownership(opts: RestoreOptions) -> Ownership {
    match (opts.no_ownership, opts.numeric_id) {
        (true, _) => Ownership::None,
        (false, true) => Ownership::Numeric,
        (false, false) => Ownership::ByName,
    }
}

/// BackOtter: how `--exact` compares an entry with its node under `opts`
/// ([`exact::Compared`]): owners only where the restore sets them, which is
/// as root (as BackOtter's restic); not root, it leaves them as they are.
fn compared(opts: RestoreOptions) -> exact::Compared {
    exact::Compared {
        numeric: ownership(opts) == Ownership::Numeric,
        ownership: ownership(opts) != Ownership::None && osattrs::is_root(),
        origin: opts.origin,
    }
}

/// BackOtter: whether the regular file `node`, which has no mode, had mode
/// 0 (permissions `0000`, as /etc/shadow has): when it was read from a Unix
/// file system (it has an inode number; a file read from stdin or made on
/// Windows has none) and the snapshot leaves a mode of 0 out (restic's, or
/// BackOtter's rustic's before it wrote `"mode":0`). Otherwise its mode is
/// unknown, and the file keeps the one it was created with, as in stock
/// rustic.
const fn mode_zero_if_missing(opts: RestoreOptions, node: &Node) -> bool {
    missing_mode_is_zero(opts.origin, node)
}

/// BackOtter: [`mode_zero_if_missing`] by the snapshot's origin, for
/// `--exact`'s comparison too (`exact::same_mode`).
const fn missing_mode_is_zero(origin: SnapshotOrigin, node: &Node) -> bool {
    matches!(node.node_type, NodeType::File)
        && node.meta.mode.is_none()
        && node.meta.inode != 0
        && origin.omits_zero_mode()
}

/// BackOtter (QA 32): of the hard-linked files of a snapshot, by what they
/// have in common and their first names (`firsts`), how many have the device
/// and inode number of another whose name comes before, and other contents;
/// and the first of them. A file with names on several volumes of the
/// destination is one.
fn numbers_of_another(firsts: &BTreeMap<HardlinkKey, PathBuf>) -> Option<(usize, &Path)> {
    let mut others = Vec::new();
    for (_, names) in &(firsts.iter()).chunk_by(|(key, _)| (key.device_id, key.inode)) {
        let mut files = BTreeMap::new();
        for (key, name) in names {
            let first = files.entry(key.contents).or_insert(name);
            *first = name.min(first);
        }
        others.extend(files.into_values().sorted().skip(1));
    }
    let first = others.iter().min()?;
    Some((others.len(), first))
}

fn hardlink_key(node: &Node, contents: &Contents, volume: u64) -> Option<HardlinkKey> {
    (matches!(node.node_type, NodeType::File)
        && node.meta.links > 1
        && node.meta.device_id != 0
        && node.meta.inode != 0)
        .then(|| HardlinkKey {
            device_id: node.meta.device_id,
            inode: node.meta.inode,
            contents: contents.of(node),
            volume,
        })
}

/// Set the metadata of the given file or directory.
///
/// # Arguments
///
/// * `dest` - The destination to restore to
/// * `opts` - The restore options to use
/// * `path` - The path of the file or directory
/// * `node` - The node information of the file or directory
///
/// # Errors
///
/// If the metadata could not be set.
///
/// # Returns
///
/// BackOtter: false if the node is a special file that couldn't be made,
/// which then gets nothing else, as in BackOtter's restic: one warning for
/// it (restic reports an error), not one more for each step after. Each
/// failure BackOtter's restic counts as an error is counted in `tally`.
///
/// BackOtter: a file whose contents couldn't be restored
/// (`contents_failed`, which the restore's error is for) gets everything
/// but its times, the birth time too (FreeBSD and NetBSD set it as an
/// mtime): with the snapshot's size and mtime the next restore would take
/// it for restored (`RestorePlan::match_file`), leave the wrong contents
/// and report nothing. With another mtime the next restore writes it.
// TODO: Return a result here, introduce errors and get rid of logging.
fn set_metadata(
    dest: &LocalDestination,
    opts: RestoreOptions,
    path: &PathBuf,
    node: &Node,
    create: bool,
    contents_failed: bool,
    tally: &mut RestoreTally,
) -> bool {
    debug!("setting metadata for {}", path.display());
    // BackOtter: not a special file kept as it was (--exact).
    if create && let Err(err) = dest.create_special(path, node) {
        warn!(
            "restore {}: creating special file failed: {err}",
            path.display()
        );
        tally.always();
        return false;
    }
    // create_special refused (and warned of) a path that leaves the
    // destination, so this is one in it.
    let Ok(target) = dest.path(path) else {
        return false;
    };
    // BackOtter: by name, unless numeric ids are asked for (--numeric-id);
    // then on illumos the ids an owner and group that are SIDs have here,
    // before the mode, which a change of owner can clear the setuid bit of.
    // A change of owner refused to a restore not running as root is no
    // warning, as in restic.
    let chown_failed = |what: &str,
                        err: &local_destination::LocalDestinationErrorKind,
                        tally: &mut RestoreTally| {
        if LocalDestination::chown_refused_not_root(err) {
            debug!(
                "not running as root, {} of {} not set: {err}",
                what,
                path.display()
            );
        } else {
            warn_metadata_failed(path, &format!("setting {what}"), err);
            tally.dest(err);
        }
    };
    match ownership(opts) {
        Ownership::None => {}
        Ownership::Numeric => dest
            .set_uid_gid(path, &node.meta)
            .unwrap_or_else(|err| chown_failed("UID/GID", &err, tally)),
        Ownership::ByName => dest
            .set_user_group(path, &node.meta)
            .unwrap_or_else(|err| chown_failed("User/Group", &err, tally)),
    }
    if ownership(opts) != Ownership::None {
        osattrs::restore_owner(&target, node)
            .unwrap_or_else(|err| tally.io(path, &err, NotRoot::Forgiven));
    }
    // BackOtter: the attributes osattrs keeps; ACLs after the mode. One
    // warning naming each attribute not set, and its error.
    let known_bko = opts.origin.known_bko();
    let set_attributes = |tally: &mut RestoreTally| {
        // BackOtter: stock rustic's names on FreeBSD and NetBSD
        // (`user.NAME`) in any snapshot not BackOtter's.
        dest.set_extended_attributes_all(path, &node.meta.extended_attributes, !known_bko, opts.exact)
            .unwrap_or_else(|err| {
                warn!(
                    "restore {}: setting extended attributes failed: {err}",
                    path.display()
                );
                tally.dest(&err);
            });
        osattrs::restore_attributes(&target, node, known_bko, ownership(opts) != Ownership::None)
            .unwrap_or_else(|err| tally.io(path, &err, NotRoot::Forgiven));
    };
    // On Haiku before the mode: BFS wants write access to the file for
    // each attribute it writes, which a restore by a user other than root
    // wouldn't have on a read-only file.
    if cfg!(target_os = "haiku") {
        set_attributes(tally);
    }
    // BackOtter: on illumos an ACL the source hadn't comes off first, since
    // chmod(2) can fail for a file with one.
    if !opts.origin.may_lack_acls() {
        osattrs::clear_acls(&target, node, mode_zero_if_missing(opts, node));
    }
    dest.set_permission(path, node, mode_zero_if_missing(opts, node))
        .unwrap_or_else(|err| {
            warn_metadata_failed(path, "chmod", &err);
            tally.dest(&err);
        });
    if node.is_symlink() {
        osattrs::restore_symlink_mode(&target, node).unwrap_or_else(|err| {
            warn!("restore {}: {err}", path.display());
            tally.count(&err, NotRoot::Forgiven);
        });
    }
    if !cfg!(target_os = "haiku") {
        set_attributes(tally);
    }
    osattrs::restore_acls(&target, node, known_bko)
        .unwrap_or_else(|err| tally.io(path, &err, NotRoot::Forgiven));
    if contents_failed {
        debug!(
            "restore {}: times not set, its contents were not restored",
            path.display()
        );
        return true;
    }
    // BackOtter: the birth time just before the times, which on FreeBSD and
    // NetBSD replace the earlier mtime it is set as.
    osattrs::restore_birthtime(&target, node).unwrap_or_else(|err| {
        warn!("restore {}: {err}", path.display());
        tally.count(&err, NotRoot::Forgiven);
    });
    dest.set_times(path, &node.meta).unwrap_or_else(|err| {
        warn_metadata_failed(path, "setting file times", &err);
        tally.dest(&err);
    });
    true
}

/// BackOtter: warns that `what`, a step of setting the metadata of `path`
/// (its owner, mode or times), failed, and why. Two lines: the first is
/// stock rustic's, `restore PATH: WHAT failed.`, as it always was, since
/// bko-holt matches it whole (the root of a FreeBSD msdosfs takes no owner,
/// mode or times, and a restore whose only errors are those passes); the
/// second gives the error, which stock rustic and this left out, so that
/// nothing said what refused it (an immutable file, a read-only file
/// system, a quota).
fn warn_metadata_failed(
    path: &Path,
    what: &str,
    err: &local_destination::LocalDestinationErrorKind,
) {
    warn!("restore {}: {what} failed.", path.display());
    warn!("restore {}: {what}: {err}", path.display());
}

/// BackOtter: a blob's id, and the files and offsets it goes to.
type BlobDests = (DataId, SmallVec<[(usize, u64); 1]>);

struct PackInfo {
    pack_id: PackId,
    from_file: Option<(usize, u64, u32)>,
    locations: BlobLocations<BlobDests>,
}

impl PackInfo {
    #[allow(clippy::result_large_err)]
    /// coalesce two `PackInfo` if possible
    fn coalesce(self, other: Self) -> Result<Self, (Self, Self)> {
        if self.pack_id == other.pack_id // if the pack is identical
           && self.from_file.is_none() // and we don't read from a present file
           // and the blobs can be coalesced
           && self.locations.can_coalesce(&other.locations)
        {
            Ok(Self {
                pack_id: self.pack_id,
                from_file: self.from_file,
                locations: self.locations.append(other.locations),
            })
        } else {
            Err((self, other))
        }
    }
}

/// [`restore_contents`] restores all files contents as described by `file_infos`
/// using the [`DecryptReadBackend`] `be` and writing them into the [`LocalDestination`] `dest`.
///
/// # Type Parameters
///
/// * `P` - The progress bar type.
/// * `S` - The state the repository is in.
///
/// # Arguments
///
/// * `repo` - The repository to restore.
/// * `dest` - The destination to restore to.
/// * `file_infos` - The restore information.
///
/// # Errors
///
/// * If the thread pool could not be made.
///
/// # Returns
///
/// BackOtter: the files whose contents couldn't be written (one that can't
/// be opened for writing, say), by their paths in the snapshot, each
/// reported once, with an error, and left as they are; stock rustic stopped
/// at the first, or panicked. Those to get a blob whose contents aren't its
/// id's are among them: it is written to none of them. And which contents
/// each inode of the destination has now (`held`: those the plan found).
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn restore_contents<S: Open>(
    repo: &Repository<S>,
    dest: &LocalDestination,
    filenames: &Filenames,
    file_lengths: Vec<u64>,
    files: &[PlannedFile],
    held: Held,
    volumes: &Volumes,
    restore_info: RestoreInfo,
    p: &Progress,
) -> RusticResult<Written> {
    let be = repo.dbe();

    // BackOtter: fewer readers on a small machine (see the constants).
    let threads =
        std::thread::available_parallelism().map_or(constants::MAX_READER_THREADS_NUM, |cpus| {
            cpus.get()
                .saturating_mul(constants::READER_THREADS_PER_CPU)
                .min(constants::MAX_READER_THREADS_NUM)
        });

    // BackOtter: each file is written through one handle while it has
    // writes under way, kept open (a bounded number of them) while it has
    // writes to come, and closed after its last, as in BackOtter's restic:
    // opened and closed for each blob, a file on ext4 lost its block
    // preallocation at each close and came out in scattered extents
    // (files_writer). Its writes, one per blob it gets that isn't there
    // already, are counted first. The files that couldn't be written are
    // reported there, each once.
    let mut file_writes = vec![0; file_lengths.len()];
    for fl in restore_info.values().flatten().filter(|fl| !fl.matches) {
        file_writes[fl.file_idx] += 1;
    }
    let writer = files_writer::FilesWriter::new(
        dest,
        filenames,
        files,
        &file_lengths,
        file_writes,
        held,
        volumes,
        files_writer::max_idle(threads),
    );

    // first create needed empty files, as they are not created later.
    for (i, size) in file_lengths.iter().enumerate() {
        if *size == 0 {
            writer.make_empty(i);
        }
    }
    drop(file_lengths);

    let packs: Vec<_> = restore_info
        .into_iter()
        .map(|((pack_id, bl, id), fls)| {
            let from_file = fls
                .iter()
                .find(|fl| fl.matches)
                .map(|fl| (fl.file_idx, fl.file_start, bl.data_length()));

            let name_dests = fls
                .iter()
                .filter(|fl| !fl.matches)
                .map(|fl| (fl.file_idx, fl.file_start))
                .collect();

            PackInfo {
                pack_id,
                from_file,
                locations: BlobLocations::from_blob_location(bl, (id, name_dests)),
            }
        })
        // optimize reading from backend by reading many blobs in a row
        .coalesce(PackInfo::coalesce)
        .collect();

    let pool = ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to create the thread pool with `{num_threads}` threads. Please try again.",
                err,
            )
            .attach_context("num_threads", threads.to_string())
        })?;

    let budget = &budget::ByteBudget::new(constants::MAX_RESTORE_BYTES_IN_FLIGHT);
    let reads = &pack_reads::PackReads::new(be);
    let refused = &Mutex::new(BTreeMap::<usize, RestoreInfo>::new());

    pool.in_place_scope(|s| {
        for PackInfo {
            pack_id,
            from_file,
            locations:
                BlobLocations {
                    offset,
                    length,
                    mut blobs,
                },
        } in packs
        {
            let writer = &writer;

            // BackOtter: those that every file of theirs has already, which
            // may lie between others in a pack's part, aren't needed.
            blobs.retain(|(_, (_, name_dests))| !name_dests.is_empty());
            if !blobs.is_empty() {
                // BackOtter: a pack's bytes are taken from the budget here,
                // on the thread that runs this closure (not the pool's,
                // whose tasks give them back), and held by the reader task
                // and each write task it spawns, until the last is done: the
                // read (or the existing file's part) and its decrypted blobs.
                let cost = match &from_file {
                    Some((_, _, length_file)) => u64::from(*length_file),
                    None => blobs.iter().fold(u64::from(length), |cost, (bl, _)| {
                        cost + u64::from(bl.data_length())
                    }),
                };
                let held = Arc::new(budget.acquire(cost));
                // TODO: error handling!
                s.spawn(move |s1| {
                    // BackOtter: what can't be read leaves the files that
                    // were to get it without their contents, each reported,
                    // and the restore goes on (its metadata pass too), as in
                    // BackOtter's restic: not a panic, which the release
                    // build's `panic = "abort"` made an exit 134 with no
                    // owner, mode or symlink set at all.

                    // save into needed files in parallel. BackOtter: a blob
                    // read alone is saved by this thread before it reads the
                    // next one: that can take long, and all of the pool's
                    // other threads may be busy with the same.
                    let save = |i: usize, read: pack_reads::BlobRead, alone: bool| {
                        let (bl, (id, name_dests)) = &blobs[i];
                        let size = bl.data_length().into();
                        // BackOtter: a blob that doesn't decrypt (a damaged
                        // pack) is written nowhere, as one with other
                        // contents below.
                        let data = if from_file.is_some() {
                            read
                        } else {
                            read.and_then(|data| {
                                be.read_encrypted_from_partial(&data, bl.uncompressed_length)
                                    .map_err(|err| {
                                        format!(
                                            "blob {id} from pack {pack_id} not decrypted: {err}"
                                        )
                                        .into()
                                    })
                            })
                        };
                        let data = match data {
                            Ok(data) => data,
                            Err(err) => {
                                for &(file_idx, _) in name_dests {
                                    writer.skip(file_idx, &err);
                                    p.inc(size);
                                }
                                return;
                            }
                        };
                        // BackOtter: a blob with other contents than its
                        // id's is written nowhere: the pack has others there
                        // (what it holds is authenticated, but not as that
                        // blob), or the existing file has changed since it
                        // was matched.
                        if hasher::hash(&data) != id.into_inner() {
                            let err = match &from_file {
                                Some((i, at, _)) => format!(
                                    "blob {id} not as matched in {} at {at}",
                                    filenames[*i].display()
                                ),
                                None => format!("blob {id} from pack {pack_id} has other contents"),
                            };
                            for &(file_idx, _) in name_dests {
                                writer.skip(file_idx, &err);
                                p.inc(size);
                            }
                            return;
                        }
                        // BackOtter: an all-zero blob (holes give many,
                        // each written at many offsets) is looked at once:
                        // a file restored sparse gets nothing of it.
                        let zeros = name_dests
                            .iter()
                            .any(|&(file_idx, _)| files[file_idx].sparse)
                            && local_destination::is_zero(&data);
                        for &(file_idx, start) in name_dests {
                            let data = data.clone();
                            let blob = (pack_id, *bl, *id);
                            let held = Arc::clone(&held);
                            let write = move || {
                                let _held = held;
                                // BackOtter: through the file's handle,
                                // which its first write sizes; a file that
                                // can't be sized or written is reported
                                // and left, not a panic.
                                writer.write(file_idx, start, &data, zeros);
                                if !writer.has_place(file_idx) {
                                    lock(refused)
                                        .entry(file_idx)
                                        .or_default()
                                        .entry(blob)
                                        .or_default()
                                        .push(FileLocation {
                                            file_idx: 0,
                                            file_start: start,
                                            matches: false,
                                        });
                                }
                                p.inc(size);
                            };
                            if alone {
                                write();
                            } else {
                                s1.spawn(move |_| write());
                            }
                        }
                    };
                    match &from_file {
                        Some((file_idx, offset_file, length_file)) => {
                            // read from existing file. BackOtter: it may be
                            // gone since the plan.
                            let name = &filenames[*file_idx];
                            let read: pack_reads::BlobRead = dest
                                .read_at(name, *offset_file, (*length_file).into())
                                .map_err(|err| {
                                    format!("{} not read: {err}", name.display()).into()
                                });
                            for i in 0..blobs.len() {
                                save(i, read.clone(), false);
                            }
                        }
                        // read needed part of the pack
                        None => reads.blobs(&pack_id, offset, length, &blobs, save),
                    }
                });
            }
        }
    });

    // BackOtter: closes what is left open (nothing, once every write ran).
    let (failed, left_out, held) = writer.finish();
    let mut refused = std::mem::take(&mut *lock(refused));
    let inode = |i: &usize| {
        let there = Inode::at(&dest.path(&filenames[*i]).ok()?)?;
        there.is_file.then(|| there.key())
    };
    Ok(Written {
        failed_inodes: failed.difference(&left_out).filter_map(inode).collect(),
        failed: failed.into_iter().map(|i| filenames[i].clone()).collect(),
        refused: (left_out.iter())
            .map(|i| (filenames[*i].clone(), refused.remove(i).unwrap_or_default()))
            .collect(),
        left_alone: left_out.into_iter().map(|i| filenames[i].clone()).collect(),
        held,
        ..Written::default()
    })
}

/// Information about what will be restored.
///
/// Struct that contains information of file contents grouped by
/// 1) pack ID,
/// 2) blob within this pack
/// 3) the actual files and position of this blob within those
/// 4) Statistical information
///
/// BackOtter: it also says which files are restored sparse: those the
/// restore options and the files' `unix.sparse` marks make sparse, and only
/// where nothing was at their path when the plan was made.
#[derive(Debug, Default)]
pub struct RestorePlan {
    /// The names of the files to restore
    names: Filenames,
    /// The length of the files to restore
    file_lengths: Vec<u64>,
    /// BackOtter: what else the writer has to know of each file
    files: Vec<PlannedFile>,
    /// The restore information
    r: RestoreInfo,
    /// candidates for hardlinks
    hardlink_candidates: BTreeMap<HardlinkKey, PathBuf>,
    /// BackOtter: the existing directories the restore hasn't changed, and
    /// those whose XFS options came off before the restore put entries in
    /// them, with those they had, for the late pass to put back where their
    /// nodes have none; a plan dropped before (an error, or one not
    /// restored) puts them all back.
    dirs: DirChanges,
    /// BackOtter: the files, by their paths in the snapshot, that the
    /// restore leaves exactly as they are, as their hard link couldn't be
    /// broken, or their place is another file's: no contents, no metadata,
    /// and the snapshot's other names for them not linked to them.
    left_alone: BTreeSet<PathBuf>,
    /// BackOtter: those of them that were read by another path too, and
    /// changed between the reads: they come as that was read, a warning.
    as_read: BTreeSet<PathBuf>,
    /// BackOtter: the inodes that such files have
    /// ([`places::Places::left`]): no other name that leads to one gets
    /// anything by it either.
    left: BTreeSet<u64>,
    /// BackOtter: how many of them have another file's contents, as their
    /// place is that one's: the restore fails for them.
    left_out: usize,
    /// BackOtter: the names whose place another name leads to by another
    /// path, a later one of a hard-linked file with the same contents, which
    /// is linked to its first name there. A name that isn't a later one
    /// itself only where it isn't there with its contents yet.
    linked_elsewhere: BTreeSet<PathBuf>,
    /// BackOtter: what the files were read with.
    contents: Contents,
    /// BackOtter: which contents each inode there was in the destination has
    /// or gets.
    held: Held,
    /// BackOtter: where the volumes of the destination begin.
    volumes: Volumes,
    /// BackOtter: the first names of hard-linked files on a volume where
    /// their first names on another can't be linked, each with that.
    apart: Vec<(PathBuf, PathBuf)>,
    /// BackOtter: the later names of hard-linked files that replace what is
    /// at their place ([`places::Places::link_over`]).
    link_over: BTreeSet<u64>,
    /// The total restore size
    pub restore_size: u64,
    /// The total size of matched content, i.e. content with needs no restore.
    pub matched_size: u64,
    /// BackOtter: the total size of the files cloned (`--clone-from`)
    pub cloned_size: u64,
    /// Statistics about the restore.
    pub stats: RestoreStats,
}

/// [`FileLocation`] contains information about a file within a blob
#[derive(Debug, Clone)]
struct FileLocation {
    // TODO: The index of the file within ... ?
    file_idx: usize,
    /// The start of the file within the blob
    file_start: u64,
    /// Whether the file matches the blob
    ///
    /// This indicates that the file exists and these contents are already correct.
    matches: bool,
}

/// BackOtter: what [`RestorePlan::match_file`] found for a file.
#[derive(Debug)]
enum FileMatch {
    /// It is there, of the right size (and mtime): left as it is.
    Existing,
    /// Its blobs, to restore those that don't match.
    Blobs(MatchedFile),
}

/// BackOtter: a file matched blob by blob ([`RestorePlan::match_file`]), for
/// [`RestorePlan::push_file`].
#[derive(Debug)]
struct MatchedFile {
    /// Its name.
    name: PathBuf,
    /// Its blobs: pack, location, id, offset in the file, length, whether it
    /// matches what is there.
    blobs: Vec<(PackId, BlobLocation, DataId, u64, u64, bool)>,
    /// Its length.
    length: u64,
    /// Whether some blob doesn't match.
    has_unmatched: bool,
    /// Whether it was there, of its size, to match.
    open: bool,
}

impl MatchedFile {
    /// Whether the restore writes to it: some blob doesn't match, or it
    /// wasn't there to match.
    const fn changes(&self) -> bool {
        self.has_unmatched || !self.open
    }
}

/// [`AddFileResult`] indicates the result of adding a file to [`FileLocation`]
// TODO: Add documentation!
enum AddFileResult {
    Verified,
    Modify,
}

impl RestorePlan {
    /// Matches the file `file`, at `name`, against what is there, using
    /// `index` to get blob information: [`FileMatch::Existing`] when it is
    /// there with the right size (and mtime, unless `ignore_mtime`), else its
    /// blobs, each matched or not, for [`Self::push_file`]. BackOtter: stock
    /// rustic's `add_file`, split so that the restore can clone the file or
    /// ready it (its restricting flags) between the two, once it knows the
    /// file changes. Without a `dest`, nothing there is matched.
    ///
    /// # Errors
    ///
    /// * If the file could not be matched.
    fn match_file<S: IndexedFull>(
        &mut self,
        dest: Option<&LocalDestination>,
        file: &Node,
        name: PathBuf,
        repo: &Repository<S>,
        ignore_mtime: bool,
    ) -> RusticResult<FileMatch> {
        let mut open_file = dest.and_then(|dest| dest.get_matching_file(&name, file.meta.size));

        // Empty files which exists with correct size should always return Ok(Existing)!
        if file.meta.size == 0
            && let Some(meta) = open_file
                .as_ref()
                .map(std::fs::File::metadata)
                .transpose()
                .map_err(|err|
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to get the metadata of the file `{path}`. Please check the path and try again.",
                        err
                    )
                    .attach_context("path", name.display().to_string())
                )?
                && meta.len() == 0 {
                    // Empty file exists
                    return Ok(FileMatch::Existing);
                }

        if !ignore_mtime
            && let Some(meta) = open_file
                .as_ref()
                .map(std::fs::File::metadata)
                .transpose()
                .map_err(|err|
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to get the metadata of the file `{path}`. Please check the path and try again.",
                        err
                    )
                    .attach_context("path", name.display().to_string())
                )?
            {
                // TODO: This is the same logic as in backend/ignore.rs => consolidate!
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| Timestamp::try_from(t).ok());
                if meta.len() == file.meta.size && mtime == file.meta.mtime {
                    // File exists with fitting mtime => we suspect this file is ok!
                    debug!("file {} exists with suitable size and mtime, accepting it!",name.display());
                    self.matched_size += file.meta.size;
                    return Ok(FileMatch::Existing);
                }
            }

        let mut file_pos = 0;
        let mut has_unmatched = false;
        let mut blobs = Vec::new();
        for id in file.content.iter().flatten() {
            let ie = repo.get_index_entry(id)?;
            let bl = ie.location;
            let length: u64 = bl.data_length().into();

            let matches = open_file
                .as_mut()
                .is_some_and(|file| id.blob_matches_reader(length, file));
            has_unmatched |= !matches;
            blobs.push((ie.pack, bl, *id, file_pos, length, matches));
            file_pos += length;
        }

        Ok(FileMatch::Blobs(MatchedFile {
            name,
            blobs,
            length: file_pos,
            has_unmatched,
            open: open_file.is_some(),
        }))
    }

    /// BackOtter: whether the file `file` is there with its contents, at
    /// `name`, by [`Self::match_file`]: it is neither planned nor counted.
    fn is_there<S: IndexedFull>(
        &mut self,
        dest: &LocalDestination,
        file: &Node,
        name: &Path,
        repo: &Repository<S>,
        opts: RestoreOptions,
    ) -> RusticResult<bool> {
        let counted = self.matched_size;
        let name = name.to_path_buf();
        let matched = self.match_file(Some(dest), file, name, repo, opts.verify_existing)?;
        self.matched_size = counted;
        Ok(match matched {
            FileMatch::Existing => true,
            FileMatch::Blobs(matched) => !matched.changes(),
        })
    }

    /// Adds the file `file`, matched by [`Self::match_file`], to
    /// [`FileLocation`], with its [`Contents`], restored sparse if `sparse`.
    fn push_file(&mut self, file: MatchedFile, contents: u64, sparse: bool) -> AddFileResult {
        let file_idx = self.names.len();
        self.names.push(file.name);
        for (pack, bl, id, file_start, length, matches) in file.blobs {
            self.r
                .entry((pack, bl, id))
                .or_default()
                .push(FileLocation {
                    file_idx,
                    file_start,
                    matches,
                });
            if matches {
                self.matched_size += length;
            } else {
                self.restore_size += length;
            }
        }

        self.file_lengths.push(file.length);
        self.files.push(PlannedFile { sparse, contents });

        if !file.has_unmatched && file.open {
            AddFileResult::Verified
        } else {
            AddFileResult::Modify
        }
    }

    /// Get a list of all pack files needed to perform the restore
    ///
    /// This can be used e.g. to warm-up those pack files before doing the actual restore.
    #[must_use]
    pub fn to_packs(&self) -> Vec<PackId> {
        self.r
            .iter()
            // filter out packs which we need
            .filter(|(_, fls)| fls.iter().all(|fl| !fl.matches))
            .map(|((pack, ..), _)| *pack)
            .dedup()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::node::generic_attributes::UNIX_SPARSE;

    #[test]
    fn write_sparse_when_marked_or_asked() {
        let plain = Node::default();
        let mut marked = Node::default();
        marked.meta.generic_attributes.set_true(UNIX_SPARSE);
        let by_content = Some(SparseRestore::ByContent);

        // Without --sparse, as before: files without the mark in full, ...
        assert!(!write_sparse(None, &plain, true));
        assert!(!write_sparse(Some(SparseRestore::No), &plain, true));
        // ... those with it sparse; --sparse no doesn't unmark them.
        assert!(write_sparse(None, &marked, true));
        assert!(write_sparse(Some(SparseRestore::No), &marked, true));
        // --sparse makes every file sparse.
        assert!(write_sparse(by_content, &plain, true));
        assert!(write_sparse(by_content, &marked, true));
        // A file that exists is written in full, whatever it was.
        assert!(!write_sparse(None, &marked, false));
        assert!(!write_sparse(by_content, &plain, false));
    }

    #[test]
    fn sockets_not_restored() {
        let node = |name: &str, node_type| {
            Node::new_node(
                name.as_ref(),
                node_type,
                crate::backend::node::Metadata::default(),
            )
        };
        let nodes = vec![
            Ok((PathBuf::from("dir"), node("dir", NodeType::Dir))),
            Ok((PathBuf::from("dir/file"), node("file", NodeType::File))),
            Ok((
                PathBuf::from("dir/socket"),
                node("socket", NodeType::Socket),
            )),
            Ok((PathBuf::from("dir/fifo"), node("fifo", NodeType::Fifo))),
        ];
        let paths: Vec<_> = without_sockets(nodes.into_iter())
            .map(|item| item.unwrap().0)
            .collect();
        assert_eq!(paths, ["dir", "dir/file", "dir/fifo"].map(PathBuf::from));
    }

    #[test]
    fn names_by_default() {
        // As in stock rustic: by name, unless --numeric-id.
        let opts = RestoreOptions::default();
        assert_eq!(ownership(opts), Ownership::ByName);
        assert_eq!(ownership(opts.numeric_id(true)), Ownership::Numeric);
        assert_eq!(ownership(opts.by_name(true)), Ownership::ByName);
        assert_eq!(ownership(opts.no_ownership(true)), Ownership::None);
    }

    #[test]
    fn snapshot_origins() {
        let of = SnapshotOrigin::from_program_version;
        assert_eq!(of("rustic 0.13.0+backotter.3"), SnapshotOrigin::BackOtter);
        assert_eq!(of("restic 0.20.1+backotter.3"), SnapshotOrigin::BackOtter);
        assert_eq!(of("restic 0.18.1"), SnapshotOrigin::Restic);
        assert_eq!(of("rustic v0.11.4"), SnapshotOrigin::Other);
        assert_eq!(of("rustic 0.11.4"), SnapshotOrigin::Other);
        // restic before 0.16 wrote no program version.
        assert_eq!(of(""), SnapshotOrigin::Restic);
        assert_eq!(RestoreOptions::default().origin, SnapshotOrigin::Other);
        assert!(SnapshotOrigin::BackOtter.known_bko());
        assert!(SnapshotOrigin::OlderBackOtter.known_bko());
        assert!(!SnapshotOrigin::Restic.known_bko());
        assert!(!SnapshotOrigin::Other.known_bko());
        assert!(SnapshotOrigin::Restic.omits_zero_mode());
        assert!(SnapshotOrigin::BackOtter.omits_zero_mode());
        assert!(SnapshotOrigin::OlderBackOtter.omits_zero_mode());
        assert!(!SnapshotOrigin::Other.omits_zero_mode());
        let snap = SnapshotFile {
            program_version: "restic 0.17.3".to_string(),
            ..SnapshotFile::default()
        };
        assert_eq!(SnapshotOrigin::of(&snap), SnapshotOrigin::Restic);
    }

    /// QA 33: which snapshots of BackOtter's may lack an illumos ACL their
    /// file had: those up to the last versions that left some out, and any
    /// whose version doesn't say. BackOtter's restic has the same versions
    /// (`TestSnapshotMayLackACLs`).
    #[test]
    fn snapshots_that_may_lack_acls() {
        for (version, may) in [
            ("restic 0.19.1+backotter.12", true),
            ("restic 0.20.0+backotter.4", true),
            ("restic 0.20.0+backotter.5", false),
            ("restic 0.20.0+backotter.10", false),
            ("restic 0.20.1+backotter.1", false),
            ("rustic 0.11.4+backotter.12", true),
            ("rustic 0.12.0+backotter.9", true),
            ("rustic v0.12.0+backotter.10", true),
            ("rustic 0.12.0+backotter.11", false),
            ("rustic v0.13.0+backotter.1", false),
            ("rustic 1.0.0+backotter.1", false),
            ("rustic 0.13.0-dev+backotter.1", true),
            ("another 1.0.0+backotter.1", true),
            ("restic 0.21.0", true),
            ("rustic 0.13.0", true),
            ("", true),
        ] {
            let origin = SnapshotOrigin::from_program_version(version);
            assert_eq!(origin.may_lack_acls(), may, "{version}");
            assert_eq!(origin.known_bko(), version.contains('+'), "{version}");
        }
    }

    /// A regular file without a mode is restored with mode 0 only where
    /// that is what it had: from a Unix file system (an inode number), in a
    /// snapshot that leaves a mode of 0 out (restic's, BackOtter's). A file
    /// read from stdin or made on Windows (no inode number), or any in a
    /// stock rustic snapshot, keeps the mode it was created with.
    #[test]
    fn mode_zero_only_where_known() {
        let meta = crate::backend::node::Metadata::default;
        let mut unix = Node::new_node("shadow".as_ref(), NodeType::File, meta());
        unix.meta.inode = 1234;
        let stdin = Node::new_node("stdin".as_ref(), NodeType::File, meta());
        let restic = RestoreOptions::default().origin(SnapshotOrigin::Restic);
        let bko = RestoreOptions::default().origin(SnapshotOrigin::BackOtter);
        let stock = RestoreOptions::default();
        assert!(mode_zero_if_missing(restic, &unix));
        assert!(mode_zero_if_missing(bko, &unix));
        assert!(!mode_zero_if_missing(stock, &unix));
        assert!(!mode_zero_if_missing(restic, &stdin));
        assert!(!mode_zero_if_missing(bko, &stdin));
        let mut with_mode = unix.clone();
        with_mode.meta.mode = Some(0o644);
        assert!(!mode_zero_if_missing(bko, &with_mode));
        let mut dir = unix.clone();
        dir.node_type = NodeType::Dir;
        assert!(!mode_zero_if_missing(bko, &dir));
        // restic before 0.16 wrote no program version, and left mode 0 out
        // as every restic does; stock rustic always names itself.
        let old_restic = SnapshotFile {
            program_version: String::new(),
            ..SnapshotFile::default()
        };
        let opts = |snap: &SnapshotFile| RestoreOptions::default().origin(SnapshotOrigin::of(snap));
        assert!(mode_zero_if_missing(opts(&old_restic), &unix));
        assert!(!mode_zero_if_missing(opts(&old_restic), &stdin));
        let stock_rustic = SnapshotFile {
            program_version: "rustic 0.13.0".to_string(),
            ..SnapshotFile::default()
        };
        assert!(!mode_zero_if_missing(opts(&stock_rustic), &unix));
        assert!(!SnapshotOrigin::of(&old_restic).known_bko());
    }

    /// QA 32: a backup began when its summary says, or, where that says
    /// nothing (it reads as now), at the snapshot's own time. Not known are
    /// the start of one without a summary, of a merged one (the merge's
    /// time), and of one that ended before it began (a clock set back).
    #[test]
    fn backup_start_as_the_snapshot_says() {
        let start = |time: &str, summary: &str| {
            let tree = "0".repeat(64);
            let snap = format!(
                r#"{{"time":"{time}","tree":"{tree}","paths":["/"],
                "program_version":"restic 0.18.1"{summary}}}"#
            );
            let snap: SnapshotFile = serde_json::from_str(&snap).unwrap();
            let opts = RestoreOptions::default().for_snapshot(&snap);
            assert_eq!(opts.origin, SnapshotOrigin::Restic);
            opts.backup_start.map(|t| t.to_string())
        };
        let (at, later) = ("2020-01-01T10:00:00Z", "2020-01-01T10:09:00Z");
        let times = format!(r#""backup_start":"{at}","backup_end":"{later}""#);
        let backed_up = format!(r#","summary":{{{times}}}"#);
        assert_eq!(start(at, &backed_up).as_deref(), Some(at));
        assert_eq!(start(later, &backed_up).as_deref(), Some(at));
        let no_start = r#","summary":{"files_new":1}"#;
        assert_eq!(start(at, no_start).as_deref(), Some(at));

        assert_eq!(start(at, ""), None);
        let merged = format!(r#","summary":{{{times},"command":"rustic merge 1 2"}}"#);
        assert_eq!(start(at, &merged), None);
        let set_back = format!(r#","summary":{{"backup_start":"{later}","backup_end":"{at}"}}"#);
        assert_eq!(start(later, &set_back), None);
    }

    /// Holes of a file left as it is are filled only in BackOtter's
    /// snapshots, for a file without `unix.sparse`, and not with
    /// `--sparse by-content`.
    #[test]
    fn holes_filled_only_where_known() {
        let plain = Node::default();
        let mut marked = Node::default();
        marked.meta.generic_attributes.set_true(UNIX_SPARSE);
        let bko = RestoreOptions::default().origin(SnapshotOrigin::BackOtter);
        assert!(fills_holes(bko, &plain));
        assert!(!fills_holes(bko, &marked));
        assert!(!fills_holes(bko.sparse(SparseRestore::ByContent), &plain));
        assert!(fills_holes(bko.sparse(SparseRestore::No), &plain));
        assert!(!fills_holes(RestoreOptions::default(), &plain));
        assert!(!fills_holes(
            RestoreOptions::default().origin(SnapshotOrigin::Restic),
            &plain
        ));
    }

    /// ForkAudit1 G6-01: a file whose contents couldn't be restored gets
    /// its metadata but for its times, so that the next restore, which
    /// trusts a size and an mtime that match, writes it; any other file
    /// gets the node's times.
    #[cfg(unix)]
    #[test]
    fn contents_failed_sets_no_times() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let dest = LocalDestination::new(dir.path().to_str().unwrap(), true, false).unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut node = Node::new_node(
            "f".as_ref(),
            NodeType::File,
            crate::backend::node::Metadata::default(),
        );
        node.meta.mode = Some(0o640);
        node.meta.mtime = Some(Timestamp::from_second(1_600_000_000).unwrap());
        // A birth time too, which FreeBSD and NetBSD set as an mtime first.
        node.meta.generic_attributes.set_timestamp(
            crate::backend::node::generic_attributes::UNIX_BIRTHTIME,
            Timestamp::from_second(1_500_000_000).unwrap(),
        );
        let opts = RestoreOptions::default().no_ownership(true);
        let path = PathBuf::from("f");
        let mut tally = RestoreTally::new();
        let stat = || std::fs::metadata(&file).unwrap();

        assert!(set_metadata(
            &dest, opts, &path, &node, false, true, &mut tally
        ));
        assert_eq!(
            stat().mode() & 0o7777,
            0o640,
            "the rest of its metadata is set"
        );
        assert!(
            ![1_600_000_000, 1_500_000_000].contains(&stat().mtime()),
            "a time of the node's set: {}",
            stat().mtime()
        );

        assert!(set_metadata(
            &dest, opts, &path, &node, false, false, &mut tally
        ));
        assert_eq!(stat().mtime(), 1_600_000_000);
        assert_eq!(tally.errors, 0);
    }

    /// QA 32: how many files came back as files of their own though they had
    /// the numbers of another, and the first, by their paths.
    #[test]
    fn files_with_the_numbers_of_another() {
        let check = |files: &[(u64, u64, u64, &str)]| {
            let files = files.iter().map(|&(inode, contents, volume, name)| {
                let key = HardlinkKey {
                    device_id: 1,
                    inode,
                    contents,
                    volume,
                };
                (key, PathBuf::from(name))
            });
            let files = files.collect();
            numbers_of_another(&files).map(|(count, first)| (count, first.to_path_buf()))
        };
        assert_eq!(check(&[]), None);
        assert_eq!(check(&[(5, 1, 0, "b"), (6, 2, 0, "a")]), None);
        assert_eq!(check(&[(5, 1, 0, "b"), (5, 1, 7, "a")]), None);
        let one = [(5, 1, 0, "d/b"), (5, 2, 0, "d/c"), (5, 2, 7, "d/a")];
        assert_eq!(check(&one), Some((1, "d/b".into())));
        let more = [(5, 3, 0, "d"), (6, 1, 0, "x"), (6, 2, 0, "c")];
        assert_eq!(check(&[&one[..], &more].concat()), Some((3, "d/a".into())));
    }

    /// ForkAudit1 G6-02: a step of the metadata that fails (here each of
    /// them: nothing is at the path) is warned of on a line that is stock
    /// rustic's to the letter, which bko-holt matches whole, and the next
    /// line gives its cause.
    #[cfg(unix)]
    #[test]
    fn metadata_warnings_give_the_cause() {
        test_log::capture();
        let dir = tempfile::tempdir().unwrap();
        let dest = LocalDestination::new(dir.path().to_str().unwrap(), true, false).unwrap();
        let name = "g602-nothing-here";
        let mut node = Node::new_node(
            name.as_ref(),
            NodeType::File,
            crate::backend::node::Metadata::default(),
        );
        node.meta.mode = Some(0o644);
        node.meta.mtime = Some(Timestamp::from_second(1_600_000_000).unwrap());
        let path = PathBuf::from(name);
        for (opts, owner) in [
            (
                RestoreOptions::default().numeric_id(true),
                "setting UID/GID",
            ),
            (RestoreOptions::default(), "setting User/Group"),
        ] {
            let before = test_log::lines(name).len();
            let mut tally = RestoreTally::new();
            assert!(set_metadata(
                &dest, opts, &path, &node, false, false, &mut tally
            ));
            assert!(tally.errors >= 3, "owner, mode and times: {}", tally.errors);
            let lines = test_log::lines(name).split_off(before);
            for what in [owner, "chmod", "setting file times"] {
                let failed = format!("restore {name}: {what} failed.");
                let at = lines
                    .iter()
                    .position(|(level, line)| *level == log::Level::Warn && *line == failed)
                    .unwrap_or_else(|| panic!("no line {failed:?} in {lines:?}"));
                let (level, cause) = &lines[at + 1];
                assert_eq!(*level, log::Level::Warn);
                assert!(
                    cause.starts_with(&format!("restore {name}: {what}: "))
                        && cause.contains("No such file or directory"),
                    "{cause}"
                );
            }
        }
    }

    #[cfg(feature = "clap")]
    #[test]
    fn ownership_options() {
        use clap::Parser;

        let parse = |args: &[&str]| {
            RestoreOptions::try_parse_from(std::iter::once("restore").chain(args.iter().copied()))
        };
        assert_eq!(ownership(parse(&[]).unwrap()), Ownership::ByName);
        assert_eq!(
            ownership(parse(&["--numeric-id"]).unwrap()),
            Ownership::Numeric
        );
        assert_eq!(ownership(parse(&["--by-name"]).unwrap()), Ownership::ByName);
        // restic's name for it.
        assert_eq!(
            ownership(parse(&["--ownership-by-name"]).unwrap()),
            Ownership::ByName
        );
        assert_eq!(
            ownership(parse(&["--no-ownership"]).unwrap()),
            Ownership::None
        );
        assert!(parse(&["--by-name", "--numeric-id"]).is_err());
        assert!(parse(&["--by-name", "--no-ownership"]).is_err());
        assert!(parse(&["--ownership-by-name", "--numeric-id"]).is_err());
    }
}
