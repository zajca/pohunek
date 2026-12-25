//! CLI command implementations.
//!
//! Milestone 2 commands: `doctor`, `daemon start`, and `health`/`status`. Each
//! command supports `--json` where the plan calls for machine-readable output
//! (see `docs/cli.md`).

use protocol::{ProtocolError, Request, CLIENT_PROTOCOL_VERSIONS};
use serde::Serialize;

use crate::error::CliError;

pub(crate) mod agent_skill;
pub(crate) mod assistant;
pub(crate) mod attach;
pub(crate) mod bridge;
pub(crate) mod command_line;
pub(crate) mod daemon;
pub(crate) mod discovery_cache;
pub(crate) mod doctor;
pub(crate) mod health;
pub(crate) mod hooks_question;
pub(crate) mod host;
pub(crate) mod host_fanout;
pub(crate) mod integration;
pub(crate) mod move_hosts;
pub(crate) mod notifications;
pub(crate) mod plugin;
pub(crate) mod plugin_index;
pub(crate) mod plugin_profile;
pub(crate) mod plugin_run;
pub(crate) mod profile_bind;
pub(crate) mod profile_fold;
pub(crate) mod project;
pub(crate) mod project_hooks;
pub(crate) mod prompt;
pub(crate) mod sandbox;
pub(crate) mod sandbox_login;
pub(crate) mod service;
pub(crate) mod session;
pub(crate) mod session_detection;
pub(crate) mod session_labels;
pub(crate) mod session_move;
pub(crate) mod session_new;
pub(crate) mod session_recover;
pub(crate) mod session_warning;
pub(crate) mod setup;
pub(crate) mod setup_assistant;
pub(crate) mod setup_hooks;
pub(crate) mod setup_host;
pub(crate) mod upgrade_assistant;

/// Render a command result as the pretty-printed JSON document (with a trailing
/// newline) emitted under `--json`.
///
/// One place defines the `--json` success shape so every read/automation command
/// serializes its result type identically and a script receives exactly one JSON
/// document on stdout.
pub(crate) fn render_json<T: Serialize + ?Sized>(value: &T) -> Result<String, CliError> {
    render_json_document(&JsonEnvelope::<T> {
        cli_version: env!("CARGO_PKG_VERSION"),
        protocol: CLIENT_PROTOCOL_VERSIONS,
        ok: Some(value),
        err: None,
    })
}

/// Render a typed error in the same versioned process envelope as successes.
pub(crate) fn render_json_error(error: &ProtocolError) -> Result<String, CliError> {
    render_json_error_with(error)
}

/// Render an error object in the versioned process envelope.
///
/// `error` serializes as the standard `{class, code, msg, recover?}` object,
/// optionally followed by command-specific fields (for example a
/// [`ProtocolError`] flattened beside an `exit_code`). The fields stay a CLI
/// envelope detail; the protocol's error type is unchanged.
pub(crate) fn render_json_error_with<E: Serialize + ?Sized>(error: &E) -> Result<String, CliError> {
    render_json_document(&JsonEnvelope::<(), E> {
        cli_version: env!("CARGO_PKG_VERSION"),
        protocol: CLIENT_PROTOCOL_VERSIONS,
        ok: None,
        err: Some(error),
    })
}

#[derive(Serialize)]
struct JsonEnvelope<'a, T: ?Sized, E: ?Sized = ProtocolError> {
    cli_version: &'static str,
    protocol: protocol::ProtocolVersionRange,
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<&'a T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    err: Option<&'a E>,
}

fn render_json_document<T: Serialize + ?Sized>(value: &T) -> Result<String, CliError> {
    Ok(format!("{}\n", serde_json::to_string_pretty(value)?))
}

#[cfg(test)]
pub(crate) fn parse_json_ok<T: serde::de::DeserializeOwned>(document: &str) -> T {
    let envelope: serde_json::Value = serde_json::from_str(document).expect("parse JSON envelope");
    serde_json::from_value(envelope["ok"].clone()).expect("parse JSON success payload")
}

/// Build a unique correlation id for a single control request.
///
/// Delegates to the public SDK helper so the CLI and direct SDK callers
/// share one request-id convention.
pub(crate) fn request_id(method: &str) -> String {
    pohunek_client::next_request_id(method)
}

/// Build a control [`Request`] for `method` carrying `params` as its JSON body.
///
/// One place defines the request envelope every command sends: a fresh per-call
/// [`request_id`] plus the `serde_json`-serialized params. Centralizing it keeps
/// the id format and the params encoding identical across `session`, `project`,
/// `attach`, `host`, and `assistant`, so a daemon sees byte-identical envelopes
/// regardless of which command emitted them.
///
/// # Errors
///
/// Returns [`CliError`] when `params` cannot be serialized to JSON.
pub(crate) fn request_with_params<T>(method: &str, params: &T) -> Result<Request, CliError>
where
    T: Serialize + ?Sized,
{
    Ok(
        Request::new(request_id(method), method, serde_json::to_value(params)?)
            .map_err(pohunek_client::ClientError::from)?,
    )
}
