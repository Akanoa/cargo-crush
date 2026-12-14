use std::fs::{self, Metadata};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

pub(crate) fn is_executable(path: &Path) -> bool {
    if path.extension().is_some_and(|ext| !ext.is_empty()) {
        return false;
    }
    fs::symlink_metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub(crate) fn reclaimable_bytes(_path: &Path, meta: &Metadata) -> u64 {
    // Removing one hard link leaves the allocation intact until the last link goes.
    if meta.is_file() && meta.nlink() > 1 {
        0
    } else {
        meta.blocks() * 512
    }
}

pub(crate) fn file_id(_path: &Path, meta: &Metadata) -> Option<(u64, u64)> {
    Some((meta.dev(), meta.ino()))
}

pub(crate) fn is_link(meta: &Metadata) -> bool {
    meta.is_symlink()
}
