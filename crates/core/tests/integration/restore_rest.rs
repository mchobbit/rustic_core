//! BackOtter: a restore over REST from a repository whose packs can't all be
//! read whole: the files that were to get what is missing are reported, and
//! everything else is restored.

use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

use anyhow::Result;
use tempfile::{TempDir, tempdir};
use walkdir::WalkDir;

use rustic_backend::{LocalBackend, RestBackend};
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, IndexedFull, KeyOptions,
    LocalDestination, LsOptions, PathList, Repository, RepositoryBackends, RepositoryOptions,
    RestoreOptions, WriteBackend,
    repofile::{MasterKey, PackId, SnapshotFile},
};

/// `len` bytes no other call with another `seed` repeats (an LCG).
fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            x.to_le_bytes()[4]
        })
        .collect()
}

/// Answers a request for a list of the files of the repository in `repo`, or
/// for one of them, as a REST server does: a range with the bytes of it that
/// the file has (RFC 9110 14.1.2), or with 416 if it has none.
fn answer(repo: &Path, stream: TcpStream) -> Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    _ = stream.read_line(&mut line)?;
    let head = line.starts_with("HEAD ");
    let path = line.split(' ').nth(1).unwrap_or_default();
    let path = path.trim_start_matches('/').to_string();
    let body = if path.ends_with('/') {
        let mut list = Vec::new();
        for entry in WalkDir::new(repo.join(path)) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let (name, size) = (entry.file_name().display(), entry.metadata()?.len());
                list.push(format!(r#"{{"name":"{name}","size":{size}}}"#));
            }
        }
        format!("[{}]", list.join(",")).into_bytes()
    } else if let Some(id) = path.strip_prefix("data/") {
        fs::read(repo.join("data").join(&id[..2]).join(id))?
    } else {
        fs::read(repo.join(path))?
    };
    let mut status = "200 OK";
    let mut range = 0..body.len();
    loop {
        line.clear();
        if stream.read_line(&mut line)? <= 2 {
            break;
        }
        if let Some(asked) = line.to_lowercase().trim().strip_prefix("range: bytes=") {
            let (first, last) = asked.split_once('-').expect("a range of bytes");
            range = first.parse()?..(last.parse::<usize>()? + 1).min(body.len());
            status = "206 Partial Content";
        }
    }
    if range.start > body.len() || status.starts_with("206") && range.is_empty() {
        (status, range) = ("416 Range Not Satisfiable", 0..0);
    }
    let stream = stream.get_mut();
    let length = range.len();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    )?;
    if !head {
        stream.write_all(&body[range])?;
    }
    Ok(())
}

/// A repository in a directory of its own, with a snapshot of `source`.
struct Repo {
    dir: TempDir,
    key: MasterKey,
}

impl Repo {
    fn of(source: &Path) -> Result<Self> {
        let repo = Self {
            dir: tempdir()?,
            key: MasterKey::new(),
        };
        let be = LocalBackend::new(repo.dir.path().to_str().expect("utf-8"), None)?;
        let opened = Repository::new(&options(), &RepositoryBackends::new(Arc::new(be), None))?
            .init(
                &repo.credentials(),
                &KeyOptions::default(),
                &ConfigOptions::default(),
            )?
            .to_indexed_ids()?;
        let opts = BackupOptions::default().as_path(PathBuf::from("test"));
        let paths = PathList::from_iter(Some(source.to_path_buf()));
        _ = opened.backup(&opts, &paths, SnapshotFile::default())?;
        Ok(repo)
    }

    fn credentials(&self) -> Credentials {
        Credentials::Masterkey(self.key.clone())
    }

    /// Opens it through `be`.
    fn open(&self, be: impl WriteBackend) -> Result<Repository<impl IndexedFull>> {
        let backends = RepositoryBackends::new(Arc::new(be), None);
        let repo = Repository::new(&options(), &backends)?.open(&self.credentials())?;
        Ok(repo.to_indexed()?)
    }

    /// Opens it through a REST server on this machine, whose failed requests
    /// aren't made again.
    fn open_rest(&self) -> Result<Repository<impl IndexedFull>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/", listener.local_addr()?);
        let dir = self.dir.path().to_path_buf();
        _ = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let dir = dir.clone();
                _ = thread::spawn(move || answer(&dir, stream));
            }
        });
        let retry = [("retry".to_string(), "off".to_string())];
        self.open(RestBackend::new(url, retry.into())?)
    }

    fn pack_path(&self, pack: &PackId) -> PathBuf {
        let hex = pack.to_hex();
        self.dir.path().join("data").join(&hex[..2]).join(&*hex)
    }
}

fn options() -> RepositoryOptions {
    RepositoryOptions::default().no_cache(true)
}

/// Where the contents of the snapshot's files `names`, a blob each, are: the
/// pack, the offset, the length and the name, in the packs' order.
fn blobs(
    repo: &Repository<impl IndexedFull>,
    names: &[String],
) -> Result<Vec<(PackId, u32, u32, String)>> {
    let mut blobs = Vec::new();
    for name in names {
        let node = repo.node_from_snapshot_path(&format!("latest:test/{name}"), |_| true)?;
        let content = node.content.expect("a file has contents");
        assert_eq!(content.len(), 1, "{name} is one blob");
        let ie = repo.get_index_entry(&content[0])?;
        blobs.push((
            ie.pack,
            ie.location.offset,
            ie.location.length,
            name.clone(),
        ));
    }
    blobs.sort();
    Ok(blobs)
}

/// Restores the repository's latest snapshot into `dir`.
fn restore(repo: &Repository<impl IndexedFull>, dir: &Path) -> Result<()> {
    let opts = RestoreOptions::default();
    let node = repo.node_from_snapshot_path("latest", |_| true)?;
    let ls = repo.ls(&node, &LsOptions::default())?;
    let dest = LocalDestination::new(dir.to_str().expect("utf-8"), true, !node.is_dir())?;
    let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
    _ = repo.restore(plan, &opts, ls, &dest)?;
    Ok(())
}

/// A tree of `files` files of `len` bytes or so, with a mode of their own
/// each, and a symlink to the first; their names.
fn tree(dir: &Path, files: u64, len: usize) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for i in 0..files {
        let name = format!("f{i:03}");
        let len = len + usize::try_from(i)?;
        fs::write(dir.join(&name), bytes(i, len))?;
        let mode = [0o600, 0o640, 0o751, 0o444][names.len() % 4];
        fs::set_permissions(dir.join(&name), fs::Permissions::from_mode(mode))?;
        names.push(name);
    }
    symlink("f000", dir.join("link"))?;
    Ok(names)
}

/// Checks `restored` against `source`: all of the files `names` but those
/// `lost` have their contents, mode and time; the symlink is there.
fn check(source: &Path, restored: &Path, names: &[String], lost: &BTreeSet<String>) -> Result<()> {
    let bad: BTreeSet<_> = names
        .iter()
        .filter(|name| fs::read(restored.join(name)).ok() != fs::read(source.join(name)).ok())
        .cloned()
        .collect();
    assert_eq!(bad, *lost, "the files without their contents");
    for name in names.iter().filter(|name| !lost.contains(*name)) {
        let [want, got] = [source, restored].map(|dir| fs::metadata(dir.join(name)));
        let (want, got) = (want?, got?);
        assert_eq!(got.permissions(), want.permissions(), "{name}");
        assert_eq!(got.modified()?, want.modified()?, "{name}");
    }
    assert_eq!(fs::read_link(restored.join("link"))?, Path::new("f000"));
    Ok(())
}

/// A repository with one pack, of 12 files of a blob each, and that pack cut
/// in the middle of the sixth file's blob: the tree backed up, the files'
/// names, the repository, and the files that lost their contents.
fn cut_short() -> Result<(TempDir, Vec<String>, Repo, BTreeSet<String>)> {
    let source = tempdir()?;
    let names = tree(source.path(), 12, 20_000)?;
    let repo = Repo::of(source.path())?;
    let blobs = blobs(&repo.open_rest()?, &names)?;
    assert!(blobs.iter().all(|blob| blob.0 == blobs[0].0), "one pack");
    let (pack, offset, length, _) = &blobs[5];
    let file = repo.pack_path(pack);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    let file = fs::OpenOptions::new().write(true).open(file)?;
    file.set_len(u64::from(offset + length / 2))?;
    let lost = blobs[5..].iter().map(|blob| blob.3.clone()).collect();
    Ok((source, names, repo, lost))
}

/// A pack file shorter than the index says: the server answers a range past
/// its end with what there is, which was taken for all of it and read past
/// its end: a panic, before any owner, mode, time or link was set.
#[test]
fn restore_of_a_pack_cut_short() -> Result<()> {
    let (source, names, repo, lost) = cut_short()?;
    let target = tempdir()?;
    let err = restore(&repo.open_rest()?, target.path()).expect_err("seven files not restored");
    assert!(err.to_string().contains("`7` files"), "{err}");
    check(source.path(), &target.path().join("test"), &names, &lost)
}

/// `check --read-data` reports such a pack, where it panicked as well, and
/// `dump` gives the files that are there and fails for the others.
#[test]
fn check_and_dump_of_a_pack_cut_short() -> Result<()> {
    let (source, names, repo, lost) = cut_short()?;
    let repo = repo.open_rest()?;
    let checked = repo.check(CheckOptions::default().read_data(true))?;
    assert!(checked.is_ok().is_err());
    for name in &names {
        let node = repo.node_from_snapshot_path(&format!("latest:test/{name}"), |_| true)?;
        let mut data = Vec::new();
        let dumped = repo.dump(&node, &mut data);
        assert_eq!(dumped.is_err(), lost.contains(name), "{name}: {dumped:?}");
        if dumped.is_ok() {
            assert_eq!(data, fs::read(source.path().join(name))?, "{name}");
        }
    }
    Ok(())
}
