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

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use log::{error, info, warn};

use super::{constants, files_writer::lock};
use crate::{
    backend::{FileType, ReadBackend},
    blob::BlobLocation,
    error::{ErrorKind, RusticError, RusticResult, Status},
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
    be: &'a B,
    /// [`constants::PACK_READ_BACKOFF`] and [`constants::READ_PATIENCE`];
    /// others in the tests.
    backoff: Duration,
    patience: Duration,
    /// The parts of packs in a row that gave nothing.
    unread: AtomicU32,
    /// Where a pack was read last.
    last_read: Mutex<Option<(PackId, u32)>>,
    /// Locked by the thread that looks whether the backend answers until it
    /// does, or is given up on: no read begins meanwhile.
    backend: Mutex<Backend>,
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
            unread: AtomicU32::new(0),
            last_read: Mutex::new(None),
            backend: Mutex::new(Backend::default()),
        }
    }

    /// The `blobs` of `pack`, which lie in its `length` bytes at `offset`: all
    /// from one read, or if that fails, each from one of its own. When
    /// [`constants::BLOB_READ_TRIES`] of these in a row have failed, and that
    /// took [`constants::READ_PATIENCE`], the blobs left are given up on:
    /// [`one_by_one`] keeps those for last that likely can't be read either.
    pub(super) fn blobs<T>(
        &self,
        pack: &PackId,
        offset: u32,
        length: u32,
        blobs: &[(BlobLocation, T)],
    ) -> Vec<BlobRead> {
        let not_read = |err: &str| -> Arc<str> { format!("pack {pack} not read: {err}").into() };
        // Once parts in a row gave nothing, though the backend answers (its
        // disk may be gone), less is tried with each further one.
        let hopeful = self.unread.load(Ordering::Relaxed) < constants::PACK_READ_TRIES;
        let (tries, patience) = if hopeful {
            (constants::PACK_READ_TRIES, self.patience)
        } else {
            (1, Duration::ZERO)
        };
        let err = match self.part(pack, offset, length, tries) {
            Ok(data) => {
                let slice = |bl: &BlobLocation| {
                    let start = (bl.offset - offset) as usize;
                    data.slice(start..start + bl.length as usize)
                };
                return blobs.iter().map(|(bl, _)| Ok(slice(bl))).collect();
            }
            Err(err) => err.display_log(),
        };
        let mut read = vec![None; blobs.len()];
        // One that is all of the part was read alone just now.
        if blobs.iter().any(|(bl, _)| bl.length < length) && !self.is_gone() {
            warn!(
                "pack {pack} not read from {offset} ({length} bytes), each blob read alone: {err}"
            );
            let (mut failed, mut since) = (0, Instant::now());
            _ = one_by_one(blobs.len(), |i| {
                let bl = &blobs[i].0;
                match self.read(pack, bl.offset, bl.length) {
                    Ok(data) => {
                        read[i] = Some(Ok(data));
                        (failed, since) = (0, Instant::now());
                        Some(true)
                    }
                    Err(_) if self.is_gone() => None,
                    Err(err) => {
                        read[i] = Some(Err(not_read(&err.display_log())));
                        failed += 1;
                        (failed < constants::BLOB_READ_TRIES || since.elapsed() < patience)
                            .then_some(false)
                    }
                }
            });
        }
        if !read.iter().flatten().any(Result::is_ok) {
            _ = self.unread.fetch_add(1, Ordering::Relaxed);
        }
        let why = not_read(if self.is_gone() { GONE } else { &err });
        read.into_iter()
            .map(|read| read.unwrap_or_else(|| Err(why.clone())))
            .collect()
    }

    /// `length` bytes of `pack` at `offset`, read up to `tries` times with a
    /// growing wait between, as what is wrong may pass (a disk that has to
    /// spin up, a server that has too much to do). Once if the pack is cut
    /// short: it won't get longer.
    fn part(&self, pack: &PackId, offset: u32, length: u32, tries: u32) -> RusticResult<Bytes> {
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
            match read.and_then(|data| all_of(data, length)) {
                Ok(data) => {
                    self.unread.store(0, Ordering::Relaxed);
                    *lock(&self.last_read) = Some((*pack, offset));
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
        let looked = self.look();
        // One that took long is one the backend made again itself, until it
        // was answered.
        if looked.is_err() || start.elapsed() >= constants::PACK_READ_BACKOFF {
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
                error!("{GONE}: what isn't read yet is given up on");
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
        let last_read = *lock(&self.last_read);
        let read = last_read.map(|(pack, offset)| {
            self.be
                .read_partial(FileType::Pack, &pack, false, offset, 1)
        });
        if let Some(Ok(_)) = read {
            return Ok(());
        }
        self.be
            .read_full(FileType::Config, &Id::default())
            .map(drop)
    }

    fn is_gone(&self) -> bool {
        lock(&self.backend).gone
    }
}

/// `data`, a backend's answer to a read of `length` bytes, if it has them
/// all: the blobs are taken from it by their offsets.
fn all_of(data: Bytes, length: u32) -> RusticResult<Bytes> {
    if data.len() < length as usize {
        return Err(RusticError::new(
            ErrorKind::Backend,
            "The backend gave {got} bytes, not the {length} asked for.",
        )
        .attach_context("got", data.len().to_string())
        .attach_context("length", length.to_string())
        .attach_status(Status::Permanent));
    }
    Ok(data)
}

/// Reads the `n` blobs of a part one by one with `read`, which says whether it
/// read the one it is given, or `None` to stop. A read that fails may take long
/// (a disk tries for seconds, a REST server is asked again for half a minute),
/// so those likely to be read come first: from each end on to the first that
/// fails, which leaves one bad place alone; then, as there may be good ones
/// between two of them, from the middle of what is left on both ways, or if
/// that one fails too, from the middles of its halves, and so on.
fn one_by_one(n: usize, mut read: impl FnMut(usize) -> Option<bool>) -> Option<()> {
    // What is left, and for each of its two ends whether to go on from there:
    // not next to one that failed.
    let mut left = VecDeque::from([(0..n, true, true)]);
    while let Some((mut at, from_start, from_end)) = left.pop_front() {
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
        let middle = at.start + at.len() / 2;
        let before = at.start..middle;
        let after = middle + 1..at.end;
        if read(middle)? {
            left.push_front((after, true, false));
            left.push_front((before, false, true));
        } else {
            left.push_back((before, false, false));
            left.push_back((after, false, false));
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        ops::Range,
        sync::Barrier,
    };

    use super::*;

    /// Packs on a disk that can't read some of their bytes, of a server that
    /// is away for some of the requests it gets.
    #[derive(Debug, Default)]
    struct Server {
        bad: BTreeMap<PackId, Range<u32>>,
        /// The requests, counted from 0, it doesn't answer, and one that it
        /// answers after a second: when it is back, to a backend that asked
        /// again itself.
        away: Range<u32>,
        late: Option<u32>,
        requests: AtomicU32,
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

        /// The reads of a restore from it, with short waits.
        fn reads(&self, patience: Duration) -> PackReads<'_, Self> {
            PackReads {
                backoff: Duration::from_millis(1),
                patience,
                ..PackReads::new(self)
            }
        }
    }

    impl ReadBackend for Server {
        fn location(&self) -> String {
            String::new()
        }

        fn list_with_size(&self, _: FileType) -> RusticResult<Vec<(Id, u32)>> {
            Ok(Vec::new())
        }

        fn read_full(&self, tpe: FileType, _: &Id) -> RusticResult<Bytes> {
            assert_eq!(tpe, FileType::Config);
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
            let bytes = offset..offset + length;
            let bad = self.bad.get(&PackId::from(*id));
            let bad = bad.is_some_and(|bad| bad.start < bytes.end && bytes.start < bad.end);
            self.answer(bad, bytes)
        }

        fn warmup_path(&self, _: FileType, _: &Id) -> String {
            String::new()
        }
    }

    /// Longer than any test takes.
    const LONG: Duration = Duration::from_hours(1);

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

    /// Reads the `n` blobs of `pack`: those not read, and why, once each.
    fn lost(reads: &PackReads<'_, Server>, pack: &PackId, n: u32) -> (Vec<u32>, BTreeSet<String>) {
        let blobs = blobs(n);
        let length = n * (BLOB + HOLE) - HOLE;
        let read = reads.blobs(pack, 50, length, &blobs);
        assert_eq!(read.len(), blobs.len());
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

    /// Reads `n` blobs one by one, each once, of which those in `bad` fail:
    /// how many of these reads come before the last that doesn't, in all and
    /// in a row.
    fn failed_before_the_last_read(n: usize, bad: impl Fn(usize) -> bool) -> (u32, u32) {
        let mut left: BTreeSet<_> = (0..n).collect();
        let (mut all, mut row) = (0, 0);
        let mut before = (0, 0);
        let mut longest = 0;
        let done = one_by_one(n, |i| {
            assert!(left.remove(&i), "{i} of {n} read again");
            if bad(i) {
                (all, row) = (all + 1, row + 1);
                longest = longest.max(row);
            } else {
                row = 0;
                before = (all, longest);
            }
            Some(!bad(i))
        });
        assert_eq!((done, left.len()), (Some(()), 0));
        before
    }

    /// One bad place, wherever it is and however many blobs lie on it, costs
    /// one read that fails before all the other blobs are read.
    #[test]
    fn blobs_beside_a_bad_place_are_read_first() {
        for n in 0..=30 {
            for start in 0..=n {
                for end in start..=n {
                    let before = failed_before_the_last_read(n, |i| (start..end).contains(&i));
                    assert!(before <= (1, 1), "{start}..{end} of {n}: {before:?}");
                }
            }
        }
    }

    /// What lies between two bad places is found before so many reads in a
    /// row have failed that the part is given up on, unless there is little
    /// of it.
    #[test]
    fn blobs_between_two_bad_places_are_found() {
        let n = 34;
        for a in 0..n {
            for b in a + 1..n {
                for c in b + 1..n {
                    for d in (c + 1..=n).take_while(|d| 4 * (c - b) >= d - a) {
                        let bad = |i| (a..b).contains(&i) || (c..d).contains(&i);
                        let (all, row) = failed_before_the_last_read(n, bad);
                        let of = format!("{a}..{b} and {c}..{d}");
                        assert!(row < constants::BLOB_READ_TRIES, "{of}: {row} in a row");
                        assert!(all <= 6, "{of}: {all}");
                    }
                }
            }
        }
    }

    /// Packs with a bad place each that fail together, with no other read
    /// between, as those a restore that is run again has left to read: each
    /// loses the blobs on it only. Also after others that gave nothing, when
    /// less is tried.
    #[test]
    fn packs_damaged_at_once_lose_their_bad_blobs_only() {
        const PACKS: u8 = 16;
        const BLOBS: u32 = 200;
        let first = |n: u8| u32::from(n) * 12;
        for unread in [0, constants::PACK_READ_TRIES] {
            let bad = |n| (pack(n), sectors(first(n), first(n) + u32::from(n)));
            let server = Server {
                bad: (0..PACKS).map(bad).collect(),
                together: Some(Barrier::new(PACKS.into())),
                ..Default::default()
            };
            let reads = server.reads(Duration::ZERO);
            reads.unread.store(unread, Ordering::Relaxed);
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

    /// A part of which nothing can be read costs 3 reads of all of it, and
    /// then 5 of a blob if these take long, or one of each blob. After 3 such
    /// parts in a row it is one and 5, until something is read again.
    #[test]
    fn a_pack_that_gives_nothing_is_soon_given_up_on() {
        for (patience, blobs) in [(Duration::ZERO, 5), (LONG, 200)] {
            let server = Server {
                bad: (1..9).map(|n| (pack(n), 0..u32::MAX)).collect(),
                ..Default::default()
            };
            let reads = server.reads(patience);
            let mut requests = Vec::new();
            for n in [1, 2, 3, 4, 5, 0, 6] {
                let before = server.requests();
                assert_eq!(
                    lost(&reads, &pack(n), 200).0.len(),
                    usize::from(n > 0) * 200
                );
                requests.push(server.requests() - before);
            }
            // After each that fails it is looked whether the server answers.
            let (all, less) = (2 * (3 + blobs), 2 * (1 + 5));
            assert_eq!(requests, [all, all, all, less, less, 1, all]);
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
        let reads = server.reads(Duration::from_millis(30));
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
        // It answers 3 reads of all of the pack, each with a look, and then
        // those of 24 blobs.
        let mut server = Server {
            bad: BTreeMap::from([(pack(1), sectors(90, 90))]),
            away: 6 + 24..u32::MAX,
            ..Default::default()
        };
        let reads = server.reads(Duration::from_millis(30));
        let (lost_blobs, why) = lost(&reads, &pack(1), 1000);
        assert_eq!(lost_blobs, (24..1000).collect::<Vec<_>>());
        assert!(
            why.len() == 1 && why.first().unwrap().ends_with(GONE),
            "{why:?}"
        );
        // Two for each look: at what was read last, and at the config.
        let requests = server.requests();
        assert!(requests <= 6 + 24 + 1 + 2 * 23, "{requests} requests");

        // Back in time, nothing is lost but the blob on the bad place; also
        // when it is back while it is looked at the first time.
        for (away, late) in [
            (6 + 24..6 + 24 + 7, None),
            (6 + 24..6 + 24 + 1, Some(6 + 25)),
        ] {
            (server.away, server.late) = (away, late);
            server.requests = AtomicU32::new(0);
            let reads = server.reads(LONG);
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
                bad: BTreeMap::from([(pack(1), sectors(20, 21))]),
                away: from..from + 4,
                ..Default::default()
            };
            let reads = server.reads(LONG);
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
            let reads = server.reads(Duration::ZERO);
            assert_eq!(lost(&reads, &pack(1), 5).0, [0; 0]);
            *lock(&reads.last_read)
        };
        assert!(last_read.is_some());
        server.bad = [1, 2].map(|n| (pack(n), 0..u32::MAX)).into();
        let mut reads = server.reads(Duration::ZERO);
        reads.last_read = Mutex::new(last_read);
        assert_eq!(lost(&reads, &pack(2), 5).0.len(), 5);
        assert!(!reads.is_gone());
        assert_eq!(lost(&reads, &pack(3), 5).0, [0; 0]);
    }

    /// An answer with fewer bytes than asked for is an error, and a pack cut
    /// short is read once, without a look: it won't get longer.
    #[test]
    fn a_short_answer_is_not_read_from() {
        let mut be = crate::backend::MockBackend::new();
        _ = be
            .expect_read_partial()
            .times(1)
            .returning(|_, _, _, _, _| Ok(Bytes::from_static(b"four")));
        let reads = PackReads::new(&be);
        let read = reads.blobs(&pack(1), 50, BLOB, &blobs(1));
        let why = read[0].as_ref().unwrap_err();
        assert!(why.contains("gave 4 bytes, not the 100 asked for"), "{why}");
    }
}
