//! Mounting the tool disks: each folder as an overlay of the disk, read-only,
//! and a directory of the session disk.

// Rust guideline compliant 2026-12-23

use std::fs;
use std::io;
use std::os::unix::fs::lchown;
use std::path::Path;

use nix::mount::{mount, MsFlags};
use pohunek_sandbox::control::GuestUser;
use pohunek_sandbox::tools::ToolFolders;
use sha2::{Digest as _, Sha256};

use crate::user::create_for;

/// Where the tool disks are mounted.
const TOOLS: &str = "/run/tools";
/// Where the session disk keeps what was written to tool folders.
pub(crate) const WRITTEN: &str = "/run/tool-writes";

/// Mounts the folders of each disk, whose devices follow the `first` disks of
/// the machine.
pub(crate) fn mount_tools(
    disks: &[ToolFolders],
    first: usize,
    user: Option<&GuestUser>,
) -> io::Result<()> {
    for (number, disk) in disks.iter().enumerate() {
        let letter = crate::machine::disk_letter(first + number)?;
        let at = format!("{TOOLS}/{number}");
        mounted(
            &format!("/dev/vd{letter}"),
            &at,
            "ext4",
            MsFlags::MS_RDONLY | MsFlags::MS_NOSUID,
            "noload",
        )?;
        for (index, folder) in disk.folders.iter().enumerate() {
            // Named by the folder, so what was written stays with it whatever
            // disk a launch gives it.
            let written = format!("{WRITTEN}/{}", hex(folder));
            let upper = format!("{written}/upper");
            let work = format!("{written}/work");
            fs::create_dir_all(&upper)?;
            fs::create_dir_all(&work)?;
            if let Some(user) = user {
                // The overlay's top directory has the upper one's owner.
                lchown(&upper, Some(user.uid), Some(user.gid))?;
                create_for(user, Path::new(folder))?;
            } else {
                fs::create_dir_all(folder)?;
            }
            mounted(
                "overlay",
                folder,
                "overlay",
                MsFlags::MS_NOSUID,
                &format!("lowerdir={at}/{index},upperdir={upper},workdir={work}"),
            )?;
        }
    }
    Ok(())
}

fn mounted(
    source: &str,
    target: &str,
    kind: &str,
    flags: MsFlags,
    options: &str,
) -> io::Result<()> {
    fs::create_dir_all(target)?;
    mount(Some(source), target, Some(kind), flags, Some(options))
        .map_err(|errno| io::Error::other(format!("mount {source} on {target}: {errno}")))
}

/// A directory name for `path`, the same at every launch and with every later
/// helper: a resume finds its writes by it.
fn hex(path: &str) -> String {
    Sha256::digest(path.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .concat()
}
