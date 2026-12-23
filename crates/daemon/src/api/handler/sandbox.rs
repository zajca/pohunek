//! `sandbox.status` and `sandbox.setup`.

// Rust guideline compliant 2026-12-22

use std::path::PathBuf;

use protocol::{
    ErrorClass, ProtocolError, Request, Response, SandboxSetupParams, SandboxSetupState,
    SandboxStatus, SandboxTakeParams,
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
