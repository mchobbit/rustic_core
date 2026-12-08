//! BackOtter: `FIEMAP` (`FS_IOC_FIEMAP`) on Linux and Android, for the case
//! of [`decide`](super::decide) where a file's blocks cover its size and
//! `SEEK_HOLE` still finds a hole before its end: either a real hole whose
//! blocks went to the file system's own metadata (ext4 counts the blocks of
//! a file's extent tree in `st_blocks`), or unwritten extents (a
//! preallocated file), which `SEEK_HOLE` reports as holes too. The extents
//! tell them apart: every extent counts as allocated, whatever its flags
//! (`UNWRITTEN`, `DELALLOC`, `UNKNOWN`, ...), and the file has holes if and
//! only if they leave a gap anywhere before its end, the tail past the last
//! extent included. The rule BackOtter's restic follows too.

use std::io;

/// An extent as `FIEMAP` maps it: where it starts in the file, its length,
/// and its flags (`fe_flags`).
#[derive(Clone, Copy, Debug)]
pub(super) struct Extent {
    /// `fe_logical`.
    pub(super) logical: u64,
    /// `fe_length`.
    pub(super) length: u64,
    /// `fe_flags`.
    pub(super) flags: u32,
}

/// `FIEMAP_EXTENT_LAST`: the last extent of the file.
pub(super) const FIEMAP_EXTENT_LAST: u32 = 0x1;

/// Whether the extents of a file of `size` bytes leave a gap (a hole)
/// anywhere in `[0, size)`, the tail past the last extent included, every
/// extent counting as allocated whatever its flags. `page(start)` maps the
/// extents from `start` to `size`, a page at a time, in the order of their
/// offsets (the ioctl: [`has_gap`]); an empty page means there are no more.
/// The pages are asked for until one has the extent flagged
/// [`FIEMAP_EXTENT_LAST`], or the extents reach `size`.
///
/// # Errors
///
/// * `page`'s, or a page that doesn't get past where the one before it
///   ended (a file system that answers wrongly, which would loop forever).
pub(super) fn extents_leave_gap(
    size: u64,
    mut page: impl FnMut(u64) -> io::Result<Vec<Extent>>,
) -> io::Result<bool> {
    // The extents seen so far cover [0, covered).
    let mut covered = 0_u64;
    let mut start = 0_u64;
    loop {
        let extents = page(start)?;
        let Some(last) = extents.last() else {
            break;
        };
        for e in &extents {
            if e.logical > covered {
                return Ok(true);
            }
            covered = covered.max(e.logical.saturating_add(e.length));
            if covered >= size {
                return Ok(false);
            }
        }
        if last.flags & FIEMAP_EXTENT_LAST != 0 {
            break;
        }
        let next = last.logical.saturating_add(last.length);
        if next <= start {
            return Err(io::Error::other(format!(
                "FIEMAP: no extent past {start} of {size}"
            )));
        }
        start = next;
    }
    Ok(covered < size)
}

/// Extents asked for per `FIEMAP` call.
#[cfg(any(target_os = "linux", target_os = "android"))]
const PAGE: usize = 128;

/// `struct fiemap_extent` of `<linux/fiemap.h>`.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(clippy::struct_field_names)]
struct FiemapExtent {
    fe_logical: u64,
    fe_physical: u64,
    fe_length: u64,
    fe_reserved64: [u64; 2],
    fe_flags: u32,
    fe_reserved: [u32; 3],
}

/// `struct fiemap` of `<linux/fiemap.h>`, with room for [`PAGE`] extents.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[repr(C)]
#[allow(clippy::struct_field_names)]
struct Fiemap {
    fm_start: u64,
    fm_length: u64,
    fm_flags: u32,
    fm_mapped_extents: u32,
    fm_extent_count: u32,
    fm_reserved: u32,
    fm_extents: [FiemapExtent; PAGE],
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const _: () = assert!(size_of::<FiemapExtent>() == 56);
#[cfg(any(target_os = "linux", target_os = "android"))]
const _: () = assert!(std::mem::offset_of!(Fiemap, fm_extents) == 32);

/// `FS_IOC_FIEMAP`, `_IOWR('f', 11, struct fiemap)` with the 32-byte
/// `struct fiemap` header: the same number on every Linux architecture
/// (those with 3 direction bits put read and write in the same two top
/// bits). As C passes it: an `int` on musl and Android, where it is
/// negative.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[allow(clippy::cast_possible_wrap, clippy::cast_lossless)]
const FS_IOC_FIEMAP: libc::Ioctl = 0xc020_660b_u32 as libc::Ioctl;

/// Whether the extents of the regular file `f`, of `size` bytes, leave a
/// gap before its end ([`extents_leave_gap`]), by `FS_IOC_FIEMAP` without
/// `FIEMAP_FLAG_SYNC`.
///
/// # Errors
///
/// * The ioctl's (`EOPNOTSUPP`, `ENOTTY`, `EINVAL`, ...), or
///   [`extents_leave_gap`]'s.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn has_gap(f: &std::fs::File, size: u64) -> io::Result<bool> {
    extents_leave_gap(size, |start| {
        fiemap_page(f, start, size.saturating_sub(start))
    })
}

/// One `FS_IOC_FIEMAP` call: the extents of `f` over `[start, start + len)`,
/// at most [`PAGE`] of them. Asked again where a signal interrupted it
/// (`EINTR`), as BackOtter's restic does.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[allow(unsafe_code)]
fn fiemap_page(f: &std::fs::File, start: u64, len: u64) -> io::Result<Vec<Extent>> {
    use std::os::fd::AsRawFd;

    let mut fm = Box::new(Fiemap {
        fm_start: start,
        fm_length: len,
        fm_flags: 0,
        fm_mapped_extents: 0,
        fm_extent_count: u32::try_from(PAGE).unwrap_or(u32::MAX),
        fm_reserved: 0,
        fm_extents: [FiemapExtent::default(); PAGE],
    });
    loop {
        // The ioctl writes these back: asked again as at first.
        fm.fm_flags = 0;
        fm.fm_mapped_extents = 0;
        // SAFETY: f is an open file, and fm a struct fiemap with room for
        // fm_extent_count extents, which FS_IOC_FIEMAP reads and writes.
        if unsafe { libc::ioctl(f.as_raw_fd(), FS_IOC_FIEMAP, &raw mut *fm) } >= 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    let mapped = usize::try_from(fm.fm_mapped_extents).map_or(PAGE, |n| n.min(PAGE));
    Ok(fm.fm_extents[..mapped]
        .iter()
        .map(|e| Extent {
            logical: e.fe_logical,
            length: e.fe_length,
            flags: e.fe_flags,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: u64 = 4096;
    const UNWRITTEN: u32 = 0x800;
    const DELALLOC: u32 = 0x4;

    fn ext(logical: u64, length: u64, flags: u32) -> Extent {
        Extent {
            logical,
            length,
            flags,
        }
    }

    /// The extents in pages of `per_page`, as the ioctl gives them: those
    /// that end past `start`, the last of the file flagged.
    fn paged(
        extents: &[Extent],
        per_page: usize,
    ) -> impl FnMut(u64) -> io::Result<Vec<Extent>> + '_ {
        move |start| {
            Ok(extents
                .iter()
                .filter(|e| e.logical + e.length > start)
                .take(per_page)
                .copied()
                .collect())
        }
    }

    #[test]
    fn gaps_in_extent_lists() {
        const L: u32 = FIEMAP_EXTENT_LAST;
        for (name, size, extents, want) in [
            (
                "one extent over all",
                10 * K,
                vec![ext(0, 10 * K, L)],
                false,
            ),
            (
                "last block part used",
                10 * K - 100,
                vec![ext(0, 10 * K, L)],
                false,
            ),
            ("gap at start", 10 * K, vec![ext(K, 9 * K, L)], true),
            (
                "gap in the middle",
                10 * K,
                vec![ext(0, 4 * K, 0), ext(5 * K, 5 * K, L)],
                true,
            ),
            ("gap at the tail", 10 * K, vec![ext(0, 9 * K, L)], true),
            ("no extents", 10 * K, vec![], true),
            (
                "adjacent extents",
                10 * K,
                vec![ext(0, 4 * K, 0), ext(4 * K, 6 * K, L)],
                false,
            ),
            (
                "unwritten extents cover",
                10 * K,
                vec![
                    ext(0, K, 0),
                    ext(K, 8 * K, UNWRITTEN),
                    ext(9 * K, K, UNWRITTEN | L),
                ],
                false,
            ),
            (
                "unwritten all over (preallocated)",
                10 * K,
                vec![ext(0, 10 * K, UNWRITTEN | L)],
                false,
            ),
            (
                "delalloc covers",
                10 * K,
                vec![ext(0, 2 * K, 0), ext(2 * K, 8 * K, DELALLOC | L)],
                false,
            ),
            (
                "unwritten, then a gap",
                10 * K,
                vec![ext(0, 3 * K, UNWRITTEN), ext(4 * K, 6 * K, L)],
                true,
            ),
            (
                "preallocated past the end",
                10 * K,
                vec![ext(0, 64 * K, UNWRITTEN | L)],
                false,
            ),
            (
                "overlapping extents",
                10 * K,
                vec![ext(0, 6 * K, 0), ext(2 * K, 2 * K, 0), ext(6 * K, 4 * K, L)],
                false,
            ),
        ] {
            for per_page in [1, 2, 128] {
                assert_eq!(
                    extents_leave_gap(size, paged(&extents, per_page)).unwrap(),
                    want,
                    "{name}, {per_page} a page"
                );
            }
        }
    }

    /// Many extents over many pages: the loop asks from where the last
    /// page ended, and finds a gap in a late page, or none.
    #[test]
    fn gaps_over_many_pages() {
        let n = 1000;
        let mut dense: Vec<Extent> = (0..n).map(|i| ext(i * K, K, 0)).collect();
        dense.last_mut().unwrap().flags = FIEMAP_EXTENT_LAST;
        let size = n * K;
        for per_page in [1, 7, 128] {
            let mut asked = Vec::new();
            let mut page = paged(&dense, per_page);
            assert!(
                !extents_leave_gap(size, |start| {
                    asked.push(start);
                    page(start)
                })
                .unwrap()
            );
            let pages = usize::try_from(n).unwrap().div_ceil(per_page);
            assert_eq!(asked.len(), pages, "{per_page} a page");
            assert!(asked.windows(2).all(|w| w[0] < w[1]));
        }

        // A gap in the 900th extent's place.
        let mut holed = dense.clone();
        holed[900].logical += 1;
        holed[900].length -= 1;
        for per_page in [1, 7, 128] {
            assert!(extents_leave_gap(size, paged(&holed, per_page)).unwrap());
        }

        // The tail missing, no extent flagged last: the empty page past
        // the last ends it.
        let mut short: Vec<Extent> = dense[..usize::try_from(n).unwrap() - 3].to_vec();
        short.last_mut().unwrap().flags = 0;
        for per_page in [1, 7, 128] {
            assert!(extents_leave_gap(size, paged(&short, per_page)).unwrap());
        }
    }

    /// A page that doesn't get anywhere is an error, not a loop; and the
    /// ioctl's error comes through.
    #[test]
    fn gap_errors() {
        let stuck = |_start: u64| Ok(vec![ext(0, 0, 0)]);
        assert!(extents_leave_gap(10 * K, stuck).is_err());
        let fails = |_start: u64| Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        assert_eq!(
            extents_leave_gap(10 * K, fails).unwrap_err().raw_os_error(),
            Some(libc::EOPNOTSUPP)
        );
    }
}
