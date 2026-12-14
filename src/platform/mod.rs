//! Filesystem operations used to classify artifacts and estimate cleanup savings.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::{file_id, is_executable, is_link, reclaimable_bytes};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{file_id, is_executable, is_link, reclaimable_bytes};
