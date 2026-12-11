//! Native session references: the validated id or path a runtime resumes by.
//!
//! A [`SessionRef`] is the provenance-free value a `claude --resume <id>` or a
//! transcript-path resume consumes. Validation lives at this trust boundary:
//! empty, over-length, control-character, leading-dash, and relative-path
//! values are refused before they can become one argv element. The
//! `invalid_session_ref` error code is the durable protocol diagnostic the
//! daemon has always emitted for these refusals.

use std::path::Path;

use protocol::{ErrorClass, ProtocolError};
use serde::{Deserialize, Serialize};

fn invalid_session_ref(message: &'static str) -> ProtocolError {
    ProtocolError::new(ErrorClass::Runtime, "invalid_session_ref", message, None)
}

/// Maximum length of an id-kind native session reference, in bytes.
const MAX_SESSION_ID_LEN: usize = 512;
/// Maximum length of a path-kind native session reference, in bytes.
const MAX_SESSION_PATH_LEN: usize = 4096;

/// Whether a native session reference is an opaque id or a filesystem path.
///
/// Ported from herdr `src/agent_resume.rs`: Claude and Codex resume by id; the
/// path variant exists for agents that resume from a transcript path. Both
/// kinds feed the same resume-argv builder via [`SessionRef::value`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRefKind {
    /// An opaque native session id (e.g. `claude --resume <id>`).
    Id,
    /// An absolute filesystem path to a native session/transcript file.
    Path,
}

/// Native agent session reference used to build resume commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRef {
    kind: SessionRefKind,
    value: String,
}

impl SessionRef {
    /// Build a validated id-kind native session reference.
    ///
    /// Validation (herdr `valid_session_id`): non-empty, ≤512 bytes, no control
    /// characters.
    pub fn new(value: impl Into<String>) -> Result<Self, ProtocolError> {
        Self::id(value)
    }

    /// Build a validated id-kind native session reference.
    pub fn id(value: impl Into<String>) -> Result<Self, ProtocolError> {
        let value = value.into();
        if value.is_empty() {
            return Err(invalid_session_ref("native session id cannot be empty"));
        }
        if value.len() > MAX_SESSION_ID_LEN {
            return Err(invalid_session_ref(
                "native session id cannot exceed 512 bytes",
            ));
        }
        if value.chars().any(char::is_control) {
            return Err(invalid_session_ref(
                "native session id cannot contain control characters",
            ));
        }
        // The value is exec'd as a positional resume argument (`claude --resume
        // <id>` / `codex resume <id>`) with no `--` separator, so a leading dash
        // would be parsed by the agent CLI as a flag. Reject it at this trust
        // boundary to prevent argv flag injection from a socket-supplied id.
        if value.starts_with('-') {
            return Err(invalid_session_ref(
                "native session id cannot begin with '-'",
            ));
        }

        Ok(Self {
            kind: SessionRefKind::Id,
            value,
        })
    }

    /// Build a validated path-kind native session reference.
    ///
    /// Validation (herdr `valid_session_path`): non-empty, ≤4096 bytes, no
    /// control characters, and an absolute path.
    pub fn path(value: impl Into<String>) -> Result<Self, ProtocolError> {
        let value = value.into();
        if value.is_empty() {
            return Err(invalid_session_ref("native session path cannot be empty"));
        }
        if value.len() > MAX_SESSION_PATH_LEN {
            return Err(invalid_session_ref(
                "native session path cannot exceed 4096 bytes",
            ));
        }
        if value.chars().any(char::is_control) {
            return Err(invalid_session_ref(
                "native session path cannot contain control characters",
            ));
        }
        if !Path::new(&value).is_absolute() {
            return Err(invalid_session_ref("native session path must be absolute"));
        }

        Ok(Self {
            kind: SessionRefKind::Path,
            value,
        })
    }

    /// Whether this reference is an id or a path.
    #[must_use]
    pub fn kind(&self) -> SessionRefKind {
        self.kind
    }

    /// Native session reference value.
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ref_id_rejects_empty_control_and_overlength() {
        assert_eq!(
            SessionRef::id("").expect_err("empty id rejected").code,
            "invalid_session_ref"
        );
        assert_eq!(
            SessionRef::id("bad\nid")
                .expect_err("control char rejected")
                .code,
            "invalid_session_ref"
        );
        let too_long = "a".repeat(513);
        assert_eq!(
            SessionRef::id(too_long)
                .expect_err("over-length id rejected")
                .code,
            "invalid_session_ref"
        );
    }

    #[test]
    fn session_ref_id_rejects_leading_dash_to_block_argv_flag_injection() {
        // A native id like `--dangerously-skip-permissions` must not become a
        // resume-argv flag.
        assert_eq!(
            SessionRef::id("--resume-evil")
                .expect_err("leading-dash id rejected")
                .code,
            "invalid_session_ref"
        );
        assert_eq!(
            SessionRef::id("-x")
                .expect_err("single-dash id rejected")
                .code,
            "invalid_session_ref"
        );
        // A dash elsewhere is fine (real native ids contain hyphens).
        SessionRef::id("abc-123-def").unwrap();
    }

    #[test]
    fn session_ref_path_rejects_relative_empty_control_and_overlength() {
        assert_eq!(
            SessionRef::path("relative/path.jsonl")
                .expect_err("relative path rejected")
                .code,
            "invalid_session_ref"
        );
        assert_eq!(
            SessionRef::path("").expect_err("empty path rejected").code,
            "invalid_session_ref"
        );
        assert_eq!(
            SessionRef::path("/bad\npath")
                .expect_err("control char rejected")
                .code,
            "invalid_session_ref"
        );
        let too_long = format!("/{}", "a".repeat(4096));
        assert_eq!(
            SessionRef::path(too_long)
                .expect_err("over-length path rejected")
                .code,
            "invalid_session_ref"
        );
    }
}
