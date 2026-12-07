//! BackOtter: `backup --add-file PATH=FILE` puts the regular file FILE, read
//! from outside the backed-up paths, at PATH in the snapshot, with FILE's
//! own metadata; the directories on its way that the backup hasn't are
//! made, mode 0700, owned and timed as the first FILE below them.

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::Result;
use filetime::{FileTime, set_file_mtime};
use rstest::rstest;

use rustic_core::{
    AddFile, BackupOptions, Excludes, ParentOptions, PathList, repofile::SnapshotFile,
};

use super::{RepoOpen, set_up_repo};

/// Go's `os.ModeDir | 0700`, as restic stores a directory's mode.
const MADE_DIR_MODE: u32 = (1 << 31) | 0o700;
/// 2026-12-07 10:00:00 UTC.
const MTIME: i64 = 1_796_637_600;

fn add(path: &str, file: &Path) -> AddFile {
    AddFile::new(path, file).unwrap()
}

/// A file outside the backup, mode 0640, modified at `mtime`.
fn outside(dir: &Path, name: &str, content: &str, mtime: i64) -> Result<PathBuf> {
    let p = dir.join(name);
    fs::write(&p, content)?;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o640))?;
    set_file_mtime(&p, FileTime::from_unix_time(mtime, 0))?;
    Ok(p)
}

fn source() -> Result<tempfile::TempDir> {
    let src = tempfile::tempdir()?;
    fs::write(src.path().join("a"), "a")?;
    fs::create_dir(src.path().join("d"))?;
    fs::write(src.path().join("d").join("x"), "x")?;
    Ok(src)
}

#[rstest]
#[cfg(not(windows))]
fn test_add_file_puts_files_at_their_paths(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let src = source()?;
    let out = tempfile::tempdir()?;
    let sys = outside(out.path(), "system.json", r#"{"system":1}"#, MTIME)?;
    let hdr = outside(out.path(), "h1.img", "header", MTIME + 3600)?;
    let new = outside(out.path(), "new", "new in d", MTIME)?;

    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default()
        .as_path(PathBuf::from("/"))
        .add_files(vec![
            add("/.bko-holt/system.json", &sys),
            add("/.bko-holt/luks-headers/h1.img", &hdr),
            add("/d/new", &new),
        ]);
    let paths = PathList::from_iter(Some(src.path().to_path_buf()));
    let snap = repo.backup(&opts, &paths, SnapshotFile::default())?;
    assert_eq!(snap.summary.as_ref().unwrap().files_new, 5);

    let repo = repo.to_indexed()?;
    let node = |p: &str| repo.node_from_snapshot_path(&format!("{}:{p}", snap.id), |_| true);
    let content = |p: &str| -> Result<String> {
        let mut buf = Vec::new();
        repo.dump(&node(p)?, &mut buf)?;
        Ok(String::from_utf8(buf)?)
    };
    assert_eq!(content(".bko-holt/system.json")?, r#"{"system":1}"#);
    assert_eq!(content(".bko-holt/luks-headers/h1.img")?, "header");
    assert_eq!(content("d/new")?, "new in d");
    assert_eq!(content("d/x")?, "x");
    assert_eq!(content("a")?, "a");

    // FILE's own metadata.
    let f = node(".bko-holt/system.json")?;
    let m = fs::metadata(&sys)?;
    assert_eq!(f.meta.mode, Some(0o640));
    assert_eq!(f.meta.mtime.map(jiff::Timestamp::as_second), Some(MTIME));
    assert_eq!(f.meta.uid, Some(m.uid()));
    assert_eq!(f.meta.gid, Some(m.gid()));

    // Made directories: 0700, the first file's owner (by PATH:
    // luks-headers/h1.img), its mtime as each of their times.
    for p in [".bko-holt", ".bko-holt/luks-headers"] {
        let d = node(p)?;
        assert!(d.is_dir(), "{p}");
        assert_eq!(d.meta.mode, Some(MADE_DIR_MODE), "{p}");
        for t in [d.meta.mtime, d.meta.atime, d.meta.ctime] {
            assert_eq!(t.map(jiff::Timestamp::as_second), Some(MTIME + 3600), "{p}");
        }
        assert_eq!((d.meta.uid, d.meta.gid), (f.meta.uid, f.meta.gid), "{p}");
        assert_eq!(
            (&d.meta.user, &d.meta.group),
            (&f.meta.user, &f.meta.group),
            "{p}"
        );
    }
    // A directory the backup has keeps its own.
    let d = node("d")?;
    assert_eq!(
        d.meta.mode.map(|m| m & 0o777),
        Some(fs::metadata(src.path().join("d"))?.mode() & 0o777)
    );
    assert_ne!(d.meta.mode, Some(MADE_DIR_MODE));

    // A second backup with that one as its parent reads the file again,
    // though its size and times are the same.
    fs::write(&sys, r#"{"system":2}"#)?;
    set_file_mtime(&sys, FileTime::from_unix_time(MTIME, 0))?;
    let repo = repo.to_indexed_ids()?;
    let opts2 = opts.parent_opts(
        ParentOptions::default()
            .ignore_ctime(true)
            .ignore_inode(true),
    );
    let snap2 = repo.backup(&opts2, &paths, SnapshotFile::default())?;
    assert_eq!(snap2.parent, Some(snap.id));
    let repo = repo.to_indexed()?;
    let node2 =
        repo.node_from_snapshot_path(&format!("{}:.bko-holt/system.json", snap2.id), |_| true)?;
    let mut buf = Vec::new();
    repo.dump(&node2, &mut buf)?;
    assert_eq!(String::from_utf8(buf)?, r#"{"system":2}"#);
    // ... and takes an unchanged file of the backup's from the parent.
    assert_eq!(snap2.summary.as_ref().unwrap().files_unmodified, 2);
    Ok(())
}

#[rstest]
#[cfg(not(windows))]
fn test_add_file_below_the_snapshot_path(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let src = source()?;
    let out = tempfile::tempdir()?;
    let sys = outside(out.path(), "system.json", "s", MTIME)?;
    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf()));

    // --as-path /sub: PATH below /sub only.
    let opts = BackupOptions::default()
        .as_path(PathBuf::from("/sub"))
        .add_files(vec![add("/sub/.bko-holt/system.json", &sys)]);
    let snap = repo.backup(&opts, &paths, SnapshotFile::default())?;
    let repo = repo.to_indexed()?;
    let n =
        repo.node_from_snapshot_path(&format!("{}:sub/.bko-holt/system.json", snap.id), |_| true)?;
    assert_eq!(n.meta.size, 1);

    let repo = repo.to_indexed_ids()?;
    for path in ["/.bko-holt/system.json", "/sub", "/subx/f"] {
        let opts = BackupOptions::default()
            .as_path(PathBuf::from("/sub"))
            .add_files(vec![add(path, &sys)]);
        let err = repo
            .backup(&opts, &paths, SnapshotFile::default())
            .unwrap_err();
        assert!(err.to_string().contains("not below"), "{path}: {err}");
    }
    Ok(())
}

#[rstest]
#[cfg(not(windows))]
fn test_add_file_refusals(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let src = source()?;
    let out = tempfile::tempdir()?;
    let sys = outside(out.path(), "system.json", "s", MTIME)?;
    let link = out.path().join("link");
    std::os::unix::fs::symlink(&sys, &link)?;
    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf()));
    let before = repo.get_all_snapshots()?.len();

    let none = out.path().join("none");
    let cases: Vec<(&str, Vec<AddFile>, &str)> = vec![
        (
            "in the backup",
            vec![add("/a", &sys)],
            "in the backup already",
        ),
        (
            "a file in a dir",
            vec![add("/d/x", &sys)],
            "in the backup already",
        ),
        (
            "a dir at PATH",
            vec![add("/d", &sys)],
            "in the backup already",
        ),
        (
            "a file on the way",
            vec![add("/a/f", &sys)],
            "isn't a directory",
        ),
        (
            "twice",
            vec![add("/n", &sys), add("/n", &sys)],
            "given twice",
        ),
        (
            "below another",
            vec![add("/n", &sys), add("/n/m", &sys)],
            "below another",
        ),
        ("a symlink", vec![add("/n", &link)], "isn't a regular file"),
        (
            "a directory",
            vec![add("/n", out.path())],
            "isn't a regular file",
        ),
        ("missing", vec![add("/n", &none)], "can't read"),
    ];
    for (name, adds, want) in cases {
        let opts = BackupOptions::default()
            .as_path(PathBuf::from("/"))
            .add_files(adds);
        let err = repo
            .backup(&opts, &paths, SnapshotFile::default())
            .unwrap_err();
        assert!(err.to_string().contains(want), "{name}: {err}");
    }
    // No snapshot was saved.
    assert_eq!(repo.get_all_snapshots()?.len(), before);

    // PATH=FILE's parsing.
    for bad in [
        "", "/a", "a=b", "/=b", "/a/=b", "//a=b", "/a//b=c", "/./a=b", "/a/..=b", "/a=",
    ] {
        assert!(bad.parse::<AddFile>().is_err(), "{bad:?}");
    }
    let a: AddFile = "/a=b=c".parse().unwrap();
    assert_eq!(
        (a.path.as_path(), a.file.as_path()),
        (Path::new("/a"), Path::new("b=c"))
    );
    assert_eq!(a.to_string(), "/a=b=c");
    Ok(())
}

#[rstest]
#[cfg(not(windows))]
fn test_add_file_where_the_excludes_left_one_out(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let src = source()?;
    fs::create_dir(src.path().join(".bko-holt"))?;
    fs::write(
        src.path().join(".bko-holt").join("system.json"),
        "an older backup's",
    )?;
    fs::write(src.path().join(".bko-holt").join("stray"), "left out too")?;
    let out = tempfile::tempdir()?;
    let sys = outside(out.path(), "system.json", "ours", MTIME)?;
    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf()));
    let opts = BackupOptions::default()
        .as_path(PathBuf::from("/"))
        .excludes(Excludes::default().globs(vec![format!("!{}/.bko-holt", src.path().display())]))
        .add_files(vec![add("/.bko-holt/system.json", &sys)]);
    let snap = repo.backup(&opts, &paths, SnapshotFile::default())?;
    let repo = repo.to_indexed()?;
    let n =
        repo.node_from_snapshot_path(&format!("{}:.bko-holt/system.json", snap.id), |_| true)?;
    let mut buf = Vec::new();
    repo.dump(&n, &mut buf)?;
    assert_eq!(buf, b"ours");
    assert!(
        repo.node_from_snapshot_path(&format!("{}:.bko-holt/stray", snap.id), |_| true)
            .is_err()
    );
    let d = repo.node_from_snapshot_path(&format!("{}:.bko-holt", snap.id), |_| true)?;
    assert_eq!(d.meta.mode, Some(MADE_DIR_MODE));
    Ok(())
}

/// An added FILE that can't be read when it is saved (it passed the checks
/// before the backup: its `lstat` is a regular file's) fails the backup, no
/// snapshot saved; a file of the backup's own that can't be read is only
/// warned about, and left out.  Not as root: root reads a file of mode 0.
#[rstest]
#[cfg(not(windows))]
fn test_add_file_unreadable_fails_the_backup(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let src = source()?;
    let out = tempfile::tempdir()?;
    let sys = outside(out.path(), "system.json", "s", MTIME)?;
    fs::set_permissions(&sys, fs::Permissions::from_mode(0o000))?;
    if fs::File::open(&sys).is_ok() {
        eprintln!("skipped: a file of mode 0 can be read here (root)");
        return Ok(());
    }
    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf()));
    let before = repo.get_all_snapshots()?.len();
    let opts = BackupOptions::default()
        .as_path(PathBuf::from("/"))
        .add_files(vec![add("/.bko-holt/system.json", &sys)]);
    let err = repo
        .backup(&opts, &paths, SnapshotFile::default())
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("--add-file: a file it adds couldn't be read"),
        "{err}"
    );
    assert_eq!(repo.get_all_snapshots()?.len(), before);

    // A file of the backup's own: warned about, left out, snapshot saved.
    fs::set_permissions(&sys, fs::Permissions::from_mode(0o640))?;
    fs::set_permissions(src.path().join("a"), fs::Permissions::from_mode(0o000))?;
    let snap = repo.backup(&opts, &paths, SnapshotFile::default())?;
    assert!(snap.summary.as_ref().unwrap().items_incomplete >= 1);
    let repo = repo.to_indexed()?;
    assert!(
        repo.node_from_snapshot_path(&format!("{}:a", snap.id), |_| true)
            .is_err()
    );
    let n =
        repo.node_from_snapshot_path(&format!("{}:.bko-holt/system.json", snap.id), |_| true)?;
    assert_eq!(n.meta.size, 1);
    Ok(())
}
