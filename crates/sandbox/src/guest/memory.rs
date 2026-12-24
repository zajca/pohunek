//! What of a guest is memory and empty after a stop, and how a directory there
//! is kept on the session disk instead.

// Rust guideline compliant 2026-12-23

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use nix::mount::{mount, MsFlags};

/// The mounts of a guest that are memory.
pub(crate) const MEMORY: [&str; 3] = ["/tmp", "/run", "/dev/shm"];
/// Where the session disk keeps the directories that lie below them.
pub(crate) const STORE: &str = "/session/kept";
/// Where [`STORE`] is mounted in the guest's root.
pub(crate) const INSIDE: &str = "/run/pohunek-kept";

/// Whether `path` names a place below one of the [`MEMORY`] mounts.
pub(crate) fn lies_in_memory(path: &Path) -> bool {
    MEMORY.iter().any(|memory| path.starts_with(memory))
}

/// The directory of the session disk that stands for `path`.
pub(crate) fn stored(path: &Path) -> PathBuf {
    Path::new(INSIDE).join(path.strip_prefix("/").unwrap_or(path))
}

/// Shows the directory `source` at `target`, making both when they are absent.
pub(crate) fn bind(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(source)?;
    fs::create_dir_all(target)?;
    mount(
        Some(source),
        target,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|errno| io::Error::other(format!("bind {}: {errno}", target.display())))
}

/// Refuses `path` when the device it is on is that of a [`MEMORY`] mount.
pub(crate) fn require_disk(path: &Path) -> io::Result<()> {
    let device = fs::metadata(path)?.dev();
    for memory in MEMORY {
        if fs::metadata(memory)?.dev() == device {
            return Err(io::Error::other(format!(
                "{} lies in the machine's memory and would be lost at a stop: \
                 keep the worktrees of this host outside {memory}",
                path.display()
            )));
        }
    }
    Ok(())
}
