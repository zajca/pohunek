//! Submodules of a session that skips its checkout's hooks.
//!
//! `git status` and `git diff` look into a submodule by running git inside it,
//! under the submodule's own configuration, which may name filter drivers and
//! hooks the superproject does not. A skipped layer therefore never lets git
//! descend (see [`RepoHookLayer`]); what a descent would report is read here,
//! one checkout at a time, each command turning off what its own checkout
//! configures.

// Rust guideline compliant 2026-06-26

use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use std::ffi::OsStr;

use super::{
    git_output, output_failure_message, scoped_git_command, GitScope, RepoHookLayer,
    GIT_COMMAND_TIMEOUT,
};

/// Mode of a submodule entry in the index.
const GITLINK_MODE: &[u8] = b"160000 ";

/// The first uncommitted or untracked entry inside a populated submodule of
/// `repo`, at any depth, as `<submodule path>: <status line>`. `None` when
/// every submodule is clean.
///
/// A moved submodule commit is not reported here: the status of the checkout
/// that holds the submodule shows it.
///
/// # Errors
///
/// The message of the command that failed: whether the submodule holds work
/// is then unknown.
pub(super) fn changes(repo: &Path, git: &GitScope) -> Result<Option<String>, String> {
    for submodule in populated(repo, git)? {
        let mut status = scoped_git_command(&submodule, git, Some(".git"))?;
        status.args(["status", "--porcelain", "--untracked-files=normal"]);
        status.args(RepoHookLayer::Skip.status_options());
        let output = super::run_output_bounded(status, GIT_COMMAND_TIMEOUT)?;
        if !output.status.success() {
            return Err(output_failure_message(&output));
        }
        let name = submodule.strip_prefix(repo).unwrap_or(&submodule).display();
        if let Some(line) = String::from_utf8_lossy(&output.stdout).lines().next() {
            return Ok(Some(format!("{name}: {}", line.trim())));
        }
        if let Some(nested) = changes(&submodule, git)? {
            return Ok(Some(format!("{name}/{nested}")));
        }
    }
    Ok(None)
}

/// The checked-out submodule directories of `repo`: the gitlinks of its index
/// that hold a `.git`, which are the ones git itself looks into.
fn populated(repo: &Path, git: &GitScope) -> Result<Vec<PathBuf>, String> {
    let mut listing = scoped_git_command(repo, git, None)?;
    listing.args(["ls-files", "--stage", "-z"]);
    // Only gitlinks are kept while reading, so the size of the index does not
    // count against the output cap.
    let captured = git_output::capture_records(listing, GIT_COMMAND_TIMEOUT, |record| {
        record.starts_with(GITLINK_MODE)
    })?;
    if captured.deadline_hit || captured.cap_exceeded {
        return Err("listing the submodules gave incomplete output".to_owned());
    }
    if !captured.output.status.success() {
        return Err(output_failure_message(&captured.output));
    }
    let mut found = Vec::new();
    for record in captured.output.stdout.split(|byte| *byte == 0) {
        // `<mode> <object> <stage>\t<path>`
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let directory = repo.join(OsStr::from_bytes(&record[tab + 1..]));
        // An unmerged submodule is listed once per stage.
        if found.last() == Some(&directory) || !is_checkout(&directory)? {
            continue;
        }
        found.push(directory);
    }
    Ok(found)
}

/// Whether `directory` is a real directory with a `.git` entry.
fn is_checkout(directory: &Path) -> Result<bool, String> {
    let absent = |error: &io::Error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    };
    let unknown = |error: io::Error| format!("{}: {error}", directory.display());
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => {}
        // A replaced submodule is a change of the checkout that holds it.
        Ok(_) => return Ok(false),
        Err(error) if absent(&error) => return Ok(false),
        Err(error) => return Err(unknown(error)),
    }
    match fs::symlink_metadata(directory.join(".git")) {
        Ok(_) => Ok(true),
        Err(error) if absent(&error) => Ok(false),
        Err(error) => Err(unknown(error)),
    }
}
