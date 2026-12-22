//! The repository hook permission methods and the question of a resume.
//!
//! `project.answer_hooks` records digests the caller names; the daemon reads no
//! file for it, so what the permission holds is what the caller saw. Who may
//! call each method is decided by the caller rules.

// Rust guideline compliant 2026-06-26

use std::path::PathBuf;

use protocol::{
    HookReview, ProjectAllowHooksParams, ProjectAnswerHooksParams, ProjectHookScriptsParams,
    ProjectRevokeHooksParams, ProtocolError, RepoHookScript, Request, Response, SessionId,
    SessionWarning,
};

use super::project::{require_projects, run_project_blocking};
use super::util::{error_value, parse_params};
use crate::session::SessionRegistry;

/// Length of a SHA-256 digest written as hex.
const SHA256_HEX_LEN: usize = 64;

/// The error of a list that holds something other than digests.
fn invalid_digest(hooks: &[RepoHookScript]) -> Option<ProtocolError> {
    let is_digest = |digest: &str| {
        digest.len() == SHA256_HEX_LEN
            && digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    };
    (!hooks.iter().all(|hook| is_digest(&hook.sha256))).then(|| {
        ProtocolError::new(
            protocol::ErrorClass::Daemon,
            "bad_request",
            format!("every sha256 must be {SHA256_HEX_LEN} lowercase hex digits"),
            None,
        )
    })
}

/// `project.hook_scripts`: the hook scripts of a checkout or a commit of a
/// project, each with the answer on record.
pub(super) async fn handle_project_hook_scripts(
    request: &Request,
    sessions: &SessionRegistry,
    answerable: bool,
) -> Response {
    let params = match parse_params::<ProjectHookScriptsParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let projects = match require_projects(request, sessions) {
        Ok(projects) => projects,
        Err(response) => return response,
    };
    let requires_post_create = sessions.requires_post_create();
    let search_path = sessions.refreshed_search_path().await;
    run_project_blocking(request, move || {
        projects
            .hook_scripts(&params, requires_post_create, &search_path)
            .map(|review| HookReview {
                answerable,
                ..review
            })
    })
    .await
}

/// `project.answer_hooks`: record the owner's answer on scripts.
pub(super) async fn handle_project_answer_hooks(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<ProjectAnswerHooksParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    if let Some(err) = invalid_digest(&params.hooks) {
        return error_value(request, err);
    }
    let projects = match require_projects(request, sessions) {
        Ok(projects) => projects,
        Err(response) => return response,
    };
    let requires_post_create = sessions.requires_post_create();
    run_project_blocking(request, move || {
        projects.answer_hooks(
            &params.reference,
            params.hooks,
            params.allow,
            requires_post_create,
        )
    })
    .await
}

/// `project.allow_hooks`: add scripts to a project's permission.
pub(super) async fn handle_project_allow_hooks(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<ProjectAllowHooksParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    if let Some(err) = invalid_digest(&params.hooks) {
        return error_value(request, err);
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

/// Judges the scripts the resume of `id` can fire: the line the answer carries,
/// or `hook_answer_needed` when `ask` is set.
///
/// A session without a project, one that skips the in-repo layer and one the
/// resume itself refuses have nothing to judge.
///
/// # Errors
///
/// `hook_answer_needed`.
pub(super) async fn resume_check(
    sessions: &SessionRegistry,
    id: &SessionId,
    ask: bool,
) -> Result<Option<SessionWarning>, ProtocolError> {
    let Ok(session) = sessions.inspect(id).await else {
        return Ok(None);
    };
    let (Some(projects), Some(project_id), false) = (
        sessions.projects(),
        session.project_id.as_deref(),
        session.skip_repo_hooks,
    ) else {
        return Ok(None);
    };
    let Some(project) = projects.find_by_id(project_id)? else {
        return Ok(None);
    };
    let directory: PathBuf = session.cwd.clone();
    let repository = session.worktree_path.is_some().then(|| {
        session
            .repo
            .clone()
            .unwrap_or_else(|| project.repo_root.clone())
    });
    sessions
        .check_hook_answers(project, directory, repository, ask)
        .await
}
