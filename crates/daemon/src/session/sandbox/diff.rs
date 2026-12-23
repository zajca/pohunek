//! `session.diff` of a sandboxed session: two trees of its result repository.
//!
//! There is no working tree, and neither attributes, an external diff nor a
//! text conversion take part: the guest wrote what is compared, so nothing in
//! it may say how it is shown.

// Rust guideline compliant 2026-12-23

use std::path::{Path, PathBuf};
use std::process::Output;

use protocol::{
    ProtocolError, RuntimeState, SandboxSnapshotState, SessionDiffResult, SessionId, SessionSandbox,
};

use super::super::diff::{
    cap_to_budget, git_output, session_diff_base_unresolved, DIFF_OUTPUT_FLAGS,
};
use super::super::{runtime_error, session_not_found, SessionRegistry};
use super::not_startable;
use crate::worktree::{run_output_bounded, GitScope, RepoHookLayer, GIT_COMMAND_TIMEOUT};

impl SessionRegistry {
    /// What came out of the sandbox of `id`, compared with the commit the
    /// session started from, or with where it forked off `base`, a name the
    /// repository of the host knows.
    ///
    /// # Errors
    ///
    /// Returns `session_diff_base_unresolved` for a `base` that neither the
    /// host repository nor the result shares a history with, and
    /// `session_diff_failed` when git cannot compare the trees or the output
    /// is above the bound of a diff.
    pub(in crate::session) async fn sandbox_diff(
        &self,
        id: &SessionId,
        repository: Option<PathBuf>,
        base: Option<String>,
    ) -> Result<SessionDiffResult, ProtocolError> {
        let stale = self.refresh_result(id).await;
        let (sandbox, live) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            let live = entry.info.runtime.as_ref().is_some_and(|runtime| {
                !matches!(runtime.state, RuntimeState::Lost | RuntimeState::Terminal)
            });
            (entry.info.sandbox.clone().ok_or_else(not_startable)?, live)
        };
        let shown = base.clone().unwrap_or_else(|| sandbox.base_commit.clone());
        let note = note(&sandbox, live, stale);
        let Some(result) = &sandbox.result else {
            return Ok(SessionDiffResult {
                diff: String::new(),
                base: shown,
                truncated: false,
                note,
            });
        };
        let host = self.sandbox_host().ok_or_else(not_startable)?;
        let search_path = self.refreshed_search_path().await;
        let executable = crate::git::executable(&search_path)
            .map_err(|message| runtime_error("git_failed", message))?;
        let results = host.result_repository(&id.0);
        let tip = result
            .snapshot
            .clone()
            .unwrap_or_else(|| result.commit.clone());
        let from = sandbox.base_commit.clone();
        let scope = GitScope::new(RepoHookLayer::Skip, &search_path);
        let diff = tokio::task::spawn_blocking(move || {
            let from = match (base, repository) {
                (Some(base), Some(repository)) => {
                    fork_point(&executable, &scope, &repository, &results, &base, &tip)?
                }
                (Some(base), None) => return Err(session_diff_base_unresolved(&base, "")),
                (None, _) => from,
            };
            trees(&executable, &results, &from, &tip)
        })
        .await
        .map_err(|error| failed(format!("the diff task panicked: {error}")))??;
        let (diff, truncated) = cap_to_budget(&diff);
        Ok(SessionDiffResult {
            diff,
            base: shown,
            truncated,
            note,
        })
    }
}

fn failed(detail: String) -> ProtocolError {
    runtime_error("session_diff_failed", detail)
}

/// The commit of `results` where `tip` forked off `base`: the host repository
/// names the commit, and the result repository holds the history of the
/// session.
fn fork_point(
    git: &Path,
    scope: &GitScope,
    repository: &Path,
    results: &Path,
    base: &str,
    tip: &str,
) -> Result<String, ProtocolError> {
    let unresolved = |output: &Output| {
        session_diff_base_unresolved(base, &String::from_utf8_lossy(&output.stderr))
    };
    let commit = format!("{base}^{{commit}}");
    let named = git_output(
        repository,
        scope,
        &["rev-parse", "--verify", "--end-of-options", &commit],
    )?;
    if !named.status.success() {
        return Err(unresolved(&named));
    }
    let named = String::from_utf8_lossy(&named.stdout).trim().to_owned();
    // A commit made on the host after the seed is only in the host's objects.
    let objects = git_output(
        repository,
        scope,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )?;
    if !objects.status.success() {
        return Err(unresolved(&objects));
    }
    let objects = String::from_utf8_lossy(&objects.stdout);
    let quoted = objects
        .trim_end_matches('\n')
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let mut command = crate::git::command_of(git);
    command
        .arg("--git-dir")
        .arg(results)
        .args(["merge-base", &named, tip])
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", format!("\"{quoted}\""));
    let merged = run_output_bounded(command, GIT_COMMAND_TIMEOUT).map_err(failed)?;
    if !merged.status.success() {
        return Err(unresolved(&merged));
    }
    Ok(String::from_utf8_lossy(&merged.stdout).trim().to_owned())
}

fn trees(git: &Path, results: &Path, base: &str, tip: &str) -> Result<String, ProtocolError> {
    let mut command = crate::git::command_of(git);
    command
        .arg("--git-dir")
        .arg(results)
        .args(["-c", "core.attributesFile=/dev/null", "diff"])
        .args(DIFF_OUTPUT_FLAGS)
        .args(["--no-textconv", "--submodule=short"])
        .args(["--end-of-options", base, tip, "--"])
        .env("GIT_ATTR_NOSYSTEM", "1");
    let output = run_output_bounded(command, GIT_COMMAND_TIMEOUT).map_err(failed)?;
    if !output.status.success() {
        return Err(failed(
            String::from_utf8_lossy(&output.stderr)
                .trim()
                .escape_debug()
                .to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// What the diff of `sandbox` does not show, or why it may be old.
fn note(sandbox: &SessionSandbox, live: bool, stale: Option<String>) -> Option<String> {
    let old = stale.is_some();
    let mut lines: Vec<String> = stale.into_iter().collect();
    let Some(result) = &sandbox.result else {
        lines.push("nothing has come out of the sandbox yet".to_owned());
        return Some(lines.join("\n"));
    };
    if old {
        lines.push(format!("shown is what came out at {}", result.exported_at));
    }
    if result.snapshot_state == SandboxSnapshotState::Failed {
        let reason = result
            .snapshot_failure
            .as_deref()
            .unwrap_or("no reason given");
        lines.push(if result.snapshot.is_some() {
            format!("the last snapshot failed and an earlier one is shown: {reason}")
        } else {
            format!("uncommitted changes are missing: {reason}")
        });
    }
    lines.extend(
        result
            .left_out
            .iter()
            .map(|name| format!("left out: `{name}` has its own repository")),
    );
    if result.left_out_omitted > 0 {
        lines.push(format!("and {} more folders", result.left_out_omitted));
    }
    // A running session's disk is always ahead of its export.
    if lines.is_empty() && !live && !sandbox.fully_exported {
        lines.push(
            "not everything on the session's disk came out, for example another branch or a stash"
                .to_owned(),
        );
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}
