//! The Codex model-request hooks the state hook script is registered for.
//!
//! `PreModelRequest` and `PostModelRequest` fire around every model request of
//! Codex 0.164.0 and later. The state script reports a child's request (it
//! carries an `agent_id`) as a subagent start, and a cancelled or failed
//! request as a stop with that outcome; a root request claims nothing.

// Rust guideline compliant 2026-12-05

use std::path::Path;

use serde_json::{json, Value};

use super::{
    hook_command, CodexManagedHook, HookSpec, HOOK_ACTION, HOOK_TIMEOUT_SECS,
    SUBAGENT_START_ACTION, SUBAGENT_STOP_ACTION,
};

#[cfg(all(test, unix))]
#[path = "model_request_tests.rs"]
mod tests;

/// Action argument passed to the Codex state hook script before each model
/// request; a request that carries an `agent_id` is a running subagent turn.
pub(super) const PRE_ACTION: &str = "model-request-pre";
/// Action argument passed to the Codex state hook script after each model
/// request; a cancelled or failed request of a subagent ends its turn.
pub(super) const POST_ACTION: &str = "model-request-post";
/// Codex lifecycle event fired before each model request.
pub(super) const PRE_EVENT: &str = "PreModelRequest";
/// Codex lifecycle event fired after each model request.
pub(super) const POST_EVENT: &str = "PostModelRequest";
/// Codex trust identity name for `PreModelRequest`.
pub(super) const PRE_TRUST_EVENT: &str = "pre_model_request";
/// Codex trust identity name for `PostModelRequest`.
pub(super) const POST_TRUST_EVENT: &str = "post_model_request";

/// Whether the managed hook of Codex `event` is registered with `async: true`.
///
/// Codex awaits a synchronous `PreModelRequest` hook before it sends the
/// request, and a synchronous `PostModelRequest` hook makes it hold tool
/// dispatch until the hook returns. Both fire on every request, so they run
/// on Codex's background task.
pub(super) fn event_runs_async(event: &str) -> bool {
    matches!(event, PRE_EVENT | POST_EVENT)
}

/// [`event_runs_async`] for a Codex trust identity name.
pub(super) fn trust_event_runs_async(trust_event: &str) -> bool {
    matches!(trust_event, PRE_TRUST_EVENT | POST_TRUST_EVENT)
}

/// The command handler a managed hook of `event` is registered with.
pub(super) fn command_handler(event: &str, command: &str) -> Value {
    let mut handler =
        json!({ "type": "command", "command": command, "timeout": HOOK_TIMEOUT_SECS });
    if event_runs_async(event) {
        handler["async"] = Value::Bool(true);
    }
    handler
}

/// The registrations the doctor expects for the two hooks.
pub(super) fn specs(state_path: &Path) -> [HookSpec; 2] {
    [
        HookSpec {
            label: "Codex PreModelRequest".to_owned(),
            event: PRE_EVENT,
            command: hook_command(state_path, PRE_ACTION),
            matcher: None,
            trust_event: Some(PRE_TRUST_EVENT),
        },
        HookSpec {
            label: "Codex PostModelRequest".to_owned(),
            event: POST_EVENT,
            command: hook_command(state_path, POST_ACTION),
            matcher: None,
            trust_event: Some(POST_TRUST_EVENT),
        },
    ]
}

/// The two hooks the Codex installer registers.
pub(super) fn managed_hooks(hook_path: &Path) -> [CodexManagedHook; 2] {
    [
        CodexManagedHook {
            event: PRE_EVENT,
            trust_event: PRE_TRUST_EVENT,
            command: hook_command(hook_path, PRE_ACTION),
        },
        CodexManagedHook {
            event: POST_EVENT,
            trust_event: POST_TRUST_EVENT,
            command: hook_command(hook_path, POST_ACTION),
        },
    ]
}

/// The commands of the Codex state hook script that install and uninstall own.
pub(super) fn codex_state_hook_commands(hook_path: &Path) -> Vec<String> {
    [
        HOOK_ACTION,
        SUBAGENT_START_ACTION,
        SUBAGENT_STOP_ACTION,
        PRE_ACTION,
        POST_ACTION,
    ]
    .map(|action| hook_command(hook_path, action))
    .to_vec()
}
