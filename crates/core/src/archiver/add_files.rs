//! BackOtter: `backup --add-file PATH=FILE`: files from outside the backed-up
//! paths, put in the snapshot at the paths given, merged into the stream of
//! entries the archiver builds its trees from.
//!
//! PATH is a path in the snapshot (after `--as-path`), below one of its
//! paths. The directories between that path and PATH that the backup has
//! not are made (mode 0700, owned and timed as the first FILE below them,
//! by PATH). One the backup has must be a directory, and PATH itself must
//! not be in the backup: the backup fails if either is, before its snapshot
//! is saved. What the excludes left out isn't in the backup.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsStr,
    iter::Peekable,
    path::{Path, PathBuf},
    sync::Mutex,
};

use crate::{
    backend::{
        ReadSourceOpen,
        node::{Metadata, Node, NodeType},
    },
    error::{ErrorKind, RusticError, RusticResult},
};

/// Go's `os.ModeDir | 0700`, the mode of a directory `--add-file` makes, as
/// restic stores a directory's mode.
pub(crate) const ADDED_DIR_MODE: u32 = (1 << 31) | 0o700;

/// The opener of an entry: one the source gave, or a file `--add-file`
/// adds, which is always read (never taken from the parent snapshot).
#[derive(Debug)]
pub(crate) enum Opened<O> {
    /// An entry of the source.
    Source(O),
    /// A file `--add-file` adds.
    Added(O),
}

impl<O: ReadSourceOpen> ReadSourceOpen for Opened<O> {
    type Reader = O::Reader;

    fn open(self) -> RusticResult<Self::Reader> {
        match self {
            Self::Source(o) | Self::Added(o) => o.open(),
        }
    }
}

/// One entry the archiver adds: a directory `--add-file` makes, or a file
/// it adds.
#[derive(Debug)]
struct AddedEntry<O> {
    /// Its path in the snapshot, by which it is merged.
    key: PathBuf,
    /// The item as the archiver's stream has it: a directory's own path, a
    /// file's directory.
    item: (PathBuf, Node, Option<O>),
}

/// The files `--add-file` adds, and the directories it makes for them.
#[derive(Debug)]
pub(crate) struct AddedFiles<O> {
    /// What is still to be merged, by path.
    entries: VecDeque<AddedEntry<O>>,
    /// The files' paths: none may be in the backup.
    files: BTreeSet<PathBuf>,
    /// The directories on the files' ways, from the snapshot path each is
    /// below: where the backup has one, it must be a directory.
    dirs: BTreeSet<PathBuf>,
}

impl<O> Default for AddedFiles<O> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            files: BTreeSet::new(),
            dirs: BTreeSet::new(),
        }
    }
}

impl<O> AddedFiles<O> {
    /// The files `added` gives: each its path in the snapshot, the snapshot
    /// path it is below, its node (named) and its opener. The paths are
    /// checked already: none is another's, or below another's.
    pub(crate) fn new(mut added: Vec<(PathBuf, PathBuf, Node, O)>) -> Self {
        added.sort_by(|a, b| a.0.cmp(&b.0));
        let mut files = BTreeSet::new();
        let mut dirs = BTreeSet::new();
        let mut entries = BTreeMap::new();
        for (path, root, node, open) in added {
            for dir in path.ancestors().skip(1) {
                if !dir.starts_with(&root) {
                    break;
                }
                _ = dirs.insert(dir.to_path_buf());
                if dir == root || entries.contains_key(dir) {
                    continue;
                }
                // The first file below it, by path, gives its owner and times.
                let name = dir.file_name().unwrap_or_else(|| OsStr::new(""));
                _ = entries.insert(
                    dir.to_path_buf(),
                    (dir.to_path_buf(), added_dir_node(name, &node), None),
                );
            }
            let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
            _ = files.insert(path.clone());
            _ = entries.insert(path, (parent, node, Some(open)));
        }
        Self {
            entries: entries
                .into_iter()
                .map(|(key, item)| AddedEntry { key, item })
                .collect(),
            files,
            dirs,
        }
    }

    /// Whether it adds nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// The node of a directory `--add-file` makes, named `name`: mode 0700, the
/// owner (IDs and names) of `file`'s node, and its modification time as
/// each of its times.
pub(crate) fn added_dir_node(name: &OsStr, file: &Node) -> Node {
    let meta = Metadata {
        mode: Some(ADDED_DIR_MODE),
        mtime: file.meta.mtime,
        atime: file.meta.mtime,
        ctime: file.meta.mtime,
        uid: file.meta.uid,
        gid: file.meta.gid,
        user: file.meta.user.clone(),
        group: file.meta.group.clone(),
        ..Default::default()
    };
    Node::new_node(name, NodeType::Dir, meta)
}

/// The path in the snapshot of an item of the archiver's stream.
fn key<O>(item: &(PathBuf, Node, O)) -> PathBuf {
    if item.1.is_dir() {
        item.0.clone()
    } else {
        item.0.join(item.1.name())
    }
}

/// The archiver's stream of entries (in path order, as the walk gives them),
/// with the files `--add-file` adds, and the directories it makes, merged in
/// at their places. A conflict (a file's path in the backup, or a directory
/// on its way that is something else there) ends the stream, its error in
/// `error`.
pub(crate) struct WithAdded<'a, I: Iterator, O> {
    /// The source's stream.
    iter: Peekable<I>,
    /// What is still to be added.
    added: AddedFiles<O>,
    /// Where a conflict's error goes.
    error: &'a Mutex<Option<Box<RusticError>>>,
    /// Whether a conflict ended the stream.
    failed: bool,
}

impl<I: Iterator, O> std::fmt::Debug for WithAdded<'_, I, O> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WithAdded")
            .field("files", &self.added.files)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl<'a, I, O> WithAdded<'a, I, O>
where
    I: Iterator<Item = (PathBuf, Node, Option<O>)>,
{
    /// `iter` with `added` merged in; a conflict's error goes in `error`.
    pub(crate) fn new(
        iter: I,
        added: AddedFiles<O>,
        error: &'a Mutex<Option<Box<RusticError>>>,
    ) -> Self {
        Self {
            iter: iter.peekable(),
            added,
            error,
            failed: false,
        }
    }

    fn fail(
        &mut self,
        path: &Path,
        guidance: &'static str,
    ) -> Option<(PathBuf, Node, Option<Opened<O>>)> {
        let err = RusticError::new(ErrorKind::InvalidInput, guidance)
            .attach_context("path", path.display().to_string());
        _ = self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(err);
        self.failed = true;
        None
    }
}

impl<I, O> Iterator for WithAdded<'_, I, O>
where
    I: Iterator<Item = (PathBuf, Node, Option<O>)>,
{
    type Item = (PathBuf, Node, Option<Opened<O>>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        if self.added.is_empty() {
            return self
                .iter
                .next()
                .map(|(path, node, open)| (path, node, open.map(Opened::Source)));
        }
        let order = match (self.added.entries.front(), self.iter.peek()) {
            (None, None) => return None,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(added), Some(item)) => added.key.cmp(&key(item)),
        };
        if order == Ordering::Less {
            let (path, node, open) = self.added.entries.pop_front()?.item;
            return Some((path, node, open.map(Opened::Added)));
        }
        let item = self.iter.next()?;
        let path = key(&item);
        if self.added.files.contains(&path) {
            return self.fail(
                &path,
                "--add-file: `{path}` is in the backup already: give a path that isn't, or exclude it.",
            );
        }
        if self.added.dirs.contains(&path) && !item.1.is_dir() {
            return self.fail(
                &path,
                "--add-file: `{path}`, on the way to a file it adds, is in the backup and isn't a directory.",
            );
        }
        if order == Ordering::Equal {
            // The backup has the directory: its own node, not ours.
            _ = self.added.entries.pop_front();
        }
        let (path, node, open) = item;
        Some((path, node, open.map(Opened::Source)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(p: &str) -> (PathBuf, Node, Option<u8>) {
        let path = PathBuf::from(p);
        let node = Node::new_node(
            path.file_name().unwrap(),
            NodeType::Dir,
            Metadata::default(),
        );
        (path, node, None)
    }

    fn file(p: &str, n: u8) -> (PathBuf, Node, Option<u8>) {
        let path = PathBuf::from(p);
        let node = Node::new_node(
            path.file_name().unwrap(),
            NodeType::File,
            Metadata::default(),
        );
        (path.parent().unwrap().to_path_buf(), node, Some(n))
    }

    fn added(p: &str, root: &str, n: u8) -> (PathBuf, PathBuf, Node, u8) {
        let path = PathBuf::from(p);
        let meta = Metadata {
            mode: Some(0o600),
            uid: Some(0),
            gid: Some(0),
            user: Some("root".into()),
            group: Some("wheel".into()),
            mtime: Some("2026-12-07T10:00:00Z".parse().unwrap()),
            ..Default::default()
        };
        let node = Node::new_node(path.file_name().unwrap(), NodeType::File, meta);
        (path, PathBuf::from(root), node, n)
    }

    /// The merged stream: each item's path in the snapshot, `+` before an
    /// added file's or a made directory's, `/` after a directory's.
    fn merged(
        stream: Vec<(PathBuf, Node, Option<u8>)>,
        adds: Vec<(PathBuf, PathBuf, Node, u8)>,
    ) -> (Vec<String>, Option<String>) {
        let error = Mutex::new(None);
        let out = WithAdded::new(stream.into_iter(), AddedFiles::new(adds), &error)
            .map(|item| {
                let made = match &item.2 {
                    Some(Opened::Added(_)) => true,
                    Some(Opened::Source(_)) => false,
                    None => item.1.meta.mode == Some(ADDED_DIR_MODE),
                };
                let path = key(&item);
                format!(
                    "{}{}{}",
                    if made { "+" } else { "" },
                    path.display(),
                    if item.1.is_dir() { "/" } else { "" }
                )
            })
            .collect();
        let err = error
            .into_inner()
            .unwrap()
            .map(|e| e.context_value("path").unwrap().to_string());
        (out, err)
    }

    #[test]
    fn added_at_their_places_with_their_dirs() {
        let stream = vec![
            dir("/a"),
            file("/a/z", 1),
            file("/b", 2),
            dir("/c"),
            file("/c/d", 3),
        ];
        let adds = vec![
            added("/.bko-holt/system.json", "/", 9),
            added("/.bko-holt/luks-headers/h1.img", "/", 8),
            added("/a/m", "/", 7),
            added("/zz", "/", 6),
        ];
        let (out, err) = merged(stream, adds);
        assert_eq!(err, None);
        assert_eq!(
            out,
            [
                "+/.bko-holt/",
                "+/.bko-holt/luks-headers/",
                "+/.bko-holt/luks-headers/h1.img",
                "+/.bko-holt/system.json",
                "/a/",
                "+/a/m",
                "/a/z",
                "/b",
                "/c/",
                "/c/d",
                "+/zz",
            ]
        );
    }

    #[test]
    fn a_dir_the_backup_has_is_its_own() {
        let mut stream = vec![dir("/a"), dir("/a/b"), file("/a/b/c", 1)];
        stream[1].1.meta.mode = Some(0o755);
        let (out, err) = merged(stream, vec![added("/a/b/new", "/a", 2)]);
        assert_eq!(err, None);
        assert_eq!(out, ["/a/", "/a/b/", "/a/b/c", "+/a/b/new"]);
    }

    #[test]
    fn made_dirs_take_the_first_file_s_owner_and_time() {
        let adds = vec![added("/x/y/f", "/", 1)];
        let mut added = AddedFiles::new(adds);
        let x = added.entries.pop_front().unwrap();
        assert_eq!(x.key, Path::new("/x"));
        let meta = &x.item.1.meta;
        assert_eq!(meta.mode, Some(ADDED_DIR_MODE));
        assert_eq!((meta.uid, meta.gid), (Some(0), Some(0)));
        assert_eq!(meta.user.as_deref(), Some("root"));
        assert_eq!(meta.group.as_deref(), Some("wheel"));
        assert_eq!(meta.mtime, meta.atime);
        assert_eq!(meta.mtime, meta.ctime);
        assert!(meta.mtime.is_some());
    }

    #[test]
    fn a_path_in_the_backup_is_refused() {
        let stream = vec![dir("/a"), file("/a/f", 1), file("/a/g", 2)];
        let (out, err) = merged(stream, vec![added("/a/f", "/", 3)]);
        assert_eq!(err.as_deref(), Some("/a/f"));
        assert_eq!(out, ["/a/"]);
    }

    #[test]
    fn a_dir_in_the_backup_at_the_path_is_refused() {
        let stream = vec![dir("/a"), file("/a/f", 1)];
        let (_, err) = merged(stream, vec![added("/a", "/", 3)]);
        assert_eq!(err.as_deref(), Some("/a"));
    }

    #[test]
    fn a_file_on_the_way_is_refused() {
        let stream = vec![file("/a", 1)];
        let (_, err) = merged(stream, vec![added("/a/f", "/", 3)]);
        assert_eq!(err.as_deref(), Some("/a"));
    }

    #[test]
    fn the_root_must_be_a_directory() {
        // A backup of one file, /r, with --add-file /r/f.
        let stream = vec![file("/r", 1)];
        let (_, err) = merged(stream, vec![added("/r/f", "/r", 3)]);
        assert_eq!(err.as_deref(), Some("/r"));
    }

    #[test]
    fn nothing_added_passes_through() {
        let stream = vec![dir("/a"), file("/a/f", 1)];
        let (out, err) = merged(stream, vec![]);
        assert_eq!(err, None);
        assert_eq!(out, ["/a/", "/a/f"]);
    }
}
