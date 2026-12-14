use std::fs::{self, Metadata};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

pub(crate) fn is_executable(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub(crate) fn reclaimable_bytes(meta: &Metadata) -> u64 {
    // Removing one hard link leaves the allocation intact until the last link goes.
    if meta.is_file() && meta.nlink() > 1 {
        0
    } else {
        meta.blocks() * 512
    }
}

pub(crate) fn same_file(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}
