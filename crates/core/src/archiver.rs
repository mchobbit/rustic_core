pub(crate) mod add_files;
pub(crate) mod file_archiver;
pub(crate) mod parent;
pub(crate) mod tree;
pub(crate) mod tree_archiver;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::scope;

use jiff::Zoned;
use log::warn;
use pariter::IteratorExt;

use crate::{
    Progress,
    archiver::{
        add_files::{AddedFiles, Opened, WithAdded},
        file_archiver::FileArchiver,
        parent::{Parent, ParentResult},
        tree::{TreeIterator, TreeType},
        tree_archiver::TreeArchiver,
    },
    backend::{ReadSource, ReadSourceEntry, decrypt::DecryptFullBackend, node::Node},
    blob::BlobType,
    error::{RusticError, RusticResult},
    index::{
        ReadGlobalIndex,
        indexer::{Indexer, SharedIndexer},
    },
    repofile::{configfile::ConfigFile, snapshotfile::SnapshotFile},
};

/// Report a source-file error, count it, and continue the backup.
fn report_source_error(p: &Progress, errors: &AtomicU64, during: &'static str, err: &RusticError) {
    _ = errors.fetch_add(1, Ordering::Relaxed);
    p.error(err.context_value("path"), during, &err.display_log());
}

#[derive(thiserror::Error, Debug, displaydoc::Display)]
/// Tree stack empty
pub struct TreeStackEmptyError;

/// The `Archiver` is responsible for archiving files and trees.
/// It will read the file, chunk it, and write the chunks to the backend.
///
/// # Type Parameters
///
/// * `BE` - The backend type.
/// * `I` - The index to read from.
#[allow(missing_debug_implementations)]
#[allow(clippy::struct_field_names)]
pub struct Archiver<'a, BE: DecryptFullBackend, I: ReadGlobalIndex> {
    /// The `FileArchiver` is responsible for archiving files.
    file_archiver: FileArchiver<'a, BE, I>,

    /// The `TreeArchiver` is responsible for archiving trees.
    tree_archiver: TreeArchiver<'a, BE, I>,

    /// The parent snapshot to use.
    parent: Parent,

    /// The `SharedIndexer` is used to index the data.
    indexer: SharedIndexer<BE>,

    /// The backend to write to.
    be: BE,

    /// The backend to write to.
    index: &'a I,

    /// The `SnapshotFile` to write to.
    snap: SnapshotFile,
}

impl<'a, BE: DecryptFullBackend, I: ReadGlobalIndex> Archiver<'a, BE, I> {
    /// Creates a new `Archiver`.
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to write to.
    /// * `index` - The index to read from.
    /// * `config` - The config file.
    /// * `parent` - The parent snapshot to use.
    /// * `snap` - The `SnapshotFile` to write to.
    ///
    /// # Errors
    ///
    /// * If sending the message to the raw packer fails.
    /// * If converting the data length to u64 fails
    pub fn new(
        be: BE,
        index: &'a I,
        config: &ConfigFile,
        parent: Parent,
        mut snap: SnapshotFile,
    ) -> RusticResult<Self> {
        let indexer = Indexer::new(be.clone()).into_shared();
        let mut summary = snap.summary.take().unwrap_or_default();
        summary.backup_start = Zoned::now();

        let file_archiver = FileArchiver::new(be.clone(), index, indexer.clone(), config)?;
        let tree_archiver = TreeArchiver::new(be.clone(), index, indexer.clone(), config, summary)?;

        Ok(Self {
            file_archiver,
            tree_archiver,
            parent,
            indexer,
            be,
            index,
            snap,
        })
    }

    /// Archives the given source.
    ///
    /// This will archive all files and trees in the given source.
    ///
    /// # Type Parameters
    ///
    /// * `R` - The type of the source.
    ///
    /// # Arguments
    ///
    /// * `index` - The index to read from.
    /// * `src` - The source to archive.
    /// * `backup_path` - The path to the backup.
    /// * `as_path` - The path to archive the backup as.
    /// * `skip_identical_parent` - skip saving of snapshot if tree is identical to parent tree.
    /// * `added` - BackOtter: the files `--add-file` adds, merged in at their
    ///   paths in the snapshot. An added file is always read, never taken
    ///   from the parent snapshot (counted as new).
    /// * `p` - The progress bar.
    ///
    /// # Errors
    ///
    /// * If sending the message to the raw packer fails.
    /// * If the index file could not be serialized.
    /// * If the time is not in the range of `Local::now()`.
    /// * BackOtter: if an added path conflicts with the backup (it is in the
    ///   backup, or a directory on its way is something else there), or an
    ///   added file can't be read: no snapshot is saved.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_lines)]
    pub(crate) fn archive<R>(
        mut self,
        src: &R,
        backup_path: &Path,
        as_path: Option<&PathBuf>,
        skip_identical_parent: bool,
        no_scan: bool,
        added: AddedFiles<R::Open>,
        p: &Progress,
    ) -> RusticResult<SnapshotFile>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        let error_count = AtomicU64::new(0);
        // BackOtter: a conflict of `--add-file`'s, which ends the stream.
        let added_error = Mutex::new(None);

        // BackOtter: entries the archiver itself left out (walker, parent and
        // file archiver errors, each warned about), toward
        // `SnapshotSummary::items_incomplete`; atomic, as the closures may
        // run on other threads.
        let dropped = AtomicU64::new(0);
        scope(|s| -> RusticResult<_> {
            // determine backup size in parallel to running backup
            let src_size_handle = s.spawn(|| {
                // BackOtter: `no_scan` too where the scan would move the
                // access times the backup keeps (backup.rs).
                if !no_scan && !p.is_hidden() {
                    match src.size() {
                        Ok(Some(size)) => p.set_length(size),
                        Ok(None) => {}
                        Err(err) => warn!("error determining backup size: {}", err.display_log()),
                    }
                }
            });

            // filter out errors and handle as_path
            let iter = src.entries().filter_map(|item| match item {
                Err(err) => {
                    report_source_error(p, &error_count, "scan", &err);
                    _ = dropped.fetch_add(1, Ordering::Relaxed);
                    None
                }
                Ok(ReadSourceEntry { path, node, open }) => {
                    let mut node = node; // BackOtter: renamed below
                    let is_backup_path = path == backup_path;
                    let snapshot_path = if let Some(as_path) = as_path {
                        as_path
                            .clone()
                            .join(path.strip_prefix(backup_path).unwrap())
                    } else {
                        path
                    };
                    // BackOtter: the directory backed up itself, which
                    // LocalSourceWalker keeps for its metadata, goes by the
                    // name it's saved as ("--as-path"), and has no node
                    // where that is the snapshot's root ("--as-path /").
                    if is_backup_path && node.is_dir() {
                        let name = snapshot_path.file_name()?;
                        node = Node::new_node(name, node.node_type, node.meta);
                    }
                    Some(if node.is_dir() {
                        (snapshot_path, node, open)
                    } else {
                        (
                            snapshot_path
                                .parent()
                                .expect("file path should have a parent!")
                                .to_path_buf(),
                            node,
                            open,
                        )
                    })
                }
            });
            // BackOtter: the files `--add-file` adds, at their places.
            let iter = WithAdded::new(iter, added, &added_error);
            // handle beginning and ending of trees
            // BackOtter: the directories above the backed-up paths with their
            // own metadata, as restic stores them, where they are the
            // snapshot's paths (not "--as-path").
            let iter = TreeIterator::with_dir_nodes(iter, |path: &Path| {
                as_path.is_none().then(|| src.dir_node(path)).flatten()
            });

            // use parent snapshot
            iter.filter_map(
                |item| match self.parent.process(&self.be, self.index, item) {
                    Ok(item) => Some(item),
                    Err(err) => {
                        warn!("ignoring error reading parent snapshot: {err:?}");
                        _ = dropped.fetch_add(1, Ordering::Relaxed);
                        None
                    }
                },
            )
            // BackOtter: an added file is always read (counted as new), and
            // marked: one that can't be read fails the backup.
            .map(|item| match item {
                TreeType::Other((path, mut node, (open @ Some(Opened::Added(_)), _))) => {
                    node.content = None;
                    (
                        true,
                        TreeType::Other((path, node, (open, ParentResult::NotFound))),
                    )
                }
                item => (false, item),
            })
            // archive files in parallel
            .parallel_map_scoped(s, |(added, item)| {
                (added, self.file_archiver.process(item, p))
            })
            .readahead_scoped(s)
            .filter_map(|(added, item)| match item {
                Ok(item) => Some(Ok(item)),
                // BackOtter: no snapshot without a file `--add-file` adds
                // (a file of the backup's own is warned about, and left out).
                Err(err) if added => Some(Err(err.prepend_guidance_line(
                    "--add-file: a file it adds couldn't be read, so no snapshot is saved.",
                ))),
                Err(err) => {
                    report_source_error(p, &error_count, "archival", &err);
                    _ = dropped.fetch_add(1, Ordering::Relaxed);
                    None
                }
            })
            .try_for_each(|item| self.tree_archiver.add(item?))?;

            src_size_handle
                .join()
                .expect("Scoped Size Handler thread should not panic!");

            Ok(())
        })?;

        // BackOtter: no snapshot when an added file conflicted.
        if let Some(err) = added_error
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return Err(err);
        }

        // BackOtter: what the source left out of entries' metadata (it has
        // warned about each), and the parent trees that couldn't be loaded.
        let incomplete =
            dropped.load(Ordering::Relaxed) + self.parent.load_errors() + src.incomplete();

        let stats = self.file_archiver.finalize()?;
        let (id, mut summary) = self.tree_archiver.finalize(self.parent.tree_id())?;
        stats.apply(&mut summary, BlobType::Data);
        summary.error_count = error_count.load(Ordering::Relaxed);
        summary.items_incomplete = incomplete;
        self.snap.tree = id;

        self.indexer.write().unwrap().finalize()?;

        summary.finalize(&self.snap.time);
        self.snap.summary = Some(summary);

        if !skip_identical_parent || Some(self.snap.tree) != self.parent.tree_id() {
            let id = self.be.save_file(&self.snap)?;
            self.snap.id = id.into();
        }

        p.finish();
        Ok(self.snap)
    }
}
