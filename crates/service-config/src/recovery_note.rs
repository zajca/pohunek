//! The `[recovery_note]` table: whether a recovered session is told what
//! happened to it, what the note says and how long the daemon waits for a
//! prompt to type it into.

// Rust guideline compliant 2026-12-14

use std::fmt::{Display, Formatter};
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{millis, DEFAULT_INPUT_TIMING};

/// Recovery note a fresh install and a lost session's own profile-less resume
/// use when `[recovery_note]` names no mode.
///
/// The owner's decision (issue #424, D1) is that a recovered agent is told what
/// happened to it without the operator asking: a session that comes back
/// silent about the background shells, subagents and monitors that ended reads
/// as if they were still running. Automatic submission is one keystroke more
/// than a pre-fill and is what makes the note impossible to miss; a profile or
/// `[recovery_note] mode = "off"` still turns it off.
pub const DEFAULT_RECOVERY_NOTE_MODE: RecoveryNoteMode = RecoveryNoteMode::Submit;

/// Recovery-note settings of a fresh install and of a previous-schema upgrade.
///
pub const DEFAULT_RECOVERY_NOTE: RecoveryNoteSettings = RecoveryNoteSettings {
    mode: DEFAULT_RECOVERY_NOTE_MODE,
    template: None,
    ready_grace: DEFAULT_RECOVERY_NOTE_READY_GRACE,
};

/// Longest accepted `recovery_note.template` in bytes.
///
/// A note is typed into the agent's prompt, so a template larger than this is a
/// mistake: the bound keeps a corrupted or hostile file from being held in the
/// session entry. The shipped template is well under a kilobyte.
pub const MAX_RECOVERY_NOTE_TEMPLATE_BYTES: usize = 4096;

/// What the daemon does with the crash-recovery note of a resumed session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryNoteMode {
    /// Never render or write the note.
    Off,
    /// Type the note into the agent's prompt without submitting it.
    Prefill,
    /// Type the note into the agent's prompt and submit it.
    #[default]
    Submit,
}

impl RecoveryNoteMode {
    /// Returns the stable configuration string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Prefill => "prefill",
            Self::Submit => "submit",
        }
    }
}

impl Display for RecoveryNoteMode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RecoveryNoteMode {
    type Err = UnknownRecoveryNoteMode;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "prefill" => Ok(Self::Prefill),
            "submit" => Ok(Self::Submit),
            other => Err(UnknownRecoveryNoteMode {
                found: other.to_owned(),
            }),
        }
    }
}

/// A `[recovery_note] mode` value outside the documented set.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown recovery-note mode `{found}`; expected one of off, prefill, submit")]
pub struct UnknownRecoveryNoteMode {
    /// The value as written.
    pub found: String,
}

/// The crash-recovery note: whether it is written, what it says and how long
/// the daemon waits for the resumed agent to show a prompt.
///
/// The host configuration sets the default for every session and a session's
/// agent profile may override it in either direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryNoteSettings {
    /// What the daemon does with the rendered note.
    pub mode: RecoveryNoteMode,
    /// Template the note is rendered from; `None` uses the protocol's default
    /// template.
    pub template: Option<String>,
    /// How long the daemon waits for the resumed agent to show an editable
    /// prompt before it drops the note; a whole number of milliseconds within
    /// [`MIN_RECOVERY_NOTE_READY_GRACE_MS`]`..=`[`MAX_DEADLINE`](crate::MAX_DEADLINE).
    pub ready_grace: Duration,
}

/// How long a resumed session waits for an editable prompt when
/// `[recovery_note]` names no `ready_grace_ms`.
///
/// Equal to the default `[input] initial_startup_grace`: a fresh agent and a
/// recovered one paint their prompt in the same time. The two stay separate
/// knobs because the recovery may cover dozens of sessions at once.
pub const DEFAULT_RECOVERY_NOTE_READY_GRACE: Duration = DEFAULT_INPUT_TIMING.initial_startup_grace;

/// Smallest accepted `recovery_note.ready_grace_ms`; the largest is
/// [`MAX_DEADLINE`](crate::MAX_DEADLINE).
pub const MIN_RECOVERY_NOTE_READY_GRACE_MS: u64 = 1;

/// The optional `[recovery_note]` table: every key is optional and omitted
/// while it equals its default.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RawRecoveryNote {
    #[serde(
        default = "default_recovery_note_mode",
        skip_serializing_if = "is_default_recovery_note_mode"
    )]
    pub(crate) mode: RecoveryNoteMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) template: Option<String>,
    #[serde(
        default = "default_recovery_note_ready_grace_ms",
        skip_serializing_if = "is_default_recovery_note_ready_grace_ms"
    )]
    pub(crate) ready_grace_ms: u64,
}

impl RawRecoveryNote {
    /// Whether every key equals its default, so the whole table is omitted.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// A value of every key that is not its default, used only to derive the
    /// set of known keys.
    pub(crate) fn known_keys_sample() -> Self {
        Self {
            mode: RecoveryNoteMode::Prefill,
            template: Some(String::new()),
            ready_grace_ms: default_recovery_note_ready_grace_ms() + 1,
        }
    }
}

impl Default for RawRecoveryNote {
    fn default() -> Self {
        Self::from(&DEFAULT_RECOVERY_NOTE)
    }
}

impl From<&RecoveryNoteSettings> for RawRecoveryNote {
    fn from(settings: &RecoveryNoteSettings) -> Self {
        Self {
            mode: settings.mode,
            template: settings.template.clone(),
            ready_grace_ms: millis(settings.ready_grace),
        }
    }
}

fn default_recovery_note_mode() -> RecoveryNoteMode {
    DEFAULT_RECOVERY_NOTE.mode
}

fn default_recovery_note_ready_grace_ms() -> u64 {
    millis(DEFAULT_RECOVERY_NOTE.ready_grace)
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_recovery_note_mode(value: &RecoveryNoteMode) -> bool {
    *value == default_recovery_note_mode()
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_recovery_note_ready_grace_ms(value: &u64) -> bool {
    *value == default_recovery_note_ready_grace_ms()
}
