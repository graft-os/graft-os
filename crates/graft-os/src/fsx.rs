//! Filesystem helpers for writing into staged rootfs trees.
//!
//! Staged rootfs trees are hardlinked from immutable CAS objects. Every write into them must
//! create a fresh inode, otherwise the shared CAS blob is modified in place (this previously
//! rewrote Debian's `usr/lib/os-release` in the store). Use `fsx::write` instead of `fs::write`.

use std::path::Path;

pub fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    graft::store::write_file_unlinked(path.as_ref(), contents)
}
