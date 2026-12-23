//! What a start does about repository scripts without an answer.
//!
//! Before a start makes anything, or launches in a directory, the scripts it
//! could run are compared with the project's answers. A caller that can ask
//! the owner gets `hook_answer_needed` with the scripts; every other start goes
//! on without them and says so. A required `post-create` that may not run
//! refuses the start either way. The check when a hook fires stays the one that
//! decides what runs.

// Rust guideline compliant 2026-06-26

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use base64::Engine as _;
use pohunek_service_config::repo_hooks::{self, Script};
use protocol::{
    ErrorClass, ErrorDetails, HookReview, HookReviewScript, ProtocolError, RepoHookKind,
    RepoHookState, SessionWarning, SessionWarningKind, HOOK_ANSWER_NEEDED_CODE,
    HOOK_REQUIRED_NOT_ALLOWED_CODE,
};
use tracing::warn;

use super::repo_hook_permission::shell_word;
use super::{
    error, GitScope, HookEvent, LazyFetch, RepositoryObject, RepositoryReader, WorktreeManager,
    WorktreeRequest, GIT_COMMAND_TIMEOUT,
};
use crate::runtime::SearchPath;
use crate::store::ProjectRecord;

/// The events a session that starts in a directory itself can fire.
pub(crate) const IN_PLACE_EVENTS: [RepoHookKind; 3] = [
    RepoHookKind::SessionStart,
    RepoHookKind::AgentState,
    RepoHookKind::SessionStop,
];

/// The events a resumed worktree session can fire.
pub(crate) const RESUMED_WORKTREE_EVENTS: [RepoHookKind; 5] = [
    RepoHookKind::SessionStart,
    RepoHookKind::AgentState,
    RepoHookKind::SessionStop,
    RepoHookKind::PreRemove,
    RepoHookKind::PostRemove,
];

/// The attributes that decide whether a checked-out file differs from its
/// committed content.
const CONVERSION_ATTRIBUTES: [&str; 6] = [
    "filter",
    "ident",
    "working-tree-encoding",
    "eol",
    "text",
    "crlf",
];

/// One script found for a start, with its path below what it was read from.
#[derive(Debug)]
pub(crate) struct Candidate {
    pub(crate) event: RepoHookKind,
    pub(crate) script: Script,
}

/// The project whose answers a start is judged by.
#[derive(Debug)]
pub(crate) struct Gate<'a> {
    pub(crate) project: &'a ProjectRecord,
    /// Whether the host's `hooks.required` names `post-create`.
    pub(crate) requires_post_create: bool,
}

/// Judges a start in `directory` of `repository` that can fire `events`: the
/// line it starts with, or the refusal of a caller that can `ask`.
///
/// Reads files; call it on a blocking thread.
///
/// # Errors
///
/// `hook_answer_needed` when `ask` is set and a script that can fire has no
/// answer.
pub(crate) fn check_directory(
    gate: &Gate<'_>,
    directory: &Path,
    repository: &Path,
    events: &[RepoHookKind],
    ask: bool,
) -> Result<Option<SessionWarning>, ProtocolError> {
    let review = gate.review(file_candidates(directory, repository));
    if let Some(refusal) = answer_needed(&review, events).filter(|_| ask) {
        return Err(refusal);
    }
    let mut checkouts = vec![directory];
    if repository != directory && repository != gate.project.repo_root {
        checkouts.push(repository);
    }
    Ok(off_warning(&review, events, &checkouts))
}

/// What the create of one worktree is judged by.
#[derive(Debug)]
pub(super) struct CreateGate {
    project: ProjectRecord,
    requires_post_create: bool,
    ask: bool,
}

impl CreateGate {
    fn gate(&self) -> Gate<'_> {
        Gate {
            project: &self.project,
            requires_post_create: self.requires_post_create,
        }
    }

    /// Judges the commit the worktree will hold, before any hook runs and
    /// before anything of the worktree exists. A commit git cannot read is
    /// judged on the checkout.
    ///
    /// # Errors
    ///
    /// `hook_answer_needed` for a caller that can ask, and
    /// `hook_required_not_allowed` when the required script may not run.
    pub(super) fn before_checkout(
        &self,
        repository: &Path,
        revision: &str,
        git: &GitScope,
    ) -> Result<(), ProtocolError> {
        let candidates = match commit_candidates(repository, revision, &git.search_path) {
            Ok(candidates) => candidates,
            Err(err) => {
                warn!(error = %err, "the hook scripts of the commit cannot be read");
                return Ok(());
            }
        };
        let review = self.gate().review(candidates);
        let unusable = review
            .scripts
            .iter()
            .any(|script| script.required && script.state == RepoHookState::Unusable);
        if let Some(refusal) =
            answer_needed(&review, &RepoHookKind::ALL).filter(|_| self.ask && !unusable)
        {
            return Err(naming_the_requirement(refusal));
        }
        let named = commit_id(repository, revision, &git.search_path);
        match required_refusal(&review, named.as_deref().unwrap_or(revision)) {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    /// Judges the checked-out files, just before `post-create`. `new_branch`
    /// names the branch this create made, which outlives its refusal, and
    /// `backup_ref` the ref that keeps the head this create reset.
    ///
    /// # Errors
    ///
    /// `hook_answer_needed` for a caller that can ask.
    pub(super) fn after_checkout(
        &self,
        worktree: &Path,
        repository: &Path,
        new_branch: Option<&str>,
        backup_ref: Option<&str>,
        warnings: &mut Vec<SessionWarning>,
    ) -> Result<(), ProtocolError> {
        let line = check_directory(
            &self.gate(),
            worktree,
            repository,
            &RepoHookKind::ALL,
            self.ask,
        )
        .map_err(|refusal| {
            let mut refusal = naming_the_requirement(refusal);
            if let Some(review) = refusal
                .details
                .as_mut()
                .and_then(|details| details.hook_review.as_mut())
            {
                review.kept_branch = new_branch.map(str::to_owned);
                review.backup_ref = backup_ref.map(str::to_owned);
            }
            refusal
        })?;
        warnings.extend(line);
        Ok(())
    }
}

impl WorktreeManager {
    /// The gate of the create `req` asks for; `None` when no repository script
    /// of it can run: a skipped layer, or no project to hold an answer.
    pub(super) fn create_gate(&self, req: &WorktreeRequest) -> Option<CreateGate> {
        if req.skip_repo_hooks {
            return None;
        }
        let id = req.project_id.as_ref()?;
        let projects = match self.store.load_projects() {
            Ok(projects) => projects,
            Err(err) => {
                warn!(error = %err, "the hook answers of the project cannot be read");
                return None;
            }
        };
        Some(CreateGate {
            project: projects.into_iter().find(|project| project.id() == *id)?,
            requires_post_create: self.required_hooks.contains(&HookEvent::PostCreate),
            ask: req.ask_repo_hooks,
        })
    }
}

/// The scripts of `checkout`, and the `pre-create` and `post-remove` scripts of
/// `repository` when it is another directory, as their files hold them.
pub(crate) fn file_candidates(checkout: &Path, repository: &Path) -> Vec<Candidate> {
    repo_hooks::scripts(checkout, repository)
        .into_iter()
        .map(|(event, script)| Candidate {
            event,
            script: relative(script, &[checkout, repository]),
        })
        .collect()
}

/// The scripts a worktree of `repository` at `revision` will hold, and the
/// repository's own `pre-create` and `post-remove` files.
///
/// A script whose checkout differs from its committed content (a filter, a
/// conversion to CRLF) is left out: it is judged on the checked-out file.
///
/// # Errors
///
/// Git cannot read the revision.
pub(crate) fn commit_candidates(
    repository: &Path,
    revision: &str,
    search_path: &SearchPath,
) -> Result<Vec<Candidate>, String> {
    Ok(read_commit(repository, revision, search_path)?.candidates)
}

/// What a commit says about the hook scripts of a worktree of it.
#[derive(Debug)]
pub(crate) struct CommitRead {
    pub(crate) candidates: Vec<Candidate>,
    /// The scripts a checkout rewrites, with their paths.
    pub(crate) converted: Vec<(RepoHookKind, String)>,
}

/// [`commit_candidates`] and the scripts it leaves out.
///
/// # Errors
///
/// Git cannot read the revision.
pub(crate) fn read_commit(
    repository: &Path,
    revision: &str,
    search_path: &SearchPath,
) -> Result<CommitRead, String> {
    let reader = RepositoryReader::new(
        repository,
        search_path,
        Instant::now() + GIT_COMMAND_TIMEOUT,
        LazyFetch::Allow,
    );
    let conversions = conversions(&reader)?;
    let mut candidates = Vec::new();
    let mut converted = Vec::new();
    for (event, path, script) in reader.commit_scripts(revision)? {
        let changes = match conversions.get(&path) {
            Some(Conversion::Always) => true,
            Some(Conversion::WithCr) => {
                matches!(&script, Script::Ready { bytes, .. } if bytes.contains(&b'\r'))
            }
            None => false,
        };
        if changes {
            converted.push((event, path));
        } else {
            candidates.push(Candidate { event, script });
        }
    }
    candidates.extend(repo_hooks::FROM_REPOSITORY.map(|event| Candidate {
        event,
        script: relative(repo_hooks::read(repository, event), &[repository]),
    }));
    Ok(CommitRead {
        candidates,
        converted,
    })
}

/// When the checkout of a hook path differs from its committed content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Conversion {
    Always,
    /// Only for content that already holds a carriage return.
    WithCr,
}

/// The conversion of each hook path, by the attributes and the line-ending
/// settings of the repository.
fn conversions(reader: &RepositoryReader) -> Result<HashMap<String, Conversion>, String> {
    let paths: Vec<String> = super::hook_places().map(|(_, path)| path).collect();
    let mut args = vec!["check-attr", "-z"];
    args.extend(CONVERSION_ATTRIBUTES);
    args.push("--");
    args.extend(paths.iter().map(String::as_str));
    let output = reader.run(&args, None)?;
    let fields: Vec<&[u8]> = output.split(|byte| *byte == 0).collect();
    let mut attributes: HashMap<&[u8], HashMap<&[u8], &[u8]>> = HashMap::new();
    // Each entry is a path, an attribute and its value.
    for [path, name, value] in fields.as_chunks::<3>().0 {
        if *value != b"unspecified" {
            attributes.entry(path).or_default().insert(name, value);
        }
    }
    // An unset key makes git fail; it then decides nothing.
    let setting = |key: &str| {
        reader
            .run(&["config", "--get", key], None)
            .map(|value| String::from_utf8_lossy(&value).trim().to_ascii_lowercase())
            .unwrap_or_default()
    };
    let autocrlf = matches!(
        setting("core.autocrlf").as_str(),
        "true" | "yes" | "on" | "1"
    );
    let crlf_by_default = autocrlf || setting("core.eol") == "crlf";
    let none = HashMap::new();
    Ok(paths
        .iter()
        .filter_map(|path| {
            let found = attributes.get(path.as_bytes()).unwrap_or(&none);
            let value = |name: &str| found.get(name.as_bytes()).copied();
            let set = |name: &str| value(name).is_some_and(|value| value != b"unset");
            // The legacy `crlf` attribute speaks only where `text` does not,
            // and its `input` value asks for LF endings.
            let legacy = value("text").is_none().then(|| value("crlf")).flatten();
            let eol = value("eol")
                .or_else(|| (legacy == Some(b"input".as_slice())).then_some(b"lf".as_slice()));
            let text = value("text").or(legacy);
            let conversion = if set("filter") || set("ident") || set("working-tree-encoding") {
                Conversion::Always
            } else if text == Some(b"unset".as_slice()) {
                return None;
            } else if eol == Some(b"crlf".as_slice())
                || (eol != Some(b"lf".as_slice())
                    && (autocrlf || (crlf_by_default && text.is_some())))
            {
                Conversion::Always
            } else if eol.is_some() || text.is_some() {
                Conversion::WithCr
            } else {
                return None;
            };
            Some((path.clone(), conversion))
        })
        .collect())
}

/// The full id of the commit `revision` of `repository` names.
pub(crate) fn commit_id(
    repository: &Path,
    revision: &str,
    search_path: &SearchPath,
) -> Option<String> {
    let reader = RepositoryReader::new(
        repository,
        search_path,
        Instant::now() + GIT_COMMAND_TIMEOUT,
        LazyFetch::Allow,
    );
    match reader.objects(&[format!("{revision}^{{commit}}")]) {
        Ok(objects) => objects.into_iter().find_map(|object| match object {
            RepositoryObject::Found { id, .. } => Some(id),
            _ => None,
        }),
        Err(err) => {
            warn!(error = %err, "the commit of the hook question cannot be named");
            None
        }
    }
}

/// `script` with its path below the first of `bases` that holds it.
fn relative(script: Script, bases: &[&Path]) -> Script {
    let below = |path: PathBuf| {
        bases
            .iter()
            .find_map(|base| path.strip_prefix(base).ok().map(Path::to_path_buf))
            .unwrap_or(path)
    };
    match script {
        Script::Absent => Script::Absent,
        Script::Ready {
            path,
            bytes,
            sha256,
        } => Script::Ready {
            path: below(path),
            bytes,
            sha256,
        },
        Script::Unusable { path, reason } => Script::Unusable {
            path: below(path),
            reason,
        },
    }
}

impl Gate<'_> {
    /// Every script of `candidates` with its answer, each content once, in the
    /// order of the events.
    pub(crate) fn review(&self, candidates: Vec<Candidate>) -> HookReview {
        let mut scripts: Vec<HookReviewScript> = Vec::new();
        for Candidate { event, script } in candidates {
            let required = self.requires_post_create && event == RepoHookKind::PostCreate;
            let found = match script {
                Script::Absent => continue,
                Script::Ready {
                    path,
                    bytes,
                    sha256,
                } => HookReviewScript {
                    event,
                    path,
                    state: self.state_of(event, &sha256),
                    sha256: Some(sha256),
                    content_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
                    reason: None,
                    required,
                },
                Script::Unusable { path, reason } => HookReviewScript {
                    event,
                    path,
                    state: RepoHookState::Unusable,
                    sha256: None,
                    content_base64: None,
                    reason: Some(reason.to_string()),
                    required,
                },
            };
            let known = scripts.iter().any(|kept| {
                kept.event == found.event
                    && kept.sha256 == found.sha256
                    && kept.reason == found.reason
            });
            if !known {
                scripts.push(found);
            }
        }
        scripts.sort_by_key(|script| script.event);
        HookReview {
            project_id: self.project.id(),
            scripts,
            answerable: false,
            kept_branch: None,
            backup_ref: None,
            requires_post_create: false,
        }
    }

    fn state_of(&self, event: RepoHookKind, sha256: &str) -> RepoHookState {
        let holds = |list: &[protocol::RepoHookScript]| {
            list.iter()
                .any(|hook| hook.event == event && hook.sha256 == sha256)
        };
        if holds(&self.project.allowed_hooks) {
            RepoHookState::Allowed
        } else if holds(&self.project.declined_hooks) {
            RepoHookState::Declined
        } else if self
            .project
            .allowed_hooks
            .iter()
            .any(|hook| hook.event == event)
        {
            RepoHookState::Changed
        } else {
            RepoHookState::New
        }
    }
}

/// Whether the owner has an answer to give for `script`: it can run, and it is
/// neither allowed nor declined. A declined required script is asked again.
fn unanswered(script: &HookReviewScript) -> bool {
    match script.state {
        RepoHookState::New | RepoHookState::Changed => true,
        RepoHookState::Declined => script.required,
        RepoHookState::Allowed
        | RepoHookState::Unusable
        | RepoHookState::CheckoutOnly
        | RepoHookState::Unknown => false,
    }
}

/// The `hook_answer_needed` error when a script without an answer can fire on
/// one of `events`. It carries every unanswered script of `review`, so the next
/// start does not ask again.
pub(crate) fn answer_needed(review: &HookReview, events: &[RepoHookKind]) -> Option<ProtocolError> {
    let fires = review
        .scripts
        .iter()
        .any(|script| unanswered(script) && events.contains(&script.event));
    if !fires {
        return None;
    }
    let asked = HookReview {
        project_id: review.project_id.clone(),
        scripts: review
            .scripts
            .iter()
            .filter(|script| unanswered(script))
            .cloned()
            .collect(),
        answerable: true,
        kept_branch: None,
        backup_ref: None,
        requires_post_create: false,
    };
    Some(
        error(
            ErrorClass::Configuration,
            HOOK_ANSWER_NEEDED_CODE,
            "repository scripts of this checkout have no answer".to_owned(),
            Some(
                "start the session in a terminal on this host, outside pohunek sessions, and \
                 answer the question"
                    .to_owned(),
            ),
        )
        .with_details(ErrorDetails {
            hook_review: Some(asked),
            ..ErrorDetails::default()
        }),
    )
}

/// Marks the question of a create that runs `post-create`: with a required one
/// among the scripts it asks about, declining them starts nothing.
fn naming_the_requirement(mut refusal: ProtocolError) -> ProtocolError {
    if let Some(review) = refusal
        .details
        .as_mut()
        .and_then(|details| details.hook_review.as_mut())
    {
        review.requires_post_create = review.scripts.iter().any(|script| script.required);
    }
    refusal
}

/// The `hook_required_not_allowed` error when the required `post-create` script
/// of `review` may not run; `revision` names what holds it.
pub(crate) fn required_refusal(review: &HookReview, revision: &str) -> Option<ProtocolError> {
    let script = review
        .scripts
        .iter()
        .find(|script| script.required && !matches!(script.state, RepoHookState::Allowed))?;
    let recover = match &script.reason {
        Some(_) => format!("fix {}, then retry", script.path.display()),
        None => format!(
            "in a terminal on this host: pohunek project hooks {} --commit {}, then retry",
            review.project_id,
            shell_word(revision)
        ),
    };
    let why = script.reason.as_deref().unwrap_or("is not allowed");
    Some(error(
        ErrorClass::Configuration,
        HOOK_REQUIRED_NOT_ALLOWED_CODE,
        format!(
            "hooks.required lists {} and its repository script {} {why}",
            script.event.as_str(),
            script.path.display()
        ),
        Some(recover),
    ))
}

/// Whether the commit of `branch` holds the `post-create` script that
/// `checkout` holds, so `project hooks --commit` can answer it.
pub(super) fn held_by_branch(
    repository: &Path,
    branch: &str,
    checkout: &Path,
    search_path: &SearchPath,
) -> bool {
    let digest = |script: &Script| match script {
        Script::Ready { sha256, .. } => Some(sha256.clone()),
        Script::Absent | Script::Unusable { .. } => None,
    };
    let Some(run) = digest(&repo_hooks::read(checkout, RepoHookKind::PostCreate)) else {
        return false;
    };
    commit_candidates(repository, branch, search_path).is_ok_and(|candidates| {
        candidates.iter().any(|candidate| {
            candidate.event == RepoHookKind::PostCreate
                && digest(&candidate.script).as_ref() == Some(&run)
        })
    })
}

/// The line of a start that goes on without scripts that can fire on one of
/// `events`: those without an answer, with the command that answers them for
/// each of `checkouts`, and those that can never run, with the reason.
pub(crate) fn off_warning(
    review: &HookReview,
    events: &[RepoHookKind],
    checkouts: &[&Path],
) -> Option<SessionWarning> {
    let unanswered_fire = review
        .scripts
        .iter()
        .any(|script| unanswered(script) && events.contains(&script.event));
    let mut off: Vec<&str> = review
        .scripts
        .iter()
        .filter(|script| unanswered_fire && unanswered(script))
        .map(|script| script.event.as_str())
        .collect();
    off.dedup();
    let unusable: Vec<String> = review
        .scripts
        .iter()
        .filter(|script| events.contains(&script.event))
        .filter_map(|script| {
            let reason = script.reason.as_ref()?;
            Some(format!("{} {reason}", script.path.display()))
        })
        .collect();
    let mut sentences = Vec::new();
    if !off.is_empty() {
        sentences.push(format!(
            "Repository scripts are off until you allow them: {}.",
            off.join(", ")
        ));
    }
    if !unusable.is_empty() {
        sentences.push(format!(
            "Repository scripts that cannot run: {}.",
            unusable.join("; ")
        ));
    }
    if sentences.is_empty() {
        return None;
    }
    let detail = (!off.is_empty()).then(|| {
        let commands: Vec<String> = checkouts
            .iter()
            .map(|checkout| {
                format!(
                    "pohunek project hooks {} --checkout {}",
                    review.project_id,
                    shell_word(&checkout.display().to_string())
                )
            })
            .collect();
        format!(
            "In a terminal on the host of this session, outside pohunek sessions: {}",
            commands.join(" && ")
        )
    });
    Some(SessionWarning {
        kind: SessionWarningKind::Hook,
        message: sentences.join(" "),
        detail,
    })
}
