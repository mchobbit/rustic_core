//! illumos ACLs, as ZFS keeps them: NFSv4-style ACEs (`ace_t` in
//! `<sys/acl.h>`), the ACL a file's mode gives it, which a backup leaves
//! out, and the rule illumos uses to call an ACL trivial. Portable, so that
//! it is tested on any system; the library calls are in `illumos.rs`.

#![cfg_attr(not(target_os = "illumos"), allow(dead_code))]

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backend::node::{Node, generic_attributes::ILLUMOS_ACL};

// a_type
const ACCESS_ALLOWED: u16 = 0x0000;
const ACCESS_DENIED: u16 = 0x0001;

// a_flags
const FILE_INHERIT: u16 = 0x0001;
const DIRECTORY_INHERIT: u16 = 0x0002;
const NO_PROPAGATE: u16 = 0x0004;
const INHERIT_ONLY: u16 = 0x0008;
const IDENTIFIER_GROUP: u16 = 0x0040;
const OWNER: u16 = 0x1000;
const GROUP: u16 = 0x2000;
const EVERYONE: u16 = 0x4000;
const TYPE_FLAGS: u16 = OWNER | GROUP | EVERYONE | IDENTIFIER_GROUP;
const INHERITANCE_FLAGS: u16 = FILE_INHERIT | DIRECTORY_INHERIT | NO_PROPAGATE | INHERIT_ONLY;

// a_access_mask
const READ_DATA: u32 = 0x0000_0001;
const WRITE_DATA: u32 = 0x0000_0002;
const APPEND_DATA: u32 = 0x0000_0004;
const READ_NAMED_ATTRS: u32 = 0x0000_0008;
const WRITE_NAMED_ATTRS: u32 = 0x0000_0010;
const EXECUTE: u32 = 0x0000_0020;
const DELETE_CHILD: u32 = 0x0000_0040;
const READ_ATTRIBUTES: u32 = 0x0000_0080;
const WRITE_ATTRIBUTES: u32 = 0x0000_0100;
const DELETE: u32 = 0x0001_0000;
const READ_ACL: u32 = 0x0002_0000;
const WRITE_ACL: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const OWNER_ONLY_ALLOWED: u32 = WRITE_OWNER | WRITE_ACL | WRITE_ATTRIBUTES | WRITE_NAMED_ATTRS;
const NEVER_DENIED_BY_MODE: u32 = READ_ACL | READ_ATTRIBUTES;

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(v: &u16) -> bool {
    *v == 0
}

/// Errors reading an ACL that mean the file system has no such ACLs, rather
/// than that reading it failed. A refusal (`EACCES` where the ACL denies the
/// user `read_acl`, `EPERM`) is not among them: such an ACL is there, and
/// whoever can't read it says so.
#[cfg(unix)]
pub(super) fn no_acls(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOSYS | libc::ENOTSUP | libc::EINVAL)
    )
}

/// One ACE of an illumos ACL (`ace_t`), as BackOtter's restic keeps it: ids
/// are numeric, as the file's owner and group are, but an ACE for a SID (an
/// ephemeral id, [`names_sid`]) has the SID too, which a restore maps to the
/// id it has there. Readers that don't know `sid` ignore it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct AceEntry {
    pub who: u32,
    pub mask: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub flags: u16,
    #[serde(rename = "type", default, skip_serializing_if = "is_zero")]
    pub ace_type: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
}

/// `MAXUID`: the uids and gids above it are ephemeral, those idmap(8) hands
/// out for SIDs (Windows users and groups, as the SMB server and ZFS keep
/// them), and only for as long as it runs: after a reboot the same SID can
/// get another one.
pub(super) const MAX_UID: u32 = 2_147_483_647;

/// `UID_NOBODY` and `GID_NOBODY`, what an id idmap can't map becomes.
pub(super) const NOBODY: u32 = 60001;

/// Whether `e` is for a user or group (`ACE_IDENTIFIER_GROUP`) that is a
/// SID: not owner@, group@ or everyone@, and an ephemeral id.
pub(super) const fn names_sid(e: &AceEntry) -> bool {
    e.flags & (OWNER | GROUP | EVERYONE) == 0 && e.who > MAX_UID
}

/// Whether `e` is for a group, rather than a user.
pub(super) const fn is_group(e: &AceEntry) -> bool {
    e.flags & IDENTIFIER_GROUP != 0
}

/// Splits a SID, such as `S-1-5-21-1111-2222-3333-1001`, at its last dash
/// into what idmap calls its prefix and its RID. The prefix itself is `S-`
/// and a digit at least (`S-1`, the revision): `S-1` alone, or `S--1`, is
/// no SID, and libidmap isn't asked about the prefix `S` or `S-`.
pub(super) fn split_sid(sid: &str) -> Option<(&str, u32)> {
    let (prefix, rid) = sid.rsplit_once('-')?;
    let revision = prefix.strip_prefix("S-")?;
    if !revision.starts_with(|c: char| c.is_ascii_digit())
        || !rid.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((prefix, rid.parse().ok()?))
}

/// `ace_trivial_common()` from illumos' `acl_common.c`, by which `ls(1)`
/// leaves the "+" off, but for its check of the owner's own rights: whether
/// an ACL has entries for owner@, group@ and everyone@ alone, and none of a
/// kind no mode gives. It can still say more than the mode does (a group
/// allowed `append_data` and not `write_data`), so a backup doesn't go by it
/// alone ([`left_out`]). An older BackOtter's did, and left such an ACL out.
pub(super) fn is_trivial(acl: &[AceEntry]) -> bool {
    for e in acl {
        let kind = e.flags & TYPE_FLAGS;
        if kind != OWNER && kind != GROUP | IDENTIFIER_GROUP && kind != EVERYONE {
            return false; // a named user or group
        }
        if e.flags & INHERITANCE_FLAGS != 0 {
            return false;
        }
        // Nobody is denied reading basic attributes or the ACL by a mode.
        if e.mask & NEVER_DENIED_BY_MODE != 0 && e.ace_type == ACCESS_DENIED {
            return false;
        }
        // A mode never grants delete, nor delete_child without write.
        if e.mask & DELETE != 0 || (e.mask & DELETE_CHILD != 0 && e.mask & WRITE_DATA == 0) {
            return false;
        }
        // Only owner@ is allowed to change the ACL, owner and attributes.
        if e.ace_type == ACCESS_ALLOWED && e.flags & OWNER == 0 && e.mask & OWNER_ONLY_ALLOWED != 0
        {
            return false;
        }
    }
    true
}

/// Whether `acl`, an `illumos.acl` a backup records now, is one an older
/// BackOtter's left out as saying no more than the mode ([`is_trivial`]),
/// so that a node without it doesn't say the file had none.
pub(super) fn was_left_out(acl: &Value) -> bool {
    Vec::<AceEntry>::deserialize(acl).is_ok_and(|acl| is_trivial(&acl))
}

/// `acl_trivial_create()` from illumos' `acl_common.c`: the trivial ACL of
/// a file (a directory, if `dir`) with the permission bits `mode`, which
/// says what the mode says and no more. It's what `acl_strip(3SEC)` and
/// `chmod A-` give a file, and ZFS a new one: owner@, group@ and everyone@
/// allowed what their bits say, before them owner@ allowed and then owner@
/// and group@ denied what a later class has and they don't. A restore
/// writes it over the ACL of a file whose node has none.
pub(super) fn trivial(mode: u32, dir: bool) -> Vec<AceEntry> {
    let read = READ_DATA;
    let write = WRITE_DATA | APPEND_DATA | if dir { DELETE_CHILD } else { 0 };
    let execute = EXECUTE;
    // The bits of one class (the owner's are shifted by 6, the group's by
    // 3) as a mask.
    let class = |shift: u32| {
        let bit = |b: u32, mask: u32| if mode >> shift & b == 0 { 0 } else { mask };
        bit(4, read) | bit(2, write) | bit(1, execute)
    };
    let (owner, group, everyone) = (class(6), class(3), class(0));
    // What the group has that everyone has not is no reason for an entry:
    // group@ comes before everyone@. What everyone has and the group hasn't
    // is denied the group, and allowed the owner first, where he has it.
    let allow0 = owner & !group & everyone;
    let deny1 = !owner & (group | everyone);
    let deny2 = !group & everyone;
    let basic = READ_ACL | READ_ATTRIBUTES | READ_NAMED_ATTRS | SYNCHRONIZE;
    let ace = |mask, flags, ace_type| AceEntry {
        who: u32::MAX,
        mask,
        flags,
        ace_type,
        sid: None,
    };
    let mut acl = Vec::with_capacity(6);
    if allow0 != 0 {
        acl.push(ace(allow0, OWNER, ACCESS_ALLOWED));
    }
    if deny1 != 0 {
        acl.push(ace(deny1, OWNER, ACCESS_DENIED));
    }
    if deny2 != 0 {
        acl.push(ace(deny2, GROUP | IDENTIFIER_GROUP, ACCESS_DENIED));
    }
    acl.push(ace(
        owner | basic | OWNER_ONLY_ALLOWED,
        OWNER,
        ACCESS_ALLOWED,
    ));
    acl.push(ace(group | basic, GROUP | IDENTIFIER_GROUP, ACCESS_ALLOWED));
    acl.push(ace(everyone | basic, EVERYONE, ACCESS_ALLOWED));
    acl
}

/// Whether `acl` is the one the permission bits `mode` give a file (a
/// directory, if `dir`), [`trivial`]'s, entry for entry. A file can have a
/// directory's too, as ZFS 2.2 on Linux gives it: `delete_child` says
/// nothing of a file. (An ACL that says the mode's rights in other entries,
/// as `OpenSolaris` gave every file, counts as another here, and is kept:
/// that costs a little space, never metadata.)
pub(super) fn given_by_mode(acl: &[AceEntry], mode: u32, dir: bool) -> bool {
    // owner@, group@ and everyone@ carry no id; don't let a file system's
    // choice of filler for it matter.
    let entry = |e: &AceEntry| (e.mask, e.flags, e.ace_type);
    let is = |dir| {
        let given = trivial(mode, dir);
        acl.iter().map(entry).eq(given.iter().map(entry))
    };
    is(dir) || !dir && is(true)
}

/// The permission bits that the trivial ACL `acl` ([`is_trivial`]) gives a
/// file, as illumos' `zfs_mode_compute()` makes them: the first entry that
/// names a right decides it, for owner@ or group@, or for everyone@, who is
/// all three classes.
fn mode_of(acl: &[AceEntry]) -> u32 {
    let (mut mode, mut seen) = (0, 0);
    for e in acl {
        let classes = match e.flags & TYPE_FLAGS {
            OWNER => 0o100,
            EVERYONE => 0o111,
            _ => 0o010,
        };
        for (mask, bit) in [(READ_DATA, 4), (WRITE_DATA, 2), (EXECUTE, 1)] {
            if e.mask & mask != 0 {
                let bits = (classes * bit) & !seen;
                seen |= bits;
                if e.ace_type == ACCESS_ALLOWED {
                    mode |= bits;
                }
            }
        }
    }
    mode
}

/// Whether a backup leaves out `acl`, that of a file (a directory, if
/// `dir`) with the permission bits `mode`, so that the restored file gets
/// the one its mode gives.
///
/// On illumos that is the ACL it had: whatever ZFS's `aclmode` and
/// `aclinherit` are, a new file has it, and one whose mode was set, unless
/// entries were added or its directory handed some down. Any other gives
/// the file its mode there, so the two always agree.
///
/// Not so in a dataset received from Linux: with `acltype=posix` ZFS builds
/// a new file's ACL there from the mode asked for, and then takes the umask
/// off the mode alone, so that a file of mode 0644 has 0666's ACL. A
/// restore, which sets the ACL after the mode, would open the file to
/// everyone. So a trivial ACL of another mode is left out, too, as an older
/// BackOtter's backup left out every trivial one.
pub(super) fn left_out(acl: &[AceEntry], mode: u32, dir: bool) -> bool {
    given_by_mode(acl, mode, dir) || is_trivial(acl) && mode_of(acl) != mode & 0o777
}

/// `acl`, that of a file (a directory, if `dir`) or an extended attribute
/// with the permission bits `mode`, as a backup records it: none if it is
/// [`left_out`], else with the SIDs of its entries, which `name_sids` finds.
pub(super) fn recorded(
    mut acl: Vec<AceEntry>,
    mode: u32,
    dir: bool,
    name_sids: impl FnOnce(&mut [AceEntry]),
) -> Vec<AceEntry> {
    if left_out(&acl, mode, dir) {
        return Vec::new();
    }
    name_sids(&mut acl);
    acl
}

/// Records `acl`, that of `node`'s file, as its `illumos.acl`, unless a
/// backup leaves it out ([`recorded`]).
///
/// # Errors
///
/// * If it can't be made JSON.
pub(super) fn record(
    node: &mut Node,
    acl: Vec<AceEntry>,
    name_sids: impl FnOnce(&mut [AceEntry]),
) -> serde_json::Result<()> {
    let mode = node.meta.mode.unwrap_or_default();
    let acl = recorded(acl, mode, node.is_dir(), name_sids);
    if acl.is_empty() {
        return Ok(());
    }
    node.meta.generic_attributes.set(ILLUMOS_ACL, &acl)
}

/// The ACL a restore gives a file (a directory, if `dir`) that has `acl`, and
/// had none in the snapshot, before `chmod(2)` gives it the permission bits
/// `mode`. None if `acl` is one that a mode gives, this or another: that one
/// `chmod(2)` replaces whole, whatever ZFS's `aclmode` is.
///
/// Any other can't be left to it. Under `passthrough` and `groupmask` it
/// keeps the entries that name a user or group, or are inheritable. Under
/// `restricted` it fails for a file with those, and for one whose owner@ is
/// denied a right of [`OWNER_ONLY_ALLOWED`] or isn't given it, which
/// [`is_trivial`] doesn't look at.
///
/// It is the ACL `mode` gives, with the owner's read and write (a directory's
/// search, too) added until then: the restore may still need them.
pub(super) fn before_chmod(acl: &[AceEntry], mode: u32, dir: bool) -> Option<Vec<AceEntry>> {
    // One that a mode gives is that of the mode it says, no other.
    if acl.is_empty() || given_by_mode(acl, mode_of(acl), dir) {
        return None;
    }
    Some(trivial(mode | if dir { 0o700 } else { 0o600 }, dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backend::node::{Metadata, NodeType},
        crypto::hasher::hash,
    };

    /// Only a file system without ACLs is passed over: an ACL that may not be
    /// read is an error, not "no ACL".
    #[test]
    #[cfg(unix)]
    fn a_refused_acl_read_is_an_error() {
        let no_acls = |code| no_acls(&std::io::Error::from_raw_os_error(code));
        for code in [libc::ENOSYS, libc::ENOTSUP, libc::EINVAL] {
            assert!(no_acls(code), "{code}");
        }
        for code in [libc::EACCES, libc::EPERM, libc::EIO] {
            assert!(!no_acls(code), "{code}");
        }
    }

    /// ForkAudit1 G5-02: the trivial ACL of a mode, as illumos'
    /// `acl_trivial_create()` builds it (`ls -V` of new files on OmniOS).
    #[test]
    fn trivial_of_modes() {
        let ace = |mask, flags, ace_type| AceEntry {
            who: u32::MAX,
            mask,
            flags,
            ace_type,
            sid: None,
        };
        let group = GROUP | IDENTIFIER_GROUP;
        // rw-p--aARWcCos, r-----a-R-c--s, r-----a-R-c--s
        assert_eq!(
            trivial(0o644, false),
            [
                ace(0x001e_019f, OWNER, ACCESS_ALLOWED),
                ace(0x0012_0089, group, ACCESS_ALLOWED),
                ace(0x0012_0089, EVERYONE, ACCESS_ALLOWED),
            ]
        );
        assert_eq!(
            trivial(0o600, false),
            [
                ace(0x001e_019f, OWNER, ACCESS_ALLOWED),
                ace(0x0012_0088, group, ACCESS_ALLOWED),
                ace(0x0012_0088, EVERYONE, ACCESS_ALLOWED),
            ]
        );
        // A directory's write is add_file, add_subdirectory and delete_child.
        assert_eq!(
            trivial(0o755, true),
            [
                ace(0x001e_01ff, OWNER, ACCESS_ALLOWED),
                ace(0x0012_00a9, group, ACCESS_ALLOWED),
                ace(0x0012_00a9, EVERYONE, ACCESS_ALLOWED),
            ]
        );
        // The group has less than everyone: denied first. The owner has
        // what the group lacks: allowed before that.
        assert_eq!(
            trivial(0o604, false),
            [
                ace(READ_DATA, OWNER, ACCESS_ALLOWED),
                ace(READ_DATA, group, ACCESS_DENIED),
                ace(0x001e_019f, OWNER, ACCESS_ALLOWED),
                ace(0x0012_0088, group, ACCESS_ALLOWED),
                ace(0x0012_0089, EVERYONE, ACCESS_ALLOWED),
            ]
        );
        // The owner has less than the others: denied.
        assert_eq!(
            trivial(0o077, false),
            [
                ace(
                    READ_DATA | WRITE_DATA | APPEND_DATA | EXECUTE,
                    OWNER,
                    ACCESS_DENIED
                ),
                ace(0x001e_0198, OWNER, ACCESS_ALLOWED),
                ace(0x0012_00af, group, ACCESS_ALLOWED),
                ace(0x0012_00af, EVERYONE, ACCESS_ALLOWED),
            ]
        );
        assert_eq!(trivial(0o206, false).len(), 6);
        // The setuid, setgid and sticky bits and the file's type say nothing.
        assert_eq!(trivial(0o104_755, false), trivial(0o755, false));
        // A file with one has no `illumos.acl` in its next backup, though it
        // be a directory's or another mode's, and a restore that finds one
        // leaves it (`is_trivial`).
        for mode in 0..0o10_000 {
            for dir in [false, true] {
                let acl = trivial(mode, dir);
                assert!(given_by_mode(&acl, mode, dir), "{mode:o} {dir}");
                assert!(given_by_mode(&acl, mode, false), "{mode:o} {dir}");
                assert_eq!(mode_of(&acl), mode & 0o777, "{dir}");
                assert!(left_out(&acl, mode ^ 0o022, dir), "{mode:o} {dir}");
                assert!(is_trivial(&acl), "{mode:o} {dir}");
            }
        }
        // The ACL of every mode, for a file and then a directory, a line of
        // JSON each: BackOtter's restic (`TestACETrivialACL`) has the same.
        let lines: String = (0..0o1000)
            .flat_map(|mode| [trivial(mode, false), trivial(mode, true)])
            .map(|acl| serde_json::to_string(&acl).unwrap() + "\n")
            .collect();
        assert_eq!(
            hash(lines.as_bytes()).to_hex().as_str(),
            "0ece452bcb57c318f2e51ef0398807c667fa6f6b7c34e5f6abf71272aaf4545e"
        );
    }

    /// The modes of ACLs of three entries that each allow or deny owner@,
    /// group@ or everyone@ some of read, write and execute, a line each: as
    /// illumos' own `zfs_mode_compute()` makes them, compiled, and as
    /// BackOtter's restic does (`TestACEMode`).
    #[test]
    fn modes_of_acls() {
        use std::io::Write as _;
        let mut entries = Vec::new();
        for flags in [OWNER, GROUP | IDENTIFIER_GROUP, EVERYONE] {
            for ace_type in [ACCESS_ALLOWED, ACCESS_DENIED] {
                for rights in 0..8 {
                    let right = |bit, mask| if rights & bit == 0 { 0 } else { mask };
                    entries.push(AceEntry {
                        mask: right(4, READ_DATA) | right(2, WRITE_DATA) | right(1, EXECUTE),
                        flags,
                        ace_type,
                        ..AceEntry::default()
                    });
                }
            }
        }
        let mut lines = Vec::new();
        for a in &entries {
            for b in &entries {
                for c in &entries {
                    let mode = mode_of(&[a.clone(), b.clone(), c.clone()]);
                    writeln!(lines, "{mode:o}").unwrap();
                }
            }
        }
        assert_eq!(
            hash(&lines).to_hex().as_str(),
            "6d56f813aac0ee0027c1994b89beb2ec6c67f304d335206348eca31102130177"
        );
    }

    #[test]
    fn trivial_acls() {
        // What ls -V shows ZFS on illumos giving a new 0644 file.
        let (read, write) = (0x1, 0x2 | 0x4); // read_data; write_data, append_data
        let attrs = READ_ATTRIBUTES | 0x8 | READ_ACL | 0x0010_0000;
        let ace = |who, mask, flags, ace_type| AceEntry {
            who,
            mask,
            flags,
            ace_type,
            sid: None,
        };
        let trivial = vec![
            ace(
                0xffff_ffff,
                read | write
                    | attrs
                    | WRITE_ATTRIBUTES
                    | WRITE_NAMED_ATTRS
                    | WRITE_ACL
                    | WRITE_OWNER,
                OWNER,
                ACCESS_ALLOWED,
            ),
            ace(
                0xffff_ffff,
                read | attrs,
                GROUP | IDENTIFIER_GROUP,
                ACCESS_ALLOWED,
            ),
            ace(0xffff_ffff, read | attrs, EVERYONE, ACCESS_ALLOWED),
        ];
        assert!(
            is_trivial(&trivial),
            "ZFS's trivial ACL for 0644 not trivial"
        );

        let mut named = vec![ace(60001, read, 0, ACCESS_ALLOWED)];
        named.extend(trivial.iter().cloned());
        assert!(!is_trivial(&named), "ACL with a named user is trivial");

        let mut deny = vec![ace(10, read, IDENTIFIER_GROUP, ACCESS_DENIED)];
        deny.extend(trivial.iter().cloned());
        assert!(
            !is_trivial(&deny),
            "ACL with a named group's deny entry is trivial"
        );

        let mut inherit = trivial.clone();
        inherit[2].flags |= FILE_INHERIT;
        assert!(
            !is_trivial(&inherit),
            "ACL with an inheritable entry is trivial"
        );

        let mut write_acl = trivial;
        write_acl[2].mask |= WRITE_ACL;
        assert!(
            !is_trivial(&write_acl),
            "everyone@ allowed write_acl is trivial"
        );
    }

    /// ACLs, each with its file's mode: whether a backup keeps it ("kept"),
    /// and whether one left it out before QA 33 all the same ("lost"). The
    /// table is in BackOtter's restic too (`illumosACLs`), since both record
    /// the same for a file.
    const ACLS: &str = r#"[{"what":"a new file","mode":"0644","acl":[
  {"who":4294967295,"mask":1966495,"flags":4096},
  {"who":4294967295,"mask":1179785,"flags":8256},
  {"who":4294967295,"mask":1179785,"flags":16384}]},
{"what":"a new directory","mode":"0755","dir":true,"acl":[
  {"who":4294967295,"mask":1966591,"flags":4096},
  {"who":4294967295,"mask":1179817,"flags":8256},
  {"who":4294967295,"mask":1179817,"flags":16384}]},
{"what":"a set-user-ID program","mode":"4755","acl":[
  {"who":4294967295,"mask":1966527,"flags":4096},
  {"who":4294967295,"mask":1179817,"flags":8256},
  {"who":4294967295,"mask":1179817,"flags":16384}]},
{"what":"a sticky directory","mode":"1777","dir":true,"acl":[
  {"who":4294967295,"mask":1966591,"flags":4096},
  {"who":4294967295,"mask":1179887,"flags":8256},
  {"who":4294967295,"mask":1179887,"flags":16384}]},
{"what":"a file its group may read less of than everyone","mode":"0604","acl":[
  {"who":4294967295,"mask":1,"flags":4096},
  {"who":4294967295,"mask":1,"flags":8256,"type":1},
  {"who":4294967295,"mask":1966495,"flags":4096},
  {"who":4294967295,"mask":1179784,"flags":8256},
  {"who":4294967295,"mask":1179785,"flags":16384}]},
{"what":"a new file, the ids of owner@, group@ and everyone@ not -1","mode":"0644","acl":[
  {"who":0,"mask":1966495,"flags":4096},
  {"who":0,"mask":1179785,"flags":8256},
  {"who":0,"mask":1179785,"flags":16384}]},
{"what":"a file made 0666 under umask 022 on Linux, with acltype=posix","mode":"0644","acl":[
  {"who":4294967295,"mask":1966495,"flags":4096},
  {"who":4294967295,"mask":1179791,"flags":8256},
  {"who":4294967295,"mask":1179791,"flags":16384}]},
{"what":"a directory made 0777 there","mode":"0755","dir":true,"acl":[
  {"who":4294967295,"mask":1966591,"flags":4096},
  {"who":4294967295,"mask":1179887,"flags":8256},
  {"who":4294967295,"mask":1179887,"flags":16384}]},
{"what":"a file made 0666 there by ZFS 2.2, which gives it a directory's entries","mode":"0644","acl":[
  {"who":4294967295,"mask":1966559,"flags":4096},
  {"who":4294967295,"mask":1179855,"flags":8256},
  {"who":4294967295,"mask":1179855,"flags":16384}]},
{"what":"a file made by ZFS 2.2 on Linux, with acltype=off","mode":"0644","acl":[
  {"who":4294967295,"mask":1966559,"flags":4096},
  {"who":4294967295,"mask":1179785,"flags":8256},
  {"who":4294967295,"mask":1179785,"flags":16384}]},
{"what":"a file made 0666 there in a directory that hands an entry down","mode":"0644","acl":[
  {"who":4294967295,"mask":1179785,"flags":8384},
  {"who":4294967295,"mask":1966495,"flags":4096},
  {"who":4294967295,"mask":1179791,"flags":8256},
  {"who":4294967295,"mask":1179791,"flags":16384}]},
{"what":"a log its group may only append to","mode":"0640","kept":true,"lost":true,"acl":[
  {"who":4294967295,"mask":1966495,"flags":4096},
  {"who":4294967295,"mask":1179789,"flags":8256},
  {"who":4294967295,"mask":1179784,"flags":16384}]},
{"what":"a directory its group may add files to, but not delete from","mode":"0770","dir":true,"kept":true,"lost":true,"acl":[
  {"who":4294967295,"mask":1966591,"flags":4096},
  {"who":4294967295,"mask":1179819,"flags":8256},
  {"who":4294967295,"mask":1179784,"flags":16384}]},
{"what":"a file with an entry for owner@ alone","mode":"0600","kept":true,"lost":true,"acl":[
  {"who":4294967295,"mask":1966495,"flags":4096}]},
{"what":"a file whose owner may not change its ACL","mode":"0644","kept":true,"lost":true,"acl":[
  {"who":4294967295,"mask":262144,"flags":4096,"type":1},
  {"who":4294967295,"mask":1966495,"flags":4096},
  {"who":4294967295,"mask":1179785,"flags":8256},
  {"who":4294967295,"mask":1179785,"flags":16384}]},
{"what":"a file whose owner isn't given write_owner","mode":"0644","kept":true,"lost":true,"acl":[
  {"who":4294967295,"mask":1442207,"flags":4096},
  {"who":4294967295,"mask":1179785,"flags":8256},
  {"who":4294967295,"mask":1179785,"flags":16384}]},
{"what":"a file whose entries its directory handed down","mode":"0644","kept":true,"lost":true,"acl":[
  {"who":4294967295,"mask":1966495,"flags":4224},
  {"who":4294967295,"mask":1179785,"flags":8384},
  {"who":4294967295,"mask":1179785,"flags":16512}]},
{"what":"a directory made before write implied delete_child","mode":"0755","dir":true,"kept":true,"lost":true,"acl":[
  {"who":4294967295,"mask":1966527,"flags":4096},
  {"who":4294967295,"mask":1179817,"flags":8256},
  {"who":4294967295,"mask":1179817,"flags":16384}]},
{"what":"a file with the six entries OpenSolaris gave one","mode":"0644","kept":true,"lost":true,"acl":[
  {"who":4294967295,"mask":32,"flags":4096,"type":1},
  {"who":4294967295,"mask":786711,"flags":4096},
  {"who":4294967295,"mask":38,"flags":8256,"type":1},
  {"who":4294967295,"mask":1,"flags":8256},
  {"who":4294967295,"mask":786742,"flags":16384,"type":1},
  {"who":4294967295,"mask":1179785,"flags":16384}]},
{"what":"a file user 60001 may read","mode":"0640","kept":true,"acl":[
  {"who":60001,"mask":1},
  {"who":4294967295,"mask":1966495,"flags":4096},
  {"who":4294967295,"mask":1179785,"flags":8256},
  {"who":4294967295,"mask":1179784,"flags":16384}]},
{"what":"a directory that hands entries down","mode":"0755","dir":true,"kept":true,"acl":[
  {"who":4294967295,"mask":1966591,"flags":4096},
  {"who":4294967295,"mask":1179817,"flags":8256},
  {"who":4294967295,"mask":1179817,"flags":16387}]}]"#;

    /// QA 33: what a backup records of each of [`ACLS`], in its file's node
    /// and as an extended attribute's: nothing of the one its mode gives, or
    /// of a trivial one of another mode, which a restore would give the
    /// file; any other whole, with its SIDs. Before, it left out any that
    /// `is_trivial` calls so, and a restore gave the file the mode's: the
    /// group of a log it may only append to could no longer append.
    #[test]
    fn acls_as_a_backup_records_them() {
        #[derive(Deserialize)]
        struct Example {
            what: String,
            mode: String,
            #[serde(default)]
            dir: bool,
            #[serde(default)]
            kept: bool,
            #[serde(default)]
            lost: bool,
            acl: Vec<AceEntry>,
        }
        let examples: Vec<Example> = serde_json::from_str(ACLS).unwrap();
        assert_eq!(examples.len(), 21);
        let name_sids = |acl: &mut [AceEntry]| {
            for e in acl {
                e.sid = Some(format!("S-1-5-{}", e.mask));
            }
        };
        for e in examples {
            assert_eq!(!is_trivial(&e.acl), e.kept && !e.lost, "{}", e.what);
            let mode = u32::from_str_radix(&e.mode, 8).unwrap();
            let mut want = if e.kept { e.acl.clone() } else { Vec::new() };
            name_sids(&mut want);

            let meta = Metadata {
                mode: Some(mode),
                ..Metadata::default()
            };
            let kind = if e.dir { NodeType::Dir } else { NodeType::File };
            let mut node = Node::new_node("f".as_ref(), kind, meta);
            record(&mut node, e.acl.clone(), name_sids).unwrap();
            let got = node.meta.generic_attributes.get(ILLUMOS_ACL);
            let got: Option<Vec<AceEntry>> = got.map(Result::unwrap);
            assert_eq!(got.is_some(), e.kept, "{}", e.what);
            assert_eq!(got.unwrap_or_default(), want, "{}", e.what);

            if !e.dir {
                let got = recorded(e.acl, mode, false, name_sids);
                assert_eq!(got, want, "{}", e.what);
            }
        }
    }

    /// QA 33: what a file with each of [`ACLS`] gets before `chmod(2)`, where
    /// the snapshot's had none: the ACL its new mode gives, unless it has some
    /// mode's own, which `chmod(2)` replaces whole. Before, one whose owner@
    /// is denied `write_acl`, or isn't given `write_owner`, was left to
    /// `chmod(2)`, as `is_trivial` doesn't look at that: under
    /// `aclmode=restricted` it failed, and the ACL stayed, on every restore.
    #[test]
    fn acls_off_before_chmod() {
        #[derive(Deserialize)]
        struct Example {
            what: String,
            #[serde(default)]
            dir: bool,
            #[serde(default)]
            kept: bool,
            acl: Vec<AceEntry>,
        }
        let examples: Vec<Example> = serde_json::from_str(ACLS).unwrap();
        // All of illumos' `ace_trivial_common()`: `chmod(2)` under `restricted`
        // works on a file whose ACL passes.
        let chmod_works = |acl: &[AceEntry]| {
            let owners = |ace_type| {
                acl.iter()
                    .filter(|e| e.flags & OWNER != 0 && e.ace_type == ace_type)
                    .fold(0, |mask, e| mask | e.mask)
                    & OWNER_ONLY_ALLOWED
            };
            is_trivial(acl)
                && owners(ACCESS_DENIED) == 0
                && owners(ACCESS_ALLOWED) == OWNER_ONLY_ALLOWED
        };
        let refused: Vec<_> = examples
            .iter()
            .filter(|e| {
                let acl = before_chmod(&e.acl, 0o644, e.dir);
                !chmod_works(acl.as_deref().unwrap_or(&e.acl))
            })
            .map(|e| e.what.as_str())
            .collect();
        assert!(refused.is_empty(), "chmod(2) fails for {refused:#?}");

        for e in &examples {
            let a_modes = (0..0o1000).any(|mode| given_by_mode(&e.acl, mode, e.dir));
            // The owner can still read and write it, until `chmod(2)`.
            let want = (!a_modes).then(|| trivial(if e.dir { 0o740 } else { 0o640 }, e.dir));
            assert_eq!(before_chmod(&e.acl, 0o440, e.dir), want, "{}", e.what);
            // What a backup records now, `--exact` counts as a difference.
            assert!(want.is_some() || !e.kept, "{}", e.what);
        }
        for mode in 0..0o1000 {
            for (acl_dir, dir) in [(false, false), (true, true), (true, false)] {
                let acl = trivial(mode, acl_dir);
                assert!(chmod_works(&acl), "{mode:o} {acl_dir}");
                assert_eq!(before_chmod(&acl, 0o644, dir), None, "{mode:o} {dir}");
            }
        }
        // UFS gives no entries.
        assert_eq!(before_chmod(&[], 0o644, false), None);
    }

    #[test]
    fn ace_sid_json() {
        // An entry as a reader without "sid" (rustic-bko before it) has it.
        #[derive(Deserialize)]
        struct OldAceEntry {
            who: u32,
            #[serde(default)]
            flags: u16,
        }

        // The ACL of a file with usersid: and groupsid: entries (ls -V), as
        // illumos.acl keeps it.
        let sid = |s: &str| Some(s.to_string());
        let entries = vec![
            AceEntry {
                who: 2_147_483_650,
                mask: 1,
                sid: sid("S-1-5-21-1111-2222-3333-1004"),
                ..AceEntry::default()
            },
            AceEntry {
                who: 2_147_483_651,
                mask: 2,
                flags: IDENTIFIER_GROUP,
                ace_type: ACCESS_DENIED,
                sid: sid("S-1-5-21-1111-2222-3333-1005"),
            },
            AceEntry {
                who: 0xffff_ffff,
                mask: 0x001e_019f,
                flags: OWNER,
                ..AceEntry::default()
            },
            AceEntry {
                who: 60001,
                mask: 1,
                ..AceEntry::default()
            },
        ];
        let want = concat!(
            r#"[{"who":2147483650,"mask":1,"sid":"S-1-5-21-1111-2222-3333-1004"},"#,
            r#"{"who":2147483651,"mask":2,"flags":64,"type":1,"sid":"S-1-5-21-1111-2222-3333-1005"},"#,
            r#"{"who":4294967295,"mask":1966495,"flags":4096},{"who":60001,"mask":1}]"#
        );
        let json = serde_json::to_string(&entries).unwrap();
        assert_eq!(json, want);
        assert_eq!(
            serde_json::from_str::<Vec<AceEntry>>(&json).unwrap(),
            entries
        );

        // A reader without "sid" gets the numbers.
        let old: Vec<OldAceEntry> = serde_json::from_str(&json).unwrap();
        assert_eq!(old.len(), 4);
        assert_eq!(
            (old[1].who, old[1].flags),
            (2_147_483_651, IDENTIFIER_GROUP)
        );

        // Which entries get a SID: ephemeral ids, not owner@, group@ or
        // everyone@ (whose who is -1).
        let named: Vec<_> = entries.iter().map(names_sid).collect();
        assert_eq!(named, [true, true, false, false]);
        assert!(is_group(&entries[1]) && !is_group(&entries[0]));
        let group = AceEntry {
            who: 0xffff_ffff,
            flags: GROUP | IDENTIFIER_GROUP,
            ..AceEntry::default()
        };
        assert!(!names_sid(&group), "group@ names a SID");
        let max = AceEntry {
            who: MAX_UID,
            ..AceEntry::default()
        };
        assert!(!names_sid(&max), "MAXUID names a SID");
    }

    #[test]
    fn split_sids() {
        assert_eq!(
            split_sid("S-1-5-21-1111-2222-3333-1001"),
            Some(("S-1-5-21-1111-2222-3333", 1001))
        );
        assert_eq!(split_sid("S-1-5-32-544"), Some(("S-1-5-32", 544)));
        for sid in [
            "",
            "S",
            "1001",
            "-1001",
            "S-1-5-21-",
            "S-1-5-21-x",
            "S-1-5-21-+5",
            "S-1-5-21-4294967296",
            "X-1-5-1",
            // ForkAudit1 G5-09: the prefix must be a SID's too, not `S` or
            // `S-` (these split as ("S", 1) and ("S-", 1)).
            "S-1",
            "S--1",
            "S-x-1",
            "-S-1-5",
        ] {
            assert_eq!(split_sid(sid), None, "malformed SID {sid:?} split");
        }
        assert_eq!(split_sid("S-1-5"), Some(("S-1", 5)));
    }

    /// `BackOtter` (`ForkAudit1` F2): `illumos.acl` from another machine, cut
    /// short or with any bit flipped: refused, or read, without a panic.
    #[test]
    fn acl_malformed() {
        use crate::backend::osattrs::malformed::every_json_mutation;

        let json = concat!(
            r#"[{"who":2147483650,"mask":1,"sid":"S-1-5-21-1111-2222-3333-1004"},"#,
            r#"{"who":2147483651,"mask":2,"flags":64,"type":1,"sid":"S-1-5-21-1111-2222-3333-1005"},"#,
            r#"{"who":4294967295,"mask":1966495,"flags":4096},{"who":60001,"mask":1}]"#
        );
        _ = every_json_mutation::<Vec<AceEntry>>("illumos.acl", json, |acl| {
            _ = is_trivial(acl);
            for e in acl {
                // What a restore would write over it is trivial, whatever
                // the entry's mask is taken for a mode.
                if !is_trivial(&trivial(e.mask, is_group(e))) {
                    return Err(format!("trivial({:#o}) isn't", e.mask));
                }
                _ = (names_sid(e), is_group(e), e.sid.as_deref().map(split_sid));
            }
            Ok(())
        });
    }

    /// `BackOtter` (`ForkAudit1` F2): SIDs cut short or with any bit flipped are
    /// refused, or split only into a prefix starting `S-` and a digit, and
    /// a RID of digits (`ForkAudit1` G5-09: `S-1` no longer splits as
    /// `("S", 1)`).
    #[test]
    fn sids_malformed() {
        use crate::backend::osattrs::malformed::{Found, every_mutation};

        let sid = "S-1-5-21-1111-2222-3333-1001";
        _ = every_mutation("SID", sid.as_bytes(), |input, _| {
            let Ok(s) = std::str::from_utf8(input) else {
                return Found::Refused;
            };
            match split_sid(s) {
                None => Found::Refused,
                Some((prefix, rid))
                    if prefix
                        .strip_prefix("S-")
                        .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
                        && s == format!("{prefix}-{}", &s[prefix.len() + 1..])
                        && s[prefix.len() + 1..].parse() == Ok(rid) =>
                {
                    Found::Decoded
                }
                Some(split) => Found::Wrong(format!("split as {split:?}")),
            }
        });
    }
}
