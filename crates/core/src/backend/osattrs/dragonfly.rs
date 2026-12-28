//! DragonFly: file flags (`st_flags`) and symlinks' own permissions. Its
//! file systems (HAMMER2, UFS) have no extended attributes and no ACLs.

#![allow(
    clippy::unnecessary_wraps,
    reason = "the os:: interface: every system's module has the same signatures"
)]

use std::{io, os::dragonfly::fs::MetadataExt, path::Path};

use jiff::Timestamp;

use super::{
    XattrErrors, bsd_flags::DRAGONFLY_KEPT_FLAGS, bsd_held::restore_no_flags, c_path, check,
    chmod_symlink, set_flags_best_effort,
};
use crate::backend::node::{
    ExtendedAttribute, Node, NodeType, generic_attributes::DRAGONFLY_FILE_FLAGS,
};

pub(super) const FILE_FLAGS: Option<&str> = Some(DRAGONFLY_FILE_FLAGS);
pub(super) const FLAGS_BEFORE_DATA: u32 = 0;
pub(super) const FLAGS_BEFORE_ENTRIES: u32 = 0;
pub(super) const FLAGS_XATTRS: &[&str] = &[];
pub(super) const ZFS_DOS_FLAGS: Option<&str> = None;

/// No file is opened for its attributes ahead of them here.
pub(super) fn open_for_attrs(
    _path: &Path,
    _typ: &NodeType,
    _m: &std::fs::Metadata,
) -> Option<std::fs::File> {
    None
}

pub(super) fn file_flags(
    _path: &Path,
    _typ: &NodeType,
    m: &std::fs::Metadata,
    _f: Option<&std::fs::File>,
) -> io::Result<Option<u32>> {
    Ok(Some(m.st_flags() & DRAGONFLY_KEPT_FLAGS).filter(|&flags| flags != 0))
}

pub(super) fn fill_attributes(
    _path: &Path,
    _node: &mut Node,
    _f: Option<&std::fs::File>,
) -> io::Result<()> {
    Ok(())
}

pub(super) fn prepare_file_for_flags(_path: &Path, _flags: u32) -> io::Result<()> {
    Ok(())
}

pub(super) fn prepare_dir_for_flags(_path: &Path, _flags: u32) -> io::Result<()> {
    Ok(())
}

pub(super) fn restore_file_flags(
    path: &Path,
    _typ: &NodeType,
    flags: u32,
    _xattrs: &[ExtendedAttribute],
) -> io::Result<()> {
    let p = c_path(path)?;
    set_flags_best_effort(
        DRAGONFLY_FILE_FLAGS,
        path,
        "lchflags",
        None,
        flags & DRAGONFLY_KEPT_FLAGS,
        |bits| {
            // SAFETY: p is a C string.
            check(unsafe { libc::lchflags(p.as_ptr(), bits.into()) }).map(drop)
        },
    )
}

pub(super) fn restore_zfs_dos_flags(_path: &Path, _typ: &NodeType, _flags: u64) -> io::Result<()> {
    Ok(())
}

pub(super) use super::bsd_held::clear_restricting_flags;

pub(super) fn restore_owner(_path: &Path, _node: &Node) -> io::Result<()> {
    Ok(())
}

/// In a snapshot of BackOtter's (`known_bko`), a file whose node holds no
/// `dragonfly.file_flags` had none, and loses those it has now
/// ([`restore_no_flags`]). Nothing else to restore here.
pub(super) fn restore_attributes(path: &Path, node: &Node, known_bko: bool) -> io::Result<()> {
    if known_bko
        && node
            .meta
            .generic_attributes
            .value(DRAGONFLY_FILE_FLAGS)
            .is_none()
    {
        return restore_no_flags(path, DRAGONFLY_FILE_FLAGS, DRAGONFLY_KEPT_FLAGS, 0);
    }
    Ok(())
}

pub(super) fn restore_acls(_path: &Path, _node: &Node) -> io::Result<()> {
    Ok(())
}

pub(super) fn restore_symlink_mode(path: &Path, node: &Node) -> io::Result<()> {
    chmod_symlink(path, node)
}

/// The `struct stat` here has no birth time.
pub(super) fn restore_birthtime(_path: &Path, _node: &Node, _birth: Timestamp) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "DragonFly keeps no birth times",
    ))
}

/// Extended attributes have no metadata of their own here.
pub(super) fn fill_xattr_meta(_path: &Path, _node: &mut Node) -> io::Result<()> {
    Ok(())
}

/// Extended attributes go through the xattr crate here.
pub(super) fn xattrs(_path: &Path) -> io::Result<Vec<ExtendedAttribute>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "extended attributes go through xattr",
    ))
}

/// Extended attributes go through the xattr crate here.
pub(super) fn set_xattrs(_path: &Path, _attrs: &[ExtendedAttribute]) -> Result<(), XattrErrors> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "extended attributes go through xattr",
    )
    .into())
}
