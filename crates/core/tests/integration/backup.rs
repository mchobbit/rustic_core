use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::Result;
use insta::Settings;
use pretty_assertions::assert_eq;
use rstest::rstest;

use rustic_core::{
    BackupOptions, CommandInput, Grouped, ParentOptions, PathList, SnapshotGroupCriterion,
    SnapshotOptions, StringList,
    repofile::{PackId, SnapshotFile},
};

use super::{
    RepoOpen, TestSource, assert_with_win, insta_node_redaction, insta_snapshotfile_redaction,
    set_up_repo, tar_gz_testdata,
};

#[rstest]
fn test_backup_with_tar_gz_passes(
    tar_gz_testdata: Result<TestSource>,
    set_up_repo: Result<RepoOpen>,
    insta_snapshotfile_redaction: Settings,
    insta_node_redaction: Settings,
) -> Result<()> {
    // uncomment for logging output
    // SimpleLogger::init(log::LevelFilter::Debug, Config::default())?;

    // Fixtures
    let (source, repo) = (tar_gz_testdata?, set_up_repo?.to_indexed_ids()?);

    let paths = &source.path_list();

    // we use as_path to not depend on the actual tempdir
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);

    // first backup
    let first_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;

    // We can also bind to scope ( https://docs.rs/insta/latest/insta/struct.Settings.html#method.bind_to_scope )
    // But I think that can get messy with a lot of tests, also checking which settings are currently applied
    // will be probably harder
    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-summary-first", &first_snapshot);
    });

    assert_eq!(first_snapshot.get_parents(), []);

    // tree of first backup
    // re-read index
    let repo = repo.to_indexed_ids()?;
    let tree = repo.node_from_path(first_snapshot.tree, Path::new("test/0/tests"))?;
    let tree: rustic_core::repofile::Tree = repo.get_tree(&tree.subtree.expect("Sub tree"))?;

    insta_node_redaction.bind(|| {
        assert_with_win("backup-tar-tree", tree);
    });

    // get all snapshots and check them
    let all_snapshots = repo.get_all_snapshots()?;
    assert_eq!(vec![first_snapshot.clone()], all_snapshots);
    // save list of pack files
    let packs1: Vec<PackId> = repo.list()?.collect();

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // second backup
    let second_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-summary-second", &second_snapshot);
    });

    assert_eq!(second_snapshot.get_parents(), &[first_snapshot.id]);
    assert_eq!(first_snapshot.tree, second_snapshot.tree);

    // pack files should be unchanged
    let packs2: Vec<_> = repo.list()?.collect();
    assert_eq!(packs1, packs2);

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // third backup with tags and explicitly given parent
    let snap = SnapshotOptions::default()
        .tags([StringList::from_str("a,b")?])
        .to_snapshot()?;
    let opts =
        opts.parent_opts(ParentOptions::default().parents(vec![second_snapshot.id.to_string()]));
    let third_snapshot = repo.backup(&opts, paths, snap)?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-summary-third", &third_snapshot);
    });
    assert_eq!(third_snapshot.get_parents(), &[second_snapshot.id]);
    assert_eq!(third_snapshot.tree, second_snapshot.tree);

    // get all snapshots and check them
    let mut all_snapshots = repo.get_all_snapshots()?;
    all_snapshots.sort_unstable();
    assert_eq!(
        vec![first_snapshot.clone(), second_snapshot, third_snapshot],
        all_snapshots
    );

    // pack files should be unchanged
    let packs2: Vec<_> = repo.list()?.collect();
    assert_eq!(packs1, packs2);
    let packs3: Vec<_> = repo.list()?.collect();
    assert_eq!(packs1, packs3);

    // Check if snapshots can be retrieved
    let mut ids: Vec<_> = all_snapshots.iter().map(|sn| sn.id.to_string()).collect();
    let snaps = repo.get_snapshots(&ids)?;
    assert_eq!(snaps, all_snapshots);

    // reverse order and add duplicate snapshot - test if update_snapshots works as expected
    all_snapshots.reverse();
    all_snapshots.push(first_snapshot.clone());
    ids.reverse();
    ids.push(first_snapshot.id.to_string());
    let snaps = repo.update_snapshots(snaps, &ids)?;
    assert_eq!(snaps, all_snapshots);

    // get snapshot group
    let group_by = SnapshotGroupCriterion::new().tags(true);
    let mut snapshots = repo.get_all_snapshots()?;

    // sort to get unique result
    snapshots.sort();

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win(
            "backup-tar-groups",
            Grouped::from_items(snapshots, group_by).groups,
        );
    });

    // filter snapshots by tag
    let filter = |snap: &SnapshotFile| snap.tags.contains("a");
    let snaps = repo.get_matching_snapshots(filter)?;
    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-matching-snaps", &snaps);
    });

    Ok(())
}

#[rstest]
fn test_backup_dry_run_with_tar_gz_passes(
    tar_gz_testdata: Result<TestSource>,
    set_up_repo: Result<RepoOpen>,
    insta_snapshotfile_redaction: Settings,
    insta_node_redaction: Settings,
) -> Result<()> {
    // Fixtures
    let (source, repo) = (tar_gz_testdata?, set_up_repo?.to_indexed_ids()?);

    let paths = &source.path_list();

    // we use as_path to not depend on the actual tempdir
    let opts = BackupOptions::default()
        .as_path(PathBuf::from_str("test")?)
        .dry_run(true);

    // dry-run backup
    let snap_dry_run = repo.backup(&opts, paths, SnapshotFile::default())?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("dryrun-tar-summary-first", &snap_dry_run);
    });

    // check that repo is still empty
    let snaps = repo.get_all_snapshots()?;
    assert_eq!(snaps.len(), 0);
    assert_eq!(repo.list::<PackId>()?.count(), 0);
    assert_eq!(repo.list::<PackId>()?.count(), 0);

    // first real backup
    let opts = opts.dry_run(false);
    let first_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;
    assert_eq!(snap_dry_run.tree, first_snapshot.tree);
    let packs: Vec<_> = repo.list::<PackId>()?.collect();

    // tree of first backup
    // re-read index
    let repo = repo.to_indexed_ids()?;
    let tree = repo.node_from_path(first_snapshot.tree, Path::new("test/0/tests"))?;
    let tree = repo.get_tree(&tree.subtree.expect("Sub tree"))?;

    insta_node_redaction.bind(|| {
        assert_with_win("dryrun-tar-tree", tree);
    });

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // second dry-run backup
    let opts = opts.dry_run(true);
    let snap_dry_run = repo.backup(&opts, paths, SnapshotFile::default())?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("dryrun-tar-summary-second", &snap_dry_run);
    });

    // check that no data has been added
    let snaps = repo.get_all_snapshots()?;
    assert_eq!(snaps, vec![first_snapshot]);
    let packs_dry_run: Vec<PackId> = repo.list()?.collect();
    assert_eq!(packs_dry_run, packs);

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // second real backup
    let opts = opts.dry_run(false);
    let second_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;
    assert_eq!(snap_dry_run.tree, second_snapshot.tree);
    Ok(())
}

#[rstest]
fn test_backup_stdin_command(
    set_up_repo: Result<RepoOpen>,
    insta_snapshotfile_redaction: Settings,
) -> Result<()> {
    // Fixtures
    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_string("-")?;

    let cmd: CommandInput = "echo test".parse()?;
    let opts = BackupOptions::default()
        .stdin_filename("test")
        .stdin_command(cmd);
    // backup data from cmd
    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;
    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("stdin-command-summary", &snapshot);
    });

    // re-read index
    let repo = repo.to_indexed()?;

    // check content
    let node = repo.node_from_snapshot_path("latest:test", |_| true)?;
    let mut content = Vec::new();
    repo.dump(&node, &mut content)?;
    assert_eq!(content, b"test\n");
    // BackOtter: the size is the bytes read, as restic records it
    assert_eq!(node.meta.size, 5);
    Ok(())
}

#[cfg(not(any(windows, target_os = "openbsd")))]
#[rstest]
fn test_backup_excludes_xattr_entries(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::ffi::OsStr;
    use std::fs;

    use rustic_core::{
        LocalSourceFilterOptions, LsOptions, RusticResult,
        repofile::{Metadata, Node, NodeType},
    };

    if !xattr::SUPPORTED_PLATFORM {
        return Ok(());
    }

    let tmp = tempfile::tempdir()?;
    let base = tmp.path();

    fs::write(base.join("keep.txt"), "keep")?;
    fs::create_dir(base.join("keep-dir"))?;
    fs::write(base.join("keep-dir").join("nested.txt"), "nested")?;

    let exclude_file = base.join("exclude.txt");
    fs::write(&exclude_file, "excluded")?;
    xattr::set(&exclude_file, "user.rustic_test_exclude", b"")?;

    let exclude_dir = base.join("exclude-dir");
    fs::create_dir(&exclude_dir)?;
    fs::write(exclude_dir.join("nested.txt"), "nested-excluded")?;
    xattr::set(&exclude_dir, "user.rustic_test_exclude", b"")?;

    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(base.to_path_buf()));

    let filter_opts = LocalSourceFilterOptions::default()
        .exclude_if_xattr(vec!["user.rustic_test_exclude".to_string()]);
    let opts = BackupOptions::default()
        .as_path(PathBuf::from("test"))
        .ignore_filter_opts(filter_opts);

    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed_ids()?;
    let mut root_node = Node::new_node(OsStr::new(""), NodeType::Dir, Metadata::default());
    root_node.subtree = Some(snapshot.tree);

    let mut paths: Vec<PathBuf> = repo
        .ls(&root_node, &LsOptions::default())?
        .collect::<RusticResult<Vec<_>>>()?
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    paths.sort();

    assert_with_win("backup-exclude-xattr", &paths);

    Ok(())
}

#[cfg(unix)]
#[rstest]
fn test_backup_unreadable_file_sets_error_count(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    fs::write(base.join("ok.txt"), "ok")?;
    let secret = base.join("secret.txt");
    fs::write(&secret, "secret")?;
    fs::set_permissions(&secret, Permissions::from_mode(0o000))?;

    if File::open(&secret).is_ok() {
        // e.g. running as root; mode bits are not enforced
        return Ok(());
    }

    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(base.to_path_buf()));
    let opts = BackupOptions::default().as_path(PathBuf::from("test"));
    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let summary = snapshot.summary.as_ref().expect("backup sets a summary");
    assert!(
        summary.error_count >= 1,
        "expected at least one source-file error, got {}",
        summary.error_count
    );
    assert_ne!(snapshot.id, SnapshotFile::default().id);
    assert!(summary.total_files_processed >= 1);

    let loaded = repo.get_snapshot_from_str(&snapshot.id.to_string(), |_| true)?;
    assert_eq!(
        loaded.summary.as_ref().map(|s| s.error_count),
        Some(summary.error_count),
        "error_count should be persisted in the snapshot file when non-zero"
    );

    Ok(())
}

/// BackOtter: a backup with `--set-atime yes` (as BackOtter runs it) keeps
/// each file's and directory's access time, and leaves them as they were in
/// the source (on Linux, where it can read them without updating them). By
/// default, as in stock rustic, the atime stored is the mtime.
#[rstest]
#[cfg(not(windows))]
fn test_backup_keeps_access_times(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use filetime::{FileTime, set_file_atime};
    use rustic_core::{LocalSourceSaveOptions, TimeOption};

    let source = tempfile::tempdir()?;
    let dir = source.path().join("dir");
    std::fs::create_dir(&dir)?;
    std::fs::write(dir.join("file"), vec![1_u8; 100_000])?;
    let old = FileTime::from_unix_time(1_577_836_800, 0); // 2020-01-01
    set_file_atime(dir.join("file"), old)?;
    set_file_atime(&dir, old)?;

    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default()
        .as_path(PathBuf::from_str("test")?)
        .ignore_save_opts(LocalSourceSaveOptions::default().set_atime(TimeOption::Yes));
    let paths = PathList::from_iter(Some(source.path().to_path_buf()));
    let first = repo.backup(&opts, &paths, SnapshotFile::default())?;
    let mtime_opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let by_default = repo.backup(&mtime_opts, &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed()?;
    let times = |snap: &SnapshotFile, path: &str| -> Result<(Option<i64>, Option<i64>)> {
        let node = repo.node_from_snapshot_path(&format!("{}:{path}", snap.id), |_| true)?;
        Ok((
            node.meta.atime.map(jiff::Timestamp::as_second),
            node.meta.mtime.map(jiff::Timestamp::as_second),
        ))
    };
    assert_eq!(times(&first, "test/dir")?.0, Some(old.unix_seconds()));
    assert_eq!(times(&first, "test/dir/file")?.0, Some(old.unix_seconds()));
    for path in ["test/dir", "test/dir/file"] {
        let (atime, mtime) = times(&by_default, path)?;
        assert_eq!(atime, mtime, "{path}");
        assert_ne!(atime, Some(old.unix_seconds()), "{path}");
    }

    // The backup read them; on Linux it leaves their access times as they
    // were, even on a file system that updates them (relatime).
    if cfg!(any(target_os = "linux", target_os = "android")) {
        for path in [dir.join("file"), dir] {
            let m = std::fs::metadata(&path)?;
            assert_eq!(
                FileTime::from_last_access_time(&m),
                old,
                "{}",
                path.display()
            );
        }
        // So a second backup saves the same trees, even where the file
        // system updates atimes on every access (strictatime).
        let repo = repo.to_indexed_ids()?;
        let second = repo.backup(&opts, &paths, SnapshotFile::default())?;
        assert_eq!(second.tree, first.tree);
    }
    Ok(())
}

/// BackOtter: a backup that leaves out what it can't read (a file it may
/// not open, a directory it may not list) still saves its snapshot, with
/// what it could read, and counts what it left out
/// (`SnapshotSummary::items_incomplete`), as BackOtter's restic counts them
/// toward its exit status 3; a backup of what can all be read counts none.
/// Not as root, who reads them all.
#[rstest]
#[cfg(not(windows))]
fn test_backup_counts_what_it_left_out(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt};

    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);

    let plain = tempfile::tempdir()?;
    fs::write(plain.path().join("ok"), "ok")?;
    let paths = PathList::from_iter(Some(plain.path().to_path_buf()));
    let snap = repo.backup(&opts, &paths, SnapshotFile::default())?;
    assert_eq!(snap.summary.as_ref().unwrap().items_incomplete, 0);

    let source = tempfile::tempdir()?;
    let base = source.path();
    fs::write(base.join("ok"), "ok")?;
    fs::write(base.join("secret"), "secret")?;
    fs::create_dir(base.join("closed"))?;
    fs::write(base.join("closed").join("inner"), "inner")?;
    let mode = |path: &Path, mode: u32| fs::set_permissions(path, fs::Permissions::from_mode(mode));
    mode(&base.join("secret"), 0o000)?;
    mode(&base.join("closed"), 0o000)?;
    let paths = PathList::from_iter(Some(base.to_path_buf()));
    let result = repo.backup(&opts, &paths, SnapshotFile::default());
    mode(&base.join("closed"), 0o755)?;
    mode(&base.join("secret"), 0o644)?;
    let snap = result?;
    assert!(snap.summary.as_ref().unwrap().items_incomplete >= 2);

    let repo = repo.to_indexed()?;
    let node = repo.node_from_snapshot_path(&format!("{}:test/ok", snap.id), |_| true)?;
    assert!(node.is_file());
    Ok(())
}

/// BackOtter (RustAudit1 XR1-01): a custom ignore file in a directory past
/// `PATH_MAX` can't be read (the ignore crate looks for it by its path,
/// `ENAMETOOLONG`, as if there were none), so what it excludes is backed
/// up; the backup warns, naming it, and counts it as incomplete
/// (`--strict-exit`). rustic-bko 0.11.4+backotter.20 backed `secret.key` up
/// without a word. One at a short path is applied as ever.
#[rstest]
#[cfg(target_os = "linux")]
fn test_backup_past_path_max_ignorefile(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::{fs, io::Write};

    use nix::fcntl::OFlag;
    use nix::sys::stat::{Mode, mkdirat};
    use rustic_core::{LocalSourceFilterOptions, LsOptions};
    use tempfile::tempdir;

    use super::restore::{file_at, open_chain};

    let source = tempdir()?;
    fs::write(source.path().join(".rusticignore"), "top.secret\n")?;
    fs::write(source.path().join("top.secret"), "x")?;
    let names: Vec<String> = (0..120)
        .map(|i| format!("d{i:03}{}", "x".repeat(36)))
        .collect();
    let deep: PathBuf = names.iter().collect();
    assert!(
        source
            .path()
            .join(&deep)
            .join(".rusticignore")
            .as_os_str()
            .len()
            > 4096
    );
    for (i, name) in names.iter().enumerate() {
        let fds = open_chain(source.path(), &names[..i])?;
        mkdirat(
            fds.last().unwrap(),
            name.as_str(),
            Mode::from_bits_truncate(0o755),
        )?;
    }
    let fds = open_chain(source.path(), &names)?;
    let write = |name: &str, data: &[u8]| -> Result<()> {
        let mut f = file_at(
            fds.last().unwrap(),
            name,
            OFlag::O_WRONLY | OFlag::O_CREAT,
            0o644,
        )?;
        f.write_all(data)?;
        Ok(())
    };
    write(".rusticignore", b"secret.key\n")?;
    write("secret.key", b"secret")?;
    write("kept", b"kept")?;
    drop(fds);

    let repo = set_up_repo?.to_indexed_ids()?;
    let filter =
        LocalSourceFilterOptions::default().custom_ignorefiles(vec![".rusticignore".to_string()]);
    let opts = BackupOptions::default()
        .as_path(PathBuf::from_str("test")?)
        .ignore_filter_opts(filter);
    let paths = PathList::from_iter(Some(source.path().to_path_buf()));
    let snap = repo.backup(&opts, &paths, SnapshotFile::default())?;
    let repo = repo.to_indexed()?;
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let listed: Vec<PathBuf> = repo
        .ls(&node, &LsOptions::default())?
        .map(|item| item.map(|(p, _)| p))
        .collect::<Result<_, _>>()?;
    let test = PathBuf::from("test");
    assert!(
        !listed.contains(&test.join("top.secret")),
        "the short one not applied"
    );
    assert!(
        listed.contains(&test.join(&deep).join("kept")),
        "{} entries",
        listed.len()
    );
    let applied = !listed.contains(&test.join(&deep).join("secret.key"));
    let incomplete = snap.summary.as_ref().map_or(0, |s| s.items_incomplete);
    assert!(
        applied || incomplete == 1,
        "secret.key backed up, {incomplete} incomplete"
    );
    Ok(())
}

/// BackOtter: restores "latest:`path`" to `dest`, as rustic's `restore` does.
#[cfg(unix)]
fn restore_latest(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    path: &str,
    dest: &Path,
) -> Result<()> {
    use rustic_core::{LocalDestination, LsOptions, RestoreOptions};

    let node = repo.node_from_snapshot_path(&format!("latest:{path}"), |_| true)?;
    let dest = LocalDestination::new(
        dest.to_str().expect("restore path is valid utf-8"),
        true,
        !node.is_dir(),
    )?;
    let ls = repo.ls(&node, &LsOptions::default())?;
    let opts = RestoreOptions::default();
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    _ = repo.restore(plan, &opts, ls, &dest)?;
    Ok(())
}

/// BackOtter: the paths below the directory "latest:`path`", as its trees
/// list them.
#[cfg(unix)]
fn latest_paths(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    path: &str,
    recursive: bool,
) -> Result<Vec<PathBuf>> {
    use rustic_core::LsOptions;

    let node = repo.node_from_snapshot_path(&format!("latest:{path}"), |_| true)?;
    Ok(repo
        .ls(&node, &LsOptions::default().recursive(recursive))?
        .map(|item| item.map(|(path, _)| path))
        .collect::<rustic_core::RusticResult<_>>()?)
}

/// BackOtter: for a test of relative backup paths, which go by the current
/// directory. In the child process, the directory its parent made for it,
/// which is its current directory; in the parent, `None`, after it ran the
/// test `name` of this module again, alone in a child process there, and
/// checked that it ran and passed.
#[cfg(unix)]
fn in_own_cwd(name: &str) -> Result<Option<PathBuf>> {
    const CWD: &str = "BKO_BACKUP_TEST_CWD";
    if let Some(dir) = std::env::var_os(CWD) {
        return Ok(Some(PathBuf::from(dir)));
    }
    let dir = tempfile::tempdir()?;
    let child_test = format!("integration::backup::{name}");
    let out = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", &child_test, "--nocapture", "--test-threads=1"])
        .env(CWD, dir.path())
        .current_dir(dir.path())
        .output()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    assert!(text.contains("test result: ok. 1 passed"), "{text}");
    Ok(None)
}

/// BackOtter: a tmpfs mounted at a directory until dropped, where this
/// process may mount one (root, or under `unshare -Urm`).
#[cfg(target_os = "linux")]
struct Tmpfs(PathBuf);

#[cfg(target_os = "linux")]
impl Tmpfs {
    fn mount(dir: &Path) -> Option<Self> {
        let mounted = std::process::Command::new("mount")
            .args(["-t", "tmpfs", "none"])
            .arg(dir)
            .output()
            .is_ok_and(|o| o.status.success());
        if !mounted {
            eprintln!("no mount: {} stays a plain directory", dir.display());
        }
        mounted.then(|| Self(dir.to_path_buf()))
    }
}

#[cfg(target_os = "linux")]
impl Drop for Tmpfs {
    fn drop(&mut self) {
        _ = std::process::Command::new("umount").arg(&self.0).status();
    }
}

/// BackOtter (audit-20261214 rs-backup-1): nested backup paths
/// (`backup -x M M/boot`, as `backup -x / /boot`) make one tree: each name
/// once, and "SNAP:M/boot" gives what M/boot holds. With something in M that
/// sorts after "boot" (`usr`) or before it (`a`). M/boot is a file system of
/// its own where one can be mounted, so that the walk of M stops there;
/// elsewhere a plain directory.
#[rstest]
#[case::boot_before_usr("usr")]
#[case::boot_last("a")]
#[cfg(target_os = "linux")]
fn test_backup_nested_paths_make_one_tree(
    #[case] other: &str,
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    use std::fs;

    use rustic_core::LocalSourceFilterOptions;

    let source = tempfile::tempdir()?;
    let m = fs::canonicalize(source.path())?;
    let boot = m.join("boot");
    fs::create_dir(m.join(other))?;
    fs::write(m.join(other).join("f"), "f")?;
    fs::create_dir(&boot)?;
    let mounted = Tmpfs::mount(&boot);
    fs::write(boot.join("vmlinuz"), "kernel")?;

    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default()
        .ignore_filter_opts(LocalSourceFilterOptions::default().one_file_system(true));
    let paths = PathList::from_iter([m.clone(), boot]).sanitize()?;
    _ = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed()?;
    let m = m.to_str().expect("utf-8");
    let listed = latest_paths(&repo, m, true)?;
    let out = tempfile::tempdir()?;
    restore_latest(&repo, &format!("{m}/boot"), out.path())?;
    let mut restored = fs::read_dir(out.path())?
        .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<Vec<_>>>()?;
    restored.sort();

    let mut want: Vec<PathBuf> = [other, &format!("{other}/f"), "boot", "boot/vmlinuz"]
        .iter()
        .map(PathBuf::from)
        .collect();
    want.sort();
    assert_eq!(
        (listed, restored),
        (want, vec!["vmlinuz".to_string()]),
        "(paths in SNAP:M, names restored from SNAP:M/boot), M/boot mounted: {}",
        mounted.is_some()
    );
    Ok(())
}

/// BackOtter (audit-20261214 rs-backup-2): `backup home`, a relative path
/// that is a symlink to a directory (`/home` -> `usr/home`), stores "home"
/// once, and "SNAP:home" gives the directory's files, as for an absolute path.
#[rstest]
#[cfg(unix)]
fn test_backup_relative_symlink_to_a_directory(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::fs;

    if in_own_cwd("test_backup_relative_symlink_to_a_directory")?.is_none() {
        return Ok(());
    }
    fs::create_dir_all("usr/home/m")?;
    fs::write("usr/home/m/f", "data")?;
    std::os::unix::fs::symlink("usr/home", "home")?;

    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_string("home")?.sanitize()?;
    _ = repo.backup(&BackupOptions::default(), &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed()?;
    let names = latest_paths(&repo, "", false)?;
    let out = tempfile::tempdir()?;
    restore_latest(&repo, "home", &out.path().join("home"))?;
    let data = fs::read_to_string(out.path().join("home/m/f")).ok();
    assert_eq!(
        (names, data.as_deref()),
        (vec![PathBuf::from("home")], Some("data")),
        "(the root tree's names, home/m/f restored from SNAP:home)"
    );
    Ok(())
}

/// BackOtter (audit-20261214 rs-backup-3): `backup . --as-path /data` saves
/// "data" with the metadata of the directory backed up: a private one (0700)
/// is restored private.
#[rstest]
#[cfg(not(any(windows, target_os = "openbsd")))]
fn test_backup_dot_as_path_keeps_the_directory_s_metadata(
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    let Some(dir) = in_own_cwd("test_backup_dot_as_path_keeps_the_directory_s_metadata")? else {
        return Ok(());
    };
    fs::write("f", "data")?;
    fs::set_permissions(".", fs::Permissions::from_mode(0o700))?;
    // where the file system takes one
    let tagged = xattr::set(&dir, "user.tag", b"x").is_ok();
    let source = fs::metadata(".")?;

    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from("/data"));
    let paths = PathList::from_string(".")?.sanitize()?;
    _ = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed()?;
    let node = repo.node_from_snapshot_path("latest:data", |_| true)?;
    let out = tempfile::tempdir()?;
    restore_latest(&repo, "", out.path())?;
    let restored = fs::metadata(out.path().join("data"))?.mode() & 0o7777;
    assert_eq!(
        (
            node.meta.mode.map(|mode| mode & 0o7777),
            node.meta.uid,
            node.meta.mtime.map(jiff::Timestamp::as_second),
            node.meta
                .extended_attributes
                .iter()
                .any(|attr| attr.name == "user.tag"),
            restored,
        ),
        (
            Some(0o700),
            Some(source.uid()),
            Some(source.mtime()),
            tagged,
            0o700
        ),
        "(data's mode, owner, mtime, has user.tag, restored mode)"
    );
    Ok(())
}

/// BackOtter (audit-20261214 rs-backup-5): a file under a write lease (Samba's
/// kernel oplocks, an nfsd write delegation), whose holder gives it up when
/// asked, keeps its `chattr` flags and its sparse mark: the content is read
/// once the lease is given up, and so can they be.
#[rstest]
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn test_backup_leased_file_keeps_its_attributes(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::{
        fs::File,
        os::{fd::AsRawFd, unix::fs::FileExt},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    const NODUMP: u64 = 0x40; // FS_NODUMP_FL, `chattr +d`

    let source = tempfile::tempdir()?;
    let path = source.path().join("f");
    let file = File::create(&path)?;
    file.set_len(1 << 20)?;
    file.write_all_at(b"data", 0)?;
    drop(file);
    let chattr = std::process::Command::new("chattr")
        .arg("+d")
        .arg(&path)
        .status();
    if !chattr.is_ok_and(|status| status.success()) {
        eprintln!("skipped: no nodump flag in {}", source.path().display());
        return Ok(());
    }

    // SAFETY: SIG_IGN installs no handler. SIGIO tells the holder of a lease
    // break, and would end this process.
    _ = unsafe { libc::signal(libc::SIGIO, libc::SIG_IGN) };
    let holder = File::open(&path)?;
    // SAFETY: F_SETLEASE takes an int.
    if unsafe { libc::fcntl(holder.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK) } != 0 {
        eprintln!("skipped: no lease: {}", std::io::Error::last_os_error());
        return Ok(());
    }
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&done);
    let asked = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            // SAFETY: F_GETLEASE takes no argument.
            if unsafe { libc::fcntl(holder.as_raw_fd(), libc::F_GETLEASE) } != libc::F_WRLCK {
                std::thread::sleep(Duration::from_millis(100));
                // SAFETY: F_SETLEASE takes an int.
                _ = unsafe { libc::fcntl(holder.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    });

    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let paths = PathList::from_iter(Some(source.path().to_path_buf()));
    let snap = repo.backup(&opts, &paths, SnapshotFile::default())?;
    done.store(true, Ordering::Relaxed);
    assert!(
        asked.join().expect("lease holder"),
        "the backup didn't ask for the lease"
    );

    let repo = repo.to_indexed()?;
    let node = repo.node_from_snapshot_path("latest:test/f", |_| true)?;
    let attrs = &node.meta.generic_attributes;
    let summary = snap.summary.expect("backup sets a summary");
    assert_eq!(
        (
            attrs.number_u64("linux.inode_flags").unwrap_or(0) & NODUMP,
            attrs.is_true("unix.sparse"),
        ),
        (NODUMP, true),
        "(nodump flag, sparse mark); items_incomplete {}, error_count {}",
        summary.items_incomplete,
        summary.error_count
    );
    Ok(())
}
