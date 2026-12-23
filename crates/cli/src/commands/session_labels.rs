//! Labels of `session inspect` fields that carry a structure of their own.

// Rust guideline compliant 2026-06-26

use std::fmt::Write as _;

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::session::format_age;
use protocol::SessionInfo;
use serde::Serialize;

use super::plugin::sanitize;

/// The ownership row: the current owner's label and how many clients are
/// attached to the session, as the daemon reported the view.
pub(super) fn attach_ownership_label(
    ownership: Option<&protocol::SessionAttachOwnership>,
) -> String {
    let Some(ownership) = ownership else {
        return "<none>".to_owned();
    };
    let clients = ownership.clients.len();
    match ownership.owner.as_ref() {
        Some(owner) => format!(
            "{} ({clients} attached)",
            owner.client_label.as_deref().unwrap_or("<unlabelled>")
        ),
        None => format!("none ({clients} attached)"),
    }
}

/// Who owns the session and where its latest move stands.
pub(super) fn custody_label(info: &SessionInfo) -> String {
    let Some(custody) = info.custody.as_ref() else {
        return "<none>".to_owned();
    };
    let mut label = wire_name(&custody.state);
    if let Some(peer) = &custody.peer {
        let _ = write!(label, " peer={}", sanitize(&peer.label));
    }
    if let Some(step) = custody.move_step {
        let _ = write!(label, " step={}", wire_name(&step));
    }
    if let Some(reason) = &custody.reason {
        let _ = write!(label, " reason={}", sanitize(reason));
    }
    label
}

/// What was sent ahead of a move: how old the state the other host holds is,
/// which host, and why nothing more is sent.
pub(super) fn preparation_label(info: &SessionInfo, now_ms: u64) -> String {
    let Some(preparation) = info.preparation.as_ref() else {
        return "<none>".to_owned();
    };
    let age = preparation
        .prepared_at
        .as_deref()
        .and_then(|at| OffsetDateTime::parse(at, &Rfc3339).ok())
        .and_then(|at| u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok())
        .map_or_else(
            || "nothing".to_owned(),
            |at| format_age(now_ms.saturating_sub(at)),
        );
    let mut label = format!("{age} on {}", sanitize(&preparation.peer.label));
    if let Some(paused) = &preparation.paused {
        let _ = write!(label, " paused={}", sanitize(paused));
    }
    label
}

/// The protocol's own spelling of a unit value.
fn wire_name(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}
