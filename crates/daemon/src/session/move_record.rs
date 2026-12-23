//! The `record` object of a move's manifest: the session fields that travel.
//!
//! Everything the target resolves itself (program, arguments, paths, project,
//! profile revision) stays out.

// Rust guideline compliant 2026-06-26

use std::collections::BTreeMap;

use protocol::SpawnedBy;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::checkpoint::ContentError;
use crate::store::LaunchRights;

/// The session record fields a move carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MovedRecord {
    /// Owner-set display name.
    pub(crate) name: Option<String>,
    /// Name of the agent profile, resolved again on the target.
    pub(crate) agent: String,
    /// The choice each profile option launched with.
    pub(crate) agent_options: BTreeMap<String, String>,
    /// Owner-controlled metadata.
    pub(crate) metadata: BTreeMap<String, String>,
    /// Who created the session.
    pub(crate) spawned_by: Option<SpawnedBy>,
    /// Terminal width.
    pub(crate) cols: u16,
    /// Terminal height.
    pub(crate) rows: u16,
    /// Whether the session skips the in-repository hooks.
    pub(crate) skip_repo_hooks: bool,
    /// The rights the session was launched with.
    pub(crate) launch_rights: Option<LaunchRights>,
    /// Base branch of the session's worktree.
    pub(crate) base_branch: String,
    /// When the session was created (RFC 3339).
    pub(crate) created_at: String,
    /// Where the worktree was on the source, to tell the agent. Never used
    /// as a path.
    pub(crate) worktree_path: String,
}

impl MovedRecord {
    /// Reads the record object of a manifest.
    ///
    /// # Errors
    ///
    /// `invalid_manifest` for a missing, mistyped or unknown field.
    pub(crate) fn from_manifest(record: &Map<String, Value>) -> Result<Self, ContentError> {
        serde_json::from_value(Value::Object(record.clone())).map_err(|_invalid| {
            ContentError::refused("invalid_manifest", "the session record is invalid")
        })
    }
}
