//! Filesystem operations used to classify artifacts and estimate cleanup savings.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::{is_executable, reclaimable_bytes, same_file};
