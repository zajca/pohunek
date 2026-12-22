//! The repository hook permission methods and the notice of scripts that are
//! off.
//!
//! `project.allow_hooks` records digests the caller names; the daemon reads no
//! file for it, so what the permission holds is what the caller saw. Who may
//! call either method is decided by the caller rules.

// Rust guideline compliant 2026-06-26

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use pohunek_service_config::repo_hooks::{self, Script};
use protocol::{
    ProjectAllowHooksParams, ProjectRevokeHooksParams, ProtocolError, RepoHookKind, Request,
    Response, SessionInfo, SessionWarning, SessionWarningKind,
};
use tracing::warn;

use super::project::{require_projects, run_project_blocking};
use super::util::{error_value, parse_params};
use crate::session::SessionRegistry;
use crate::store::ProjectRecord;
use crate::worktree::shell_word;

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

/// Adds to `session` the warning that its project has hook scripts that are
/// off, unless the same set was announced before.
///
/// The warning is part of the create's answer only. A failure to read or
/// record the notice leaves the answer without it.
pub(super) async fn add_off_notice(sessions: &SessionRegistry, session: &mut SessionInfo) {
    let (Some(projects), Some(project_id), false) = (
        sessions.projects(),
        session.project_id.clone(),
        session.skip_repo_hooks,
    ) else {
        return;
    };
    let cwd = session.cwd.clone();
    let worktree = session.worktree_path.clone();
    let repository = session.repo.clone();
    let notice = tokio::task::spawn_blocking(move || {
        off_notice(
            &projects,
            &project_id,
            &cwd,
            worktree.as_deref(),
            repository.as_deref(),
        )
    })
    .await;
    match notice {
        Ok(Ok(warning)) => session.warnings.extend(warning),
        Ok(Err(err)) => warn!(error = %err, "the repository hook notice was skipped"),
        Err(err) => warn!(error = %err, "the repository hook notice task failed"),
    }
}

fn off_notice(
    projects: &crate::project::ProjectManager,
    project_id: &str,
    cwd: &Path,
    worktree: Option<&Path>,
    repository: Option<&Path>,
) -> Result<Option<SessionWarning>, ProtocolError> {
    let Some(record) = projects.find_by_id(project_id)? else {
        return Ok(None);
    };
    // Session hooks are read from the session's directory, `post-create` and
    // `pre-remove` from its worktree, and `pre-create` and `post-remove` from
    // the repository the worktree was created from.
    let repository = repository.unwrap_or(&record.repo_root);
    let named = worktree.unwrap_or(cwd);
    let mut checkouts: Vec<PathBuf> = vec![cwd.to_path_buf()];
    checkouts.extend(
        worktree
            .filter(|worktree| *worktree != cwd)
            .map(Path::to_path_buf),
    );
    let mut scripts: Vec<(RepoHookKind, Script)> = Vec::new();
    for checkout in &checkouts {
        scripts.extend(
            repo_hooks::scripts(checkout, checkout)
                .into_iter()
                .filter(|(event, _)| !repo_hooks::FROM_REPOSITORY.contains(event)),
        );
    }
    scripts.extend(
        repo_hooks::FROM_REPOSITORY.map(|event| (event, repo_hooks::read(repository, event))),
    );
    let off = off_scripts(&record, scripts);
    let digest = (!off.is_empty()).then(|| {
        let mut lines = String::new();
        for (event, identity) in &off {
            // Writing to a `String` cannot fail.
            let _ = writeln!(lines, "{} {identity}", event.as_str());
        }
        repo_hooks::sha256_hex(lines.as_bytes())
    });
    if !projects.announce_hooks(&record, digest)? {
        return Ok(None);
    }
    let mut events: Vec<&str> = off.iter().map(|(event, _)| event.as_str()).collect();
    events.dedup();
    // What `allow --checkout <named>` covers.
    let covered = off_scripts(&record, repo_hooks::scripts(named, &record.repo_root));
    let mut checkouts_to_allow = Vec::new();
    if off.iter().any(|script| covered.contains(script)) {
        checkouts_to_allow.push(named);
    }
    if off.iter().any(|script| !covered.contains(script)) {
        checkouts_to_allow.push(repository);
    }
    let commands: Vec<String> = checkouts_to_allow
        .into_iter()
        .map(|checkout| {
            format!(
                "pohunek project hooks allow {project_id} --checkout {}",
                shell_word(&checkout.display().to_string())
            )
        })
        .collect();
    Ok(Some(SessionWarning {
        kind: SessionWarningKind::Hook,
        message: format!(
            "Repository hooks of this project are off: {}.",
            events.join(", ")
        ),
        detail: Some(format!(
            "Review and allow them on this host, in a terminal outside pohunek sessions: {}",
            commands.join(" && ")
        )),
    }))
}

/// The scripts among `scripts` that do not run, each as its event and what
/// identifies it, sorted and without repeats.
fn off_scripts(
    record: &ProjectRecord,
    scripts: Vec<(RepoHookKind, Script)>,
) -> Vec<(RepoHookKind, String)> {
    let mut off = Vec::new();
    for (event, script) in scripts {
        let identity = match script {
            Script::Absent => continue,
            Script::Ready { sha256, .. } => {
                let allowed = record
                    .allowed_hooks
                    .iter()
                    .any(|hook| hook.event == event && hook.sha256 == sha256);
                if allowed {
                    continue;
                }
                sha256
            }
            // The reason, not the path: each worktree has its own path.
            Script::Unusable { reason, .. } => reason.to_string(),
        };
        off.push((event, identity));
    }
    off.sort();
    off.dedup();
    off
}
