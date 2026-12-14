//! The `[attach]` table: which role a client asks for when it attaches to a
//! session for the first time, and therefore who owns a session when two
//! terminals want it.
//!
//! The daemon reports the policy through `host.inspect`; the policy itself is
//! applied by the client, because an automatic reconnect and a fresh attach
//! look the same on the wire.

// Rust guideline compliant 2026-12-14

use std::fmt::{Display, Formatter};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Role a *new* attach asks for when `[attach] ownership` names none.
///
/// The owner's decision (issue #2911) is that the terminal an operator opens
/// next owns the session: during the 0.46 sticky default a fresh attach landed
/// as a read-only viewer whose resize the daemon refused, so a detached
/// session that another terminal left attached kept garbled dimensions.
/// `last_wins` restores the pre-0.46 behaviour, where the newest attach drove
/// the PTY. An automatic reconnect is unaffected either way: it always asks for
/// `auto`, so a waking client never takes the role back from a terminal that
/// took it on purpose.
pub const DEFAULT_ATTACH_OWNERSHIP: AttachOwnershipPolicy = AttachOwnershipPolicy::LastWins;

/// Who owns an attached session when a client attaches for the first time.
///
/// The policy is reported by `host.inspect` as
/// [`attach_default_ownership`](crate::AttachOwnershipPolicy) and applied by the
/// client: the daemon resolves the role the request names and treats a bare
/// `auto` request the way it always has, because an automatic reconnect is
/// indistinguishable from a fresh attach on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AttachOwnershipPolicy {
    /// A new attach asks for the owner role and takes the session from the
    /// client that has it.
    #[default]
    LastWins,
    /// A new attach asks for `auto`: it owns the session only when the role is
    /// free or its reservation lapsed, and is a viewer otherwise.
    Sticky,
}

impl AttachOwnershipPolicy {
    /// Returns the stable configuration string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LastWins => "last_wins",
            Self::Sticky => "sticky",
        }
    }
}

impl Display for AttachOwnershipPolicy {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AttachOwnershipPolicy {
    type Err = UnknownAttachOwnershipPolicy;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "last_wins" => Ok(Self::LastWins),
            "sticky" => Ok(Self::Sticky),
            other => Err(UnknownAttachOwnershipPolicy {
                found: other.to_owned(),
            }),
        }
    }
}

/// An `[attach] ownership` value outside the documented set.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown attach ownership `{found}`; expected one of last_wins, sticky")]
pub struct UnknownAttachOwnershipPolicy {
    /// The value as written.
    pub found: String,
}

/// The optional `[attach]` table: its key is optional and omitted while it
/// equals its default.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RawAttach {
    #[serde(
        default = "default_attach_ownership",
        skip_serializing_if = "is_default_attach_ownership"
    )]
    pub(crate) ownership: AttachOwnershipPolicy,
}

impl RawAttach {
    /// Whether the table equals its defaults, so it is omitted entirely.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// A value of the key that is not its default, used only to derive the set
    /// of known keys.
    pub(crate) fn known_keys_sample() -> Self {
        Self {
            ownership: AttachOwnershipPolicy::Sticky,
        }
    }
}

impl Default for RawAttach {
    fn default() -> Self {
        Self::from(DEFAULT_ATTACH_OWNERSHIP)
    }
}

impl From<AttachOwnershipPolicy> for RawAttach {
    fn from(ownership: AttachOwnershipPolicy) -> Self {
        Self { ownership }
    }
}

fn default_attach_ownership() -> AttachOwnershipPolicy {
    DEFAULT_ATTACH_OWNERSHIP
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_attach_ownership(value: &AttachOwnershipPolicy) -> bool {
    *value == DEFAULT_ATTACH_OWNERSHIP
}
