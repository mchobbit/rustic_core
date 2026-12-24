//! BackOtter: the restore's writes of file contents, through one handle per
//! file, kept open while the file has writes under way or to come.
//!
//! Stock rustic opened, wrote and closed a file for each blob, and once
//! more to size it. On ext4 an inode's block preallocation is dropped when
//! its last writer closes it, so while writeback ran during a big parallel
//! restore, the parts of a file written out of order were allocated in
//! scattered places: the Kali guest's 14.5 MB vmlinuz came back in 5 extents
//! or more instead of 1. Past 4 extents ext4 takes a block for the extent
//! tree, and a file with a 512-byte hole at its end then looked fully
//! allocated to BackOtter's checks. BackOtter's restic keeps one handle per
//! file while it has users, and the idle ones in a bounded cache
//! (`internal/restorer/fileswriter.go`); so does this, and it closes a
//! file's handle once its last write is done.
//!
//! What was written may still fail when a handle is closed: NFS sends it to
//! the server then at the latest, and only then says that the server has no
//! room, or the user no quota, for it. A [`File`] that is dropped ignores
//! that, and the file came out in its full size, all zeros, as if restored.
//! So each handle is closed by [`FilesWriter::close`], which reports the
//! file. Nothing is synced for it, which would slow down a restore of many
//! small files.
//!
//! No inode gets contents of two files of the snapshot, whatever the plan
//! took their names for: each file opened is looked up by its device and
//! inode ([`Held`]) before anything in it changes ([`FilesWriter::claim`]).

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fmt::Display,
    fs::File,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use log::{debug, error};

use super::places::{Held, Volumes};
use crate::backend::{
    local_destination::{LocalDestination, LocalDestinationResult, close_file},
    osattrs::{self, Inode},
};

/// The buckets the files are spread over, by index: a file is sized
/// (created, allocated) or opened under its bucket's lock, which the writes
/// of other files rarely wait for, with a restore's 20 threads at most. As
/// in BackOtter's restic.
const BUCKETS: usize = 1024;

/// The idle handles a restore with `threads` threads keeps open: those of
/// files with writes still to come, typically in a pack of their own (a
/// file cut in two by a pack's end, a blob shared with other files). One
/// per thread, as up to as many packs are written at once, and 50 more, as
/// BackOtter's restic keeps (its writers plus 50). The handles in use, one
/// per thread at most, come on top: 2 × 20 + 50 = 90 descriptors at most,
/// well below the usual limit of 1024, which leaves the rest to the
/// backend. An idle handle evicted is closed; the file's next write opens
/// it again.
pub(super) const fn max_idle(threads: usize) -> usize {
    threads.saturating_add(50)
}

/// BackOtter: what the writer has to know of a file the plan has it write,
/// besides its path, size and writes.
#[derive(Debug, Clone, Copy)]
pub(super) struct PlannedFile {
    /// Whether it is restored sparse (`write_sparse`).
    pub(super) sparse: bool,
    /// Its [`Contents`](super::Contents).
    pub(super) contents: u64,
}

/// BackOtter: the files of a restore, written through a handle each while
/// they have writes under way, and kept open (up to [`max_idle`]) while
/// they have writes to come.
#[derive(Debug)]
pub(super) struct FilesWriter<'a> {
    dest: &'a LocalDestination,
    filenames: &'a [PathBuf],
    files: &'a [PlannedFile],
    /// The files, `file_idx % BUCKETS` in each, at `file_idx / BUCKETS`.
    buckets: Vec<Mutex<Bucket>>,
    /// The handles of files with no write under way and writes to come,
    /// the least recently used first; a file's handle is either here or in
    /// its bucket's `busy`, never both.
    idle: Mutex<VecDeque<(usize, Arc<File>)>>,
    max_idle: usize,
    /// [`close_file`]; another in the tests.
    close_file: fn(File) -> io::Result<()>,
    /// The files that couldn't be written, each reported once.
    failed: Mutex<BTreeSet<usize>>,
    /// Which contents each inode of the destination has or gets, as the plan
    /// found them.
    held: Held,
    /// What it is told by ([`Volumes::file_key`]).
    volumes: &'a Volumes,
    /// Which each one opened since gets ([`Self::claim`]).
    opened: Mutex<Held>,
    /// Those of `failed` whose place is another file's ([`Self::claim`]).
    left_out: Mutex<BTreeSet<usize>>,
    /// The files sized, each at its first write.
    sized: AtomicUsize,
    /// The handles opened again after they were evicted.
    reopened: AtomicUsize,
}

/// Files of a [`FilesWriter`], by their place in the bucket.
#[derive(Debug, Default)]
struct Bucket {
    /// The size each file gets at its first write; 0 once it is sized (a
    /// file of 0 bytes has no writes).
    sizes: Vec<u64>,
    /// The writes each file has under way or to come.
    left: Vec<usize>,
    /// The block each file restored sparse has its holes in
    /// ([`osattrs::hole_block_size`]), taken at its first handle, as it is
    /// the same for each blob; 0 until then.
    blocks: Vec<u64>,
    /// The files with writes under way, by index: the handle, and how many.
    busy: HashMap<usize, (Arc<File>, usize)>,
}

/// Locks `mutex`, poisoned or not: a panic in a write leaves the counts
/// as they are, and the restore's scope passes the panic on.
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What `mutex` holds, poisoned or not ([`lock`]).
fn unlocked<T>(mutex: Mutex<T>) -> T {
    mutex.into_inner().unwrap_or_else(PoisonError::into_inner)
}

impl<'a> FilesWriter<'a> {
    /// The files `filenames` of `dest`, with what else to know of each
    /// (`files`), their `sizes`, and the `writes` each gets: as many as the
    /// restore's blobs to write to it, each one call of [`Self::write`].
    /// `held` is which contents each inode there has or gets already, by
    /// what tells it on `volumes`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        dest: &'a LocalDestination,
        filenames: &'a [PathBuf],
        files: &'a [PlannedFile],
        sizes: &[u64],
        writes: Vec<usize>,
        held: Held,
        volumes: &'a Volumes,
        max_idle: usize,
    ) -> Self {
        let mut buckets: Vec<_> = std::iter::repeat_with(Bucket::default)
            .take(BUCKETS)
            .collect();
        for (file_idx, (size, left)) in sizes.iter().zip(writes).enumerate() {
            let bucket = &mut buckets[file_idx % BUCKETS];
            bucket.sizes.push(*size);
            bucket.left.push(left);
            bucket.blocks.push(0);
        }
        Self {
            dest,
            filenames,
            files,
            buckets: buckets.into_iter().map(Mutex::new).collect(),
            idle: Mutex::new(VecDeque::new()),
            max_idle,
            close_file,
            failed: Mutex::new(BTreeSet::new()),
            held,
            volumes,
            opened: Mutex::new(Held::new()),
            left_out: Mutex::new(BTreeSet::new()),
            sized: AtomicUsize::new(0),
            reopened: AtomicUsize::new(0),
        }
    }

    /// Reports that the contents of the file `file_idx` couldn't be
    /// restored, with `err`, the first time; its writes are skipped after.
    pub(super) fn fail(&self, file_idx: usize, err: &dyn Display) {
        if lock(&self.failed).insert(file_idx) {
            error!(
                "restore {}: contents not restored: {err}",
                self.filenames[file_idx].display()
            );
        }
    }

    /// Reports that the contents of the file `file_idx` couldn't be
    /// restored ([`Self::fail`]), and counts one of its writes done, not
    /// made: its data couldn't be had.
    pub(super) fn skip(&self, file_idx: usize, err: &dyn Display) {
        self.fail(file_idx, err);
        self.release(file_idx, None);
    }

    fn is_failed(&self, file_idx: usize) -> bool {
        lock(&self.failed).contains(&file_idx)
    }

    /// Whether `file`, opened at the path of the file `file_idx` (or made
    /// there: `new`), is that file's to write, by its inode: the one the plan
    /// found to have it does, if it isn't new, or else the first to ask, which
    /// need not be the one that made it. If not, another name of the snapshot,
    /// with other contents, leads there too, and has that place: this file
    /// isn't written, which is reported ([`Self::fail`]).
    fn claim(&self, file_idx: usize, file: &File, new: bool) -> bool {
        let Some(inode) = Inode::of(file) else {
            return true;
        };
        let key = self.volumes.file_key(&self.filenames[file_idx], &inode);
        let contents = self.files[file_idx].contents;
        let planned = self.held.get(&key).filter(|_| !new);
        let first = *planned.unwrap_or(&contents);
        if *lock(&self.opened).entry(key).or_insert(first) == contents {
            return true;
        }
        self.fail(
            file_idx,
            &"its place is another file's of the snapshot, with other contents",
        );
        _ = lock(&self.left_out).insert(file_idx);
        false
    }

    /// Whether the file `file_idx` has its place, for all that was found so
    /// far: not if that is another's ([`Self::claim`]).
    pub(super) fn has_place(&self, file_idx: usize) -> bool {
        !lock(&self.left_out).contains(&file_idx)
    }

    /// Opens the file `file_idx` for writing, to be sized at `size` if this
    /// is its first time ([`LocalDestination::set_length`]). `None` if its
    /// place is another's ([`Self::claim`]), which stays as it is.
    fn open_file(
        &self,
        file_idx: usize,
        size: Option<u64>,
    ) -> LocalDestinationResult<Option<File>> {
        let (file, new) = self.dest.open_for_write(&self.filenames[file_idx])?;
        if !self.claim(file_idx, &file, new) {
            return Ok(None);
        }
        if let Some(size) = size {
            LocalDestination::set_length(&file, size, self.files[file_idx].sparse)?;
        }
        Ok(Some(file))
    }

    /// Makes the file `file_idx`, which is empty, and so has no writes.
    pub(super) fn make_empty(&self, file_idx: usize) {
        if let Err(err) = self.open_file(file_idx, Some(0)) {
            self.fail(file_idx, &err);
        }
    }

    /// Writes `data`, a blob (all zeros if `zeros`), at `start` of the file
    /// `file_idx`, which is sized at its first write. In a file restored
    /// sparse the blob's all-zero parts of the file system's blocks stay
    /// holes, as BackOtter's restic leaves them, and an all-zero blob isn't
    /// written at all; any other file gets every byte, so that it is
    /// allocated. A file that fails is reported ([`Self::fail`]) and gets
    /// no write after. Each call is one of the file's writes done, written
    /// or not; its handle is closed after the last.
    pub(super) fn write(&self, file_idx: usize, start: u64, data: &[u8], zeros: bool) {
        let sparse = self.files[file_idx].sparse;
        let file = self.acquire(file_idx, !(sparse && zeros));
        if let Some((file, block)) = &file {
            let written = if !sparse {
                LocalDestination::write_at(file, start, data)
            } else if zeros {
                Ok(())
            } else {
                LocalDestination::write_sparse_at(file, start, data, *block)
            };
            if let Err(err) = written {
                self.fail(file_idx, &err);
            }
        }
        self.release(file_idx, file.map(|(file, _)| file));
    }

    /// The handle for a write to the file `file_idx`: the one in use, the
    /// idle one, or one opened, which at the file's first write sizes it
    /// ([`Self::open_file`]); with the block a file restored sparse has its
    /// holes in (0 for any other). `None` for a file that failed or was left
    /// out, and for a write that needs no handle (`needed` is false) to a
    /// file sized already.
    // The bucket's lock is held throughout, so that the file's other
    // writes wait until it is sized or opened, and use that handle.
    #[allow(clippy::significant_drop_tightening)]
    fn acquire(&self, file_idx: usize, needed: bool) -> Option<(Arc<File>, u64)> {
        let mut bucket = lock(&self.buckets[file_idx % BUCKETS]);
        if self.is_failed(file_idx) {
            return None;
        }
        if let Some((file, users)) = bucket.busy.get_mut(&file_idx) {
            if !needed {
                return None;
            }
            *users += 1;
            let file = Arc::clone(file);
            return Some((file, bucket.blocks[file_idx / BUCKETS]));
        }
        let size = std::mem::take(&mut bucket.sizes[file_idx / BUCKETS]);
        let file = if size == 0 && !needed {
            return None;
        } else if size == 0
            && let Some(file) = self.take_idle(file_idx)
        {
            file
        } else {
            // Its first time, or again, after its handle was evicted.
            let (size, opened) = if size > 0 {
                (Some(size), &self.sized)
            } else {
                (None, &self.reopened)
            };
            match self.open_file(file_idx, size) {
                Ok(file) => {
                    let file = file?;
                    _ = opened.fetch_add(1, Ordering::Relaxed);
                    Arc::new(file)
                }
                Err(err) => {
                    self.fail(file_idx, &err);
                    return None;
                }
            }
        };
        let block = &mut bucket.blocks[file_idx / BUCKETS];
        if *block == 0 && self.files[file_idx].sparse {
            *block = osattrs::hole_block_size(&file);
        }
        let block = *block;
        _ = bucket.busy.insert(file_idx, (Arc::clone(&file), 1));
        Some((file, block))
    }

    /// Counts one write of the file `file_idx` done, which had the handle
    /// `file` or none. The handle, once no write has it, is kept idle if
    /// the file has writes to come, and closed after its last; an idle
    /// handle evicted is closed. Handles are closed with no lock held.
    fn release(&self, file_idx: usize, file: Option<Arc<File>>) {
        let had = file.is_some();
        drop(file);
        let mut bucket = lock(&self.buckets[file_idx % BUCKETS]);
        let left = {
            let left = &mut bucket.left[file_idx / BUCKETS];
            debug_assert!(*left > 0, "more writes than counted");
            *left = left.saturating_sub(1);
            *left
        };
        let unused = if had {
            match bucket.busy.get_mut(&file_idx) {
                Some((_, users)) if *users > 1 => {
                    *users -= 1;
                    return;
                }
                _ => bucket.busy.remove(&file_idx).map(|(file, _)| file),
            }
        } else {
            None
        };
        // With writes left the file has none under way but those counted
        // here; with none left, no other has its handle.
        let close = match unused {
            Some(file) if left > 0 => self.park(file_idx, file),
            Some(file) => Some((file_idx, file)),
            None if left == 0 => self.take_idle(file_idx).map(|file| (file_idx, file)),
            None => None,
        };
        drop(bucket);
        if let Some((file_idx, file)) = close {
            self.close(file_idx, file);
        }
    }

    /// Closes the handle `file` of the file `file_idx`, which has no other
    /// user, and reports the file ([`Self::fail`]) if that fails: what was
    /// written to it isn't all there.
    fn close(&self, file_idx: usize, file: Arc<File>) {
        match Arc::into_inner(file).map_or(Ok(()), self.close_file) {
            Ok(()) => {}
            // The descriptor is gone all the same: closing it again might
            // close another file's.
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => self.fail(file_idx, &format!("closing the file failed: {err}")),
        }
    }

    /// Keeps the handle `file` of the file `file_idx` idle, and gives back
    /// the least recently used one, with its file, if there are too many.
    fn park(&self, file_idx: usize, file: Arc<File>) -> Option<(usize, Arc<File>)> {
        let mut idle = lock(&self.idle);
        idle.push_back((file_idx, file));
        if idle.len() > self.max_idle {
            idle.pop_front()
        } else {
            None
        }
    }

    /// The idle handle of the file `file_idx`, if there is one, taken out.
    fn take_idle(&self, file_idx: usize) -> Option<Arc<File>> {
        let mut idle = lock(&self.idle);
        let at = idle.iter().position(|(idx, _)| *idx == file_idx)?;
        idle.remove(at).map(|(_, file)| file)
    }

    /// The handles open, in use or idle.
    #[cfg(test)]
    fn open(&self) -> usize {
        self.buckets
            .iter()
            .map(|b| lock(b).busy.len())
            .sum::<usize>()
            + lock(&self.idle).len()
    }

    /// Closes the handles left (none, unless a pack wasn't read) and gives
    /// the files that couldn't be written, by index: the restore's error
    /// counts them, and its metadata pass leaves them without the
    /// snapshot's times; those of them whose place is another file's, which
    /// it leaves alone, also where [`Self::claim`] never asked, as a file
    /// whose data couldn't be had was never opened; and which contents each
    /// inode has now.
    pub(super) fn finish(self) -> (BTreeSet<usize>, BTreeSet<usize>, Held) {
        debug!(
            "restore: {} files sized, {} handles opened again after their eviction",
            self.sized.load(Ordering::Relaxed),
            self.reopened.load(Ordering::Relaxed)
        );
        let idle = std::mem::take(&mut *lock(&self.idle));
        for (file_idx, file) in idle {
            self.close(file_idx, file);
        }
        let mut held = self.held;
        held.extend(unlocked(self.opened));
        let (failed, mut left_out) = (unlocked(self.failed), unlocked(self.left_out));
        left_out.extend(failed.iter().copied().filter(|&file_idx| {
            let name = &self.filenames[file_idx];
            let there = self.dest.path(name).ok();
            let there = there.and_then(|path| Inode::at(&path));
            let there = there.and_then(|there| held.get(&self.volumes.file_key(name, &there)));
            there.is_some_and(|there| *there != self.files[file_idx].contents)
        }));
        (failed, left_out, held)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::Path,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::{super::test_log, *};
    use crate::backend::local_destination::is_zero;

    /// A blob: the file, where, what, and whether it is all zeros.
    type Blob = (usize, u64, Vec<u8>, bool);

    /// `len` bytes of noise, from `seed`.
    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect()
    }

    /// `items` in an order from `seed`.
    fn shuffle<T>(items: &mut [T], seed: u64) {
        let mut x = seed | 1;
        for i in (1..items.len()).rev() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            items.swap(i, usize::try_from(x % (i as u64 + 1)).unwrap());
        }
    }

    /// The blobs of `contents`, cut into pieces of `piece` bytes.
    fn blobs(contents: &[Vec<u8>], piece: usize) -> Vec<Blob> {
        let mut blobs = Vec::new();
        for (file_idx, data) in contents.iter().enumerate() {
            for (n, chunk) in data.chunks(piece).enumerate() {
                let start = (n * piece) as u64;
                blobs.push((file_idx, start, chunk.to_vec(), is_zero(chunk)));
            }
        }
        blobs
    }

    /// The writes each of `files` files gets from `blobs`.
    fn writes(files: usize, blobs: &[Blob]) -> Vec<usize> {
        let mut writes = vec![0; files];
        for (file_idx, ..) in blobs {
            writes[*file_idx] += 1;
        }
        writes
    }

    /// Writes `blobs` through `writer` on `threads` threads, each taking the
    /// next blob.
    fn write_all(writer: &FilesWriter<'_>, blobs: &[Blob], threads: usize) {
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..threads {
                _ = s.spawn(|| {
                    while let Some((file_idx, start, data, zeros)) =
                        blobs.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        writer.write(*file_idx, *start, data, *zeros);
                    }
                });
            }
        });
    }

    fn dest(dir: &Path) -> LocalDestination {
        LocalDestination::new(dir.to_str().unwrap(), false, false).unwrap()
    }

    fn names(files: usize) -> Vec<PathBuf> {
        (0..files)
            .map(|i| PathBuf::from(format!("d{}/f{i}", i % 3)))
            .collect()
    }

    /// Files `sparse` or not, each one of its own.
    fn planned(sparse: &[bool]) -> Vec<PlannedFile> {
        let files = sparse.iter().zip(1..);
        files
            .map(|(&sparse, n)| PlannedFile {
                sparse,
                contents: n,
            })
            .collect()
    }

    /// Files of sizes not a multiple of the blobs', the first two there
    /// already with other contents (one longer, one shorter).
    fn contents(dir: &Path, files: usize) -> Vec<Vec<u8>> {
        let contents: Vec<_> = (0..files)
            .map(|i| noise(i as u64 + 1, 20_000 * (i + 1) + 777))
            .collect();
        for (name, len) in names(2).iter().zip([1 << 20, 100]) {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![0xee; len]).unwrap();
        }
        contents
    }

    fn check(dir: &Path, contents: &[Vec<u8>]) {
        for (name, want) in names(contents.len()).iter().zip(contents) {
            let got = fs::read(dir.join(name)).unwrap();
            assert_eq!(got.len(), want.len(), "{}", name.display());
            assert!(got == *want, "{}: contents differ", name.display());
        }
    }

    /// Blobs of several files written in any order by many threads, with
    /// no idle handle kept (every one is evicted at once) or only one:
    /// the files come out exact, each sized once, and a file opened again
    /// keeps what was written before (it isn't emptied, nor resized).
    #[test]
    fn interleaved_writes_with_evictions() {
        const FILES: usize = 12;
        for (max_idle, threads) in [(0, 1), (0, 8), (1, 8), (3, 16)] {
            let dir = tempfile::tempdir().unwrap();
            let dest = dest(dir.path());
            let contents = contents(dir.path(), FILES);
            let mut blobs = blobs(&contents, 4096 + 13);
            shuffle(&mut blobs, max_idle as u64 * 31 + threads as u64);
            let names = names(FILES);
            let sizes: Vec<_> = contents.iter().map(|c| c.len() as u64).collect();
            let files = planned(&[false; FILES]);
            let volumes = Volumes::default();
            let writer = FilesWriter::new(
                &dest,
                &names,
                &files,
                &sizes,
                writes(FILES, &blobs),
                Held::new(),
                &volumes,
                max_idle,
            );
            write_all(&writer, &blobs, threads);
            assert_eq!(writer.open(), 0, "handles left open");
            assert_eq!(writer.sized.load(Ordering::Relaxed), FILES);
            let reopened = writer.reopened.load(Ordering::Relaxed);
            match (max_idle, threads) {
                // One write at a time, none kept: each after a file's first
                // opens it again.
                (0, 1) => assert_eq!(reopened, blobs.len() - FILES),
                // Some file has no write under way between two of its own.
                (0, _) => assert!(reopened > 0, "{threads} threads"),
                _ => eprintln!("max_idle {max_idle}, {threads} threads: {reopened} reopened"),
            }
            assert_eq!(writer.finish().0, BTreeSet::new());
            check(dir.path(), &contents);
        }
    }

    /// With room for every handle, each file is opened once, at its first
    /// write, which sizes it, and never again.
    #[test]
    fn each_file_opened_once() {
        const FILES: usize = 12;
        let dir = tempfile::tempdir().unwrap();
        let dest = dest(dir.path());
        let contents = contents(dir.path(), FILES);
        let mut blobs = blobs(&contents, 1000);
        shuffle(&mut blobs, 7);
        let names = names(FILES);
        let sizes: Vec<_> = contents.iter().map(|c| c.len() as u64).collect();
        let files = planned(&[false; FILES]);
        let volumes = Volumes::default();
        let writer = FilesWriter::new(
            &dest,
            &names,
            &files,
            &sizes,
            writes(FILES, &blobs),
            Held::new(),
            &volumes,
            max_idle(8),
        );
        write_all(&writer, &blobs, 8);
        assert_eq!(writer.sized.load(Ordering::Relaxed), FILES);
        assert_eq!(writer.reopened.load(Ordering::Relaxed), 0);
        assert_eq!(writer.open(), 0, "handles left open");
        assert_eq!(writer.finish().0, BTreeSet::new());
        check(dir.path(), &contents);
    }

    /// A file that can't be opened (a directory is in its place) fails
    /// once, its writes are skipped, and the others are written; no handle
    /// is left open.
    #[test]
    fn failed_file_skipped() {
        const FILES: usize = 4;
        let dir = tempfile::tempdir().unwrap();
        let dest = dest(dir.path());
        let contents: Vec<_> = (0..FILES).map(|i| noise(i as u64, 50_000)).collect();
        let names = names(FILES);
        fs::create_dir_all(dir.path().join(&names[2])).unwrap();
        let mut blobs = blobs(&contents, 3000);
        shuffle(&mut blobs, 3);
        let sizes: Vec<_> = contents.iter().map(|c| c.len() as u64).collect();
        let files = planned(&[false; FILES]);
        let volumes = Volumes::default();
        let writer = FilesWriter::new(
            &dest,
            &names,
            &files,
            &sizes,
            writes(FILES, &blobs),
            Held::new(),
            &volumes,
            1,
        );
        write_all(&writer, &blobs, 4);
        assert_eq!(writer.open(), 0, "handles left open");
        assert_eq!(writer.sized.load(Ordering::Relaxed), FILES - 1);
        // The one that failed, by index, for the metadata pass.
        assert_eq!(writer.finish().0, BTreeSet::from([2]));
        assert!(dir.path().join(&names[2]).is_dir());
        for i in [0, 1, 3] {
            assert_eq!(fs::read(dir.path().join(&names[i])).unwrap(), contents[i]);
        }
    }

    /// The sizes of the files whose handles [`close_full`] fails to close:
    /// for want of room, and as a signal came.
    const NO_ROOM: usize = 50_001;
    const INTERRUPTED: usize = 50_002;

    /// Closes `file` as NFS does on a server with no room for a file of
    /// [`NO_ROOM`] bytes.
    fn close_full(file: File) -> io::Result<()> {
        let size = file.metadata()?.len();
        close_file(file)?;
        match usize::try_from(size).unwrap() {
            NO_ROOM => Err(io::ErrorKind::StorageFull.into()),
            INTERRUPTED => Err(io::ErrorKind::Interrupted.into()),
            _ => Ok(()),
        }
    }

    /// A file that the server turns out to have no room for when a handle of
    /// it is closed is reported, whichever of them that is: the last, one
    /// evicted for another file's, or one never written to again. Nothing
    /// more is written to it, and the others are written.
    #[test]
    fn file_that_fails_when_closed_is_reported() {
        const FULL: usize = 1;
        test_log::capture();
        let dir = tempfile::tempdir().unwrap();
        let dest = dest(dir.path());
        let sizes = [30_000, NO_ROOM, INTERRUPTED, 40_000];
        let contents: Vec<_> = (0..)
            .zip(sizes)
            .map(|(i, size)| noise(i + 1, size))
            .collect();
        let mut names = names(sizes.len());
        names[FULL] = PathBuf::from("d1/no-room-when-closed");
        let sizes = sizes.map(|size| size as u64);
        let files = planned(&[false; 4]);
        let blobs = blobs(&contents, 10_000);
        let line = "restore d1/no-room-when-closed: contents not restored: \
                    closing the file failed: no storage space";
        let logged = || test_log::lines(line).len();
        let volumes = Volumes::default();
        let writer = |max_idle| {
            let left = writes(names.len(), &blobs);
            let held = Held::new();
            FilesWriter {
                close_file: close_full,
                ..FilesWriter::new(
                    &dest, &names, &files, &sizes, left, held, &volumes, max_idle,
                )
            }
        };

        // Its only handle, at its last write.
        let all = writer(max_idle(8));
        write_all(&all, &blobs, 8);
        assert_eq!(all.reopened.load(Ordering::Relaxed), 0);
        assert_eq!(all.finish().0, BTreeSet::from([FULL]));
        assert_eq!(logged(), 1);

        // One evicted when another file's is kept, with writes to come.
        let evicted = writer(1);
        let (of_it, others): (Vec<_>, Vec<_>) =
            blobs.iter().cloned().partition(|blob| blob.0 == FULL);
        write_all(&evicted, &of_it[..1], 1);
        assert!(!evicted.is_failed(FULL));
        write_all(&evicted, &others[..1], 1);
        assert!(evicted.is_failed(FULL));
        write_all(&evicted, &of_it[1..], 1);
        assert_eq!(evicted.reopened.load(Ordering::Relaxed), 0);
        write_all(&evicted, &others[1..], 1);
        assert_eq!(evicted.open(), 0, "handles left open");
        assert_eq!(evicted.finish().0, BTreeSet::from([FULL]));
        assert_eq!(logged(), 2);
        for i in [0, 2, 3] {
            assert_eq!(fs::read(dir.path().join(&names[i])).unwrap(), contents[i]);
        }

        // One left at the end, as a write that was counted never came.
        let left = writer(1);
        write_all(&left, &of_it[..1], 1);
        assert_eq!(left.open(), 1);
        assert_eq!(left.finish().0, BTreeSet::from([FULL]));
        assert_eq!(logged(), 3);
    }

    /// Stress: many files, sparse and full, written at once and in any order
    /// by 20 threads, with no idle handle kept or one or two (evicted and
    /// opened again all the time), over many rounds. A third are sparse with
    /// data in the first and the middle blob only, every other blob all
    /// zeros (a write each); a third, sparse too but for some, have blobs
    /// that share blocks of the file system; a third are noise. Every file
    /// comes out exact, but the one that lacks a blob ([`FilesWriter::skip`]),
    /// which alone failed; no handle is left open.
    #[test]
    fn sparse_and_full_files_under_evictions() {
        const KIB: usize = 1 << 10;
        const FILES: usize = 36;
        const ROUNDS: u64 = 25;
        const THREADS: usize = 20;
        // The file that lacks a blob: of noise.
        const LACKING: usize = 5;
        let ends = || {
            let mut data = vec![0; 2048 * KIB];
            data[..6].copy_from_slice(b"start\n");
            data[1024 * KIB..1024 * KIB + 7].copy_from_slice(b"middle\n");
            data
        };
        // Runs of data and zeros, none of whole blocks.
        let mixed = |seed: u64| {
            let mut data = noise(seed, 3 * KIB + 5);
            data.extend(vec![0; 70 * KIB + 3]);
            data.extend(noise(seed + 1, 9 * KIB + 1));
            data.extend(vec![0; 20 * KIB]);
            data.extend(noise(seed + 2, 1));
            data
        };
        let names = names(FILES);
        let sparse: Vec<_> = (0..FILES).map(|i| i % 3 < 2 && i < 30).collect();
        let files = planned(&sparse);
        for round in 0..ROUNDS {
            let dir = tempfile::tempdir().unwrap();
            let dest = dest(dir.path());
            let contents: Vec<_> = (0..FILES)
                .map(|i| {
                    let seed = i as u64 + round * 100 + 1;
                    match i % 3 {
                        0 => ends(),
                        1 => mixed(seed),
                        _ => noise(seed, 200 * KIB + 17),
                    }
                })
                .collect();
            let mut all: Vec<Blob> = Vec::new();
            for (file_idx, data) in contents.iter().enumerate() {
                let piece = if file_idx % 3 == 0 {
                    64 * KIB
                } else {
                    4 * KIB + 13 * (file_idx + 1)
                };
                for (n, chunk) in data.chunks(piece).enumerate() {
                    let start = (n * piece) as u64;
                    all.push((file_idx, start, chunk.to_vec(), is_zero(chunk)));
                }
            }
            shuffle(&mut all, round * 7919 + 1);
            // The sixth of its blobs to come.
            let lacks = (0..all.len()).filter(|&n| all[n].0 == LACKING).nth(5);
            let lacks = lacks.unwrap();
            let sizes: Vec<_> = contents.iter().map(|c| c.len() as u64).collect();
            let max_idle = usize::try_from(round % 3).unwrap();
            let volumes = Volumes::default();
            let writer = FilesWriter::new(
                &dest,
                &names,
                &files,
                &sizes,
                writes(FILES, &all),
                Held::new(),
                &volumes,
                max_idle,
            );
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    _ = s.spawn(|| {
                        loop {
                            let n = next.fetch_add(1, Ordering::Relaxed);
                            let Some((file_idx, start, data, zeros)) = all.get(n) else {
                                break;
                            };
                            if n == lacks {
                                writer.skip(*file_idx, &"lacks a blob");
                            } else {
                                writer.write(*file_idx, *start, data, *zeros);
                            }
                        }
                    });
                }
            });
            assert_eq!(writer.open(), 0, "round {round}: handles left open");
            let reopened = writer.reopened.load(Ordering::Relaxed);
            assert!(reopened > 0, "round {round}: no handle evicted");
            assert_eq!(
                writer.finish().0,
                BTreeSet::from([LACKING]),
                "round {round}"
            );
            for (i, (name, want)) in names.iter().zip(&contents).enumerate() {
                if i != LACKING {
                    let got = fs::read(dir.path().join(name)).unwrap();
                    assert_eq!(got.len(), want.len(), "{}", name.display());
                    assert!(got == *want, "round {round}: {} differs", name.display());
                }
            }
        }
    }

    /// No inode gets the contents of two files, whatever their paths: of two
    /// that lead to one inode (here hard links, made since the plan), the
    /// one opened first is written, whole, and the other fails once, is left
    /// out, and has none of its writes done, also where handles are evicted
    /// and files opened again. So does one whose inode the plan found to be
    /// another file's; one with the same contents is written.
    #[test]
    #[cfg(unix)]
    fn one_inode_gets_the_contents_of_one_file() {
        for (round, max_idle) in [0, 0, 1, 50].into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let dest = dest(dir.path());
            let mut contents = contents(dir.path(), 5);
            contents[3] = contents[2].clone();
            let names = names(5);
            let path = |i: usize| dir.path().join(&names[i]);
            // f0 and f1 are one file, f2 and f3 too, and f4 is the plan's.
            fs::create_dir_all(path(2).parent().unwrap()).unwrap();
            fs::write(path(2), "there").unwrap();
            fs::write(path(4), "another's").unwrap();
            fs::remove_file(path(1)).unwrap();
            fs::hard_link(path(0), path(1)).unwrap();
            fs::hard_link(path(2), path(3)).unwrap();

            let mut blobs = blobs(&contents, 3000);
            shuffle(&mut blobs, round as u64 + 1);
            let sizes: Vec<_> = contents.iter().map(|c| c.len() as u64).collect();
            let mut files = planned(&[false; 5]);
            files[3].contents = files[2].contents;
            let others = 99;
            let there = Inode::at(&path(4)).unwrap().key();
            let held = Held::from([(there, others)]);
            let left = writes(5, &blobs);
            let volumes = Volumes::default();
            let writer = FilesWriter::new(
                &dest, &names, &files, &sizes, left, held, &volumes, max_idle,
            );
            write_all(&writer, &blobs, 4);
            assert_eq!(writer.open(), 0, "handles left open");

            let (failed, left_out, held) = writer.finish();
            assert_eq!(failed, left_out);
            let last = *failed.first().unwrap();
            assert!(last < 2, "{failed:?}");
            assert_eq!(failed, BTreeSet::from([last, 4]));
            let first = 1 - last;
            for (name, want) in [(first, first), (last, first), (2, 2), (3, 2)] {
                let got = fs::read(path(name)).unwrap();
                assert!(got == contents[want], "{}", names[name].display());
            }
            assert_eq!(fs::read(path(4)).unwrap(), b"another's");
            let inode = Inode::at(&path(0)).unwrap().key();
            assert_eq!(held.get(&inode), Some(&files[first].contents));
            assert_eq!(held.get(&there), Some(&others));
        }
    }

    /// Of two names that lead to one place, where nothing was, the one whose
    /// open made the file there may claim it last: it is the other's then.
    /// What the plan found to have the inode number of a new file is gone.
    #[test]
    #[cfg(unix)]
    fn a_new_file_is_claimed_once() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dest(dir.path());
        let names = names(3);
        fs::create_dir(dir.path().join("d1")).unwrap();
        std::os::unix::fs::symlink("../d0/f0", dir.path().join(&names[1])).unwrap();
        let opened = [0, 1, 2].map(|i| dest.open_for_write(&names[i]).unwrap());
        assert_eq!(opened.each_ref().map(|(_, new)| *new), [true, false, true]);
        let files = planned(&[false; 3]);
        let third = Inode::of(&opened[2].0).unwrap().key();
        let held = Held::from([(third, files[0].contents)]);
        let volumes = Volumes::default();
        let writer = FilesWriter::new(
            &dest,
            &names,
            &files,
            &[1; 3],
            vec![1; 3],
            held,
            &volumes,
            1,
        );
        let claimed = [1, 0, 2].map(|i| writer.claim(i, &opened[i].0, opened[i].1));
        assert_eq!(claimed, [true, false, true]);
        assert_eq!(writer.finish().0, BTreeSet::from([0]));
    }

    /// The descriptors of this process open on a file under `dir`.
    #[cfg(target_os = "linux")]
    fn fds_under(dir: &Path) -> usize {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|fd| fs::read_link(fd.ok()?.path()).ok())
            .filter(|target| target.starts_with(dir))
            .count()
    }

    /// Once the files' last writes are done, none of them is open, before
    /// the writer is dropped; while they are written, no more are open than
    /// the writes under way and the idle handles kept.
    #[cfg(target_os = "linux")]
    #[test]
    fn no_handle_left_open() {
        const FILES: usize = 30;
        const THREADS: usize = 6;
        const MAX_IDLE: usize = 4;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let dest = dest(&root);
        let contents = contents(&root, FILES);
        let mut blobs = blobs(&contents, 2000);
        shuffle(&mut blobs, 11);
        let names = names(FILES);
        let sizes: Vec<_> = contents.iter().map(|c| c.len() as u64).collect();
        let files = planned(&[false; FILES]);
        let volumes = Volumes::default();
        let writer = FilesWriter::new(
            &dest,
            &names,
            &files,
            &sizes,
            writes(FILES, &blobs),
            Held::new(),
            &volumes,
            MAX_IDLE,
        );
        assert_eq!(fds_under(&root), 0);
        let most = AtomicUsize::new(0);
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                _ = s.spawn(|| {
                    while let Some((file_idx, start, data, zeros)) =
                        blobs.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        writer.write(*file_idx, *start, data, *zeros);
                        _ = most.fetch_max(fds_under(&root), Ordering::Relaxed);
                    }
                });
            }
        });
        // One handle per write under way (or one evicted, being closed) and
        // the idle ones; twice the threads, as the count isn't atomic: an
        // entry of /proc/self/fd may be closed, and its number reused, by
        // the time it is looked at.
        let most = most.into_inner();
        assert!(most <= 2 * THREADS + MAX_IDLE, "{most} open");
        assert_eq!(fds_under(&root), 0, "files left open");
        assert_eq!(writer.open(), 0);
        assert_eq!(writer.finish().0, BTreeSet::new());
        check(&root, &contents);
    }

    /// Files restored sparse through the writer keep their holes, with an
    /// all-zero blob as a file's first write (which sizes it) and as its
    /// last, and with evictions.
    #[cfg(target_os = "linux")]
    #[test]
    fn sparse_files_keep_holes() {
        use nix::unistd::{Whence, lseek};

        const MIB: usize = 1 << 20;
        let dir = tempfile::tempdir().unwrap();
        let dest = dest(dir.path());
        // Data, a hole of 4 MiB, data, a hole of 3 MiB to the end.
        let file = |seed| {
            let mut data = noise(seed, MIB);
            data.extend(vec![0; 4 * MIB]);
            data.extend(noise(seed + 1, MIB));
            data.extend(vec![0; 3 * MIB]);
            data
        };
        let contents = vec![file(1), file(3), file(5)];
        let names = names(contents.len());
        let sizes: Vec<_> = contents.iter().map(|c| c.len() as u64).collect();
        let files = planned(&vec![true; contents.len()]);
        let mut blobs = blobs(&contents, MIB / 2);
        // The first file's blobs from its end, alone (its first write is
        // all zeros), the others' shuffled, on threads.
        let mut rest = blobs.split_off(blobs.iter().position(|b| b.0 == 1).unwrap());
        blobs.reverse();
        shuffle(&mut rest, 5);
        let volumes = Volumes::default();
        let writer = FilesWriter::new(
            &dest,
            &names,
            &files,
            &sizes,
            writes(contents.len(), &[blobs.clone(), rest.clone()].concat()),
            Held::new(),
            &volumes,
            0,
        );
        write_all(&writer, &blobs, 1);
        write_all(&writer, &rest, 4);
        assert_eq!(writer.open(), 0, "handles left open");
        assert_eq!(writer.sized.load(Ordering::Relaxed), contents.len());
        assert_eq!(writer.finish().0, BTreeSet::new());
        check(dir.path(), &contents);
        for name in &names {
            let f = File::open(dir.path().join(name)).unwrap();
            let size = i64::try_from(f.metadata().unwrap().len()).unwrap();
            let mib = i64::try_from(MIB).unwrap();
            let hole = lseek(&f, 0, Whence::SeekHole).unwrap();
            if hole == size {
                eprintln!("no holes in {}", dir.path().display());
                return;
            }
            assert_eq!(hole, mib, "{}", name.display());
            assert_eq!(lseek(&f, mib, Whence::SeekData).unwrap(), 5 * mib);
            assert_eq!(lseek(&f, 5 * mib, Whence::SeekHole).unwrap(), 6 * mib);
            // No data after: ENXIO.
            assert!(lseek(&f, 6 * mib, Whence::SeekData).is_err());
        }
    }
}
