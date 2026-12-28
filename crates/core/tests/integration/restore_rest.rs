//! BackOtter: a restore over REST from a repository whose packs can't all be
//! read whole: the files that were to get what is missing are reported, and
//! everything else is restored. And what `check`, `dump` and `repair index`
//! make of a pack cut short.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    ops::Range,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use bytesize::ByteSize;
use tempfile::{TempDir, tempdir};
use walkdir::WalkDir;

use rustic_backend::{LocalBackend, OpenDALBackend, RestBackend};
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, Id, IndexedFull, KeyOptions,
    LocalDestination, LsOptions, PathList, RepairIndexOptions, Repository, RepositoryBackends,
    RepositoryOptions, RestoreOptions, WriteBackend,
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

/// What is wrong with a server.
#[derive(Default)]
struct Faults {
    /// The bytes of its packs that it can't read (bad sectors): an answer
    /// breaks off before the first of them.
    bad: BTreeMap<PackId, Range<usize>>,
    /// The first answer for (a part of) each pack has half of the bytes, and
    /// nothing that says so: the packs that had theirs.
    half: Option<Mutex<BTreeSet<PackId>>>,
    /// It goes away, and answers nothing for that long, when it is asked for
    /// (a part of) a pack for the nth time.
    away: Option<(u32, Duration)>,
    /// How often it was, and when it went away.
    asked: AtomicU32,
    since: OnceLock<Instant>,
    /// Is told the bytes of which pack it is asked for before it answers.
    #[allow(clippy::type_complexity)]
    watch: Option<Box<dyn Fn(PackId, &Range<usize>) + Send + Sync>>,
}

impl Faults {
    /// Whether a request, for (a part of) a pack or for anything else, is
    /// answered.
    fn answers(&self, pack: bool) -> bool {
        let Some((nth, time)) = self.away else {
            return true;
        };
        if pack && self.asked.fetch_add(1, Ordering::SeqCst) + 1 == nth {
            self.since.set(Instant::now()).expect("it goes away once");
        }
        self.since.get().is_none_or(|since| since.elapsed() > time)
    }
}

/// Answers a request for a list of the files of the repository in `repo`, or
/// for one of them, as a REST server does: a range with the bytes of it that
/// the file has (RFC 9110 14.1.2), or with 416 if it has none.
fn answer(repo: &Path, faults: &Faults, stream: TcpStream) -> Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    _ = stream.read_line(&mut line)?;
    let head = line.starts_with("HEAD ");
    let path = line.split(' ').nth(1).unwrap_or_default();
    let path = path.trim_start_matches('/').to_string();
    let pack = path.strip_prefix("data/");
    let pack = pack.and_then(|id| Some(PackId::from(id.parse::<Id>().ok()?)));
    if !faults.answers(pack.is_some()) {
        return Ok(());
    }
    let body = if path.ends_with('/') {
        let mut list = Vec::new();
        for entry in WalkDir::new(repo.join(path)) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let (name, size) = (entry.file_name().to_string_lossy(), entry.metadata()?.len());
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
    if let (Some(pack), Some(watch)) = (pack, &faults.watch) {
        watch(pack, &range);
    }
    if range.start > body.len() || status.starts_with("206") && range.is_empty() {
        (status, range) = ("416 Range Not Satisfiable", 0..0);
    }
    if pack
        .zip(faults.half.as_ref())
        .is_some_and(|(pack, half)| half.lock().expect("no panic").insert(pack))
    {
        range.end = range.start + range.len() / 2;
    }
    let stream = stream.get_mut();
    let length = range.len();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    )?;
    if !head {
        // As far as the bad sector, if there is one.
        let bad = pack.and_then(|pack| faults.bad.get(&pack));
        let bad = bad.filter(|bad| bad.start < range.end && bad.end > range.start);
        let end = bad.map_or(range.end, |bad| bad.start.max(range.start));
        stream.write_all(&body[range.start..end])?;
    }
    Ok(())
}

/// A repository in a directory of its own, with a snapshot of `source`.
struct Repo {
    dir: TempDir,
    key: MasterKey,
}

impl Repo {
    /// Its packs are of 32 MiB or so, or of `pack_size`.
    fn of(source: &Path, pack_size: Option<u64>) -> Result<Self> {
        let repo = Self {
            dir: tempdir()?,
            key: MasterKey::new(),
        };
        let be = LocalBackend::new(repo.dir.path().to_str().expect("utf-8"), None)?;
        let opened = Repository::new(
            &repo.options(),
            &RepositoryBackends::new(Arc::new(be), None),
        )?
        .init(
            &repo.credentials(),
            &KeyOptions::default(),
            &ConfigOptions::default().set_datapack_size(pack_size.map(ByteSize)),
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

    /// With a cache, which has the trees since the backup.
    fn options(&self) -> RepositoryOptions {
        RepositoryOptions::default().cache_dir(self.dir.path().join("cache"))
    }

    /// Opens it through `be`.
    fn open(&self, be: impl WriteBackend) -> Result<Repository<impl IndexedFull>> {
        let backends = RepositoryBackends::new(Arc::new(be), None);
        let repo = Repository::new(&self.options(), &backends)?.open(&self.credentials())?;
        Ok(repo.to_indexed()?)
    }

    /// Opens it through a REST server on this machine with these `faults`,
    /// whose failed requests the backend doesn't make again.
    fn open_rest(&self, faults: Arc<Faults>) -> Result<Repository<impl IndexedFull>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/", listener.local_addr()?);
        let dir = self.dir.path().to_path_buf();
        _ = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (dir, faults) = (dir.clone(), Arc::clone(&faults));
                _ = thread::spawn(move || answer(&dir, &faults, stream));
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
    let repo = Repo::of(source.path(), None)?;
    let blobs = blobs(&repo.open_rest(Arc::default())?, &names)?;
    assert!(blobs.iter().all(|blob| blob.0 == blobs[0].0), "one pack");
    let (pack, offset, length, _) = &blobs[5];
    cut(&repo.pack_path(pack), (offset + length / 2).into())?;
    let lost = blobs[5..].iter().map(|blob| blob.3.clone()).collect();
    Ok((source, names, repo, lost))
}

/// Cuts the file `path`, a pack, to `len` bytes.
fn cut(path: &Path, len: u64) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_len(len)?;
    Ok(())
}

/// A pack file shorter than the index says: the server answers a range past
/// its end with what there is, which was taken for all of it and read past
/// its end: a panic, before any owner, mode, time or link was set.
#[test]
fn restore_of_a_pack_cut_short() -> Result<()> {
    let (source, names, repo, lost) = cut_short()?;
    let target = tempdir()?;
    let err = restore(&repo.open_rest(Arc::default())?, target.path())
        .expect_err("seven files not restored");
    assert!(err.to_string().contains("`7` files"), "{err}");
    check(source.path(), &target.path().join("test"), &names, &lost)
}

/// `check --read-data` reports such a pack, where it panicked as well, and no
/// other, and `dump` gives the files that are there and fails for the others.
#[test]
fn check_and_dump_of_a_pack_cut_short() -> Result<()> {
    let (source, names, repo, lost) = cut_short()?;
    let repo = repo.open_rest(Arc::default())?;
    let pack = format!("pack {} ", blobs(&repo, &names)?[0].0);
    let checked = repo.check(CheckOptions::default().read_data(true))?;
    let errors: Vec<_> = checked.0.iter().map(|(_, err)| err.to_string()).collect();
    assert!(errors.iter().all(|err| err.contains(&pack)), "{errors:?}");
    let unread = errors.iter().filter(|err| err.contains("reading pack"));
    assert_ne!(unread.count(), 0, "{errors:?}");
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

/// `repair index` with a pack cut to less than its header: it leaves the
/// index, as it did with the local backend. The place to read from came out
/// before the pack's start and wrapped around, and with a backend that gives
/// what there is of a part, nothing here, that was a panic.
#[test]
fn repair_index_with_a_pack_shorter_than_its_header() -> Result<()> {
    let opts = RepairIndexOptions::default();
    for len in [0, 3, 100] {
        for local in [false, true] {
            let (_source, names, repo, _) = cut_short()?;
            let dir = repo.dir.path().to_str().expect("utf-8");
            let opened = repo.open_rest(Arc::default())?;
            let node = opened.node_from_snapshot_path("latest:test/f000", |_| true)?;
            let blob = node.content.expect("a file has contents")[0];
            cut(&repo.pack_path(&blobs(&opened, &names)?[0].0), len)?;
            // The server takes no writes.
            opened.repair_index(&opts, true)?;
            assert!(opened.get_index_entry(&blob).is_ok());
            if local {
                repo.open(LocalBackend::new(dir, None)?)?
                    .repair_index(&opts, false)?;
            } else {
                let root = [("root".to_string(), dir.to_string())];
                repo.open(OpenDALBackend::new("fs", root.into())?)?
                    .repair_index(&opts, false)?;
            }
            // The trees' pack is still in it.
            let repaired = repo.open_rest(Arc::default())?;
            _ = repaired.node_from_snapshot_path("latest:test/f000", |_| true)?;
            assert!(repaired.get_index_entry(&blob).is_err(), "{len} bytes");
        }
    }
    Ok(())
}

/// A repository with 12 files of a blob each, most of them in a pack of their
/// own, and faults of its server: the first answer for each pack has only half
/// of the bytes, and nothing that says so (one that ends with the connection,
/// of a proxy that gave up).
fn answers_that_break_off() -> Result<(TempDir, Vec<String>, Repo, Arc<Faults>)> {
    let source = tempdir()?;
    let names = tree(source.path(), 12, 20_000)?;
    let repo = Repo::of(source.path(), Some(10_000))?;
    let faults = Faults {
        half: Some(Mutex::default()),
        ..Default::default()
    };
    Ok((source, names, repo, Arc::new(faults)))
}

/// Such a read is made again, also that of a part that is one blob, or of the
/// trees when they aren't in the cache, and nothing is lost.
#[test]
fn restore_from_answers_that_broke_off() -> Result<()> {
    for cached in [true, false] {
        let (source, names, repo, faults) = answers_that_break_off()?;
        if !cached {
            fs::remove_dir_all(repo.dir.path().join("cache"))?;
        }
        let target = tempdir()?;
        restore(&repo.open_rest(faults)?, target.path())?;
        let lost = BTreeSet::new();
        check(source.path(), &target.path().join("test"), &names, &lost)?;
    }
    Ok(())
}

/// `check --read-data` finds nothing wrong with the packs then.
#[test]
fn check_of_answers_that_broke_off() -> Result<()> {
    let (_source, _, repo, faults) = answers_that_break_off()?;
    let repo = repo.open_rest(faults)?;
    let opts = CheckOptions::default().read_data(true).trust_cache(true);
    let checked = repo.check(opts)?;
    let errors: Vec<_> = checked.0.iter().map(|(_, err)| err.to_string()).collect();
    assert!(checked.is_ok().is_ok(), "{errors:?}");
    Ok(())
}

/// A repository of 400 small files, a blob each, in packs of 40 kB or so: the
/// tree backed up, the files' names, the repository, and their blobs.
#[allow(clippy::type_complexity)]
fn many_packs() -> Result<(TempDir, Vec<String>, Repo, Vec<(PackId, u32, u32, String)>)> {
    let source = tempdir()?;
    let names = tree(source.path(), 400, 900)?;
    let repo = Repo::of(source.path(), Some(40_000))?;
    let blobs = blobs(&repo.open_rest(Arc::default())?, &names)?;
    Ok((source, names, repo, blobs))
}

/// Packs with a bad sector each, all of them read at the same time, as when a
/// restore that failed is run again and they are all that is left to read:
/// each loses the files on its bad sector, and no other.
#[test]
fn restore_of_packs_with_a_bad_sector_each() -> Result<()> {
    const SECTOR: usize = 4096;
    let (source, names, repo, blobs) = many_packs()?;
    let packs: BTreeSet<_> = blobs.iter().map(|blob| blob.0).collect();
    assert!(packs.len() > 8, "{} packs", packs.len());
    // In another place in each: at its start, in it, and at its end.
    let bad: BTreeMap<_, _> = (0..)
        .zip(packs)
        .map(|(n, pack)| (pack, n % 10 * SECTOR..(n % 10 + 1) * SECTOR))
        .collect();
    let mut lost = BTreeSet::new();
    for (pack, offset, length, name) in &blobs {
        let (start, bad) = (*offset as usize, &bad[pack]);
        if start < bad.end && start + *length as usize > bad.start {
            _ = lost.insert(name.clone());
        }
    }
    assert!(lost.len() > 2 * bad.len(), "{} files on them", lost.len());

    let faults = Faults {
        bad,
        ..Default::default()
    };
    let target = tempdir()?;
    let err = restore(&repo.open_rest(Arc::new(faults))?, target.path());
    let err = err.expect_err("files not restored");
    let text = format!("`{}` files", lost.len());
    assert!(err.to_string().contains(&text), "{text}: {err}");
    check(source.path(), &target.path().join("test"), &names, &lost)
}

/// A server that restarts during the restore, and is away for longer than a
/// read that failed was tried again for: nothing is lost.
#[test]
fn restore_while_the_server_restarts() -> Result<()> {
    let (source, names, repo, _) = many_packs()?;
    let faults = Faults {
        away: Some((3, Duration::from_secs(5))),
        ..Default::default()
    };
    let target = tempdir()?;
    restore(&repo.open_rest(Arc::new(faults))?, target.path())?;
    let lost = BTreeSet::new();
    check(source.path(), &target.path().join("test"), &names, &lost)
}

/// The errors logged since a test asked for them, those of the others too.
static ERRORS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Errors;

impl log::Log for Errors {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let error = record.args().to_string();
        ERRORS.lock().expect("no panic").push(error);
    }

    fn flush(&self) {}
}

/// Blobs read one by one, each of which may take half a minute to fail: what
/// was read is in its file, and what wasn't is reported, before the pack's
/// next one is asked for, though all of the restore's threads are busy with
/// such packs. It all came at the end, after hours, and a restore that was
/// stopped before had read it for nothing.
#[test]
fn restore_writes_each_blob_as_it_is_read() -> Result<()> {
    log::set_logger(&Errors).expect("no other test sets one");
    log::set_max_level(log::LevelFilter::Error);
    let source = tempdir()?;
    let names = tree(source.path(), 500, 900)?;
    let repo = Repo::of(source.path(), Some(5_000))?;
    let blobs = blobs(&repo.open_rest(Arc::default())?, &names)?;
    // Of each pack only the first two blobs and the last two can be read.
    let (mut bad, mut lost, mut alone) = (BTreeMap::new(), BTreeSet::new(), 0);
    for pack in blobs.chunk_by(|a, b| a.0 == b.0) {
        if let [_, _, first, .., last, _, _] = pack {
            _ = bad.insert(first.0, first.1 as usize..last.1 as usize + 1);
            let dead = &pack[2..pack.len() - 2];
            lost.extend(dead.iter().map(|blob| blob.3.clone()));
            alone += pack.len();
        }
    }
    assert!(bad.len() > 20, "{} packs", bad.len());

    let target = tempdir()?;
    let (from, to) = (source.path().to_path_buf(), target.path().join("test"));
    let is_done = {
        let lost = lost.clone();
        move |pack: PackId, name: &String| {
            if !lost.contains(name) {
                return fs::read(to.join(name)).ok() == fs::read(from.join(name)).ok();
            }
            let error = format!("restore test/{name}: contents not restored: pack {pack} not read");
            let errors = ERRORS.lock().expect("no panic");
            errors.iter().any(|line| line.starts_with(&error))
        }
    };
    // The files of each pack whose blobs were asked for alone, and those among
    // them that weren't done when the next one was.
    let asked = Arc::new(Mutex::new((BTreeMap::new(), BTreeSet::new())));
    let watch = {
        let asked = Arc::clone(&asked);
        move |pack: PackId, range: &Range<usize>| {
            let blob = blobs.iter().find(|blob| {
                blob.0 == pack && *range == (blob.1 as usize..(blob.1 + blob.2) as usize)
            });
            if let Some((.., name)) = blob {
                let (names, late) = &mut *asked.lock().expect("no panic");
                let names: &mut Vec<_> = names.entry(pack).or_default();
                // Not if it is the same one: a read that failed is made again
                // when the server, looked at, was slow, as if it had been away.
                if names.last() != Some(name) {
                    late.extend(names.iter().filter(|name| !is_done(pack, name)).cloned());
                    names.push(name.clone());
                }
            }
        }
    };
    let faults = Faults {
        bad,
        watch: Some(Box::new(watch)),
        ..Default::default()
    };
    let err = restore(&repo.open_rest(Arc::new(faults))?, target.path());
    let err = err.expect_err("files not restored").to_string();
    assert!(err.contains(&format!("`{}` files", lost.len())), "{err}");
    let (asked, late) = asked.lock().expect("no panic").clone();
    assert_eq!(asked.values().map(Vec::len).sum::<usize>(), alone);
    assert_eq!(late, BTreeSet::new(), "held back");
    check(source.path(), &target.path().join("test"), &names, &lost)
}
