//! `sandbox.status`, `sandbox.setup`, `sandbox.take` and `sandbox.login.*`.

// Rust guideline compliant 2026-12-22

use std::path::PathBuf;

use protocol::{
    ErrorClass, ProtocolError, Request, Response, SandboxLoginAddParams, SandboxLoginRemoveParams,
    SandboxSetupParams, SandboxSetupState, SandboxStatus, SandboxTakeParams,
};

use super::integration::PROFILE_LOCAL_ONLY_CODE;
use super::util::{error_value, ok_value, parse_params};
use super::{ControlTransport, DaemonState};
use crate::sandbox_host::unavailable;
use crate::session::SessionRegistry;

/// `sandbox.status`: how far this host is from running a sandboxed session.
pub(super) async fn handle_status(request: &Request, sessions: &SessionRegistry) -> Response {
    let Some(host) = sessions.sandbox_host() else {
        return ok_value(
            request,
            &SandboxStatus {
                state: SandboxSetupState::Off,
                what: Some("this release does not run sandboxed sessions".to_owned()),
                remedy: None,
                version: None,
                downloads: Vec::new(),
                limits: None,
                image: None,
                kernel_warning: None,
                tools_left_out: Vec::new(),
            },
        );
    };
    match host.status().await {
        Ok(status) => ok_value(request, &status),
        Err(error) => error_value(request, error),
    }
}

/// `sandbox.setup`: installs the files and checks the host.
pub(super) async fn handle_setup(request: &Request, state: &DaemonState) -> Response {
    // The directory it names is read on this host, and only its own user sets
    // it up.
    if state.transport == ControlTransport::Remote {
        return error_value(
            request,
            ProtocolError::new(
                ErrorClass::Daemon,
                PROFILE_LOCAL_ONLY_CODE,
                "the sandbox is set up on the local control socket only",
                Some("run `pohunek sandbox setup` on the daemon's host".to_owned()),
            ),
        );
    }
    let sessions = &state.sessions;
    let params = match parse_params::<SandboxSetupParams>(request) {
        Ok(params) => params,
        Err(error) => return error_value(request, error),
    };
    let Some(host) = sessions.sandbox_host() else {
        return error_value(
            request,
            unavailable(
                "this release does not run sandboxed sessions",
                "start sessions without a sandbox",
            ),
        );
    };
    let source = params.source_directory.map(PathBuf::from);
    match host.setup(source.as_deref()).await {
        Ok(status) => ok_value(request, &status),
        Err(error) => error_value(request, error),
    }
}

/// `sandbox.take`: writes a session's work into a branch of its repository.
pub(super) async fn handle_take(request: &Request, state: &DaemonState) -> Response {
    let params = match parse_params::<SandboxTakeParams>(request) {
        Ok(params) => params,
        Err(error) => return error_value(request, error),
    };
    match state.sessions.sandbox_take(params).await {
        Ok(result) => ok_value(request, &result),
        Err(error) => error_value(request, error),
    }
}

/// `sandbox.login.add`: proposes or saves one sandbox login credential.
///
/// The credential and the consent it carries are the owner's own, typed on the
/// daemon's host; a remote connection is refused before the params are read so
/// no secret is even parsed from it.
pub(super) fn handle_login_add(request: &Request, state: &DaemonState) -> Response {
    if let Some(refusal) = login_local_only(request, state, "sandbox login add") {
        return refusal;
    }
    let params = match parse_params::<SandboxLoginAddParams>(request) {
        Ok(params) => params,
        Err(error) => return error_value(request, error),
    };
    let Some(host) = state.sessions.sandbox_host() else {
        return error_value(request, sandbox_unavailable_for_login());
    };
    let params = if let Some(runtime_name) = params.from_package.clone() {
        let Ok(runtime_id) = protocol::RuntimeId::parse(&runtime_name) else {
            return error_value(
                request,
                ProtocolError::bad_request(format!("`{runtime_name}` is not a valid runtime id")),
            );
        };
        let definition = match state.sessions.profiles().runtimes().resolve_id(&runtime_id) {
            Ok(definition) => definition,
            Err(error) => return error_value(request, error),
        };
        match crate::sandbox_host::login::apply_package_proposal(params, &definition) {
            Ok(resolved) => resolved,
            Err(error) => return error_value(request, error),
        }
    } else {
        params
    };
    match crate::sandbox_host::login::add(&host.logins_dir(), params) {
        Ok(result) => ok_value(request, &result),
        Err(error) => error_value(request, error),
    }
}

/// `sandbox.login.list`: lists every saved sandbox login, never its secret.
pub(super) fn handle_login_list(request: &Request, state: &DaemonState) -> Response {
    if let Some(refusal) = login_local_only(request, state, "sandbox login list") {
        return refusal;
    }
    let Some(host) = state.sessions.sandbox_host() else {
        return error_value(request, sandbox_unavailable_for_login());
    };
    match crate::sandbox_host::login::list(&host.logins_dir()) {
        Ok(result) => ok_value(request, &result),
        Err(error) => error_value(request, error),
    }
}

/// `sandbox.login.remove`: removes one saved sandbox login by name.
pub(super) fn handle_login_remove(request: &Request, state: &DaemonState) -> Response {
    if let Some(refusal) = login_local_only(request, state, "sandbox logout") {
        return refusal;
    }
    let params = match parse_params::<SandboxLoginRemoveParams>(request) {
        Ok(params) => params,
        Err(error) => return error_value(request, error),
    };
    let Some(host) = state.sessions.sandbox_host() else {
        return error_value(request, sandbox_unavailable_for_login());
    };
    match crate::sandbox_host::login::remove(&host.logins_dir(), &params) {
        Ok(result) => ok_value(request, &result),
        Err(error) => error_value(request, error),
    }
}

/// The local-socket-only refusal of a `sandbox.login.*` request on a remote
/// connection, or `None` when the connection is local.
fn login_local_only(request: &Request, state: &DaemonState, command: &str) -> Option<Response> {
    if state.transport != ControlTransport::Remote {
        return None;
    }
    Some(error_value(
        request,
        ProtocolError::new(
            ErrorClass::Daemon,
            PROFILE_LOCAL_ONLY_CODE,
            "sandbox logins are managed on the local control socket only",
            Some(format!("run `pohunek {command}` on the daemon's host")),
        ),
    ))
}

/// The error a `sandbox.login.*` request gets when this daemon runs no
/// sandboxed session at all.
fn sandbox_unavailable_for_login() -> ProtocolError {
    unavailable(
        "this release does not run sandboxed sessions",
        "start sessions without a sandbox",
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use protocol::{method, ProtocolError, Request, SessionId};
    use serde_json::{json, Value};

    use super::super::tests::daemon_state;
    use super::super::{handle_request, ControlTransport, DaemonState, HealthInfo};
    use crate::procwatch::{HostInspector, ProcessInspector as _};
    use crate::session::rights::CallerClass;
    use crate::session::{ControlPeer, SessionRegistry, SessionRegistryConfig};

    /// A local state over an empty registry whose caller is classified as
    /// `class`.
    fn state_for(class: CallerClass) -> DaemonState {
        let sessions = SessionRegistry::new(SessionRegistryConfig::default());
        let identity = HostInspector::new()
            .identity(std::process::id())
            .expect("read this process's identity")
            .expect("this process is live");
        let state = daemon_state(HealthInfo::new("test"), sessions)
            .with_control_peer(Some(Arc::new(ControlPeer::for_test(identity))));
        state
            .rights_class
            .set(class)
            .expect("the class is set once");
        state
    }

    /// A state over an empty registry for a remote connection, which has no
    /// process to place and classifies as the owner.
    fn remote_state() -> DaemonState {
        let sessions = SessionRegistry::new(SessionRegistryConfig::default());
        daemon_state(HealthInfo::new("test"), sessions).with_transport(ControlTransport::Remote)
    }

    /// The three `sandbox.login.*` calls with parameters a handler would
    /// accept, so a refusal is never the parameter error.
    fn login_calls() -> Vec<(&'static str, Value)> {
        vec![
            (
                method::SANDBOX_LOGIN_ADD,
                json!({
                    "name": "work",
                    "source": "api_key",
                    "origin": "https://api.example.com",
                    "secret": "sk-test-0123456789abcdef",
                }),
            ),
            (method::SANDBOX_LOGIN_LIST, json!(null)),
            (method::SANDBOX_LOGIN_REMOVE, json!({"name": "work"})),
        ]
    }

    async fn refusal(state: &DaemonState, method: &str, params: Value) -> ProtocolError {
        let request = Request::new("login-rules", method, params).expect("valid request");
        handle_request(&request, state)
            .await
            .into_result()
            .expect_err("the caller is refused")
    }

    /// L5 of design v4 section 8.4: a process inside a session is refused every
    /// login method.
    #[tokio::test]
    async fn caller_rule_refuses_every_login_method_from_inside_a_session() {
        let state = state_for(CallerClass::Session(SessionId("s-caller".to_owned())));
        for (name, params) in login_calls() {
            let error = refusal(&state, name, params).await;
            assert_eq!(error.code, "session_right_denied", "{name}: {error:?}");
            let reason = if name == method::SANDBOX_LOGIN_ADD {
                "reason=owner_terminal_only"
            } else {
                "reason=owner_only"
            };
            assert!(error.msg.contains(reason), "{name}: {}", error.msg);
        }
    }

    /// L6 of design v4 section 8.4: a remote connection is refused every login
    /// method, before the parameters or the store are read.
    #[tokio::test]
    async fn caller_rule_refuses_every_login_method_over_a_remote_connection() {
        let state = remote_state();
        for (name, params) in login_calls() {
            let error = refusal(&state, name, params).await;
            assert_eq!(error.code, "local_only_method", "{name}: {error:?}");
            assert!(
                error.msg.contains("local control socket only"),
                "{name}: {}",
                error.msg
            );
        }
    }

    /// L7 of design v4 section 8.4: an owner's shell session may list and
    /// remove logins but may not add one; `sandbox.login.add` is the owner's on
    /// a terminal outside every session.
    #[tokio::test]
    async fn caller_rule_refuses_login_add_from_an_owner_shell_session() {
        let state = state_for(CallerClass::OwnerShell(SessionId("s-shell".to_owned())));
        let (name, params) = login_calls()
            .into_iter()
            .find(|(name, _)| *name == method::SANDBOX_LOGIN_ADD)
            .expect("the add call");
        let error = refusal(&state, name, params).await;
        assert_eq!(error.code, "session_right_denied", "{error:?}");
        assert!(
            error.msg.contains("reason=owner_terminal_only"),
            "{}",
            error.msg
        );
        // The owner-only list and remove calls pass the rule and reach the
        // handler, which reports that this daemon runs no sandbox.
        for (name, params) in login_calls()
            .into_iter()
            .filter(|(name, _)| *name != method::SANDBOX_LOGIN_ADD)
        {
            let error = refusal(&state, name, params).await;
            assert_eq!(error.code, "sandbox_unavailable", "{name}: {error:?}");
        }
    }
}
