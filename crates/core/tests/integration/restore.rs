use std::{fs, path::PathBuf, str::FromStr};

#[cfg(not(windows))]
use std::{
    fs::File,
    io::{Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

use anyhow::Result;
use pretty_assertions::assert_eq;
use rstest::rstest;
use tempfile::tempdir;

use rustic_core::{
    BackupOptions, LocalDestination, LsOptions, RestoreOptions, SnapshotOrigin,
    repofile::SnapshotFile,
};

use super::{RepoOpen, TestSource, set_up_repo, tar_gz_testdata};

/// BackOtter: what the tests log, as in the unit tests.
#[cfg(not(windows))]
#[path = "../../src/commands/restore/test_log.rs"]
pub(super) mod test_log;

#[rstest]
#[cfg(not(windows))]
fn test_restore_preserves_hardlinks(
    tar_gz_testdata: Result<TestSource>,
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    let (source, repo) = (tar_gz_testdata?, set_up_repo?.to_indexed_ids()?);

    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let _snapshot = repo.backup(&opts, &source.path_list(), SnapshotFile::default())?;

    let repo = repo.to_indexed()?;
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let ls_opts = LsOptions::default();
    let ls = repo.ls(&node, &ls_opts)?;

    let restore_dir = tempdir()?;
    let dest = LocalDestination::new(
        restore_dir
            .path()
            .to_str()
            .expect("restore path is valid utf-8"),
        true,
        !node.is_dir(),
    )?;
    let restore_opts = RestoreOptions::default();
    let restore = || -> Result<()> {
        let plan = repo.prepare_restore(&restore_opts, ls.clone(), &dest, false)?;
        _ = repo.restore(plan, &restore_opts, ls.clone(), &dest)?;
        Ok(())
    };
    restore()?;

    let hardlink = restore_dir.path().join("test/0/tests/testfile-hardlink");
    let linked = restore_dir.path().join("test/0/tests/testfile");
    let symlink = restore_dir.path().join("test/0/tests/testfile-symlink");

    let hardlink_meta = fs::metadata(&hardlink)?;
    let linked_meta = fs::metadata(&linked)?;
    assert_eq!(hardlink_meta.dev(), linked_meta.dev());
    assert_eq!(hardlink_meta.ino(), linked_meta.ino());
    assert_eq!(hardlink_meta.nlink(), 2);
    assert_eq!(linked_meta.nlink(), 2);
    assert_eq!(fs::read_to_string(&hardlink)?, fs::read_to_string(&linked)?);
    assert_eq!(fs::read_link(&symlink)?, PathBuf::from("testfile"));

    restore()?;
    assert_eq!(fs::metadata(&hardlink)?.ino(), linked_meta.ino());

    fs::remove_file(&hardlink)?;
    fs::write(&hardlink, "stale")?;
    restore()?;
    assert_eq!(fs::metadata(&hardlink)?.ino(), linked_meta.ino());

    // BackOtter: again, over the complete earlier restore, where the link is
    // already, and over one where another file has its name, and a file the
    // symlink's.
    restore_to(&repo, restore_dir.path(), restore_opts)?;
    assert_eq!(fs::read_link(&symlink)?, PathBuf::from("testfile"));
    fs::remove_file(&hardlink)?;
    fs::write(&hardlink, "another file")?;
    fs::remove_file(&symlink)?;
    fs::write(&symlink, "a file")?;
    restore_to(&repo, restore_dir.path(), restore_opts)?;
    assert_eq!(fs::read_link(&symlink)?, PathBuf::from("testfile"));
    let hardlink_meta = fs::metadata(&hardlink)?;
    let linked_meta = fs::metadata(&linked)?;
    assert_eq!(hardlink_meta.ino(), linked_meta.ino());
    assert_eq!(linked_meta.nlink(), 2);
    assert_eq!(fs::read_to_string(&hardlink)?, fs::read_to_string(&linked)?);

    Ok(())
}

/// BackOtter (QA 32): a snapshot can hold different hard-linked files with
/// the same device and inode numbers: those of a bcachefs snapshot and its
/// origin, or of an inode freed and used again while a live system was
/// backed up. Each comes back with its own names, contents, mode, time and
/// flags, and is in the plan's figures, with every option, also two of equal
/// size and mtime that differ by the order of their blobs alone; each used
/// to come back as a link to the first, and nothing was said. A second
/// restore leaves them as they are. One over such links gives each a file of
/// its own again, the first keeps the file there, and `--dry-run` says so.
#[rstest]
#[cfg(not(windows))]
fn test_restore_files_with_the_same_inode_number(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;

    // Two of the same size, one with a name outside the backup, an empty
    // one, and x and y, with the blobs of h's file and, the other way round,
    // j's.
    let files: [(&[&str], &str, u32); 8] = [
        (&["a", "c"], "first", 0o644),
        (&["b", "d"], "other", 0o600),
        (&["e"], "the third one", 0o640),
        (&["f", "g"], "", 0o604),
        (&["h", "i"], "onetwo", 0o644),
        (&["j", "k"], "twoone", 0o644),
        (&["x"], "one", 0o644),
        (&["y"], "two", 0o644),
    ];
    let source = tempdir()?;
    let s = source.path().join("s");
    fs::create_dir(&s)?;
    for ((names, data, mode), n) in files.into_iter().zip(0..) {
        let first = s.join(names[0]);
        fs::write(&first, data)?;
        fs::set_permissions(&first, fs::Permissions::from_mode(mode))?;
        let mtime = filetime::FileTime::from_unix_time(1_600_000_000 + n.min(4), 0);
        filetime::set_file_mtime(&first, mtime)?;
        for name in &names[1..] {
            fs::hard_link(&first, s.join(name))?;
        }
    }
    fs::hard_link(s.join("e"), source.path().join("e"))?;
    #[cfg(target_os = "linux")]
    let flagged = chattr("+d", &s.join("a")) && chattr("+d", &s.join("b"));
    let repo = backed_up(set_up_repo?, &s)?;
    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let blobs = |names: [&str; 2]| -> Result<Vec<_>> {
        Ok([contents_of(&repo, names[0])?, contents_of(&repo, names[1])?].concat())
    };
    let (one_two, two_one) = (blobs(["x", "y"])?, blobs(["y", "x"])?);

    // Nothing but the names' contents tells the files apart.
    let restore = |dir: &Path, opts: RestoreOptions, dry_run: bool| {
        let opts = opts.origin(SnapshotOrigin::of(&snap));
        restore_figures(&repo, dir, opts, dry_run, |mut node| {
            if node.meta.links > 1 {
                (node.meta.device_id, node.meta.inode) = (1, 42);
                node.meta.ctime = None;
            }
            match node.name.as_str() {
                "h" | "i" => node.content = Some(one_two.clone()),
                "j" | "k" => node.content = Some(two_one.clone()),
                _ => {}
            }
            node
        })
    };
    // Each file's inode number, once it is as it was backed up.
    let inodes = |t: &Path| -> Result<BTreeSet<u64>> {
        let mut inodes = BTreeSet::new();
        for (names, data, mode) in files {
            let first = fs::metadata(t.join(names[0]))?;
            for name in names {
                assert_eq!(fs::read_to_string(t.join(name))?, data, "{name}");
                assert_eq!(fs::metadata(t.join(name))?.ino(), first.ino(), "{name}");
            }
            assert_eq!(first.nlink(), names.len() as u64, "{names:?}");
            assert_eq!(first.mode() & 0o7777, mode, "{names:?}");
            let mtime = fs::metadata(s.join(names[0]))?.mtime();
            assert_eq!(first.mtime(), mtime, "{names:?}");
            assert!(inodes.insert(first.ino()), "{names:?}: another's file");
        }
        #[cfg(target_os = "linux")]
        if flagged {
            let nodump = ["a", "b", "e"].map(|name| has_attr(&t.join(name), 'd'));
            assert_eq!(nodump, [true, true, false]);
        }
        Ok(inodes)
    };
    let one_file = |t: &Path, first: &str, names: &[&str]| -> Result<u64> {
        for name in names {
            fs::remove_file(t.join(name))?;
            fs::hard_link(t.join(first), t.join(name))?;
        }
        Ok(fs::metadata(t.join(first))?.ino())
    };

    let bytes: u64 = files.iter().map(|(_, data, _)| data.len() as u64).sum();
    let opts = RestoreOptions::default();
    for opts in [
        opts,
        opts.delete(true),
        opts.verify_existing(true),
        opts.exact(true),
    ] {
        let target = tempdir()?;
        let t = target.path().join("test");
        let planned = restore(target.path(), opts, true)?;
        let restored = restore(target.path(), opts, false)?;
        let first = inodes(&t)?;
        assert_eq!(planned, [8, 0, bytes, 0]);
        assert_eq!(restored, planned);

        assert_eq!(restore(target.path(), opts, false)?, [0; 4]);
        assert_eq!(inodes(&t)?, first);

        // One file, as that restore left it; x and y are right.
        let others = ["b", "c", "d", "e", "f", "g", "h", "i", "j", "k"];
        let there = one_file(&t, "a", &others)?;
        let b_mtime = fs::metadata(s.join("b"))?.modified()?;
        filetime::set_file_mtime(t.join("a"), b_mtime.into())?;
        let restored = restore(target.path(), opts, false)?;
        let want = [0, 5, bytes - "firstonetwo".len() as u64, 0];
        // --exact breaks the first one's link to the others too, with a clone
        // or, where there are none, writing it again.
        let first_too = [0, 6, want[2] + "first".len() as u64, 0];
        assert!(restored == want || opts.exact && restored == first_too);
        assert!(
            inodes(&t)?.contains(&there) || opts.exact,
            "the first one's file"
        );

        // Two of equal size and mtime as one.
        let there = one_file(&t, "h", &["j", "k"])?;
        let restored = restore(target.path(), opts, false)?;
        let want = [0, 1, "twoone".len() as u64, 0];
        assert!(restored == want || opts.exact && restored == [0, 2, 2 * want[2], 0]);
        assert!(
            inodes(&t)?.contains(&there) || opts.exact,
            "the first one's file"
        );
    }
    Ok(())
}

/// BackOtter (QA 32): a name an earlier restore linked to another file, and
/// that can't be removed (its directory refuses it, not running as root), is
/// an error and is left as it is. So is its file's other name, an error too:
/// removed, it would be lost. Not as root, who may remove both.
#[rstest]
#[cfg(not(windows))]
fn test_restore_name_of_another_file_not_removed(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("d"))?;
    fs::write(s.join("a"), "first")?;
    fs::write(s.join("d/b"), "other")?;
    fs::hard_link(s.join("d/b"), s.join("z"))?;
    let repo = backed_up(set_up_repo?, s)?;

    let opts = RestoreOptions::default();
    for opts in [opts, opts.exact(true)] {
        let target = tempdir()?;
        let t = target.path().join("test");
        fs::create_dir_all(t.join("d"))?;
        fs::write(t.join("a"), "first")?;
        fs::hard_link(t.join("a"), t.join("d/b"))?;
        fs::hard_link(t.join("a"), t.join("z"))?;
        fs::set_permissions(t.join("d"), fs::Permissions::from_mode(0o555))?;
        let mut nodes = latest_nodes(&repo)?;
        for (_, node) in nodes.iter_mut().filter(|(_, node)| node.is_file()) {
            (node.meta.links, node.meta.device_id, node.meta.inode) = (2, 1, 42);
        }
        // Which a dry run can't say.
        let restored = restore_nodes_unlike_planned(&repo, target.path(), opts, &nodes);
        fs::set_permissions(t.join("d"), fs::Permissions::from_mode(0o755))?;
        let errors = restored?[3];
        assert_eq!(errors, 2, "one name not removed, the other not linked");
        for name in ["a", "d/b", "z"] {
            assert_eq!(fs::read_to_string(t.join(name))?, "first", "{name}");
        }
        let (b, z) = (fs::metadata(t.join("d/b"))?, fs::metadata(t.join("z"))?);
        assert_eq!(b.ino(), z.ino());
    }
    Ok(())
}

/// BackOtter (QA 32): names with the same device and inode numbers are one
/// file where they were read with the same contents, and a file each where
/// they weren't: written to between the reads of its names, or its blobs cut
/// otherwise for one (the first backup after `--set-chunk-size`), a file
/// can't be told for sure from one that had the inode after it. Each name
/// has the contents it was read with then, and the link alone is lost. Into
/// an empty directory, and over one file with both names, as it was at
/// backup.
#[rstest]
#[case::its_mode_changed(&["a"], 0o600, 0, true)]
#[case::written_to(&["b"], 0o644, 5, false)]
#[case::blobs_cut_otherwise(&["x", "y"], 0o644, 0, false)]
#[case::of_equal_size_and_mtime(&["y", "x"], 0o644, 0, false)]
#[cfg(not(windows))]
fn test_restore_names_read_with_other_contents(
    set_up_repo: Result<RepoOpen>,
    // What `b` was read with: the contents of these files, a mode, and an
    // mtime so many seconds after `a`'s.
    #[case] read: &[&str],
    #[case] mode: u32,
    #[case] later: i64,
    #[case] one_file: bool,
) -> Result<()> {
    const MTIME: i64 = 1_700_000_000;
    let at = |secs| jiff::Timestamp::from_second(MTIME + secs).ok();

    let source = tempdir()?;
    let s = source.path();
    for (name, data) in [("a", "onetwo"), ("b", "other"), ("x", "one"), ("y", "two")] {
        fs::write(s.join(name), data)?;
    }
    let mut data = String::new();
    for name in read {
        data += &fs::read_to_string(s.join(name))?;
    }
    let repo = backed_up(set_up_repo?, s)?;
    let mut blobs = Vec::new();
    for name in read {
        blobs.extend(contents_of(&repo, name)?);
    }
    let change = |mut node: rustic_core::repofile::Node| {
        let meta = &mut node.meta;
        if node.name == "a" || node.name == "b" {
            (meta.links, meta.device_id, meta.inode) = (2, 1, 42);
            (meta.ctime, meta.mtime) = (at(0), at(0));
        }
        if node.name == "b" {
            (meta.ctime, meta.mtime) = (at(5), at(later));
            (meta.mode, meta.size) = (Some(mode), data.len() as u64);
            node.content = Some(blobs.clone());
        }
        node
    };

    let opts = RestoreOptions::default();
    for opts in [
        opts,
        opts.delete(true),
        opts.verify_existing(true),
        opts.exact(true),
    ] {
        for in_place in [false, true] {
            let what = format!("in place: {in_place}, {opts:?}");
            let target = tempdir()?;
            let t = target.path().join("test");
            if in_place {
                fs::create_dir(&t)?;
                fs::write(t.join("a"), "written to since")?;
                fs::hard_link(t.join("a"), t.join("b"))?;
            }
            let planned = restore_figures(&repo, target.path(), opts, true, change)?;
            let restored = restore_figures(&repo, target.path(), opts, false, change)?;
            assert_eq!(restored, planned, "{what}");
            let files = if one_file { 1 } else { 2 };
            let there = if in_place { files } else { 0 };
            let b_bytes = if one_file { 0 } else { data.len() };
            let bytes = (["onetwo", "one", "two"].concat().len() + b_bytes) as u64;
            assert_eq!(planned, [2 + files - there, there, bytes, 0], "{what}");

            let (a, b) = (fs::metadata(t.join("a"))?, fs::metadata(t.join("b"))?);
            assert_eq!(a.ino() == b.ino(), one_file, "{what}");
            assert_eq!(a.nlink(), if one_file { 2 } else { 1 }, "{what}");
            assert_eq!(fs::read_to_string(t.join("a"))?, "onetwo", "{what}");
            assert_eq!(fs::read_to_string(t.join("b"))?, data, "{what}");
            let b_is = (b.mtime(), b.mode() & 0o7777);
            assert_eq!(b_is, (MTIME + later, mode), "{what}");

            // Again, over what that left.
            let again = restore_figures(&repo, target.path(), opts, false, change)?;
            assert_eq!(again, [0; 4], "{what}");
            let inodes = ["a", "b"].map(|name| fs::metadata(t.join(name)).map(|m| m.ino()));
            let [a_again, b_again] = inodes;
            assert_eq!((a_again?, b_again?), (a.ino(), b.ino()), "{what}");
        }
    }
    Ok(())
}

/// BackOtter (QA 32): a name whose contents weren't backed up (illumos
/// quarantined the file before that name was read) is still a link to the
/// others, the first name too, and has the contents backed up under any of
/// them, where its birth time is theirs: ZFS keeps that, and so says that
/// they are one file. With another one, or none, it can be a file that had
/// the inode before or after them: it comes back empty, as a file of its
/// own, and the others with their contents. So does a file none of whose
/// names was read, as one file.
#[rstest]
#[cfg(not(windows))]
fn test_restore_unread_name_linked_to_a_read_one(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let names = ["a", "b", "c", "d"];
    let source = tempdir()?;
    let s = source.path();
    fs::write(s.join("a"), "contents")?;
    for name in &names[1..] {
        fs::hard_link(s.join("a"), s.join(name))?;
    }
    let repo = backed_up(set_up_repo?, s)?;

    let born = jiff::Timestamp::from_second(1_600_000_000)?;
    let later = jiff::Timestamp::from_second(1_600_000_001)?;
    let opts = RestoreOptions::default();
    for unread in [&["b", "d"][..], &["a", "c"], &names] {
        for birth in [Some(born), Some(later), None] {
            for opts in [opts, opts.exact(true)] {
                let what = format!("{unread:?}, {birth:?}, {opts:?}");
                let target = tempdir()?;
                // Twice: the second restore leaves them so.
                for _ in 0..2 {
                    restore_with(&repo, target.path(), opts, |mut node| {
                        if !names.contains(&node.name.as_str()) {
                            return node;
                        }
                        let is_unread = unread.contains(&node.name.as_str());
                        _ = std::mem::take(&mut node.meta.generic_attributes);
                        let attrs = &mut node.meta.generic_attributes;
                        if let Some(birth) = if is_unread { birth } else { Some(born) } {
                            attrs.set_timestamp("unix.birthtime", birth);
                        }
                        if is_unread {
                            attrs.set_u64("illumos.unread_size", 8);
                            (node.content, node.meta.size) = (Some(Vec::new()), 0);
                        }
                        node
                    })?;
                    let t = target.path().join("test");
                    let (empty, read): (Vec<&str>, Vec<&str>) =
                        names.iter().partition(|name| unread.contains(name));
                    let one = birth == Some(born) || read.is_empty();
                    for (group, data) in [(&read, "contents"), (&empty, "")] {
                        for name in group {
                            let first = fs::metadata(t.join(group[0]))?;
                            let m = fs::metadata(t.join(name))?;
                            assert_eq!(m.ino(), first.ino(), "{name}: {what}");
                            let links = if one { 4 } else { 2 };
                            assert_eq!(m.nlink(), links, "{name}: {what}");
                            let want = if one && !read.is_empty() {
                                "contents"
                            } else {
                                data
                            };
                            assert_eq!(fs::read_to_string(t.join(name))?, want, "{name}: {what}");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// BackOtter (QA 32): where files have the inode number of another, but
/// other contents, each is restored as a file of its own, and the restore
/// says so once, at its end: how many, and the first. That is no error, and
/// `--dry-run` doesn't say it.
#[rstest]
#[cfg(not(windows))]
fn test_restore_says_once_what_is_no_link(set_up_repo: Result<RepoOpen>) -> Result<()> {
    test_log::capture();
    let source = tempdir()?;
    let files = [
        ("a", "first"),
        ("b", "other"),
        ("c", "first"),
        ("d", "more"),
    ];
    let files = files.map(|(name, data)| (format!("said-once-{name}"), data));
    for (name, data) in &files {
        fs::write(source.path().join(name), data)?;
    }
    let repo = backed_up(set_up_repo?, source.path())?;
    let mut nodes = latest_nodes(&repo)?;
    for (_, node) in nodes.iter_mut().filter(|(_, node)| node.is_file()) {
        (node.meta.links, node.meta.device_id, node.meta.inode) = (4, 1, 42);
    }

    let target = tempdir()?;
    let opts = RestoreOptions::default();
    _ = restore_nodes(&repo, target.path(), opts, true, &nodes)?;
    assert_eq!(test_log::lines("said-once"), []);
    for times in 1..=2 {
        let restored = restore_nodes(&repo, target.path(), opts, false, &nodes)?;
        assert_eq!(restored[3], 0);
        let said = test_log::lines("said-once");
        assert_eq!(said.len(), times, "{said:?}");
        let (level, text) = &said[times - 1];
        assert_eq!(*level, log::Level::Warn);
        assert!(
            text.ends_with(": 2 (the first: test/said-once-b)"),
            "{text}"
        );
        for (name, data) in &files {
            let path = target.path().join("test").join(name);
            assert_eq!(fs::read_to_string(&path)?, *data, "{name}");
            let links = if *data == "first" { 2 } else { 1 };
            assert_eq!(fs::metadata(path)?.nlink(), links, "{name}");
        }
    }
    Ok(())
}

/// BackOtter (QA 32): where the destination has the directory `m` as a bind
/// mount of `d`, their names are the same entries, and each has the
/// contents of the first name that leads to it, whole, however often the
/// backup read it. What a later one was read with is left out, with a
/// warning where it was written to, or replaced, while the backup ran; both
/// contents went into the one file. So it is where one path read the file in
/// other blobs, unchanged (the path is new, and `--set-chunk-size` too). A
/// file that got the inode number of one before it is one of its own there
/// too, also where only one of the paths had it when it was read, and none
/// gets another one's contents where two changed numbers between the reads
/// (packages replaced). Over the tree itself, into its emptied directories,
/// and where they aren't there yet, with every option.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_through_a_bind_mount(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let at = |secs: i64| jiff::Timestamp::from_second(1_700_000_000 + secs).ok();

    let name = "test_restore_through_a_bind_mount";
    let make = |dir: &Path| Ok(fs::create_dir_all(dir.join("test/d"))?);
    let Some(dir) = in_bind_mounts(name, make, &[("test/d", "test/m")])? else {
        return Ok(());
    };
    let t = dir.join("test");
    let s = t.join("d/s");
    // Contents, a blob for each part, with the change time and mtime a name
    // was read with, in seconds since the backup began, and the inode number.
    let old = ("first", -9000, -9000, 42);
    let cut_otherwise = ("fir+st", -9000, -9000, 42);
    let written = ("written to since", 5, 5, 42);
    let again = ("once more", 9, 9, 42);
    let another = ("another file", 5, -9500, 42);
    let other = ("another file", -9000, -9500, 43);
    let replaced = ("once more", 9, 9, 43);
    let none = ("", 0, 0, 0);
    for data in ["first", "fir", "st", written.0, again.0, another.0] {
        fs::write(t.join(data), data)?;
    }
    fs::create_dir(&s)?;
    fs::write(s.join("a"), "a")?;
    fs::write(s.join("c"), "c")?;
    let repo = backed_up(set_up_repo?, &t)?;
    let backed_up = latest_nodes(&repo)?;

    // What d/s/a, d/s/c, m/s/a and m/s/c were read as (`none`: not there
    // then), and what a and c get.
    for (read, a, c) in [
        ([old, old, written, written], "first", "first"),
        ([old, old, cut_otherwise, cut_otherwise], "first", "first"),
        ([old, old, old, cut_otherwise], "first", "first"),
        ([old, written, written, again], "first", "written to since"),
        ([old, written, old, written], "first", "written to since"),
        ([old, another, old, another], "first", "another file"),
        ([old, another, old, again], "first", "another file"),
        ([old, none, none, another], "first", "another file"),
        ([old, other, replaced, written], "first", "another file"),
    ] {
        let mut nodes = backed_up.clone();
        nodes.retain_mut(|(path, node)| {
            let names = ["d/s/a", "d/s/c", "m/s/a", "m/s/c"];
            let Some(i) = names.iter().position(|name| path.ends_with(name)) else {
                return true;
            };
            let (data, ctime, mtime, inode) = read[i];
            let parts = data.split('+').filter(|part| !part.is_empty());
            let blobs = parts.flat_map(|part| {
                let part = backed_up.iter().find(|(path, _)| path.ends_with(part));
                part.expect("backed up").1.content.clone().unwrap()
            });
            node.content = Some(blobs.collect());
            node.meta.size = data.replace('+', "").len() as u64;
            (node.meta.ctime, node.meta.mtime) = (at(ctime), at(mtime));
            (node.meta.links, node.meta.device_id, node.meta.inode) = (2, 1, inode);
            read[i] != none
        });
        // As the backup read them last: one file, or two.
        let last = |by_d: usize| {
            if read[by_d + 2] == none {
                read[by_d]
            } else {
                read[by_d + 2]
            }
        };
        let ((now_a, .., inode_a), (now_c, .., inode_c)) = (last(0), last(1));
        for there in ["the tree itself", "emptied", "not there yet"] {
            let opts = RestoreOptions::default().backup_start(at(0));
            for opts in [
                opts,
                opts.delete(true),
                opts.verify_existing(true),
                opts.exact(true),
            ] {
                fs::remove_dir_all(&s)?;
                if there != "not there yet" {
                    fs::create_dir(&s)?;
                }
                if there == "the tree itself" {
                    fs::write(s.join("c"), now_c.replace('+', ""))?;
                    if inode_a == inode_c {
                        fs::hard_link(s.join("c"), s.join("a"))?;
                    } else {
                        fs::write(s.join("a"), now_a.replace('+', ""))?;
                    }
                }
                let planned = restore_nodes(&repo, &dir, opts, true, &nodes)?;
                let restored = restore_nodes(&repo, &dir, opts, false, &nodes)?;
                let what = format!("{read:?}, {there}, {opts:?}");
                assert_eq!(restored, planned, "{what}");
                assert_eq!(restored[3], 0, "{what}");
                for (name, data) in [("a", a), ("c", c)] {
                    for dir in ["d", "m"] {
                        let path = t.join(dir).join("s").join(name);
                        assert_eq!(fs::read_to_string(path)?, data, "{dir}/s/{name}: {what}");
                    }
                }
                let links = if a == c { 2 } else { 1 };
                assert_eq!(fs::metadata(s.join("a"))?.nlink(), links, "{what}");
                // Again, over what that left.
                let again = restore_nodes(&repo, &dir, opts, false, &nodes)?;
                assert_eq!(again, [0; 4], "again: {what}");
            }
        }
    }
    Ok(())
}

/// BackOtter (QA 32): the same for a file mounted alone, `m/log` a bind
/// mount of `d/log`: as the first of the two was read, whole, with a
/// warning where it was written to between the reads. With another inode
/// number the second was another file at backup: it is left out, an error,
/// and the restore fails for it, once the rest is there. Restored where
/// nothing is mounted, each has a file of its own.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_over_a_file_mounted_twice(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let at = |secs: i64| jiff::Timestamp::from_second(1_700_000_000 + secs).ok();

    let name = "test_restore_over_a_file_mounted_twice";
    let make = |dir: &Path| -> Result<()> {
        for name in ["d", "m"] {
            fs::create_dir_all(dir.join("test").join(name))?;
            fs::write(dir.join("test").join(name).join("log"), "")?;
        }
        Ok(())
    };
    let Some(dir) = in_bind_mounts(name, make, &[("test/d/log", "test/m/log")])? else {
        return Ok(());
    };
    let t = dir.join("test");
    fs::write(t.join("written"), "written to since")?;
    fs::write(t.join("d/log"), "first")?;
    let repo = backed_up(set_up_repo?, &t)?;
    let mut nodes = latest_nodes(&repo)?;
    let written = contents_of(&repo, "written")?;
    for (path, node) in &mut nodes {
        if path.ends_with("log") {
            (node.meta.ctime, node.meta.mtime) = (at(-9000), at(-9000));
        }
        if path.ends_with("m/log") {
            assert_eq!(node.meta.links, 1);
            (node.meta.ctime, node.meta.mtime) = (at(5), at(5));
            (node.content, node.meta.size) = (Some(written.clone()), 16);
        }
    }
    let mut others = nodes.clone();
    for (path, node) in &mut others {
        node.meta.inode += u64::from(path.ends_with("m/log"));
    }

    let opts = RestoreOptions::default().backup_start(at(0));
    for opts in [
        opts,
        opts.delete(true),
        opts.verify_existing(true),
        opts.exact(true),
    ] {
        for (nodes, errors) in [(&nodes, 0), (&others, 1)] {
            fs::write(t.join("d/log"), "written to since")?;
            for (dry_run, files) in [(true, 1), (false, 1), (false, 0)] {
                let restored = restore_or_fail(&repo, &dir, opts, dry_run, nodes)?;
                let bytes = files * "first".len() as u64;
                let lost = if dry_run { 0 } else { errors };
                let figures = ([0, files, bytes, errors], lost);
                assert_eq!(restored, figures, "{opts:?}, {dry_run}");
                let now = if dry_run { "written to since" } else { "first" };
                for name in ["d/log", "m/log"] {
                    assert_eq!(fs::read_to_string(t.join(name))?, now, "{name}: {opts:?}");
                }
            }

            let target = tempdir()?;
            let restored = restore_nodes(&repo, target.path(), opts, false, nodes)?;
            assert_eq!(restored, [3, 0, 16 + 5 + 16, 0], "{opts:?}");
            for (name, data) in [("d/log", "first"), ("m/log", "written to since")] {
                let path = target.path().join("test").join(name);
                assert_eq!(fs::read_to_string(path)?, data, "{name}: {opts:?}");
            }
        }
    }
    Ok(())
}

/// BackOtter (QA 32): with `--exact`, a hard-linked file that is mounted at
/// another of its names keeps its inode, as nothing can take its place
/// there, and so its names stay one file, with its contents: the mounted
/// one was cut off the others, or left as it was, an error either way. But
/// where it has a name that the snapshot hasn't got, outside the
/// destination, nothing is written to it: the mounted name is left as it
/// is, an error, and the others get a file of their own; so again at the
/// next restore, when the one outside is its only name. Read before the
/// file was written to, the mounted one has what the others were read with
/// after that, with a warning, as they come first.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_exact_over_a_mounted_file_with_links(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_exact_over_a_mounted_file_with_links";
    let make = |dir: &Path| -> Result<()> {
        for name in ["d", "m"] {
            fs::create_dir_all(dir.join("dest/test").join(name))?;
            fs::write(dir.join("dest/test").join(name).join("a"), "")?;
        }
        Ok(())
    };
    let Some(dir) = in_bind_mounts(name, make, &[("dest/test/d/a", "dest/test/m/a")])? else {
        return Ok(());
    };
    let dest = dir.join("dest");
    let t = dest.join("test");
    let names = ["d/a", "d/b", "m/a"].map(|name| t.join(name));
    fs::write(&names[0], "backed up")?;
    fs::hard_link(&names[0], &names[1])?;
    fs::write(t.join("before"), "read before")?;
    let repo = backed_up(set_up_repo?, &t)?;
    let nodes = latest_nodes(&repo)?;

    let opts = RestoreOptions::default().exact(true);
    let outside = dir.join("new");
    for others in [&[][..], &["dest/new"], &["new"], &["dest/new", "new"]] {
        for there in ["backed up", "written to since"] {
            for name in others {
                fs::hard_link(&names[0], dir.join(name))?;
            }
            fs::write(&names[0], there)?;
            let left = others.contains(&"new");
            for round in 0..2 {
                let restored = restore_nodes(&repo, &dest, opts, false, &nodes)?;
                let what = format!("{others:?}, {there}, {round}");
                assert_eq!(restored[3], u64::from(left), "{what}");
                let first = fs::metadata(&names[0])?;
                assert_eq!(first.nlink(), 2, "{what}");
                for name in &names {
                    let left = left && *name == names[2];
                    let data = if left { there } else { "backed up" };
                    assert_eq!(fs::read_to_string(name)?, data, "{what}");
                    assert_eq!(fs::metadata(name)?.ino() != first.ino(), left, "{what}");
                }
                if left {
                    assert_eq!(fs::read_to_string(&outside)?, there, "{what}");
                }
            }
            if left {
                for name in &names[..2] {
                    fs::remove_file(name)?;
                    fs::hard_link(&outside, name)?;
                }
                fs::remove_file(&outside)?;
            }
        }
    }

    let mut nodes = nodes;
    for (path, node) in &mut nodes {
        node.meta.ctime = jiff::Timestamp::from_second(1_700_000_005).ok();
        if path.ends_with("m/a") {
            node.meta.ctime = jiff::Timestamp::from_second(1_600_000_000).ok();
            node.meta.size = "read before".len() as u64;
            node.content = Some(contents_of(&repo, "before")?);
        }
    }
    let start = jiff::Timestamp::from_second(1_700_000_000).ok();
    let restored = restore_nodes(&repo, &dest, opts.backup_start(start), false, &nodes)?;
    assert_eq!(restored, [0, 1, 9, 0]);
    assert_eq!(fs::read_to_string(&names[2])?, "backed up");
    Ok(())
}

/// BackOtter (QA 32): the same for a file that had one name at backup, and
/// has got another since, outside the destination (`cp -al`), or that is
/// gone from its own name, replaced there by another file (an editor's
/// rename): it is left as it is where it is mounted, an error each, whether
/// that comes before its own name or after, and at the next restore too. The
/// restore broke its own name off, and then wrote into it, by the mounted
/// one, without an error: what is outside had the snapshot's contents. A
/// file that has its one name elsewhere, where it is mounted from (a
/// container's `/etc/hosts`), is written in place.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_exact_over_a_mounted_file_linked_since(
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    let name = "test_restore_exact_over_a_mounted_file_linked_since";
    let make = |dir: &Path| -> Result<()> {
        for name in ["a", "b", "c"] {
            fs::create_dir_all(dir.join("dest/test").join(name))?;
            fs::write(dir.join("dest/test").join(name).join("conf"), "backed up")?;
        }
        for name in ["hosts", "dest/test/hosts"] {
            fs::write(dir.join(name), "backed up")?;
        }
        Ok(())
    };
    let mounts = [
        ("dest/test/b/conf", "dest/test/a/conf"),
        ("dest/test/b/conf", "dest/test/c/conf"),
        ("hosts", "dest/test/hosts"),
    ];
    let Some(dir) = in_bind_mounts(name, make, &mounts)? else {
        return Ok(());
    };
    let dest = dir.join("dest");
    let t = dest.join("test");
    let repo = backed_up(set_up_repo?, &t)?;
    let nodes = latest_nodes(&repo)?;
    let (conf, outside) = (t.join("b/conf"), dir.join("outside"));
    let read = |name: &str| fs::read_to_string(t.join(name));

    let opts = RestoreOptions::default().exact(true);
    for replaced in [false, true] {
        fs::write(&conf, "written to since")?;
        fs::hard_link(&conf, &outside)?;
        if replaced {
            fs::write(t.join("b/new"), "written anew")?;
            fs::rename(t.join("b/new"), &conf)?;
        }
        for round in 0..2 {
            fs::write(dir.join("hosts"), "written to since")?;
            let restored = restore_nodes(&repo, &dest, opts, false, &nodes)?;
            let what = format!("replaced: {replaced}, {round}");
            assert_eq!(fs::read_to_string(&outside)?, "written to since", "{what}");
            assert_eq!(restored[3], 2, "{what}");
            for (name, data) in [
                ("a/conf", "written to since"),
                ("b/conf", "backed up"),
                ("c/conf", "written to since"),
                ("hosts", "backed up"),
            ] {
                assert_eq!(read(name)?, data, "{name}, {what}");
            }
            assert_eq!(fs::read_to_string(dir.join("hosts"))?, "backed up");
        }
        fs::remove_file(&conf)?;
        fs::rename(&outside, &conf)?;
        let restored = restore_nodes(&repo, &dest, opts, false, &nodes)?;
        assert_eq!(restored[1..], [1, 9, 0], "all its names in the snapshot");
        for name in ["a/conf", "b/conf", "c/conf"] {
            assert_eq!(read(name)?, "backed up", "{name}");
        }
    }
    Ok(())
}

/// BackOtter (QA 32): with `--exact`, what the destination has under a name
/// of the snapshot's, and by another outside, stays as it is there, contents,
/// mode and times, whatever is restored to: a file, by a symlink that leads
/// to it too, or a directory, one that can't be listed too. Over a file, and
/// into such a directory, the restore wrote to both names, without a word.
#[rstest]
#[cfg(not(windows))]
fn test_restore_exact_into_each_kind_of_destination(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let chmod = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
    let source = tempdir()?;
    for name in ["linked", "single"] {
        let file = source.path().join(name);
        fs::write(&file, "as backed up")?;
        chmod(&file, 0o640)?;
        filetime::set_file_mtime(&file, filetime::FileTime::from_unix_time(2000, 0))?;
    }
    let [linked, other] = ["linked", "other"].map(|name| source.path().join(name));
    fs::hard_link(linked, other)?;
    let repo = backed_up(set_up_repo?, source.path())?;

    let opts = RestoreOptions::default().exact(true);
    for kind in ["file", "symlink", "missing", "unlisted", "empty", "filled"] {
        for (name, data) in ["linked", "single"]
            .into_iter()
            .flat_map(|name| [(name, "written to since"), (name, "as backed up")])
        {
            let case = format!("{kind}, {name}, {data}");
            let top = tempdir()?;
            let [outside, live, real] = ["outside", "live", "real"].map(|n| top.path().join(n));
            fs::write(&outside, data)?;
            chmod(&outside, 0o600)?;
            filetime::set_file_mtime(&outside, filetime::FileTime::from_unix_time(1000, 0))?;
            fs::create_dir(&live)?;
            let file = live.join(name);
            match kind {
                "missing" | "empty" => {}
                "symlink" => {
                    fs::hard_link(&outside, &real)?;
                    symlink(&real, &file)?;
                }
                _ => fs::hard_link(&outside, &file)?,
            }
            let (path, dest) = match kind {
                "unlisted" | "empty" | "filled" => ("latest:test".to_string(), &live),
                _ => (format!("latest:test/{name}"), &file),
            };
            let node = repo.node_from_snapshot_path(&path, |_| true)?;
            let nodes: rustic_core::RusticResult<Vec<_>> =
                repo.ls(&node, &LsOptions::default())?.collect();
            chmod(&live, if kind == "unlisted" { 0o311 } else { 0o755 })?;
            let restored = restore_nodes(&repo, dest, opts, false, &nodes?);
            let listed = fs::read_dir(&live).is_ok();
            chmod(&live, 0o755)?;
            assert_eq!(restored?[3], u64::from(!listed), "{case}");

            for (path, data, mode, mtime) in [
                (&outside, data, 0o600, 1000),
                (&file, "as backed up", 0o640, 2000),
            ] {
                assert_eq!(fs::read_to_string(path)?, data, "{case}");
                let m = fs::metadata(path)?;
                assert_eq!((m.mode() & 0o777, m.mtime()), (mode, mtime), "{case}");
            }
            assert_eq!(fs::metadata(&outside)?.nlink(), 1, "{case}");
            assert_eq!(file.is_symlink(), kind == "symlink", "{case}");
        }
    }
    Ok(())
}

/// BackOtter (QA 32): with `--exact`, a file that is mounted at names of
/// the snapshot's, and has all of its own outside the destination, is left
/// as it is, an error for each name: nothing can take its place, and the
/// restore keeps off what has other names.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_exact_over_a_file_from_outside(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_exact_over_a_file_from_outside";
    let make = |dir: &Path| -> Result<()> {
        fs::create_dir_all(dir.join("dest/test"))?;
        for name in ["a", "dest/test/x", "dest/test/y"] {
            fs::write(dir.join(name), "backed up")?;
        }
        fs::hard_link(dir.join("a"), dir.join("b"))?;
        Ok(fs::hard_link(dir.join("a"), dir.join("c"))?)
    };
    let mounts = [("a", "dest/test/x"), ("a", "dest/test/y")];
    let Some(dir) = in_bind_mounts(name, make, &mounts)? else {
        return Ok(());
    };
    let dest = dir.join("dest");
    let source = dest.join("test");
    let repo = backed_up(set_up_repo?, &source)?;
    let nodes = latest_nodes(&repo)?;
    fs::write(dir.join("a"), "written to since")?;
    let opts = RestoreOptions::default().exact(true);
    let restored = restore_nodes(&repo, &dest, opts, false, &nodes)?;
    assert_eq!(restored[3], 2);
    // And where one of them is all there is to restore to.
    let x = repo.node_from_snapshot_path("latest:test/x", |_| true)?;
    let one = [(PathBuf::new(), x)];
    let restored = restore_nodes(&repo, &source.join("x"), opts, false, &one)?;
    assert_eq!(restored, [0, 0, 0, 1]);
    assert_eq!(fs::read_to_string(dir.join("a"))?, "written to since");
    Ok(())
}

/// BackOtter (QA 32): the same for a file that is mounted on a name of its
/// own, in a directory that the destination has by two more paths. By those
/// nothing is mounted there, but the name can't be replaced either: each is
/// left as it is, an error, and so is the one that the file is mounted on.
/// The others were said to have the contents, by the first, which got none,
/// and the file, outside too, had the snapshot's times: the next restore
/// took it for right.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_exact_over_a_file_mounted_on_itself(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_exact_over_a_file_mounted_on_itself";
    let make = |dir: &Path| -> Result<()> {
        for name in ["a", "b", "c"] {
            fs::create_dir_all(dir.join("dest/test").join(name))?;
        }
        fs::write(dir.join("outside"), "backed up")?;
        let log = dir.join("dest/test/c/log");
        Ok(fs::hard_link(dir.join("outside"), log)?)
    };
    let mounts = [
        ("dest/test/c", "dest/test/a"),
        ("dest/test/c", "dest/test/b"),
        ("dest/test/c/log", "dest/test/c/log"),
    ];
    let Some(dir) = in_bind_mounts(name, make, &mounts)? else {
        return Ok(());
    };
    let dest = dir.join("dest");
    let source = dest.join("test");
    let repo = backed_up(set_up_repo?, &source)?;
    let linked = latest_nodes(&repo)?;
    let mut single = linked.clone();
    for (_, node) in single.iter_mut().filter(|(_, node)| node.is_file()) {
        assert_eq!(node.meta.links, 2);
        (node.meta.links, node.meta.device_id) = (1, 0);
    }
    let outside = dir.join("outside");
    fs::write(&outside, "written to since")?;
    let written = fs::metadata(&outside)?.modified()?;
    let opts = RestoreOptions::default().exact(true);
    for nodes in [&linked, &single] {
        for round in 0..2 {
            let restored = restore_nodes_unlike_planned(&repo, &dest, opts, nodes)?;
            assert_eq!(restored, [0, 0, 0, 3], "{round}");
            assert_eq!(fs::read_to_string(&outside)?, "written to since");
            assert_eq!(fs::metadata(&outside)?.modified()?, written, "{round}");
        }
    }
    Ok(())
}

/// BackOtter (QA 32): where a later name of a hard-linked file can't be
/// linked to the first, as something is mounted on it by another path, that
/// is an error by each path to it, not by the first alone.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_a_link_not_made_by_two_paths(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_a_link_not_made_by_two_paths";
    let make = |dir: &Path| -> Result<()> {
        for name in ["a", "b", "c"] {
            fs::create_dir_all(dir.join("test").join(name))?;
        }
        Ok(fs::write(dir.join("test/c/y"), "another")?)
    };
    let mounts = [
        ("test/c", "test/a"),
        ("test/c", "test/b"),
        ("test/c/y", "test/c/y"),
    ];
    let Some(dir) = in_bind_mounts(name, make, &mounts)? else {
        return Ok(());
    };
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("a"))?;
    fs::write(s.join("a/x"), "contents")?;
    fs::hard_link(s.join("a/x"), s.join("a/y"))?;
    let repo = backed_up(set_up_repo?, s)?;
    let nodes = by_each_path(&latest_nodes(&repo)?, ["a", "b", "c"]);
    let restored = restore_nodes_unlike_planned(&repo, &dir, RestoreOptions::default(), &nodes)?;
    assert_eq!(restored, [1, 1, 16, 3]);
    for other in ["a", "b", "c"] {
        let dir = dir.join("test").join(other);
        for name in ["x", "y"] {
            assert_eq!(fs::read_to_string(dir.join(name))?, "contents", "{name}");
        }
    }
    Ok(())
}

/// BackOtter (QA 32): the same where the inode that such a name keeps is
/// another file's of the snapshot, which is mounted there and so keeps it:
/// the name has that one's contents, an error by each path to it, not by the
/// first alone, and sets nothing on it.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_exact_over_another_files_inode(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_exact_over_another_files_inode";
    let make = |dir: &Path| -> Result<()> {
        for name in ["a", "b", "c"] {
            fs::create_dir_all(dir.join("test").join(name))?;
        }
        let c = dir.join("test/c");
        fs::write(c.join("log"), "written to since")?;
        fs::hard_link(c.join("log"), c.join("log.1"))?;
        Ok(fs::hard_link(c.join("log"), c.join("file"))?)
    };
    let mounts = [
        ("test/c", "test/a"),
        ("test/c", "test/b"),
        ("test/c/log", "test/c/file"),
    ];
    let Some(dir) = in_bind_mounts(name, make, &mounts)? else {
        return Ok(());
    };
    let source = tempdir()?;
    let a = source.path().join("a");
    let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    fs::create_dir(&a)?;
    fs::write(a.join("file"), "a file")?;
    fs::write(a.join("log"), "a log")?;
    File::open(a.join("log"))?.set_modified(then)?;
    fs::hard_link(a.join("log"), a.join("log.1"))?;
    let repo = backed_up(set_up_repo?, source.path())?;
    let mut nodes = by_each_path(&latest_nodes(&repo)?, ["a", "b", "c"]);
    let of = |name: &str| nodes.iter().position(|(path, _)| path.ends_with(name));
    let (mounted, log) = (of("c/file").expect("c/file"), of("c/log").expect("c/log"));
    nodes[mounted].1 = nodes[log].1.clone();

    let opts = RestoreOptions::default().exact(true);
    let restored = restore_nodes_unlike_planned(&repo, &dir, opts, &nodes)?;
    assert_eq!(restored, [0, 1, 5, 2]);
    for other in ["a", "b", "c"] {
        for name in ["file", "log", "log.1"] {
            let path = dir.join("test").join(other).join(name);
            assert_eq!(fs::read_to_string(&path)?, "a log", "{other}/{name}");
            assert_eq!(fs::metadata(&path)?.modified()?, then, "{other}/{name}");
        }
    }
    Ok(())
}

/// BackOtter: the nodes `read` of a snapshot of the directory test, as one
/// would have them that found test/a by each of the paths `dirs` there.
#[cfg(target_os = "linux")]
fn by_each_path(
    read: &[(PathBuf, rustic_core::repofile::Node)],
    dirs: [&str; 3],
) -> Vec<(PathBuf, rustic_core::repofile::Node)> {
    let (a, mut nodes): (Vec<_>, Vec<_>) =
        (read.iter().cloned()).partition(|(path, _)| path.starts_with("test/a"));
    for dir in dirs {
        nodes.extend(a.iter().map(|(path, node)| {
            let path = path.to_str().expect("utf-8");
            let path = path.replacen("test/a", &format!("test/{dir}"), 1);
            (PathBuf::from(path), node.clone())
        }));
    }
    nodes
}

/// BackOtter (QA 32): where the destination has a directory (b), or a file
/// (d/log), by two paths, and the first is mounted read-only (a, c/log, the
/// latter from a name that is gone since), what is there is restored by the
/// other: it stayed as it was, with an error by the first path alone, and
/// with `--exact` a file with a name outside got the snapshot's times.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_by_the_path_that_can_be_written(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_by_the_path_that_can_be_written";
    let make = |dir: &Path| -> Result<()> {
        for name in ["a", "b", "c", "d"] {
            fs::create_dir_all(dir.join("dest/test").join(name))?;
        }
        Ok(fs::write(dir.join("dest/test/c/log"), "")?)
    };
    let script = format!(
        "cd \"${CHILD_TEST_DIR}/dest/test\" && echo > d/old && ln -f d/old d/log &&
         mount --bind b a && mount -o remount,bind,ro a &&
         mount --bind d/old c/log && mount -o remount,bind,ro c/log &&
         rm d/old && exec \"$@\""
    );
    let Some(dir) = in_a_child(name, make, &script)? else {
        return Ok(());
    };
    let dest = dir.join("dest");
    let t = dest.join("test");
    let names = ["b/one", "b/x", "d/log"].map(|name| t.join(name));
    let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    for path in &names {
        fs::write(path, "backed up")?;
        File::open(path)?.set_modified(then)?;
    }
    fs::hard_link(&names[1], t.join("b/y"))?;
    let repo = backed_up(set_up_repo?, &t)?;
    let nodes = latest_nodes(&repo)?;
    let opts = RestoreOptions::default();
    let modes = [
        opts,
        opts.delete(true),
        opts.verify_existing(true),
        opts.exact(true),
    ];
    for (there, opts) in ["changed", "linked", "missing", "right"]
        .into_iter()
        .flat_map(|there| modes.map(|opts| (there, opts)))
    {
        let what = format!("{there}: {opts:?}");
        let outside = [dir.join("one"), dir.join("x")];
        for path in names.iter().filter(|_| there != "right") {
            fs::write(path, "written to since")?;
        }
        let written = fs::metadata(&names[0])?.modified()?;
        for (from, to) in names.iter().zip(&outside) {
            match there {
                "linked" => fs::hard_link(from, to)?,
                "missing" => fs::remove_file(from)?,
                _ => {}
            }
        }
        if there == "missing" {
            fs::remove_file(t.join("b/y"))?;
        }
        let (_, lost) = restore_or_fail(&repo, &dest, opts, false, &nodes)?;
        assert_eq!(lost, 0, "{what}");
        for name in [
            "b/one", "b/x", "b/y", "d/log", "a/one", "a/x", "a/y", "c/log",
        ] {
            let path = t.join(name);
            assert_eq!(fs::read_to_string(&path)?, "backed up", "{name}: {what}");
            assert_eq!(fs::metadata(&path)?.modified()?, then, "{name}: {what}");
        }
        let inode = |name: &str| Some(fs::metadata(t.join(name)).ok()?.ino());
        assert_eq!(inode("b/x"), inode("b/y"), "{what}");
        if there == "linked" {
            for path in &outside {
                if opts.exact {
                    assert_eq!(fs::read_to_string(path)?, "written to since", "{what}");
                    assert!(fs::metadata(path)?.modified()? >= written, "{what}");
                }
                fs::remove_file(path)?;
            }
        }
    }
    Ok(())
}

/// BackOtter (QA 32): a name that can't be linked to the first, as it is on
/// another mount in the destination (or another file system, or subvolume),
/// has the contents in a file of its own, and is an error; it wasn't there
/// at all. Its other names there are linked to it.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_a_link_across_a_mount(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_a_link_across_a_mount";
    let make = |dir: &Path| -> Result<()> {
        fs::create_dir(dir.join("elsewhere"))?;
        fs::create_dir(dir.join("test"))?;
        Ok(())
    };
    let Some(dir) = in_bind_mounts(name, make, &[("elsewhere", "test/m")])? else {
        return Ok(());
    };
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("d"))?;
    fs::create_dir(s.join("m"))?;
    fs::write(s.join("d/a"), "contents")?;
    let names = ["d/a", "d/b", "m/c", "m/e"];
    for name in &names[1..] {
        fs::hard_link(s.join("d/a"), s.join(name))?;
    }
    let repo = backed_up(set_up_repo?, s)?;
    let nodes = latest_nodes(&repo)?;

    let t = dir.join("test");
    let opts = RestoreOptions::default();
    for opts in [
        opts,
        opts.delete(true),
        opts.verify_existing(true),
        opts.exact(true),
    ] {
        // Into the empty directories, then over what that left.
        for (files, bytes) in [(2, 16), (0, 0)] {
            let restored = restore_nodes(&repo, &dir, opts, false, &nodes)?;
            assert_eq!(restored, [files, 0, bytes, 1], "{opts:?}");
            let mut inodes = Vec::new();
            for name in names {
                assert_eq!(
                    fs::read_to_string(t.join(name))?,
                    "contents",
                    "{name}: {opts:?}"
                );
                let m = fs::metadata(t.join(name))?;
                assert_eq!(m.nlink(), 2, "{name}: {opts:?}");
                inodes.push(m.ino());
            }
            assert_eq!((inodes[0], inodes[2]), (inodes[1], inodes[3]), "{opts:?}");
        }
        for name in names {
            fs::remove_file(t.join(name))?;
        }
    }
    Ok(())
}

/// BackOtter (QA 32): a restore lists no directory for each file in it,
/// which took a time that grew with the square of their number: a later
/// name of a hard-linked file, there as a link to another file of the
/// snapshot's (trees that rotate), gets its link in a directory that can't
/// be read too. As root any can.
#[rstest]
#[cfg(unix)]
fn test_restore_links_in_a_directory_not_read(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let (source, target) = (tempdir()?, tempdir()?);
    let (s, t) = (source.path(), target.path().join("test"));
    for dir in ["0", "1", "2"] {
        fs::create_dir(s.join(dir))?;
        fs::create_dir_all(t.join(dir))?;
    }
    fs::write(s.join("0/f"), "new")?;
    fs::hard_link(s.join("0/f"), s.join("1/f"))?;
    fs::write(s.join("2/f"), "old")?;
    fs::write(t.join("1/f"), "old")?;
    fs::hard_link(t.join("1/f"), t.join("2/f"))?;
    fs::set_permissions(t.join("1"), fs::Permissions::from_mode(0o300))?;

    let repo = backed_up(set_up_repo?, s)?;
    let nodes = latest_nodes(&repo)?;
    let opts = RestoreOptions::default();
    let restored = restore_nodes(&repo, target.path(), opts, false, &nodes)?;
    assert_eq!(restored, [1, 0, 3, 0]);
    for (name, data) in [("0/f", "new"), ("1/f", "new"), ("2/f", "old")] {
        assert_eq!(fs::read_to_string(t.join(name))?, data, "{name}");
    }
    assert_eq!(fs::metadata(t.join("0/f"))?.nlink(), 2);
    Ok(())
}

/// BackOtter (QA 32): where the system refuses a hard link that nothing
/// said it would (into another directory, here, under Landlock; into one
/// with another project ID or encryption policy; on a file system without
/// any), the name has the contents in a file of its own, holes and all, an
/// error. It was missing. Its other names there are linked to it.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_a_link_refused(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_a_link_refused";
    let landlock = "exec setpriv --nnp --landlock-access fs:make-sock \"$@\"";
    let Some(dir) = in_a_child(name, |_| Ok(()), landlock)? else {
        return Ok(());
    };
    let source = tempdir()?;
    let s = source.path();
    let names = ["d/a", "d/b", "e/c", "e/d", "f/g"];
    for dir in ["d", "e", "f"] {
        fs::create_dir(s.join(dir))?;
    }
    let mut file = File::create(s.join("d/a"))?;
    file.write_all(b"contents")?;
    _ = file.seek(SeekFrom::Start(3 << 20))?;
    file.write_all(b"and more")?;
    let data = fs::read(s.join("d/a"))?;
    let repo = backed_up(set_up_repo?, s)?;
    let mut nodes = latest_nodes(&repo)?;
    let first = Path::new("test").join(names[0]);
    let at = nodes.partition_point(|(path, _)| *path < first);
    let file = nodes.remove(at).1;
    assert!(file.is_file());
    for name in names {
        let mut node = file.clone();
        node.name = name[2..].to_string();
        (node.meta.device_id, node.meta.links) = (1, 5);
        let at = nodes.partition_point(|(path, _)| *path < Path::new("test").join(name));
        nodes.insert(at, (Path::new("test").join(name), node));
    }

    let t = dir.join("test");
    let opts = RestoreOptions::default();
    for opts in [opts, opts.delete(true), opts.exact(true)] {
        for files in [1, 0] {
            let restored = restore_nodes(&repo, &dir, opts, false, &nodes)?;
            assert_eq!((restored[0], restored[3]), (files, 2), "{opts:?}");
            let mut inodes = Vec::new();
            for name in names {
                assert!(fs::read(t.join(name))? == data, "{name}: {opts:?}");
                let m = fs::metadata(t.join(name))?;
                assert_eq!(m.mtime(), fs::metadata(s.join("d/a"))?.mtime(), "{name}");
                assert!(m.blocks() * 512 < m.len(), "{name}: {opts:?}");
                inodes.push(m.ino());
            }
            assert_eq!((inodes[0], inodes[2]), (inodes[1], inodes[3]), "{opts:?}");
            inodes.dedup();
            assert_eq!(inodes.len(), 3, "{opts:?}");
        }
        fs::remove_dir_all(&t)?;
    }
    Ok(())
}

/// BackOtter (QA 32): on an overlay, a file that is hard-linked in a lower
/// layer has an inode of its own once it is written to, and its other names
/// keep the old contents. Two files of the snapshot that are one there, with
/// the same contents, are both restored. The second was left as it was,
/// without an error, as if it had got them with the first.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_over_links_in_a_lower_layer(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_over_links_in_a_lower_layer";
    let make = |dir: &Path| -> Result<()> {
        for dir in ["lower/test", "upper", "work", "mnt"].map(|name| dir.join(name)) {
            fs::create_dir_all(dir)?;
        }
        fs::write(dir.join("lower/test/a"), "old")?;
        Ok(fs::hard_link(
            dir.join("lower/test/a"),
            dir.join("lower/test/b"),
        )?)
    };
    let overlay = "cd \"$BKO_CHILD_TEST_DIR\" && mount -t overlay overlay -o \
        lowerdir=lower,upperdir=upper,workdir=work,userxattr mnt && exec \"$@\"";
    let Some(dir) = in_a_child(name, make, overlay)? else {
        return Ok(());
    };
    let source = tempdir()?;
    for name in ["a", "b"] {
        fs::write(source.path().join(name), "backed up")?;
    }
    let repo = backed_up(set_up_repo?, source.path())?;
    restore_to(&repo, &dir.join("mnt"), RestoreOptions::default())?;
    for name in ["a", "b"] {
        let data = fs::read_to_string(dir.join("mnt/test").join(name))?;
        assert_eq!(data, "backed up", "{name}");
    }
    Ok(())
}

/// BackOtter (QA 32): on an overlay a file is said to be in the subvolume of
/// btrfs that its layer has it in, but hard links are made between any two
/// names, and so stay. Each was lost where a directory is in another layer
/// than the first name's, an error, and those there broken off. As root.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_links_on_an_overlay_over_btrfs(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let Some([overlay, _btrfs]) = overlay_over_btrfs([true; 2], |[lower, upper]| {
        fs::create_dir_all(lower.join("test/d"))?;
        fs::create_dir_all(upper.join("test/e"))?;
        Ok(fs::write(lower.join("test/d/old"), "old")?)
    })?
    else {
        return Ok(());
    };

    let source = tempdir()?;
    let s = source.path();
    let names = ["d/a", "d/old", "e/b", "top"];
    fs::create_dir(s.join("d"))?;
    fs::create_dir(s.join("e"))?;
    fs::write(s.join(names[0]), "contents")?;
    for name in &names[1..] {
        fs::hard_link(s.join(names[0]), s.join(name))?;
    }
    let repo = backed_up(set_up_repo?, s)?;
    let nodes = latest_nodes(&repo)?;
    let opts = RestoreOptions::default();
    for opts in [opts, opts, opts.exact(true)] {
        let restored = restore_nodes(&repo, &overlay.mnt, opts, false, &nodes)?;
        assert_eq!(restored[3], 0, "{opts:?}");
        for name in names {
            let path = overlay.mnt.join("test").join(name);
            assert_eq!(fs::read_to_string(&path)?, "contents", "{name}: {opts:?}");
            assert_eq!(fs::metadata(path)?.nlink(), 4, "{name}: {opts:?}");
        }
    }
    Ok(())
}

/// BackOtter (QA 32): on an overlay over btrfs a directory is said to be in
/// another subvolume, or in none, once something in it changes and it is in
/// the upper layer. It stays the same for a restore, which comes to it by two
/// paths (b is mounted from a): the second name with other contents is left
/// out, an error. It was linked over the first, a/two, without one, and still
/// was where one layer alone is on btrfs. As root.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_by_two_paths_on_an_overlay_over_btrfs(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    let s = source.path();
    for (names, data) in [
        (["a/one", "a/two"], "backed up"),
        (["b/new", "b/two"], "another"),
    ] {
        let [first, other] = names.map(|name| s.join(name));
        fs::create_dir(first.parent().expect("in a directory"))?;
        fs::write(&first, data)?;
        fs::hard_link(first, other)?;
    }
    let repo = backed_up(set_up_repo?, s)?;
    let nodes = latest_nodes(&repo)?;

    for on_btrfs in [[true, true], [true, false], [false, true]] {
        let Some([overlay, _btrfs]) = overlay_over_btrfs(on_btrfs, |[lower, _]| {
            let [a, b] = ["test/a", "test/b"].map(|dir| lower.join(dir));
            fs::create_dir_all(&a)?;
            fs::create_dir(b)?;
            fs::write(a.join("one"), "old")?;
            Ok(fs::hard_link(a.join("one"), a.join("two"))?)
        })?
        else {
            return Ok(());
        };
        let t = overlay.mnt.join("test");
        let bind = LoopFs {
            _scratch: tempdir()?,
            mnt: t.join("b"),
        };
        let mut mount = std::process::Command::new("mount");
        let mount = mount.arg("--bind").arg(t.join("a")).arg(&bind.mnt);
        assert!(ok(mount));

        let opts = RestoreOptions::default();
        let (_, lost) = restore_or_fail(&repo, &overlay.mnt, opts, false, &nodes)?;
        let there = ["a/one", "a/two", "a/new"].map(|name| fs::read_to_string(t.join(name)).ok());
        let expected = ["backed up", "backed up", "another"].map(|data| Some(data.to_string()));
        assert_eq!((there, lost), (expected, 1), "{on_btrfs:?}");
    }
    Ok(())
}

/// BackOtter (QA 32): files in two subvolumes of the btrfs that an overlay's
/// lower layer is on can have one inode number, and keep that in the upper
/// layer, where nothing else but the time tells them apart, which is one tick
/// of the clock for these. Each gets its contents, and its links, and
/// `--delete` removes one that has the number of another. The first alone was
/// restored, with an error for each other, and a link was taken for made,
/// without one, the file there left as it was. As root.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_files_with_one_number_on_an_overlay(set_up_repo: Result<RepoOpen>) -> Result<()> {
    const DIRS: usize = 9;
    let source = tempdir()?;
    let first = source.path().join("0/linked");
    for n in 0..DIRS {
        let dir = source.path().join(n.to_string());
        fs::create_dir(&dir)?;
        fs::write(dir.join("own"), format!("backed up in {n}"))?;
        fs::write(dir.join("same"), "backed up")?;
        if n == 0 {
            fs::write(&first, "backed up, linked")?;
        } else {
            fs::hard_link(&first, dir.join("linked"))?;
        }
    }
    let repo = backed_up(set_up_repo?, source.path())?;
    let nodes = latest_nodes(&repo)?;

    let opts = RestoreOptions::default();
    for on_btrfs in [[true, true], [true, false]] {
        // Which of the linked files are in the upper layer already.
        for changed in [0..0, 1..2, 0..DIRS] {
            for opts in [opts, opts.delete(true), opts.exact(true)] {
                let case = format!("{on_btrfs:?}, {changed:?}: {opts:?}");
                let Some([overlay, _btrfs]) = overlay_over_btrfs(on_btrfs, |[lower, _]| {
                    fs::create_dir(lower.join("test"))?;
                    for dir in (0..DIRS).map(|n| lower.join("test").join(n.to_string())) {
                        let mut make = std::process::Command::new("btrfs");
                        assert!(ok(make.args(["subvolume", "create"]).arg(&dir)));
                        for name in ["own", "same", "linked", "extra"] {
                            fs::write(dir.join(name), "old")?;
                        }
                    }
                    Ok(())
                })?
                else {
                    return Ok(());
                };
                let path = |n: usize, name| overlay.mnt.join(format!("test/{n}/{name}"));
                for n in changed.clone() {
                    fs::write(path(n, "linked"), "changed")?;
                }
                for round in 0..2 {
                    let restored = restore_nodes(&repo, &overlay.mnt, opts, false, &nodes)?;
                    assert_eq!(restored[3], 0, "{round}, {case}");
                    for n in 0..DIRS {
                        for (name, data) in [
                            ("own", &*format!("backed up in {n}")),
                            ("same", "backed up"),
                            ("linked", "backed up, linked"),
                        ] {
                            let there = fs::read_to_string(path(n, name))?;
                            assert_eq!(there, data, "{n}/{name}, {round}, {case}");
                        }
                        let links = fs::metadata(path(n, "linked"))?.nlink();
                        assert_eq!(links, DIRS as u64, "{n}, {round}, {case}");
                        let removes = opts.delete || opts.exact;
                        assert_eq!(path(n, "extra").exists(), !removes, "{n}, {case}");
                    }
                }
            }
        }
    }
    Ok(())
}

/// BackOtter (QA 32): a destination given as a symlink to a directory on
/// another mount (or file system, or subvolume) is there for its own names
/// as for those below it, also where the snapshot has a node for it, at no
/// path (`--exact`, `--target-metadata`): a hard link between them is made,
/// and stays. It was lost, an error, at every restore.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_into_a_symlink_to_a_mount(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_into_a_symlink_to_a_mount";
    let make = |dir: &Path| -> Result<()> {
        fs::create_dir_all(dir.join("elsewhere/sub/old"))?;
        fs::create_dir(dir.join("mounted"))?;
        Ok(std::os::unix::fs::symlink("mounted", dir.join("link"))?)
    };
    let Some(dir) = in_bind_mounts(name, make, &[("elsewhere", "mounted")])? else {
        return Ok(());
    };
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("sub"))?;
    fs::write(s.join("sub/below"), "contents")?;
    fs::hard_link(s.join("sub/below"), s.join("top"))?;
    let repo = backed_up(set_up_repo?, s)?;
    let mut nodes = latest_nodes(&repo)?;
    for (path, _) in &mut nodes {
        *path = path.strip_prefix("test")?.to_path_buf();
    }
    assert_eq!(nodes[0].0, Path::new(""));

    let dest = dir.join("link");
    let opts = RestoreOptions::default();
    for opts in [opts, opts.exact(true)] {
        for (files, bytes) in [(1, 8), (0, 0)] {
            let restored = restore_nodes(&repo, &dest, opts, false, &nodes)?;
            assert_eq!(restored, [files, 0, bytes, 0], "{opts:?}");
            let [top, below] = ["top", "sub/below"].map(|name| fs::metadata(dest.join(name)));
            let (top, below) = (top?, below?);
            assert_eq!((top.ino(), top.nlink()), (below.ino(), 2), "{opts:?}");
        }
        fs::remove_file(dest.join("top"))?;
        fs::remove_file(dest.join("sub/below"))?;
    }
    Ok(())
}

/// BackOtter (QA 32): which name of the snapshot gets which place in a
/// destination with directories or files mounted in it, what is an error,
/// and what `--delete` leaves; and a second restore changes nothing. Each of
/// these cases once went wrong, or does without a condition of the rule.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_names_that_share_places(set_up_repo: Result<RepoOpen>) -> Result<()> {
    /// The versions of the files' contents, and when each was written, in
    /// seconds since the backup began. And a symlink.
    const VERSIONS: &[(&str, i64)] = &[
        ("first", -9),
        ("other", -8),
        ("since", 5),
        ("unread", 5),
        ("link", -9),
    ];
    /// Of each: what is there, every file's contents and names; what is
    /// mounted in it (`from>at`; `>>`: it wasn't at backup); the names in the
    /// snapshot (`name=version#inode`, where that isn't `first#5`); what is
    /// there then, with the names that the snapshot hasn't got but `--delete`
    /// leaves; the errors, or, where names are left out, the plan's, and for
    /// how many the restore fails (`errors, lost`); and with which options:
    /// none (`p`), `--delete`, `--verify-existing`, `--exact`.
    const CASES: &[&str] = &[
        // Read by three paths, and written to since the first: one file at
        // backup, which has the first version. If they weren't one, or it
        // wasn't written to, each other name is an error.
        "old:n/f | n>m n>z | m/f n/f=since z/f=since | first:m/f,n/f,z/f | 0 | pdve",
        "old:n/f | n>>m n>>z | m/f n/f=since z/f=since | first:m/f,n/f,z/f | 2, 2 | pdve",
        "old:n/f | n>m n>z | m/f n/f=other z/f=other | first:m/f,n/f,z/f | 2, 2 | pdve",
        // The first path to it wasn't read.
        "old:n/f | n>m | m/f=unread n/f | first:m/f,n/f | 0 | pdve",
        // Links that are right already stay, by both paths.
        "first:n/f,n/g | n>m | m/f m/g n/f n/g | first:m/f,m/g,n/f,n/g | 0 | pdve",
        // No link leads from a to m, but one does to n, which has m's file
        // by then.
        " | n>m | a/f m/f n/f | first:a/f,m/f,n/f | 0 | pdve",
        // Of two such files, each keeps its links.
        " | y>b z>c | b/f b/g c/f c/g y/f y/g z/f z/g \
         | first:b/f,b/g,y/f,y/g first:c/f,c/g,z/f,z/g | 1 | pdve",
        // y/g isn't there yet when a/f would be linked to it.
        " | y>b | a/f b/f b/g y/g | first:a/f first:b/f,b/g,y/g | 1 | pdve",
        // Another file has n/f's place, with the same contents or others:
        // n/g isn't linked to that.
        " | n>>m | a/f m/f=first#6 n/f n/g | first:a/f,n/g first:m/f,n/f | 0 | pdve",
        " | n>>m | m/f=other#6 n/f n/g | other:m/f,n/f first:n/g | 1, 1 | pdve",
        // A symlink in the snapshot takes no place of a file's either.
        "old:n/f | n>>m | m/f n/f=link#6 | first:m/f,n/f | 2 | pdve",
        // What a directory replaced in n isn't in its way in m any more, nor
        // with --dry-run.
        "old:n/s | n>m | m/s/f n/s/f | first:m/s/f,n/s/f | 0 | pdve",
        // What makes way for a link in n is no file of the snapshot's.
        "old:n/f,n/g | n>z | a/f n/f z/f | first:a/f,n/f,z/f | 0 | pdve",
        // A file mounted at one of its names is one with them. --exact, for
        // which it has names too many, leaves that name for last.
        "old:n/f,n/g | n/f>a/log | a/log n/f=since n/g=since | first:a/log,n/f,n/g | 0 | pdv",
        "old:n/f,n/g | n/f>a/log | a/log n/f=since n/g=since | since:a/log,n/f,n/g | 0 | e",
        // --delete leaves m/f and m/g, which weren't there yet when the
        // backup read m: they are n/f and n/g.
        "old:n/f,n/g | n>m n/f>a/log | a/log m/h=other#6 n/f=since n/g=since \
         | first:a/log,n/f,n/g,m/f,m/g other:m/h,n/h | 0 | pdv",
        "old:n/f,n/g | n>m n/f>a/log | a/log m/h=other#6 n/f=since n/g=since \
         | since:a/log,n/f,n/g,m/f,m/g other:m/h,n/h | 0 | e",
        // Or mounted on one of them.
        "old:n/f,n/g | n/f>n/g | n/f n/g | first:n/f,n/g | 0 | pdve",
        // Mounted at a name of another file, it isn't one of its names.
        "old:n/f,n/g,n/h | n/f>m/log | m/log=other#6 n/f n/g \
         | other:m/log,n/h first:n/f,n/g | 0 | pdve",
        // Its last name there is a later name of another file: that becomes
        // a link to the other's first.
        "old:n/x | n/x>>m/log | a/f=first#6 m/log n/x=first#6 | first:a/f,n/x first:m/log | 0 | pdve",
        // Under --exact the name it is mounted at comes last, and finds its
        // place taken by a file that kept the inode.
        "first:a/f,b/f | b/f>>m/log y>z | a/f a/g b/f=first#6 m/log=other#7 z/g=first#6 \
         | first:a/f,a/g first:b/f,m/log first:z/g | 1, 1 | e",
        "first:c/g,n/f | n>b n/f>>m/log | b/f c/g c/x m/log=other#7 n/f \
         | first:b/f,c/g,c/x,m/log,n/f | 1, 1 | pdve",
        // One mounted from names that the snapshot hasn't got is a file of
        // its own, and keeps the last of them.
        "old:a/x | a/x>m/log | a/log m/log | first:a/log first:m/log,a/x | 1 | pdve",
        "old:a/x,a/y | a/x>m/log | a/log m/log | first:a/log first:m/log,a/y | 1 | pdve",
        // What it is mounted on has its place by another path.
        "old:x | m>p x>m/log | m/log p/log=other#6 | first:m/log,x other:p/log | 0 | pdve",
        // A directory mounted from below one that the snapshot hasn't got:
        // --delete can't remove that.
        " | x/n>m | m/f | first:m/f,x/n/f | 0 | pv",
        " | x/n>m | m/f | first:m/f,x/n/f | 1 | de",
    ];

    let name = "test_restore_names_that_share_places";
    let Some(top) = in_bind_mounts(name, |_| Ok(()), &[])? else {
        return Ok(());
    };
    let source = tempdir()?;
    fs::create_dir(source.path().join("dir"))?;
    for (version, _) in VERSIONS {
        let path = source.path().join(version);
        match *version {
            "link" => std::os::unix::fs::symlink("first", path)?,
            _ => fs::write(path, version)?,
        }
    }
    let repo = backed_up(set_up_repo?, source.path())?;
    let backed_up = latest_nodes(&repo)?;
    let node = |name: &str| {
        let node = backed_up.iter().find(|(path, _)| path.ends_with(name));
        node.expect("backed up").1.clone()
    };
    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let start = jiff::Timestamp::from_second(1_700_000_000)?;
    let plain = RestoreOptions::default()
        .origin(SnapshotOrigin::of(&snap))
        .backup_start(start);

    for case in CASES {
        let [there, mounts, read, then, errors, modes] =
            <[&str; 6]>::try_from(case.split('|').map(str::trim).collect::<Vec<_>>()).unwrap();
        let files = |files: &'static str| -> Vec<(&str, Vec<&str>)> {
            let files = files
                .split_whitespace()
                .map(|file| file.split_once(':').unwrap());
            files
                .map(|(data, names)| (data, names.split(',').collect()))
                .collect()
        };
        let (there, then) = (files(there), files(then));
        let mounts: Vec<_> = mounts
            .split_whitespace()
            .map(|mount| mount.split_once('>').unwrap())
            .map(|(from, at)| (from, at.trim_start_matches('>'), !at.starts_with('>')))
            .collect();
        let read: Vec<_> = read
            .split_whitespace()
            .map(|name| {
                let (name, inode) = name.split_once('#').unwrap_or((name, "5"));
                let (name, version) = name.split_once('=').unwrap_or((name, "first"));
                (name, version, inode.parse::<u64>().unwrap())
            })
            .collect();

        let mut nodes = std::collections::BTreeMap::new();
        for &(path, version, inode) in &read {
            for dir in Path::new(path).ancestors().skip(1) {
                let mut node = node("dir");
                let was = mounts
                    .iter()
                    .find(|(_, at, was)| *was && Path::new(at) == dir);
                let was = was.map_or(dir, |(from, ..)| Path::new(from)).as_os_str();
                node.meta.inode =
                    100 + u64::from(was.as_encoded_bytes().first().copied().unwrap_or(0));
                _ = nodes.insert(Path::new("test").join(dir), node);
            }
            let mut node = node(version);
            if version == "unread" {
                (node.content, node.meta.size) = (Some(Vec::new()), 0);
                let attributes = &mut node.meta.generic_attributes;
                attributes.set_u64("illumos.unread_size", 5);
            }
            let written = VERSIONS
                .iter()
                .find(|(name, _)| *name == version)
                .unwrap()
                .1;
            let written = jiff::SignedDuration::from_secs(written);
            node.meta.mtime = Some(start.checked_add(written)?);
            node.meta.ctime = node.meta.mtime;
            node.meta.inode = inode;
            node.meta.links = read.iter().filter(|other| other.2 == inode).count() as u64;
            node.meta.device_id = u64::from(node.meta.links > 1);
            _ = nodes.insert(Path::new("test").join(path), node);
        }
        let nodes = nodes.into_iter().map(|(path, mut node)| {
            node.name = path.file_name().unwrap().to_string_lossy().into_owned();
            (path, node)
        });
        let nodes: Vec<_> = nodes.collect();

        for mode in modes.chars() {
            let what = format!("{mode}: {case}");
            let opts = match mode {
                'd' => plain.delete(true),
                'v' => plain.verify_existing(true),
                'e' => plain.exact(true),
                _ => plain,
            };
            let dest = tempfile::tempdir_in(&top)?;
            let t = dest.path().join("test");
            for (data, names) in &there {
                for name in names {
                    fs::create_dir_all(t.join(name).parent().unwrap())?;
                    if *name == names[0] {
                        fs::write(t.join(name), data)?;
                    } else {
                        fs::hard_link(t.join(names[0]), t.join(name))?;
                    }
                }
            }
            for (from, at, _) in &mounts {
                let (from, at) = (t.join(from), t.join(at));
                if from.is_file() {
                    fs::create_dir_all(at.parent().unwrap())?;
                    _ = File::options().append(true).create(true).open(&at)?;
                } else {
                    fs::create_dir_all(&from)?;
                    fs::create_dir_all(&at)?;
                }
                let mut mount = std::process::Command::new("mount");
                assert!(ok(mount.arg("--bind").arg(from).arg(at)), "{what}");
            }

            let (errors, lost) = errors.split_once(", ").unwrap_or((errors, "0"));
            let (errors, lost) = (errors.parse::<u64>()?, lost.parse::<u64>()?);
            let restored = restore_or_fail(&repo, dest.path(), opts, false, &nodes)?;
            assert_eq!((restored.0[3], restored.1), (errors, lost), "{what}");
            let mut inodes = std::collections::BTreeSet::new();
            for (data, names) in &then {
                let first = fs::metadata(t.join(names[0]))?;
                assert!(inodes.insert(first.ino()), "{}: {what}", names[0]);
                for name in names {
                    let path = t.join(name);
                    assert_eq!(fs::read_to_string(&path)?, *data, "{name}: {what}");
                    assert_eq!(fs::metadata(path)?.ino(), first.ino(), "{name}: {what}");
                }
                if let Some((_, written)) = VERSIONS.iter().find(|(version, _)| version == data) {
                    assert_eq!(
                        first.mtime(),
                        start.as_second() + written,
                        "{}: {what}",
                        names[0]
                    );
                }
            }
            for (_, names) in &there {
                for name in names {
                    let mut left = then.iter().flat_map(|(_, names)| names);
                    let is = left.any(|left| Path::new(left).starts_with(name));
                    let is = is || !"de".contains(mode);
                    assert_eq!(t.join(name).exists(), is, "{name}: {what}");
                }
            }
            let again = restore_or_fail(&repo, dest.path(), opts, false, &nodes)?;
            assert_eq!(again, ([0, 0, 0, errors], lost), "again: {what}");
            for (data, names) in &then {
                for name in names {
                    let is = fs::read_to_string(t.join(name))?;
                    assert_eq!(is, *data, "again {name}: {what}");
                }
            }
        }
    }
    Ok(())
}

/// BackOtter (QA 32): `--dry-run` says what the restore does then
/// ([`restore_nodes`] compares them): what that has replaced by the time it
/// comes to a name is taken for replaced, as a symlink in a directory's
/// place, or a hard link to another file. On file systems that clone too, as
/// root (a loop XFS and btrfs).
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_does_what_the_dry_run_says(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    /// Of each: what is there (`name=contents`, `name=:other`, a hard link,
    /// `name=>target`, a symlink, `name=/`, a directory), and the snapshot's
    /// names, each contents three bytes. `!`: something is in the way that
    /// only `--delete` removes.
    const CASES: &[&str] = &[
        // Below a symlink in a directory's place all is new.
        "a/x=old! b=>a | a/x=one b/x=two",
        "a/x=one b=>a | a/x=one b/x=two",
        "a/x=old! b=>a | a/x=one b/x=one",
        "a/x=old! b/c=>../a | a/x=one b/c/x=two",
        "usr/lib/f=one lib=>usr/lib | lib/f=one usr=/",
        "a/x=two a/y=:a/x b=>a | a/x=one a/y=two b/x=two b/y=:b/x",
        "a/b/x=one c=>a | a/b/x=one c/b/x=two c/b/y=one",
        // So is a file in the place of a symlink, or of an empty directory.
        "a=one x=>a | a=one x=one",
        "a=one x=/ | a=one x=one",
        "a=one x=two | a/x=one x=>a",
        // A directory goes with all that is in it, or stays.
        "! x/y=one | x=one",
        "! x/y=two z=:x/y | x=one z=one",
        "! x/y=one x/z=>y | x=>a z=one",
        "! x/y/z=/ | x=one",
        // One file there is two in the snapshot.
        "x=two y=:x | x=one y=two",
        "x=one y=:x | x=one y=two",
        "x=six y=:x z=:x | x=one y=two z=six",
        "x=two y=:x z=:x | x=one y=two",
        "x=two y=:x | x=unread y=two",
        // Or it has a name too many for the one that it is there.
        "x=two y=:x z=:x | x=one y=:x",
        "x=two y=:x | x=one y=:x",
        "x=two y=one z=:x | x=one y=:x",
        "x=two y=:x z=one | x=two y=one z=:x",
        "x=>a y=two z=:y | x=two y=:x z=one",
    ];

    let source = tempdir()?;
    fs::create_dir(source.path().join("dir"))?;
    for contents in ["one", "two", "six", "unread"] {
        fs::write(source.path().join(contents), contents)?;
    }
    std::os::unix::fs::symlink("a", source.path().join("link"))?;
    let repo = backed_up(set_up_repo?, source.path())?;
    let backed_up = latest_nodes(&repo)?;
    let names = |names: &'static str| -> Vec<_> {
        let names = names.split_whitespace();
        names.map(|name| name.split_once('=').unwrap()).collect()
    };
    let nodes_of = |read: &[(&'static str, &'static str)]| -> Vec<_> {
        let mut nodes = std::collections::BTreeMap::new();
        for (path, what) in read {
            for dir in Path::new(path).ancestors().skip(1) {
                _ = nodes.insert(Path::new("test").join(dir), ("dir", *path));
            }
            let is = what.strip_prefix(':');
            let first = is.map_or(*what, |first| read.iter().find(|n| n.0 == first).unwrap().1);
            let version = match first {
                "/" => "dir",
                link if link.starts_with('>') => "link",
                contents => contents,
            };
            _ = nodes.insert(Path::new("test").join(path), (version, is.unwrap_or(path)));
        }
        let links = nodes.clone();
        let nodes = nodes.into_iter().enumerate();
        let nodes = nodes.map(|(number, (path, (version, first)))| {
            let node = backed_up.iter().find(|(path, _)| path.ends_with(version));
            let mut node = node.unwrap().1.clone();
            node.name = path.file_name().unwrap().to_string_lossy().into_owned();
            node.meta.inode = 1000 + number as u64;
            if !["dir", "link"].contains(&version) {
                let first = Path::new("test").join(first);
                node.meta.inode = 1 + links.keys().position(|path| *path == first).unwrap() as u64;
                let same = links.values().filter(|other| **other == links[&path]);
                node.meta.links = same.count() as u64;
                node.meta.device_id = u64::from(node.meta.links > 1);
                node.meta.mtime = Some(jiff::Timestamp::UNIX_EPOCH);
            }
            if version == "unread" {
                (node.content, node.meta.size) = (Some(Vec::new()), 0);
                let attributes = &mut node.meta.generic_attributes;
                attributes.set_u64("illumos.unread_size", 5);
            }
            (path, node)
        });
        nodes.collect()
    };

    let plain = RestoreOptions::default();
    let modes = [
        plain,
        plain.delete(true),
        plain.verify_existing(true),
        plain.exact(true),
    ];
    for mkfs in [None, Some("mkfs.xfs"), Some("mkfs.btrfs")] {
        let mounted = mkfs.map(loop_fs).transpose()?.flatten();
        let top = match (mkfs, &mounted) {
            (None, _) => std::env::temp_dir(),
            (_, Some(mounted)) => mounted.mnt.clone(),
            _ => continue,
        };
        for (case, opts) in CASES.iter().flat_map(|case| modes.map(|opts| (case, opts))) {
            let what = format!("{mkfs:?} {case} {opts:?}");
            let (blocked, case) = (case.strip_prefix('!'))
                .map_or((false, *case), |case| (!opts.delete && !opts.exact, case));
            let (there, read) = case.split_once('|').unwrap();
            let read = names(read);
            let nodes = nodes_of(&read);
            let dest = tempfile::tempdir_in(&top)?;
            let t = dest.path().join("test");
            for (name, what) in names(there) {
                let path = t.join(name);
                fs::create_dir_all(path.parent().unwrap())?;
                match what.split_at(1) {
                    ("/", _) => fs::create_dir(path)?,
                    (":", other) => fs::hard_link(t.join(other), path)?,
                    (">", target) => std::os::unix::fs::symlink(target, path)?,
                    _ => fs::write(path, what)?,
                }
            }
            let restored = restore_nodes(&repo, dest.path(), opts, false, &nodes);
            let done = restored.as_ref().is_ok_and(|figures| figures[3] == 0);
            assert_eq!(done, !blocked, "{what}: {restored:?}");
            if blocked {
                // A directory in a file's way has that one's mode now, and
                // can't be removed as it is but by root.
                for path in read.iter().map(|(name, _)| t.join(name)) {
                    if path.is_dir() {
                        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
                    }
                }
                continue;
            }
            for (name, contents) in &read {
                let first = contents.strip_prefix(':');
                let first = first.and_then(|first| read.iter().find(|name| name.0 == first));
                let contents = first.map_or(*contents, |first| first.1);
                if !contents.starts_with(['/', '>']) {
                    let is = fs::read_to_string(t.join(name))?;
                    assert_eq!(is, contents.replace("unread", ""), "{name}: {what}");
                }
            }
            // One whose contents weren't backed up is made anew.
            let unread = u64::from(read.iter().any(|(_, contents)| *contents == "unread"));
            let again = restore_nodes(&repo, dest.path(), opts, false, &nodes)?;
            assert_eq!(again, [0, unread, 0, 0], "again: {what}");
        }
    }
    Ok(())
}

/// BackOtter (QA 32): a file whose contents can't be written by one path
/// (m, mounted read-only since the plan was made) gets no times by the other
/// either: with its size they would say that it is right, and the next
/// restore would leave it. It is an error by each path, there or not, also
/// where the other had a warning alone (log, written to between the reads),
/// or has the place of another name's link (linked, whose first names are
/// restored at c and d): the second said nothing.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_failed_contents_by_another_path(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_failed_contents_by_another_path";
    let make = |dir: &Path| -> Result<()> {
        fs::create_dir_all(dir.join("test/n"))?;
        Ok(fs::create_dir(dir.join("test/d"))?)
    };
    let mounts = [("test/d", "test/c"), ("test/n", "test/m")];
    let Some(dir) = in_bind_mounts(name, make, &mounts)? else {
        return Ok(());
    };
    let t = dir.join("test");
    let remount = |how: &str| {
        let mut mount = std::process::Command::new("mount");
        ok(mount.args(["-o", how]).arg(t.join("m")))
    };
    let source = tempdir()?;
    let s = source.path();
    fs::write(s.join("linked"), "right")?;
    for sub in ["c", "d", "m", "n"] {
        fs::create_dir(s.join(sub))?;
        fs::hard_link(s.join("linked"), s.join(sub).join("linked"))?;
    }
    fs::remove_file(s.join("linked"))?;
    for sub in ["m", "n"] {
        for name in ["f", "new"] {
            fs::write(s.join(sub).join(name), "right")?;
        }
        fs::write(s.join(sub).join("log"), sub)?;
    }
    let repo = backed_up(set_up_repo?, s)?;
    for name in ["f", "linked", "log"] {
        fs::write(t.join("n").join(name), "wrong")?;
    }

    let at = |secs: i64| jiff::Timestamp::from_second(1_700_000_000 + secs).ok();
    let mut nodes = latest_nodes(&repo)?;
    for (path, node) in &mut nodes {
        if ["test/m", "test/n"].contains(&path.to_str().expect("utf-8")) {
            node.meta.inode = 1;
        } else if path.ends_with("log") {
            (node.meta.inode, node.meta.ctime) = (2, at(5));
        }
    }
    let ls = nodes.iter().cloned().map(Ok);
    let opts = RestoreOptions::default().backup_start(at(0));
    let dest = LocalDestination::new(dir.to_str().expect("utf-8"), true, false)?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    assert!(remount("remount,bind,ro"));
    test_log::capture();
    let err = repo.restore(plan, &opts, ls, &dest);
    let err = err.expect_err("read-only").to_string();
    assert!(err.contains("could not be restored"), "{err}");
    for name in ["f", "linked", "log", "new"].map(Path::new) {
        for path in ["test/m", "test/n"].map(|dir| Path::new(dir).join(name)) {
            let line = format!("restore {}: contents not restored", path.display());
            let said = test_log::lines(&line);
            assert_eq!(said.len(), 1, "{}: {said:?}", path.display());
        }
    }
    for (name, data) in [
        ("d/linked", "right"),
        ("n/f", "wrong"),
        ("n/linked", "wrong"),
    ] {
        assert_eq!(fs::read_to_string(t.join(name))?, data, "{name}");
    }
    assert!(remount("remount,bind,rw"));
    _ = restore_nodes(&repo, &dir, opts, false, &nodes)?;
    for (name, data) in [
        ("f", "right"),
        ("linked", "right"),
        ("log", "m"),
        ("new", "right"),
    ] {
        assert_eq!(fs::read_to_string(t.join("n").join(name))?, data, "{name}");
    }
    Ok(())
}

/// BackOtter (QA 32): the names of a hard-linked file on a read-only mount
/// (a, of z) are linked by the other paths to them, or not: a/s/two can't
/// be, as something else is mounted over z/s, and is an error then. It was
/// taken for linked to a/one, as it was before z/one was.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_links_seen_on_a_read_only_mount(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let name = "test_restore_links_seen_on_a_read_only_mount";
    let make = |dir: &Path| -> Result<()> {
        for name in ["dest/test/a", "dest/test/z/s", "over"] {
            fs::create_dir_all(dir.join(name))?;
        }
        Ok(())
    };
    let script = format!(
        "cd \"${CHILD_TEST_DIR}/dest/test\" && echo old > z/one && ln -f z/one z/s/two &&
         ln -f z/one z/three && mount --bind z a && mount -o remount,bind,ro a &&
         mount --bind ../../over z/s && exec \"$@\""
    );
    let Some(dir) = in_a_child(name, make, &script)? else {
        return Ok(());
    };
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("b"))?;
    fs::create_dir_all(s.join("z/s"))?;
    fs::write(s.join("b/first"), "backed up")?;
    for name in ["z/one", "z/s/two", "z/three"] {
        fs::hard_link(s.join("b/first"), s.join(name))?;
    }
    let repo = backed_up(set_up_repo?, s)?;
    let mut nodes = latest_nodes(&repo)?;
    let by_z: Vec<_> = (nodes.iter().cloned())
        .filter_map(|(path, node)| {
            let path = path.strip_prefix("test/z").ok()?.to_path_buf();
            Some((Path::new("test/a").join(path), node))
        })
        .collect();
    nodes.extend(by_z);
    nodes.sort_by(|(a, _), (b, _)| a.cmp(b));

    let dest = dir.join("dest");
    let t = dest.join("test");
    for round in 0..2 {
        test_log::capture();
        let restored = restore_nodes(&repo, &dest, RestoreOptions::default(), false, &nodes)?;
        let said = test_log::lines("hard link not made by another path to it");
        assert_eq!(said.len(), round + 1, "{said:?}, {restored:?}");
        assert!(
            said[round].1.starts_with("restore test/a/s/two: "),
            "{said:?}"
        );
        for (name, data) in [
            ("a/one", "backed up"),
            ("a/s/two", "old\n"),
            ("a/three", "backed up"),
            ("z/s/two", "backed up"),
        ] {
            assert_eq!(fs::read_to_string(t.join(name))?, data, "{name}, {round}");
        }
        let inodes = ["a/one", "a/three", "b/first"].map(|name| fs::metadata(t.join(name)));
        let inodes = inodes.map(|there| there.map(|there| there.ino()).ok());
        assert_eq!(inodes, [inodes[0]; 3], "{round}");
    }
    Ok(())
}

/// BackOtter: in a child process, the directory its parent made for it, with
/// what `make` put in it and, in this order, each of `mounts` in it: a bind
/// mount of the first path at the second, which is made if it isn't there.
/// In the parent, `None`, after it ran the test `name` of this module again,
/// alone in a child process with mounts of its own, and checked that it
/// passed; or, with why, where it can't have any.
#[cfg(target_os = "linux")]
fn in_bind_mounts(
    name: &str,
    make: impl Fn(&Path) -> Result<()>,
    mounts: &[(&str, &str)],
) -> Result<Option<PathBuf>> {
    let make = |dir: &Path| {
        make(dir)?;
        for (_, to) in mounts {
            if !dir.join(to).exists() {
                fs::create_dir(dir.join(to))?;
            }
        }
        Ok(())
    };
    let mounts = mounts.iter().map(|(from, to)| {
        format!("mount --bind \"${CHILD_TEST_DIR}/{from}\" \"${CHILD_TEST_DIR}/{to}\" && ")
    });
    let script = mounts.collect::<String>() + "exec \"$@\"";
    in_a_child(name, make, &script)
}

/// BackOtter: the directory of [`in_a_child`]'s child process.
#[cfg(target_os = "linux")]
const CHILD_TEST_DIR: &str = "BKO_CHILD_TEST_DIR";

/// BackOtter: as [`in_bind_mounts`], in a child process that the shell
/// `script` starts (`"$@"`) in a mount namespace of its own.
#[cfg(target_os = "linux")]
fn in_a_child(
    name: &str,
    make: impl Fn(&Path) -> Result<()>,
    script: &str,
) -> Result<Option<PathBuf>> {
    if let Some(dir) = std::env::var_os(CHILD_TEST_DIR) {
        return Ok(Some(PathBuf::from(dir)));
    }
    let dir = tempdir()?;
    make(dir.path())?;
    let root = nix::unistd::geteuid().is_root();
    let child = |program: &std::ffi::OsStr| {
        let mut cmd = std::process::Command::new("unshare");
        _ = cmd
            .arg(if root { "-m" } else { "-rm" })
            .args(["sh", "-c", script, "sh"])
            .arg(program)
            .env(CHILD_TEST_DIR, dir.path());
        cmd
    };
    if !ok(&mut child("true".as_ref())) {
        eprintln!("skipped: not in a mount namespace of its own: {script}");
        return Ok(None);
    }
    let child_test = format!("integration::restore::{name}");
    let out = child(std::env::current_exe()?.as_ref())
        .args(["--exact", &child_test, "--nocapture", "--test-threads=1"])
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

/// BackOtter (QA 32): of two names of the snapshot that a case-insensitive
/// directory takes for one entry, the first has it, with its contents
/// whole, and the second is left out, an error, for which the restore fails;
/// both contents were written into it. Where nothing was there, the one
/// whose blob is written first has it. On macOS, or as root (a loop ext4).
#[rstest]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn test_restore_two_names_of_one_entry(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    fs::write(source.path().join("A"), "first")?;
    fs::write(source.path().join("b"), "another file")?;
    let repo = backed_up(set_up_repo?, source.path())?;
    let mut nodes = latest_nodes(&repo)?;
    let versions = [("first", 1000), ("another file", 2000)];
    for (path, node) in &mut nodes {
        if node.is_file() {
            (node.meta.links, node.meta.device_id, node.meta.inode) = (2, 1, 42);
            let (_, mtime) = versions[usize::from(path.ends_with("b"))];
            node.meta.mtime = Some(jiff::Timestamp::from_second(mtime)?);
        }
        if path.ends_with("b") {
            path.set_file_name("a");
        }
    }

    #[cfg(target_os = "linux")]
    let Some(loop_fs) = loop_ext4_casefold()? else {
        return Ok(());
    };
    #[cfg(target_os = "linux")]
    let dst = loop_fs.mnt.join("dst");
    #[cfg(target_os = "macos")]
    let scratch = tempdir()?;
    #[cfg(target_os = "macos")]
    let dst = scratch.path().join("dst");
    let t = dst.join("test");
    fs::create_dir_all(&t)?;
    #[cfg(target_os = "linux")]
    assert!(chattr("+F", &t), "no casefolding on {}", t.display());

    let opts = RestoreOptions::default();
    let all = [opts, opts.delete(true), opts.exact(true)];
    for (opts, linked) in all.into_iter().flat_map(|o| [(o, false), (o, true)]) {
        fs::write(t.join("A"), "what is there")?;
        if fs::read(t.join("a")).is_err() {
            eprintln!("skipped: {} tells A from a", t.display());
            return Ok(());
        }
        let outside = dst.with_file_name("outside");
        if linked {
            fs::hard_link(t.join("A"), &outside)?;
        }
        let restored = restore_or_fail(&repo, &dst, opts, false, &nodes)?;
        let figures = [0, 1, "first".len() as u64, 1];
        assert_eq!(restored, (figures, 1), "{opts:?}");
        assert_eq!(fs::read_to_string(t.join("a"))?, "first", "{opts:?}");
        assert_eq!(fs::read_dir(&t)?.count(), 1);

        if linked {
            fs::remove_file(outside)?;
        }
        fs::remove_file(t.join("A"))?;
        let (_, lost) = restore_or_fail(&repo, &dst, opts, false, &nodes)?;
        assert_eq!(lost, 1, "a name left out without an error: {opts:?}");
        let there = (
            &*fs::read_to_string(t.join("a"))?,
            fs::metadata(t.join("a"))?.mtime(),
        );
        assert!(versions.contains(&there), "{there:?}: {opts:?}");
        assert_eq!(fs::read_dir(&t)?.count(), 1);
        fs::remove_file(t.join("a"))?;

        // A as a later name of a file elsewhere doesn't take a's place.
        let mut first = nodes[1].clone();
        first.0.set_file_name("0");
        let mut with_first = nodes.clone();
        with_first.insert(1, first);
        let restored = restore_or_fail(&repo, &dst, opts, false, &with_first)?;
        assert_eq!(restored, ([2, 0, 17, 1], 0), "{opts:?}");
        for (name, data) in [("0", "first"), ("a", "another file")] {
            assert_eq!(fs::read_to_string(t.join(name))?, data, "{name}: {opts:?}");
            fs::remove_file(t.join(name))?;
        }

        // Whichever of them is left out, its other names have its contents.
        let mut with_more = nodes.clone();
        for (i, name) in [(1, "x"), (1, "y"), (2, "z")] {
            let mut other = nodes[i].clone();
            other.0.set_file_name(name);
            with_more.push(other);
        }
        for _ in 0..8 {
            let (_, lost) = restore_or_fail(&repo, &dst, opts, false, &with_more)?;
            assert_eq!(lost, 1, "{opts:?}");
            let (a, ino) = (fs::read_to_string(t.join("a"))?, |name| {
                Ok::<_, anyhow::Error>(fs::metadata(t.join(name))?.ino())
            });
            for (name, data) in [("x", "first"), ("y", "first"), ("z", "another file")] {
                assert_eq!(fs::read_to_string(t.join(name))?, data, "{name}: {opts:?}");
                assert_eq!(ino(name)? == ino("a")?, a == data, "{name}: {opts:?}");
            }
            assert_eq!(ino("x")?, ino("y")?, "{opts:?}");
            for name in ["a", "x", "y", "z"] {
                fs::remove_file(t.join(name))?;
            }
        }
    }
    Ok(())
}

/// BackOtter (QA 32): a file system can take two names for one entry and make
/// no hard links (FAT): then the first of two names, each a later one of a
/// file, has the place, with a copy, and the second is an error. That had its
/// own file's copy in its place, and nothing said that the first was gone.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_two_names_of_one_entry_without_links(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    for (name, other, data) in [("A", "X", "one file"), ("B", "x", "another file")] {
        fs::write(source.path().join(name), data)?;
        fs::hard_link(source.path().join(name), source.path().join(other))?;
    }
    let repo = backed_up(set_up_repo?, source.path())?;
    let nodes = latest_nodes(&repo)?;
    let Some(fat) = loop_fs_of(64, "mkfs.vfat", &[])? else {
        return Ok(());
    };
    for opts in [
        RestoreOptions::default(),
        RestoreOptions::default().exact(true),
    ] {
        let restored = restore_or_fail(&repo, &fat.mnt, opts, false, &nodes)?;
        assert_eq!(restored, ([2, 0, 20, 2], 0), "{opts:?}");
        let t = fat.mnt.join("test");
        for (name, data) in [("A", "one file"), ("B", "another file"), ("X", "one file")] {
            assert_eq!(fs::read_to_string(t.join(name))?, data, "{name}: {opts:?}");
        }
        assert_eq!(fs::read_dir(&t)?.count(), 3, "{opts:?}");
        fs::remove_dir_all(t)?;
    }
    Ok(())
}

/// BackOtter (QA 32): what a name leads to is looked at again before it is
/// written to: another file of the snapshot's by then (here by a hard link
/// made since the plan) keeps its contents, and the restore fails for the
/// name.
#[rstest]
#[cfg(not(windows))]
fn test_restore_a_name_linked_since_the_plan(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    fs::write(source.path().join("a"), "as it was")?;
    fs::write(source.path().join("b"), "to be written")?;
    let repo = backed_up(set_up_repo?, source.path())?;
    let target = tempdir()?;
    let t = target.path().join("test");
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    fs::write(t.join("b"), "since")?;

    let opts = RestoreOptions::default();
    let nodes = latest_nodes(&repo)?;
    let ls = nodes.iter().cloned().map(Ok);
    let dest = LocalDestination::new(target.path().to_str().expect("utf-8"), true, false)?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    let files = plan.stats.files;
    assert_eq!((files.modify, files.unchanged), (1, 1));
    fs::remove_file(t.join("b"))?;
    fs::hard_link(t.join("a"), t.join("b"))?;
    let restored = repo.restore(plan, &opts, ls, &dest);
    assert_eq!(fs::read_to_string(t.join("a"))?, "as it was");
    assert!(restored.is_err(), "a name left out without an error");
    Ok(())
}

/// BackOtter (QA 32+62): a file whose data can't be had is never opened, so
/// the writer doesn't see that its place is another file's by then (here by a
/// hard link made since the plan; in a case-insensitive directory by its name
/// alone). It is left out all the same: the other file is restored whole, and
/// no error; it got this one's mode, and was taken for lost, without its own
/// times. And the names linked to this one aren't linked to the other.
#[rstest]
#[cfg(not(windows))]
fn test_restore_unread_file_at_another_files_place(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let source = tempdir()?;
    let s = source.path();
    for (name, data, mode) in [
        ("unread-a", "another file", 0o600),
        ("unread-b", "the same", 0o755),
        ("unread-w", "another file", 0o644),
        ("unread-x", "the same", 0o644),
    ] {
        fs::write(s.join(name), data)?;
        fs::set_permissions(s.join(name), fs::Permissions::from_mode(mode))?;
    }
    fs::hard_link(s.join("unread-b"), s.join("unread-c"))?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    let t = target.path().join("test");
    fs::create_dir(&t)?;
    fs::write(t.join("unread-w"), "another file")?;
    fs::write(t.join("unread-x"), "the same")?;

    // b's contents are to come from x, which has others by then; a's from w:
    // were they read from the pack, b's might be with them, if they lie next.
    let opts = RestoreOptions::default();
    let nodes = latest_nodes(&repo)?;
    let ls = nodes.iter().cloned().map(Ok);
    let dest = LocalDestination::new(target.path().to_str().expect("utf-8"), true, false)?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    fs::write(t.join("unread-x"), "not same")?;
    fs::write(t.join("unread-a"), "")?;
    fs::hard_link(t.join("unread-a"), t.join("unread-b"))?;
    test_log::capture();
    let err = repo.restore(plan, &opts, ls, &dest);
    let err = err.expect_err("b not restored").to_string();

    let said = test_log::lines("restore test/unread-");
    let said: Vec<_> = said.iter().map(|(_, line)| line.as_str()).collect();
    assert!(
        said.len() == 2
            && said[0].starts_with("restore test/unread-b: contents not restored: blob ")
            && said[1].starts_with("restore test/unread-c: not linked to test/unread-b"),
        "{said:?}"
    );
    assert!(err.contains("`1` files could not be restored"), "{err}");
    let a = fs::metadata(t.join("unread-a"))?;
    assert_eq!(fs::read_to_string(t.join("unread-a"))?, "another file");
    assert_eq!(a.mode() & 0o7777, 0o600, "another file's mode");
    let mtime = fs::metadata(s.join("unread-a"))?.modified()?;
    assert_eq!(a.modified()?, mtime, "no times");
    assert!(!t.join("unread-c").exists(), "a link to another file");
    Ok(())
}

/// BackOtter (QA 32): a hard-linked file whose first name's place is another
/// file's by the time the writer comes to it (here in a directory that is a
/// symlink to the other's since the plan; in a case-insensitive directory by
/// its name alone) has its contents by its other names all the same: the
/// first that can gets them, in a file of its own, and the rest are linked to
/// that. They weren't there, or stayed as they were. What was at that name
/// keeps what it had by a name outside. One whose data can't be had stays, as
/// it may be the last that has it.
#[rstest]
#[cfg(not(windows))]
fn test_restore_contents_of_a_first_name_without_a_place(
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (source, data) = (tempdir()?, "its own contents, ".repeat(100_000));
    let s = source.path();
    for dir in ["own-a", "own-e", "own-f"] {
        fs::create_dir(s.join(dir))?;
    }
    for (name, data) in [
        ("own-a/c", "another file"),
        ("own-a/d", "another file"),
        ("own-a/z", "not empty"),
        ("own-e/c", &data),
        ("own-e/d", "damaged"),
        ("own-e/z", ""),
        ("own-from", "damaged"),
    ] {
        fs::write(s.join(name), data)?;
    }
    fs::set_permissions(s.join("own-e/c"), fs::Permissions::from_mode(0o751))?;
    for (name, other) in [
        ("own-e/c", "own-f/c"),
        ("own-e/c", "own-g"),
        ("own-e/c", "own-h"),
        ("own-e/d", "own-i"),
        ("own-e/z", "own-j"),
    ] {
        fs::hard_link(s.join(name), s.join(other))?;
    }
    let repo = backed_up(set_up_repo?, s)?;
    let nodes = latest_nodes(&repo)?;
    let said = || test_log::lines("restore test/own-");
    test_log::capture();

    let opts = RestoreOptions::default();
    for opts in [opts, opts.delete(true), opts.exact(true)] {
        let target = tempdir()?;
        let [dst, outside] = ["dest", "outside"].map(|name| target.path().join(name));
        let t = dst.join("test");
        fs::create_dir_all(t.join("own-a"))?;
        for name in ["own-a/c", "own-a/d", "own-a/z", "own-from"] {
            _ = fs::copy(s.join(name), t.join(name))?;
        }
        fs::write(&outside, "outside")?;
        fs::hard_link(&outside, t.join("own-g"))?;
        fs::write(t.join("own-i"), "the last")?;

        let ls = nodes.iter().cloned().map(Ok);
        let dest = LocalDestination::new(dst.to_str().expect("utf-8"), true, false)?;
        let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
        fs::write(t.join("own-from"), "not same")?;
        for name in ["own-e", "own-f"] {
            fs::remove_dir(t.join(name))?;
            symlink("own-a", t.join(name))?;
        }
        let already = said().len();
        let err = repo.restore(plan, &opts, ls, &dest);
        let err = err.expect_err("three left out").to_string();

        assert!(err.contains("`3` files could not be restored"), "{err}");
        let mut said = said().split_off(already);
        said.sort();
        let said: Vec<_> = said.iter().map(|(_, line)| line.as_str()).collect();
        let place = "its place is another file's of the snapshot, with other contents";
        let want = [
            &format!("restore test/own-e/c: contents not restored: {place}"),
            "restore test/own-e/d: contents not restored: blob ",
            &format!("restore test/own-e/z: contents not restored: {place}"),
            "restore test/own-f/c: not linked to test/own-e/c, whose place is another file's",
            "restore test/own-i: not linked to test/own-e/d, which couldn't be restored",
        ];
        let as_wanted = (said.iter().zip(want)).all(|(line, want)| line.starts_with(want));
        assert!(said.len() == want.len() && as_wanted, "{opts:?}: {said:#?}");
        for (name, want) in [
            ("own-a/c", "another file"),
            ("own-a/d", "another file"),
            ("own-a/z", "not empty"),
            ("own-g", &data),
            ("own-h", &data),
            ("own-i", "the last"),
            ("own-j", ""),
        ] {
            let there = fs::read_to_string(t.join(name));
            let is_right = there.as_ref().is_ok_and(|there| there == want);
            assert!(is_right, "{name}: {there:.50?}, {opts:?}");
        }
        assert_eq!(fs::read_to_string(&outside)?, "outside", "{opts:?}");
        let [g, h, was] = [t.join("own-g"), t.join("own-h"), s.join("own-g")].map(fs::metadata);
        let (g, h, was) = (g?, h?, was?);
        assert_eq!((g.ino(), g.nlink()), (h.ino(), 2), "{opts:?}");
        assert_eq!(g.mode() & 0o7777, 0o751, "{opts:?}");
        assert_eq!(g.modified()?, was.modified()?, "{opts:?}");
    }
    Ok(())
}

/// BackOtter (QA 32+62): the same where something else comes to the place of
/// such a file only after the contents are written, by the metadata pass: a
/// hard link or a symlink of the snapshot's, under a name that a
/// case-insensitive directory takes for the same (here in a directory that is
/// a symlink to the other since the plan). Neither gets what is the file's:
/// the other file got its owner and mode, and through the symlink a file
/// outside the destination its mode. And no name is linked to them.
#[rstest]
#[cfg(not(windows))]
fn test_restore_link_at_the_place_of_an_unread_file(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (source, target) = (tempdir()?, tempdir()?);
    let (s, t) = (source.path(), target.path().join("test"));
    let outside = target.path().join("outside");
    fs::write(&outside, "outside")?;
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o600))?;
    fs::create_dir(s.join("late-d"))?;
    fs::create_dir(s.join("late-e"))?;
    for (name, data, mode) in [
        ("late-a", "another file", 0o600),
        ("late-e/x", "the same", 0o755),
        ("late-e/y", "the same too", 0o666),
        ("late-x", "the same", 0o644),
        ("late-y", "the same too", 0o644),
        ("late-z", "another file", 0o644),
    ] {
        fs::write(s.join(name), data)?;
        fs::set_permissions(s.join(name), fs::Permissions::from_mode(mode))?;
    }
    fs::hard_link(s.join("late-a"), s.join("late-d/x"))?;
    symlink(&outside, s.join("late-d/y"))?;
    fs::hard_link(s.join("late-e/x"), s.join("late-f"))?;
    fs::hard_link(s.join("late-e/y"), s.join("late-g"))?;
    let repo = backed_up(set_up_repo?, s)?;
    fs::create_dir(&t)?;
    fs::write(t.join("late-x"), "the same")?;
    fs::write(t.join("late-y"), "the same too")?;
    fs::write(t.join("late-z"), "another file")?;

    // The contents of e/x and e/y are to come from x and y, which have
    // others by then; a's from z.
    let opts = RestoreOptions::default();
    let nodes = latest_nodes(&repo)?;
    let ls = nodes.iter().cloned().map(Ok);
    let dest = LocalDestination::new(target.path().to_str().expect("utf-8"), true, false)?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    fs::write(t.join("late-x"), "not same")?;
    fs::write(t.join("late-y"), "not same too")?;
    fs::remove_dir(t.join("late-e"))?;
    symlink("late-d", t.join("late-e"))?;
    test_log::capture();
    let err = repo.restore(plan, &opts, ls, &dest);
    let err = err.expect_err("e/x and e/y not restored").to_string();

    let mode = |path: &Path| -> Result<_> { Ok(fs::metadata(path)?.mode() & 0o7777) };
    assert_eq!(mode(&outside)?, 0o600, "a file outside got a mode");
    assert_eq!(mode(&t.join("late-a"))?, 0o600, "another file's mode");
    assert_eq!(fs::read_to_string(t.join("late-d/x"))?, "another file");
    assert_eq!(fs::read_link(t.join("late-d/y"))?, outside);
    for name in ["late-f", "late-g"] {
        let there = fs::symlink_metadata(t.join(name));
        assert!(there.is_err(), "{name}: {there:?}");
    }
    assert!(err.contains("`2` files could not be restored"), "{err}");
    let mut said = test_log::lines("restore test/late-");
    said.sort();
    let said: Vec<_> = said.iter().map(|(_, line)| line.as_str()).collect();
    let want = [
        "restore test/late-e/x: contents not restored: blob ",
        "restore test/late-e/y: contents not restored: blob ",
        "restore test/late-f: not linked to test/late-e/x, which couldn't be restored",
        "restore test/late-g: not linked to test/late-e/y, which couldn't be restored",
    ];
    let mut both = said.iter().zip(want);
    let as_wanted = both.all(|(line, want)| line.starts_with(want));
    assert!(said.len() == want.len() && as_wanted, "{said:?}");
    Ok(())
}

/// BackOtter (QA 32): under `--exact`, what is at `d/x`, linked to `a`, can't
/// go, as something is mounted on it by another path (`z`, which is `d`, as
/// `b` is). So `b/x`, a file of its own, is left as it is, an error. And so
/// is `d/x`: it is to be a name of `a`, which got a file of its own, and what
/// is there has the old contents. Nothing was said of that.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_exact_a_link_left_to_a_name_left_alone(
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    let name = "test_restore_exact_a_link_left_to_a_name_left_alone";
    let make = |dir: &Path| -> Result<()> {
        let t = dir.join("test");
        for name in ["b", "d", "z"] {
            fs::create_dir_all(t.join(name))?;
        }
        fs::write(t.join("a"), "old")?;
        Ok(fs::hard_link(t.join("a"), t.join("d/x"))?)
    };
    let mounts = [
        ("test/d", "test/b"),
        ("test/d", "test/z"),
        ("test/z/x", "test/z/x"),
    ];
    let Some(dir) = in_bind_mounts(name, make, &mounts)? else {
        return Ok(());
    };
    let (source, t) = (tempdir()?, dir.join("test"));
    let s = source.path();
    for name in ["b", "d", "z"] {
        fs::create_dir(s.join(name))?;
    }
    fs::write(s.join("a"), "new")?;
    fs::write(s.join("b/x"), "another")?;
    fs::hard_link(s.join("a"), s.join("d/x"))?;
    let repo = backed_up(set_up_repo?, s)?;

    test_log::capture();
    restore_to(&repo, &dir, RestoreOptions::default().exact(true))?;

    assert_eq!(fs::read_to_string(t.join("a"))?, "new");
    assert_eq!(fs::read_to_string(t.join("d/x"))?, "old");
    for (name, want) in [
        ("b/x", "left as it is, its hard link not broken: "),
        ("d/x", "hard link not made by another path to it"),
    ] {
        let said = test_log::lines(&format!("restore test/{name}: "));
        assert!(
            said.len() == 1 && said[0].1.contains(want),
            "{name}: {said:?}"
        );
    }
    Ok(())
}

/// BackOtter (QA 32+62): a file that couldn't be restored doesn't take the
/// place of one that was. `a` and `b` have the same contents, `b` can't be
/// written, and `d/x`, linked to `a`, and `e/x`, a name of `b`, lead to one
/// place, which the plan doesn't know (here `e` is a symlink to `d` since; a
/// case-insensitive directory does it too). The link to `b` came last, and
/// `d/x` had what `b` has, without a word. Not as root, who may write `b`.
#[rstest]
#[cfg(not(windows))]
fn test_restore_no_link_to_an_unwritten_file_over_a_right_one(
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let (source, target) = (tempdir()?, tempdir()?);
    let (s, t) = (source.path(), target.path().join("test"));
    for (name, dir, mode) in [("a", "d", 0o600), ("b", "e", 0o644)] {
        fs::write(s.join(name), "the same")?;
        fs::set_permissions(s.join(name), fs::Permissions::from_mode(mode))?;
        fs::create_dir(s.join(dir))?;
        fs::hard_link(s.join(name), s.join(dir).join("x"))?;
    }
    let repo = backed_up(set_up_repo?, s)?;
    fs::create_dir(&t)?;
    fs::write(t.join("b"), "read-only")?;
    fs::set_permissions(t.join("b"), fs::Permissions::from_mode(0o444))?;

    let opts = RestoreOptions::default();
    let nodes = latest_nodes(&repo)?;
    let ls = nodes.iter().cloned().map(Ok);
    let dest = LocalDestination::new(target.path().to_str().expect("utf-8"), true, false)?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    fs::remove_dir(t.join("e"))?;
    symlink("d", t.join("e"))?;
    test_log::capture();
    let err = repo.restore(plan, &opts, ls, &dest);
    let err = err.expect_err("b not restored").to_string();

    assert!(err.contains("`1` files could not be restored"), "{err}");
    let [a, x] = ["a", "d/x"].map(|name| fs::metadata(t.join(name)));
    let (a, x) = (a?, x?);
    assert_eq!(fs::read_to_string(t.join("d/x"))?, "the same");
    assert_eq!((x.ino(), a.mode() & 0o7777), (a.ino(), 0o600));
    assert_eq!(a.modified()?, fs::metadata(s.join("a"))?.modified()?);
    let said = test_log::lines("restore test/e/x: ");
    let said: Vec<_> = said.iter().map(|(_, line)| line.as_str()).collect();
    let want = "restore test/e/x: not linked to test/b, which couldn't be restored";
    assert_eq!(said, [want]);
    Ok(())
}

/// BackOtter (QA 32+62): a name of a hard-linked file that is there isn't
/// linked to the first (`a`) where that couldn't be restored in full, as its
/// data can't be had (a damaged pack) or its place is a directory's that
/// can't go: it stays as it is, an error. The right contents that it had, the
/// last there, went for a link to old ones. So it is under `--delete`, which
/// removed `c` and `d`, one file there, before it was known, and removes that
/// file's name `extra`. A name that isn't there (`e`) is linked to `a`.
#[rstest]
#[cfg(not(windows))]
fn test_restore_names_outlive_a_first_name_not_restored(
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    let source = tempdir()?;
    let s = source.path();
    fs::write(s.join("out-a"), "the same")?;
    for name in ["out-b", "out-c", "out-d", "out-e"] {
        fs::hard_link(s.join("out-a"), s.join(name))?;
    }
    fs::write(s.join("from"), "the same")?;
    let repo = backed_up(set_up_repo?, s)?;
    let nodes = latest_nodes(&repo)?;
    let opts = RestoreOptions::default().origin(SnapshotOrigin::BackOtter);
    let said = || test_log::lines("restore test/out-");
    test_log::capture();

    for (delete, exact, dir) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
        (false, true, true),
    ] {
        let opts = opts.delete(delete).exact(exact);
        let case = format!("delete {delete}, exact {exact}, a directory {dir}");
        let target = tempdir()?;
        let t = target.path().join("test");
        fs::create_dir(&t)?;
        if dir {
            fs::create_dir(t.join("out-a"))?;
            fs::write(t.join("out-a/in it"), "")?;
        } else {
            fs::write(t.join("out-a"), "too old!")?;
        }
        for name in ["out-b", "out-c", "from"] {
            fs::write(t.join(name), "the same")?;
        }
        for name in ["out-d", "extra"] {
            fs::hard_link(t.join("out-c"), t.join(name))?;
        }
        let inode = |name: &str| Ok::<_, anyhow::Error>(fs::metadata(t.join(name))?.ino());
        let before = [inode("out-b")?, inode("out-c")?, inode("out-d")?];

        // a's contents are to come from `from`, which has others by then.
        let ls = nodes.iter().cloned().map(Ok);
        let dest = LocalDestination::new(target.path().to_str().expect("utf-8"), true, false)?;
        let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
        fs::write(t.join("from"), "not same")?;
        let already = said().len();
        let err = repo.restore(plan, &opts, ls, &dest);
        let err = err.expect_err("a not restored").to_string();

        assert!(err.contains("`1` files could not be restored"), "{err}");
        let mut said = said().split_off(already);
        said.sort();
        let said: Vec<_> = said.iter().map(|(_, line)| line.as_str()).collect();
        assert!(said[0].starts_with("restore test/out-a: contents not restored: "));
        let names = ["out-b", "out-c", "out-d", "out-e"];
        let want = names.map(|name| {
            format!("restore test/{name}: not linked to test/out-a, which couldn't be restored")
        });
        assert_eq!(said[1..], want[..if dir { 4 } else { 3 }], "{case}");
        for (name, was) in names.into_iter().zip(before) {
            assert_eq!(inode(name)?, was, "{case}: {name}");
            assert_eq!(fs::read_to_string(t.join(name))?, "the same", "{case}");
        }
        assert_eq!(t.join("extra").exists(), !(delete || exact), "{case}");
        let e = inode("out-e").ok();
        assert_eq!(e, inode("out-a").ok().filter(|_| !dir), "{case}");
    }
    Ok(())
}

/// BackOtter (QA 32+62): a file whose contents were to come to its place with
/// the hard link of another name, by another path (`m` is `d`, mounted, and
/// `o` is `n`), is an error where that link isn't made, and gets no times: it
/// had them on the wrong contents, without a word, and the next restore took
/// it for right. Nor is another name linked to it. No link is made to `b`,
/// which can't be read. The place of `e/c` is `a/c`'s since the plan: `n/w`
/// gets its contents, and so `o/w`. One with the right contents there already
/// (`m/v`) gets its metadata.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_contents_that_come_with_a_link_not_made(
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let name = "test_restore_contents_that_come_with_a_link_not_made";
    let make = |dir: &Path| -> Result<()> {
        let t = dir.join("test");
        for (name, data) in [
            ("a/c", "of a"),
            ("d/v", "the same"),
            ("d/x", "too old!"),
            ("from-b", "the same"),
            ("from-e", "of e"),
            ("n/w", "old"),
        ] {
            fs::create_dir_all(t.join(name).parent().expect("in a directory"))?;
            fs::write(t.join(name), data)?;
        }
        Ok(())
    };
    let mounts = [("test/d", "test/m"), ("test/n", "test/o")];
    let Some(dir) = in_bind_mounts(name, make, &mounts)? else {
        return Ok(());
    };
    let (source, t) = (tempdir()?, dir.join("test"));
    let s = source.path();
    for name in ["a", "d", "e", "m", "n", "o"] {
        fs::create_dir(s.join(name))?;
    }
    for (name, data) in [
        ("a/c", "of a"),
        ("b", "the same"),
        ("e/c", "of e"),
        ("from-b", "the same"),
        ("from-e", "of e"),
        ("m/v", "the same"),
        ("m/x", "the same"),
        ("o/w", "of e"),
    ] {
        fs::write(s.join(name), data)?;
    }
    for (name, other) in [
        ("b", "d/v"),
        ("b", "d/x"),
        ("e/c", "n/w"),
        ("m/v", "m/w"),
        ("m/x", "m/y"),
        ("o/w", "o/z"),
    ] {
        fs::hard_link(s.join(name), s.join(other))?;
    }
    fs::set_permissions(s.join("m/v"), fs::Permissions::from_mode(0o600))?;
    fs::set_permissions(s.join("o/w"), fs::Permissions::from_mode(0o640))?;
    let repo = backed_up(set_up_repo?, s)?;

    // b's contents are to come from `from-b`, which has others by then.
    let opts = RestoreOptions::default();
    let nodes = latest_nodes(&repo)?;
    let ls = nodes.iter().cloned().map(Ok);
    let dest = LocalDestination::new(dir.to_str().expect("utf-8"), true, false)?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    fs::write(t.join("from-b"), "not same")?;
    fs::remove_dir(t.join("e"))?;
    std::os::unix::fs::symlink("a", t.join("e"))?;
    test_log::capture();
    let err = repo.restore(plan, &opts, ls, &dest);
    let err = err.expect_err("b and e/c not restored").to_string();

    assert!(err.contains("`2` files could not be restored"), "{err}");
    let lost = "contents not restored by another path to it";
    for (name, want) in [
        ("d/v", "not linked to test/b, which couldn't be restored"),
        ("d/x", "not linked to test/b, which couldn't be restored"),
        ("m/x", lost),
        ("m/y", "not linked to test/m/x, which couldn't be restored"),
    ] {
        let said = test_log::lines(&format!("restore test/{name}: "));
        assert!(
            said.len() == 1 && said[0].1.contains(want),
            "{name}: {said:?}"
        );
    }
    assert_eq!(fs::read_to_string(t.join("m/x"))?, "too old!");
    let [there, want] = [&t, s].map(|dir| fs::metadata(dir.join("m/x")));
    assert_ne!(there?.modified()?, want?.modified()?);
    assert!(!t.join("m/y").exists(), "a link to old contents");
    for (name, other, data, mode) in [
        ("m/v", "m/w", "the same", 0o600),
        ("n/w", "o/z", "of e", 0o640),
    ] {
        let [there, want] = [&t, s].map(|dir| fs::metadata(dir.join(other)));
        let (there, want) = (there?, want?);
        assert_eq!(fs::read_to_string(t.join(name))?, data);
        assert_eq!(there.modified()?, want.modified()?);
        assert_eq!(there.mode() & 0o7777, mode);
        assert_eq!(there.ino(), fs::metadata(t.join(name))?.ino());
    }
    for name in ["m/v", "m/w", "n/w", "o/w", "o/z"] {
        let said = test_log::lines(&format!("restore test/{name}: "));
        assert!(said.is_empty(), "{said:?}");
    }
    Ok(())
}

/// BackOtter (QA 32+62): a hard link that isn't made, as the file's first
/// name couldn't be restored, leaves what is at its place: here another file
/// of the snapshot's, as if an earlier version had linked them. So does a
/// name of the file that leads there by another path (`m` is `d`, mounted),
/// an error too: it set its mode and times on the other file. That has the
/// contents of this one or its own (`old`) until the restore writes to it.
#[rstest]
#[case::its_own("its_own", "another file")]
#[case::this_ones("this_ones", "the same")]
#[cfg(target_os = "linux")]
fn test_restore_by_another_path_to_a_link_not_made(
    set_up_repo: Result<RepoOpen>,
    #[case] case: &str,
    #[case] old: &str,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let nth = if case == "its_own" { 1 } else { 2 };
    let name = format!("test_restore_by_another_path_to_a_link_not_made::case_{nth}_{case}");
    let make = |dir: &Path| -> Result<()> {
        let t = dir.join("test");
        fs::create_dir_all(t.join("d"))?;
        fs::write(t.join("a"), old)?;
        fs::hard_link(t.join("a"), t.join("b"))?;
        fs::hard_link(t.join("a"), t.join("d/x"))?;
        fs::write(t.join("for a"), "another file")?;
        Ok(fs::write(t.join("from"), "the same")?)
    };
    let Some(dir) = in_bind_mounts(&name, make, &[("test/d", "test/m")])? else {
        return Ok(());
    };
    let (source, t) = (tempdir()?, dir.join("test"));
    let s = source.path();
    for (name, data, mode) in [
        ("a", "another file", 0o600),
        ("b", "the same", 0o666),
        ("for a", "another file", 0o644),
        ("from", "the same", 0o644),
    ] {
        fs::write(s.join(name), data)?;
        fs::set_permissions(s.join(name), fs::Permissions::from_mode(mode))?;
    }
    for name in ["d", "m"] {
        fs::create_dir(s.join(name))?;
        fs::hard_link(s.join("b"), s.join(name).join("x"))?;
    }
    let repo = backed_up(set_up_repo?, s)?;

    // Nothing is read from the repository: b's contents are to come from
    // `from`, which has others by then.
    let opts = RestoreOptions::default();
    let nodes = latest_nodes(&repo)?;
    let ls = nodes.iter().cloned().map(Ok);
    let dest = LocalDestination::new(dir.to_str().expect("utf-8"), true, false)?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    fs::write(t.join("from"), "not same")?;
    test_log::capture();
    let err = repo.restore(plan, &opts, ls, &dest);
    let err = err.expect_err("b not restored").to_string();

    assert!(err.contains("`1` files could not be restored"), "{err}");
    let a = fs::metadata(t.join("a"))?;
    assert_eq!(a.mode() & 0o7777, 0o600, "another file's mode");
    assert_eq!(a.modified()?, fs::metadata(s.join("a"))?.modified()?);
    assert_eq!(fs::read_to_string(t.join("a"))?, "another file");
    for name in ["b", "d/x", "m/x"] {
        let said = test_log::lines(&format!("restore test/{name}: "));
        assert!(!said.is_empty(), "{name} without a word");
    }
    Ok(())
}

/// BackOtter (QA 32): a bcachefs snapshot's files and directories have the
/// device and inode numbers of its origin's. Restored over both, what is
/// right is left as it is, and keeps its links, also where one of its names
/// isn't restored; it was written again as if an earlier restore had linked
/// it to the origin's, or, with `--exact`, as if it had their names too.
/// What was written to in the snapshot comes back, and its origin's file
/// stays.
///
/// As root, in an empty directory of a mounted bcachefs (Linux 6.10 or
/// later), `$BKO_BCACHEFS_TEST_DIR`. Nothing sets that, and without it this
/// tests nothing, so after a change to `restore/places.rs`, `prepare.rs` or
/// `osattrs/inode.rs` run it and the next two by hand, as BACKOTTER.md says
/// ("The tests on bcachefs").
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_over_a_bcachefs_snapshot(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let Some(top) = bcachefs_dir("over")? else {
        return Ok(());
    };
    let t = top.join("test");
    let (live, snap) = (t.join("live"), t.join("z-snap"));
    fs::create_dir(&t)?;
    bcachefs("create", &[&live]);
    fs::create_dir(live.join("d"))?;
    fs::write(live.join("d/a"), "as it was")?;
    fs::hard_link(live.join("d/a"), live.join("d/c"))?;
    fs::write(live.join("d/e"), "the same in both")?;
    fs::hard_link(live.join("d/e"), live.join("d/f"))?;
    bcachefs("snapshot", &[&live, &snap]);
    fs::write(live.join("d/a"), "written to since")?;
    let repo = backed_up(set_up_repo?, &t)?;
    let nodes = latest_nodes(&repo)?;
    let mut some = nodes.clone();
    some.retain(|(path, _)| !path.ends_with("z-snap/d/c"));
    assert_eq!(some.len(), nodes.len() - 1);

    let files = || -> Result<Vec<_>> {
        let mut files = Vec::new();
        for dir in [&live, &snap] {
            for name in ["d/a", "d/c", "d/e", "d/f"] {
                let m = fs::metadata(dir.join(name))?;
                files.push((m.ino(), m.nlink(), fs::read_to_string(dir.join(name))?));
            }
        }
        Ok(files)
    };
    let before = files()?;
    assert_eq!(before[0].0, before[4].0, "other numbers in the snapshot");
    assert_ne!(before[0].2, before[4].2);
    assert_eq!(before[2], before[6]);
    let opts = RestoreOptions::default();
    for opts in [
        opts,
        opts.delete(true),
        opts.verify_existing(true),
        opts.exact(true),
    ] {
        for nodes in [&nodes, &some] {
            // They would remove the name left out.
            if (opts.delete || opts.exact) && nodes.len() == some.len() {
                continue;
            }
            for dry_run in [true, false] {
                let figures = restore_nodes(&repo, &top, opts, dry_run, nodes)?;
                assert_eq!(figures, [0; 4], "{opts:?}, dry run: {dry_run}");
            }
            assert_eq!(files()?, before, "{opts:?}");
        }
        fs::write(snap.join("d/a"), "written to in the snapshot")?;
        let restored = restore_nodes(&repo, &top, opts, false, &nodes)?;
        assert_eq!(restored, [0, 1, "as it was".len() as u64, 0], "{opts:?}");
        assert_eq!(files()?, before, "{opts:?}");
    }

    // Into both without the directory: two files in each, also in the dry
    // run. What is the same in both is one file for the snapshot, and no
    // link leads from one subvolume to another: an error.
    for dir in [&live, &snap] {
        fs::remove_dir_all(dir.join("d"))?;
    }
    let written = before.iter().step_by(2).map(|(_, _, data)| data.len());
    let written = written.sum::<usize>() as u64;
    for dry_run in [true, false] {
        let figures = restore_nodes(&repo, &top, opts, dry_run, &nodes)?;
        let errors = u64::from(!dry_run);
        assert_eq!(figures, [4, 0, written, errors], "dry run: {dry_run}");
    }
    for (now, before) in files()?.iter().zip(&before) {
        assert_eq!((now.1, &now.2), (before.1, &before.2));
    }
    bcachefs("delete", &[&snap]);
    bcachefs("delete", &[&live]);
    fs::remove_dir_all(&top)?;
    Ok(())
}

/// BackOtter (QA 32): the same with the snapshot read before its origin,
/// and a directory of the origin's mounted at another path too, a log in it
/// written to between the reads: three names of one inode number, two of
/// them one place. The snapshot's log and the origin's each have what they
/// were read with first, whole, with every option; the origin's came out as
/// a mix, without an error. As root, on bcachefs, as the test above.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_over_a_bcachefs_snapshot_and_a_mount(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::process::Command;

    const START: i64 = 1_700_000_000;
    let at = |secs: i64| jiff::Timestamp::from_second(START + secs).ok();

    let Some(top) = bcachefs_dir("mounted")? else {
        return Ok(());
    };
    let t = top.join("test");
    let (snap, live, mount) = (t.join("a-snap"), t.join("live"), t.join("m"));
    fs::create_dir(&t)?;
    let written = "written to since it was read by the first path";
    fs::write(t.join("written"), written)?;
    bcachefs("create", &[&live]);
    fs::create_dir(live.join("d"))?;
    let log = live.join("d/log");
    fs::write(&log, "as it was")?;
    bcachefs("snapshot", &[&live, &snap]);
    fs::write(&log, "read by the first path")?;
    fs::create_dir(&mount)?;
    assert!(ok(Command::new("mount")
        .arg("--bind")
        .args([&live.join("d"), &mount])));
    let repo = backed_up(set_up_repo?, &t)?;
    let mut nodes = latest_nodes(&repo)?;
    let mut inodes = Vec::new();
    for (path, node) in &mut nodes {
        if path.ends_with("log") {
            inodes.push(node.meta.inode);
            (node.meta.ctime, node.meta.mtime) = (at(-9000), at(-9000));
        }
        if path.ends_with("m/log") {
            (node.meta.ctime, node.meta.mtime) = (at(5), at(5));
            node.content = Some(contents_of(&repo, "written")?);
            node.meta.size = written.len() as u64;
        }
    }
    assert_eq!(inodes, [inodes[0]; 3], "other numbers in the snapshot");

    let opts = RestoreOptions::default().backup_start(at(0));
    for opts in [
        opts,
        opts.delete(true),
        opts.verify_existing(true),
        opts.exact(true),
    ] {
        fs::write(&log, written)?;
        let bytes = "read by the first path".len() as u64;
        for (dry_run, files) in [(true, 1), (false, 1), (false, 0)] {
            let figures = restore_nodes(&repo, &top, opts, dry_run, &nodes)?;
            assert_eq!(figures, [0, files, files * bytes, 0], "{opts:?}, {dry_run}");
        }
        for (dir, data) in [
            (snap.join("d"), "as it was"),
            (live.join("d"), "read by the first path"),
            (mount.clone(), "read by the first path"),
        ] {
            let now = fs::read_to_string(dir.join("log"))?;
            assert_eq!(now, data, "{}: {opts:?}", dir.display());
        }
    }
    assert!(ok(Command::new("umount").arg(&mount)));
    bcachefs("delete", &[&snap]);
    bcachefs("delete", &[&live]);
    fs::remove_dir_all(&top)?;
    Ok(())
}

/// BackOtter (QA 32): of two names that a case-insensitive directory takes
/// for one entry, the second isn't cloned over the first (`--clone-from`)
/// either, without an error, in an empty destination or not: it is left out,
/// and the restore fails for it, once the first is there. As root, on a
/// bcachefs, as above.
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_clones_in_a_case_insensitive_bcachefs(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let Some(top) = bcachefs_dir("clones")? else {
        return Ok(());
    };
    let (source, dst) = (top.join("source"), top.join("dst"));
    for dir in [&source, &dst] {
        fs::create_dir(dir)?;
    }
    assert!(chattr("+F", &dst), "no casefolding on {}", dst.display());
    fs::write(source.join("A"), "first")?;
    fs::write(source.join("b"), "another file")?;
    let repo = backed_up(set_up_repo?, &source)?;
    let mut sources = rustic_core::CloneSources::new();
    for name in ["A", "b"] {
        sources.insert(contents_of(&repo, name)?, source.join(name));
    }
    let mut nodes = latest_nodes(&repo)?;
    for (path, _) in &mut nodes {
        if path.ends_with("b") {
            path.set_file_name("a");
        }
    }

    let dest = LocalDestination::new(dst.to_str().expect("utf-8"), true, false)?
        .with_clone_sources(sources);
    let opts = RestoreOptions::default().exact(true);
    for there in ["nothing", "the first"] {
        let ls = nodes.iter().cloned().map(Ok);
        let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
        assert_eq!(plan.stats.errors, 1, "over {there}");
        let cloned = if there == "nothing" { "first".len() } else { 0 };
        assert_eq!(plan.cloned_size, cloned as u64, "over {there}");
        let err = repo.restore(plan, &opts, ls, &dest);
        let err = err.expect_err("one is left out").to_string();
        assert!(err.contains("could not be restored"), "over {there}: {err}");
        assert_eq!(fs::read_to_string(dst.join("test/a"))?, "first");
        assert_eq!(fs::read_dir(dst.join("test"))?.count(), 1);
    }
    fs::remove_dir_all(&top)?;
    Ok(())
}

/// BackOtter: a new directory `name` in `$BKO_BCACHEFS_TEST_DIR`. `None`,
/// with why, if that isn't set.
#[cfg(target_os = "linux")]
fn bcachefs_dir(name: &str) -> Result<Option<PathBuf>> {
    let Some(dir) = std::env::var_os("BKO_BCACHEFS_TEST_DIR") else {
        eprintln!("skipped: no $BKO_BCACHEFS_TEST_DIR (see BACKOTTER.md)");
        return Ok(None);
    };
    let dir = PathBuf::from(dir).join(name);
    fs::create_dir(&dir)?;
    Ok(Some(dir))
}

/// BackOtter: `bcachefs subvolume COMMAND PATHS`, which has to succeed.
#[cfg(target_os = "linux")]
fn bcachefs(command: &str, paths: &[&Path]) {
    let mut cmd = std::process::Command::new("bcachefs");
    assert!(
        ok(cmd.args(["subvolume", command]).args(paths)),
        "bcachefs subvolume {command} {paths:?}"
    );
}

/// BackOtter: the blobs of the file `name` of the repository's latest
/// snapshot, by its path below `test`.
#[cfg(not(windows))]
fn contents_of(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    name: &str,
) -> Result<Vec<rustic_core::DataId>> {
    let node = repo.node_from_snapshot_path(&format!("latest:test/{name}"), |_| true)?;
    Ok(node.content.unwrap_or_default())
}

/// BackOtter: restores what the repository's latest snapshot holds into
/// `dir`, with `opts` and the snapshot's origin, as rustic's restore does.
#[cfg(not(windows))]
fn restore_to(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    dir: &Path,
    opts: RestoreOptions,
) -> Result<()> {
    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    restore_with(repo, dir, opts.origin(SnapshotOrigin::of(&snap)), |node| {
        node
    })
}

/// BackOtter: restores what the repository's latest snapshot holds into
/// `dir`, with `opts` as they are, each node changed by `change` first (to
/// make it as another program would have written it).
#[cfg(not(windows))]
fn restore_with(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    dir: &Path,
    opts: RestoreOptions,
    change: impl Fn(rustic_core::repofile::Node) -> rustic_core::repofile::Node + Copy,
) -> Result<()> {
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let ls_opts = LsOptions::default();
    let dest = LocalDestination::new(
        dir.to_str().expect("restore path is valid utf-8"),
        true,
        !node.is_dir(),
    )?;
    let ls = repo
        .ls(&node, &ls_opts)?
        .map(move |item| item.map(|(p, n)| (p, change(n))));
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    _ = repo.restore(plan, &opts, ls, &dest)?;
    Ok(())
}

/// BackOtter: [`restore_with`], or its plan alone with `dry_run`: the files
/// it restores and modifies, the bytes it writes, and the errors.
#[cfg(not(windows))]
fn restore_figures(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    dir: &Path,
    opts: RestoreOptions,
    dry_run: bool,
    change: impl Fn(rustic_core::repofile::Node) -> rustic_core::repofile::Node + Copy,
) -> Result<[u64; 4]> {
    let mut nodes = latest_nodes(repo)?;
    for (_, node) in &mut nodes {
        *node = change(node.clone());
    }
    restore_nodes(repo, dir, opts, dry_run, &nodes)
}

/// BackOtter: the nodes of the repository's latest snapshot, by their paths.
#[cfg(not(windows))]
fn latest_nodes(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
) -> Result<Vec<(PathBuf, rustic_core::repofile::Node)>> {
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let nodes: rustic_core::RusticResult<_> = repo.ls(&node, &LsOptions::default())?.collect();
    Ok(nodes?)
}

/// BackOtter: [`restore_nodes`] where the plan's figures aren't what a dry
/// run says: what it can't know.
#[cfg(not(windows))]
fn restore_nodes_unlike_planned(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    dir: &Path,
    opts: RestoreOptions,
    nodes: &[(PathBuf, rustic_core::repofile::Node)],
) -> Result<[u64; 4]> {
    let dest = LocalDestination::new(dir.to_str().expect("utf-8"), true, false)?;
    let ls = nodes.iter().cloned().map(Ok);
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    let (stats, bytes) = (plan.stats, plan.restore_size);
    let errors = stats.errors + repo.restore(plan, &opts, ls, &dest)?.errors;
    Ok([stats.files.restore, stats.files.modify, bytes, errors])
}

/// BackOtter: [`restore_figures`] for `nodes`, in the order of their paths.
#[cfg(not(windows))]
fn restore_nodes(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    dir: &Path,
    opts: RestoreOptions,
    dry_run: bool,
    nodes: &[(PathBuf, rustic_core::repofile::Node)],
) -> Result<[u64; 4]> {
    let (figures, lost) = restore_or_fail(repo, dir, opts, dry_run, nodes)?;
    anyhow::ensure!(lost == 0, "failed for {lost} files: {opts:?}");
    Ok(figures)
}

/// BackOtter: [`restore_nodes`], and for how many files the restore failed,
/// as their contents aren't there: its errors are the plan's alone then. The
/// plan of a restore has the figures that one with `dry_run` has just
/// before, which leaves all as it is.
#[cfg(not(windows))]
fn restore_or_fail(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    dir: &Path,
    opts: RestoreOptions,
    dry_run: bool,
    nodes: &[(PathBuf, rustic_core::repofile::Node)],
) -> Result<([u64; 4], u64)> {
    let one_file = matches!(nodes, [(_, node)] if node.is_file());
    let dest = LocalDestination::new(dir.to_str().expect("utf-8"), true, one_file)?;
    let ls = nodes.iter().cloned().map(Ok);
    let there = entries(dir)?;
    let mut plan = repo.prepare_restore(&opts, ls.clone(), &dest, true)?;
    assert_eq!(entries(dir)?, there, "after a dry run: {opts:?}");
    if !dry_run {
        let planned = plan;
        plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
        let figures = |plan: &rustic_core::RestorePlan| {
            let bytes = [plan.restore_size, plan.matched_size];
            (format!("{:?}", plan.stats), bytes)
        };
        assert_eq!(figures(&plan), figures(&planned), "not as said: {opts:?}");
    }
    let (stats, bytes) = (plan.stats, plan.restore_size);
    let (mut errors, mut lost) = (stats.errors, 0);
    if !dry_run {
        match repo.restore(plan, &opts, ls, &dest) {
            Ok(outcome) => errors += outcome.errors,
            Err(err) => {
                let text = err.to_string();
                let count = (text.split_once("The contents of `"))
                    .and_then(|(_, rest)| rest.split_once("` files could not be restored"));
                let Some((count, _)) = count else {
                    return Err(err.into());
                };
                lost = count.parse()?;
            }
        }
    }
    let figures = [stats.files.restore, stats.files.modify, bytes, errors];
    Ok((figures, lost))
}

/// BackOtter: `dir` and all that can be read below it, each with what tells
/// that it was changed, or replaced.
#[cfg(not(windows))]
fn entries(dir: &Path) -> Result<Vec<String>> {
    let entries = walkdir::WalkDir::new(dir).sort_by_file_name().into_iter();
    let entries = entries.flatten().map(|entry| {
        let m = fs::symlink_metadata(entry.path())?;
        let (what, since) = ([m.ino(), m.nlink(), m.len()], [m.ctime(), m.ctime_nsec()]);
        Ok(format!("{} {what:?} {since:?}", entry.path().display()))
    });
    entries.collect()
}

/// BackOtter: whether the file at `path` has all its blocks.
#[cfg(not(windows))]
fn allocated(path: &Path) -> Result<bool> {
    let m = fs::metadata(path)?;
    Ok(m.blocks() * 512 >= m.len())
}

/// BackOtter: whether the file at `path` has no hole before its end
/// (`SEEK_HOLE` finds none): every byte written or allocated.
#[cfg(target_os = "linux")]
fn no_hole(path: &Path) -> Result<bool> {
    use nix::unistd::{Whence, lseek};

    let f = File::open(path)?;
    let len = f.metadata()?.len();
    Ok(u64::try_from(lseek(&f, 0, Whence::SeekHole)?)? >= len)
}

/// BackOtter: whether the restore allocates the file at `path` (it
/// preallocates what it writes into, and fills the holes of a file left as
/// it is), as the restore decides it (`osattrs::sparse::allocates_on`,
/// `fills_holes_on`): not on btrfs but for a no-copy-on-write file, nor on
/// bcachefs, nor on ZFS. There a file the restore writes into keeps the
/// holes that blobs of zeros matched, and one left as it is its holes.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn restore_allocates(path: &Path) -> Result<bool> {
    use nix::sys::statfs::{BTRFS_SUPER_MAGIC, fstatfs};
    use std::os::fd::AsRawFd;

    const BCACHEFS_SUPER_MAGIC: u32 = 0xca45_1a4e;
    const ZFS_SUPER_MAGIC: u32 = 0x2fc1_2fc1;
    const FS_NOCOW_FL: u32 = 0x0080_0000;
    let f = File::open(path)?;
    let f_type = fstatfs(&f)?.filesystem_type();
    if f_type == BTRFS_SUPER_MAGIC {
        let mut flags: libc::c_int = 0;
        // SAFETY: FS_IOC_GETFLAGS writes an int to the pointer.
        let got = unsafe { libc::ioctl(f.as_raw_fd(), libc::FS_IOC_GETFLAGS, &raw mut flags) };
        return Ok(got == 0 && u32::from_ne_bytes(flags.to_ne_bytes()) & FS_NOCOW_FL != 0);
    }
    // The low 32 bits, as the restore takes them.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let f_type = f_type.0 as u32;
    Ok(f_type != BCACHEFS_SUPER_MAGIC && f_type != ZFS_SUPER_MAGIC)
}

/// BackOtter: a file with holes is marked (`unix.sparse`) and comes back
/// with holes into a new file; any other file, or one restored over an
/// existing file, comes back allocated, zeros and all (over an existing
/// file, only where the restore allocates: `restore_allocates`).
#[rstest]
#[cfg(not(windows))]
#[allow(clippy::too_many_lines)]
fn test_restore_sparse(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use rustic_core::SparseRestore;

    // Data around 8 MiB of zeros, which the chunker cuts into zero chunks.
    let data = vec![1_u8; 1 << 20];
    let zeros = vec![0_u8; 8 << 20];
    let source = tempdir()?;
    let write_sparse = |path: &Path| -> Result<()> {
        let mut f = File::create(path)?;
        f.write_all(&data)?;
        _ = f.seek(SeekFrom::Current(i64::try_from(zeros.len())?))?;
        f.write_all(&data)?;
        f.sync_all()?;
        Ok(())
    };
    let write_full = |path: &Path, parts: &[&[u8]]| -> Result<()> {
        let mut f = File::create(path)?;
        for part in parts {
            f.write_all(part)?;
        }
        f.sync_all()?;
        Ok(())
    };
    write_sparse(&source.path().join("sparse"))?;
    write_full(&source.path().join("full"), &[&data, &zeros, &data])?;
    write_full(&source.path().join("zeros"), &[&zeros])?;
    write_full(&source.path().join("trailing"), &[&data, &zeros])?;
    fs::create_dir(source.path().join("linked"))?;
    write_sparse(&source.path().join("linked/a"))?;
    fs::hard_link(
        source.path().join("linked/a"),
        source.path().join("linked/b"),
    )?;
    if allocated(&source.path().join("sparse"))? || !allocated(&source.path().join("full"))? {
        // A file system without holes, or one that compresses.
        return Ok(());
    }

    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let paths = rustic_core::PathList::from_iter(Some(source.path().to_path_buf()));
    let _snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed()?;
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let ls_opts = LsOptions::default();
    let mut sparse_marks = Vec::new();
    let mut contents = std::collections::BTreeMap::new();
    for item in repo.ls(&node, &ls_opts)? {
        let (path, node) = item?;
        sparse_marks.push((
            path.clone(),
            node.meta.generic_attributes.is_true("unix.sparse"),
        ));
        _ = contents.insert(path, node.content);
    }
    // The file read by its data extents has the blobs of the same bytes read
    // plainly.
    let blobs = |name: &str| contents[&PathBuf::from("test").join(name)].clone();
    assert!(blobs("full").is_some_and(|blobs| blobs.len() > 1));
    assert_eq!(blobs("sparse"), blobs("full"));
    assert_eq!(blobs("linked/a"), blobs("full"));
    assert_eq!(
        sparse_marks,
        [
            (PathBuf::from("test"), false),
            (PathBuf::from("test/full"), false),
            (PathBuf::from("test/linked"), false),
            (PathBuf::from("test/linked/a"), true),
            (PathBuf::from("test/linked/b"), true),
            (PathBuf::from("test/sparse"), true),
            (PathBuf::from("test/trailing"), false),
            (PathBuf::from("test/zeros"), false),
        ]
    );
    let sparse_data = [data.as_slice(), &zeros, &data].concat();
    let expected = |name: &str| -> Vec<u8> {
        match name {
            "zeros" => zeros.clone(),
            "trailing" => [data.as_slice(), &zeros].concat(),
            _ => sparse_data.clone(),
        }
    };
    let names = [
        "sparse", "full", "zeros", "trailing", "linked/a", "linked/b",
    ];
    // Allocation is only certain where the restore can allocate (Linux).
    // Those in neither list have holes and data.
    let check = |dir: &Path, sparse: &[&str], dense: &[&str]| -> Result<()> {
        for name in names {
            let path = dir.join("test").join(name);
            assert!(
                fs::read(&path)? == expected(name),
                "{name}: contents differ"
            );
            if sparse.contains(&name) {
                assert!(!allocated(&path)?, "{name}: allocated");
            } else if cfg!(target_os = "linux") && dense.contains(&name) {
                assert!(allocated(&path)?, "{name}: not allocated");
            }
        }
        Ok(())
    };
    // The files written in full, zeros and all, preallocated or not (btrfs,
    // bcachefs): no hole before the end (`SEEK_HOLE`). Not those that are
    // only preallocated in part: an unwritten extent can count as a hole.
    let written = |dir: &Path, files: &[&str]| -> Result<()> {
        #[cfg(target_os = "linux")]
        for name in files {
            assert!(no_hole(&dir.join("test").join(name))?, "{name}: has a hole");
        }
        _ = (dir, files);
        Ok(())
    };

    // Into new files: those that had holes get them back, the hard links
    // too, and the rest are allocated and written in full.
    let restore_dir = tempdir()?;
    restore_to(&repo, restore_dir.path(), RestoreOptions::default())?;
    check(
        restore_dir.path(),
        &["sparse", "linked/a", "linked/b"],
        &["full", "zeros", "trailing"],
    )?;
    written(restore_dir.path(), &["full", "zeros", "trailing"])?;
    let a = fs::metadata(restore_dir.path().join("test/linked/a"))?;
    let b = fs::metadata(restore_dir.path().join("test/linked/b"))?;
    assert_eq!((a.dev(), a.ino()), (b.dev(), b.ino()));

    // --sparse by-content: zeros as holes in every new file.
    let restore_dir = tempdir()?;
    let by_content = RestoreOptions::default().sparse(SparseRestore::ByContent);
    restore_to(&repo, restore_dir.path(), by_content)?;
    check(
        restore_dir.path(),
        &["sparse", "full", "zeros", "linked/a", "linked/b"],
        &[],
    )?;
    // trailing: its zeros are a hole too, but its data takes room.
    assert!(fs::metadata(restore_dir.path().join("test/trailing"))?.blocks() * 512 < 4 << 20);

    // Over existing files: a marked file over one of another content of the
    // same size comes back whole and allocated, and so does an unmarked one
    // over a file of holes, of the same size, and one of the same contents
    // (zeros) left as it is. Where the restore allocates nothing (btrfs but
    // for a no-copy-on-write file, bcachefs, ZFS), those two keep the holes
    // that its zeros matched, as in BackOtter's restic: only what differs
    // is written.
    let restore_dir = tempdir()?;
    let test = restore_dir.path().join("test");
    fs::create_dir(&test)?;
    fs::write(test.join("sparse"), vec![0xaa_u8; sparse_data.len()])?;
    File::create(test.join("full"))?.set_len(u64::try_from(sparse_data.len())?)?;
    File::create(test.join("zeros"))?.set_len(u64::try_from(zeros.len())?)?;
    #[cfg(target_os = "linux")]
    let allocates = restore_allocates(&test.join("full"))?;
    #[cfg(not(target_os = "linux"))]
    let allocates = true;
    restore_to(&repo, restore_dir.path(), RestoreOptions::default())?;
    if allocates {
        check(
            restore_dir.path(),
            &["linked/a", "linked/b"],
            &["sparse", "full", "zeros", "trailing"],
        )?;
    } else {
        check(
            restore_dir.path(),
            &["full", "zeros", "linked/a", "linked/b"],
            &["sparse", "trailing"],
        )?;
    }
    written(restore_dir.path(), &["sparse", "trailing"])?;

    // --dry-run over the same file of holes: BackOtter's snapshot would
    // fill them, so it counts as a file to modify (as in BackOtter's
    // restic); a stock rustic snapshot leaves it as it is. Nothing is
    // filled.
    let restore_dir = tempdir()?;
    let test = restore_dir.path().join("test");
    fs::create_dir(&test)?;
    File::create(test.join("zeros"))?.set_len(u64::try_from(zeros.len())?)?;
    let dry_run_modify = |opts: RestoreOptions| -> Result<u64> {
        let node = repo.node_from_snapshot_path("latest", |_| true)?;
        let dest = LocalDestination::new(
            restore_dir
                .path()
                .to_str()
                .expect("restore path is valid utf-8"),
            true,
            false,
        )?;
        let ls = repo.ls(&node, &LsOptions::default())?;
        Ok(repo
            .prepare_restore(&opts, ls, &dest, true)?
            .stats
            .files
            .modify)
    };
    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let bko = RestoreOptions::default().origin(SnapshotOrigin::of(&snap));
    // Holes are filled on Linux only, where the restore allocates.
    let fills = u64::from(cfg!(any(target_os = "linux", target_os = "android")) && allocates);
    assert_eq!(dry_run_modify(bko)?, fills, "BackOtter's snapshot");
    assert_eq!(
        dry_run_modify(RestoreOptions::default())?,
        0,
        "stock snapshot"
    );
    assert!(
        !allocated(&test.join("zeros"))?,
        "zeros: allocated by --dry-run"
    );

    // The same file of holes, left as it is, from a snapshot not
    // BackOtter's (stock rustic's, which marks no file): it keeps its holes,
    // as in stock rustic, which can't tell it had none.
    let restore_dir = tempdir()?;
    let test = restore_dir.path().join("test");
    fs::create_dir(&test)?;
    File::create(test.join("zeros"))?.set_len(u64::try_from(zeros.len())?)?;
    restore_with(
        &repo,
        restore_dir.path(),
        RestoreOptions::default(),
        |node| node,
    )?;
    assert!(
        fs::read(test.join("zeros"))? == zeros,
        "zeros: contents differ"
    );
    assert!(!allocated(&test.join("zeros"))?, "zeros: allocated");

    // Over a symlink where the snapshot has a directory: the symlink is
    // replaced by the directory, as BackOtter's restic does, and nothing is
    // written where it points. The files in it are new, so those marked get
    // their holes.
    let restore_dir = tempdir()?;
    let real = restore_dir.path().join("real");
    fs::create_dir(&real)?;
    let other = vec![0xaa_u8; sparse_data.len()];
    fs::write(real.join("sparse"), &other)?;
    std::os::unix::fs::symlink("real", restore_dir.path().join("test"))?;
    restore_to(&repo, restore_dir.path(), RestoreOptions::default())?;
    assert!(fs::symlink_metadata(restore_dir.path().join("test"))?.is_dir());
    assert!(
        fs::read(real.join("sparse"))? == other,
        "written through the symlink"
    );
    assert_eq!(fs::read_dir(&real)?.count(), 1);
    check(
        restore_dir.path(),
        &["sparse", "linked/a", "linked/b"],
        &["full", "zeros", "trailing"],
    )?;
    written(restore_dir.path(), &["full", "zeros", "trailing"])?;

    Ok(())
}

/// BackOtter: a regular file without a mode keeps the mode it is created
/// with (as in stock rustic) where the snapshot doesn't say it had 0: one
/// read from stdin (no inode number), or any in a stock rustic snapshot. A
/// file a restic snapshot has without a mode (restic leaves 0 out) is
/// restored with permissions 0000.
#[rstest]
#[cfg(not(windows))]
fn test_restore_missing_mode(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    use rustic_core::{CommandInput, PathList};

    let mode =
        |path: &Path| -> Result<u32> { Ok(fs::metadata(path)?.permissions().mode() & 0o7777) };

    // stdin, in a snapshot of BackOtter's.
    let repo = set_up_repo?.to_indexed_ids()?;
    let cmd: CommandInput = "echo test".parse()?;
    let opts = BackupOptions::default()
        .stdin_filename("dump.sql")
        .stdin_command(cmd);
    let snap = repo.backup(&opts, &PathList::from_string("-")?, SnapshotFile::default())?;
    assert_eq!(SnapshotOrigin::of(&snap), SnapshotOrigin::BackOtter);
    let repo = repo.to_indexed()?;
    let restore_dir = tempdir()?;
    restore_to(&repo, restore_dir.path(), RestoreOptions::default())?;
    let dump = restore_dir.path().join("dump.sql");
    assert_eq!(fs::read(&dump)?, b"test\n");
    assert_ne!(
        mode(&dump)? & 0o600,
        0,
        "stdin dump restored as {:o}",
        mode(&dump)?
    );

    // A file of a Unix file system, its mode left out as restic leaves 0
    // out: 0000 from restic's snapshot, the creation mode from stock
    // rustic's.
    let source = tempdir()?;
    fs::write(source.path().join("shadow"), b"secret")?;
    let repo = repo.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let paths = PathList::from_iter(Some(source.path().to_path_buf()));
    let _snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;
    let repo = repo.to_indexed()?;
    let no_mode = |mut node: rustic_core::repofile::Node| {
        if node.is_file() {
            node.meta.mode = None;
        }
        node
    };
    let restic = RestoreOptions::default().origin(SnapshotOrigin::Restic);
    let restore_dir = tempdir()?;
    restore_with(&repo, restore_dir.path(), restic, no_mode)?;
    let shadow = restore_dir.path().join("test/shadow");
    assert_eq!(mode(&shadow)?, 0);
    fs::set_permissions(&shadow, fs::Permissions::from_mode(0o600))?;
    assert_eq!(fs::read(&shadow)?, b"secret");

    let restore_dir = tempdir()?;
    restore_with(
        &repo,
        restore_dir.path(),
        RestoreOptions::default(),
        no_mode,
    )?;
    let shadow = restore_dir.path().join("test/shadow");
    assert_ne!(
        mode(&shadow)? & 0o600,
        0,
        "restored as {:o}",
        mode(&shadow)?
    );
    Ok(())
}

/// BackOtter: what `--delete` can't remove (an extra directory whose
/// entries it may not remove) is counted in the plan's statistics
/// (`RestoreStats::errors`), as BackOtter's restic counts it as an error
/// (exit 1); the restore itself then fails at nothing
/// (`RestoreOutcome::errors`). A plain restore counts none. Not as root,
/// who may remove it.
#[rstest]
#[cfg(not(windows))]
fn test_restore_counts_what_delete_left(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    use rustic_core::PathList;

    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let source = tempdir()?;
    fs::write(source.path().join("a"), "a")?;
    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let paths = PathList::from_iter(Some(source.path().to_path_buf()));
    let _snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;
    let repo = repo.to_indexed()?;
    let node = repo.node_from_snapshot_path("latest:test", |_| true)?;
    let ls_opts = LsOptions::default();

    let restore = |dir: &Path, opts: RestoreOptions| -> Result<(u64, u64)> {
        let dest = LocalDestination::new(dir.to_str().unwrap(), true, false)?;
        let ls = repo.ls(&node, &ls_opts)?;
        let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
        let planned = plan.stats.errors;
        let outcome = repo.restore(plan, &opts, ls, &dest)?;
        Ok((planned, outcome.errors))
    };

    let plain = tempdir()?;
    assert_eq!(restore(plain.path(), RestoreOptions::default())?, (0, 0));

    let target = tempdir()?;
    let extra = target.path().join("extra");
    fs::create_dir(&extra)?;
    fs::write(extra.join("x"), "x")?;
    fs::set_permissions(&extra, fs::Permissions::from_mode(0o555))?;
    let result = restore(target.path(), RestoreOptions::default().delete(true));
    fs::set_permissions(&extra, fs::Permissions::from_mode(0o755))?;
    assert_eq!(result?, (1, 0));
    assert_eq!(fs::read_to_string(target.path().join("a"))?, "a");
    Ok(())
}

/// BackOtter: the kept `fsx_xflags` (realtime too) of the file at `path` on
/// XFS, as `xfs_io`'s stat shows them.
#[cfg(target_os = "linux")]
fn xfs_xflags(path: &Path) -> u64 {
    let out = std::process::Command::new("xfs_io")
        .args(["-r", "-c", "stat"])
        .arg(path)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&out.stdout);
    let x = out
        .lines()
        .find_map(|l| l.strip_prefix("fsxattr.xflags = 0x"))
        .and_then(|h| u64::from_str_radix(h.split_whitespace().next()?, 16).ok())
        .unwrap_or_else(|| panic!("no xflags for {}: {out}", path.display()));
    x & 0x1_7d01
}

/// BackOtter: a loop file system, mounted until dropped.
#[cfg(target_os = "linux")]
struct LoopFs {
    _scratch: tempfile::TempDir,
    mnt: PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for LoopFs {
    fn drop(&mut self) {
        _ = std::process::Command::new("umount").arg(&self.mnt).status();
    }
}

/// BackOtter: whether `cmd` runs and succeeds.
#[cfg(target_os = "linux")]
fn ok(cmd: &mut std::process::Command) -> bool {
    cmd.output().is_ok_and(|o| o.status.success())
}

/// BackOtter: mounts the file system in `img` at `mnt`, read-write: when
/// others set a loop device up too, `mount` can make this one read-only.
#[cfg(target_os = "linux")]
fn mount_loop(img: &Path, mnt: &Path) -> bool {
    use std::process::Command;

    (0..20).any(|_| {
        if !ok(Command::new("mount").args(["-o", "loop"]).arg(img).arg(mnt)) {
            return false;
        }
        let writable = tempfile::tempfile_in(mnt).is_ok();
        writable || !ok(Command::new("umount").arg(mnt))
    })
}

/// BackOtter: with root, a new loop XFS of 320 MiB; None, with why, where
/// it can't be had.
#[cfg(target_os = "linux")]
fn loop_xfs() -> Result<Option<LoopFs>> {
    loop_fs("mkfs.xfs")
}

/// BackOtter: with root, a new loop file system of 320 MiB that `mkfs` (of
/// XFS or btrfs) makes; None, with why, where it can't be had.
#[cfg(target_os = "linux")]
fn loop_fs(mkfs: &str) -> Result<Option<LoopFs>> {
    loop_fs_of(320, mkfs, &["-q", "-f"])
}

/// BackOtter: the same of `mib` MiB, with these arguments of `mkfs`.
#[cfg(target_os = "linux")]
fn loop_fs_of(mib: u64, mkfs: &str, args: &[&str]) -> Result<Option<LoopFs>> {
    use std::process::Command;

    if !nix::unistd::geteuid().is_root() {
        eprintln!("skipped: needs root, to mount a file system");
        return Ok(None);
    }
    let scratch = tempdir()?;
    let (img, mnt) = (scratch.path().join("fs.img"), scratch.path().join("mnt"));
    File::create(&img)?.set_len(mib << 20)?;
    fs::create_dir(&mnt)?;
    if !ok(Command::new(mkfs).args(args).arg(&img)) {
        eprintln!("skipped: no {mkfs} {args:?}");
        return Ok(None);
    }
    if !mount_loop(&img, &mnt) {
        eprintln!("skipped: mount failed");
        return Ok(None);
    }
    Ok(Some(LoopFs {
        _scratch: scratch,
        mnt,
    }))
}

/// BackOtter: with root, a new overlay, with the btrfs that its lower and its
/// upper layer are on, each in a subvolume, or one of them only (`on_btrfs`),
/// the other where temporary files are, and with what `make` puts there;
/// None, with why, where it can't be had.
#[cfg(target_os = "linux")]
fn overlay_over_btrfs(
    on_btrfs: [bool; 2],
    make: impl FnOnce([&Path; 2]) -> Result<()>,
) -> Result<Option<[LoopFs; 2]>> {
    use std::process::Command;

    let Some(btrfs) = loop_fs("mkfs.btrfs")? else {
        return Ok(None);
    };
    let scratch = tempdir()?;
    let layer = |name, on_btrfs| {
        let layer = if on_btrfs { &btrfs.mnt } else { scratch.path() }.join(name);
        let mut make = Command::new(if on_btrfs { "btrfs" } else { "mkdir" });
        if on_btrfs {
            _ = make.args(["subvolume", "create"]);
        }
        assert!(ok(make.arg(&layer)));
        layer
    };
    let (lower, above) = (layer("lower", on_btrfs[0]), layer("upper", on_btrfs[1]));
    let [upper, work] = ["files", "work"].map(|name| above.join(name));
    let mnt = scratch.path().join("mnt");
    for dir in [&upper, &work, &mnt] {
        fs::create_dir(dir)?;
    }
    make([&lower, &upper])?;
    let options = format!(
        "lowerdir={},upperdir={},workdir={}",
        lower.display(),
        upper.display(),
        work.display()
    );
    let mut mount = Command::new("mount");
    let mount = mount.args(["-t", "overlay", "overlay", "-o", &options]);
    if !ok(mount.arg(&mnt)) {
        eprintln!("skipped: no overlay over btrfs");
        return Ok(None);
    }
    let overlay = LoopFs {
        _scratch: scratch,
        mnt,
    };
    // The first look at a directory of both layers sets attributes in one.
    _ = entries(&overlay.mnt)?;
    Ok(Some([overlay, btrfs]))
}

/// BackOtter: a snapshot ("test") of dir, holding in and sub/f, and plain,
/// holding sub; restored through [`with_xfs_options`], dir has XFS options.
#[cfg(target_os = "linux")]
fn xfs_snapshot(
    set_up_repo: Result<RepoOpen>,
) -> Result<rustic_core::Repository<rustic_core::IndexedFullStatus>> {
    use rustic_core::PathList;

    let source = tempdir()?;
    fs::create_dir_all(source.path().join("dir/sub"))?;
    fs::write(source.path().join("dir/in"), "in")?;
    fs::write(source.path().join("dir/sub/f"), "f")?;
    fs::create_dir_all(source.path().join("plain/sub"))?;
    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let paths = PathList::from_iter(Some(source.path().to_path_buf()));
    let _snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;
    Ok(repo.to_indexed()?)
}

/// BackOtter: `node` as restic or rustic-bko would back it up from XFS: the
/// directory dir with realtime inheritance, its extent size hint's
/// inheritance and filestream, and a 2 MiB hint.
#[cfg(target_os = "linux")]
fn with_xfs_options(mut node: rustic_core::repofile::Node) -> rustic_core::repofile::Node {
    if node.is_dir() && &*node.name() == std::ffi::OsStr::new("dir") {
        let opts = std::collections::BTreeMap::from([("extsize", 2_u32 << 20), ("xflags", 0x5100)]);
        node.meta
            .generic_attributes
            .set("linux.xfs_options", &opts)
            .unwrap();
    }
    node
}

/// BackOtter: with root, on a loop XFS: a directory's XFS options
/// (`linux.xfs_options`, realtime inheritance among them) go on in the last
/// pass, so that the entries restored in it, a file and a directory,
/// inherit none of them; and restoring again over that tree, the entries
/// the restore makes in it inherit none either, as in a new target. A
/// directory whose node has none keeps those it had. As in BackOtter's
/// restic (`TestRestorerXFSOptions`, `TestRestorerXFSOptionsOverExisting`).
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_xfs_options(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::process::Command;

    let Some(xfs) = loop_xfs()? else {
        return Ok(());
    };
    let repo = xfs_snapshot(set_up_repo)?;
    let dst = xfs.mnt.join("dst");
    restore_with(&repo, &dst, RestoreOptions::default(), with_xfs_options)?;
    let t = dst.join("test");
    for (name, want) in [
        ("dir", 0x5100),
        ("dir/in", 0),
        ("dir/sub", 0),
        ("dir/sub/f", 0),
        ("plain", 0),
    ] {
        assert_eq!(xfs_xflags(&t.join(name)), want, "{name}");
    }

    // Again over that tree, with what it holds made anew, and realtime
    // inheritance on a directory whose node has no XFS options.
    for name in ["dir/in", "dir/sub", "plain/sub"] {
        let p = t.join(name);
        if p.is_dir() {
            fs::remove_dir_all(p)?;
        } else {
            fs::remove_file(p)?;
        }
    }
    assert!(ok(Command::new("xfs_io")
        .args(["-c", "chattr +t"])
        .arg(t.join("plain"))));
    restore_with(&repo, &dst, RestoreOptions::default(), with_xfs_options)?;
    for (name, want) in [
        ("dir", 0x5100),
        ("dir/in", 0),
        ("dir/sub", 0),
        ("dir/sub/f", 0),
        ("plain", 0x100),
        ("plain/sub", 0),
    ] {
        assert_eq!(xfs_xflags(&t.join(name)), want, "again: {name}");
    }
    Ok(())
}

/// BackOtter: with root, on a loop XFS: a restore that stops between
/// planning and the late pass puts back the XFS options planning took off
/// the directories there, also those of a directory whose node has none
/// (plain's realtime inheritance), which the snapshot can't give back: a
/// plan dropped without being restored (`--dry-run-warmup`, an error in
/// `warm_up_wait`), and a restore whose node stream fails. As in
/// BackOtter's restic (`TestRestorerXFSOptionsInterrupted`).
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_xfs_options_stopped(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::process::Command;

    use rustic_core::{ErrorKind, RusticError};

    let Some(xfs) = loop_xfs()? else {
        return Ok(());
    };
    let repo = xfs_snapshot(set_up_repo)?;
    let dst = xfs.mnt.join("dst");
    restore_with(&repo, &dst, RestoreOptions::default(), with_xfs_options)?;
    let t = dst.join("test");
    assert!(ok(Command::new("xfs_io")
        .args(["-c", "chattr +t"])
        .arg(t.join("plain"))));
    let check = |when: &str| {
        for (name, want) in [("dir", 0x5100), ("plain", 0x100)] {
            assert_eq!(xfs_xflags(&t.join(name)), want, "{when}: {name}");
        }
    };

    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let dest = LocalDestination::new(
        dst.to_str().expect("restore path is valid utf-8"),
        true,
        false,
    )?;
    let ls = repo
        .ls(&node, &LsOptions::default())?
        .map(|item| item.map(|(p, n)| (p, with_xfs_options(n))));
    let opts = RestoreOptions::default();

    // Planned, and not restored. A directory loses its options only once
    // the restore makes an entry in it (D8): plain gets its sub again.
    fs::remove_dir(t.join("plain/sub"))?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    assert_eq!(xfs_xflags(&t.join("plain")), 0, "planned: plain's cleared");
    drop(plan);
    check("plan dropped");

    // Restored with a node stream that fails after its first two nodes.
    fs::remove_dir(t.join("plain/sub"))?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    assert_eq!(
        xfs_xflags(&t.join("plain")),
        0,
        "planned again: plain's cleared"
    );
    let failing = ls.take(2).chain(std::iter::once(Err(RusticError::new(
        ErrorKind::Internal,
        "stopped by the test",
    ))));
    assert!(
        repo.restore(plan, &opts, failing, &dest).is_err(),
        "the failing restore succeeded"
    );
    check("restore failed");

    restore_with(&repo, &dst, opts, with_xfs_options)?;
    check("restored again");
    Ok(())
}

/// BackOtter: with root, on a loop XFS: the destination, which keeps its own
/// metadata (a whole snapshot, which has no node of its own), loses its XFS
/// options while the restore makes entries in it, as any directory there,
/// so that they inherit none of them, and gets them back at the end. As in
/// BackOtter's restic (`TestRestorerXFSOptionsTarget`).
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_xfs_options_destination(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::process::Command;

    let Some(xfs) = loop_xfs()? else {
        return Ok(());
    };
    let repo = xfs_snapshot(set_up_repo)?;
    let dst = xfs.mnt.join("dst");
    fs::create_dir(&dst)?;
    fs::write(dst.join("keep"), "keep")?;
    assert!(ok(Command::new("xfs_io")
        .args(["-c", "extsize 2m", "-c", "chattr +tS"])
        .arg(&dst)));
    assert_eq!(xfs_xflags(&dst), 0x5100, "the destination before");
    restore_with(&repo, &dst, RestoreOptions::default(), with_xfs_options)?;
    for (name, want) in [
        ("", 0x5100),
        ("test", 0),
        ("test/dir", 0x5100),
        ("test/dir/in", 0),
        ("test/plain", 0),
        ("test/plain/sub", 0),
    ] {
        assert_eq!(xfs_xflags(&dst.join(name)), want, "{name:?}");
    }
    Ok(())
}

/// BackOtter: `--clone-from` with the destination inside the directory
/// cloned from, as bko-holt restores a snapper snapshot: `@/.snapshots/1/snapshot`,
/// seeded from `@` (a btrfs snapshot), restored `--exact` with `@` to clone
/// from. A seeded file of the snapshot's size but other contents is restored
/// with the snapshot's contents, never cloned from itself (which emptied it
/// where the file system clones, btrfs and XFS: a 0-byte file with the
/// snapshot's mtime), and the destination's seed is offered to nothing: a
/// file elsewhere in `@` with those contents is cloned instead. The clone
/// itself needs a file system that clones (`TMPDIR` on btrfs or XFS);
/// elsewhere the files are written and the restore is still checked.
#[rstest]
#[cfg(not(windows))]
fn test_restore_clone_from_holding_the_destination(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use rustic_core::PathList;

    let (live, snap, same) = (
        &b"live @ content"[..],
        &b"snapshot 12345"[..],
        &b"same contents."[..],
    );
    let (only_live, only_snap) = (&b"live only 1234"[..], &b"in snapshot 99"[..]);
    let source = tempdir()?;
    let (s, ss) = (source.path(), source.path().join(".snapshots/1/snapshot"));
    fs::create_dir_all(&ss)?;
    for (name, at, in_snap) in [
        ("diff", live, snap),
        ("same", same, same),
        ("moved", only_live, only_snap),
    ] {
        fs::write(s.join(name), at)?;
        fs::write(ss.join(name), in_snap)?;
    }
    // Elsewhere in @, the contents only the snapshot's "moved" has.
    fs::write(s.join("other"), only_snap)?;
    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let _snapshot = repo.backup(
        &opts,
        &PathList::from_iter(Some(s.to_path_buf())),
        SnapshotFile::default(),
    )?;
    let repo = repo.to_indexed()?;

    // @ restored, and the snapshot seeded from it.
    let top = tempdir()?;
    let at = top.path().join("at");
    restore_to(&repo, &at, RestoreOptions::default())?;
    let at = at.join("test");
    let dst = at.join(".snapshots/1/snapshot");
    for name in ["diff", "same", "moved"] {
        _ = fs::copy(at.join(name), dst.join(name))?;
    }

    let from = repo.node_from_snapshot_path("latest:test", |_| true)?;
    let node = repo.node_from_snapshot_path("latest:test/.snapshots/1/snapshot", |_| true)?;
    let ls = repo.ls(&node, &LsOptions::default())?;
    let content = |name: &str| -> Result<Vec<rustic_core::DataId>> {
        let mut found = None;
        for item in ls.clone() {
            let (p, n) = item?;
            if p == Path::new(name) {
                found = n.content;
            }
        }
        Ok(found.expect("the file is in the snapshot"))
    };
    let sources = repo.clone_sources(&from, &at, Some(&dst))?;
    assert_eq!(
        sources.get(&content("diff")?),
        None,
        "the destination's own seed is offered"
    );
    assert_eq!(
        sources.get(&content("moved")?),
        Some(at.join("other").as_path())
    );

    let dest = LocalDestination::new(
        dst.to_str().expect("restore path is valid utf-8"),
        true,
        false,
    )?
    .with_clone_sources(sources);
    let opts = RestoreOptions::default().exact(true);
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    _ = repo.restore(plan, &opts, ls, &dest)?;
    for (name, want) in [("diff", snap), ("same", same), ("moved", only_snap)] {
        assert_eq!(fs::read(dst.join(name))?, want, "{name}");
    }
    for (name, want) in [
        ("diff", live),
        ("same", same),
        ("moved", only_live),
        ("other", only_snap),
    ] {
        assert_eq!(fs::read(at.join(name))?, want, "@'s {name}");
    }
    Ok(())
}

/// BackOtter: backs up `source` (as `test`) into `repo`, for the `--exact`
/// tests below.
#[cfg(not(windows))]
fn backed_up(
    repo: RepoOpen,
    source: &Path,
) -> Result<rustic_core::Repository<impl rustic_core::IndexedFull>> {
    let repo = repo.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let paths = rustic_core::PathList::from_iter(Some(source.to_path_buf()));
    let _snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;
    Ok(repo.to_indexed()?)
}

/// BackOtter: [`restore_to`], returning the errors the plan and the restore
/// counted (`RestoreStats::errors`, `RestoreOutcome::errors`) together.
#[cfg(not(windows))]
fn restore_counting(
    repo: &rustic_core::Repository<impl rustic_core::IndexedFull>,
    dir: &Path,
    opts: RestoreOptions,
) -> Result<u64> {
    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let opts = opts.origin(SnapshotOrigin::of(&snap));
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let dest = LocalDestination::new(dir.to_str().expect("utf-8"), true, false)?;
    let ls = repo.ls(&node, &LsOptions::default())?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    let planned = plan.stats.errors;
    let outcome = repo.restore(plan, &opts, ls, &dest)?;
    Ok(planned + outcome.errors)
}

/// BackOtter: the inode and change time of every regular file below `dir`,
/// by path. Not directories or symlinks: listing one, or reading its target,
/// moves its atime on a file system mounted `relatime` (TMPDIR's tmpfs)
/// whatever it is, and an `--exact` restore then sets it again (exact-rt.sh
/// mounts noatime); a regular file is read with `O_NOATIME`.
#[cfg(not(windows))]
fn inodes(dir: &Path) -> Result<std::collections::BTreeMap<PathBuf, (u64, i64, i64)>> {
    let mut seen = std::collections::BTreeMap::new();
    for entry in walkdir::WalkDir::new(dir).min_depth(1) {
        let entry = entry?;
        let m = fs::symlink_metadata(entry.path())?;
        if !m.is_file() {
            continue;
        }
        _ = seen.insert(
            entry.path().to_path_buf(),
            (m.ino(), m.ctime(), m.ctime_nsec()),
        );
    }
    Ok(seen)
}

/// BackOtter (D4): a second `--exact` restore of the same snapshot changes
/// no file: no inode, no change time, the hard-link group's either (it is
/// already exactly the snapshot's, and keeps its inode). Its atimes are
/// after the restore's change times, which `relatime` (TMPDIR's tmpfs)
/// doesn't move on a read (there is none: `O_NOATIME`). On NetBSD, whose
/// FFS moves them on the reads that verify the contents, they are put back
/// alone, which leaves the change times.
#[rstest]
#[cfg(not(windows))]
fn test_restore_exact_twice_changes_nothing(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("d"))?;
    fs::write(s.join("d/a"), "linked")?;
    fs::hard_link(s.join("d/a"), s.join("d/b"))?;
    fs::write(s.join("c"), "c")?;
    fs::write(s.join("e"), "")?;
    std::os::unix::fs::symlink("c", s.join("s"))?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    let exact = RestoreOptions::default().exact(true).numeric_id(true);
    let late_atime = |mut node: rustic_core::repofile::Node| {
        node.meta.atime = Some(jiff::Timestamp::from_second(4_100_000_000).expect("2099"));
        node
    };
    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let exact = exact.origin(SnapshotOrigin::of(&snap));
    restore_with(&repo, target.path(), exact, late_atime)?;
    let before = inodes(target.path())?;
    let (a, b) = (
        target.path().join("test/d/a"),
        target.path().join("test/d/b"),
    );
    assert_eq!(fs::metadata(&a)?.ino(), fs::metadata(&b)?.ino());
    std::thread::sleep(std::time::Duration::from_millis(20));
    restore_with(&repo, target.path(), exact, late_atime)?;
    assert_eq!(inodes(target.path())?, before);
    assert_eq!(fs::read_to_string(&b)?, "linked");
    Ok(())
}

/// BackOtter (D1): `--exact` breaking a hard link never opens an entry
/// named `.bko-exact-NAME`: a symlink of the snapshot's to a file outside
/// the destination isn't followed (the old fixed temporary name truncated
/// what it pointed at), and a regular file of the snapshot's by that name
/// keeps its contents.
#[rstest]
#[cfg(not(windows))]
fn test_restore_exact_temp_name_is_no_entry(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let outside = tempdir()?;
    let victim = outside.path().join("victim");
    fs::write(&victim, "outside the destination")?;
    let source = tempdir()?;
    let s = source.path();
    fs::write(s.join("foo"), "snapshot foo")?;
    std::os::unix::fs::symlink(&victim, s.join(".bko-exact-foo"))?;
    fs::write(s.join("baz"), "snapshot baz")?;
    fs::write(s.join(".bko-exact-baz"), "a file of the snapshot's")?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    let t = target.path().join("test");
    // Each file shares its inode with a name outside the destination.
    fs::hard_link(t.join("foo"), outside.path().join("foo"))?;
    fs::hard_link(t.join("baz"), outside.path().join("baz"))?;
    let errors = restore_counting(&repo, target.path(), RestoreOptions::default().exact(true))?;
    assert_eq!(errors, 0);
    assert_eq!(fs::read_to_string(&victim)?, "outside the destination");
    assert_eq!(fs::read_link(t.join(".bko-exact-foo"))?, victim);
    assert_eq!(
        fs::read_to_string(t.join(".bko-exact-baz"))?,
        "a file of the snapshot's"
    );
    for name in ["foo", "baz"] {
        assert_eq!(
            fs::read_to_string(t.join(name))?,
            format!("snapshot {name}")
        );
        assert_eq!(
            fs::read_to_string(outside.path().join(name))?,
            format!("snapshot {name}")
        );
        assert_eq!(
            fs::metadata(t.join(name))?.nlink(),
            1,
            "{name}'s link not broken"
        );
    }
    let names: Vec<_> = fs::read_dir(&t)?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<Result<_, _>>()?;
    assert_eq!(names.len(), 4, "{names:?}");
    Ok(())
}

/// BackOtter (D2, E1): a file whose hard link `--exact` can't break (its
/// directory refuses the removal, not running as root) is an error and is
/// left exactly as it is, contents and all, which its other names, outside
/// the destination too, share; the snapshot's other name for it isn't
/// linked to it (an error), and the restore goes on: a file after it gets
/// its metadata. Not as root, who may remove it.
#[rstest]
#[cfg(not(windows))]
fn test_restore_exact_unbroken_link_left_alone(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("d"))?;
    fs::write(s.join("d/foo"), "snapshot")?;
    fs::hard_link(s.join("d/foo"), s.join("d/foo2"))?;
    fs::write(s.join("z"), "z")?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    let t = target.path().join("test");
    let outside = tempdir()?;
    fs::remove_file(t.join("d/foo2"))?;
    fs::remove_file(t.join("d/foo"))?;
    fs::write(t.join("d/foo"), "old")?;
    fs::hard_link(t.join("d/foo"), outside.path().join("o"))?;
    let z_mtime = fs::metadata(s.join("z"))?.mtime();
    filetime::set_file_mtime(t.join("z"), filetime::FileTime::from_unix_time(1, 0))?;
    fs::set_permissions(t.join("d"), fs::Permissions::from_mode(0o555))?;
    let result = restore_counting(&repo, target.path(), RestoreOptions::default().exact(true));
    fs::set_permissions(t.join("d"), fs::Permissions::from_mode(0o755))?;
    assert!(
        result? >= 2,
        "the link not broken and the name not linked are errors"
    );
    assert_eq!(fs::read_to_string(t.join("d/foo"))?, "old");
    assert_eq!(fs::read_to_string(outside.path().join("o"))?, "old");
    assert!(!t.join("d/foo2").exists());
    assert_eq!(fs::metadata(t.join("z"))?.mtime(), z_mtime);
    Ok(())
}

/// BackOtter (E1): a hard link the metadata pass can't make (its directory
/// refuses it, not running as root) is an error of its own, and the
/// restore goes on: it used to stop there, leaving every entry after it
/// without its metadata and the late flags pass undone.
#[rstest]
#[cfg(not(windows))]
fn test_restore_link_failure_goes_on(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("x"))?;
    fs::create_dir(s.join("y"))?;
    fs::write(s.join("x/a"), "a")?;
    fs::hard_link(s.join("x/a"), s.join("y/b"))?;
    fs::write(s.join("z"), "z")?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    let t = target.path().join("test");
    fs::remove_file(t.join("y/b"))?;
    let z_mtime = fs::metadata(s.join("z"))?.mtime();
    filetime::set_file_mtime(t.join("z"), filetime::FileTime::from_unix_time(1, 0))?;
    fs::set_permissions(t.join("y"), fs::Permissions::from_mode(0o555))?;
    let result = restore_counting(&repo, target.path(), RestoreOptions::default());
    fs::set_permissions(t.join("y"), fs::Permissions::from_mode(0o755))?;
    assert!(result? >= 1);
    assert_eq!(fs::metadata(t.join("z"))?.mtime(), z_mtime);
    Ok(())
}

/// BackOtter: whether `chattr ATTRS path` worked: setting `i` or `a` takes
/// root and a file system with them.
#[cfg(target_os = "linux")]
fn chattr(attrs: &str, path: &Path) -> bool {
    std::process::Command::new("chattr")
        .arg(attrs)
        .arg(path)
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// BackOtter: whether the file at `path` is immutable (`lsattr`).
#[cfg(target_os = "linux")]
fn immutable(path: &Path) -> bool {
    has_attr(path, 'i')
}

/// BackOtter: whether the file at `path` has the flag `attr` (`lsattr`).
#[cfg(target_os = "linux")]
fn has_attr(path: &Path, attr: char) -> bool {
    std::process::Command::new("lsattr")
        .arg("-d")
        .arg(path)
        .output()
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .next()
                .is_some_and(|flags| flags.contains(attr))
        })
}

/// BackOtter (D8): an immutable file and an append-only directory whose
/// contents and metadata already match keep their flags, and the file its
/// inode's change time, through a second `--exact` restore: flags come off
/// only for what the restore changes. Root only, on a file system with
/// flags (TMPDIR).
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_exact_flags_left_where_nothing_changes(
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("d"))?;
    fs::write(s.join("d/f"), "f")?;
    if !chattr("+i", &s.join("d/f")) {
        eprintln!("no immutable flag in {}", s.display());
        return Ok(());
    }
    _ = chattr("+a", &s.join("d"));
    let repo = backed_up(set_up_repo?, s);
    _ = chattr("-i", &s.join("d/f"));
    _ = chattr("-a", &s.join("d"));
    let repo = repo?;
    let target = tempdir()?;
    let t = target.path().join("test");
    let exact = RestoreOptions::default().exact(true).numeric_id(true);
    let result = (|| -> Result<_> {
        assert_eq!(restore_counting(&repo, target.path(), exact)?, 0);
        assert!(immutable(&t.join("d/f")));
        let before = inodes(target.path())?;
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(restore_counting(&repo, target.path(), exact)?, 0);
        Ok((before, inodes(target.path())?))
    })();
    let flagged = immutable(&t.join("d/f"));
    let appended = has_attr(&t.join("d"), 'a');
    _ = chattr("-i", &t.join("d/f"));
    _ = chattr("-a", &t.join("d"));
    let (before, after) = result?;
    assert!(flagged, "the second restore lost immutable");
    assert!(appended, "the second restore lost append-only");
    assert_eq!(after, before);
    Ok(())
}

/// BackOtter (ForkAudit1 G4-03, Linux): a flag a file has and its node
/// doesn't goes at a restore of a snapshot of BackOtter's, plain or
/// `--exact`: one set since the backup (`chattr +d`), and one a file the
/// restore makes gets from its directory (`d/old`, older than its
/// directory's flag). A second `--exact` restore then changes nothing; it
/// used to set such a file's metadata again on every run, exit 0, the flag
/// still there. In a snapshot not BackOtter's the flag stays. Where the
/// tests' directory has `chattr +d` for its owner (ext4, XFS, btrfs,
/// tmpfs).
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_takes_off_flags_the_node_lacks(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("d"))?;
    fs::write(s.join("d/old"), "old")?;
    fs::write(s.join("plain"), "plain")?;
    fs::write(s.join("a"), "linked")?;
    fs::hard_link(s.join("a"), s.join("b"))?;
    if !chattr("+d", &s.join("d")) {
        eprintln!("no nodump flag in {}", s.display());
        return Ok(());
    }
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    let t = target.path().join("test");
    let exact = RestoreOptions::default().exact(true).numeric_id(true);
    assert_eq!(restore_counting(&repo, target.path(), exact)?, 0);
    assert!(has_attr(&t.join("d"), 'd'));
    assert!(!has_attr(&t.join("d/old"), 'd'));

    // Set since the backup: on a file, a hard-linked file and a directory
    // made for it.
    assert!(chattr("+d", &t.join("plain")));
    assert!(chattr("+d", &t.join("b")));
    fs::remove_file(t.join("d/old"))?;
    assert_eq!(restore_counting(&repo, target.path(), exact)?, 0);
    for name in ["plain", "a", "b", "d/old"] {
        assert!(!has_attr(&t.join(name), 'd'), "{name} kept nodump");
    }
    assert!(has_attr(&t.join("d"), 'd'), "the node's own flag went");
    let before = inodes(target.path())?;
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(restore_counting(&repo, target.path(), exact)?, 0);
    assert_eq!(inodes(target.path())?, before, "a second --exact wrote");

    // A plain restore too.
    assert!(chattr("+d", &t.join("plain")));
    fs::remove_file(t.join("d/old"))?;
    assert_eq!(
        restore_counting(&repo, target.path(), RestoreOptions::default())?,
        0
    );
    assert!(!has_attr(&t.join("plain"), 'd'), "plain kept nodump");
    assert!(!has_attr(&t.join("d/old"), 'd'), "d/old got nodump from d");

    // Not in a snapshot of another program's, which says nothing of flags.
    assert!(chattr("+d", &t.join("plain")));
    let other = RestoreOptions::default().origin(SnapshotOrigin::Other);
    restore_with(&repo, target.path(), other, |node| node)?;
    assert!(has_attr(&t.join("plain"), 'd'), "another snapshot: kept");
    Ok(())
}

/// BackOtter (D6, D7): `--exact` over an immutable file with other names:
/// the snapshot's name gets a file of its own, the unexpected name in the
/// destination, which sorts before it, is removed all the same (--delete:
/// it is a name of a file the restore replaced a name of), and the name
/// outside the destination keeps the file's flags, which came off held and
/// went back on it. Root only, on a file system with flags (TMPDIR).
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_exact_flags_back_on_other_names(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("d"))?;
    fs::write(s.join("d/b"), "snapshot")?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    let t = target.path().join("test");
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    let outside = tempdir()?;
    let o = outside.path().join("o");
    fs::remove_file(t.join("d/b"))?;
    fs::write(t.join("d/b"), "old")?;
    fs::hard_link(t.join("d/b"), t.join("d/a"))?;
    fs::hard_link(t.join("d/b"), &o)?;
    if !chattr("+i", &o) {
        eprintln!("no immutable flag in {}", outside.path().display());
        return Ok(());
    }
    let result = restore_counting(&repo, target.path(), RestoreOptions::default().exact(true));
    let flagged = immutable(&o);
    _ = chattr("-i", &o);
    _ = chattr("-i", &t.join("d/a"));
    assert_eq!(result?, 0);
    assert!(flagged, "the name outside lost immutable");
    assert_eq!(fs::read_to_string(&o)?, "old");
    assert_eq!(fs::read_to_string(t.join("d/b"))?, "snapshot");
    assert!(
        !t.join("d/a").exists(),
        "the unexpected name is still there"
    );
    assert_eq!(fs::metadata(&o)?.nlink(), 1);
    Ok(())
}

/// BackOtter: with root, a new loop ext4 of 64 MiB that can fold case
/// (`-O casefold`); None, with why, where it can't be had.
#[cfg(target_os = "linux")]
fn loop_ext4_casefold() -> Result<Option<LoopFs>> {
    loop_fs_of(64, "mkfs.ext4", &["-q", "-F", "-O", "casefold"])
}

/// BackOtter: `size` bytes that don't repeat, the same every time.
#[cfg(not(windows))]
fn noise(size: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..size)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[3]
        })
        .collect()
}

/// BackOtter: `--delete` in a case-insensitive directory (ext4 casefolding)
/// leaves what is the snapshot's entry under another name: `SAME` is the
/// snapshot's `same`, and gets its contents, whichever name sorts first
/// (`snapupper` and `SNAPUPPER` too); in `docs`, the snapshot's `Docs`, only
/// what the snapshot hasn't got goes; a file `KIND` where the snapshot has
/// a directory `kind` is replaced by it, a directory `FLAT` where it has a
/// file `flat` too; and every other file is restored.
/// rustic-bko 0.11.4+backotter.14 removed `SAME` once it had planned
/// `same`, then panicked reading it (exit 134, the rest of the restore not
/// done). The same with `--exact`, over what the first restore left. Root
/// only (a loop ext4).
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_delete_leaves_a_case_variant(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let Some(loop_fs) = loop_ext4_casefold()? else {
        return Ok(());
    };
    let source = tempdir()?;
    let s = source.path();
    fs::write(s.join("same"), "same")?;
    fs::write(s.join("SNAPUPPER"), "snapshot")?;
    fs::create_dir_all(s.join("Docs/new"))?;
    fs::write(s.join("Docs/x"), "snapshot x")?;
    fs::write(s.join("Docs/new/n"), "n")?;
    fs::create_dir(s.join("kind"))?;
    fs::write(s.join("kind/f"), "f")?;
    fs::write(s.join("flat"), "flat")?;
    let other = noise(3 << 20, 7);
    fs::write(s.join("other"), &other)?;
    let repo = backed_up(set_up_repo?, s)?;
    let dst = loop_fs.mnt.join("dst");
    let t = dst.join("test");
    fs::create_dir_all(&t)?;
    assert!(chattr("+F", &t), "no casefolding on {}", t.display());
    fs::write(t.join("SAME"), "same")?;
    fs::write(t.join("snapupper"), "old")?;
    fs::create_dir(t.join("docs"))?;
    fs::write(t.join("docs/x"), "old x")?;
    fs::write(t.join("docs/y"), "unexpected")?;
    fs::write(t.join("KIND"), "a file where the snapshot has a directory")?;
    fs::create_dir(t.join("FLAT"))?;
    fs::write(
        t.join("FLAT/junk"),
        "a directory where the snapshot has a file",
    )?;
    fs::write(t.join("extra"), "unexpected")?;
    for opts in [
        RestoreOptions::default().delete(true),
        RestoreOptions::default()
            .delete(true)
            .exact(true)
            .numeric_id(true),
    ] {
        assert_eq!(restore_counting(&repo, &dst, opts)?, 0, "{opts:?}");
        assert_eq!(fs::read_to_string(t.join("same"))?, "same");
        assert_eq!(fs::read_to_string(t.join("SNAPUPPER"))?, "snapshot");
        assert_eq!(fs::read_to_string(t.join("Docs/x"))?, "snapshot x");
        assert_eq!(fs::read_to_string(t.join("Docs/new/n"))?, "n");
        assert_eq!(fs::read_to_string(t.join("kind/f"))?, "f");
        assert_eq!(fs::read_to_string(t.join("flat"))?, "flat");
        assert!(fs::read(t.join("other"))? == other, "other's contents");
        assert!(
            !t.join("docs/y").exists(),
            "the unexpected docs/y is still there"
        );
        assert!(
            !t.join("extra").exists(),
            "the unexpected extra is still there"
        );
        let mut names: Vec<_> = fs::read_dir(&t)?
            .map(|e| e.map(|e| e.file_name().to_string_lossy().to_lowercase()))
            .collect::<Result<_, _>>()?;
        names.sort();
        assert_eq!(
            names,
            ["docs", "flat", "kind", "other", "same", "snapupper"]
        );
    }
    Ok(())
}

/// BackOtter: a file the restore planned to take a part of its contents
/// from, gone before the restore read it (a directory there now), leaves the files that were to
/// get that part without their contents, each an error (the restore's
/// error names how many), and the restore goes on: it used to panic (exit
/// 134), the rest of the restore not done.
#[rstest]
#[cfg(not(windows))]
fn test_restore_existing_file_gone_is_no_panic(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    let s = source.path();
    let data = noise(8 << 20, 11);
    fs::write(s.join("f"), &data)?;
    fs::write(s.join("g"), &data)?;
    fs::write(s.join("h"), "h")?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    let t = target.path().join("test");
    // f keeps its first chunks and g is gone: g's chunks are read from f,
    // which is a directory by then (it can't be read, nor made again by
    // f's own writes). h is left as it is: a blob to write that sorts
    // first in the pack would have the pack read whole, f's chunks too
    // (PackInfo::coalesce).
    let mut changed = data.clone();
    let len = changed.len();
    changed[len - 4096..].fill(0x5a);
    fs::write(t.join("f"), &changed)?;
    fs::remove_file(t.join("g"))?;

    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let opts = RestoreOptions::default().origin(SnapshotOrigin::of(&snap));
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let dest = LocalDestination::new(target.path().to_str().expect("utf-8"), true, false)?;
    let ls = repo.ls(&node, &LsOptions::default())?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    fs::remove_file(t.join("f"))?;
    fs::create_dir(t.join("f"))?;
    // f and g without their contents: the restore's error.
    let err = repo
        .restore(plan, &opts, ls, &dest)
        .expect_err("contents not restored");
    assert!(err.to_string().contains("could not be restored"), "{err}");
    assert!(
        fs::read(t.join("g")).ok() != Some(data),
        "g restored from what?"
    );
    assert_eq!(fs::read_to_string(t.join("h"))?, "h");
    Ok(())
}

/// BackOtter: a blob whose contents aren't its id's (here two blobs of a
/// pack have each other's: both decrypt, as each is authenticated, but not
/// as the blob it is) is written to none of the files that have it, each an
/// error (the restore's error names how many); the others, read from the
/// pack at once with them, are restored. Once the pack is right, the next
/// restore writes them. Such a blob's contents used to be written, and
/// nothing said.
#[test]
#[cfg(not(windows))]
fn test_restore_wrong_blob_in_pack_is_not_written() -> Result<()> {
    use std::sync::Arc;

    use rustic_core::{
        ConfigOptions, Credentials, FileType, KeyOptions, ReadBackend, Repository,
        RepositoryBackends, RepositoryOptions, WriteBackend, repofile::MasterKey,
    };
    use rustic_testing::backend::in_memory_backend::InMemoryBackend;

    let be = Arc::new(InMemoryBackend::new());
    let backends = RepositoryBackends::new(be.clone(), None);
    let repo = Repository::new(&RepositoryOptions::default(), &backends)?.init(
        &Credentials::Masterkey(MasterKey::new()),
        &KeyOptions::default(),
        &ConfigOptions::default(),
    )?;
    let source = tempdir()?;
    let [a, b, c] = [1, 3, 5].map(|seed| noise(200_000, seed));
    // Three files of the same contents.
    for (name, data) in [("a", &a), ("a2", &a), ("a3", &a), ("b", &b), ("c", &c)] {
        fs::write(source.path().join(name), data)?;
    }
    let repo = backed_up(repo, source.path())?;

    // a's blob and b's, of the same length and in the same pack, swapped.
    let blob = |name: &str| -> Result<_> {
        let node = repo.node_from_snapshot_path(&format!("latest:test/{name}"), |_| true)?;
        let content = node.content.expect("a file has contents");
        assert_eq!(content.len(), 1, "{name}");
        let ie = repo.get_index_entry(&content[0])?;
        let start = ie.location.offset as usize;
        Ok((ie.pack, start..start + ie.location.length as usize))
    };
    let ((pack, at_a), (pack_b, at_b)) = (blob("a")?, blob("b")?);
    assert_eq!((pack, at_a.len()), (pack_b, at_b.len()));
    let swap = || -> Result<()> {
        let mut data = be.read_full(FileType::Pack, &pack)?.to_vec();
        for (x, y) in at_a.clone().zip(at_b.clone()) {
            data.swap(x, y);
        }
        be.remove(FileType::Pack, &pack, false)?;
        be.write_bytes(FileType::Pack, &pack, false, data.into())?;
        Ok(())
    };
    swap()?;

    let target = tempdir()?;
    let t = target.path().join("test");
    fs::create_dir(&t)?;
    fs::write(t.join("a2"), "what was there")?;
    let err = restore_to(&repo, target.path(), RestoreOptions::default())
        .expect_err("the contents of a, a2, a3 and b not restored");
    let err = err.to_string();
    assert!(err.contains("of `4` files could not be restored"), "{err}");
    for name in ["a", "a3", "b"] {
        assert!(!t.join(name).exists(), "{name} written");
    }
    assert_eq!(fs::read_to_string(t.join("a2"))?, "what was there");
    assert!(fs::read(t.join("c"))? == c, "c differs");

    swap()?;
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    for (name, data) in [("a", &a), ("a2", &a), ("a3", &a), ("b", &b), ("c", &c)] {
        assert!(fs::read(t.join(name))? == *data, "{name} differs");
    }
    Ok(())
}

/// BackOtter: a file the restore planned to take a part of its contents
/// from, which the part matched, with another there by the time it is read
/// leaves the files that were to get it without their contents, each an
/// error, and the restore goes on: they used to get what was there, with
/// nothing said.
#[rstest]
#[cfg(not(windows))]
fn test_restore_existing_file_changed_is_not_copied(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let source = tempdir()?;
    let s = source.path();
    let data = noise(200_000, 17);
    fs::write(s.join("f"), &data)?;
    fs::write(s.join("g"), &data)?;
    fs::write(s.join("h"), "h")?;
    fs::set_permissions(s.join("h"), fs::Permissions::from_mode(0o640))?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    let t = target.path().join("test");
    // g's contents are read from f (verified to have them), which has
    // others by then, of the same size.
    fs::remove_file(t.join("g"))?;
    fs::set_permissions(t.join("h"), fs::Permissions::from_mode(0o600))?;

    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let opts = RestoreOptions::default()
        .verify_existing(true)
        .origin(SnapshotOrigin::of(&snap));
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let dest = LocalDestination::new(target.path().to_str().expect("utf-8"), true, false)?;
    let ls = repo.ls(&node, &LsOptions::default())?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    let mut changed = data.clone();
    changed[100_000] ^= 1;
    fs::write(t.join("f"), &changed)?;
    let err = repo
        .restore(plan, &opts, ls, &dest)
        .expect_err("the contents of g not restored");
    let err = err.to_string();
    assert!(err.contains("of `1` files could not be restored"), "{err}");
    assert!(!t.join("g").exists(), "g written");
    assert!(fs::read(t.join("f"))? == changed, "f written");
    // The rest is restored, metadata and all.
    assert_eq!(fs::metadata(t.join("h"))?.mode() & 0o7777, 0o640);

    // The next restore that verifies what is there writes both.
    restore_to(
        &repo,
        target.path(),
        RestoreOptions::default().verify_existing(true),
    )?;
    for name in ["f", "g"] {
        assert!(fs::read(t.join(name))? == data, "{name} differs");
    }
    Ok(())
}

/// BackOtter (ForkAudit1 G6-01): a file whose contents couldn't be restored
/// (it is there with the snapshot's size and other contents, and can't be
/// opened for writing) doesn't get the snapshot's mtime, nor does another
/// name of it (a hard link): the restore fails, and the next one, with the
/// same options, which trusts a size and an mtime that match, writes the
/// file once it can. With the snapshot's mtime the next restore left the
/// wrong contents and reported nothing. Not as root, who may write it.
#[rstest]
#[cfg(not(windows))]
fn test_restore_failed_contents_get_no_mtime(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let source = tempdir()?;
    let s = source.path();
    let data = noise(300_000, 5);
    fs::write(s.join("f"), &data)?;
    fs::write(s.join("l"), &data[..1000])?;
    fs::hard_link(s.join("l"), s.join("l2"))?;
    fs::write(s.join("z"), "z")?;
    let old = filetime::FileTime::from_unix_time(1_600_000_000, 0);
    for name in ["f", "l", "z"] {
        filetime::set_file_mtime(s.join(name), old)?;
    }
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    let t = target.path().join("test");
    fs::create_dir(&t)?;
    for (name, len) in [("f", data.len()), ("l", 1000)] {
        fs::write(t.join(name), vec![0x5a; len])?;
        fs::set_permissions(t.join(name), fs::Permissions::from_mode(0o444))?;
    }
    let mtime = |name: &str| fs::metadata(t.join(name)).map(|m| m.mtime());

    let err = restore_to(&repo, target.path(), RestoreOptions::default())
        .expect_err("the contents of f and l not restored");
    assert!(err.to_string().contains("could not be restored"), "{err}");
    // The rest is restored, metadata and all.
    assert_eq!(fs::read_to_string(t.join("z"))?, "z");
    assert_eq!(mtime("z")?, old.unix_seconds());
    let after_first = [mtime("f")?, mtime("l")?, mtime("l2")?];

    for name in ["f", "l"] {
        fs::set_permissions(t.join(name), fs::Permissions::from_mode(0o644))?;
    }
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    assert!(
        fs::read(t.join("f"))? == data,
        "f still has its old contents"
    );
    assert!(
        fs::read(t.join("l"))? == data[..1000],
        "l still has its old contents"
    );
    assert!(
        fs::read(t.join("l2"))? == data[..1000],
        "l2 still has its old contents"
    );
    for (name, first) in ["f", "l", "l2"].into_iter().zip(after_first) {
        assert_ne!(
            first,
            old.unix_seconds(),
            "{name} got the snapshot's mtime without its contents"
        );
        assert_eq!(mtime(name)?, old.unix_seconds(), "{name}");
    }
    Ok(())
}

/// BackOtter (ForkAudit1 G6-10): a node whose path would leave the
/// destination (`..`, an absolute path), as a damaged or crafted snapshot
/// could hold, stops the plan with an error before the restore's own code
/// removes, clears, clones or links anything at it (every path there is
/// taken from `target_of`), with `--delete` and `--exact` too; and the
/// metadata pass, given such a path, counts an error for it and makes
/// nothing: not the file, not the hard link. What is beside the destination
/// stays as it is.
#[rstest]
#[cfg(not(windows))]
fn test_restore_refuses_paths_leaving_the_destination(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    let s = source.path();
    fs::write(s.join("a"), "linked")?;
    fs::hard_link(s.join("a"), s.join("b"))?;
    fs::write(s.join("f"), "snapshot f")?;
    let repo = backed_up(set_up_repo?, s)?;
    let outer = tempdir()?;
    let dir = outer.path().join("dest");
    fs::create_dir(&dir)?;
    fs::write(outer.path().join("x"), "outside")?;
    let beside = || -> Result<Vec<_>> {
        let mut names: Vec<_> = fs::read_dir(outer.path())?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<Result<_, _>>()?;
        names.sort();
        assert_eq!(fs::read_to_string(outer.path().join("x"))?, "outside");
        Ok(names)
    };
    let before = beside()?;

    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let dest = LocalDestination::new(dir.to_str().expect("utf-8"), true, false)?;
    // The snapshot's nodes, the one at `from` at `to` instead.
    let ls_opts = LsOptions::default();
    let renamed = |from: &'static str, to: &'static str| -> Result<_> {
        Ok(repo.ls(&node, &ls_opts)?.map(move |item| {
            item.map(|(p, n)| {
                (
                    if p == Path::new(from) {
                        PathBuf::from(to)
                    } else {
                        p
                    },
                    n,
                )
            })
        }))
    };
    let absolute = outer.path().join("x").to_str().expect("utf-8").to_string();
    let absolute: &'static str = absolute.leak();
    for opts in [
        RestoreOptions::default(),
        RestoreOptions::default().delete(true),
        RestoreOptions::default().exact(true),
    ] {
        let opts = opts.origin(SnapshotOrigin::of(&snap));
        // Something there already, for --delete and --exact to work on.
        restore_to(&repo, &dir, opts)?;
        for (from, to) in [
            ("test/f", "../x"),
            ("test/f", "test/../../x"),
            ("test/f", absolute),
            // The later name of a hard-linked file.
            ("test/b", "../y"),
        ] {
            let planned = repo.prepare_restore(&opts, renamed(from, to)?, &dest, false);
            let err = planned.expect_err("a path leaving the destination");
            assert!(
                err.to_string().contains("Invalid path in snapshot"),
                "{to}: {err}"
            );
            assert_eq!(beside()?, before, "{to}");

            // The metadata pass alone, after a plan of the snapshot as it is.
            let ls = repo.ls(&node, &ls_opts)?;
            let plan = repo.prepare_restore(&opts, ls, &dest, false)?;
            let outcome = repo.restore(plan, &opts, renamed(from, to)?, &dest)?;
            assert!(outcome.errors >= 1, "{to}: no error counted");
            assert_eq!(beside()?, before, "{to}");
        }
    }
    Ok(())
}

/// BackOtter (D7): `--exact --delete` over a hard-linked pair whose names
/// are two immutable files with other names each, unexpected ones: the
/// pair gets a file of its own, and both unexpected names go, the second
/// file's too (its name `b` is in the way of the link, so that `--delete`
/// knows it: rustic-bko 0.11.4+backotter.14 left
/// `y_extra`, "Operation not permitted"). Root only, on a file system with
/// flags (TMPDIR).
#[rstest]
#[cfg(target_os = "linux")]
fn test_restore_exact_delete_link_group_in_the_way(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let source = tempdir()?;
    let s = source.path();
    fs::create_dir(s.join("d"))?;
    fs::write(s.join("d/a"), "snapshot")?;
    fs::hard_link(s.join("d/a"), s.join("d/b"))?;
    if !chattr("+i", &s.join("d/a")) {
        eprintln!("no immutable flag in {}", s.display());
        return Ok(());
    }
    let repo = backed_up(set_up_repo?, s);
    _ = chattr("-i", &s.join("d/a"));
    let repo = repo?;
    let target = tempdir()?;
    let d = target.path().join("test/d");
    fs::create_dir_all(&d)?;
    fs::write(d.join("a"), "old X")?;
    fs::hard_link(d.join("a"), d.join("x_extra"))?;
    fs::write(d.join("b"), "old Y")?;
    fs::hard_link(d.join("b"), d.join("y_extra"))?;
    assert!(chattr("+i", &d.join("a")) && chattr("+i", &d.join("b")));
    let exact = RestoreOptions::default()
        .exact(true)
        .delete(true)
        .numeric_id(true);
    let result = restore_counting(&repo, target.path(), exact);
    let left: Vec<_> = ["x_extra", "y_extra"]
        .into_iter()
        .filter(|n| d.join(n).exists())
        .collect();
    let flagged = immutable(&d.join("a")) && immutable(&d.join("b"));
    for entry in fs::read_dir(&d)? {
        _ = chattr("-i", &entry?.path());
    }
    assert_eq!(result?, 0);
    assert!(left.is_empty(), "unexpected names left: {left:?}");
    assert!(flagged, "the pair lost immutable");
    assert_eq!(fs::read_to_string(d.join("a"))?, "snapshot");
    assert_eq!(
        fs::metadata(d.join("a"))?.ino(),
        fs::metadata(d.join("b"))?.ino()
    );
    assert_eq!(fs::metadata(d.join("a"))?.nlink(), 2);
    Ok(())
}

/// BackOtter: the directories below `top` named by `names`, one in the
/// other, opened by descriptors (a path that deep is too long for a system
/// call): each one's, `top`'s first.
#[cfg(target_os = "linux")]
pub(super) fn open_chain(top: &Path, names: &[String]) -> Result<Vec<std::os::fd::OwnedFd>> {
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::Mode;

    let how = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut fds = vec![open(top, how, Mode::empty())?];
    for name in names {
        let fd = openat(fds.last().unwrap(), name.as_str(), how, Mode::empty())
            .map_err(|err| anyhow::anyhow!("{name}: {err}"))?;
        fds.push(fd);
    }
    Ok(fds)
}

/// BackOtter: the file `name` in the directory `dir`, opened by `how`
/// (`O_NOFOLLOW` too), with `mode` if it is made.
#[cfg(target_os = "linux")]
pub(super) fn file_at(
    dir: &std::os::fd::OwnedFd,
    name: &str,
    how: nix::fcntl::OFlag,
    mode: u32,
) -> Result<File> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;

    let how = how | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    Ok(File::from(openat(
        dir,
        name,
        how,
        Mode::from_bits_truncate(mode),
    )?))
}

/// BackOtter (BackShot2's fail-001): a tree deeper than a path a system
/// call takes (`PATH_MAX`, 4096 bytes) is backed up whole, and restored
/// whole, each directory and the file at the bottom with their metadata (a
/// mode, an mtime, an extended attribute) and contents, and a symlink;
/// then restored again over itself, and with `--delete` over an unexpected
/// file at the bottom, which goes. rustic-bko 0.11.4+backotter.16 left out
/// of the backup everything past `PATH_MAX`, with a warning, and exited 0;
/// its restore couldn't make it either (`ENAMETOOLONG`).
#[rstest]
#[cfg(target_os = "linux")]
fn test_backup_restore_past_path_max(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::io::Read;
    use std::time::{Duration, SystemTime};

    use nix::fcntl::{AtFlags, OFlag, readlinkat};
    use nix::sys::stat::{FileStat, Mode, fstat, fstatat, mkdirat};
    use rustic_core::PathList;
    use xattr::FileExt;

    let source = tempdir()?;
    let names: Vec<String> = (0..120)
        .map(|i| format!("d{i:03}{}", "x".repeat(36)))
        .collect();
    let deep: PathBuf = names.iter().collect();
    assert!(source.path().join(&deep).as_os_str().len() > 4096);
    // The tree, made through descriptors.
    for (i, name) in names.iter().enumerate() {
        let fds = open_chain(source.path(), &names[..i])?;
        let mode = if i % 2 == 0 { 0o750 } else { 0o705 };
        mkdirat(
            fds.last().unwrap(),
            name.as_str(),
            Mode::from_bits_truncate(mode),
        )?;
    }
    let fds = open_chain(source.path(), &names)?;
    let bottom = fds.last().unwrap();
    let mut leaf = file_at(bottom, "leaf", OFlag::O_WRONLY | OFlag::O_CREAT, 0o640)?;
    leaf.write_all(b"deep down")?;
    if leaf.set_xattr("user.bko", b"otter").is_err() {
        eprintln!("no user xattrs in {}", source.path().display());
        return Ok(());
    }
    let mtime = SystemTime::UNIX_EPOCH + Duration::new(1_600_000_000, 123_456_789);
    leaf.set_times(fs::FileTimes::new().set_modified(mtime).set_accessed(mtime))?;
    drop(leaf);
    nix::unistd::symlinkat("leaf", bottom, "lnk")?;
    let times = |st: &FileStat| (st.st_mode, st.st_mtime, st.st_mtime_nsec);
    let want: Vec<_> = fds
        .iter()
        .map(|fd| fstat(fd).map(|st| times(&st)))
        .collect::<Result<_, _>>()?;
    let want_leaf = times(&fstatat(bottom, "leaf", AtFlags::AT_SYMLINK_NOFOLLOW)?);
    drop(fds);

    let repo = set_up_repo?.to_indexed_ids()?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let paths = PathList::from_iter(Some(source.path().to_path_buf()));
    let snap = repo.backup(&opts, &paths, SnapshotFile::default())?;
    assert_eq!(snap.summary.as_ref().map(|s| s.items_incomplete), Some(0));
    let repo = repo.to_indexed()?;
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let listed: Vec<PathBuf> = repo
        .ls(&node, &LsOptions::default())?
        .map(|item| item.map(|(p, _)| p))
        .collect::<Result<_, _>>()?;
    let test = PathBuf::from("test");
    assert!(
        listed.contains(&test.join(&deep).join("leaf")),
        "{} entries",
        listed.len()
    );
    assert!(listed.contains(&test.join(&deep).join("lnk")));

    let target = tempdir()?;
    let check = || -> Result<()> {
        let fds = open_chain(&target.path().join("test"), &names)?;
        for (i, (fd, want)) in fds.iter().zip(&want).enumerate().skip(1) {
            assert_eq!(times(&fstat(fd)?), *want, "mode and mtime of directory {i}");
        }
        let bottom = fds.last().unwrap();
        assert_eq!(
            times(&fstatat(bottom, "leaf", AtFlags::AT_SYMLINK_NOFOLLOW)?),
            want_leaf
        );
        let mut leaf = file_at(bottom, "leaf", OFlag::O_RDONLY, 0)?;
        let mut data = String::new();
        _ = leaf.read_to_string(&mut data)?;
        assert_eq!(data, "deep down");
        assert_eq!(leaf.get_xattr("user.bko")?, Some(b"otter".to_vec()));
        assert_eq!(readlinkat(bottom, "lnk")?, "leaf");
        assert!(
            fstatat(bottom, "extra", AtFlags::AT_SYMLINK_NOFOLLOW).is_err(),
            "extra left"
        );
        Ok(())
    };
    assert_eq!(
        restore_counting(&repo, target.path(), RestoreOptions::default())?,
        0
    );
    check()?;

    // Again over it, as it is.
    assert_eq!(
        restore_counting(&repo, target.path(), RestoreOptions::default())?,
        0
    );
    check()?;

    // And with --delete, over a file the snapshot hasn't got at the bottom.
    let fds = open_chain(&target.path().join("test"), &names)?;
    drop(file_at(
        fds.last().unwrap(),
        "extra",
        OFlag::O_WRONLY | OFlag::O_CREAT,
        0o600,
    )?);
    drop(fds);
    let delete = RestoreOptions::default().delete(true);
    assert_eq!(restore_counting(&repo, target.path(), delete)?, 0);
    check()
}

/// BackOtter (audit rs-dest-4): a restore stopped before its metadata pass
/// (interrupted, crashed), here right after its plan, leaves the symlinks
/// and FIFOs of the destination that were right already.
#[rstest]
#[cfg(not(windows))]
fn test_restore_stopped_keeps_right_special_files(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, symlink};

    let source = tempdir()?;
    let s = source.path();
    fs::write(s.join("f"), "f")?;
    symlink("f", s.join("lib"))?;
    nix::unistd::mkfifo(
        &s.join("pipe"),
        nix::sys::stat::Mode::from_bits_truncate(0o644),
    )?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    let t = target.path().join("test");
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    let there = || {
        (
            fs::read_link(t.join("lib")).ok(),
            fs::symlink_metadata(t.join("pipe")).is_ok_and(|m| m.file_type().is_fifo()),
        )
    };
    let right = (Some(PathBuf::from("f")), true);
    assert_eq!(there(), right);

    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let opts = RestoreOptions::default().origin(SnapshotOrigin::of(&snap));
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let dest = LocalDestination::new(target.path().to_str().expect("utf-8"), true, false)?;
    let ls = repo.ls(&node, &LsOptions::default())?;
    let _plan = repo.prepare_restore(&opts, ls, &dest, false)?;

    assert_eq!(
        there(),
        right,
        "(symlink's target, FIFO there) after the plan"
    );
    Ok(())
}

/// BackOtter (audit rs-restore-2): a symlink or FIFO the destination has
/// already, as the snapshot has it, is still there after the plan, while the
/// contents are written: a restore stopped there (an abort, Ctrl-C, a power
/// loss) must not leave an installed system without /lib, /lib64 or a soname
/// link. Special files are made again only in the metadata pass, after all
/// contents.
#[rstest]
#[cfg(not(windows))]
fn test_restore_plan_keeps_identical_special_files(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;

    let source = tempdir()?;
    let s = source.path();
    fs::create_dir_all(s.join("usr/lib"))?;
    fs::write(s.join("usr/lib/ld.so"), "ld")?;
    std::os::unix::fs::symlink("usr/lib", s.join("lib"))?;
    nix::unistd::mkfifo(&s.join("pipe"), nix::sys::stat::Mode::S_IRWXU)?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    let t = target.path().join("test");
    assert_eq!(fs::read_link(t.join("lib"))?, PathBuf::from("usr/lib"));
    assert!(fs::symlink_metadata(t.join("pipe"))?.file_type().is_fifo());

    // The same restore again, stopped after its plan, as an abort while the
    // contents are written would stop it.
    let snap = repo.get_snapshot_from_str("latest", |_| true)?;
    let opts = RestoreOptions::default().origin(SnapshotOrigin::of(&snap));
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let dest = LocalDestination::new(target.path().to_str().expect("utf-8"), true, false)?;
    let ls = repo.ls(&node, &LsOptions::default())?;
    let _plan = repo.prepare_restore(&opts, ls, &dest, false)?;
    assert_eq!(
        (
            fs::read_link(t.join("lib")).ok(),
            fs::symlink_metadata(t.join("pipe")).is_ok_and(|m| m.file_type().is_fifo()),
        ),
        (Some(PathBuf::from("usr/lib")), true),
        "(lib's target, pipe there) after the plan, before any contents"
    );
    Ok(())
}

/// BackOtter (audit rs-restore-3): a blob that can't be decrypted (a damaged
/// pack) leaves the file that has it without its contents, an error, and the
/// restore goes on: the other files of the same read are written, the
/// symlinks made and the metadata set. It used to panic (rustic's release
/// profile has `panic = "abort"`: exit 134, no metadata pass at all).
#[test]
#[cfg(not(windows))]
fn test_restore_damaged_pack_is_no_panic() -> Result<()> {
    use std::{os::unix::fs::PermissionsExt, sync::Arc};

    use rustic_core::{
        ConfigOptions, Credentials, FileType, KeyOptions, ReadBackend, Repository,
        RepositoryBackends, RepositoryOptions, WriteBackend, repofile::MasterKey,
    };
    use rustic_testing::backend::in_memory_backend::InMemoryBackend;

    let be = Arc::new(InMemoryBackend::new());
    let backends = RepositoryBackends::new(be.clone(), None);
    let repo = Repository::new(&RepositoryOptions::default(), &backends)?.init(
        &Credentials::Masterkey(MasterKey::new()),
        &KeyOptions::default(),
        &ConfigOptions::default(),
    )?;
    let source = tempdir()?;
    let s = source.path();
    let [a, b] = [1, 3].map(|seed| noise(200_000, seed));
    fs::write(s.join("a"), &a)?;
    fs::write(s.join("b"), &b)?;
    fs::set_permissions(s.join("b"), fs::Permissions::from_mode(0o700))?;
    std::os::unix::fs::symlink("b", s.join("lib"))?;
    let repo = backed_up(repo, s)?;

    // A few bytes of a's blob, overwritten in its pack.
    let node = repo.node_from_snapshot_path("latest:test/a", |_| true)?;
    let content = node.content.expect("a file has contents");
    let ie = repo.get_index_entry(&content[0])?;
    let at = ie.location.offset as usize + 100;
    let mut data = be.read_full(FileType::Pack, &ie.pack)?.to_vec();
    for byte in &mut data[at..at + 16] {
        *byte ^= 0xff;
    }
    be.remove(FileType::Pack, &ie.pack, false)?;
    be.write_bytes(FileType::Pack, &ie.pack, false, data.into())?;

    let target = tempdir()?;
    let t = target.path().join("test");
    let err = restore_to(&repo, target.path(), RestoreOptions::default())
        .expect_err("the contents of a not restored");
    assert!(err.to_string().contains("could not be restored"), "{err}");
    assert!(fs::read(t.join("b"))? == b, "b differs");
    assert_eq!(fs::metadata(t.join("b"))?.mode() & 0o7777, 0o700);
    assert_eq!(fs::read_link(t.join("lib"))?, PathBuf::from("b"));
    Ok(())
}

/// BackOtter (B1, rs-restore-3): a pack that can't be read at all (gone, a
/// bad sector, a network error that outlasts the backend's retries), after
/// a few tries, leaves the files that were to get its blobs without their
/// contents, an error, and the restore goes on: the other files are
/// written, the symlinks made and the metadata set. It used to panic at
/// read_partial's unwrap.
#[test]
#[cfg(not(windows))]
fn test_restore_unreadable_pack_leaves_its_files_only() -> Result<()> {
    use std::{os::unix::fs::PermissionsExt, sync::Arc};

    use rustic_backend::LocalBackend;
    use rustic_core::{
        ConfigOptions, Credentials, FileType, KeyOptions, Repository, RepositoryBackends,
        RepositoryOptions, WriteBackend, repofile::MasterKey,
    };

    // A local repository: its pack file is removed, and reading it fails.
    let repo_dir = tempdir()?;
    let be = Arc::new(LocalBackend::new(
        repo_dir.path().to_str().expect("utf-8"),
        None,
    )?);
    let backends = RepositoryBackends::new(be.clone(), None);
    let options = RepositoryOptions::default().no_cache(true);
    let key = MasterKey::new();
    let repo = Repository::new(&options, &backends)?.init(
        &Credentials::Masterkey(key.clone()),
        &KeyOptions::default(),
        &ConfigOptions::default(),
    )?;
    let source = tempdir()?;
    let s = source.path();
    let [a, b] = [5, 7].map(|seed| noise(200_000, seed));
    fs::write(s.join("a"), &a)?;
    fs::set_permissions(s.join("a"), fs::Permissions::from_mode(0o640))?;
    // a alone first, so that its blob is in a pack of its own: b's, in the
    // second backup's pack, is still read.
    drop(backed_up(repo, s)?);
    let repo = Repository::new(&options, &backends)?.open(&Credentials::Masterkey(key))?;
    fs::create_dir(s.join("d"))?;
    fs::write(s.join("d/b"), &b)?;
    fs::set_permissions(s.join("d/b"), fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(s.join("d"), fs::Permissions::from_mode(0o750))?;
    std::os::unix::fs::symlink("d/b", s.join("lib"))?;
    let repo = backed_up(repo, s)?;

    // a's pack is gone.
    let pack_of = |path: &str| -> Result<_> {
        let node = repo.node_from_snapshot_path(path, |_| true)?;
        let content = node.content.expect("a file has contents");
        Ok(repo.get_index_entry(&content[0])?.pack)
    };
    let pack = pack_of("latest:test/a")?;
    assert_ne!(pack, pack_of("latest:test/d/b")?, "a and b in one pack");
    be.remove(FileType::Pack, &pack, false)?;

    let target = tempdir()?;
    let t = target.path().join("test");
    let err = restore_to(&repo, target.path(), RestoreOptions::default())
        .expect_err("the contents of a not restored");
    assert!(err.to_string().contains("could not be restored"), "{err}");
    assert!(err.to_string().contains('1'), "{err}");
    assert!(fs::read(t.join("d/b"))? == b, "b differs");
    assert_eq!(fs::metadata(t.join("d/b"))?.mode() & 0o7777, 0o700);
    assert_eq!(fs::metadata(t.join("d"))?.mode() & 0o7777, 0o750);
    assert_eq!(fs::read_link(t.join("lib"))?, PathBuf::from("d/b"));
    // a isn't made (as with a blob of other contents): nothing there looks
    // restored.
    assert!(fs::read(t.join("a")).map_or(true, |data| data != a));
    Ok(())
}

/// BackOtter (B1, rs-restore-2): a restore over a tree that has the
/// snapshot's symlinks and FIFOs already, and one symlink that points
/// elsewhere, ends with each as the snapshot has it: the same ones are kept
/// (the same inode), the other one replaced, and all get their metadata.
#[rstest]
#[cfg(not(windows))]
fn test_restore_keeps_same_special_files_replaces_others(
    set_up_repo: Result<RepoOpen>,
) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, symlink};

    let source = tempdir()?;
    let s = source.path();
    fs::write(s.join("f"), "f")?;
    fs::write(s.join("g"), "g")?;
    symlink("f", s.join("same"))?;
    symlink("f", s.join("other"))?;
    nix::unistd::mkfifo(
        &s.join("pipe"),
        nix::sys::stat::Mode::from_bits_truncate(0o640),
    )?;
    let repo = backed_up(set_up_repo?, s)?;
    let target = tempdir()?;
    let t = target.path().join("test");
    fs::create_dir_all(&t)?;
    symlink("f", t.join("same"))?;
    symlink("g", t.join("other"))?;
    nix::unistd::mkfifo(
        &t.join("pipe"),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )?;
    let ino = |name: &str| fs::symlink_metadata(t.join(name)).map(|m| m.ino());
    let (same, pipe) = (ino("same")?, ino("pipe")?);
    restore_to(&repo, target.path(), RestoreOptions::default())?;
    assert_eq!(fs::read_link(t.join("same"))?, PathBuf::from("f"));
    assert_eq!(fs::read_link(t.join("other"))?, PathBuf::from("f"));
    let meta = fs::symlink_metadata(t.join("pipe"))?;
    assert!(meta.file_type().is_fifo());
    assert_eq!(meta.mode() & 0o7777, 0o640);
    assert_eq!(
        (ino("same")?, ino("pipe")?),
        (same, pipe),
        "kept, not made anew"
    );
    Ok(())
}

/// BackOtter (B1, rs-restore-3): a pack cut short (a bad sector, a truncated
/// upload) fails the one read of all the blobs it has for the restore; each
/// blob is then read alone, and only the files whose blobs are past the cut
/// are left without their contents.
#[test]
#[cfg(not(windows))]
fn test_restore_pack_cut_short_costs_only_the_blobs_past_the_cut() -> Result<()> {
    use std::sync::Arc;

    use rustic_backend::LocalBackend;
    use rustic_core::{
        ConfigOptions, Credentials, KeyOptions, Repository, RepositoryBackends, RepositoryOptions,
        repofile::MasterKey,
    };

    let repo_dir = tempdir()?;
    let be = LocalBackend::new(repo_dir.path().to_str().expect("utf-8"), None)?;
    let backends = RepositoryBackends::new(Arc::new(be), None);
    let options = RepositoryOptions::default().no_cache(true);
    let repo = Repository::new(&options, &backends)?.init(
        &Credentials::Masterkey(MasterKey::new()),
        &KeyOptions::default(),
        &ConfigOptions::default(),
    )?;
    let source = tempdir()?;
    let s = source.path();
    let names = ["f1", "f2", "f3", "f4"];
    let contents: Vec<_> = [11, 13, 15, 17].map(|seed| noise(200_000, seed)).to_vec();
    for (name, data) in names.iter().zip(&contents) {
        fs::write(s.join(name), data)?;
    }
    let repo = backed_up(repo, s)?;

    // Each file is one blob, all four in one pack: cut it right after the
    // first of them.
    let mut at = Vec::new();
    for name in names {
        let node = repo.node_from_snapshot_path(&format!("latest:test/{name}"), |_| true)?;
        let content = node.content.expect("a file has contents");
        assert_eq!(content.len(), 1, "{name} is one blob");
        let ie = repo.get_index_entry(&content[0])?;
        at.push((ie.location.offset, ie.location.length, ie.pack, name));
    }
    at.sort();
    assert!(at.iter().all(|x| x.2 == at[0].2), "one pack");
    let (offset, length, pack, first) = at[0];
    let hex = pack.to_hex();
    let file = repo_dir.path().join("data").join(&hex[..2]).join(&*hex);
    fs::OpenOptions::new()
        .write(true)
        .open(&file)?
        .set_len(u64::from(offset + length))?;

    let target = tempdir()?;
    let t = target.path().join("test");
    let err = restore_to(&repo, target.path(), RestoreOptions::default())
        .expect_err("three files not restored");
    assert!(err.to_string().contains("`3` files"), "{err} {at:?}");
    for (name, data) in names.iter().zip(&contents) {
        let restored = fs::read(t.join(name)).ok();
        assert_eq!(
            restored.as_ref() == Some(data),
            *name == first,
            "{name} restored, the first in the pack {first} only"
        );
    }
    Ok(())
}
