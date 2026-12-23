//! Whether a checkout's hook script may run.
//!
//! A repository script runs only when the owner allowed it for the project: the
//! project record names each allowed script by its event and the SHA-256 of its
//! content. The decision is taken when the hook fires, from the store, so a
//! permission given or cleared reaches sessions that already run.

// Rust guideline compliant 2026-06-26

use std::fmt;
use std::path::{Path, PathBuf};

use pohunek_service_config::repo_hooks::{self, Script, Unusable};
use protocol::{
    ErrorClass, ProtocolError, RepoHookKind, SessionWarning, SessionWarningKind,
    HOOK_REQUIRED_NOT_ALLOWED_CODE,
};
use tracing::{debug, info, warn};

use super::hook_gate::held_by_branch;
use super::{error, HookContext, HookEvent, HookLayer, RepoHookLayer};

/// The in-repo layer of one hook firing.
#[derive(Debug)]
pub(super) enum RepoHook {
    /// The checkout has no script for the event.
    Absent,
    /// The session skips the in-repo layer; nothing was looked up.
    Skipped,
    /// The checkout has a script that may not run.
    Off { path: PathBuf, reason: Off },
    /// The script that runs, as read and matched.
    Allowed { path: PathBuf, bytes: Vec<u8> },
}

/// Why a script the checkout has does not run.
#[derive(Debug, Clone)]
pub(crate) enum Off {
    /// The project's permission does not name this content for this event.
    NotAllowed,
    /// The owner declined this content for this event.
    Declined,
    /// The script can never run.
    Unusable(Unusable),
    /// The checkout belongs to no registered project.
    NoProject,
    /// The permission could not be read.
    StoreUnavailable,
}

impl fmt::Display for Off {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowed => f.write_str("is not allowed"),
            Self::Declined => f.write_str("was declined"),
            Self::Unusable(reason) => reason.fmt(f),
            Self::NoProject => f.write_str("belongs to no registered project"),
            Self::StoreUnavailable => f.write_str("has no readable permission"),
        }
    }
}

impl HookEvent {
    /// The protocol name of the event.
    pub(crate) fn repo_event(self) -> RepoHookKind {
        match self {
            Self::PreCreate => RepoHookKind::PreCreate,
            Self::PostCreate => RepoHookKind::PostCreate,
            Self::PreRemove => RepoHookKind::PreRemove,
            Self::PostRemove => RepoHookKind::PostRemove,
            Self::SessionStart => RepoHookKind::SessionStart,
            Self::SessionStop => RepoHookKind::SessionStop,
            Self::AgentState => RepoHookKind::AgentState,
        }
    }
}

/// Reads the in-repo script of `event` under `dir` and decides whether it runs.
///
/// A script that does not run is logged with its reason.
pub(super) fn resolve(event: HookEvent, dir: &Path, ctx: &HookContext) -> RepoHook {
    if ctx.repo_layer == RepoHookLayer::Skip {
        return RepoHook::Skipped;
    }
    let (path, outcome) = match repo_hooks::read(dir, event.repo_event()) {
        Script::Absent => return RepoHook::Absent,
        Script::Unusable { path, reason } => (path, Err(Off::Unusable(reason))),
        Script::Ready {
            path,
            bytes,
            sha256,
        } => (path, permitted(event, &sha256, ctx).map(|()| bytes)),
    };
    match outcome {
        Ok(bytes) => RepoHook::Allowed { path, bytes },
        Err(reason) => {
            log_off(event, &path, &reason, ctx);
            RepoHook::Off { path, reason }
        }
    }
}

/// Whether the project's record allows `sha256` for `event`.
fn permitted(event: HookEvent, sha256: &str, ctx: &HookContext) -> Result<(), Off> {
    let (Some(store), Some(project_id)) = (&ctx.permissions, &ctx.project_id) else {
        return Err(Off::NoProject);
    };
    let projects = store.load_projects().map_err(|err| {
        warn!(
            event = event.as_env(),
            project_id = %project_id,
            error = %err,
            "the repository hook permission cannot be read"
        );
        Off::StoreUnavailable
    })?;
    // The exact id, never a label: a label is free text that may equal the id
    // of a project that is gone.
    let project = projects
        .iter()
        .find(|project| project.id() == *project_id)
        .ok_or(Off::NoProject)?;
    let holds = |list: &[protocol::RepoHookScript]| {
        list.iter()
            .any(|hook| hook.event == event.repo_event() && hook.sha256 == sha256)
    };
    if holds(&project.allowed_hooks) {
        Ok(())
    } else if holds(&project.declined_hooks) {
        Err(Off::Declined)
    } else {
        Err(Off::NotAllowed)
    }
}

fn log_off(event: HookEvent, path: &Path, reason: &Off, ctx: &HookContext) {
    let project_id = ctx.project_id.as_deref().unwrap_or_default();
    // `agent-state` fires on every activity change.
    if event == HookEvent::AgentState {
        debug!(
            event = event.as_env(),
            project_id,
            script = %path.display(),
            reason = %reason,
            "repository hook is off"
        );
    } else {
        info!(
            event = event.as_env(),
            project_id,
            script = %path.display(),
            reason = %reason,
            "repository hook is off"
        );
    }
}

/// What a removal says about a repository script it skipped, with what the
/// owner can do about it. A removal has no later start that would tell them; a
/// script the owner declined is not mentioned.
pub(super) fn removal_off_warning(
    event: HookEvent,
    hook: &RepoHook,
    directory: &Path,
    ctx: &HookContext,
) -> Option<SessionWarning> {
    if !matches!(event, HookEvent::PreRemove | HookEvent::PostRemove) {
        return None;
    }
    let RepoHook::Off { path, reason } = hook else {
        return None;
    };
    let next = match (reason, ctx.project_id.as_deref()) {
        (Off::Declined, _) => return None,
        (Off::Unusable(_), _) => {
            Some("Fix the script so that later removals can run it.".to_owned())
        }
        // The checkout of a `pre-remove` script is removed with the session.
        // The branch stays, and names the script only when it holds it.
        (Off::NotAllowed, Some(project_id)) if event == HookEvent::PreRemove => {
            let branch = ctx.branch.as_deref().filter(|branch| {
                ctx.repo.as_deref().is_some_and(|repository| {
                    held_by_branch(
                        repository,
                        branch,
                        directory,
                        &ctx.search_path,
                        event.repo_event(),
                    )
                })
            });
            Some(match branch {
                Some(branch) => format!(
                    "To answer for it, run in a terminal on this host, outside pohunek \
                     sessions: pohunek project hooks {project_id} --commit {}",
                    shell_word(branch)
                ),
                None => "To answer for it, start a session on a branch that holds it in a \
                         terminal on this host, outside pohunek sessions."
                    .to_owned(),
            })
        }
        (Off::NotAllowed, Some(project_id)) => Some(format!(
            "To answer for it, run in a terminal on this host, outside pohunek sessions: \
             pohunek project hooks {project_id} --checkout {}",
            shell_word(&directory.display().to_string())
        )),
        (Off::NoProject, _) => {
            Some("Register the repository with pohunek project add, then answer for it.".to_owned())
        }
        (Off::StoreUnavailable, _) => Some("The daemon log says why it cannot be read.".to_owned()),
        // Without a project the reason is `NoProject`.
        (Off::NotAllowed, None) => None,
    };
    let mut detail = format!(
        "the repository script {} did not run: it {reason}",
        path.display()
    );
    if let Some(next) = next {
        detail = format!("{detail}. {next}");
    }
    Some(SessionWarning {
        kind: SessionWarningKind::Hook,
        message: format!("The repository {} script did not run.", event.as_env()),
        detail: Some(detail),
    })
}

/// The `hook_required_not_allowed` error of a create whose required `event`
/// hook has a script that may not run.
///
/// The failed create removes its checkout and keeps `branch`. `held` says the
/// commit of the branch has the refused content, so the hint names the command
/// that answers it from there; content that only a checkout has is answered by
/// a start that asks.
pub(super) fn required_not_allowed(
    event: HookEvent,
    script: &Path,
    reason: &Off,
    project_id: Option<&str>,
    branch: &str,
    held: bool,
) -> ProtocolError {
    let recover = match reason {
        Off::Unusable(_) => format!("fix {} on branch {branch}, then retry", script.display()),
        _ if held => format!(
            "in a terminal on this host: pohunek project hooks {} --commit {}, then retry",
            project_id.unwrap_or("<project>"),
            shell_word(branch)
        ),
        _ => format!(
            "start a session on branch {} in a terminal on this host and answer the \
             question, then retry",
            shell_word(branch)
        ),
    };
    error(
        ErrorClass::Configuration,
        HOOK_REQUIRED_NOT_ALLOWED_CODE,
        format!(
            "hooks.required lists {} and its repository script {} {reason}",
            event.as_env(),
            script.display()
        ),
        Some(recover),
    )
}

/// `text` as one word of a shell command line, with the characters a terminal
/// would act on written as escapes.
pub(crate) fn shell_word(text: &str) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"/._-+=:,@%".contains(&byte);
    if !text.is_empty() && text.bytes().all(plain) {
        return text.to_owned();
    }
    let mut word = String::from("'");
    for character in text.replace('\'', r"'\''").chars() {
        if matches!(character, '"' | '\'' | '\\') {
            word.push(character);
        } else {
            word.extend(character.escape_debug());
        }
    }
    word.push('\'');
    word
}

/// Why a required hook did not succeed.
#[derive(Debug)]
pub(crate) enum RequiredHookFailure {
    /// A script ran, or could not be started, and did not succeed.
    Failed {
        layer: HookLayer,
        /// The failing script's warning detail: its path and how it ended. It
        /// never carries the hook's output.
        detail: String,
        /// Scripts of the later layer that did not run because of the failure.
        not_run: Vec<PathBuf>,
    },
    /// The checkout has a script that may not run; no script of the event ran.
    NotAllowed { script: PathBuf, reason: Off },
}

/// `hook`, or none where the repository requires a sandbox: its script would
/// run on the host, also for a session that started before the requirement. The
/// owner's own hooks run either way.
pub(super) fn without_host_hooks(
    event: HookEvent,
    hook: RepoHook,
    directory: &Path,
    ctx: &HookContext,
    warnings: &mut Vec<SessionWarning>,
) -> RepoHook {
    let (RepoHook::Allowed { .. }, Some(store)) = (&hook, &ctx.permissions) else {
        return hook;
    };
    if !crate::sandbox_policy::sets_hooks_aside(
        store,
        ctx.project_id.as_deref(),
        directory,
        &ctx.search_path,
    ) {
        return hook;
    }
    // An activity change fires often, and the session's other hooks say it.
    if event != HookEvent::AgentState {
        let message = "the repository requires a sandbox, so its own hooks do not run on the host";
        if !warnings.iter().any(|warning| warning.message == message) {
            warnings.push(SessionWarning {
                kind: SessionWarningKind::Hook,
                message: message.to_owned(),
                detail: None,
            });
        }
    }
    RepoHook::Skipped
}
