//! Where a sandboxed session starts: the commit a worktree of the same
//! request would be built from, fetched where a worktree would fetch it.
//!
//! No worktree is made and no branch of the host is created or moved: the work
//! stays in the sandbox until it is taken.

// Rust guideline compliant 2026-12-23

use std::path::Path;

use protocol::{
    BranchSource, ErrorClass, FetchedRef, ProtocolError, SessionWarning, SessionWarningKind,
};

use super::fetch::FetchedBase;
use super::fetch_ref::{self, session_fetched_ref_name};
use super::remote::remote_start;
use super::repo_hooks::RepoHookLayer;
use super::{
    branch_exists, error, git_capture, is_git_repo, validate_git_ref_arg, GitScope,
    WorktreeManager, WorktreeRequest,
};

/// The commits a sandboxed session starts with. While it lives, the fetched
/// ones stay referenced in the repository.
#[derive(Debug)]
pub(crate) struct StartPoint {
    /// The commit the work starts from.
    pub(crate) commit: String,
    /// What a `fetch_ref` request gets inside the sandbox.
    pub(crate) fetched_ref: Option<FetchedRef>,
    /// What the caller has to know about the choice.
    pub(crate) warnings: Vec<SessionWarning>,
    _guards: Vec<FetchedBase>,
}

/// The start of the sandboxed session `req` describes, where
/// `checked_out` is the checkout whose `HEAD` counts without a base.
///
/// With `named`, the caller chose the branch: where it exists, the session
/// starts from it, as a worktree would check it out. A name the daemon
/// derived never picks up a branch that happens to carry it. Repository hooks never run.
///
/// # Errors
///
/// The errors [`WorktreeManager::bind`] returns for the same request before it makes
/// anything, and `invalid_base_branch` for a checkout without a commit.
pub(crate) fn start_point(
    req: &WorktreeRequest,
    named: bool,
    checked_out: &Path,
    search_path: &crate::runtime::SearchPath,
) -> Result<StartPoint, ProtocolError> {
    let git = &GitScope::new(RepoHookLayer::of_session(true), search_path);
    validate_git_ref_arg(&req.branch, "branch")?;
    if let Some(base) = req.base_branch.as_deref() {
        validate_git_ref_arg(base, "base branch")?;
    }
    if let Some(fetch) = req.fetch_ref.as_ref() {
        fetch_ref::check_session_fetch_request(&fetch.source_ref, &fetch.commit)?;
    }
    let repository = &req.repo;
    if !is_git_repo(repository, git) {
        return Err(error(
            ErrorClass::Runtime,
            "not_a_git_repo",
            format!("{} is not a git repository", repository.display()),
            Some("pass --repo pointing at a git working tree".to_owned()),
        ));
    }
    let mut warnings = Vec::new();
    let mut guards = Vec::new();
    let commit = if req.branch_source == BranchSource::Remote {
        let start = remote_start(repository, git, &req.branch, req.on_diverged)?;
        warnings.extend(start.warning);
        guards.push(start.fetched);
        start.commit
    } else if named && matches!(branch_exists(repository, git, &req.branch), Ok(true)) {
        let branch = &req.branch;
        if req.base_branch.is_some() {
            warnings.push(SessionWarning {
                kind: SessionWarningKind::BaseBranchFallback,
                message: format!(
                    "Branch {branch:?} already exists, so the session starts from it and the base branch was ignored."
                ),
                detail: None,
            });
        }
        commit_of(repository, git, &format!("refs/heads/{branch}"))?
    } else if req.base_branch.is_some() {
        let base = WorktreeManager::resolve_base_branch(repository, git, req)?;
        let (start, fetched) = match base.fetched {
            Some(fetched) => (fetched.commit.clone(), Some(fetched)),
            None => WorktreeManager::fetch_start_point(repository, git, &base.name, &mut warnings),
        };
        let commit = commit_of(repository, git, &start)?;
        guards.extend(fetched);
        commit
    } else {
        commit_of(checked_out, git, "HEAD")?
    };
    let fetched_ref = match req.fetch_ref.as_ref() {
        Some(fetch) => {
            let fetched = fetch_ref::fetch_session_temp(repository, git, fetch)?;
            guards.push(fetched);
            Some(FetchedRef {
                fetched_ref: session_fetched_ref_name(&req.session_id),
                source_ref: fetch.source_ref.clone(),
                commit: fetch.commit.clone(),
            })
        }
        None => None,
    };
    Ok(StartPoint {
        commit,
        fetched_ref,
        warnings,
        _guards: guards,
    })
}

/// The commit `name` stands for in `repository`.
fn commit_of(repository: &Path, git: &GitScope, name: &str) -> Result<String, ProtocolError> {
    let peeled = format!("{name}^{{commit}}");
    git_capture(repository, git, &["rev-parse", "--verify", &peeled]).map_err(|message| {
        error(
            ErrorClass::Runtime,
            "invalid_base_branch",
            format!("{name} names no commit of the repository: {message}"),
            Some("name a branch that exists".to_owned()),
        )
    })
}
