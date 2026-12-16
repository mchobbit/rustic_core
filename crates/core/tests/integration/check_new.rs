//! BackOtter: `check --read-data --read-data-new` (`check_with_snapshots`)
//! reads in full the packs a snapshot uses that its parents don't, and lets
//! `--read-data-subset` choose among the others only.  Each case plants a
//! damaged pack and asks whether the check reads it.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use tempfile::{TempDir, tempdir};

use rustic_backend::LocalBackend;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, Id, KeyOptions, PathList,
    ReadSubsetOption, Repository, RepositoryBackends, RepositoryOptions,
    repofile::{MasterKey, SnapshotFile},
};

use super::RepoOpen;

/// The modulus of the `n/m` subsets the cases use: large, so a residue no
/// pack has is easy to find.
const M: u32 = 4096;

/// `len` bytes no other call with another `seed` repeats (an LCG), so each
/// file is a blob of its own that zstd can't shrink much.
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

/// The pack files in the repository at `repo`.
fn packs(repo: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut out = BTreeSet::new();
    for dir in fs::read_dir(repo.join("data"))? {
        for f in fs::read_dir(dir?.path())? {
            _ = out.insert(f?.path());
        }
    }
    Ok(out)
}

fn pack_id(path: &Path) -> Id {
    path.file_name().unwrap().to_str().unwrap().parse().unwrap()
}

/// Flips a byte in the middle of the pack at `path` (in its one blob); the
/// returned bytes put it back.
fn damage(path: &Path) -> Result<Vec<u8>> {
    let good = fs::read(path)?;
    let mut bad = good.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0x55;
    let mut perms = fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(path, perms)?;
    fs::write(path, bad)?;
    Ok(good)
}

/// A residue mod `M` that none of `ids` has: `n/M` then reads no pack but
/// those `--read-data-new` adds.
fn none_residue(ids: &BTreeSet<PathBuf>) -> u32 {
    let used: BTreeSet<u32> = ids.iter().map(|p| pack_id(p).as_u32() % M).collect();
    (0..M).find(|n| !used.contains(n)).unwrap()
}

struct Fixture {
    _dir: TempDir,
    repo_dir: PathBuf,
    repo: RepoOpen,
    s1: SnapshotFile,
    s2: SnapshotFile,
    /// The pack of a.bin's data, which S1 adds and S2 uses again
    old_pack: PathBuf,
    /// The pack of b.bin's data, which S2 adds
    new_pack: PathBuf,
    /// The packs S2's backup wrote
    s2_packs: BTreeSet<PathBuf>,
}

/// S1 backs up a.bin; S2, a.bin and b.bin, with S1 as its parent.
fn fixture() -> Result<Fixture> {
    let dir = tempdir()?;
    let repo_dir = dir.path().join("repo");
    let src = dir.path().join("src");
    fs::create_dir(&src)?;
    fs::write(src.join("a.bin"), bytes(1, 200_000))?;

    let be = LocalBackend::new(repo_dir.to_str().unwrap(), None)?;
    let be = RepositoryBackends::new(Arc::new(be), None);
    let repo = Repository::new(&RepositoryOptions::default().no_cache(true), &be)?.init(
        &Credentials::Masterkey(MasterKey::new()),
        &KeyOptions::default(),
        &ConfigOptions::default(),
    )?;
    let paths = PathList::from_iter(Some(src.clone()));
    let opts = BackupOptions::default();

    let repo = repo.to_indexed_ids()?;
    let s1 = repo.backup(&opts, &paths, SnapshotFile::default())?;
    let s1_packs = packs(&repo_dir)?;

    fs::write(src.join("b.bin"), bytes(2, 200_000))?;
    let repo = repo.drop_index().to_indexed_ids()?;
    let s2 = repo.backup(&opts, &paths, SnapshotFile::default())?;
    assert_eq!(s2.parent, Some(s1.id), "S2's backup took S1 as its parent");
    let s2_packs: BTreeSet<_> = packs(&repo_dir)?.difference(&s1_packs).cloned().collect();

    let repo = repo.drop_index().to_indexed()?;
    let data_pack = |name: &str| -> Result<PathBuf> {
        let node = repo.node_from_snapshot_and_path(&s2, &src.join(name).to_string_lossy())?;
        let content = node.content.unwrap();
        assert_eq!(content.len(), 1, "{name} is one blob");
        let pack = repo.get_index_entry(&content[0])?.pack.to_hex();
        let path = repo_dir.join("data").join(&pack[..2]).join(&*pack);
        assert!(path.is_file(), "{} is there", path.display());
        Ok(path)
    };
    let old_pack = data_pack("a.bin")?;
    let new_pack = data_pack("b.bin")?;
    assert!(s1_packs.contains(&old_pack), "S1 wrote a.bin's pack");
    assert!(s2_packs.contains(&new_pack), "S2 wrote b.bin's pack");

    Ok(Fixture {
        repo: repo.drop_index(),
        _dir: dir,
        repo_dir,
        s1,
        s2,
        old_pack,
        new_pack,
        s2_packs,
    })
}

fn opts(n: u32, new: bool) -> CheckOptions {
    CheckOptions::default()
        .read_data(true)
        .read_data_subset(ReadSubsetOption::IdSubSet((n, M)))
        .read_data_new(new)
}

/// Whether the check passes, and its findings.
fn check(
    f: &Fixture,
    snap: &SnapshotFile,
    opts: CheckOptions,
    parents: Option<&[SnapshotFile]>,
) -> Result<(bool, String)> {
    let res = f
        .repo
        .check_with_snapshots(opts, std::slice::from_ref(snap), parents)?;
    Ok((res.is_ok().is_ok(), format!("{res:?}")))
}

fn names(findings: &str, pack: &Path) -> bool {
    findings.contains(&pack_id(pack).to_hex().to_string())
}

#[test]
fn clean_repository_passes() -> Result<()> {
    let f = fixture()?;
    let n = none_residue(&packs(&f.repo_dir)?);
    assert!(check(&f, &f.s2, opts(n, true), None)?.0);
    assert!(check(&f, &f.s1, opts(n, true), None)?.0);
    assert!(check(&f, &f.s2, opts(n, false), None)?.0);
    Ok(())
}

/// A damaged pack S2 adds is read whatever the subset; without the option
/// the same subset misses it.
#[test]
fn damaged_new_pack_is_caught() -> Result<()> {
    let f = fixture()?;
    let n = none_residue(&packs(&f.repo_dir)?);
    _ = damage(&f.new_pack)?;

    let (ok, findings) = check(&f, &f.s2, opts(n, true), None)?;
    assert!(!ok, "--read-data-new catches it");
    assert!(names(&findings, &f.new_pack), "{findings}");

    let (ok, findings) = check(&f, &f.s2, opts(n, false), None)?;
    assert!(ok, "the subset alone reads no pack: {findings}");
    assert!(
        f.repo
            .check_with_trees(opts(n, false), vec![f.s2.tree])?
            .is_ok()
            .is_ok()
    );

    // a subset that takes the pack: caught with or without the option
    let hit = pack_id(&f.new_pack).as_u32() % M;
    assert!(!check(&f, &f.s2, opts(hit, false), None)?.0);
    assert!(!check(&f, &f.s2, opts(hit, true), None)?.0);
    Ok(())
}

/// Every pack S2's backup wrote is read in full, its tree packs too.
#[test]
fn every_pack_the_backup_wrote_is_read() -> Result<()> {
    let f = fixture()?;
    let n = none_residue(&packs(&f.repo_dir)?);
    for pack in &f.s2_packs {
        let good = damage(pack)?;
        let (ok, findings) = check(&f, &f.s2, opts(n, true), None)?;
        assert!(!ok, "{}: {findings}", pack.display());
        if *pack == f.new_pack {
            assert!(names(&findings, pack), "{findings}");
        }
        fs::write(pack, good)?;
    }
    assert!(check(&f, &f.s2, opts(n, true), None)?.0);
    Ok(())
}

/// A damaged pack S2 shares with S1 is read when the subset takes it, and
/// only then.
#[test]
fn damaged_old_pack_in_the_subset_is_caught() -> Result<()> {
    let f = fixture()?;
    let n = none_residue(&packs(&f.repo_dir)?);
    _ = damage(&f.old_pack)?;

    let hit = pack_id(&f.old_pack).as_u32() % M;
    let (ok, findings) = check(&f, &f.s2, opts(hit, true), None)?;
    assert!(!ok, "the subset takes it");
    assert!(names(&findings, &f.old_pack), "{findings}");

    let (ok, findings) = check(&f, &f.s2, opts(n, true), None)?;
    assert!(ok, "an old pack outside the subset isn't read: {findings}");
    Ok(())
}

/// With no parent to read over, every pack of the snapshot is new.
#[test]
fn no_parent_reads_every_pack() -> Result<()> {
    let f = fixture()?;
    let n = none_residue(&packs(&f.repo_dir)?);
    _ = damage(&f.old_pack)?;

    // S1 has no parent: a.bin's pack is its own
    let (ok, findings) = check(&f, &f.s1, opts(n, true), None)?;
    assert!(!ok && names(&findings, &f.old_pack), "{findings}");

    // parents given: none
    let (ok, findings) = check(&f, &f.s2, opts(n, true), Some(&[]))?;
    assert!(!ok && names(&findings, &f.old_pack), "{findings}");

    // parents given: S1, as recorded
    assert!(check(&f, &f.s2, opts(n, true), Some(std::slice::from_ref(&f.s1)))?.0);

    // check_with_trees knows no parents: every pack
    let res = f.repo.check_with_trees(opts(n, true), vec![f.s2.tree])?;
    assert!(res.is_ok().is_err());
    assert!(names(&format!("{res:?}"), &f.old_pack));

    // the recorded parent gone: every pack of S2
    f.repo.delete_snapshots(&[f.s1.id])?;
    let (ok, findings) = check(&f, &f.s2, opts(n, true), None)?;
    assert!(!ok && names(&findings, &f.old_pack), "{findings}");
    Ok(())
}
