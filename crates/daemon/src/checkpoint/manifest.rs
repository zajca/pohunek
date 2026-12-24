//! The manifest of a checkpoint: canonical JSON whose SHA-256 the commit names.
//!
//! Decoding refuses a manifest above [`MAX_MANIFEST_BYTES`], another digest
//! than expected, an unknown format, a duplicate or unknown key, a form that
//! is not canonical, and any value outside its shape.

// Rust guideline compliant 2026-12-22

use package::canonical_json::{canonical_bytes, parse_strict};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::beneath::components;
use super::snapshot::is_object_id;
use super::{sha256_hex, validate_id, ContentError};

/// The manifest format this build writes and reads.
pub const MANIFEST_FORMAT: u64 = 1;
/// Largest manifest: the listed names and part list of a very large session.
pub const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
/// Most names one left-behind list holds; the counts are not capped.
pub(super) const MAX_LISTED_NAMES: usize = 200;
/// Most conversation parts.
pub(super) const MAX_CONVERSATION_PARTS: usize = 4096;
/// Most components of a companion file's path.
pub(super) const MAX_COMPANION_DEPTH: usize = 4;
/// Longest free string.
const MAX_TEXT_BYTES: usize = 4096;
/// Most prerequisites a bundle lists.
const MAX_PREREQUISITES: usize = 4096;
/// Most files one checkpoint names as private.
pub(super) const MAX_PRIVATE_FILES: usize = 10_000;

/// A host, as the move records name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostRef {
    /// Stable host id.
    pub host_id: String,
    /// Overlay provider.
    pub overlay: String,
    /// Peer id on the overlay.
    pub peer_id: String,
    /// Display label.
    pub label: String,
}

/// The runtime the session ran on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSection {
    /// Runtime id.
    pub runtime_id: String,
    /// Package id.
    pub package_id: String,
    /// Package version.
    pub package_version: String,
    /// Package digest.
    pub package_digest: String,
    /// Program version the source probed, when the runtime has a probe.
    pub program_version: Option<String>,
    /// Digest of the frozen launch arguments.
    pub args_digest: String,
}

/// The bundle part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundlePart {
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 as lower-case hex.
    pub sha256: String,
    /// Commits the target has to hold already.
    pub prerequisites: Vec<String>,
}

/// The code part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeSection {
    /// The checked out branch.
    pub branch: String,
    /// Its commit.
    pub head: String,
    /// Commit of the staged state, on top of `head`.
    pub index_commit: String,
    /// Commit of the files on disk, on top of `index_commit`.
    pub worktree_commit: String,
    /// The prepared commit of an earlier capture, the second parent of
    /// `worktree_commit`: what it holds is not in the bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked: Option<String>,
    /// Paths added with `git add --intent-to-add`.
    pub intent_to_add: Vec<String>,
    /// The changed and untracked files that others on the source could not
    /// read, so that they arrive as closed as they were.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private: Vec<PrivateFile>,
    /// The bundle.
    pub bundle: BundlePart,
}

/// The permission bits of one file of the work tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivateFile {
    /// Path relative to the worktree.
    pub path: String,
    /// Permission bits, without set-id and sticky bits.
    pub mode: u32,
}

/// What a conversation part is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartRole {
    /// The conversation file.
    Conversation,
    /// A file of the directory named after the reference.
    Companion,
}

/// One conversation file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationPart {
    /// What the part is.
    pub role: PartRole,
    /// A companion's path below the directory named after the reference:
    /// plain components only. The conversation file's name is never sent.
    pub path: Option<String>,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 as lower-case hex.
    pub sha256: String,
}

/// The conversation parts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationSection {
    /// The handler that exported the parts.
    pub handler: String,
    /// The native session reference.
    pub reference: String,
    /// Records of the conversation file.
    pub records: u64,
    /// The parts, the conversation file first.
    pub parts: Vec<ConversationPart>,
}

/// What the move does not carry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeftBehind {
    /// Ignored files and directories.
    pub ignored_count: u64,
    /// The first of their names.
    pub ignored: Vec<String>,
    /// Submodule paths.
    pub submodules: Vec<String>,
    /// LFS paths.
    pub lfs: Vec<String>,
    /// Background work that ends with the move, as `kind: label`.
    pub background: Vec<String>,
    /// Files outside the worktree the daemon knows of.
    pub outside_worktree: Vec<String>,
    /// Stashes of the repository.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stashes: u64,
    /// Other local branches with commits no remote has.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<String>,
    /// Submodules with a checked out commit no remote of theirs has.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submodule_commits: Vec<String>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes the field by reference"
)]
fn is_zero(count: &u64) -> bool {
    *count == 0
}

/// The values a manifest is assembled from.
#[derive(Debug, Clone, PartialEq)]
pub struct ManifestParts {
    /// Id of this checkpoint.
    pub checkpoint_id: String,
    /// The session.
    pub session_id: String,
    /// The custody epoch of the source.
    pub epoch: u64,
    /// The source host.
    pub source: HostRef,
    /// RFC 3339 creation time.
    pub created_at: String,
    /// The session record fields that travel; their meaning is the caller's.
    pub record: Map<String, Value>,
    /// The runtime.
    pub runtime: RuntimeSection,
    /// The conversation.
    pub conversation: ConversationSection,
    /// Identity of the repository, as the target matches it.
    pub repository: String,
    /// The code.
    pub code: CodeSection,
    /// What stays.
    pub left_behind: LeftBehind,
}

/// A checkpoint's manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Always [`MANIFEST_FORMAT`].
    pub format: u64,
    /// Id of this checkpoint.
    pub checkpoint_id: String,
    /// The session.
    pub session_id: String,
    /// The custody epoch of the source.
    pub epoch: u64,
    /// The source host.
    pub source: HostRef,
    /// RFC 3339 creation time.
    pub created_at: String,
    /// The session record fields that travel; their meaning is the caller's.
    pub record: Map<String, Value>,
    /// The runtime.
    pub runtime: RuntimeSection,
    /// The conversation.
    pub conversation: ConversationSection,
    /// Identity of the repository, as the target matches it.
    pub repository: String,
    /// The code.
    pub code: CodeSection,
    /// What stays.
    pub left_behind: LeftBehind,
}

fn invalid(what: &str) -> ContentError {
    ContentError::refused("invalid_manifest", format!("{what} is invalid"))
}

fn is_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn check_text(text: &str, what: &str) -> Result<(), ContentError> {
    if text.len() > MAX_TEXT_BYTES || text.contains('\0') {
        return Err(invalid(what));
    }
    Ok(())
}

/// A companion's path: a few plain components of a conservative alphabet.
pub(super) fn check_companion_path(path: &str) -> Result<(), ContentError> {
    let parts = components(path.as_bytes())?;
    let plain = parts.len() <= MAX_COMPANION_DEPTH
        && path.len() <= MAX_TEXT_BYTES
        && parts.iter().all(|part| {
            let part = part.as_encoded_bytes();
            !part.starts_with(b".")
                && part
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(byte))
        });
    if plain {
        Ok(())
    } else {
        Err(ContentError::refused("unsafe_path", path))
    }
}

impl Manifest {
    /// Assembles and checks a manifest.
    ///
    /// # Errors
    ///
    /// `invalid_manifest` or `unsafe_path` for a value outside its shape.
    pub fn new(parts: ManifestParts) -> Result<Self, ContentError> {
        let manifest = Self {
            format: MANIFEST_FORMAT,
            checkpoint_id: parts.checkpoint_id,
            session_id: parts.session_id,
            epoch: parts.epoch,
            source: parts.source,
            created_at: parts.created_at,
            record: parts.record,
            runtime: parts.runtime,
            conversation: parts.conversation,
            repository: parts.repository,
            code: parts.code,
            left_behind: parts.left_behind,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// The canonical bytes and their SHA-256.
    ///
    /// # Errors
    ///
    /// `invalid_manifest` when the encoding is too large or holds a number the
    /// canonical form has no spelling for (negative or fractional).
    pub fn encode(&self) -> Result<(Vec<u8>, String), ContentError> {
        let value = serde_json::to_value(self).map_err(|_error| invalid("the manifest"))?;
        let bytes = canonical_bytes(&value);
        if bytes.len() > MAX_MANIFEST_BYTES || parse_strict(&bytes).is_err() {
            return Err(invalid("the manifest"));
        }
        let digest = sha256_hex(&bytes);
        Ok((bytes, digest))
    }

    /// The size and digest the manifest names for the part `name`.
    #[must_use]
    pub fn part(&self, name: &str) -> Option<(u64, &str)> {
        if name == super::BUNDLE_PART {
            return Some((self.code.bundle.size, &self.code.bundle.sha256));
        }
        self.conversation
            .parts
            .iter()
            .enumerate()
            .find(|(index, _)| super::conversation::part_name(*index) == name)
            .map(|(_, part)| (part.size, part.sha256.as_str()))
    }

    /// Size of the largest part the manifest names.
    #[must_use]
    pub fn largest_part(&self) -> u64 {
        self.conversation
            .parts
            .iter()
            .fold(self.code.bundle.size, |largest, part| {
                largest.max(part.size)
            })
    }

    /// Bytes of every part the manifest names.
    #[must_use]
    pub fn parts_size(&self) -> u64 {
        self.conversation
            .parts
            .iter()
            .fold(self.code.bundle.size, |total, part| {
                total.saturating_add(part.size)
            })
    }

    /// Reads `bytes` as the manifest whose digest is `sha256`.
    ///
    /// # Errors
    ///
    /// `digest_mismatch`, `unknown_format`, `invalid_manifest` or
    /// `unsafe_path`.
    pub fn decode(bytes: &[u8], sha256: &str) -> Result<Self, ContentError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(invalid("the size"));
        }
        if sha256_hex(bytes) != sha256 {
            return Err(ContentError::refused(
                "digest_mismatch",
                "the manifest does not have the expected digest",
            ));
        }
        let value = parse_strict(bytes).map_err(|_error| invalid("the JSON"))?;
        if value.get("format").and_then(Value::as_u64) != Some(MANIFEST_FORMAT) {
            return Err(ContentError::refused(
                "unknown_format",
                "the manifest format is not supported",
            ));
        }
        if canonical_bytes(&value) != bytes {
            return Err(invalid("the canonical form"));
        }
        let manifest: Self =
            serde_json::from_value(value).map_err(|_error| invalid("the structure"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate(&self) -> Result<(), ContentError> {
        validate_id(&self.checkpoint_id, "checkpoint id")?;
        validate_id(&self.session_id, "session id")?;
        validate_id(&self.conversation.reference, "native reference")?;
        for text in [
            &self.source.host_id,
            &self.source.overlay,
            &self.source.peer_id,
            &self.source.label,
            &self.created_at,
            &self.runtime.runtime_id,
            &self.runtime.package_id,
            &self.runtime.package_version,
            &self.runtime.package_digest,
            &self.runtime.args_digest,
            &self.repository,
            &self.conversation.handler,
            &self.code.branch,
        ] {
            check_text(text, "a text field")?;
        }
        let code = &self.code;
        let object_ids = [&code.head, &code.index_commit, &code.worktree_commit]
            .into_iter()
            .chain(&code.linked)
            .chain(&code.bundle.prerequisites);
        if code.bundle.prerequisites.len() > MAX_PREREQUISITES
            || !object_ids.into_iter().all(|oid| is_object_id(oid))
            || !is_digest(&code.bundle.sha256)
        {
            return Err(invalid("the code section"));
        }
        for path in &code.intent_to_add {
            components(path.as_bytes())?;
        }
        if code.private.len() > MAX_PRIVATE_FILES {
            return Err(invalid("the private files"));
        }
        for file in &code.private {
            let inside = components(file.path.as_bytes())?;
            if file.path.len() > MAX_TEXT_BYTES
                || file.mode > 0o777
                || inside.iter().any(|part| part.eq_ignore_ascii_case(".git"))
            {
                return Err(invalid("a private file"));
            }
        }
        let parts = &self.conversation.parts;
        if parts.is_empty() || parts.len() > MAX_CONVERSATION_PARTS {
            return Err(invalid("the part list"));
        }
        let mut companions = std::collections::BTreeSet::new();
        for (index, part) in parts.iter().enumerate() {
            if !is_digest(&part.sha256) {
                return Err(invalid("a part digest"));
            }
            match (part.role, &part.path) {
                (PartRole::Conversation, None) if index == 0 => {}
                (PartRole::Companion, Some(path)) if index > 0 => {
                    check_companion_path(path)?;
                    if !companions.insert(path) {
                        return Err(invalid("the part list"));
                    }
                }
                _ => return Err(invalid("the part list")),
            }
        }
        let left = &self.left_behind;
        for list in [
            &left.ignored,
            &left.submodules,
            &left.lfs,
            &left.background,
            &left.outside_worktree,
            &left.branches,
            &left.submodule_commits,
        ] {
            if list.len() > MAX_LISTED_NAMES || list.iter().any(|name| name.len() > MAX_TEXT_BYTES)
            {
                return Err(invalid("a left-behind list"));
            }
        }
        Ok(())
    }
}
