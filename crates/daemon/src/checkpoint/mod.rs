//! The content of a session move: a stopped session becomes a checkpoint, and a
//! checkpoint becomes files again.
//!
//! A checkpoint is one [`Manifest`] plus its parts: a git bundle and the
//! conversation files. Nothing here touches the network, custody or the store;
//! the move driver owns those. Every function blocks (git processes and file
//! I/O), so async callers run it under `spawn_blocking`.
//!
//! # Interface
//!
//! Source host, after the agent is stopped:
//!
//! 1. [`Staging::open`] and [`Staging::area`] give the move's private directory.
//! 2. [`snapshot()`] builds the two commits and the bundle part, given the commits
//!    the target reports through [`target_haves`]. [`inspect`] is the same
//!    scan without a bundle; its [`TreeState`] is the fingerprint a kept
//!    worktree is later compared with.
//! 3. [`export_conversation`] copies the conversation into parts.
//! 4. [`Manifest::new`] assembles the manifest; [`Manifest::encode`] gives the
//!    canonical bytes and their digest, which the commit names.
//!
//! Neither side writes a ref in the person's repository.
//!
//! A preparation, sent ahead of any move, is the same capture held on both
//! hosts without a ref: [`keep_captured`] on the source, [`keep_bundle`] on
//! the target and [`release_kept`] to drop it.
//!
//! Target host:
//!
//! 1. [`Manifest::decode`] checks the bytes and the expected digest.
//! 2. [`Area::writer`] receives each part and checks size and digest;
//!    [`Area::received`] tells the source where to resume.
//! 3. [`import_code`] restores the branch, the worktree and the index.
//! 4. [`install_conversation`] puts the conversation where the runtime reads it.
//!
//! Both imports return an undo value; dropping it keeps the result and
//! `undo` removes it. Undo stays valid until the commit of the move.
//!
//! # Preconditions
//!
//! The session is stopped: files are not written while they are read. A
//! registered worktree binding, the runtime package choice and the launch are
//! the caller's work.
//!
//! [`install_conversation`] refuses while its host holds any copy of the
//! reference, a lone companion directory included. A host that gives a session
//! away therefore moves both the conversation file and the `<reference>/`
//! directory out of the runtime's store, or the way back is refused.

// Rust guideline compliant 2026-12-22

mod beneath;
mod conversation;
mod durable;
mod git;
mod import;
mod keep;
mod manifest;
mod snapshot;
mod staging;

#[doc(inline)]
pub use conversation::{
    export_conversation, install_conversation, install_conversation_journaled, locate_conversation,
    InstalledConversation,
};
pub(crate) use durable::persist_worktree;
#[doc(inline)]
pub use import::{
    import_code, import_code_journaled, planned_branch, CodeImport, CodePlan, Destination,
    ImportRequest, Imported, KeptWorktree,
};
#[doc(inline)]
pub use keep::{holds_commit, keep_bundle, keep_captured, release_kept, Preparation};
#[doc(inline)]
pub use manifest::{
    BundlePart, CodeSection, ConversationPart, ConversationSection, HostRef, LeftBehind, Manifest,
    ManifestParts, PartRole, PrivateFile, RuntimeSection, MANIFEST_FORMAT, MAX_MANIFEST_BYTES,
};
pub(crate) use snapshot::missing_filters;
#[doc(inline)]
pub use snapshot::{
    inspect, snapshot, target_haves, Carried, Inspection, Snapshot, SnapshotRequest, TreeState,
};
#[doc(inline)]
pub(crate) use staging::claimed_elsewhere;
pub use staging::{Area, PartWriter, Received, Staging, BUNDLE_PART};

use std::fmt::Write as _;
use std::io::Read;
use std::path::PathBuf;

use pohunek_service_config::MoveLimits;
use sha2::{Digest, Sha256};

use crate::runtime::SearchPath;

/// What every operation that runs git or moves bytes is given.
#[derive(Debug, Clone)]
pub struct Context {
    /// The search path the trusted `git` is resolved on.
    pub(crate) search_path: SearchPath,
    /// Size, age and time limits from `service.toml` `[move]`.
    pub limits: MoveLimits,
}

impl Context {
    /// A context that resolves `git` on the `PATH` value `search_path`.
    #[must_use]
    pub fn new(search_path: Option<std::ffi::OsString>, limits: MoveLimits) -> Self {
        Self {
            search_path: SearchPath::new(search_path, None),
            limits,
        }
    }
}

/// One reason a session cannot move as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    /// Stable code.
    pub code: &'static str,
    /// The path concerned, relative to the worktree, when there is one.
    pub path: Option<String>,
}

/// Why content could not be captured or restored.
#[derive(Debug, thiserror::Error)]
pub enum ContentError {
    /// The session's content cannot move; every reason is listed.
    #[error("the session cannot move: {}", describe(.0))]
    Blocked(Vec<Blocker>),
    /// The input is broken, altered, unsafe or conflicts with what exists.
    /// Nothing was changed.
    #[error("refused ({code}): {detail}")]
    Refused {
        /// Stable code.
        code: &'static str,
        /// What was refused; never file or conversation content.
        detail: String,
    },
    /// A git command failed.
    #[error("git {command} failed: {message}")]
    Git {
        /// The git subcommand.
        command: String,
        /// Git's redacted message.
        message: String,
    },
    /// File I/O failed.
    #[error("{action} failed: {source}")]
    Io {
        /// What was being done.
        action: &'static str,
        /// The underlying error.
        source: std::io::Error,
    },
}

fn describe(blockers: &[Blocker]) -> String {
    blockers
        .iter()
        .map(|blocker| match &blocker.path {
            Some(path) => format!("{} ({path})", blocker.code),
            None => blocker.code.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl ContentError {
    /// The stable code of a refusal.
    #[must_use]
    pub fn refusal_code(&self) -> Option<&'static str> {
        match self {
            Self::Refused { code, .. } => Some(code),
            _ => None,
        }
    }

    pub(crate) fn refused(code: &'static str, detail: impl Into<String>) -> Self {
        Self::Refused {
            code,
            detail: detail.into(),
        }
    }

    pub(crate) fn io(action: &'static str) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io { action, source }
    }
}

/// Shortest and longest accepted move id and native reference.
const ID_LENGTH: std::ops::RangeInclusive<usize> = 8..=128;

/// Whether `id` is safe as one path component and one git ref component.
pub(crate) fn validate_id(id: &str, what: &'static str) -> Result<(), ContentError> {
    let plain = ID_LENGTH.contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        && !id.starts_with('-');
    if plain {
        Ok(())
    } else {
        Err(ContentError::refused(
            "invalid_id",
            format!("{what} is not a plain identifier"),
        ))
    }
}

/// Lower-case hex of `bytes`.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        // Writing into a String cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// SHA-256 of `bytes` as lower-case hex.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// Size and SHA-256 of everything `reader` yields.
pub(crate) fn hash_reader(mut reader: impl Read) -> std::io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let size = std::io::copy(&mut reader, &mut hasher)?;
    Ok((size, hex(&hasher.finalize())))
}

/// A directory below `parent` that is removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn create(parent: &std::path::Path) -> Result<Self, ContentError> {
        let path = parent.join(format!("scratch-{}", ulid::Ulid::new()));
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&path)
            .map_err(ContentError::io("create a scratch directory"))?;
        Ok(Self(path))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(%error, "removing a move scratch directory failed");
        }
    }
}
