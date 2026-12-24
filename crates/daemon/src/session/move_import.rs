//! Turning a received move into a session of this host.
//!
//! `handover.stage` imports the code and the conversation and prepares the
//! session record, `handover.commit` writes that record and starts the agent.
//! Both are idempotent.
//!
//! The move directory holds two files besides the parts. `journal.json` names
//! every change of the import before it is made, so a revoked or interrupted
//! import is reverted from it, also after a restart. `prepared.json` holds the
//! record and the worktree binding the commit writes, so a commit needs nothing
//! that lived in memory. A committed move is never reverted.
//!
//! Locks are taken in this order: the writer of the move, the lifecycle of the
//! session, the persistence lock.

// Rust guideline compliant 2026-06-26

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use protocol::{
    CustodyState, ErrorClass, HandoverOutcome, HostRef, MoveStep, ProtocolError, RuntimeRef,
    RuntimeState, SessionCapabilities, SessionId, SessionInfo, SessionState, StateSource,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::arrival_note::{asked_by_session, clear_move_directory, keep_note, MoveNote};
use super::custody::same_host;
use super::move_archive::{bring_back, put_away, put_away_plan, PutAway};
use super::move_record::MovedRecord;
use super::{
    input_rules_for_definition, timestamp_now, validate_session_metadata, validate_session_name,
    SessionRegistry, Unavailability,
};
use crate::agent::host;
use crate::agent::profile::rights::ProfileRights;
use crate::agent::profile::{OptionRequest, ResolvedAgent};
use crate::agent::{NativeReferenceProvenance, SessionRefKind};
use crate::checkpoint::{
    held_conversation, import_code_journaled, install_conversation_journaled, CodePlan,
    ContentError, Context, Destination, ImportRequest, InstalledConversation, KeptWorktree,
    Manifest, Staging,
};
use crate::runtime::environment::effective_variable;
use crate::store::{
    CommitRefusal, CommitResult, Custody, DesiredState, LaunchCheckout, MoveOutcome, MoveRecord,
    MoveRole, PostCreate, ResumeBinding, RuntimeRecord, SessionRecord, StoreMutation,
    StoredInputRules, WorktreeBinding, WorktreeStatus, STORE_SCHEMA_VERSION,
};
use crate::worktree::latest_incoming;

/// The file that names every change of an import.
const JOURNAL_FILE: &str = "journal.json";
/// The file that holds what the commit writes.
const PREPARED_FILE: &str = "prepared.json";
/// Mode of the files of a move.
const FILE_MODE: u32 = 0o600;

/// The changes of an import, written before each part of them is made.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Journal {
    code: Option<CodePlan>,
    conversation: Option<InstalledConversation>,
    /// The conversation of a superseded copy, out of the way of the new one.
    #[serde(default)]
    put_away: PutAway,
}

/// What a commit of a staged move writes.
#[derive(Debug, Serialize, Deserialize)]
struct Prepared {
    session: SessionRecord,
    worktree: WorktreeBinding,
    renamed: bool,
}

/// The session a staged move is ready to become.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Staged {
    pub(crate) branch: String,
    pub(crate) renamed: bool,
    /// Whether the import made the worktree, rather than updating a kept one.
    pub(crate) new_worktree: bool,
}

fn refused(code: &'static str, message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorClass::Daemon, code, message, None)
}

fn content(error: &ContentError) -> ProtocolError {
    super::move_stream::content_error(error)
}

/// Writes `value` to `directory/name` so that a restart finds all of it or the
/// file as it was.
pub(super) fn write_durable<T: Serialize>(
    directory: &Path,
    name: &str,
    value: &T,
) -> Result<(), ContentError> {
    let failed = ContentError::io("write a move file");
    let bytes = serde_json::to_vec(value)
        .map_err(|_unwritable| ContentError::refused("unsafe_path", "a path is not UTF-8"))?;
    let temporary = directory.join(format!("{name}.tmp"));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(FILE_MODE)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, directory.join(name)))
        .and_then(|()| std::fs::File::open(directory)?.sync_all());
    written.map_err(failed)
}

/// The content of `directory/name`; `None` when there is no such file.
pub(super) fn read_file<T: DeserializeOwned>(
    directory: &Path,
    name: &str,
) -> Result<Option<T>, ContentError> {
    let bytes = match std::fs::read(directory.join(name)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ContentError::io("read a move file")(error)),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_broken| ContentError::refused("move_file_broken", format!("{name} is broken")))
}

/// Reverts what the journal in `directory` names, then drops the journal.
fn undo_journal(context: &Context, directory: &Path) -> Result<(), ContentError> {
    let Some(journal) = read_file::<Journal>(directory, JOURNAL_FILE)? else {
        return Ok(());
    };
    // Nothing may commit a record whose content is being reverted.
    match std::fs::remove_file(directory.join(PREPARED_FILE)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(ContentError::io("remove the prepared record")(error))
        }
        _ => {}
    }
    // The new conversation goes before the old one comes back to its place.
    let conversation = journal
        .conversation
        .map_or(Ok(()), |conversation| conversation.undo())
        .and_then(|()| {
            bring_back(&journal.put_away).map_err(ContentError::io("put a conversation back"))
        });
    let code = journal
        .code
        .map_or(Ok(()), |code| code.undo(context, directory));
    conversation.and(code)?;
    std::fs::remove_file(directory.join(JOURNAL_FILE))
        .map_err(ContentError::io("remove the import journal"))
}

/// Everything the blocking import needs.
struct Import {
    context: Context,
    directory: PathBuf,
    manifest: Manifest,
    move_id: String,
    repo: PathBuf,
    worktrees: Arc<crate::worktree::WorktreeManager>,
    kept: Option<KeptWorktree>,
    transfer: host::Transfer,
    config_home: PathBuf,
    /// The commit of an earlier capture this host keeps for the session.
    prepared: Option<String>,
    /// The code is in the repository already.
    from_kept: bool,
    /// Where the conversation a superseded copy left here goes.
    displaced: Option<PathBuf>,
}

/// Imports the code and the conversation; reverts both when either fails.
fn import(
    work: &Import,
    area: &crate::checkpoint::Area,
) -> Result<(crate::checkpoint::Imported, PathBuf), ContentError> {
    let session = work.manifest.session_id.as_str();
    let new_worktree = |branch: &str| {
        work.worktrees
            .worktree_path(session, &work.repo, branch)
            .map_err(|error| error.msg)
    };
    let request = ImportRequest {
        repo: &work.repo,
        move_id: &work.move_id,
        code: &work.manifest.code,
        area,
        prepared: work.prepared.as_deref(),
        // A take-over starts from what this host was sent earlier.
        kept: work.from_kept,
        destination: Destination {
            new_worktree: &new_worktree,
            kept: work.kept.clone(),
        },
    };
    let mut journal = Journal::default();
    let cleared = work.displaced.as_ref().map_or(Ok(()), |into| {
        let reference = &work.manifest.conversation.reference;
        let held = held_conversation(&work.transfer, &work.config_home, reference)?;
        if held.is_empty() {
            return Ok(());
        }
        journal.put_away = put_away_plan(held, into);
        write_durable(&work.directory, JOURNAL_FILE, &journal)?;
        put_away(&journal.put_away).map_err(ContentError::io("put a conversation away"))
    });
    let imported = cleared.and_then(|()| {
        import_code_journaled(&work.context, &request, &mut |plan| {
            journal.code = Some(plan.clone());
            write_durable(&work.directory, JOURNAL_FILE, &journal)
        })
    });
    let installed = imported.and_then(|(imported, _keep)| {
        install_conversation_journaled(
            &work.transfer,
            &work.config_home,
            &imported.worktree,
            &work.manifest.conversation,
            area,
            &mut |plan| {
                journal.conversation = Some(plan.clone());
                write_durable(&work.directory, JOURNAL_FILE, &journal)
            },
        )
        .map(|installed| (imported, installed.file))
    });
    if installed.is_err() {
        if let Err(error) = undo_journal(&work.context, &work.directory) {
            tracing::warn!(%error, "reverting a failed move import failed");
        }
    }
    installed
}

impl SessionRegistry {
    pub(crate) fn move_root(&self) -> Result<PathBuf, ProtocolError> {
        self.inner.config.move_staging_root.clone().ok_or_else(|| {
            refused(
                "move_config_unavailable",
                "this daemon has no directory for move data",
            )
        })
    }

    pub(crate) async fn move_context(&self) -> Context {
        let search_path = self.refreshed_search_path().await;
        Context {
            search_path,
            limits: self.inner.config.move_limits,
        }
    }

    /// The record of the incoming move `move_id` that `source` makes of
    /// `session_id`.
    async fn incoming_of(
        &self,
        session_id: &SessionId,
        move_id: &str,
        source: &HostRef,
    ) -> Result<MoveRecord, ProtocolError> {
        self.find_move(move_id)
            .await?
            .filter(|record| {
                record.role == MoveRole::Target
                    && record.session_id == session_id.0
                    && same_host(&record.peer, source)
            })
            .ok_or_else(|| ProtocolError::move_peer_not_allowed("another_move"))
    }

    /// The rights a session another host moved here may at most have, when
    /// `id` is one.
    pub(super) async fn moved_rights(&self, id: &SessionId) -> Option<ProfileRights> {
        let sessions = self.inner.sessions.read().await;
        let entry = sessions.get(id)?;
        entry.custody.as_ref()?;
        entry.launch_rights.as_deref().cloned()
    }

    /// What a resume of `id` in `cwd` appends when the session has moved: its
    /// conversation may still name the directory it had on another host.
    pub(super) async fn moved_resume_args(
        &self,
        id: &SessionId,
        definition: &crate::agent::host::RuntimeDefinition,
        cwd: &Path,
    ) -> Vec<String> {
        let moved = self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .is_some_and(|entry| entry.custody.is_some());
        definition
            .transfer()
            .filter(|_| moved)
            .zip(cwd.to_str())
            .map_or_else(Vec::new, |(transfer, cwd)| transfer.resume_cwd_args(cwd))
    }

    /// The worktree `session_id` left here, with what was sent from it.
    pub(super) async fn kept_worktree(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<KeptWorktree>, ProtocolError> {
        let custody = {
            let sessions = self.inner.sessions.read().await;
            sessions
                .get(session_id)
                .and_then(|entry| entry.custody.as_deref().cloned())
        };
        let away = custody.filter(|custody| custody.state == CustodyState::Away);
        let Some(sent) = self
            .custody_move(away.as_ref())
            .await
            .and_then(|record| record.sent)
        else {
            return Ok(None);
        };
        let id = session_id.0.clone();
        let binding = self
            .with_store(move |store| store.find_worktree_for_session(&id))
            .await?;
        Ok(binding.map(|binding| KeptWorktree {
            path: binding.path,
            sent_digest: sent.tree_digest,
        }))
    }

    /// Imports the move `move_id` of manifest `manifest_digest`.
    ///
    /// The work goes on when the caller's connection drops.
    ///
    /// # Errors
    ///
    /// Returns `move_revoked`, `move_blocked`, `digest_mismatch`, the refusal
    /// of the content or the store error; the host is then as it was.
    pub(crate) async fn stage_incoming_move(
        &self,
        session_id: SessionId,
        move_id: String,
        manifest_digest: String,
        source: HostRef,
    ) -> Result<Staged, ProtocolError> {
        let registry = self.clone();
        tokio::spawn(async move {
            registry
                .stage_locked(&session_id, &move_id, &manifest_digest, &source)
                .await
        })
        .await
        .map_err(|_joined| refused("move_staging_failed", "the import task failed"))?
    }

    async fn stage_locked(
        &self,
        session_id: &SessionId,
        move_id: &str,
        manifest_digest: &str,
        source: &HostRef,
    ) -> Result<Staged, ProtocolError> {
        crate::checkpoint::validate_id(move_id, "move id").map_err(|error| content(&error))?;
        let root = self.move_root()?;
        let (_cancel, _writer) = self.claim_writer(move_id).await;
        let _guard = self.lock_lifecycle(session_id).await;
        let record = self.incoming_of(session_id, move_id, source).await?;
        if record.outcome == Some(MoveOutcome::Revoked) {
            return Err(refused("move_revoked", "the move is settled on this host"));
        }
        if record.manifest_digest.as_deref() != Some(manifest_digest) {
            return Err(refused("digest_mismatch", "the move has another manifest"));
        }
        let directory = root.join(move_id);
        if record.outcome.is_some() || record.step == MoveStep::Staged {
            return self.staged_answer(move_id, &directory).await;
        }
        if pohunek_platform::paths::valid_worker_session_id(&session_id.0).is_none() {
            return Err(refused(
                "move_blocked",
                "session_id_unusable: no session of this host can have that id",
            ));
        }
        if let Some((code, detail)) = self
            .incoming_blockers(session_id, move_id, record.epoch_to)
            .await?
            .first()
        {
            return Err(refused("move_blocked", format!("{code}: {detail}")));
        }
        self.clear_revoked_imports(session_id, &root).await?;
        let context = self.move_context().await;
        // An import cut off by a restart is reverted before it runs again.
        let (undo_context, interrupted) = (context.clone(), directory.clone());
        blocking(move || undo_journal(&undo_context, &interrupted)).await?;
        let staged = match self
            .import_and_prepare(&record, manifest_digest, &root, context.clone())
            .await
        {
            Ok(staged) => staged,
            Err(error) => {
                if let Err(undo) = blocking(move || undo_journal(&context, &directory)).await {
                    tracing::warn!(code = %undo.code, "reverting a refused move import failed");
                }
                return Err(error);
            }
        };
        // From here on the record may be visible as staged, so the import
        // stays even when the write reports a failure.
        let mut record = record;
        record.step = MoveStep::Staged;
        record.post_create = if staged.new_worktree {
            Some(PostCreate::Pending)
        } else {
            // A kept worktree still owes what it never finished.
            latest_incoming(&self.load_moves().await?, &session_id.0)
                .and_then(|earlier| earlier.post_create)
                .filter(|state| *state != PostCreate::Done)
        };
        record.updated_at = timestamp_now();
        self.write_incoming(record).await?;
        Ok(staged)
    }

    async fn staged_answer(
        &self,
        move_id: &str,
        directory: &Path,
    ) -> Result<Staged, ProtocolError> {
        let directory = directory.to_path_buf();
        let prepared = blocking(move || read_file::<Prepared>(&directory, PREPARED_FILE)).await?;
        if let Some(prepared) = prepared {
            return Ok(Staged {
                branch: prepared.worktree.branch,
                renamed: prepared.renamed,
                new_worktree: false,
            });
        }
        // A committed move keeps no files; the binding names the branch.
        let record = self.find_move(move_id).await?;
        let session_id = record.map(|record| record.session_id).unwrap_or_default();
        let binding = self
            .with_store(move |store| store.find_worktree_for_session(&session_id))
            .await?;
        binding.map_or_else(
            || {
                Err(refused(
                    "move_staging_failed",
                    "the staged move has no files",
                ))
            },
            |binding| {
                Ok(Staged {
                    branch: binding.branch,
                    renamed: false,
                    new_worktree: false,
                })
            },
        )
    }

    async fn import_and_prepare(
        &self,
        record: &MoveRecord,
        manifest_digest: &str,
        root: &Path,
        context: Context,
    ) -> Result<Staged, ProtocolError> {
        let directory = root.join(&record.move_id);
        let manifest = {
            let (directory, digest) = (directory.clone(), manifest_digest.to_owned());
            blocking(move || super::move_stream::stored_manifest_in(&directory, &digest)).await?
        };
        let moved =
            MovedRecord::from_manifest(&manifest.record).map_err(|error| content(&error))?;
        let target = self.resolve_moved_agent(&manifest, &moved).await?;
        let project = self
            .project_of(&manifest.repository)
            .await
            .map_err(|(code, detail)| refused("move_blocked", format!("{code}: {detail}")))?;
        // Asked again here: a take-over runs no check before it.
        self.refuse_sandboxed_arrival(&project.id, &project.repo_root)
            .await?;
        let worktrees = self
            .inner
            .worktree
            .clone()
            .ok_or_else(|| refused("move_blocked", "this host makes no session worktrees"))?;
        let session_id = SessionId(record.session_id.clone());
        let displaced = if self
            .is_superseded(&SessionId(record.session_id.clone()))
            .await
        {
            let newer_work = self
                .may_hold_newer_work(&SessionId(record.session_id.clone()))
                .await?;
            Some(self.displaced_directory(&record.move_id, newer_work)?)
        } else {
            None
        };
        let work = Import {
            from_kept: record.checkpoint_id.is_some(),
            context,
            directory: directory.clone(),
            manifest: manifest.clone(),
            move_id: record.move_id.clone(),
            repo: project.repo_root.clone(),
            worktrees: Arc::clone(&worktrees),
            kept: self.kept_worktree(&session_id).await?,
            transfer: target.transfer.clone(),
            config_home: target.config_home.clone(),
            // The caller holds the lifecycle lock, so the record stands.
            prepared: self
                .held_for_move(&session_id, &record.peer)
                .await
                .and_then(|slot| slot.prepared_commit),
            displaced,
        };
        let staging = root.to_path_buf();
        let limits = self.inner.config.move_limits;
        let (imported, conversation) = blocking(move || {
            let area = Staging::open(&staging, limits)?.area(&work.move_id)?;
            let imported = import(&work, &area)?;
            // The imported files reach the disk before the move counts as
            // staged.
            rustix::fs::sync();
            Ok(imported)
        })
        .await?;
        self.check_relocated(&target.agent, &imported.worktree)
            .await?;
        // What arrived may carry a policy the project checkout does not.
        self.refuse_sandboxed_arrival(&project.id, &imported.worktree)
            .await?;
        self.check_imported_hooks(&project.id, moved.skip_repo_hooks, &imported.worktree)
            .await?;
        let prepared = self.prepared(
            record,
            &manifest,
            &moved,
            &target,
            &project,
            &imported,
            &conversation,
        )?;
        let staged = Staged {
            branch: imported.branch.clone(),
            renamed: imported.renamed,
            new_worktree: !imported.in_place,
        };
        let note = MoveNote::Arrived {
            from: record.peer.label.clone(),
            old_worktree: moved.worktree_path.clone(),
            left: (&manifest.left_behind).into(),
            asked: asked_by_session(record),
        };
        blocking(move || {
            write_durable(&directory, PREPARED_FILE, &prepared)?;
            keep_note(&directory, &note)
        })
        .await?;
        Ok(staged)
    }

    /// Refuses to hand the staged move `move_id` to this host where a sandbox
    /// is required by now, by the project or by what arrived.
    pub(super) async fn refuse_sandboxed_staged(&self, move_id: &str) -> Result<(), ProtocolError> {
        let directory = self.move_root()?.join(move_id);
        let prepared = blocking(move || read_file::<Prepared>(&directory, PREPARED_FILE)).await?;
        let Some(Prepared { worktree, .. }) = prepared else {
            return Err(refused("move_blocked", "the staged move cannot be read"));
        };
        let project = worktree.project_id.as_deref().unwrap_or_default();
        self.refuse_sandboxed_arrival(project, &worktree.repository)
            .await?;
        self.refuse_sandboxed_arrival(project, &worktree.path).await
    }

    /// Refuses a moved session where `directory` requires a sandbox.
    async fn refuse_sandboxed_arrival(
        &self,
        project: &str,
        directory: &Path,
    ) -> Result<(), ProtocolError> {
        match self.arrival_refusal(project, directory).await {
            Some(detail) => Err(refused(
                "move_blocked",
                format!("sandbox_required: {detail}"),
            )),
            None => Ok(()),
        }
    }

    /// The required-hook rule over what actually arrived: the worktree or the
    /// permission may have changed since `handover.check`.
    async fn check_imported_hooks(
        &self,
        project_id: &str,
        skips_repo_layer: bool,
        worktree: &Path,
    ) -> Result<(), ProtocolError> {
        let (Some(manager), Some(projects)) = (self.inner.worktree.clone(), self.projects()) else {
            return Err(refused(
                "move_blocked",
                "this host makes no session worktrees",
            ));
        };
        let (id, worktree) = (project_id.to_owned(), worktree.to_path_buf());
        let judged = tokio::task::spawn_blocking(move || {
            let record = projects.find_by_id(&id)?;
            Ok::<_, ProtocolError>(record.map(|record| {
                let scripts = crate::worktree::worktree_scripts(&worktree);
                manager.moved_hooks(&record, &record.repo_root, skips_repo_layer, &scripts)
            }))
        })
        .await
        .map_err(|_joined| refused("move_blocked", "the hook check failed"))??;
        let Some(hooks) = judged else {
            return Err(refused(
                "move_blocked",
                "the project is no longer registered",
            ));
        };
        match hooks.refused {
            Some(code) => Err(refused("move_blocked", code)),
            None => Ok(()),
        }
    }

    /// What this host launches the moved session with.
    async fn resolve_moved_agent(
        &self,
        manifest: &Manifest,
        moved: &MovedRecord,
    ) -> Result<TargetAgent, ProtocolError> {
        let blocked = |code: &str| refused("move_blocked", code.to_owned());
        let agent = self
            .inner
            .profiles
            .resolve_agent_with(&moved.agent, OptionRequest::Recorded(&moved.agent_options))
            .map_err(|_unknown| blocked("agent_unavailable"))?;
        if agent.base.as_str() != manifest.runtime.runtime_id {
            return Err(blocked("profile_runtime_differs"));
        }
        if agent
            .profile
            .as_ref()
            .is_some_and(|profile| !profile.secret_env.is_empty())
        {
            return Err(blocked("profile_uses_secret_env"));
        }
        if agent.native_launch().is_none() {
            return Err(blocked("move_runtime_unsupported"));
        }
        if self
            .inner
            .profiles
            .runtimes()
            .verify_launchable(&agent.definition)
            .is_err()
        {
            return Err(blocked("runtime_unavailable"));
        }
        if moved
            .launch_rights
            .as_ref()
            .is_some_and(|rights| rights.owner_equivalent)
        {
            return Err(blocked("owner_equivalent"));
        }
        let transfer = agent
            .definition
            .transfer()
            .cloned()
            .ok_or_else(|| blocked("move_runtime_unsupported"))?;
        let search_path = self.refreshed_search_path().await;
        let base = self.launch_base_environment(&search_path)?;
        let profile_env = agent
            .profile
            .as_ref()
            .map_or(&[][..], |profile| profile.env.as_slice());
        let config_home = agent
            .definition
            .config_home()
            .ok_or_else(|| blocked("move_runtime_unsupported"))?
            .resolve(&|name| effective_variable(&base, profile_env, name))
            .map_err(|_unset| blocked("config_home_unknown"))?;
        let rights = self.profile_rights(&agent.name).await;
        Ok(TargetAgent {
            agent,
            transfer,
            config_home,
            rights,
        })
    }

    async fn check_relocated(
        &self,
        agent: &ResolvedAgent,
        worktree: &Path,
    ) -> Result<(), ProtocolError> {
        let search_path = self.refreshed_search_path().await;
        self.check_store_relocation(agent, worktree, &search_path)
            .await
    }

    /// The record and binding the commit of `record` writes.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "the record is built from the move, what travelled, what this host resolved and what the import made"
    )]
    fn prepared(
        &self,
        record: &MoveRecord,
        manifest: &Manifest,
        moved: &MovedRecord,
        target: &TargetAgent,
        project: &protocol::ProjectInfo,
        imported: &crate::checkpoint::Imported,
        conversation: &Path,
    ) -> Result<Prepared, ProtocolError> {
        let agent = &target.agent;
        let id = SessionId(record.session_id.clone());
        let name = validate_session_name(moved.name.as_deref())?;
        validate_session_metadata(&moved.metadata)?;
        let native = agent.native_launch();
        let by_path = native
            .as_ref()
            .is_some_and(|native| native.reference_kind() == SessionRefKind::Path);
        let reference = manifest.conversation.reference.clone();
        let native_session_id = (!by_path).then(|| reference.clone());
        let native_session_path = if by_path {
            Some(
                conversation
                    .to_str()
                    .ok_or_else(|| refused("unsafe_path", "the conversation path is not UTF-8"))?
                    .to_owned(),
            )
        } else {
            None
        };
        let provenance = if native
            .as_ref()
            .is_some_and(|native| native.assigned().is_some())
        {
            NativeReferenceProvenance::Assigned
        } else {
            NativeReferenceProvenance::Reported
        };
        let input_rules = agent
            .profile
            .as_ref()
            .and_then(|profile| profile.input_rules)
            .unwrap_or_else(|| input_rules_for_definition(&agent.definition, &self.inner.config));
        // Rights only narrow: a session that recorded none gets no more than
        // the profile here, and never owner rights.
        let travelled = moved.launch_rights.as_ref().map_or_else(
            || ProfileRights {
                owner_equivalent: false,
                spawn_profiles: None,
            },
            ProfileRights::from_record,
        );
        let rights = travelled.narrowed_by(&target.rights);
        let agent_base = RuntimeRef::from(agent.base.clone());
        let agent_options = agent.agent_options();
        let now = timestamp_now();
        let worktree = imported.worktree.clone();
        let repo = project.repo_root.clone();
        let branch = imported.branch.clone();
        let info = SessionInfo {
            sandbox: None,
            id: id.clone(),
            external: Some(false),
            capabilities: SessionCapabilities {
                resume: true,
                ..SessionCapabilities::default()
            },
            capability_refusals: None,
            children: None,
            placement: None,
            name: name.clone(),
            agent: agent.name.clone(),
            agent_base: agent_base.clone(),
            agent_display_name: None,
            agent_options: agent_options.clone(),
            cwd: worktree.clone(),
            cwd_source: Some(protocol::CwdSource::Launch),
            pid: 0,
            runtime: None,
            cols: moved.cols,
            rows: moved.rows,
            attach_ownership: None,
            state: SessionState::Stopped,
            state_source: StateSource::Process,
            activity: None,
            blocked_kind: None,
            agent_error: None,
            activity_epoch: None,
            activity_revision: None,
            subagents: Vec::new(),
            background: None,
            active_agent: None,
            active_agent_base: None,
            active_agent_pid: None,
            active_agent_session_id: None,
            active_agent_session_path: None,
            native_session_id: native_session_id.clone(),
            native_session_path: native_session_path.clone(),
            native_last_activity_at: None,
            project_id: Some(project.id.clone()),
            project_label: None,
            is_linked_worktree: Some(true),
            repo: Some(repo.clone()),
            branch: Some(branch.clone()),
            worktree_path: Some(worktree.clone()),
            warnings: Vec::new(),
            output_force_closed: false,
            preparation: None,
            custody: None,
            metadata: moved.metadata.clone(),
            spawned_by: moved.spawned_by.clone(),
            skip_repo_hooks: moved.skip_repo_hooks,
            attention_isolated_by: None,
            initial_input: None,
            recovery_note: None,
            created_at: moved.created_at.clone(),
            updated_at: now.clone(),
            ended_at: Some(now.clone()),
            exit_code: None,
        };
        let recovery = ResumeBinding {
            session_id: id.0.clone(),
            name,
            agent: agent.name.clone(),
            agent_base,
            cwd: worktree.clone(),
            cols: moved.cols,
            rows: moved.rows,
            native_session_id,
            native_session_path,
            project_id: Some(project.id.clone()),
            is_linked_worktree: Some(true),
            metadata: moved.metadata.clone(),
            spawned_by: moved.spawned_by.clone(),
            skip_repo_hooks: moved.skip_repo_hooks,
            program: agent.program().to_owned(),
            args: agent.snapshot_args(),
            input_rules: StoredInputRules::from(input_rules),
            native_launch: native,
            launch_binding: agent.definition.launch_pin(),
            native_reference_provenance: provenance,
            profile_revision: self.inner.profiles.revision_of(agent)?,
            agent_options,
            native_launch_unresolved: false,
            launch_checkout: Some(Box::new(LaunchCheckout {
                cwd: worktree.clone(),
                project_id: Some(project.id.clone()),
            })),
            context_pin: None,
        };
        let session = SessionRecord {
            schema_version: STORE_SCHEMA_VERSION,
            session_id: id.0.clone(),
            desired_state: DesiredState::Stopped,
            transaction: None,
            info,
            recovery: Some(recovery),
            native_identity_ordering: None,
            runtime: RuntimeRecord {
                state: RuntimeState::Terminal,
                worker_id: None,
                worker_instance_id: None,
                service_id: None,
                generation: None,
                executable: None,
                reason: None,
            },
            active_agent_origin: None,
            create_request: None,
            launch_rights: Some(rights.to_record()),
            worker_process: None,
            custody: Some(Box::new(Custody {
                epoch: record.epoch_to,
                state: CustodyState::Owner,
                move_id: Some(record.move_id.clone()),
                peer: Some(record.peer.clone()),
                since: now.clone(),
                may_hold_newer_work: false,
            })),
        };
        let binding = WorktreeBinding {
            session_id: id.0,
            repository: repo,
            branch_slug: crate::worktree::branch_slug(&branch),
            branch,
            base_branch: moved.base_branch.clone(),
            path: worktree,
            agent: agent.name.clone(),
            status: WorktreeStatus::Active,
            project_id: Some(project.id.clone()),
            skip_repo_hooks: moved.skip_repo_hooks,
            created_at: now.clone(),
            updated_at: now,
        };
        Ok(Prepared {
            session,
            worktree: binding,
            renamed: imported.renamed,
        })
    }

    /// The commit point: writes the staged session and starts it. `None` when
    /// the answer could not be made durable.
    ///
    /// The work goes on when the caller's connection drops.
    ///
    /// # Errors
    ///
    /// Returns `move_not_staged`, `digest_mismatch`, `epoch_stale` or the
    /// store error. None of these settles the move: the source resolves it.
    pub(crate) async fn commit_incoming_move(
        &self,
        session_id: SessionId,
        move_id: String,
        manifest_digest: String,
        source: HostRef,
    ) -> Result<Option<HandoverOutcome>, ProtocolError> {
        let registry = self.clone();
        tokio::spawn(async move {
            let outcome = registry
                .commit_locked(&session_id, &move_id, &manifest_digest, &source)
                .await?;
            // The session is here: what was sent ahead of it has served.
            if outcome == Some(HandoverOutcome::Committed) {
                if let Err(error) = registry.drop_preparation(&session_id, &source).await {
                    tracing::warn!(code = %error.code, "a used preparation stays kept");
                }
            }
            Ok(outcome)
        })
        .await
        .map_err(|_joined| refused("move_commit_failed", "the commit task failed"))?
    }

    async fn commit_locked(
        &self,
        session_id: &SessionId,
        move_id: &str,
        manifest_digest: &str,
        source: &HostRef,
    ) -> Result<Option<HandoverOutcome>, ProtocolError> {
        crate::checkpoint::validate_id(move_id, "move id").map_err(|error| content(&error))?;
        let root = self.move_root()?;
        let _guard = self.lock_lifecycle(session_id).await;
        let record = self.incoming_of(session_id, move_id, source).await?;
        let prepared = if record.outcome.is_none() {
            let directory = root.join(move_id);
            let read = blocking(move || read_file::<Prepared>(&directory, PREPARED_FILE)).await?;
            read.filter(|_| record.step == MoveStep::Staged)
        } else {
            None
        };
        let result = match (record.outcome, prepared) {
            (Some(_), _) => {
                // Answers like a resolve, which makes the outcome durable first.
                let outcome = self
                    .resolve_incoming_locked(
                        session_id,
                        move_id,
                        record.epoch_from,
                        record.epoch_to,
                        source.clone(),
                    )
                    .await?;
                match outcome {
                    Some(HandoverOutcome::Committed) => {
                        CommitResult::Settled(MoveOutcome::Committed)
                    }
                    Some(HandoverOutcome::Revoked) => CommitResult::Settled(MoveOutcome::Revoked),
                    None => CommitResult::NotSettled,
                }
            }
            (None, None) => CommitResult::Refused(CommitRefusal::NotStaged),
            (None, Some(prepared)) => {
                let _persist = self.inner.persist_lock.lock().await;
                let (id, digest) = (move_id.to_owned(), manifest_digest.to_owned());
                let now = timestamp_now();
                let result = self
                    .with_store(move |store| {
                        store.commit_move(&id, &digest, &prepared.session, &prepared.worktree, &now)
                    })
                    .await?;
                if matches!(result, CommitResult::Committed | CommitResult::NotSettled) {
                    self.install_committed(session_id, move_id).await?;
                }
                result
            }
        };
        let outcome = match result {
            CommitResult::Committed => Some(HandoverOutcome::Committed),
            CommitResult::NotSettled => None,
            CommitResult::Settled(MoveOutcome::Committed) => {
                let _persist = self.inner.persist_lock.lock().await;
                self.install_committed(session_id, move_id).await?;
                Some(HandoverOutcome::Committed)
            }
            CommitResult::Settled(MoveOutcome::Revoked) => Some(HandoverOutcome::Revoked),
            CommitResult::Refused(refusal) => {
                let (code, text) = match refusal {
                    CommitRefusal::Unknown | CommitRefusal::NotStaged => {
                        ("move_not_staged", "the move is not staged here")
                    }
                    CommitRefusal::DigestMismatch => {
                        ("digest_mismatch", "the move has another manifest")
                    }
                    CommitRefusal::StaleEpoch => (
                        "epoch_stale",
                        "this host knows the session at this epoch or a higher one",
                    ),
                    CommitRefusal::RecordMismatch => (
                        "move_record_mismatch",
                        "the staged record does not describe the move",
                    ),
                };
                return Err(refused(code, text));
            }
        };
        if outcome == Some(HandoverOutcome::Committed) {
            self.after_commit(move_id, true).await;
        }
        Ok(outcome)
    }

    /// Registers the session the commit of `move_id` wrote, unless it is
    /// registered already or has left this host since. The caller holds the
    /// lifecycle and persistence locks.
    async fn install_committed(
        &self,
        session_id: &SessionId,
        move_id: &str,
    ) -> Result<(), ProtocolError> {
        let Some(record) = self.load_durable_session_record(session_id).await? else {
            return Ok(());
        };
        let committed = record.custody.as_deref().is_some_and(|custody| {
            custody.state == CustodyState::Owner && custody.move_id.as_deref() == Some(move_id)
        });
        let installed = self
            .inner
            .sessions
            .read()
            .await
            .get(session_id)
            .map(|entry| {
                entry
                    .custody
                    .as_deref()
                    .is_some_and(|custody| custody.move_id.as_deref() == Some(move_id))
            });
        if !committed || installed == Some(true) {
            return Ok(());
        }
        let (_, entry) =
            self.unavailable_entry(record, &Unavailability::other(RuntimeState::Terminal), "");
        let info = entry.published_info();
        self.note_input_fence(session_id, entry.custody.as_deref());
        self.inner
            .sessions
            .write()
            .await
            .insert(session_id.clone(), entry);
        let event = if installed.is_some() {
            protocol::event::SESSION_UPDATED
        } else {
            protocol::event::SESSION_CREATED
        };
        self.emit(event, &info);
        Ok(())
    }

    /// Brings a committed move to the end of its start: registers the session
    /// when the commit could not, drops the files and starts the agent. It does
    /// nothing that was done already.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn finish_commit(
        &self,
        session_id: &SessionId,
        move_id: &str,
    ) -> Result<(), ProtocolError> {
        self.install_under_locks(session_id, move_id).await?;
        self.after_commit(move_id, false).await;
        Ok(())
    }

    async fn install_under_locks(
        &self,
        session_id: &SessionId,
        move_id: &str,
    ) -> Result<(), ProtocolError> {
        let _guard = self.lock_lifecycle(session_id).await;
        let _persist = self.inner.persist_lock.lock().await;
        self.install_committed(session_id, move_id).await
    }

    /// Drops the files of a committed move and starts its session.
    async fn after_commit(&self, move_id: &str, starts_later: bool) {
        // A registry without a directory for move data staged nothing there.
        if let Ok(root) = self.move_root() {
            let (owned, limits) = (move_id.to_owned(), self.inner.config.move_limits);
            let removed = blocking(move || {
                if !root.join(&owned).exists() {
                    return Ok(());
                }
                let area = Staging::open(&root, limits)?.area(&owned)?;
                clear_move_directory(area.path()).map_err(ContentError::io("remove a staged move"))
            })
            .await;
            if let Err(error) = removed {
                tracing::warn!(
                    code = %error.code,
                    "the files of a committed move were not removed"
                );
            }
        }
        let taken_over = self
            .find_move(move_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|record| record.checkpoint_id.is_some());
        if starts_later && taken_over {
            return;
        }
        let registry = self.clone();
        let move_id = move_id.to_owned();
        tokio::spawn(async move { registry.start_moved_in(&move_id).await });
    }

    /// Starts the agent of a committed move, once.
    pub(super) async fn start_moved_in(&self, move_id: &str) {
        let started = async {
            let Some(record) = self.find_move(move_id).await? else {
                return Ok(());
            };
            let id = SessionId(record.session_id.clone());
            #[cfg(test)]
            self.hold_moved_start(&id).await;
            if !self.claim_start(&id, move_id).await? {
                return Ok(());
            }
            // A person's resume may have launched the agent before this start
            // was written down; it gets no second one.
            if self.has_live_runtime(&id).await {
                self.await_first_screen(&id).await;
                return Ok(());
            }
            match Box::pin(self.resume(&id)).await {
                // The resume watches the first screen and ends the start.
                Ok(_) => Ok(()),
                Err(error) if error.code == "session_starting" => Ok(()),
                Err(error) => {
                    tracing::warn!(
                        session_id = %id.0,
                        code = %error.code,
                        "a moved session did not start; recovery: resume it once the cause \
                         is removed"
                    );
                    let claimed = self.entry_custody(&id).await?.is_some_and(|custody| {
                        matches!(
                            custody.state,
                            CustodyState::Conflict | CustodyState::Superseded
                        )
                    });
                    let reason = if claimed {
                        protocol::MOVE_CLAIMED_ELSEWHERE.to_owned()
                    } else {
                        error.code
                    };
                    self.write_step(&id, move_id, MoveStep::StartFailed, Some(reason))
                        .await
                }
            }
        };
        let started: Result<(), ProtocolError> = started.await;
        if let Err(error) = started {
            tracing::warn!(move_id, error = %error, "the step of a moved session was not written");
        }
    }

    /// Whether this caller is the one that starts the committed move.
    async fn claim_start(&self, id: &SessionId, move_id: &str) -> Result<bool, ProtocolError> {
        let _guard = self.lock_lifecycle(id).await;
        let step = self.find_move(move_id).await?.map(|record| record.step);
        if step != Some(MoveStep::Committed) {
            return Ok(false);
        }
        self.write_step_locked(move_id, MoveStep::Starting, None)
            .await?;
        Ok(true)
    }

    async fn write_step(
        &self,
        id: &SessionId,
        move_id: &str,
        step: MoveStep,
        reason: Option<String>,
    ) -> Result<(), ProtocolError> {
        let _guard = self.lock_lifecycle(id).await;
        self.write_step_locked(move_id, step, reason).await
    }

    /// [`Self::write_step`] for a caller that holds the lifecycle lock.
    async fn write_step_locked(
        &self,
        move_id: &str,
        step: MoveStep,
        reason: Option<String>,
    ) -> Result<(), ProtocolError> {
        let Some(mut record) = self.find_move(move_id).await? else {
            return Ok(());
        };
        // The call that ran `post-create` may have written it already.
        if record.step == step && record.reason == reason {
            return Ok(());
        }
        record.step = step;
        record.reason = reason;
        record.updated_at = timestamp_now();
        self.commit_move_step(None, &record).await
    }

    /// Forgets the move records that are old or too many, and that no host
    /// will ask about. A record whose conversation is still put away stays.
    pub(crate) async fn prune_move_records(&self) {
        if self.inner.store.is_none() {
            return;
        }
        let limits = self.inner.config.move_limits;
        let held = self.moves_with_an_archive().await;
        let aged = move |updated_at: &str| {
            OffsetDateTime::parse(updated_at, &Rfc3339)
                .is_ok_and(|changed| OffsetDateTime::now_utc() - changed > limits.record_max_age)
        };
        let max = usize::try_from(limits.max_records).unwrap_or(usize::MAX);
        let _persist = self.inner.persist_lock.lock().await;
        match self
            .with_store(move |store| store.prune_moves(aged, max, &held))
            .await
        {
            Ok(StoreMutation::Synced(gone)) if gone.is_empty() => {}
            Ok(StoreMutation::Synced(gone)) => {
                tracing::info!(count = gone.len(), "settled move records were forgotten");
            }
            Ok(StoreMutation::CommittedDurabilityUncertain { error, .. }) => {
                tracing::warn!(%error, "forgetting move records may not be on disk yet");
            }
            Err(error) => {
                tracing::warn!(code = %error.code, "settled move records were not forgotten");
            }
        }
    }

    /// Revokes every incoming move that got no answer for the age limit of
    /// staged data, of `session_id` or of every session, and reverts its import.
    /// The outcome is durable before anything is reverted, so a later commit or
    /// resolve answers `revoked`. A source never gives up on its own.
    ///
    /// The caller holds no lock.
    pub(crate) async fn expire_incoming_moves(&self, session_id: Option<&SessionId>) {
        if self.inner.store.is_none() {
            return;
        }
        let records = match self.load_moves().await {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(code = %error.code, "move records cannot be read for expiry");
                return;
            }
        };
        let age = self.inner.config.move_limits.max_age;
        for record in records {
            if session_id.is_some_and(|id| id.0 != record.session_id) || !abandoned(&record, age) {
                continue;
            }
            if let Err(error) = self.expire_incoming(&record).await {
                tracing::warn!(
                    move_id = %record.move_id,
                    code = %error.code,
                    "an abandoned incoming move was not revoked"
                );
            }
        }
    }

    async fn expire_incoming(&self, record: &MoveRecord) -> Result<(), ProtocolError> {
        if !self.revoke_abandoned(record).await? {
            return Ok(());
        }
        tracing::info!(move_id = %record.move_id, "an abandoned incoming move was revoked");
        self.discard_incoming(&record.move_id).await
    }

    /// Writes `revoked` for `record` when it is still abandoned: a stage or a
    /// commit may have come in since the records were read.
    async fn revoke_abandoned(&self, record: &MoveRecord) -> Result<bool, ProtocolError> {
        let id = SessionId(record.session_id.clone());
        let _guard = self.lock_lifecycle(&id).await;
        let age = self.inner.config.move_limits.max_age;
        if !self
            .find_move(&record.move_id)
            .await?
            .is_some_and(|current| abandoned(&current, age))
        {
            return Ok(false);
        }
        let mut unseen = record.clone();
        unseen.step = MoveStep::Revoked;
        let _persist = self.inner.persist_lock.lock().await;
        let now = timestamp_now();
        self.with_store(move |store| store.resolve_move(&unseen, &now))
            .await?;
        Ok(true)
    }

    /// Reverts the import of a revoked move and removes what it staged. A move
    /// that did not end revoked is left alone.
    ///
    /// # Errors
    ///
    /// Returns the failure; the files stay, so a later call tries again.
    pub(crate) async fn discard_incoming(&self, move_id: &str) -> Result<(), ProtocolError> {
        // Nothing was ever staged under an id that cannot name a directory.
        if crate::checkpoint::validate_id(move_id, "move id").is_err() {
            return Ok(());
        }
        let registry = self.clone();
        let move_id = move_id.to_owned();
        tokio::spawn(async move {
            let root = registry.move_root()?;
            let (_cancel, _writer) = registry.claim_writer(&move_id).await;
            let Some(record) = registry.find_move(&move_id).await? else {
                return Ok(());
            };
            let id = SessionId(record.session_id.clone());
            let _guard = registry.lock_lifecycle(&id).await;
            let removed = registry.discard_locked(&record, &root).await;
            registry.forget_writer(&move_id);
            removed
        })
        .await
        .map_err(|_joined| refused("move_staging_failed", "the cleanup task failed"))?
    }

    /// [`Self::discard_incoming`] for a caller that holds the lifecycle lock.
    pub(super) async fn discard_locked(
        &self,
        record: &MoveRecord,
        root: &Path,
    ) -> Result<(), ProtocolError> {
        if record.role != MoveRole::Target || record.outcome != Some(MoveOutcome::Revoked) {
            return Ok(());
        }
        let context = self.move_context().await;
        let (root, move_id) = (root.to_path_buf(), record.move_id.clone());
        let limits = self.inner.config.move_limits;
        blocking(move || {
            if !root.join(&move_id).exists() {
                return Ok(());
            }
            // Opening the area refuses a directory that is not private.
            let area = Staging::open(&root, limits)?.area(&move_id)?;
            undo_journal(&context, area.path())?;
            area.remove()
        })
        .await
    }

    /// Reverts the imports earlier revoked moves of `session_id` left, which a
    /// new import would run into. The caller holds the lifecycle lock.
    pub(super) async fn clear_revoked_imports(
        &self,
        session_id: &SessionId,
        root: &Path,
    ) -> Result<(), ProtocolError> {
        for record in self.load_moves().await? {
            if record.session_id == session_id.0 {
                self.discard_locked(&record, root).await?;
            }
        }
        Ok(())
    }
}

/// Whether `record` is an incoming move without an answer that has not
/// changed for `age`.
fn abandoned(record: &MoveRecord, age: Duration) -> bool {
    record.role == MoveRole::Target
        && record.outcome.is_none()
        && OffsetDateTime::parse(&record.updated_at, &Rfc3339)
            .is_ok_and(|changed| OffsetDateTime::now_utc() - changed > age)
}

/// The agent a moved session launches with here.
struct TargetAgent {
    agent: ResolvedAgent,
    transfer: host::Transfer,
    config_home: PathBuf,
    /// What the profile grants here.
    rights: ProfileRights,
}

/// Runs blocking content work and gives it back in wire form.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ContentError> + Send + 'static,
) -> Result<T, ProtocolError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_joined| refused("move_staging_failed", "the import task failed"))?
        .map_err(|error| content(&error))
}

impl SessionRegistry {
    /// Whether the import of the incoming move `record` may still be reverted:
    /// it has no outcome, or was revoked and is not undone yet.
    pub(super) fn import_may_revert(&self, record: &MoveRecord) -> Result<bool, ProtocolError> {
        Ok(match record.outcome {
            None => true,
            Some(MoveOutcome::Committed) => false,
            Some(MoveOutcome::Revoked) => self
                .move_root()?
                .join(&record.move_id)
                .join(JOURNAL_FILE)
                .exists(),
        })
    }
}
