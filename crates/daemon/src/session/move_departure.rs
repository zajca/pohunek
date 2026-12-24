//! What a session brings when it leaves this host: the facts the target judges,
//! what stands in the way, and the checkpoint of the stopped agent.

// Rust guideline compliant 2026-06-26

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use protocol::{
    AgentActivity, BackgroundItem, BackgroundKind, BindingProvenance, HandoverHookScript,
    LaunchBinding, MoveFinding, SessionId, SessionState,
};

use super::arrival_note::{clear_move_directory, ended_work};
use super::custody::is_running;
use super::move_record::MovedRecord;
use super::{is_terminal, timestamp_now, SessionRegistry};
use crate::agent::profile::OptionRequest;
use crate::checkpoint::LeftBehind;
use crate::checkpoint::{
    export_conversation, held_conversation, inspect, locate_conversation, sha256_hex, snapshot,
    Blocker, Carried, CodeSection, ContentError, Context, HostRef as ManifestHost, Inspection,
    Manifest, ManifestParts, RuntimeSection, SnapshotRequest, Staging, TreeState, BUNDLE_PART,
};
use crate::runtime::environment::effective_variable;
use crate::session_move::repository;
use crate::store::{MoveRole, ResumeBinding, SentContent, SessionRecord, WorktreeBinding};

/// Starts the name of the area planning reads a session in.
const PLAN_AREA_PREFIX: &str = "plan-";

const UNREADABLE_RECORD: &str = "the session's record cannot be read; run `pohunek doctor`";

/// A session that could leave, as it stands.
#[derive(Debug, Clone)]
pub(crate) struct Departure {
    pub(crate) session_id: SessionId,
    /// Whether an agent runs, which the move stops.
    pub(crate) live: bool,
    pub(crate) record: SessionRecord,
    pub(crate) recovery: ResumeBinding,
    pub(crate) worktree: WorktreeBinding,
    pub(crate) binding: LaunchBinding,
    pub(crate) program_version: Option<String>,
    pub(crate) repository: String,
    pub(crate) state: TreeState,
    /// The conversation id the agent reported; the file is named after it.
    pub(crate) reference: String,
    pub(crate) transfer: crate::agent::host::Transfer,
    pub(crate) config_home: PathBuf,
    /// Bytes of the conversation and its companion files.
    pub(crate) conversation_bytes: u64,
    /// Bytes of the changed and untracked files and the unpushed commits.
    pub(crate) code_bytes: u64,
    /// Untracked files whose name is that of a credential.
    pub(crate) credentials: Vec<String>,
    /// Filter drivers the target has to configure too.
    pub(crate) filters: Vec<String>,
    /// What a move leaves here, and what it takes that deserves a look.
    pub(crate) warnings: Vec<MoveFinding>,
    pub(crate) hook_scripts: Vec<HandoverHookScript>,
    /// What only has to end before the session can leave: a running turn or
    /// work in the background.
    pub(crate) busy: Vec<MoveFinding>,
}

/// What one capture is taken for.
#[derive(Debug, Clone)]
pub(crate) struct CaptureRequest {
    /// Where its parts are written.
    pub(crate) root: PathBuf,
    /// The move or checkpoint it belongs to.
    pub(crate) move_id: String,
    /// Custody epoch of this host.
    pub(crate) epoch: u64,
    /// This host, as the manifest names it.
    pub(crate) source: ManifestHost,
    /// Commits the target has.
    pub(crate) haves: Vec<String>,
    /// The prepared commit both hosts hold.
    pub(crate) link: Option<String>,
}

/// One part to send: its name, size, digest and file.
#[derive(Debug, Clone)]
pub(crate) struct OutgoingPart {
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) sha256: String,
    pub(crate) path: PathBuf,
}

/// The checkpoint of a stopped session, staged on this host.
#[derive(Debug, Clone)]
pub(crate) struct Departing {
    pub(crate) code: CodeSection,
    pub(crate) manifest_digest: String,
    /// The manifest first.
    pub(crate) parts: Vec<OutgoingPart>,
    pub(crate) sent: SentContent,
}

fn finding(code: &str, detail: impl Into<String>) -> MoveFinding {
    MoveFinding {
        code: code.to_owned(),
        detail: detail.into(),
        names: Vec::new(),
        count: None,
        on_target: false,
    }
}

/// Why the content cannot be read, one finding for each reason.
fn content_findings(error: &ContentError) -> Vec<MoveFinding> {
    if let ContentError::Blocked(blockers) = error {
        return blockers.iter().map(blocker_finding).collect();
    }
    let code = error.refusal_code().unwrap_or("source_unreadable");
    let detail = match code {
        "missing_conversation" => {
            "the agent has saved no conversation yet; send it a message, wait for the answer, \
             then run this again"
        }
        "ambiguous_conversation" => {
            "several files hold this conversation; keep one in the agent's store"
        }
        "unsafe_path" => {
            "a link or special file stands where a plain file must be; replace it, then run this \
             again"
        }
        "limit_exceeded" => {
            "the content is above the move limits; raise them under [move] in service.toml"
        }
        "broken_conversation" => {
            "the conversation file is damaged; resume the session here and let the agent answer \
             once"
        }
        _ => "the session's content cannot be read; run `pohunek doctor`",
    };
    vec![finding(code, detail)]
}

/// Longest path one line of a finding shows.
const SHOWN_PATH_CHARS: usize = 200;

/// `path` as one line of a finding may hold it.
fn shown(path: &str) -> String {
    let mut shown: String = path
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(SHOWN_PATH_CHARS)
        .collect();
    if path.chars().count() > SHOWN_PATH_CHARS {
        shown.push_str("...");
    }
    shown
}

/// The reason of `blocker` and the next step, naming the path it concerns.
fn blocker_finding(blocker: &Blocker) -> MoveFinding {
    let path = blocker.path.as_deref().map(shown).unwrap_or_default();
    let detail = match blocker.code {
        "git_operation_in_progress" => "a merge, rebase, cherry-pick, revert or bisect is in \
                                        progress in the worktree; finish or abort it there"
            .to_owned(),
        "detached_head" => {
            "the worktree is on no branch; run `git switch -c <name>` in it".to_owned()
        }
        "no_commit" => "the branch has no commit yet; commit once in the worktree".to_owned(),
        "unmerged_paths" => "the worktree has unresolved conflicts; resolve them".to_owned(),
        "sparse_checkout" => {
            "the worktree is a sparse checkout; run `git sparse-checkout disable` in it".to_owned()
        }
        "nested_repository" => {
            format!("{path} is a repository of its own; move it away or ignore it")
        }
        "dirty_submodule" => {
            format!("the submodule {path} has uncommitted changes; commit or discard them")
        }
        "special_file" => format!("{path} is no file or link; remove it from the worktree"),
        "path_not_utf8" => format!("the name of {path} is not UTF-8; rename it"),
        "too_many_private_files" => "too many changed files are closed to other users to move; \
                                     commit or ignore some"
            .to_owned(),
        _ => format!("the worktree cannot be moved ({})", blocker.code),
    };
    MoveFinding {
        names: blocker.path.iter().cloned().collect(),
        ..finding(blocker.code, detail)
    }
}

const BYTES_PER_MIB: u64 = 1024 * 1024;

/// A finding when what the move carries is above this host's limits, told
/// before the agent is stopped. The sizes are those before compression.
fn over_limit(
    carried: &Carried,
    conversation_bytes: u64,
    limits: pohunek_service_config::MoveLimits,
) -> Option<MoveFinding> {
    let total = carried.bytes.saturating_add(conversation_bytes);
    let (size, limit) = if carried.bytes > limits.max_part_bytes {
        (carried.bytes, limits.max_part_bytes)
    } else if total > limits.max_move_bytes {
        (total, limits.max_move_bytes)
    } else {
        return None;
    };
    let largest = carried
        .largest
        .as_ref()
        .map_or_else(String::new, |(name, size)| {
            format!(
                "; the largest file is {} ({} MiB): ignore or remove it",
                shown(name),
                size / BYTES_PER_MIB
            )
        });
    Some(MoveFinding {
        names: carried
            .largest
            .iter()
            .map(|(name, _)| name.clone())
            .collect(),
        ..finding(
            "limit_exceeded",
            format!(
                "the move would carry {} MiB, above its limit of {} MiB{largest}, or raise [move] \
                 in service.toml on both hosts",
                size / BYTES_PER_MIB,
                limit / BYTES_PER_MIB
            ),
        )
    })
}

/// How many names one line of a warning shows.
const SHOWN_NAMES: usize = 5;

/// One short line for each kind of thing a move leaves here, and one for the
/// files it takes that may hold credentials.
fn content_warnings(left: &LeftBehind, credentials: &[String]) -> Vec<MoveFinding> {
    let counted = |count: u64, names: &[String], code: &str, text: &str| {
        (count > 0).then(|| MoveFinding {
            names: names.to_vec(),
            count: Some(count),
            ..finding(code, format!("{count} {text}"))
        })
    };
    let listed =
        |names: &[String], code: &str, text: &str| counted(names.len() as u64, names, code, text);
    let mut warnings: Vec<MoveFinding> = [
        counted(
            left.ignored_count,
            &left.ignored,
            "ignored_stay",
            "ignored files or folders stay here",
        ),
        counted(
            left.stashes,
            &[],
            "stashes_stay",
            "stashes of the repository stay here",
        ),
        listed(
            &left.branches,
            "unpushed_branches_stay",
            "other branches with unpushed commits stay here",
        ),
        listed(
            &left.submodules,
            "submodules_stay",
            "submodules are not carried over; run `git submodule update --init` there",
        ),
        listed(
            &left.submodule_commits,
            "submodule_commits_stay",
            "submodules have commits no remote has; push them, or they are missing there",
        ),
        listed(
            &left.lfs,
            "lfs_stay",
            "LFS files are not carried over; run `git lfs pull` there",
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !credentials.is_empty() {
        let mut named: Vec<String> = credentials
            .iter()
            .take(SHOWN_NAMES)
            .map(|name| shown(name))
            .collect();
        if credentials.len() > SHOWN_NAMES {
            named.push(format!("{} more", credentials.len() - SHOWN_NAMES));
        }
        warnings.push(MoveFinding {
            names: credentials.to_vec(),
            count: Some(credentials.len() as u64),
            ..finding(
                "untracked_credentials",
                format!(
                    "untracked files that look like credentials travel too: {}; to leave them \
                     here, list them in the file `git rev-parse --git-path info/exclude` names",
                    named.join(", ")
                ),
            )
        });
    }
    warnings
}

/// One task the agent left running, as a person is told of it. The label is
/// what the session list already shows, and never reaches a log.
fn background_name(item: &BackgroundItem) -> String {
    let kind = match item.kind {
        BackgroundKind::Subagent => "subagent",
        BackgroundKind::Workflow => "workflow",
        BackgroundKind::Shell => "shell command",
        BackgroundKind::Monitor => "watch",
        BackgroundKind::McpTask => "MCP task",
        BackgroundKind::Teammate => "teammate",
        _ => "background task",
    };
    item.label
        .as_deref()
        .map_or_else(|| format!("a {kind}"), |label| format!("{kind} `{label}`"))
}

fn background_finding(item: &BackgroundItem) -> MoveFinding {
    finding(
        "background_work",
        format!(
            "{} is still running; wait for it, or end it with the move (it is not started again)",
            background_name(item)
        ),
    )
}

/// What a scan of the content found, or everything that stops the session from
/// leaving: what its record says in `blockers`, the content's own reasons and
/// what only has to end first.
fn judged(
    inspected: Result<(Inspection, u64, Vec<HandoverHookScript>), ContentError>,
    mut blockers: Vec<MoveFinding>,
    busy: &[MoveFinding],
) -> Result<(Inspection, u64, Vec<HandoverHookScript>), Vec<MoveFinding>> {
    match inspected {
        Ok(inspected) if blockers.is_empty() => return Ok(inspected),
        Ok(_) => {}
        // What a running agent has not finished writing is no verdict: the turn
        // is named alone, and the plan after it decides. Anything else will not
        // pass with the turn.
        Err(error) if blockers.is_empty() => {
            let mut found = content_findings(&error);
            let unfinished = found.iter().all(|finding| {
                finding.code.contains("conversation") || finding.code == "source_unreadable"
            });
            if unfinished && !busy.is_empty() {
                return Err(busy.to_vec());
            }
            found.extend_from_slice(busy);
            return Err(found);
        }
        Err(error) => blockers.extend(content_findings(&error)),
    }
    blockers.extend_from_slice(busy);
    Err(blockers)
}

impl SessionRegistry {
    /// The background work `id` runs, one name each.
    pub(crate) async fn background_names(&self, id: &SessionId) -> Vec<String> {
        self.inner
            .sessions
            .read()
            .await
            .get(id)
            .and_then(|entry| entry.info.background.as_ref())
            .map_or_else(Vec::new, |background| {
                background.items.iter().map(background_name).collect()
            })
    }

    /// Why the session must not be stopped now: what it does, and the sessions
    /// tied to it on this host.
    pub(crate) async fn busy_blockers(
        &self,
        id: &SessionId,
        end_background: bool,
    ) -> Vec<MoveFinding> {
        let sessions = self.inner.sessions.read().await;
        let Some(entry) = sessions.get(id) else {
            return vec![finding(
                "session_not_found",
                "there is no such session here; see `pohunek session list`",
            )];
        };
        let mut blockers = Vec::new();
        let info = &entry.info;
        if !is_terminal(info.state) {
            // An input the agent has not answered yet makes its idle stale.
            let unanswered = self
                .turn_events()
                .existing_progress(id)
                .is_some_and(|progress| progress.input_awaits_turn(self.move_limits().turn_settle));
            if info.state != SessionState::Running
                || info.activity != Some(AgentActivity::Idle)
                || unanswered
            {
                let next = match info.activity {
                    Some(AgentActivity::Blocked) => {
                        "the agent is waiting for your answer; attach and answer, then run this \
                         again"
                    }
                    Some(AgentActivity::Working) => {
                        "the agent is working; wait for the end of its turn, then run this again"
                    }
                    _ => {
                        "what the agent is doing is not known yet; wait for it to show as idle, \
                         then run this again"
                    }
                };
                blockers.push(finding("session_not_idle", next));
            }
            if let Some(background) = info.background.as_ref().filter(|_| !end_background) {
                blockers.extend(background.items.iter().map(background_finding));
            }
        }
        let children = sessions.iter().filter(|(_, other)| {
            !is_terminal(other.info.state)
                && other
                    .info
                    .spawned_by
                    .as_ref()
                    .is_some_and(|parent| parent.session_id == *id)
        });
        for (child, _) in children {
            blockers.push(finding(
                "live_child",
                format!(
                    "a session it created still runs; stop it first: pohunek session stop {}",
                    child.0
                ),
            ));
        }
        let live_parent = info.spawned_by.as_ref().filter(|parent| {
            sessions
                .get(&parent.session_id)
                .is_some_and(|parent| !is_terminal(parent.info.state))
        });
        if let Some(parent) = live_parent {
            blockers.push(finding(
                "live_parent",
                format!(
                    "the session that created it still runs; move it after {} ends",
                    parent.session_id.0
                ),
            ));
        }
        blockers
    }

    /// What runs in a sandbox never starts on a host, here or elsewhere.
    async fn refuse_sandboxed_departure(&self, id: &SessionId) -> Result<(), Vec<MoveFinding>> {
        if self.registered_with_sandbox(id).await == Some(true) {
            return Err(vec![finding(
                "sandboxed_session",
                "it runs in a sandbox, and a sandboxed session stays on this host",
            )]);
        }
        Ok(())
    }

    /// Reads what the session `id` would bring, or everything that stops it
    /// from leaving. Nothing is changed.
    pub(crate) async fn departure(
        &self,
        id: &SessionId,
        end_background: bool,
    ) -> Result<Departure, Vec<MoveFinding>> {
        self.refuse_sandboxed_departure(id).await?;
        // A turn and background work pass; the rest is found all the same, so
        // that nobody waits for a move that cannot happen.
        let (busy, mut blockers): (Vec<_>, Vec<_>) = self
            .busy_blockers(id, end_background)
            .await
            .into_iter()
            .partition(|finding| passes(&finding.code));
        let waiting = |found: Vec<MoveFinding>, busy: &[MoveFinding]| {
            if busy.is_empty() {
                found
            } else {
                busy.to_vec()
            }
        };
        let unreadable = |code: &str| vec![finding(code, UNREADABLE_RECORD)];
        let (live, program_version, record, recovery) = self.departing_record(id).await?;
        let owned = id.0.clone();
        let worktree = self
            .with_store(move |store| store.find_worktree_for_session(&owned))
            .await
            .map_err(|_unread| unreadable("session_store_failed"))?
            .filter(|binding| binding.path == recovery.cwd)
            .ok_or_else(|| {
                vec![finding(
                    "not_a_worktree_session",
                    "it works in the checkout of the project, and only a session with a worktree of its own moves (one started with --branch)",
                )]
            })?;
        blockers.extend(record_blockers(&record, &recovery));
        let binding = recovery
            .launch_binding
            .binding()
            .cloned()
            .ok_or_else(|| unreadable("move_runtime_unsupported"))?;
        let repository = self
            .origin_identity(recovery.project_id.as_deref())
            .await
            .ok_or_else(|| {
                vec![finding(
                    "repository_without_origin",
                    "the repository has no origin remote; add one, then run this again",
                )]
            })?;

        let (transfer, config_home, relocated) =
            self.departing_store(&recovery, &worktree.path).await?;
        if relocated {
            blockers.push(finding(
                "relocated_session_store",
                "the profile keeps conversations outside the agent's store; remove that setting, or \
                 start a new session there",
            ));
        }
        // What a running agent has not written yet is no verdict: the plan
        // after its turn decides.
        let reference = conversation_reference(&recovery).ok_or_else(|| {
            let found = vec![finding(
                "missing_conversation",
                "the agent has reported no conversation yet; send it a message, wait for the answer, \
                 then run this again",
            )];
            if blockers.is_empty() {
                waiting(found, &busy)
            } else {
                found
            }
        })?;
        let inspected = self
            .inspect_content(id, &worktree.path, &transfer, &config_home, &reference)
            .await;
        let (inspection, conversation_bytes, hook_scripts) = judged(inspected, blockers, &busy)?;
        let Inspection {
            state,
            left_behind,
            carried,
        } = inspection;
        if let Some(over) = over_limit(&carried, conversation_bytes, self.inner.config.move_limits)
        {
            return Err([vec![over], busy].concat());
        }
        let warnings = content_warnings(&left_behind, &carried.credentials);
        Ok(Departure {
            session_id: id.clone(),
            live,
            record,
            recovery,
            worktree,
            binding,
            program_version,
            repository,
            state,
            reference,
            transfer,
            config_home,
            conversation_bytes,
            code_bytes: carried.bytes,
            credentials: carried.credentials,
            filters: carried.filters,
            warnings,
            hook_scripts,
            busy,
        })
    }

    /// The repository the session `id` works in, as a `move.toml` entry names
    /// it.
    pub(crate) async fn departing_repository(&self, id: &SessionId) -> Option<String> {
        let record = self.load_durable_session_record(id).await.ok()??;
        self.origin_identity(record.recovery?.project_id.as_deref())
            .await
    }

    /// Whether the session `id` runs, the version of its program and what its
    /// record keeps for a resume.
    async fn departing_record(
        &self,
        id: &SessionId,
    ) -> Result<(bool, Option<String>, SessionRecord, ResumeBinding), Vec<MoveFinding>> {
        let unreadable = |code: &str| vec![finding(code, UNREADABLE_RECORD)];
        let (live, program_version) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions
                .get(id)
                .ok_or_else(|| unreadable("session_not_found"))?;
            if entry.info.external == Some(true) {
                return Err(vec![finding(
                    "external_session",
                    "a session pohunek did not start does not move; start a new one there",
                )]);
            }
            (
                !is_terminal(entry.info.state),
                entry.runtime_version.as_ref().map(ToString::to_string),
            )
        };
        let record = self
            .load_durable_session_record(id)
            .await
            .map_err(|_unread| unreadable("session_store_failed"))?
            .ok_or_else(|| unreadable("session_store_failed"))?;
        let recovery = record.recovery.clone().ok_or_else(|| {
            vec![finding(
                "move_runtime_unsupported",
                "this agent cannot be resumed elsewhere; start a new session there",
            )]
        })?;
        Ok((live, program_version, record, recovery))
    }

    /// The conversation this host holds of the session `id`; empty when it
    /// cannot be told which files are its.
    pub(super) async fn conversation_held(&self, id: &SessionId) -> Vec<PathBuf> {
        let Ok((_, _, _, recovery)) = self.departing_record(id).await else {
            return Vec::new();
        };
        let Ok((transfer, config_home, _)) = self.departing_store(&recovery, &recovery.cwd).await
        else {
            return Vec::new();
        };
        let Some(reference) = conversation_reference(&recovery) else {
            return Vec::new();
        };
        tokio::task::spawn_blocking(move || {
            held_conversation(&transfer, &config_home, &reference).unwrap_or_default()
        })
        .await
        .unwrap_or_default()
    }

    /// What the session's agent declares for a move, its config home, and
    /// whether it keeps conversations elsewhere for this worktree.
    async fn departing_store(
        &self,
        recovery: &ResumeBinding,
        worktree: &Path,
    ) -> Result<(crate::agent::host::Transfer, PathBuf, bool), Vec<MoveFinding>> {
        let unreadable = |code: &str| vec![finding(code, "the session cannot be read for a move")];
        let agent = self
            .inner
            .profiles
            .resolve_agent_with(
                &recovery.agent,
                OptionRequest::Recorded(&recovery.agent_options),
            )
            .map_err(|_unknown| unreadable("agent_unavailable"))?;
        let transfer = agent
            .definition
            .transfer()
            .cloned()
            .ok_or_else(|| unreadable("move_runtime_unsupported"))?;
        let search_path = self.refreshed_search_path().await;
        let base = self
            .launch_base_environment(&search_path)
            .map_err(|_unset| unreadable("config_home_unknown"))?;
        let profile_env = agent
            .profile
            .as_ref()
            .map_or(&[][..], |profile| profile.env.as_slice());
        let config_home = agent
            .definition
            .config_home()
            .ok_or_else(|| unreadable("move_runtime_unsupported"))?
            .resolve(&|name| effective_variable(&base, profile_env, name))
            .map_err(|_unset| unreadable("config_home_unknown"))?;
        let relocated = self
            .check_store_relocation(&agent, worktree, &search_path)
            .await
            .is_err();
        Ok((transfer, config_home, relocated))
    }

    /// The repository identity of a registered project's origin.
    async fn origin_identity(&self, project_id: Option<&str>) -> Option<String> {
        let projects = self.projects()?;
        let id = project_id?.to_owned();
        let record = tokio::task::spawn_blocking(move || projects.find_by_id(&id))
            .await
            .ok()?
            .ok()??;
        repository::identity(record.origin_url.as_deref()?)
    }

    /// The worktree's state, the size of the conversation as it stands and the
    /// repository hook scripts of the worktree.
    async fn inspect_content(
        &self,
        id: &SessionId,
        worktree: &Path,
        transfer: &crate::agent::host::Transfer,
        config_home: &Path,
        reference: &str,
    ) -> Result<(Inspection, u64, Vec<HandoverHookScript>), ContentError> {
        let context = self.content_context().await;
        let root = self.move_root().map_err(|_unset| {
            ContentError::refused("source_unreadable", "no directory for move data")
        })?;
        let (worktree, transfer) = (worktree.to_path_buf(), transfer.clone());
        let (config_home, reference) = (config_home.to_path_buf(), reference.to_owned());
        // Its own area: a move of the session may be staging under its own id.
        let area_id = format!("{PLAN_AREA_PREFIX}{}-{}", id.0, ulid::Ulid::new());
        tokio::task::spawn_blocking(move || {
            let area = Staging::open(&root, context.limits)?.area(&area_id)?;
            let read = inspect(&context, &worktree, area.path()).and_then(|inspection| {
                let conversation = export_conversation(&transfer, &config_home, &reference, &area)?;
                let bytes = conversation.parts.iter().map(|part| part.size).sum();
                Ok((
                    inspection,
                    bytes,
                    crate::worktree::worktree_scripts(&worktree),
                ))
            });
            area.remove()?;
            read
        })
        .await
        .map_err(|_joined| ContentError::refused("source_unreadable", "the inspection failed"))?
    }

    /// Captures the stopped session of `departure` for the move `move_id`,
    /// leaving out of the bundle what the target has.
    ///
    /// # Errors
    ///
    /// Returns the content refusal in wire form.
    pub(crate) async fn capture_departure(
        &self,
        departure: &Departure,
        request: CaptureRequest,
    ) -> Result<Departing, protocol::ProtocolError> {
        let context = self.content_context().await;
        let departure = departure.clone();
        tokio::task::spawn_blocking(move || capture(&context, &departure, &request))
            .await
            .map_err(|_joined| {
                super::move_stream::content_error(&ContentError::refused(
                    "source_unreadable",
                    "the capture failed",
                ))
            })?
            .map_err(|error| super::move_stream::content_error(&error))
    }

    /// `departure` as the stopped agent left its record.
    ///
    /// # Errors
    ///
    /// Returns the store error, or `missing_conversation`.
    pub(crate) async fn reread_departure(
        &self,
        mut departure: Departure,
    ) -> Result<Departure, protocol::ProtocolError> {
        let gone = |what: &str| {
            super::move_stream::content_error(&ContentError::refused(
                "missing_conversation",
                what.to_owned(),
            ))
        };
        let record = self
            .load_durable_session_record(&departure.session_id)
            .await?
            .ok_or_else(|| gone("the session has no record"))?;
        let recovery = record
            .recovery
            .clone()
            .ok_or_else(|| gone("the session has no conversation"))?;
        departure.reference = conversation_reference(&recovery)
            .ok_or_else(|| gone("the agent has reported no conversation"))?;
        departure.record = record;
        departure.recovery = recovery;
        Ok(departure)
    }

    /// Removes what an outgoing move staged here, whoever ended it.
    pub(super) async fn discard_outgoing(&self, move_id: &str) {
        let Ok(Some(record)) = self.find_move(move_id).await else {
            return;
        };
        if record.role != MoveRole::Source || self.is_move_driven(move_id) {
            return;
        }
        self.discard_departure(move_id).await;
    }

    /// Removes the areas planning left when a daemon ended under it.
    pub(super) async fn sweep_plan_areas(&self) {
        let Ok(root) = self.move_root() else {
            return;
        };
        let swept = tokio::task::spawn_blocking(move || {
            let entries = match std::fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            for entry in entries {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(PLAN_AREA_PREFIX)
                {
                    std::fs::remove_dir_all(entry.path())?;
                }
            }
            Ok(())
        })
        .await;
        if !matches!(swept, Ok(Ok(()))) {
            tracing::warn!("what planning left was not removed");
        }
    }

    /// Removes the staged parts the capture of `move_id` left.
    pub(crate) async fn discard_departure(&self, move_id: &str) {
        let context = self.content_context().await;
        let Ok(root) = self.move_root() else {
            return;
        };
        let move_id = move_id.to_owned();
        let removed = tokio::task::spawn_blocking(move || {
            if !root.join(&move_id).exists() {
                return Ok(());
            }
            let area = Staging::open(&root, context.limits)?.area(&move_id)?;
            clear_move_directory(area.path()).map_err(ContentError::io("remove a sent move"))
        })
        .await;
        if !matches!(removed, Ok(Ok(()))) {
            tracing::warn!("what a sent move captured was not removed");
        }
    }

    async fn content_context(&self) -> Context {
        Context {
            search_path: self.refreshed_search_path().await,
            limits: self.inner.config.move_limits,
        }
    }

    /// Whether this daemon offers `session.move`.
    pub(crate) fn session_move_enabled(&self) -> bool {
        self.inner.config.session_move
    }

    /// The source moves of `id` that still run.
    pub(crate) async fn has_outgoing_move(&self, id: &SessionId) -> bool {
        self.load_moves().await.is_ok_and(|moves| {
            moves.iter().any(|record| {
                // A move taken back while its commit was out has no outcome.
                record.role == MoveRole::Source
                    && record.session_id == id.0
                    && record.outcome.is_none()
                    && is_running(record)
            })
        })
    }
}

/// The id of the conversation the record names; the file is named after it.
fn conversation_reference(recovery: &ResumeBinding) -> Option<String> {
    recovery.native_session_id.clone().or_else(|| {
        let path = recovery.native_session_path.as_deref()?;
        Path::new(path).file_stem()?.to_str().map(str::to_owned)
    })
}

/// Whether the finding `code` goes away by itself once the agent is done.
fn passes(code: &str) -> bool {
    matches!(code, "session_not_idle" | "background_work")
}

/// What the session's record alone says against a move.
fn record_blockers(record: &SessionRecord, recovery: &ResumeBinding) -> Vec<MoveFinding> {
    let mut blockers = Vec::new();
    if record
        .launch_rights
        .as_ref()
        .is_some_and(|rights| rights.owner_equivalent)
    {
        blockers.push(finding(
            "owner_equivalent",
            "a session with owner rights does not move; start a new session there",
        ));
    }
    if recovery.context_pin.is_some() {
        blockers.push(finding(
            "context_package",
            "a session with a context package does not move; start a new session there with it",
        ));
    }
    blockers
}

fn capture(
    context: &Context,
    departure: &Departure,
    request: &CaptureRequest,
) -> Result<Departing, ContentError> {
    let CaptureRequest {
        root,
        move_id,
        epoch,
        source,
        haves,
        link,
    } = request;
    let area = Staging::open(root, context.limits)?.area(move_id)?;
    let captured = snapshot(
        context,
        &SnapshotRequest {
            worktree: &departure.worktree.path,
            move_id,
            target_has: haves,
            link: link.as_deref(),
            area: &area,
        },
    )?;
    let conversation = export_conversation(
        &departure.transfer,
        &departure.config_home,
        &departure.reference,
        &area,
    )?;
    let (conversation_path, companions) = locate_conversation(
        &departure.transfer,
        &departure.config_home,
        &departure.reference,
    )?;
    let sent = SentContent {
        tree_digest: captured.state.digest(),
        conversation: conversation_path,
        companions,
    };

    let bundle = &captured.code.bundle;
    let mut parts = vec![OutgoingPart {
        name: BUNDLE_PART.to_owned(),
        size: bundle.size,
        sha256: bundle.sha256.clone(),
        path: area.part(BUNDLE_PART, bundle.size, &bundle.sha256)?,
    }];
    for (index, part) in conversation.parts.iter().enumerate() {
        let name = format!("conversation-{index}");
        parts.push(OutgoingPart {
            path: area.part(&name, part.size, &part.sha256)?,
            name,
            size: part.size,
            sha256: part.sha256.clone(),
        });
    }

    let record = travelled_record(departure)?;
    let captured_code = captured.code.clone();
    let (manifest, manifest_digest) = Manifest::new(ManifestParts {
        checkpoint_id: move_id.clone(),
        session_id: departure.session_id.0.clone(),
        epoch: *epoch,
        source: source.clone(),
        created_at: timestamp_now(),
        record,
        runtime: runtime_section(departure),
        conversation,
        repository: departure.repository.clone(),
        code: captured.code,
        left_behind: LeftBehind {
            background: ended_work(area.path()),
            ..captured.left_behind
        },
    })?
    .encode()?;
    let path = area.path().join("outgoing-manifest");
    std::fs::write(&path, &manifest).map_err(ContentError::io("write the manifest"))?;
    parts.insert(
        0,
        OutgoingPart {
            name: super::move_stream::MANIFEST_PART.to_owned(),
            size: manifest.len() as u64,
            sha256: sha256_hex(&manifest),
            path,
        },
    );
    Ok(Departing {
        code: captured_code,
        manifest_digest,
        parts,
        sent,
    })
}

/// The fields of the session record that travel with it.
fn travelled_record(
    departure: &Departure,
) -> Result<serde_json::Map<String, serde_json::Value>, ContentError> {
    let recovery = &departure.recovery;
    let info = &departure.record.info;
    let moved = MovedRecord {
        name: recovery.name.clone(),
        agent: recovery.agent.clone(),
        agent_options: recovery.agent_options.clone(),
        metadata: recovery.metadata.clone(),
        spawned_by: recovery.spawned_by.clone(),
        cols: recovery.cols,
        rows: recovery.rows,
        skip_repo_hooks: recovery.skip_repo_hooks,
        launch_rights: departure.record.launch_rights.clone(),
        base_branch: departure.worktree.base_branch.clone(),
        created_at: info.created_at.clone(),
        worktree_path: departure.worktree.path.display().to_string(),
    };
    let Ok(serde_json::Value::Object(record)) = serde_json::to_value(moved) else {
        return Err(ContentError::refused(
            "invalid_manifest",
            "the session record cannot be encoded",
        ));
    };
    Ok(record)
}

/// The runtime the manifest names, from the binding the session was launched
/// with.
fn runtime_section(departure: &Departure) -> RuntimeSection {
    let binding = &departure.binding;
    let runtime_id = binding.runtime_id.as_str().to_owned();
    let (package_id, package_version, package_digest) = match &binding.provenance {
        BindingProvenance::Package {
            package,
            package_digest,
        } => (
            package.id.to_string(),
            package.version.to_string(),
            package_digest.to_string(),
        ),
        BindingProvenance::Builtin {
            package,
            descriptor_digest,
        } => (
            package
                .as_ref()
                .map_or_else(|| runtime_id.clone(), |package| package.id.to_string()),
            package.as_ref().map_or_else(
                || "builtin".to_owned(),
                |package| package.version.to_string(),
            ),
            descriptor_digest.to_string(),
        ),
    };
    RuntimeSection {
        runtime_id,
        package_id,
        package_version,
        package_digest,
        program_version: departure.program_version.clone(),
        args_digest: super::move_preflight::launch_args_digest(&departure.recovery.args),
    }
}

/// The SHA-256 of the first `len` bytes of `path`, compared with what a target
/// holds before a part is continued.
pub(crate) fn prefix_digest(path: &Path, len: u64) -> std::io::Result<String> {
    use sha2::Digest as _;
    let mut prefix = std::fs::File::open(path)?.take(len);
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut prefix, &mut hasher)?;
    let mut digest = String::new();
    for byte in hasher.finalize() {
        let _ = write!(digest, "{byte:02x}");
    }
    Ok(digest)
}
