//! The crash-recovery note: what a resumed agent is told about the runtime it
//! lost.
//!
//! A native recovery relaunches the agent into the conversation it had before
//! the runtime was lost, so the agent itself never saw the loss. The note is
//! the only way it learns that its background shells, subagents and monitors
//! ended, and that it should check in with its owner instead of assuming the
//! work continued.
//!
//! The template comes from the host configuration or the session's agent
//! profile; the values come from the loss record only, so no transcript
//! content and no environment value ever enters a note. Rendering lives here,
//! beside [`crate::SessionCondition`], because the daemon delivers it and a
//! client (a GUI or `pohunek doctor`) previews it with the same code.

// Rust guideline compliant 2026-12-11

use std::collections::BTreeMap;

use crate::session::SessionInfo;
use crate::template::{self, TemplateError};

/// The note a recovered session gets when neither the host configuration nor
/// the agent profile supplies a template.
///
/// It stays on one line because a runtime without bracketed paste submits what
/// it receives at the first line break. Every value is daemon-derived.
pub const DEFAULT_RECOVERY_NOTE_TEMPLATE: &str = concat!(
    "This session was recovered by pohunek after the runtime it ran in was lost ",
    "at ${lost_at} (${cause}). Any background shell task, subagent or monitor ",
    "started before that point ended with the previous runtime, so do not assume ",
    "it is still running. The last activity of this conversation was recorded at ",
    "${last_activity_at}. Briefly tell the user that this session was recovered ",
    "and what ended with it, then wait for their instruction before continuing."
);

/// The variables [`render_recovery_note`] provides, in the order the docs list
/// them.
pub const RECOVERY_NOTE_VARIABLES: &[&str] = &[
    "session_id",
    "session_name",
    "loss_detected_at",
    "lost_at",
    "cause",
    "cause_code",
    "last_activity_at",
    "recovered_at",
];

/// The value a note states for a loss detail the record does not carry.
pub const UNKNOWN_RECOVERY_NOTE_VALUE: &str = "unknown";

/// Renders the recovery note of `info` from `template`, with `recovered_at` as
/// the moment the recovery launched.
///
/// The variable set is closed ([`RECOVERY_NOTE_VARIABLES`]), so a template that
/// names anything else is refused before a byte reaches the agent.
///
/// # Errors
///
/// Returns [`TemplateError`] naming every variable the template uses that the
/// note does not define.
pub fn render_recovery_note(
    template: &str,
    info: &SessionInfo,
    recovered_at: &str,
) -> Result<String, TemplateError> {
    let runtime = info.runtime.as_ref();
    let exit = runtime.and_then(|runtime| runtime.exit.as_ref());
    let loss_detected_at = runtime
        .and_then(|runtime| runtime.loss_detected_at.clone())
        .unwrap_or_else(|| UNKNOWN_RECOVERY_NOTE_VALUE.to_owned());
    let lost_at = exit
        .and_then(|exit| exit.ended_at.clone())
        .unwrap_or_else(|| loss_detected_at.clone());
    let cause = runtime.map_or_else(
        || UNKNOWN_RECOVERY_NOTE_VALUE.to_owned(),
        crate::session::SessionRuntime::loss_message,
    );
    let cause_code = exit
        .map(|exit| exit.cause.clone())
        .or_else(|| runtime.and_then(|runtime| runtime.loss_cause.clone()))
        .or_else(|| runtime.and_then(|runtime| runtime.loss_reason.clone()))
        .unwrap_or_else(|| UNKNOWN_RECOVERY_NOTE_VALUE.to_owned());
    let session_name = info.name.clone().unwrap_or_else(|| info.id.0.clone());
    let last_activity_at = info
        .native_last_activity_at
        .clone()
        .unwrap_or_else(|| UNKNOWN_RECOVERY_NOTE_VALUE.to_owned());

    let context: BTreeMap<&str, String> = BTreeMap::from([
        ("session_id", info.id.0.clone()),
        ("session_name", session_name),
        ("loss_detected_at", loss_detected_at),
        ("lost_at", lost_at),
        ("cause", cause),
        ("cause_code", cause_code),
        ("last_activity_at", last_activity_at),
        ("recovered_at", recovered_at.to_owned()),
    ]);
    template::render(template, &context)
}

/// The variables `template` names that [`render_recovery_note`] does not
/// provide, sorted and deduplicated.
///
/// A review of a configured template needs only the template, not a session: the
/// daemon logs this list when it refuses a note, and `pohunek doctor` reports it
/// for the profile and host templates it can see. [`render_recovery_note`]
/// refuses such a template instead of writing it, so this list is what names the
/// offending variables without a loss record at hand.
#[must_use]
pub fn unknown_recovery_note_variables(template: &str) -> Vec<String> {
    template::placeholders(template)
        .into_iter()
        .filter(|name| !RECOVERY_NOTE_VARIABLES.contains(&name.as_str()))
        .collect()
}
