//! The caller rule of every control method, and the gate that applies it.
//!
//! [`caller_rule`] names one rule for each method of the public protocol. A
//! method without a rule is answered with `method_not_found` before it reaches
//! a handler, so a method cannot be served without a decision about who may
//! call it.
//!
//! The rules concern callers inside a session's process tree (see
//! [`crate::session::rights`]). They are a guard rail within one operator's
//! trust boundary, not a sandbox.

// Rust guideline compliant 2026-11-15

use protocol::{method, ProtocolError, Request, Response, SessionId};

use super::integration::PROFILE_LOCAL_ONLY_CODE;
use super::{audit, caller_class, ControlTransport, DaemonState};
use crate::session::rights::CallerClass;
use crate::session::RemovalError;

/// Who may call a method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CallerRule {
    /// Changes nothing: every caller.
    ReadOnly,
    /// Acts on a session or its attach stream: a session's tree reaches only
    /// the targets the per-session rule covers.
    SessionTarget,
    /// Acts on records of several sessions: a session's tree reaches only those
    /// of its own descendants, which the handler selects.
    OwnTree,
    /// `session.new`: the handler attests the parent link and applies the spawn
    /// list of the caller's profile.
    SpawnAttested,
    /// The owner and the owner's shells.
    OwnerOnly,
    /// The owner, or the one session the request names, placed by its process
    /// and not by what the request says about itself.
    OwnerOrSelf,
    /// The owner on the local control socket, outside every session tree.
    OwnerTerminal,
    /// Changes state of the host beyond one session: refused to a session whose
    /// profile limits its rights.
    HostMutating,
    /// A call of a peer daemon: the handler admits it on an overlay connection
    /// only, against the move allow-list and the move records.
    Peer,
    /// Open to every caller by design: session hooks and notifications run
    /// inside session trees.
    Open,
}

/// The rule of the method `name`, or `None` for a method this daemon does not
/// serve.
pub(super) fn caller_rule(name: &str) -> Option<CallerRule> {
    let rule = match name {
        method::DAEMON_HEALTH
        | method::DAEMON_DOCTOR
        | method::SUBSCRIBE
        | method::SESSION_LIST
        | method::SESSION_INSPECT
        | method::SESSION_LOSS_GROUPS
        | method::SESSION_SCREEN
        | method::SESSION_DETECTION
        | method::SESSION_OUTPUT
        | method::SESSION_SEARCH
        | method::SESSION_READ
        | method::SESSION_WAIT
        | method::SESSION_WAIT_TURN
        | method::SESSION_DIFF
        | method::INTEGRATION_STATUS
        | method::INTEGRATION_DOCTOR
        | method::HOST_INSPECT
        | method::SANDBOX_STATUS
        | method::HOST_GOVERNANCE_INSPECT
        | method::HOST_DISCOVER
        | method::HOST_RESOLVE
        | method::NOTIFICATION_LIST
        | method::PROJECT_LIST
        | method::PROJECT_SHOW
        | method::PROJECT_PROMPT
        | method::PROJECT_ACTION
        | method::PROJECT_ACTIONS
        | method::PROJECT_CANDIDATES
        | method::PACKAGE_LIST
        | method::PACKAGE_INSPECT
        | method::PACKAGE_DOCTOR
        | method::MOVE_PEERS
        | method::SESSION_PREPARED => CallerRule::ReadOnly,
        method::SESSION_STOP
        | method::SESSION_RESUME
        | method::SESSION_REMOVE
        | method::SESSION_REMOVE_ACCEPTING_UNCONFIRMED
        | method::SESSION_REMOVE_TREE
        | method::SESSION_ATTACH
        | method::SESSION_CLAIM_OWNERSHIP
        | method::SESSION_DETACH
        | method::SESSION_RESIZE
        | method::SESSION_INPUT
        | method::SESSION_SET_METADATA
        | method::SESSION_RENAME => CallerRule::SessionTarget,
        method::SESSION_RETENTION_SWEEP | method::WORKTREE_REMOVE => CallerRule::OwnTree,
        method::SESSION_NEW => CallerRule::SpawnAttested,
        method::SESSION_ADOPT
        | method::SESSION_TAKE_BACK
        | method::SESSION_KEEP
        | method::SESSION_TAKE_OVER
        | method::MOVE_ALLOW_TARGET
        | method::MOVE_ALLOW_SOURCE
        | method::PACKAGE_BIND_PROFILE
        | method::PACKAGE_CREATE_PROFILE
        | method::PACKAGE_CREATE_PRESET
        | method::PACKAGE_REMOVE_PROFILE
        | method::PACKAGE_SETUP_RESOLVE
        | method::SANDBOX_SETUP
        | method::SANDBOX_TAKE
        | method::SANDBOX_LOGIN_LIST
        | method::SANDBOX_LOGIN_REMOVE
        | method::SESSION_REMOVE_DISCARDING_WORK
        | method::PROJECT_SET_SANDBOX
        | method::PROJECT_HOOK_SCRIPTS => CallerRule::OwnerOnly,
        method::SESSION_MOVE | method::SESSION_MOVE_CANCEL => CallerRule::OwnerOrSelf,
        method::PROJECT_ANSWER_HOOKS | method::SANDBOX_LOGIN_ADD => CallerRule::OwnerTerminal,
        method::PACKAGE_INSTALL
        | method::PACKAGE_LINK
        | method::PACKAGE_SET_ENABLED
        | method::PACKAGE_SELECT
        | method::PACKAGE_UNINSTALL
        | method::PLUGIN_INDEX_APPLY
        | method::INTEGRATION_INSTALL
        | method::INTEGRATION_UNINSTALL
        | method::COMMAND_RUN
        | method::PROJECT_ADD
        | method::PROJECT_RENAME
        // Pruning also applies the own-tree rule, in the handler.
        | method::PROJECT_REMOVE
        | method::ASSISTANT_MATERIALIZE => CallerRule::HostMutating,
        method::HANDOVER_CHECK
        | method::HANDOVER_OPEN
        | method::HANDOVER_PREPARE
        | method::HANDOVER_PREPARE_COMPLETE
        | method::HANDOVER_PREPARE_DROP
        | method::HANDOVER_STAGE
        | method::HANDOVER_COMMIT
        | method::HANDOVER_RESOLVE
        | method::HANDOVER_SUPERSEDE => CallerRule::Peer,
        method::SESSION_REPORT_NATIVE_ID
        | method::SESSION_REPORT_AGENT
        | method::SESSION_RELEASE_AGENT
        | method::NOTIFICATION_CREATE => CallerRule::Open,
        _ => return None,
    };
    Some(rule)
}

/// Refuses a caller the rule does not admit, with its audit line.
///
/// Only [`CallerRule::OwnerOnly`], [`CallerRule::OwnerTerminal`] and
/// [`CallerRule::HostMutating`] are decided here; the other rules need the
/// request's target.
///
/// # Errors
///
/// Returns the `session_right_denied` response of a refused request, or
/// `local_only_method` for an [`CallerRule::OwnerTerminal`] method on a
/// remote connection.
pub(super) async fn check_caller(
    rule: CallerRule,
    request: &Request,
    state: &DaemonState,
    selected_version: protocol::ProtocolVersion,
) -> Result<(), Response> {
    if !matches!(
        rule,
        CallerRule::OwnerOnly
            | CallerRule::OwnerOrSelf
            | CallerRule::OwnerTerminal
            | CallerRule::HostMutating
    ) {
        return Ok(());
    }
    let class = caller_class(state).await;
    // A remote caller has no process to place, so it classifies as the owner.
    if rule == CallerRule::OwnerTerminal && state.transport == ControlTransport::Remote {
        let target = requested_session(request);
        audit::record_rights_refusal(request, state, &class, target, PROFILE_LOCAL_ONLY_CODE);
        return Err(Response::err(
            selected_version,
            request.id(),
            ProtocolError::new(
                protocol::ErrorClass::Daemon,
                PROFILE_LOCAL_ONLY_CODE,
                "this method is served on the local control socket only",
                Some("run the command on the host that runs the daemon".to_owned()),
            ),
        )
        .expect("deserialized request ids satisfy response validation"));
    }
    let reason = match &class {
        CallerClass::OwnerShell(_) | CallerClass::Session(_)
            if rule == CallerRule::OwnerTerminal =>
        {
            Some("owner_terminal_only")
        }
        CallerClass::Owner | CallerClass::OwnerShell(_) => None,
        CallerClass::Session(_) if rule == CallerRule::OwnerOnly => Some("owner_only"),
        // A session asks about itself alone, not about the rest of its tree.
        CallerClass::Session(caller) if rule == CallerRule::OwnerOrSelf => {
            (requested_session(request) != caller.0).then_some("owner_only")
        }
        CallerClass::Session(caller) => match state.sessions.session_profile_rights(caller).await {
            None => Some("unknown_caller"),
            Some(rights) if rights.is_limited() => Some("profile_limited"),
            Some(_) => None,
        },
        CallerClass::Unknown => Some("unknown_caller"),
        CallerClass::Unattributed => Some("unattributed_caller"),
    };
    match reason {
        None => Ok(()),
        Some(reason) => Err(Response::err(
            selected_version,
            request.id(),
            refuse(request, state, &class, requested_session(request), reason),
        )
        .expect("deserialized request ids satisfy response validation")),
    }
}

/// The session whose descendants bound what an [`CallerRule::OwnTree`] request,
/// or a worktree prune, may reach; `None` for the owner.
///
/// # Errors
///
/// Refuses a caller the daemon cannot place, with its audit line.
pub(super) async fn tree_of<'a>(
    request: &Request,
    state: &DaemonState,
    class: &'a CallerClass,
) -> Result<Option<&'a SessionId>, ProtocolError> {
    let reason = match class {
        CallerClass::Owner | CallerClass::OwnerShell(_) => return Ok(None),
        CallerClass::Session(caller) => return Ok(Some(caller)),
        CallerClass::Unknown => "unknown_caller",
        CallerClass::Unattributed => "unattributed_caller",
    };
    Err(refuse(
        request,
        state,
        class,
        requested_session(request),
        reason,
    ))
}

/// Audits a refusal and returns the error that answers it.
pub(super) fn refuse(
    request: &Request,
    state: &DaemonState,
    class: &CallerClass,
    target: &str,
    reason: &'static str,
) -> ProtocolError {
    audit::record_rights_refusal(request, state, class, target, reason);
    ProtocolError::session_right_denied(reason)
}

/// The error that answers a failed removal; a refused one is audited with the
/// session that owns the worktree.
pub(super) fn removal_error(
    request: &Request,
    state: &DaemonState,
    class: &CallerClass,
    error: RemovalError,
) -> ProtocolError {
    match error {
        RemovalError::Failed(error) => error,
        RemovalError::Outside(owner) => refuse(request, state, class, &owner, "not_descendant"),
    }
}

/// The session id a request names, for the audit line. No other parameter is
/// read into it.
fn requested_session(request: &Request) -> &str {
    request
        .params()
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
}
