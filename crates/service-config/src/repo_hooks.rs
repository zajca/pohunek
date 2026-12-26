//! The one reader of a checkout's hook scripts.
//!
//! The daemon reads a script to decide whether it may run and then runs the
//! bytes it read; the CLI reads it to show it to the owner and to name its
//! digest. Both go through [`read`], so they agree on which file a script is,
//! what it holds and whether it can be allowed at all.

// Rust guideline compliant 2026-06-26

use std::fmt::{self, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use protocol::RepoHookKind;
use sha2::{Digest as _, Sha256};

use crate::{
    ConfigError, RequiredHook, MAX_REPOSITORY_NAME_BYTES, MAX_REPOSITORY_OWNER_BYTES,
    MAX_TRUSTED_REPOSITORIES,
};

/// Largest script that can run, in bytes.
///
/// A script is passed to `sh -c` as one argument, and Linux bounds one
/// argument at 128 KiB; half of that leaves room to stay below it.
pub const MAX_SCRIPT_BYTES: usize = 64 * 1024;

/// A checkout's hook directory.
const HOOK_DIR: &str = ".pohunek/hooks";
/// The script that stands for `post-create` when the hook directory has none.
const LEGACY_SETUP: &str = ".pohunek/setup";

/// What a checkout holds for one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Script {
    /// No script for the event.
    Absent,
    /// A script that can be allowed, as read.
    Ready {
        /// Where it was read from.
        path: PathBuf,
        /// Its whole content.
        bytes: Vec<u8>,
        /// SHA-256 of `bytes`, 64 lowercase hex digits.
        sha256: String,
    },
    /// Something sits at the script's place that can never run.
    Unusable {
        /// The script's place.
        path: PathBuf,
        /// Why it cannot run.
        reason: Unusable,
    },
}

/// Why a script can never run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unusable {
    /// Larger than [`MAX_SCRIPT_BYTES`].
    TooLarge,
    /// Holds a NUL byte, which no argument can carry.
    Nul,
    /// Starts with `-` or `+`, which `sh` would read as an option.
    Option,
    /// Neither a regular file nor a directory.
    NotRegular,
    /// Cannot be read.
    Unreadable(io::ErrorKind),
}

impl fmt::Display for Unusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "is larger than {MAX_SCRIPT_BYTES} bytes"),
            Self::Nul => f.write_str("holds a NUL byte"),
            Self::Option => f.write_str("starts with '-' or '+', which sh reads as an option"),
            Self::NotRegular => f.write_str("is not a regular file"),
            Self::Unreadable(kind) => write!(f, "cannot be read ({kind})"),
        }
    }
}

/// Reads the script `checkout` holds for `event`: `.pohunek/hooks/<event>`, or
/// for `post-create` the legacy `.pohunek/setup` when the former is absent.
///
/// A symbolic link is followed: the permission names the content.
#[must_use]
pub fn read(checkout: &Path, event: RepoHookKind) -> Script {
    let primary = checkout.join(HOOK_DIR).join(event.as_str());
    let script = read_at(primary);
    if script == Script::Absent && event == RepoHookKind::PostCreate {
        return read_at(checkout.join(LEGACY_SETUP));
    }
    script
}

/// The events whose script the daemon looks up in the repository a worktree is
/// created from, not in the worktree.
pub const FROM_REPOSITORY: [RepoHookKind; 2] = [RepoHookKind::PreCreate, RepoHookKind::PostRemove];

/// Every script that can fire for work in `checkout` of the project whose main
/// checkout is `repo_root`: each event's script of `checkout`, and the
/// `pre-create` and `post-remove` scripts of `repo_root` when it is another
/// directory. Events without a script are left out.
#[must_use]
pub fn scripts(checkout: &Path, repo_root: &Path) -> Vec<(RepoHookKind, Script)> {
    let mut found = Vec::new();
    for event in RepoHookKind::ALL {
        let mut push = |script: Script| {
            if script != Script::Absent {
                found.push((event, script));
            }
        };
        push(read(checkout, event));
        if checkout != repo_root && FROM_REPOSITORY.contains(&event) {
            push(read(repo_root, event));
        }
    }
    found
}

fn read_at(path: PathBuf) -> Script {
    let file = match open(&path) {
        Ok(Some(file)) => file,
        Ok(None) => return Script::Absent,
        Err(reason) => return Script::Unusable { path, reason },
    };
    let mut bytes = Vec::new();
    // One byte past the limit tells a script at the limit from a longer one.
    let limit = u64::try_from(MAX_SCRIPT_BYTES).map_or(u64::MAX, |max| max + 1);
    if let Err(error) = file.take(limit).read_to_end(&mut bytes) {
        return Script::Unusable {
            path,
            reason: Unusable::Unreadable(error.kind()),
        };
    }
    classify(path, bytes)
}

/// Judges the whole content of the script at `path`, however it was read.
#[must_use]
pub fn classify(path: PathBuf, bytes: Vec<u8>) -> Script {
    let reason = if bytes.len() > MAX_SCRIPT_BYTES {
        Some(Unusable::TooLarge)
    } else if bytes.contains(&0) {
        Some(Unusable::Nul)
    } else if matches!(bytes.first(), Some(b'-' | b'+')) {
        Some(Unusable::Option)
    } else {
        None
    };
    if let Some(reason) = reason {
        return Script::Unusable { path, reason };
    }
    let sha256 = sha256_hex(&bytes);
    Script::Ready {
        path,
        bytes,
        sha256,
    }
}

/// Opens the regular file at `path`; `None` when there is no file there.
fn open(path: &Path) -> Result<Option<File>, Unusable> {
    // Non-blocking, so a FIFO at the script's place cannot hang the reader.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(Unusable::Unreadable(error.kind())),
    };
    match file.metadata() {
        Ok(metadata) if metadata.is_file() => Ok(Some(file)),
        Ok(metadata) if metadata.is_dir() => Ok(None),
        Ok(_) => Err(Unusable::NotRegular),
        Err(error) => Err(Unusable::Unreadable(error.kind())),
    }
}

/// SHA-256 of `bytes` as 64 lowercase hex digits.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        // Writing to a `String` cannot fail.
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Every lifecycle hook event name, whether or not it can be required.
const HOOK_EVENT_NAMES: [&str; 7] = [
    "pre-create",
    "post-create",
    "pre-remove",
    "post-remove",
    "session-start",
    "session-stop",
    "agent-state",
];

/// Resolves the `hooks.required` entries to the events a release can require.
///
/// An entry that is no hook event fails without being echoed. A known event
/// this release cannot require names itself in the error.
pub(crate) fn parse_required_hooks(entries: &[String]) -> Result<Vec<RequiredHook>, ConfigError> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| match entry.as_str() {
            "post-create" => Ok(RequiredHook::PostCreate),
            other => match HOOK_EVENT_NAMES.iter().find(|name| **name == other) {
                Some(event) => Err(ConfigError::UnsupportedRequiredHook { index, event }),
                None => Err(ConfigError::InvalidHookEvent { index }),
            },
        })
        .collect()
}

/// Normalizes the `checkout_trust.trusted_repositories` entries to lower-case
/// `owner/repo`.
///
/// An entry is a GitHub `owner/repo`: the owner is 1..=[`MAX_REPOSITORY_OWNER_BYTES`]
/// ASCII letters, digits or hyphens, the repo 1..=[`MAX_REPOSITORY_NAME_BYTES`]
/// ASCII letters, digits, `.`, `_` or `-`, and the repo is neither `.` nor `..` and does not end in `.git`.
/// A rejected entry is reported by position, never echoed.
pub(crate) fn parse_trusted_repositories(entries: &[String]) -> Result<Vec<String>, ConfigError> {
    if entries.len() > MAX_TRUSTED_REPOSITORIES {
        return Err(ConfigError::TooManyTrustedRepositories {
            max: MAX_TRUSTED_REPOSITORIES,
        });
    }
    let mut normalized: Vec<String> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let lowered = entry.to_ascii_lowercase();
        let valid = lowered.split_once('/').is_some_and(|(owner, repo)| {
            (1..=MAX_REPOSITORY_OWNER_BYTES).contains(&owner.len())
                && owner
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && (1..=MAX_REPOSITORY_NAME_BYTES).contains(&repo.len())
                && repo
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
                && repo != "."
                && repo != ".."
                && !std::path::Path::new(repo)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("git"))
        });
        if !valid {
            return Err(ConfigError::InvalidTrustedRepository { index });
        }
        if let Some(first) = normalized.iter().position(|earlier| *earlier == lowered) {
            return Err(ConfigError::DuplicateTrustedRepository { index, first });
        }
        normalized.push(lowered);
    }
    Ok(normalized)
}

/// Rejects an event listed twice in `hooks.required`.
pub(crate) fn validate_required_hooks(hooks: &[RequiredHook]) -> Result<(), ConfigError> {
    for (index, hook) in hooks.iter().enumerate() {
        if let Some(first) = hooks.iter().position(|earlier| earlier == hook) {
            if first != index {
                return Err(ConfigError::DuplicateRequiredHook { index, first });
            }
        }
    }
    Ok(())
}
