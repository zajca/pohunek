//! The repository hook permission methods.
//!
//! `project.allow_hooks` records digests the caller names; the daemon reads no
//! file for it, so what the permission holds is what the caller saw. Who may
//! call either method is decided by the caller rules.

// Rust guideline compliant 2026-06-26

use protocol::{
    ProjectAllowHooksParams, ProjectRevokeHooksParams, ProtocolError, Request, Response,
};

use super::project::{require_projects, run_project_blocking};
use super::util::{error_value, parse_params};
use crate::session::SessionRegistry;

/// Length of a SHA-256 digest written as hex.
const SHA256_HEX_LEN: usize = 64;

/// `project.allow_hooks`: add scripts to a project's permission.
pub(super) async fn handle_project_allow_hooks(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<ProjectAllowHooksParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let is_digest = |digest: &str| {
        digest.len() == SHA256_HEX_LEN
            && digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    };
    if !params.hooks.iter().all(|hook| is_digest(&hook.sha256)) {
        return error_value(
            request,
            ProtocolError::new(
                protocol::ErrorClass::Daemon,
                "bad_request",
                format!("every sha256 must be {SHA256_HEX_LEN} lowercase hex digits"),
                None,
            ),
        );
    }
    let projects = match require_projects(request, sessions) {
        Ok(projects) => projects,
        Err(response) => return response,
    };
    run_project_blocking(request, move || {
        projects.allow_hooks(&params.reference, params.hooks)
    })
    .await
}

/// `project.revoke_hooks`: clear a project's permission.
pub(super) async fn handle_project_revoke_hooks(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<ProjectRevokeHooksParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let projects = match require_projects(request, sessions) {
        Ok(projects) => projects,
        Err(response) => return response,
    };
    run_project_blocking(request, move || projects.revoke_hooks(&params.reference)).await
}
