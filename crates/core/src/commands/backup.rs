//! `backup` subcommand
use derive_setters::Setters;
use itertools::Itertools;
use log::{debug, info};

use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
};

use path_dedot::ParseDot;
use serde_derive::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};

use crate::{
    CommandInput, Excludes, ReadSource,
    archiver::{Archiver, add_files::AddedFiles, parent::Parent},
    backend::{
        childstdout::ChildStdoutSource,
        dry_run::DryRunBackend,
        ignore::{LocalSource, LocalSourceFilterOptions, LocalSourceSaveOptions},
        node::modification::TimeOption,
        osattrs,
        stdin::StdinSource,
    },
    error::{ErrorKind, RusticError, RusticResult},
    repofile::{
        PathList, SnapshotFile,
        snapshotfile::{
            SnapshotId,
            grouping::{SnapshotGroup, SnapshotGroupCriterion},
        },
    },
    repository::{IndexedIds, IndexedTree, Repository},
};

#[cfg(feature = "clap")]
use clap::ValueHint;

/// `backup` subcommand
#[serde_as]
#[cfg_attr(feature = "clap", derive(clap::Parser))]
#[cfg_attr(feature = "merge", derive(conflate::Merge))]
#[derive(Clone, Default, Debug, Deserialize, Serialize, Setters)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[setters(into)]
#[allow(clippy::struct_excessive_bools)]
#[non_exhaustive]
/// Options how the backup command uses a parent snapshot.
pub struct ParentOptions {
    /// Group snapshots by any combination of host,label,paths,tags to find a suitable parent (default: host,label,paths)
    #[cfg_attr(feature = "clap", clap(long, short = 'g', value_name = "CRITERION",))]
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::option::overwrite_none))]
    pub group_by: Option<SnapshotGroupCriterion>,

    /// Snapshot to use as parent (can be specified multiple times)
    #[cfg_attr(
        feature = "clap",
        clap(long = "parent", value_name = "SNAPSHOT", conflicts_with = "force")
    )]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::vec::append))]
    pub parents: Vec<String>,

    /// Skip writing of snapshot if nothing changed w.r.t. the parent snapshot.
    #[cfg_attr(feature = "clap", clap(long))]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::bool::overwrite_false))]
    pub skip_if_unchanged: bool,

    /// Use no parent, read all files
    #[cfg_attr(feature = "clap", clap(long, short))]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::bool::overwrite_false))]
    pub force: bool,

    /// Ignore ctime changes when checking for modified files
    #[cfg_attr(feature = "clap", clap(long, conflicts_with = "force"))]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::bool::overwrite_false))]
    pub ignore_ctime: bool,

    /// Ignore inode number changes when checking for modified files
    #[cfg_attr(feature = "clap", clap(long, conflicts_with = "force"))]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::bool::overwrite_false))]
    pub ignore_inode: bool,
}

impl ParentOptions {
    /// Get parent snapshot.
    ///
    /// # Type Parameters
    ///
    /// * `R` - The type of the indexed tree (repository).
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to use
    /// * `snap` - The snapshot to use
    ///
    /// # Returns
    ///
    /// The parent snapshot ids and the parent object.
    pub(crate) fn get_parent<R: IndexedTree>(
        &self,
        repo: &Repository<R>,
        snap: &SnapshotFile,
    ) -> (Vec<SnapshotId>, Parent) {
        let group = SnapshotGroup::from_snapshot(snap, self.group_by.unwrap_or_default());
        let parent = if self.force {
            Vec::new()
        } else if self.parents.is_empty() {
            // get suitable snapshot group from snapshot and opts.group_by. This is used to filter snapshots for the parent detection
            SnapshotFile::latest(
                repo.dbe(),
                |snap| group.matches(snap),
                &repo.progress_counter(""),
            )
            .ok()
            .into_iter()
            .collect()
        } else {
            SnapshotFile::from_strs(
                repo.dbe(),
                &self.parents,
                |snap| group.matches(snap),
                &repo.progress_counter(""),
            )
            .unwrap_or_default()
        };

        let (parent_trees, parent_ids): (Vec<_>, _) = parent
            .into_iter()
            .map(|parent| (parent.tree, parent.id))
            .unzip();

        (
            parent_ids,
            Parent::new(
                repo.dbe(),
                repo.index(),
                parent_trees,
                self.ignore_ctime,
                self.ignore_inode,
            ),
        )
    }
}

/// BackOtter: one `--add-file PATH=FILE`.
///
/// The regular file FILE, read from outside the backed-up paths, is put at
/// PATH in the snapshot, with FILE's own metadata (mode, owner, times,
/// extended attributes, flags). PATH is absolute, below one of the
/// snapshot's paths (after `--as-path`), with no empty, `.` or `..` part and
/// no `/` at its end, and has no `=`: the first `=` ends it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AddFile {
    /// Where the file goes in the snapshot.
    pub path: PathBuf,
    /// The file to read.
    pub file: PathBuf,
}

impl AddFile {
    /// `--add-file PATH=FILE` of `path` and `file`.
    ///
    /// # Errors
    ///
    /// * If `path` isn't a path `--add-file` takes.
    pub fn new(path: &str, file: impl Into<PathBuf>) -> Result<Self, String> {
        let bad = || {
            format!(
                "--add-file {path}=...: PATH must be absolute, below the snapshot's root, with no empty, . or .. part and no / at its end"
            )
        };
        let rest = path.strip_prefix('/').ok_or_else(bad)?;
        if rest.is_empty()
            || path.contains('\0')
            || rest
                .split('/')
                .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(bad());
        }
        let file = file.into();
        if file.as_os_str().is_empty() {
            return Err(format!("--add-file {path}=: no FILE"));
        }
        Ok(Self {
            path: PathBuf::from(path),
            file,
        })
    }
}

impl FromStr for AddFile {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (path, file) = s
            .split_once('=')
            .ok_or_else(|| format!("--add-file {s}: not PATH=FILE"))?;
        Self::new(path, file)
    }
}

impl fmt::Display for AddFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.path.display(), self.file.display())
    }
}

#[serde_as]
#[cfg_attr(feature = "clap", derive(clap::Parser))]
#[cfg_attr(feature = "merge", derive(conflate::Merge))]
#[derive(Clone, Default, Debug, Deserialize, Serialize, Setters)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[setters(into)]
#[non_exhaustive]
/// Options for the `backup` command.
pub struct BackupOptions {
    /// Set filename to be used when backing up from stdin
    #[cfg_attr(
        feature = "clap",
        clap(long, value_name = "FILENAME", default_value = "stdin", value_hint = ValueHint::FilePath)
    )]
    #[cfg_attr(feature = "merge", merge(skip))]
    pub stdin_filename: String,

    /// Call the given command and use its output as stdin
    #[cfg_attr(feature = "clap", clap(long, value_name = "COMMAND"))]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::option::overwrite_none))]
    pub stdin_command: Option<CommandInput>,

    /// Manually set backup path in snapshot
    #[cfg_attr(feature = "clap", clap(long, value_name = "PATH", value_hint = ValueHint::DirPath))]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::option::overwrite_none))]
    pub as_path: Option<PathBuf>,

    /// Don't scan the backup source for its size - this disables ETA estimation for backup.
    #[cfg_attr(feature = "clap", clap(long))]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::bool::overwrite_false))]
    pub no_scan: bool,

    /// BackOtter: add the regular file FILE, read from outside the backed-up
    /// paths, at PATH in the snapshot, with FILE's own metadata (can be
    /// specified multiple times). PATH must be below the snapshot's path
    /// (after --as-path) and not in the backup; missing directories on its
    /// way are made with mode 0700.
    #[cfg_attr(feature = "clap", clap(long = "add-file", value_name = "PATH=FILE"))]
    #[serde_as(as = "Vec<DisplayFromStr>")]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::vec::append))]
    pub add_files: Vec<AddFile>,

    /// Dry-run mode: Don't write any data or snapshot
    #[cfg_attr(feature = "clap", clap(long))]
    #[cfg_attr(feature = "merge", merge(strategy = conflate::bool::overwrite_false))]
    pub dry_run: bool,

    #[cfg_attr(feature = "clap", clap(flatten))]
    #[serde(flatten)]
    /// Options how to use a parent snapshot
    pub parent_opts: ParentOptions,

    #[cfg_attr(feature = "clap", clap(flatten))]
    #[serde(flatten)]
    /// Options how to save entries from a local source
    pub ignore_save_opts: LocalSourceSaveOptions,

    #[cfg_attr(feature = "clap", clap(flatten))]
    #[serde(flatten)]
    /// excludes
    pub excludes: Excludes,

    #[cfg_attr(feature = "clap", clap(flatten))]
    #[serde(flatten)]
    /// Options how to filter from a local source
    pub ignore_filter_opts: LocalSourceFilterOptions,
}

/// Archive data, create a snapshot.
///
/// # Type Parameters
///
/// * `R` - The type of the indexed IDs (repository).
/// * `S` - The type of the backup source.
///
/// # Arguments
///
/// * `repo` - The repository to use
/// * `opts` - The backup options
/// * `src` - The source to backup
/// * `snap` - The snapshot with raw information
///
/// # Errors
///
/// * If sending the message to the raw packer fails.
/// * If converting the data length to u64 fails
/// * If sending the message to the raw packer fails.
/// * If the index file could not be serialized.
/// * If the time is not in the range of `Local::now()`
///
/// # Returns
///
/// The snapshot pointing to the backup'ed data.
pub(crate) fn archive<S, R>(
    repo: &Repository<R>,
    opts: &BackupOptions,
    src: &S,
    mut snap: SnapshotFile,
    backup_paths: &[PathBuf],
) -> RusticResult<SnapshotFile>
where
    R: IndexedIds,
    S: ReadSource + 'static,
    <S as ReadSource>::Open: Send,
    <S as ReadSource>::Iter: Send,
{
    let index = repo.index();

    let as_path = opts
        .as_path
        .as_ref()
        .map(|p| -> RusticResult<_> {
            Ok(p.parse_dot()
                .map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InvalidInput,
                        "Failed to parse dotted path `{path}`",
                        err,
                    )
                    .attach_context("path", p.display().to_string())
                })?
                .to_path_buf())
        })
        .transpose()?;

    let paths = as_path
        .as_ref()
        .map_or(backup_paths, |p| std::slice::from_ref(p));

    snap.paths.set_paths(paths).map_err(|err| {
        RusticError::with_source(
            ErrorKind::Internal,
            "Failed to set paths `{paths}` in snapshot.",
            err,
        )
        .attach_context(
            "paths",
            backup_paths
                .iter()
                .map(|p| p.display().to_string())
                .join(","),
        )
    })?;

    let (parent_ids, parent) = opts.parent_opts.get_parent(repo, &snap);
    if parent_ids.is_empty() {
        info!("using no parent");
    } else {
        info!("using parents {}", parent_ids.iter().join(", "));
        snap.parent = Some(parent_ids[0]);
        snap.parents = parent_ids;
    }

    // BackOtter: the files `--add-file` adds, checked before anything is
    // backed up.
    let added = added_files(src, &opts.add_files, paths)?;

    let be = DryRunBackend::new(repo.dbe().clone(), opts.dry_run);
    info!("starting to backup {backup_paths:?} ...");
    let archiver = Archiver::new(be, index, repo.config(), parent, snap)?;
    let p = repo.progress_bytes("backing up...");

    // BackOtter: no scan for the backup's size where listing a directory
    // moves its access time (no O_NOATIME) and the backup keeps real
    // access times (`--set-atime yes`): the scan would list directories
    // before the backup takes their metadata, as in BackOtter's restic.
    // With the default (atimes as mtimes) it scans, as stock rustic.
    let real_atimes = opts.ignore_save_opts.set_atime == Some(TimeOption::Yes);
    let scan_moves_atimes =
        osattrs::scan_moves_saved_atimes(real_atimes, osattrs::LISTING_KEEPS_ATIMES);
    if scan_moves_atimes && !opts.no_scan {
        debug!("no scan for the backup's size: it would move directories' access times");
    }
    let no_scan = opts.no_scan || scan_moves_atimes;
    archiver.archive(
        src,
        &backup_paths[0],
        as_path.as_ref(),
        opts.parent_opts.skip_if_unchanged,
        no_scan,
        added,
        &p,
    )
}

/// BackOtter: the files `adds` (`--add-file`) puts in a snapshot whose paths
/// are `roots`, from `src`: each PATH below one of `roots` (the deepest it is
/// below), none given twice or below another, each FILE a regular file.
///
/// # Errors
///
/// * If a PATH isn't below any of `roots`, is given twice, or is below
///   another.
/// * If `src` can't add files (stdin, a command's output).
/// * If a FILE can't be read, or isn't a regular file.
fn added_files<S: ReadSource>(
    src: &S,
    adds: &[AddFile],
    roots: &[PathBuf],
) -> RusticResult<AddedFiles<S::Open>> {
    if adds.is_empty() {
        return Ok(AddedFiles::default());
    }
    let refuse = |guidance: &'static str, path: &Path| {
        RusticError::new(ErrorKind::InvalidInput, guidance)
            .attach_context("path", path.display().to_string())
    };
    if cfg!(windows) {
        return Err(refuse(
            "--add-file `{path}`: not on Windows.",
            &adds[0].path,
        ));
    }
    let mut sorted: Vec<&AddFile> = adds.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    for pair in sorted.windows(2) {
        if pair[1].path.starts_with(&pair[0].path) {
            return Err(refuse(
                "--add-file `{path}`: given twice, or below another --add-file's PATH.",
                &pair[1].path,
            ));
        }
    }
    let mut added = Vec::with_capacity(adds.len());
    for add in sorted {
        let root = roots
            .iter()
            .filter(|root| add.path.starts_with(root) && add.path != **root)
            .max_by_key(|root| root.components().count())
            .ok_or_else(|| {
                refuse(
                    "--add-file `{path}`: not below the snapshot's paths (after --as-path).",
                    &add.path,
                )
                .attach_context(
                    "paths",
                    roots.iter().map(|p| p.display().to_string()).join(","),
                )
            })?;
        let name = add
            .path
            .file_name()
            .ok_or_else(|| refuse("--add-file `{path}`: no file name.", &add.path))?;
        let (node, open) = src.added_file(&add.file, name).ok_or_else(|| {
            refuse(
                "--add-file `{path}`: only a backup of local paths takes it, not stdin or a command's output.",
                &add.path,
            )
        })??;
        debug!(
            "adding {} at {} (below {})",
            add.file.display(),
            add.path.display(),
            root.display()
        );
        added.push((add.path.clone(), root.clone(), node, open));
    }
    Ok(AddedFiles::new(added))
}

/// Backup data, create a snapshot.
///
/// # Type Parameters
///
/// * `R` - The type of the indexed IDs (repository).
///
/// # Arguments
///
/// * `repo` - The repository to use
/// * `opts` - The backup options
/// * `source` - The source to backup
/// * `snap` - The snapshot with raw information
///
/// # Errors
///
/// * If sending the message to the raw packer fails.
/// * If converting the data length to u64 fails
/// * If sending the message to the raw packer fails.
/// * If the index file could not be serialized.
/// * If the time is not in the range of `Local::now()`
///
/// # Returns
///
/// The snapshot pointing to the backup'ed data.
pub(crate) fn backup<R: IndexedIds>(
    repo: &Repository<R>,
    opts: &BackupOptions,
    source: &PathList,
    snap: SnapshotFile,
) -> RusticResult<SnapshotFile> {
    let backup_stdin = PathList::from_string("-")?;

    let snap = if *source == backup_stdin {
        let path = PathBuf::from(&opts.stdin_filename);
        let backup_paths = vec![path.clone()];
        // for stdin, use no parent
        let mut opts = opts.clone();
        opts.parent_opts.force = true;
        if let Some(command) = &opts.stdin_command {
            let src = ChildStdoutSource::new(command, path)?;
            let res = archive(repo, &opts, &src, snap, &backup_paths)?;
            src.finish()?;
            res
        } else {
            let src = StdinSource::new(path);
            archive(repo, &opts, &src, snap, &backup_paths)?
        }
    } else {
        let backup_path = source.paths();
        let src = LocalSource::new(
            opts.ignore_save_opts,
            &opts.excludes,
            &opts.ignore_filter_opts,
            &backup_path,
        )?;
        archive(repo, opts, &src, snap, &backup_path)?
    };

    Ok(snap)
}
