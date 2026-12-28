//! BackOtter: the restore's reads of packs ([`PackReads`]), and what follows
//! one that fails.
//!
//! One read gets many blobs, so a failed one is followed by a read of each
//! blob: a bad sector costs the files of the blobs on it, not those of all
//! the others the restore needs from the pack. When it is the backend that
//! went away, that only makes more reads that fail, each of which can take
//! half a minute (the REST backend's own retries): a restore that had failed
//! already went on for hours. How many reads fail in a row doesn't tell the
//! one from the other: when a restore that failed is run again, the damaged
//! packs are nearly all it still has to read, and they fail together. So the
//! restore looks, after each read that failed, whether the backend answers at
//! all. While it doesn't, nothing is read; after [`constants::READ_PATIENCE`]
//! it is given up on, once, with all that wasn't read yet.
//!
//! One that answers may have nothing more to give either (a server whose disk
//! has failed). When nothing was read for [`constants::READ_HOPE`], each part
//! left is tried once only. It is tried, though: many packs in a row may be
//! unreadable (those of a damaged directory), and the next ones not. Which of
//! its blobs is read then, or first of all those of a part, is left to chance:
//! the same restore, run again, tries others.

use std::{
    collections::BinaryHeap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use log::{error, info, warn};
use rand::{RngExt, rng};

use super::{constants, files_writer::lock};
use crate::{
    backend::{FileType, ReadBackend},
    blob::BlobLocation,
    error::{ErrorKind, RusticError, RusticResult},
    id::Id,
    repofile::packfile::PackId,
};

/// A blob as its pack has it, or why it couldn't be read.
pub(super) type BlobRead = Result<Bytes, Arc<str>>;

/// Why nothing is read from a backend that was given up on.
const GONE: &str = "the repository doesn't answer any more";

/// BackOtter: the reads of a restore's packs from the backend `be`.
#[derive(Debug)]
pub(super) struct PackReads<'a, B> {
    /// The repository's: it gives all the bytes asked for, or an error.
    be: &'a B,
    /// [`constants::PACK_READ_BACKOFF`], [`constants::READ_PATIENCE`] and
    /// [`constants::READ_HOPE`]; others in the tests.
    backoff: Duration,
    patience: Duration,
    hope: Duration,
    /// Which of so many blobs is read first, and may be the only one: any;
    /// the one at the start in the tests.
    any: fn(usize) -> usize,
    last_read: Mutex<LastRead>,
    /// Locked by the thread that looks whether the backend answers until it
    /// does, or is given up on: no read begins meanwhile.
    backend: Mutex<Backend>,
}

/// What was read last, and what failed since.
#[derive(Debug)]
struct LastRead {
    /// Where in which pack that was, if one was read.
    at: Option<(PackId, u32)>,
    /// When, or when the restore began.
    when: Instant,
    /// The parts of packs in a row that failed since.
    failed: u32,
    /// Whether it was said that there is no hope to read more.
    said: bool,
}

impl LastRead {
    fn now(at: Option<(PackId, u32)>) -> Self {
        Self {
            at,
            when: Instant::now(),
            failed: 0,
            said: false,
        }
    }
}

/// What is known of the backend.
#[derive(Clone, Copy, Debug, Default)]
struct Backend {
    /// How many times it was away.
    away: u32,
    /// Whether it was given up on.
    gone: bool,
}

impl<'a, B: ReadBackend> PackReads<'a, B> {
    pub(super) fn new(be: &'a B) -> Self {
        Self {
            be,
            backoff: constants::PACK_READ_BACKOFF,
            patience: constants::READ_PATIENCE,
            hope: constants::READ_HOPE,
            any: |blobs| rng().random_range(0..blobs),
            last_read: Mutex::new(LastRead::now(None)),
            backend: Mutex::new(Backend::default()),
        }
    }

    /// The `blobs` of `pack`, which lie in its `length` bytes at `offset`: all
    /// from one read, or if that fails, each from one of its own
    /// ([`one_by_one`]). However many of these fail, the others are read too:
    /// some blobs on a big bad place can be read, and nothing else shows
    /// which. They are left unread only when there is no hope to read
    /// anything ([`Self::has_hope`]).
    ///
    /// `done` gets each once, by its place in `blobs`, with whether it was
    /// read alone: then it gets it right after that read, before the next
    /// one, as those that fail can take hours.
    pub(super) fn blobs<T>(
        &self,
        pack: &PackId,
        offset: u32,
        length: u32,
        blobs: &[(BlobLocation, T)],
        mut done: impl FnMut(usize, BlobRead, bool),
    ) {
        let not_read = |err: &str| -> Arc<str> { format!("pack {pack} not read: {err}").into() };
        let any = (self.any)(blobs.len());
        let hope = self.has_hope(constants::PACK_READ_TRIES);
        // If there is none, a blob shows whether that has changed: all of the
        // part can't be read if that one can't.
        let first = if hope {
            Ok(Bytes::new())
        } else {
            self.read(pack, blobs[any].0.offset, blobs[any].0.length)
        };
        let err = match first.and_then(|_| self.part(pack, offset, length)) {
            Ok(data) => {
                for (i, (bl, _)) in blobs.iter().enumerate() {
                    let start = (bl.offset - offset) as usize;
                    done(i, Ok(data.slice(start..start + bl.length as usize)), false);
                }
                return;
            }
            Err(err) => err.display_log(),
        };
        let parts = {
            let mut last_read = lock(&self.last_read);
            last_read.failed += 1;
            if last_read.failed < constants::PACK_READ_TRIES {
                constants::HOPELESS_PARTS
            } else {
                constants::PACK_READ_TRIES
            }
        };
        let mut left = vec![true; blobs.len()];
        // One that is all of the part was read alone just now.
        if blobs.iter().any(|(bl, _)| bl.length < length)
            && !self.is_gone()
            && (hope || self.has_hope(parts))
        {
            warn!(
                "pack {pack} not read from {offset} ({length} bytes), each blob read alone: {err}"
            );
            _ = one_by_one(blobs.len(), any, |i| {
                let bl = &blobs[i].0;
                match self.read(pack, bl.offset, bl.length) {
                    Ok(data) => {
                        left[i] = false;
                        done(i, Ok(data), true);
                        Some(true)
                    }
                    Err(_) if self.is_gone() => None,
                    Err(err) => {
                        left[i] = false;
                        done(i, Err(not_read(&err.display_log())), true);
                        self.has_hope(parts).then_some(false)
                    }
                }
            });
        }
        let why = not_read(if self.is_gone() { GONE } else { &err });
        for i in (0..blobs.len()).filter(|&i| left[i]) {
            done(i, Err(Arc::clone(&why)), false);
        }
    }

    /// Whether to go on with the blobs of a part that failed: fewer than
    /// `parts` in a row did, or something was read in the last
    /// [`constants::READ_HOPE`]. The first two are given
    /// [`constants::HOPELESS_PARTS`], as they alone may be damaged; those
    /// that fail after them, [`constants::PACK_READ_TRIES`].
    fn has_hope(&self, parts: u32) -> bool {
        let mut last_read = lock(&self.last_read);
        let hope = last_read.failed < parts || last_read.when.elapsed() < self.hope;
        if !hope && !last_read.said {
            last_read.said = true;
            error!(
                "nothing was read for {}s, though the repository answers (its disk may have \
                 failed): each pack left is tried in one place only, picked at random (the same \
                 restore, run again, may get more)",
                self.hope.as_secs()
            );
        }
        drop(last_read);
        hope
    }

    /// `length` bytes of `pack` at `offset`, read up to
    /// [`constants::PACK_READ_TRIES`] times with a growing wait between, as
    /// what is wrong may pass (a disk that has to spin up, a server that has
    /// too much to do). Once if as many parts in a row failed, or if the pack
    /// is cut short: it won't get longer.
    fn part(&self, pack: &PackId, offset: u32, length: u32) -> RusticResult<Bytes> {
        let tries = if lock(&self.last_read).failed < constants::PACK_READ_TRIES {
            constants::PACK_READ_TRIES
        } else {
            1
        };
        let mut nth = 1;
        let mut wait = self.backoff;
        loop {
            match self.read(pack, offset, length) {
                Err(err) if nth < tries && !err.is_permanent() && !self.is_gone() => {
                    warn!(
                        "pack {pack} not read (try {nth} of {tries}), again in {}s: {}",
                        wait.as_secs(),
                        err.display_log()
                    );
                    thread::sleep(wait);
                    wait *= 2;
                    nth += 1;
                }
                read => return read,
            }
        }
    }

    /// `length` bytes of `pack` at `offset`, all of them, from one read, which
    /// begins once the backend answers, and is made again if it was away since.
    /// An error is the pack's, unless the backend is given up on.
    fn read(&self, pack: &PackId, offset: u32, length: u32) -> RusticResult<Bytes> {
        let mut nth = 1;
        loop {
            let Backend { away, gone: false } = *lock(&self.backend) else {
                return Err(RusticError::new(ErrorKind::Backend, GONE));
            };
            let read = self
                .be
                .read_partial(FileType::Pack, pack, false, offset, length);
            match read {
                Ok(data) => {
                    *lock(&self.last_read) = LastRead::now(Some((*pack, offset)));
                    return Ok(data);
                }
                // The backend answered: the pack is too short.
                Err(err) if err.is_permanent() => return Err(err),
                // A few times at most: it may be this read that ends a server.
                Err(err) if !self.is_back(away) || nth == constants::PACK_READ_TRIES => {
                    return Err(err);
                }
                Err(_) => nth += 1,
            }
        }
    }

    /// Looks whether the backend answers, after a read that failed, and waits
    /// for it if it doesn't; it is given up on after
    /// [`constants::READ_PATIENCE`]. Whether it is back from being away since
    /// the read began, when it had been `away` as many times.
    // The other reads wait for the outcome.
    #[allow(clippy::significant_drop_tightening)]
    fn is_back(&self, away: u32) -> bool {
        let mut backend = lock(&self.backend);
        if backend.gone {
            return false;
        }
        let start = Instant::now();
        let mut looked = self.look();
        let took = start.elapsed();
        // One that took long may be one the backend made again itself, until
        // it was answered. Or the backend is slow: then so is the next.
        if looked.is_ok() && took >= constants::PACK_READ_BACKOFF {
            let again = Instant::now();
            looked = self.look();
            if took >= again.elapsed() + constants::PACK_READ_BACKOFF {
                backend.away += 1;
            }
        }
        if looked.is_err() {
            backend.away += 1;
        }
        let Err(err) = looked else {
            return backend.away > away;
        };
        warn!(
            "the repository doesn't answer, waiting up to {}s for it: {}",
            self.patience.as_secs(),
            err.display_log()
        );
        let mut wait = self.backoff;
        loop {
            let left = self.patience.saturating_sub(start.elapsed());
            if left.is_zero() {
                backend.gone = true;
                error!(
                    "{GONE}: what isn't read yet is given up on (the same restore, run again \
                     when it does, reads only what is missing)"
                );
                return false;
            }
            thread::sleep(wait.min(left));
            wait = (2 * wait).min(self.patience / 20);
            if self.look().is_ok() {
                info!("the repository answers again");
                return true;
            }
        }
    }

    /// Reads something that can be read if the backend answers: a byte of
    /// what was read last, or if nothing was, or the pack is gone since (a
    /// prune elsewhere), the repository's config.
    fn look(&self) -> RusticResult<()> {
        let last_read = lock(&self.last_read).at;
        let read = last_read.map(|(pack, offset)| {
            self.be
                .read_partial(FileType::Pack, &pack, false, offset, 1)
        });
        if let Some(Ok(_)) = read {
            return Ok(());
        }
        _ = self.be.read_full(FileType::Config, &Id::default())?;
        // A hot/cold repository reads that from its hot part. It lists what
        // is in the cold one, where the packs are.
        if self.be.list_with_size(FileType::Config)?.is_empty() {
            let err = "The repository's config isn't there any more.";
            return Err(RusticError::new(ErrorKind::Backend, err));
        }
        // What was read last can't be any more. A read of it that fails takes
        // long, too: no further look makes one.
        lock(&self.last_read).at = None;
        Ok(())
    }

    fn is_gone(&self) -> bool {
        lock(&self.backend).gone
    }
}

/// Reads the `n` blobs of a part one by one with `read`, which says whether it
/// read the one it is given, or `None` to stop. The first is `any`, so that the
/// order isn't the same in each run. A read that fails may take long (a disk
/// tries for seconds, a REST server is asked again for half a minute), so those
/// likely to be read come next: from each end, and from `any` if it was read,
/// on to the first that fails, which leaves one bad place alone; then, as there
/// may be good ones between two of them, from the middle of what is left on
/// both ways, or if that one fails too, from the middle of the longest range
/// then left, and so on.
fn one_by_one(n: usize, any: usize, mut read: impl FnMut(usize) -> Option<bool>) -> Option<()> {
    let good = read(any)?;
    // The ranges left, those first that are next to one that was read, and
    // then the longest: whether one is, its length and start, and for each of
    // its two ends whether to go on from there.
    let mut left = BinaryHeap::from([
        (true, any, 0, true, good),
        (true, n - any - 1, any + 1, good, true),
    ]);
    while let Some((next_to_read, len, start, from_start, from_end)) = left.pop() {
        let mut at = start..start + len;
        if from_start {
            for i in at.by_ref() {
                if !read(i)? {
                    break;
                }
            }
        }
        if from_end {
            for i in at.by_ref().rev() {
                if !read(i)? {
                    break;
                }
            }
        }
        if at.is_empty() {
            continue;
        }
        if next_to_read {
            left.push((false, at.len(), at.start, false, false));
            continue;
        }
        let middle = at.start + at.len() / 2;
        let good = read(middle)?;
        left.push((good, middle - at.start, at.start, false, good));
        left.push((good, at.end - middle - 1, middle + 1, good, false));
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        ops::Range,
        sync::{
            Barrier,
            atomic::{AtomicU32, Ordering},
        },
    };

    use super::*;
    use crate::{
        backend::{MockBackend, hotcold::HotColdBackend},
        commands::restore::test_log,
        error::Status,
    };

    /// Packs on a disk that can't read some of their bytes, of a server that
    /// is away for some of the requests it gets.
    #[derive(Debug, Default)]
    struct Server {
        bad: BTreeMap<PackId, Vec<Range<u32>>>,
        /// The requests, counted from 0, it doesn't answer, and one that it
        /// answers after a second: when it is back, to a backend that asked
        /// again itself.
        away: Range<u32>,
        late: Option<u32>,
        /// It takes a second to read the config.
        slow: bool,
        requests: AtomicU32,
        /// Those among them that aren't made to look whether it answers.
        reads: AtomicU32,
        /// Reads of more bytes than a blob has, by as many threads, are made
        /// at the same time.
        together: Option<Barrier>,
    }

    impl Server {
        fn answer(&self, bad: bool, bytes: Range<u32>) -> RusticResult<Bytes> {
            let nth = self.requests.fetch_add(1, Ordering::SeqCst);
            if self.late == Some(nth) {
                thread::sleep(constants::PACK_READ_BACKOFF);
            }
            if bad || self.away.contains(&nth) {
                return Err(RusticError::new(ErrorKind::Backend, "not answered"));
            }
            Ok(bytes.map(byte).collect())
        }

        fn requests(&self) -> u32 {
            self.requests.load(Ordering::SeqCst)
        }

        /// The reads of a restore from it, with short waits, that waits for
        /// it as long as `patience`, and after `hope` without anything read
        /// tries less.
        fn reads(&self, patience: Duration, hope: Duration) -> PackReads<'_, Self> {
            PackReads {
                backoff: Duration::from_millis(1),
                patience,
                hope,
                any: |_| 0,
                ..PackReads::new(self)
            }
        }
    }

    impl ReadBackend for Server {
        fn location(&self) -> String {
            String::new()
        }

        fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
            assert_eq!(tpe, FileType::Config);
            self.answer(false, 0..1).map(|_| vec![(Id::default(), 1)])
        }

        fn read_full(&self, tpe: FileType, _: &Id) -> RusticResult<Bytes> {
            assert_eq!(tpe, FileType::Config);
            if self.slow {
                thread::sleep(constants::PACK_READ_BACKOFF);
            }
            self.answer(false, 0..1)
        }

        fn read_partial(
            &self,
            _: FileType,
            id: &Id,
            _: bool,
            offset: u32,
            length: u32,
        ) -> RusticResult<Bytes> {
            if let Some(together) = self.together.as_ref().filter(|_| length > BLOB) {
                _ = together.wait();
            }
            if length > 1 {
                _ = self.reads.fetch_add(1, Ordering::SeqCst);
            }
            let bytes = offset..offset + length;
            let bad = self.bad.get(&PackId::from(*id));
            let bad = bad.is_some_and(|bad| {
                bad.iter()
                    .any(|bad| bad.start < bytes.end && bytes.start < bad.end)
            });
            self.answer(bad, bytes)
        }

        fn warmup_path(&self, _: FileType, _: &Id) -> String {
            String::new()
        }
    }

    /// Longer than any test takes, and over at once.
    const LONG: Duration = Duration::from_secs(3600);
    const NONE: Duration = Duration::ZERO;

    /// All of a pack.
    const ALL: Range<u32> = 0..u32::MAX;

    /// The length of a blob, and of what lies between two.
    const BLOB: u32 = 100;
    const HOLE: u32 = 7;

    /// The byte a pack has at `place`.
    fn byte(place: u32) -> u8 {
        u8::try_from(place % 251).unwrap()
    }

    fn pack(n: u8) -> PackId {
        PackId::from(Id::new([n; 32]))
    }

    /// The `n` blobs of a pack, from its byte 50 on.
    fn blobs(n: u32) -> Vec<(BlobLocation, ())> {
        let blob = |i| BlobLocation {
            offset: 50 + i * (BLOB + HOLE),
            length: BLOB,
            uncompressed_length: None,
        };
        (0..n).map(|i| (blob(i), ())).collect()
    }

    /// What the reads of the `blobs` of `pack`, all of [`blobs`], give.
    fn read<B: ReadBackend>(
        reads: &PackReads<'_, B>,
        pack: &PackId,
        blobs: &[(BlobLocation, ())],
    ) -> Vec<BlobRead> {
        let length = u32::try_from(blobs.len()).unwrap() * (BLOB + HOLE) - HOLE;
        let mut read = vec![None; blobs.len()];
        reads.blobs(pack, 50, length, blobs, |i, blob, _| {
            assert!(read[i].replace(blob).is_none(), "blob {i} given again");
        });
        let read = read.into_iter().enumerate();
        read.map(|(i, read)| read.unwrap_or_else(|| panic!("blob {i} not given")))
            .collect()
    }

    /// Reads the `n` blobs of `pack`: those not read, and why, once each.
    fn lost(reads: &PackReads<'_, Server>, pack: &PackId, n: u32) -> (Vec<u32>, BTreeSet<String>) {
        let blobs = blobs(n);
        let read = read(reads, pack, &blobs);
        let (mut lost, mut why) = (Vec::new(), BTreeSet::new());
        for ((i, (bl, ())), read) in (0..).zip(&blobs).zip(read) {
            match read {
                Ok(data) => {
                    let want: Bytes = (bl.offset..bl.offset + BLOB).map(byte).collect();
                    assert_eq!(data, want, "blob {i}");
                }
                Err(err) => {
                    lost.push(i);
                    _ = why.insert(err.to_string());
                }
            }
        }
        (lost, why)
    }

    /// The bytes from the blob `first` on up to the blob `last`'s start, and
    /// one of its own.
    const fn sectors(first: u32, last: u32) -> Range<u32> {
        50 + first * (BLOB + HOLE)..50 + last * (BLOB + HOLE) + 1
    }

    /// Reads `n` blobs one by one, each once and `any` first, of which those
    /// in `bad` fail: how many of these reads come before the last that
    /// doesn't.
    fn failed_before_the_last_read(n: usize, any: usize, bad: impl Fn(usize) -> bool) -> u32 {
        let mut left: BTreeSet<_> = (0..n).collect();
        let (mut failed, mut before) = (0, 0);
        let done = one_by_one(n, any, |i| {
            assert!(left.remove(&i), "{i} of {n} read again");
            if bad(i) {
                failed += 1;
            } else {
                before = failed;
            }
            Some(!bad(i))
        });
        assert_eq!((done, left.len()), (Some(()), 0));
        before
    }

    /// One bad place, wherever it is and however many blobs lie on it, costs
    /// two reads that fail at most before all the other blobs are read.
    #[test]
    fn blobs_beside_a_bad_place_are_read_first() {
        for n in 1..=30 {
            for start in 0..=n {
                for end in start..=n {
                    for any in 0..n {
                        let bad = |i| (start..end).contains(&i);
                        let before = failed_before_the_last_read(n, any, bad);
                        assert!(before <= 2, "{start}..{end} of {n} from {any}: {before}");
                    }
                }
            }
        }
    }

    /// What lies between two bad places is found after few reads that fail,
    /// unless there is little of it.
    #[test]
    fn blobs_between_two_bad_places_are_found() {
        let n = 20;
        for a in 0..n {
            for b in a + 1..n {
                for c in b + 1..n {
                    for d in (c + 1..=n).take_while(|d| 4 * (c - b) >= d - a) {
                        for any in 0..n {
                            let bad = |i| (a..b).contains(&i) || (c..d).contains(&i);
                            let before = failed_before_the_last_read(n, any, bad);
                            assert!(before <= 6, "{a}..{b} and {c}..{d} from {any}: {before}");
                        }
                    }
                }
            }
        }
    }

    /// Of many bad places, too, the long ranges between them are read before
    /// the short ones on them: no 5 reads in a row fail before all good
    /// blobs are read.
    #[test]
    fn long_ranges_are_read_before_short_ones() {
        let bad_places: [(usize, &[Range<usize>]); 3] = [
            (400, &[8..9, 47..50, 197..202, 297..299, 393..394]),
            (
                1000,
                &[
                    11..18,
                    175..181,
                    196..201,
                    410..418,
                    546..548,
                    757..762,
                    968..974,
                ],
            ),
            (
                400,
                &[
                    21..28,
                    133..137,
                    154..158,
                    186..190,
                    205..211,
                    302..309,
                    394..399,
                ],
            ),
        ];
        for (n, bad) in bad_places {
            let is_bad = |i: &usize| bad.iter().any(|bad| bad.contains(i));
            for any in 0..n {
                let mut good: BTreeSet<_> = (0..n).filter(|i| !is_bad(i)).collect();
                let mut row = 0;
                _ = one_by_one(n, any, |i| {
                    row = if good.remove(&i) { 0 } else { row + 1 };
                    (row < 5).then_some(row == 0)
                });
                assert_eq!(good.len(), 0, "of {n} with {bad:?} from {any}");
            }
        }
    }

    /// Each blob read alone is given on, read or not, before the next one is
    /// read: those on a bad place don't hold back the others.
    #[test]
    fn a_blob_read_alone_is_given_on_at_once() {
        let server = Server {
            bad: BTreeMap::from([(pack(1), vec![sectors(3, 8)])]),
            ..Default::default()
        };
        let reads = server.reads(NONE, LONG);
        let (blobs, length) = (blobs(12), 12 * (BLOB + HOLE) - HOLE);
        let mut given = 0;
        reads.blobs(&pack(1), 50, length, &blobs, |i, read, alone| {
            given += 1;
            // After 3 reads of all of them.
            assert_eq!(server.reads.load(Ordering::SeqCst), 3 + given);
            assert_eq!((read.is_ok(), alone), (!(3..=8).contains(&i), true));
        });
        assert_eq!(given, 12);
    }

    /// Packs with a bad place each that fail together, with no other read
    /// between, as those a restore that is run again has left to read: each
    /// loses the blobs on it only. Also after others that gave nothing.
    #[test]
    fn packs_damaged_at_once_lose_their_bad_blobs_only() {
        const PACKS: u8 = 16;
        const BLOBS: u32 = 200;
        let first = |n: u8| u32::from(n) * 12;
        for failed in [0, constants::PACK_READ_TRIES] {
            let bad = |n| (pack(n), vec![sectors(first(n), first(n) + u32::from(n))]);
            let server = Server {
                bad: (0..PACKS).map(bad).collect(),
                together: Some(Barrier::new(PACKS.into())),
                ..Default::default()
            };
            let reads = server.reads(NONE, LONG);
            lock(&reads.last_read).failed = failed;
            thread::scope(|s| {
                for n in 0..PACKS {
                    let reads = &reads;
                    _ = s.spawn(move || {
                        let (lost, why) = lost(reads, &pack(n), BLOBS);
                        let bad: Vec<_> = (first(n)..=first(n) + u32::from(n)).collect();
                        assert_eq!(lost, bad, "pack {n}");
                        let own = why.iter().all(|why| why.contains("not answered"));
                        assert!(own, "{why:?}");
                    });
                }
            });
            assert!(!reads.is_gone());
        }
    }

    /// Whatever can't be read, and however long that takes (longer than there
    /// is hope, here), nothing is lost that was read when nothing limited the
    /// reads that fail: every blob that can be read of the first two parts in
    /// a row that fail, and every part that can be read whole.
    #[test]
    fn nothing_is_lost_that_reads_without_a_limit_got() {
        const PARTS: u8 = 60;
        const BLOBS: u32 = 40;
        let mut seed = 0x9e37_79b9_u32;
        let mut random = |below: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % below
        };
        for _ in 0..200 {
            // How many of a part's blobs can be read, in percent; none of
            // some parts in a row, as those of a damaged directory.
            let none = random(PARTS.into())..random(PARTS.into());
            let mut bad_blobs = |n: u8| -> Vec<_> {
                let good = [0, 0, 3, 50, 97, 100][random(6) as usize];
                let good = if none.contains(&n.into()) { 0 } else { good };
                (0..BLOBS).filter(|_| random(100) >= good).collect()
            };
            let bad: Vec<_> = (0..PARTS).map(&mut bad_blobs).collect();
            let places = |bad: &Vec<u32>| bad.iter().map(|&i| sectors(i, i)).collect();
            let server = Server {
                bad: (0..PARTS).map(pack).zip(bad.iter().map(places)).collect(),
                ..Default::default()
            };
            let reads = PackReads {
                backoff: NONE,
                any: PackReads::new(&server).any,
                ..server.reads(NONE, NONE)
            };
            let mut failed = 0;
            for (n, bad) in (0..PARTS).zip(&bad) {
                let (lost, _) = lost(&reads, &pack(n), BLOBS);
                failed = if bad.is_empty() { 0 } else { failed + 1 };
                if failed < 3 {
                    assert_eq!(&lost, bad, "part {n} of {none:?}");
                    if bad.len() < BLOBS as usize {
                        failed = 0;
                    }
                }
            }
            assert!(!reads.is_gone());
        }
    }

    /// A part of which nothing can be read costs 3 reads of all of it, or
    /// after 3 such parts in a row one, and one of each blob. When nothing
    /// was read for long, it is a single one, of a blob, until one can be
    /// read again. That is said once.
    #[test]
    fn packs_that_give_nothing_are_soon_tried_once_only() {
        const BLOBS: u32 = 200;
        const HOPE: Duration = Duration::from_secs(2);
        test_log::capture();
        // Each of these has a bad place, too, but it isn't the first blob.
        let damaged = [20, 21];
        let mut bad: BTreeMap<_, _> = (1..20).map(|n| (pack(n), vec![ALL])).collect();
        bad.extend(damaged.map(|n| (pack(n), vec![sectors(9, 9), sectors(80, 90)])));
        let server = Server {
            bad,
            ..Default::default()
        };
        let reads = server.reads(LONG, HOPE);
        let costs = |n: u8| {
            let before = server.reads.load(Ordering::SeqCst);
            let lost = lost(&reads, &pack(n), BLOBS).0.len();
            (server.reads.load(Ordering::SeqCst) - before, lost)
        };
        let hopeful = [1, 2, 3, 4, 5].map(costs);
        thread::sleep(HOPE);
        let hopeless = [6, 7, 8].map(costs);
        let again = [damaged[0], damaged[1], 9, 10, 0].map(costs);
        assert_eq!(
            (hopeful, hopeless, again),
            (
                [3, 3, 3, 1, 1].map(|part| (part + BLOBS, 200)),
                [(1, 200); 3],
                [
                    (1 + 3 + BLOBS, 12),
                    (3 + BLOBS, 12),
                    (3 + BLOBS, 200),
                    (3 + BLOBS, 200),
                    (1, 0)
                ]
            )
        );
        assert!(!reads.is_gone());
        let said = test_log::lines("nothing was read for 2s, though the repository answers");
        assert_eq!(said.len(), 1, "{said:?}");
    }

    /// Of a part that comes after others that gave nothing only one blob is
    /// tried, but not the same one when the restore is run again: one that can
    /// be read is found sooner or later (within 1000 runs, but for one time in
    /// 10^22).
    #[test]
    fn a_restore_run_again_tries_other_blobs() {
        const BLOBS: u32 = 20;
        // The third part is tried as a whole first, those after it aren't.
        for dead in [2, 3] {
            let mut bad: BTreeMap<_, _> = (0..dead).map(|n| (pack(n), vec![ALL])).collect();
            _ = bad.insert(pack(dead), vec![sectors(0, 6), sectors(8, 19)]);
            let server = Server {
                bad,
                ..Default::default()
            };
            let found = (0..1000).any(|_| {
                let reads = PackReads {
                    backoff: NONE,
                    hope: NONE,
                    ..PackReads::new(&server)
                };
                let mut lost = (0..=dead).map(|n| lost(&reads, &pack(n), BLOBS).0.len());
                lost.any(|lost| lost < BLOBS as usize)
            });
            assert!(found, "a blob of the part after {dead}");
        }
    }

    /// The first two parts that fail are read to their last blob, the only
    /// one here that can be read, though others fail with them and there is no
    /// hope left. Not if these are 20 in all.
    #[test]
    fn the_first_two_parts_are_read_on_until_twenty_fail() {
        const BLOBS: u32 = 100_000;
        let blobs = blobs(BLOBS);
        let mut last = 0;
        _ = one_by_one(blobs.len(), 0, |i| {
            last = i;
            Some(false)
        });
        let good = blobs[last].0.offset;
        for parts in [19, 20] {
            let bad = vec![0..good, good + BLOB..u32::MAX];
            let server = Server {
                bad: (0..parts).map(|n| (pack(n), bad.clone())).collect(),
                together: Some(Barrier::new(parts.into())),
                ..Default::default()
            };
            let reads = server.reads(LONG, NONE);
            let found = AtomicU32::new(0);
            thread::scope(|s| {
                for n in 0..parts {
                    let (reads, blobs, found) = (&reads, &blobs, &found);
                    _ = s.spawn(move || {
                        if read(reads, &pack(n), blobs)[last].is_ok() {
                            _ = found.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                }
            });
            let found = found.into_inner();
            let right = if parts < 20 { found >= 2 } else { found == 0 };
            assert!(right, "{found} of {parts}");
        }
    }

    /// Each read that fails is made once if the server is as slow to answer
    /// when it is looked whether it does.
    #[test]
    fn a_slow_server_isnt_taken_for_one_that_was_away() {
        let server = Server {
            bad: BTreeMap::from([(pack(1), vec![ALL])]),
            slow: true,
            ..Default::default()
        };
        let reads = server.reads(LONG, LONG);
        lock(&reads.last_read).failed = constants::PACK_READ_TRIES;
        assert_eq!(lost(&reads, &pack(1), 1).0, [0]);
        assert_eq!(server.reads.load(Ordering::SeqCst), 1);
    }

    /// The packs are in the cold part of a hot/cold repository: when that is
    /// gone it is given up on, though the hot one still answers.
    #[test]
    fn a_cold_part_gone_is_given_up_on() {
        type Config = fn() -> RusticResult<Vec<(Id, u32)>>;
        let not_answered = || Err(RusticError::new(ErrorKind::Backend, "not answered"));
        let cases: [(Config, bool); 3] = [
            (|| Ok(vec![(Id::default(), 1)]), false),
            // The server is gone, and the disk isn't mounted.
            (not_answered, true),
            (|| Ok(Vec::new()), true),
        ];
        for (config, gone) in cases {
            let (mut cold, mut hot) = (MockBackend::new(), MockBackend::new());
            _ = cold
                .expect_read_partial()
                .returning(move |_, _, _, _, _| not_answered().map(|_| Bytes::new()));
            _ = cold.expect_list_with_size().returning(move |_| config());
            _ = hot.expect_read_full().returning(|_, _| Ok(Bytes::new()));
            let be = HotColdBackend::new(cold, hot);
            let reads = PackReads {
                backoff: Duration::from_millis(1),
                patience: Duration::from_millis(30),
                ..PackReads::new(&be)
            };
            let read = read(&reads, &pack(1), &blobs(1));
            let why = read[0].as_ref().unwrap_err();
            assert_eq!(
                (reads.is_gone(), why.ends_with(GONE)),
                (gone, gone),
                "{why}"
            );
        }
    }

    /// A server that is gone gets a request from each thread, and those that
    /// look whether it is back, however many packs and blobs there are.
    #[test]
    fn a_server_gone_is_given_up_on_once() {
        const THREADS: u8 = 8;
        let server = Server {
            away: 0..u32::MAX,
            ..Default::default()
        };
        let reads = server.reads(Duration::from_millis(30), LONG);
        thread::scope(|s| {
            for n in 0..THREADS {
                let reads = &reads;
                _ = s.spawn(move || {
                    for i in 0..30 {
                        let (lost, why) = lost(reads, &pack(n * 30 + i), 1000);
                        assert_eq!(lost.len(), 1000);
                        let gone = why.iter().all(|why| why.ends_with(GONE));
                        assert!(why.len() == 1 && gone, "{why:?}");
                    }
                });
            }
        });
        assert!(reads.is_gone());
        // It is looked at once, after 1 ms, and then every 1.5 ms at most.
        let requests = server.requests();
        assert!(requests <= u32::from(THREADS) + 23, "{requests} requests");
    }

    /// A server that goes away while a damaged pack is read blob by blob is
    /// given up on at the first that fails; those read before are kept.
    #[test]
    fn a_server_gone_amid_a_pack_is_given_up_on() {
        // It answers 3 reads of all of the pack, each with a look at the
        // config in two requests, and then those of 24 blobs.
        const READ: u32 = 3 * 3 + 24;
        let mut server = Server {
            bad: BTreeMap::from([(pack(1), vec![sectors(90, 90)])]),
            away: READ..u32::MAX,
            ..Default::default()
        };
        let reads = server.reads(Duration::from_millis(30), LONG);
        let (lost_blobs, why) = lost(&reads, &pack(1), 1000);
        assert_eq!(lost_blobs, (24..1000).collect::<Vec<_>>());
        assert!(
            why.len() == 1 && why.first().unwrap().ends_with(GONE),
            "{why:?}"
        );
        // Two for each look: at what was read last, and at the config.
        let requests = server.requests();
        assert!(requests <= READ + 1 + 2 * 23, "{requests} requests");

        // Back in time, nothing is lost but the blob on the bad place; also
        // when it is back while it is looked at the first time.
        for (away, late) in [(READ..READ + 7, None), (READ..READ + 1, Some(READ + 1))] {
            (server.away, server.late) = (away, late);
            server.requests = AtomicU32::new(0);
            let reads = server.reads(LONG, LONG);
            assert_eq!(lost(&reads, &pack(1), 1000).0, [90], "{late:?}");
            assert!(!reads.is_gone());
        }
    }

    /// A server that is away for a while costs nothing, whenever that is: a
    /// read that failed is made again when it is back, that of a blob, made
    /// once otherwise, as well.
    #[test]
    fn a_server_back_in_time_costs_nothing() {
        for from in 0..60 {
            let server = Server {
                bad: BTreeMap::from([(pack(1), vec![sectors(20, 21)])]),
                away: from..from + 4,
                ..Default::default()
            };
            let reads = server.reads(LONG, LONG);
            assert_eq!(lost(&reads, &pack(0), 5).0, [0; 0], "away from {from}");
            assert_eq!(lost(&reads, &pack(1), 30).0, [20, 21], "away from {from}");
            assert_eq!(lost(&reads, &pack(2), 5).0, [0; 0], "away from {from}");
        }
    }

    /// A pack that was read and is gone since (a prune elsewhere) isn't taken
    /// for a server that is gone.
    #[test]
    fn a_pack_gone_since_is_no_server_gone() {
        let mut server = Server::default();
        let last_read = {
            let reads = server.reads(NONE, LONG);
            assert_eq!(lost(&reads, &pack(1), 5).0, [0; 0]);
            lock(&reads.last_read).at
        };
        assert!(last_read.is_some());
        server.bad = [1, 2].map(|n| (pack(n), vec![ALL])).into();
        let reads = server.reads(NONE, LONG);
        lock(&reads.last_read).at = last_read;
        assert_eq!(lost(&reads, &pack(2), 5).0.len(), 5);
        assert!(!reads.is_gone());
        assert_eq!(lost(&reads, &pack(3), 5).0, [0; 0]);
    }

    /// A pack cut short is read once, without a look: it won't get longer.
    #[test]
    fn a_pack_cut_short_is_read_once() {
        let mut be = MockBackend::new();
        _ = be
            .expect_read_partial()
            .times(1)
            .returning(|_, _, _, _, _| {
                let err = RusticError::new(ErrorKind::Backend, "cut short");
                Err(err.attach_status(Status::Permanent))
            });
        let reads = PackReads::new(&be);
        let read = read(&reads, &pack(1), &blobs(1));
        let why = read[0].as_ref().unwrap_err();
        assert!(why.contains("cut short"), "{why}");
    }
}
