//! Brings an imported worktree to the disk before its move counts as staged.
//!
//! `sync(2)` alone is not enough: on macOS it may return before the buffers are
//! written. Every file and directory is flushed on its own, and one full flush
//! at the end empties the drive's cache.

// Rust guideline compliant 2026-12-23

use std::fs::File;
use std::path::{Path, PathBuf};

use super::ContentError;

/// Starts the line of a linked worktree's `.git` file.
const GIT_DIR_PREFIX: &str = "gitdir: ";

/// Flushes the files of `worktree` and of its git directory.
///
/// # Errors
///
/// A directory that cannot be listed or a flush that fails.
pub(crate) fn persist_worktree(worktree: &Path) -> Result<(), ContentError> {
    flush_tree(worktree)?;
    if let Ok(pointer) = std::fs::read_to_string(worktree.join(".git")) {
        if let Some(admin) = pointer.trim_end().strip_prefix(GIT_DIR_PREFIX) {
            flush_tree(&PathBuf::from(admin))?;
        }
    }
    // On macOS this is `F_FULLFSYNC`, which the flushes above are not.
    File::open(worktree)
        .and_then(|directory| directory.sync_all())
        .map_err(ContentError::io("flush the worktree"))
}

/// Flushes every file below `directory`, links not followed. A file this user
/// cannot open was not written by the import.
fn flush_tree(directory: &Path) -> Result<(), ContentError> {
    let listed = std::fs::read_dir(directory).map_err(ContentError::io("list the worktree"))?;
    for entry in listed {
        let entry = entry.map_err(ContentError::io("list the worktree"))?;
        let kind = entry
            .file_type()
            .map_err(ContentError::io("list the worktree"))?;
        if kind.is_dir() {
            flush_tree(&entry.path())?;
        } else if kind.is_file() {
            flush(&entry.path())?;
        }
    }
    flush(directory)
}

fn flush(path: &Path) -> Result<(), ContentError> {
    match File::open(path) {
        Ok(file) => rustix::fs::fsync(&file)
            .map_err(|error| ContentError::io("flush an imported file")(error.into())),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(ContentError::io("open an imported file")(error)),
    }
}
