//! BackOtter: `check --read-data --read-data-pack PACK...`
//! (`check_with_packs`) reads in full exactly the named packs, and no
//! other; a named pack the index or the backend lacks is an error.  The
//! packs named are those a real prune wrote (its repack), found as
//! BackOtter's bko-backup finds them: the pack list after the prune less
//! the one before it.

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
    BackupOptions, CheckOptions, ConfigOptions, Credentials, Id, KeyOptions, LimitOption, PathList,
    PruneOptions, ReadSubsetOption, Repository, RepositoryBackends, RepositoryOptions,
    repofile::{MasterKey, PackId, SnapshotFile},
};

use super::RepoOpen;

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

fn pack_id(path: &Path) -> PackId {
    let id: Id = path.file_name().unwrap().to_str().unwrap().parse().unwrap();
    PackId::from(id)
}

fn pack_path(repo: &Path, id: &PackId) -> PathBuf {
    let hex = id.to_hex();
    repo.join("data").join(&hex[..2]).join(&*hex)
}

/// Flips a byte in the middle of the pack at `path`; the returned bytes put
/// it back.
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

struct Fixture {
    _dir: TempDir,
    repo_dir: PathBuf,
    repo: RepoOpen,
    s2: SnapshotFile,
    /// The packs the prune wrote (after less before)
    new: BTreeSet<PackId>,
    /// The pack holding a.bin's data after the prune (one it wrote)
    repacked: PackId,
    /// A pack there before the prune and after it, which S2 uses
    kept: PackId,
}

/// S1 backs up a.bin and c.bin; S2, a.bin and b.bin.  S1 forgotten, the
/// prune repacks the pack holding a.bin (S2's) and c.bin (no one's).
fn fixture() -> Result<Fixture> {
    let dir = tempdir()?;
    let repo_dir = dir.path().join("repo");
    let src = dir.path().join("src");
    fs::create_dir(&src)?;
    fs::write(src.join("a.bin"), bytes(1, 200_000))?;
    fs::write(src.join("c.bin"), bytes(3, 200_000))?;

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
    fs::remove_file(src.join("c.bin"))?;
    fs::write(src.join("b.bin"), bytes(2, 200_000))?;
    let repo = repo.drop_index().to_indexed_ids()?;
    let s2 = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let repo = repo.drop_index().to_indexed()?;
    let pack_of = |repo: &Repository<_>, name: &str| -> Result<PackId> {
        let node = repo.node_from_snapshot_and_path(&s2, &src.join(name).to_string_lossy())?;
        let content = node.content.unwrap();
        Ok(repo.get_index_entry(&content[0])?.pack)
    };
    let a_before = pack_of(&repo, "a.bin")?;
    let repo = repo.drop_index();

    // the prune: S1 forgotten, c.bin's blob unused in a.bin's pack
    let before = packs(&repo_dir)?;
    repo.delete_snapshots(&[s1.id])?;
    // (no_resize: S2's small pack stays, a pack used and not rewritten)
    let prune = PruneOptions::default()
        .max_repack(LimitOption::Unlimited)
        .max_unused(LimitOption::Percentage(0))
        .no_resize(true);
    let plan = repo.prune_plan(&prune)?;
    repo.prune(&prune, plan)?;
    let after = packs(&repo_dir)?;

    let repo = repo.to_indexed()?;
    let repacked = pack_of(&repo, "a.bin")?;
    let b_pack = pack_of(&repo, "b.bin")?;
    let repo = repo.drop_index();

    let new: BTreeSet<PackId> = after.difference(&before).map(|p| pack_id(p)).collect();
    assert_ne!(repacked, a_before, "the prune repacked a.bin's blob");
    assert!(new.contains(&repacked), "after less before has it");
    assert!(
        after.contains(&pack_path(&repo_dir, &a_before)),
        "the old pack is only marked (keep_marked)"
    );
    assert!(
        !new.contains(&b_pack) && before.contains(&pack_path(&repo_dir, &b_pack)),
        "b.bin's pack is S2's backup's, kept"
    );

    Ok(Fixture {
        _dir: dir,
        repo_dir,
        repo,
        s2,
        new,
        repacked,
        kept: b_pack,
    })
}

fn opts() -> CheckOptions {
    CheckOptions::default().read_data(true)
}

/// Whether `check_with_packs` of S2 over PACKS passes, and its findings.
fn check(f: &Fixture, packs: &[PackId]) -> Result<(bool, String)> {
    let res = f.repo.check_with_packs(opts(), vec![f.s2.tree], packs)?;
    Ok((res.is_ok().is_ok(), format!("{res:?}")))
}

fn new(f: &Fixture) -> Vec<PackId> {
    f.new.iter().copied().collect()
}

#[test]
fn prune_written_packs_pass_clean() -> Result<()> {
    let f = fixture()?;
    let (ok, findings) = check(&f, &new(&f))?;
    assert!(ok, "{findings}");
    // and the whole repository
    assert!(
        f.repo
            .check_with_trees(opts(), vec![f.s2.tree])?
            .is_ok()
            .is_ok()
    );
    Ok(())
}

/// Each pack the prune wrote, damaged in turn, fails the read; the
/// repacked data pack is named in full.
#[test]
fn damaged_prune_written_pack_fails() -> Result<()> {
    let f = fixture()?;
    for id in &f.new {
        let path = pack_path(&f.repo_dir, id);
        let good = damage(&path)?;
        let (ok, findings) = check(&f, &new(&f))?;
        assert!(!ok, "{}: {findings}", id.to_hex().as_str());
        if *id == f.repacked {
            assert!(
                findings.contains(&format!("{:?}", f.repacked.into_inner())[..8]),
                "{findings}"
            );
        }
        fs::write(&path, good)?;
    }
    assert!(check(&f, &new(&f))?.0);
    Ok(())
}

/// A damaged pack that isn't named isn't read, though `read_data_subset`
/// is `all`; the whole read catches it.
#[test]
fn only_the_named_packs_are_read() -> Result<()> {
    let f = fixture()?;
    _ = damage(&pack_path(&f.repo_dir, &f.kept))?;
    let (ok, findings) = check(&f, &new(&f))?;
    assert!(ok, "the kept pack isn't read: {findings}");
    assert!(
        f.repo
            .check_with_trees(opts(), vec![f.s2.tree])?
            .is_ok()
            .is_err()
    );
    // named, it is read
    let (ok, _) = check(&f, &[f.kept])?;
    assert!(!ok);
    Ok(())
}

/// A named pack the index hasn't, or the backend hasn't, fails by its
/// whole ID.
#[test]
fn absent_named_pack_fails() -> Result<()> {
    let f = fixture()?;
    let mut packs = new(&f);

    // no such pack anywhere
    let ghost = PackId::from(Id::random());
    packs.push(ghost);
    let (ok, findings) = check(&f, &packs)?;
    assert!(!ok);
    let hex = ghost.to_hex();
    assert!(
        findings.contains(&format!("NamedPackNotInIndex {{ id_hex: \"{}\" }}", &*hex)),
        "{findings}"
    );

    // in the backend, not in the index: a copy of a pack under another ID
    let stray = PackId::from(Id::random());
    let stray_path = pack_path(&f.repo_dir, &stray);
    fs::create_dir_all(stray_path.parent().unwrap())?;
    _ = fs::copy(pack_path(&f.repo_dir, &f.kept), &stray_path)?;
    let (ok, findings) = check(&f, &[f.repacked, stray])?;
    assert!(!ok);
    assert!(findings.contains(&*stray.to_hex()), "{findings}");
    fs::remove_file(&stray_path)?;

    // in the index, not in the backend
    let path = pack_path(&f.repo_dir, &f.repacked);
    let good = fs::read(&path)?;
    fs::remove_file(&path)?;
    let (ok, findings) = check(&f, &new(&f))?;
    assert!(!ok);
    assert!(
        findings.contains(&format!(
            "NamedPackNotInBackend {{ id_hex: \"{}\" }}",
            &*f.repacked.to_hex()
        )),
        "{findings}"
    );
    fs::write(&path, good)?;
    assert!(check(&f, &new(&f))?.0);
    Ok(())
}

/// Options that would choose other packs, or none named: refused.
#[test]
fn refusals() -> Result<()> {
    let f = fixture()?;
    let trees = || vec![f.s2.tree];
    let packs = new(&f);
    let refused = |o: CheckOptions, p: &[PackId]| f.repo.check_with_packs(o, trees(), p).is_err();
    assert!(refused(CheckOptions::default(), &packs));
    assert!(refused(opts().read_data_new(true), &packs));
    assert!(refused(
        opts().read_data_subset(ReadSubsetOption::IdSubSet((1, 7))),
        &packs
    ));
    assert!(refused(opts(), &[]));
    // a pack named twice is read once, and passes
    let mut twice = packs.clone();
    twice.extend(packs.iter().copied());
    assert!(check(&f, &twice)?.0);
    Ok(())
}
