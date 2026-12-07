//! Builds the attach RPCs and runs the detach exchange.

// Rust guideline compliant 2026-12-07

use super::reconnect::AttachStreamEnd;
use super::terminal::RawTerminal;
use crate::client::Client;
use crate::commands::request_with_params;
use crate::error::CliError;
use crate::target::Target;
use protocol::{
    method, Request, SessionAttachParams, SessionDetachParams, SessionDetachResult, SessionId,
    SessionResizeParams, TerminalDimensions, ENV_DAEMON_ID, ENV_SESSION_ID, ENV_WORKER_ID,
};

// Host routing is the transport's job; the request carries only the session id
// (identical on either side), never the host. The `origin_*` pair is the
// session+daemon this client runs inside; reporting it lets the daemon reject a
// self-feeding attach (see [`self_feedback_origin`]).
#[expect(
    clippy::too_many_arguments,
    reason = "the attach request carries every optional attach attribute the daemon validates separately"
)]
pub(super) fn build_attach_request(
    target: &Target,
    initial_dimensions: Option<TerminalDimensions>,
    origin_session_id: Option<SessionId>,
    origin_daemon_id: Option<String>,
    origin_worker_id: Option<String>,
    ownership: Option<protocol::AttachOwnership>,
    client_label: Option<String>,
    stream_format: Option<protocol::AttachStreamFormat>,
    resume: Option<protocol::AttachResumePoint>,
) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_ATTACH,
        &SessionAttachParams {
            session_id: SessionId(target.session_id.clone()),
            initial_dimensions,
            origin_session_id,
            origin_daemon_id,
            origin_worker_id,
            ownership,
            client_label,
            stream_format,
            resume,
        },
    )
}

/// Non-secret label `session.inspect` shows for this attach client.
///
/// The process id disambiguates concurrent attaches from the same host without
/// exposing a path or identity. Bounded well under the daemon's 64-byte limit.
pub(super) fn attach_client_label() -> String {
    format!("cli-{}", std::process::id())
}

/// The (session, daemon instance) this attach is being launched from, when
/// reporting it lets the daemon refuse a self-feeding loop (attaching to a
/// session from inside its own terminal pipes its output back into its input).
///
/// Read from `POHUNEK_SESSION_ID` / `POHUNEK_DAEMON_ID`, which the daemon injects
/// into every session PTY, so both are present exactly when this process runs
/// inside a session's PTY. Reported regardless of the target host: the daemon
/// compares them against its OWN live instance, so a remote/loopback attach to a
/// *different* daemon (which reuses the same id string) is not falsely rejected,
/// while a same-host loopback to this daemon is correctly caught.
pub(super) fn self_feedback_origin() -> (Option<SessionId>, Option<String>, Option<String>) {
    self_feedback_origin_from(
        std::env::var(ENV_SESSION_ID).ok(),
        std::env::var(ENV_DAEMON_ID).ok(),
        std::env::var(ENV_WORKER_ID).ok(),
    )
}

/// Pure core of [`self_feedback_origin`], split out so empty-value filtering is
/// unit-testable without touching the process env.
pub(super) fn self_feedback_origin_from(
    raw_session_id: Option<String>,
    raw_daemon_id: Option<String>,
    raw_worker_id: Option<String>,
) -> (Option<SessionId>, Option<String>, Option<String>) {
    let session_id = raw_session_id.filter(|id| !id.is_empty()).map(SessionId);
    let daemon_id = raw_daemon_id.filter(|id| !id.is_empty());
    let worker_id = raw_worker_id.filter(|id| !id.is_empty());
    (session_id, daemon_id, worker_id)
}

fn build_detach_request(stream_id: &str) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_DETACH,
        &SessionDetachParams {
            stream_id: stream_id.to_owned(),
        },
    )
}

pub(super) fn build_inspect_request(target: &Target) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_INSPECT,
        &SessionId(target.session_id.clone()),
    )
}

pub(super) fn build_resize_request(
    target: &Target,
    cols: u16,
    rows: u16,
    attach: Option<&str>,
) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_RESIZE,
        &SessionResizeParams {
            session_id: SessionId(target.session_id.clone()),
            cols,
            rows,
            attach: attach.map(str::to_owned),
        },
    )
}

pub(super) fn stream_error_from_detach(detach: SessionDetachResult) -> Option<CliError> {
    detach.error.map(CliError::Protocol)
}

/// Restores the terminal and asks the daemon to detach the stream.
///
/// The attach ends as detached even when the request fails: the user asked to
/// leave, and the daemon releases the stream when its connection closes.
pub(super) async fn detach_stream(
    client: &mut Client,
    stream_id: &str,
    terminal: &mut Option<RawTerminal>,
) -> AttachStreamEnd {
    terminal.take();
    let _ = send_detach(client, stream_id).await;
    AttachStreamEnd::Detached
}

/// [`detach_stream`] for a stream that could not take all the input typed ahead
/// of the detach shortcut.
///
/// The raw stream cannot carry a typed terminal failure, so the daemon's
/// detach reply reports it, as [`finish_attach_outcome`] does for a closed
/// stream.
pub(super) async fn detach_ended_stream(
    client: &mut Client,
    stream_id: &str,
    terminal: &mut Option<RawTerminal>,
) -> Result<AttachStreamEnd, CliError> {
    terminal.take();
    if let Ok(detach) = send_detach(client, stream_id).await {
        if let Some(error) = stream_error_from_detach(detach) {
            return Err(error);
        }
    }
    Ok(AttachStreamEnd::Detached)
}

pub(super) async fn send_detach(
    client: &mut Client,
    stream_id: &str,
) -> Result<SessionDetachResult, CliError> {
    let request = build_detach_request(stream_id)?;
    let value = client.request(&request).await?;
    Ok(protocol::tolerant::from_value(value)?)
}
