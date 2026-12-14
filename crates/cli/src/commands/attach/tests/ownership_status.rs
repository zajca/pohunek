//! The attach dialog's status snapshot and the role header it renders.
//!
//! A submodule of the `attach` test module, so every helper of the attach tests
//! stays reachable through `super`.

// Rust guideline compliant 2026-12-14

use serde_json::{json, Value};

use super::super::ownership::AttachRole;
use super::*;

/// One client entry of a `session.inspect` ownership view or of an
/// `attach_ownership` payload. Optional fields a real daemon also reports are
/// left out where the test does not read them.
fn ownership_client(stream_id: &str, since_ms: u64, owner: bool, connected: bool) -> Value {
    json!({
        "stream_id": stream_id,
        "client_label": format!("cli-{stream_id}"),
        "since_ms": since_ms,
        "owner": owner,
        "connected": connected
    })
}

/// An `attach_ownership` event payload for one session.
fn ownership_event(session_id: &str, clients: &[Value]) -> Value {
    json!({
        "event": "attach_ownership",
        "session_id": session_id,
        "ownership": { "clients": clients }
    })
}

/// The header's `role:` row follows the `attach_ownership` event, so a viewer
/// whose owner disconnected sees itself promoted without reconnecting, and a
/// client displaced by another client's claim stops reading `owner`.
/// (#2911, review finding `role-header-not-live`)
#[test]
fn attach_status_role_follows_ownership_events_without_a_reconnect() {
    let mut snapshot = AttachStatusSnapshot::unknown("local", "s-42");
    snapshot.stream_id = "a-viewer".to_owned();
    // The inspect an attach starts with reports the role this stream holds.
    snapshot.update_from_session_value(&json!({
        "id": "s-42",
        "attach_ownership": {
            "owner": ownership_client("a-owner", 1, true, true),
            "clients": [
                ownership_client("a-owner", 1, true, true),
                ownership_client("a-viewer", 2, false, true)
            ]
        }
    }));
    assert_eq!(snapshot.role, AttachRole::Viewer);
    assert!(
        render_dialog_header(&snapshot).contains(&"role: viewer".to_owned()),
        "the header names the role of this stream"
    );

    // The owner's grace lapsed: the daemon promotes this stream and publishes
    // the new roles, so the header follows without reconnecting.
    snapshot.update_from_event_value(&ownership_event(
        "s-42",
        &[
            ownership_client("a-owner", 1, false, false),
            ownership_client("a-viewer", 2, true, true),
        ],
    ));
    assert_eq!(snapshot.role, AttachRole::Owner);
    assert!(
        render_dialog_header(&snapshot).contains(&"role: owner".to_owned()),
        "a promotion moves the header role"
    );

    // A `take` displaces this stream: it stays connected as a viewer.
    snapshot.update_from_event_value(&ownership_event(
        "s-42",
        &[
            ownership_client("a-viewer", 2, false, true),
            ownership_client("a-take", 3, true, true),
        ],
    ));
    assert_eq!(snapshot.role, AttachRole::Viewer);

    // Another session's roles never move this header.
    snapshot.update_from_event_value(&ownership_event(
        "s-99",
        &[ownership_client("a-viewer", 1, true, true)],
    ));
    assert_eq!(snapshot.role, AttachRole::Viewer);

    // A view without this stream's entry leaves the role unknown instead of
    // keeping a role the daemon no longer reports.
    snapshot.update_from_event_value(&ownership_event(
        "s-42",
        &[ownership_client("a-take", 3, true, true)],
    ));
    assert_eq!(snapshot.role, AttachRole::Unknown);
}

#[test]
fn attach_status_snapshot_updates_from_inspect_and_event_payloads() {
    let mut snapshot = AttachStatusSnapshot::unknown("local", "s-42");

    snapshot.update_from_session_value(&json!({
        "id": "s-42",
        "name": "review branch",
        "agent": "claude",
        "active_agent": "codex",
        "state": "running",
        "activity": "working",
        "project_id": "p-abc123",
        "project_label": "ui"
    }));
    assert!(
        render_dialog_header(&snapshot).contains(&"project: ui".to_owned()),
        "header should include the project label"
    );
    assert_eq!(snapshot.agent, "claude->codex");
    assert_eq!(snapshot.state, "running");
    assert_eq!(snapshot.activity, "working");

    snapshot.update_from_event_value(&json!({
        "event": "agent_state",
        "session_id": "s-42",
        "activity": "blocked"
    }));
    assert_eq!(snapshot.activity, "blocked");

    snapshot.update_from_event_value(&json!({
        "event": "session_updated",
        "session": {
            "id": "s-42",
            "agent": "shell",
            "active_agent": "claude",
            "state": "done"
        }
    }));
    assert_eq!(snapshot.agent, "shell->claude");
    assert_eq!(snapshot.state, "done");
    assert_eq!(snapshot.activity, "blocked");

    snapshot.update_from_event_value(&json!({
        "event": "agent_state",
        "session_id": "s-99",
        "activity": "idle"
    }));
    assert_eq!(snapshot.activity, "blocked");
}
