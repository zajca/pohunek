//! Tool disks: folders of the host that a guest sees at their own paths, each
//! as an overlay whose writes stay on the session disk.

// Rust guideline compliant 2026-12-23

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Most tool disks a machine takes, beside its root image, seed and session
/// disk. Seven leaves the guest with exactly the ten virtio disk letters
/// `a`..=`j` (root, seed, seven tool disks, session disk).
pub const MAX_TOOL_DISKS: usize = 7;
/// Most folders one disk carries.
pub const MAX_TOOL_FOLDERS: usize = 32;

/// What a guest mounts from one tool disk. The disk holds folder `i` in its
/// directory `i`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolFolders {
    /// Where each folder is mounted: its path on the host.
    pub folders: Vec<String>,
    /// Directories of programs in them, for the program's search path.
    pub bins: Vec<String>,
}

/// One tool disk of a plan. It is built on this host, like the session disk,
/// and carries no digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDisk {
    /// The ext4 image.
    pub path: PathBuf,
    /// What the guest mounts from it.
    pub mounts: ToolFolders,
}

impl ToolFolders {
    /// Whether every folder is a plain absolute path below the root, and there
    /// is a sensible number of them.
    #[must_use]
    pub fn is_well_formed(&self) -> bool {
        let plain = |path: &String| {
            let path = Path::new(path);
            path.is_absolute()
                && path.parent().is_some()
                && path
                    .components()
                    .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
        };
        !self.folders.is_empty()
            && self.folders.len() <= MAX_TOOL_FOLDERS
            && self.bins.len() <= MAX_TOOL_FOLDERS
            && self.folders.iter().chain(&self.bins).all(plain)
    }
}
