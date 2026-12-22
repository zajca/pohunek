//! A runtime's transfer declaration: what of one conversation moves to another
//! host, and how the file names on that host are derived.
//!
//! A descriptor declares it in an optional `[transfer]` table (feature
//! `transfer-v1`), next to the `[config_home]` table that names the root:
//!
//! ```toml
//! [transfer]
//! handler = "jsonl-file-v1"
//! dir = "projects"
//! file_name = "{reference}.jsonl"
//! folder = "claude-cwd-v1"
//! companions = ["{reference}/"]
//! id_path = ["sessionId"]
//! cwd_header = []
//! resume_cwd_args = []
//! login_check = ["auth", "status"]
//! ```
//!
//! An optional `[transfer.trust]` table says where the agent records a trusted
//! folder ([`super::folder_trust`]).
//!
//! The handler and the folder layout are closed sets compiled into core; a
//! package supplies data only. The declaration cannot name a file outside one
//! conversation: `file_name` must be a `.jsonl` name holding `{reference}`,
//! `dir` must lie strictly below the config home, and the only companion is the
//! directory named after the reference. No key names a login file to move, and
//! the trust declaration is read, never moved.

// Rust guideline compliant 2026-12-22

use super::definition::DefinitionError;
use super::folder_trust::{FolderTrust, RawFolderTrust};
use super::transcripts::{HeadKeyPath, MAX_TRANSCRIPT_DIR_BYTES, MAX_TRANSCRIPT_DIR_COMPONENTS};
use crate::agent::is_plain_relative_path;

/// Id of the handler that moves one JSON Lines file and its companion files.
pub const JSONL_FILE_V1_HANDLER_ID: &str = "jsonl-file-v1";

/// Placeholder of the native session reference.
pub const REFERENCE_PLACEHOLDER: &str = "{reference}";

/// Placeholder of the start time the conversation header records.
pub const TIMESTAMP_PLACEHOLDER: &str = "{timestamp}";

/// Placeholder of the working directory in `resume_cwd_args`.
pub const CWD_PLACEHOLDER: &str = "{cwd}";

/// Required suffix of a conversation file name.
const CONVERSATION_SUFFIX: &str = ".jsonl";

/// Most tokens of `resume_cwd_args` or `login_check`.
const MAX_TRANSFER_ARGS: usize = 8;

/// Longest token of `resume_cwd_args` or `login_check`, in bytes.
const MAX_TRANSFER_ARG_BYTES: usize = 64;

/// How the directory and name of a conversation file follow from the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderLayout {
    /// One directory below `dir` per working directory, every character that is
    /// not an ASCII letter or digit replaced by `-` (Claude Code).
    CwdSlugV1,
    /// `YYYY/MM/DD` below `dir`, from the header's start time (Codex).
    DateV1,
    /// One directory below `dir` per working directory, `--<cwd>--` (Pi).
    PiCwdV1,
}

impl FolderLayout {
    /// Every compiled layout.
    pub const ALL: [Self; 3] = [Self::CwdSlugV1, Self::DateV1, Self::PiCwdV1];

    /// The id a descriptor names this layout by.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::CwdSlugV1 => "claude-cwd-v1",
            Self::DateV1 => "date-v1",
            Self::PiCwdV1 => "pi-cwd-v1",
        }
    }

    /// The directory levels below `dir` that hold the conversation files.
    #[must_use]
    pub fn depth(self) -> usize {
        match self {
            Self::CwdSlugV1 | Self::PiCwdV1 => 1,
            Self::DateV1 => 3,
        }
    }
}

/// A validated `[transfer]` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    dir: String,
    file_name: String,
    folder: FolderLayout,
    companions: bool,
    id_path: HeadKeyPath,
    cwd_header: Option<HeadKeyPath>,
    timestamp_path: Option<HeadKeyPath>,
    resume_cwd_args: Vec<String>,
    login_check: Vec<String>,
    login_check_conclusive: bool,
    trust: Option<FolderTrust>,
}

/// The raw `[transfer]` table.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawTransfer {
    handler: String,
    dir: String,
    file_name: String,
    folder: String,
    #[serde(default)]
    companions: Vec<String>,
    id_path: Vec<String>,
    #[serde(default)]
    cwd_header: Vec<String>,
    timestamp_path: Option<Vec<String>>,
    #[serde(default)]
    resume_cwd_args: Vec<String>,
    #[serde(default)]
    login_check: Vec<String>,
    #[serde(default)]
    login_check_conclusive: bool,
    trust: Option<RawFolderTrust>,
}

fn field(field: &'static str, reason: &'static str) -> DefinitionError {
    DefinitionError::Field { field, reason }
}

impl RawTransfer {
    pub(super) fn validated(&self) -> Result<Transfer, DefinitionError> {
        if self.handler != JSONL_FILE_V1_HANDLER_ID {
            return Err(field(
                "transfer.handler",
                "is not a transfer handler this build provides",
            ));
        }
        let bounded = self.dir.len() <= MAX_TRANSCRIPT_DIR_BYTES
            && self.dir.split('/').count() <= MAX_TRANSCRIPT_DIR_COMPONENTS;
        if !bounded || !is_plain_relative_path(&self.dir) {
            return Err(field(
                "transfer.dir",
                "must be a bounded relative path of plain components",
            ));
        }
        let folder = FolderLayout::ALL
            .into_iter()
            .find(|layout| layout.id() == self.folder)
            .ok_or_else(|| {
                field(
                    "transfer.folder",
                    "is not a folder layout this build provides",
                )
            })?;
        validate_file_name(&self.file_name)?;
        let companions = match self.companions.as_slice() {
            [] => false,
            [only] if only == "{reference}/" => true,
            _ => {
                return Err(field(
                    "transfer.companions",
                    "may only name the directory \"{reference}/\"",
                ))
            }
        };
        let id_path = HeadKeyPath::new("transfer.id_path", &self.id_path)?;
        let cwd_header = (!self.cwd_header.is_empty())
            .then(|| HeadKeyPath::new("transfer.cwd_header", &self.cwd_header))
            .transpose()?;
        let timestamp_path = self
            .timestamp_path
            .as_deref()
            .map(|keys| HeadKeyPath::new("transfer.timestamp_path", keys))
            .transpose()?;
        let needs_timestamp =
            folder == FolderLayout::DateV1 || self.file_name.contains(TIMESTAMP_PLACEHOLDER);
        if needs_timestamp != timestamp_path.is_some() {
            return Err(field(
                "transfer.timestamp_path",
                "is required exactly when the folder or file name uses the start time",
            ));
        }
        validate_args("transfer.resume_cwd_args", &self.resume_cwd_args)?;
        validate_args("transfer.login_check", &self.login_check)?;
        if self.login_check_conclusive && self.login_check.is_empty() {
            return Err(field(
                "transfer.login_check_conclusive",
                "needs a login_check",
            ));
        }
        let trust = self
            .trust
            .as_ref()
            .map(RawFolderTrust::validated)
            .transpose()?;
        Ok(Transfer {
            dir: self.dir.clone(),
            file_name: self.file_name.clone(),
            folder,
            companions,
            id_path,
            cwd_header,
            timestamp_path,
            resume_cwd_args: self.resume_cwd_args.clone(),
            login_check: self.login_check.clone(),
            login_check_conclusive: self.login_check_conclusive,
            trust,
        })
    }
}

fn validate_file_name(name: &str) -> Result<(), DefinitionError> {
    let literal =
        name.replacen(REFERENCE_PLACEHOLDER, "", 1)
            .replacen(TIMESTAMP_PLACEHOLDER, "", 1);
    let plain = literal
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
    if name.len() > MAX_TRANSCRIPT_DIR_BYTES
        || !name.contains(REFERENCE_PLACEHOLDER)
        || !name.ends_with(CONVERSATION_SUFFIX)
        || name.starts_with('.')
        || !plain
    {
        return Err(field(
            "transfer.file_name",
            "must be a plain .jsonl file name holding {reference} once",
        ));
    }
    Ok(())
}

fn validate_args(name: &'static str, args: &[String]) -> Result<(), DefinitionError> {
    let plain = |arg: &String| {
        !arg.is_empty() && arg.len() <= MAX_TRANSFER_ARG_BYTES && !arg.chars().any(char::is_control)
    };
    if args.len() > MAX_TRANSFER_ARGS || !args.iter().all(plain) {
        return Err(field(name, "must be a short list of plain arguments"));
    }
    Ok(())
}

impl Transfer {
    /// The conversation tree below the config home.
    #[must_use]
    pub fn dir(&self) -> &str {
        &self.dir
    }

    /// The conversation file name template.
    #[must_use]
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    /// How directories and names follow from the session.
    #[must_use]
    pub fn folder(&self) -> FolderLayout {
        self.folder
    }

    /// Whether the directory named after the reference moves with the file.
    #[must_use]
    pub fn companions(&self) -> bool {
        self.companions
    }

    /// Where a conversation record holds the native reference.
    #[must_use]
    pub fn id_path(&self) -> &HeadKeyPath {
        &self.id_path
    }

    /// Where the first record holds the working directory the import replaces.
    #[must_use]
    pub fn cwd_header(&self) -> Option<&HeadKeyPath> {
        self.cwd_header.as_ref()
    }

    /// Where the first record holds the conversation's start time.
    #[must_use]
    pub fn timestamp_path(&self) -> Option<&HeadKeyPath> {
        self.timestamp_path.as_ref()
    }

    /// The arguments a resume in `cwd` appends.
    #[must_use]
    pub fn resume_cwd_args(&self, cwd: &str) -> Vec<String> {
        self.resume_cwd_args
            .iter()
            .map(|arg| arg.replace(CWD_PLACEHOLDER, cwd))
            .collect()
    }

    /// The arguments of the runtime's login check; empty when it has none.
    #[must_use]
    pub fn login_check(&self) -> &[String] {
        &self.login_check
    }

    /// Whether a failed login check proves that no login exists. A check that
    /// misses a key or a provider of the configuration proves nothing.
    #[must_use]
    pub fn login_check_conclusive(&self) -> bool {
        self.login_check_conclusive
    }

    /// Where the agent records a trusted folder, when the package says.
    #[must_use]
    pub fn trust(&self) -> Option<&FolderTrust> {
        self.trust.as_ref()
    }
}
