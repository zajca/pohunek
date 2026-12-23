//! Brings what an import wrote to the disk before its move counts as staged.
//!
//! `sync(2)` alone is not enough: on macOS it may return before the buffers are
//! written. Every written file and its directories are flushed on their own,
//! and one full flush at the end empties the drive's cache. Git flushes what it
//! writes itself.

// Rust guideline compliant 2026-12-24

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use super::ContentError;

/// Starts the line of a linked worktree's `.git` file.
const GIT_DIR_PREFIX: &str = "gitdir: ";

/// Flushes a worktree the import made, which holds nothing but what it wrote.
///
/// # Errors
///
/// A directory that cannot be listed or a flush that fails.
pub(super) fn persist_new(worktree: &Path) -> Result<(), ContentError> {
    flush_tree(worktree)?;
    finish(worktree)
}

/// Flushes the `paths` the import changed in a worktree that was there before,
/// and the directories above them. The rest of it, ignored files included, is
/// the person's and is not touched.
///
/// # Errors
///
/// A flush that fails.
pub(super) fn persist_changed<'a>(
    worktree: &Path,
    paths: impl Iterator<Item = &'a [u8]>,
) -> Result<(), ContentError> {
    let mut directories = BTreeSet::new();
    for path in paths {
        let path = worktree.join(OsStr::from_bytes(path));
        if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            flush(&path)?;
        }
        directories.extend(
            path.ancestors()
                .skip(1)
                .take_while(|directory| directory.starts_with(worktree))
                .map(Path::to_path_buf),
        );
    }
    for directory in directories {
        if directory.is_dir() {
            flush(&directory)?;
        }
    }
    finish(worktree)
}

/// Flushes the worktree's git directory, then the drive's cache.
fn finish(worktree: &Path) -> Result<(), ContentError> {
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

/// Flushes every file below `directory`, links not followed.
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
    let file = File::open(path).map_err(ContentError::io("open an imported file"))?;
    rustix::fs::fsync(&file)
        .map_err(|error| ContentError::io("flush an imported file")(error.into()))
}
