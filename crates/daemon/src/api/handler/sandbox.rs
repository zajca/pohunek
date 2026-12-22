//! `sandbox.status` and `sandbox.setup`.

// Rust guideline compliant 2026-12-22

use std::path::PathBuf;

use protocol::{Request, Response, SandboxSetupParams, SandboxSetupState, SandboxStatus};

use super::util::{error_value, ok_value, parse_params};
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
            },
        );
    };
    match host.status().await {
        Ok(status) => ok_value(request, &status),
        Err(error) => error_value(request, error),
    }
}

/// `sandbox.setup`: installs the files and checks the host.
pub(super) async fn handle_setup(request: &Request, sessions: &SessionRegistry) -> Response {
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
