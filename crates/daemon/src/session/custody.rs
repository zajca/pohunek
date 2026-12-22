//! Custody of a session: which host owns it, and the persisted steps of a move.
//!
//! Every path that starts a session, gives it input, attaches to it, re-links it
//! or removes it asks [`refusal`] first. Custody is not a lifecycle state: a
//! lifecycle transaction is dropped when it finishes or rolls back, while
//! custody lasts until ownership changes again.
//!
//! Lock order: the session's lifecycle lock, then its input gate, then
//! `persist_lock`, then the sessions map.

// Rust guideline compliant 2026-06-26

use std::sync::Arc;

use protocol::{
    CustodyState, HandoverOutcome, HostRef, MoveStep, ProtocolError, RuntimeState, SessionCustody,
    SessionId, SessionInfo, SessionTakeBackParams, SessionTakeBackResult, SupersedeEffect,
};
use tracing::{info, warn};

use super::{
    is_terminal, runtime_error, session_not_found, timestamp_now, DesiredState, SessionEntry,
    SessionRegistry, TransactionKind, UnansweredStop,
};
use crate::store::{
    Custody, MoveOutcome, MoveRecord, MoveRequester, MoveRole, ResolveResult, SessionRecord, Store,
    StoreMutation,
};

/// Reason recorded on a move this daemon ended because it restarted.
const DAEMON_RESTARTED: &str = "daemon_restarted";

/// Longest session or move id accepted from a peer; both become file names.
const MAX_PEER_ID_BYTES: usize = 64;

/// What a caller is about to do with a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CustodyUse {
    /// Start a runtime: resume or recover.
    Launch,
    /// Type into the agent.
    Input,
    /// Open an attach stream.
    Attach,
    /// Change its place in the session tree, or remove the tree.
    Relink,
    /// `session.remove` of this one session.
    Remove,
}

/// The error that refuses `use_` under `custody`, or `None` when it may go on.
pub(super) fn refusal(custody: Option<&Custody>, use_: CustodyUse) -> Option<ProtocolError> {
    let custody = custody?;
    match custody.state {
        CustodyState::Owner => None,
        // A state this build does not know permits nothing, like a running move.
        CustodyState::Fenced | CustodyState::Releasing | CustodyState::Unknown => {
            Some(ProtocolError::session_moving())
        }
        CustodyState::Away | CustodyState::Superseded | CustodyState::Conflict => {
            // Removing a copy another host owns deletes local files only.
            if use_ == CustodyUse::Remove {
                None
            } else {
                Some(ProtocolError::session_moved(custody.peer.as_ref()))
            }
        }
    }
}

/// [`refusal`] as a result.
pub(super) fn admit(custody: Option<&Custody>, use_: CustodyUse) -> Result<(), ProtocolError> {
    refusal(custody, use_).map_or(Ok(()), Err)
}

/// Whether a copy under `custody` must have no running agent.
fn forbids_runtime(custody: Option<&Custody>) -> bool {
    custody.is_some_and(|custody| {
        matches!(
            custody.state,
            CustodyState::Releasing | CustodyState::Away | CustodyState::Superseded
        )
    })
}

/// The custody clients see for a record.
pub(super) fn view(custody: &Custody, moved: Option<&MoveRecord>) -> SessionCustody {
    SessionCustody {
        state: custody.state,
        epoch: custody.epoch,
        peer: custody.peer.clone(),
        move_step: moved.map(|record| record.step),
        reason: moved.and_then(|record| record.reason.clone()),
    }
}

/// Whether `session` still needs its worktree: it is live, or it is stopped
/// because a move of it is running.
pub(super) fn holds_worktree(session: &SessionInfo) -> bool {
    !session.state.is_terminal()
        || session.custody.as_ref().is_some_and(|custody| {
            matches!(
                custody.state,
                CustodyState::Fenced | CustodyState::Releasing
            )
        })
}

/// Whether the move still has to end.
fn is_running(record: &MoveRecord) -> bool {
    !matches!(
        record.step,
        MoveStep::Away
            | MoveStep::RolledBack
            | MoveStep::TakenBack
            | MoveStep::Running
            | MoveStep::NeedsAttention
            | MoveStep::StartFailed
            | MoveStep::Revoked
    )
}

/// A move a source is about to start.
#[derive(Debug, Clone)]
pub struct SourceMoveRequest {
    /// Id of the move, a ULID.
    pub move_id: String,
    /// The session to move.
    pub session_id: SessionId,
    /// The target.
    pub peer: HostRef,
    /// Who asked.
    pub requested_by: MoveRequester,
    /// Whether the owner still has to approve it.
    pub awaits_approval: bool,
}

/// What a source learned while reaching a step.
#[derive(Debug, Clone, Default)]
pub struct SourceProgress {
    /// Digest of the manifest the commit will name.
    pub manifest_digest: Option<String>,
    /// Set once the move stops the agent, so a rollback resumes it.
    pub restart_on_rollback: Option<bool>,
    /// Why the move stands at this step.
    pub reason: Option<String>,
}

/// What an ownership claim of another host did to this host's copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimEffect {
    /// The claim is older than, or agrees with, what this host knows.
    Unchanged,
    /// The other host holds a higher epoch: this copy was stopped.
    Superseded,
    /// Both claim one epoch: a person decides, nothing was stopped.
    Conflict,
}

fn move_error(message: impl Into<String>) -> ProtocolError {
    runtime_error("move_state_invalid", message.into())
}

/// Whether two references name the same host; the label is display only.
fn same_host(left: &HostRef, right: &HostRef) -> bool {
    left.host_id == right.host_id && left.overlay == right.overlay && left.peer_id == right.peer_id
}

/// Checks the ids a peer sends before they reach the store or a path, and
/// returns the epoch before the move.
fn checked_move_ids(
    session_id: &SessionId,
    move_id: &str,
    epoch_to: u64,
) -> Result<u64, ProtocolError> {
    let valid = |id: &str| {
        !id.is_empty()
            && id.len() <= MAX_PEER_ID_BYTES
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    };
    epoch_to
        .checked_sub(1)
        .filter(|_| valid(&session_id.0) && valid(move_id))
        .ok_or_else(|| ProtocolError::bad_request("a move id or epoch is malformed"))
}

fn not_durable_error(error: &str) -> ProtocolError {
    runtime_error(
        "session_store_failed",
        format!("the move step is visible but may not be on disk: {error}"),
    )
}

/// Whether custody is still what `record`'s current step left it. A claim of
/// another host or a take-back changes it, and the move may no longer write it.
fn custody_is_of(custody: Option<&Custody>, record: &MoveRecord) -> bool {
    let own = |custody: &Custody| custody.move_id.as_deref() == Some(&record.move_id);
    match record.step {
        MoveStep::Requested | MoveStep::Waiting => match custody {
            None => record.epoch_from == 0,
            Some(custody) => {
                custody.state == CustodyState::Owner && custody.epoch == record.epoch_from
            }
        },
        MoveStep::Fenced | MoveStep::Stopping | MoveStep::Captured | MoveStep::Staged => custody
            .is_some_and(|custody| {
                own(custody)
                    && custody.state == CustodyState::Fenced
                    && custody.epoch == record.epoch_from
            }),
        MoveStep::Releasing => custody.is_some_and(|custody| {
            own(custody)
                && custody.state == CustodyState::Releasing
                && custody.epoch == record.epoch_to
        }),
        _ => false,
    }
}

/// Whether a source may go from `from` to `to`.
fn follows(from: MoveStep, to: MoveStep) -> bool {
    matches!(
        (from, to),
        (MoveStep::Requested, MoveStep::Waiting)
            | (MoveStep::Waiting, MoveStep::Fenced)
            | (MoveStep::Fenced, MoveStep::Stopping)
            | (MoveStep::Stopping, MoveStep::Captured)
            | (MoveStep::Captured, MoveStep::Staged)
            | (MoveStep::Staged, MoveStep::Releasing)
    )
}

impl SessionRegistry {
    /// Refuses `use_` when the registered session `id` is not this host's to
    /// use that way. An unregistered id passes: the caller reports it.
    pub(super) async fn ensure_custody(
        &self,
        id: &SessionId,
        use_: CustodyUse,
    ) -> Result<(), ProtocolError> {
        let sessions = self.inner.sessions.read().await;
        match sessions
            .get(id)
            .and_then(|entry| refusal(entry.custody.as_deref(), use_))
        {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Installs `custody` on `entry`, with the view clients see and the fence
    /// that drops the input of attached terminals.
    pub(super) fn set_entry_custody(
        &self,
        entry: &mut SessionEntry,
        custody: Option<Custody>,
        moved: Option<&MoveRecord>,
    ) {
        entry.info.custody = custody
            .as_ref()
            .map(|custody| Box::new(view(custody, moved)));
        entry.custody = custody.map(Box::new);
        self.note_input_fence(&entry.info.id, entry.custody.as_deref());
    }

    /// Records whether attached terminals of `id` may type.
    pub(super) fn note_input_fence(&self, id: &SessionId, custody: Option<&Custody>) {
        let mut fenced = self
            .inner
            .input_fenced
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if refusal(custody, CustodyUse::Input).is_some() {
            fenced.insert(id.clone());
        } else {
            fenced.remove(id);
        }
    }

    /// Whether custody drops the input of attached terminals of `id`.
    pub(super) fn is_input_fenced(&self, id: &SessionId) -> bool {
        self.inner
            .input_fenced
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id)
    }

    /// The store a move is persisted in; a move needs one.
    fn move_store(&self) -> Result<Arc<Store>, ProtocolError> {
        self.store_for_write()?
            .ok_or_else(|| move_error("a move needs a durable metadata store"))
    }

    async fn with_store<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Store) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T, ProtocolError> {
        let store = self.move_store()?;
        self.inner
            .background
            .spawn_blocking("move_store", move || work(&store))
            .await
            .map_err(|_join_error| {
                runtime_error("session_store_failed", "move store task panicked")
            })?
            .map_err(|error| {
                runtime_error(
                    "session_store_failed",
                    format!("failed to access the move record: {error}"),
                )
            })
    }

    async fn load_move(&self, move_id: &str) -> Result<MoveRecord, ProtocolError> {
        let id = move_id.to_owned();
        self.with_store(move |store| store.load_move(&id))
            .await?
            .ok_or_else(|| move_error(format!("no move {move_id}")))
    }

    async fn load_moves(&self) -> Result<Vec<MoveRecord>, ProtocolError> {
        self.with_store(Store::load_moves).await
    }

    /// The move record custody names, when the store holds it.
    pub(super) async fn custody_move(&self, custody: Option<&Custody>) -> Option<MoveRecord> {
        let move_id = custody?.move_id.clone()?;
        match self.load_move(&move_id).await {
            Ok(record) => Some(record),
            Err(error) => {
                warn!(move_id, error = %error, "the move record of a session cannot be read");
                None
            }
        }
    }

    /// Persists `record`, and `custody` with it when it changes, then installs
    /// the custody on the registered entry and publishes the session.
    async fn commit_move_step(
        &self,
        custody: Option<Custody>,
        record: &MoveRecord,
    ) -> Result<(), ProtocolError> {
        let id = SessionId(record.session_id.clone());
        let persist = self.inner.persist_lock.lock().await;
        let mut written = self.write_move(custody.as_ref(), record).await?;
        if matches!(
            written,
            StoreMutation::CommittedDurabilityUncertain { value: true, .. }
        ) {
            // A second rewrite reaches the disk after a transient sync failure.
            written = self.write_move(custody.as_ref(), record).await?;
        }
        // Visible but maybe not on disk: the entry still takes the custody, and
        // the caller gets an error so it does not act on the step.
        let not_durable = match written {
            StoreMutation::Synced(true) => None,
            StoreMutation::CommittedDurabilityUncertain { value: true, error } => Some(error),
            StoreMutation::Synced(false) | StoreMutation::CommittedDurabilityUncertain { .. } => {
                return Err(move_error(format!(
                    "move {} is settled or its session has no record",
                    record.move_id
                )));
            }
        };
        let published = {
            let mut sessions = self.inner.sessions.write().await;
            sessions.get_mut(&id).map(|entry| {
                let custody = custody.or_else(|| entry.custody.as_deref().cloned());
                let moved = custody
                    .as_ref()
                    .is_some_and(|custody| custody.move_id.as_deref() == Some(&record.move_id))
                    .then_some(record);
                self.set_entry_custody(entry, custody, moved);
                entry.published_info()
            })
        };
        drop(persist);
        if let Some(info) = published {
            self.emit(protocol::event::SESSION_UPDATED, &info);
        }
        match not_durable {
            None => Ok(()),
            Some(error) => Err(not_durable_error(&error)),
        }
    }

    async fn write_move(
        &self,
        custody: Option<&Custody>,
        record: &MoveRecord,
    ) -> Result<StoreMutation<bool>, ProtocolError> {
        let record = record.clone();
        let custody = custody.cloned();
        self.with_store(move |store| match &custody {
            Some(custody) => store.record_custody(custody, &record),
            None => store.record_move(&record),
        })
        .await
    }

    /// The custody of the registered session `id`.
    async fn entry_custody(&self, id: &SessionId) -> Result<Option<Custody>, ProtocolError> {
        let sessions = self.inner.sessions.read().await;
        let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
        Ok(entry.custody.as_deref().cloned())
    }

    /// Starts the record of a move away from this host. Custody is unchanged
    /// until the move fences the session.
    ///
    /// # Errors
    ///
    /// Returns `session_not_found`, the custody refusal of a session this host
    /// does not own, `move_state_invalid` while another move of the session is
    /// running, or the store error.
    pub async fn begin_source_move(
        &self,
        request: SourceMoveRequest,
    ) -> Result<MoveRecord, ProtocolError> {
        self.ensure_not_external(&request.session_id).await?;
        let _guard = self.lock_lifecycle(&request.session_id).await;
        let custody = self.entry_custody(&request.session_id).await?;
        if let Some(error) = refusal(custody.as_ref(), CustodyUse::Relink) {
            return Err(error);
        }
        let session_id = request.session_id.0.clone();
        let running = self.load_moves().await?.into_iter().any(|record| {
            record.move_id == request.move_id
                || (record.session_id == session_id && is_running(&record))
        });
        if running {
            return Err(move_error(format!(
                "session {session_id} already has a move running"
            )));
        }
        let epoch_from = custody.map_or(0, |custody| custody.epoch);
        let now = timestamp_now();
        let record = MoveRecord {
            schema_version: crate::store::STORE_SCHEMA_VERSION,
            move_id: request.move_id,
            session_id,
            role: MoveRole::Source,
            epoch_from,
            epoch_to: epoch_from.saturating_add(1),
            peer: request.peer,
            step: if request.awaits_approval {
                MoveStep::Requested
            } else {
                MoveStep::Waiting
            },
            manifest_digest: None,
            reason: None,
            requested_by: request.requested_by,
            outcome: None,
            restart_on_rollback: false,
            notice_epoch: None,
            created_at: now.clone(),
            updated_at: now,
            peer_acknowledged: false,
        };
        self.commit_move_step(None, &record).await?;
        Ok(record)
    }

    /// Persists the next step of a source move. The step is durable before the
    /// action it names: the caller acts only after this returns.
    ///
    /// # Errors
    ///
    /// Returns `move_state_invalid` for a step that does not follow the current
    /// one, or the store error.
    pub async fn advance_source_move(
        &self,
        move_id: &str,
        step: MoveStep,
        progress: SourceProgress,
    ) -> Result<MoveRecord, ProtocolError> {
        let id = SessionId(self.load_move(move_id).await?.session_id);
        let _guard = self.lock_lifecycle(&id).await;
        let mut record = self.load_move(move_id).await?;
        if record.role != MoveRole::Source || !follows(record.step, step) {
            return Err(move_error(format!(
                "move {move_id} cannot go from {:?} to {step:?}",
                record.step
            )));
        }
        let custody = self.entry_custody(&id).await?;
        if !custody_is_of(custody.as_ref(), &record) {
            return Err(move_error(format!(
                "custody of session {} changed under move {move_id}",
                id.0
            )));
        }
        // An unconfirmed stop sends nothing: only an ended session is captured.
        if matches!(step, MoveStep::Captured | MoveStep::Releasing) && !self.has_ended(&id).await {
            return Err(move_error(format!(
                "the runtime of session {} is not proven ended",
                id.0
            )));
        }
        record.step = step;
        record.updated_at = timestamp_now();
        if progress.manifest_digest.is_some() {
            record.manifest_digest = progress.manifest_digest;
        }
        if let Some(restart) = progress.restart_on_rollback {
            record.restart_on_rollback = restart;
        }
        record.reason = progress.reason;
        let custody = match step {
            MoveStep::Requested | MoveStep::Waiting => None,
            MoveStep::Releasing => Some((CustodyState::Releasing, record.epoch_to)),
            _ => Some((CustodyState::Fenced, record.epoch_from)),
        }
        .map(|(state, epoch)| Custody {
            epoch,
            state,
            move_id: Some(record.move_id.clone()),
            peer: Some(record.peer.clone()),
            since: record.updated_at.clone(),
        });
        // Waits for an input write in flight, so none lands after the fence.
        let _input = match step {
            MoveStep::Fenced => Some(self.input_gate(&id).await?.lock_owned().await),
            _ => None,
        };
        self.commit_move_step(custody, &record).await?;
        Ok(record)
    }

    /// Ends a source move that sent no commit: this host owns the session with
    /// the epoch it had, and an agent the move stopped is resumed.
    ///
    /// # Errors
    ///
    /// Returns `move_state_invalid` once a commit may have been sent, or the
    /// store error.
    pub async fn rollback_source_move(
        &self,
        move_id: &str,
        reason: &str,
    ) -> Result<(), ProtocolError> {
        self.end_unsent_move(move_id, reason).await?;
        self.finish_rollback(move_id).await
    }

    /// The write of [`Self::rollback_source_move`], under the lifecycle lock.
    async fn end_unsent_move(&self, move_id: &str, reason: &str) -> Result<(), ProtocolError> {
        let id = SessionId(self.load_move(move_id).await?.session_id);
        let _guard = self.lock_lifecycle(&id).await;
        let record = self.load_move(move_id).await?;
        if record.role != MoveRole::Source
            || record.step == MoveStep::Releasing
            || !is_running(&record)
        {
            return Err(move_error(format!(
                "move {move_id} cannot be rolled back from {:?}",
                record.step
            )));
        }
        self.commit_rollback(record, reason).await
    }

    /// Writes custody `owner` and the step `rolled_back`. Holds no lock of its
    /// own: the caller holds the lifecycle lock.
    async fn commit_rollback(
        &self,
        mut record: MoveRecord,
        reason: &str,
    ) -> Result<(), ProtocolError> {
        let id = SessionId(record.session_id.clone());
        let current = self.entry_custody(&id).await?;
        let ours = custody_is_of(current.as_ref(), &record);
        let fenced = ours && !matches!(record.step, MoveStep::Requested | MoveStep::Waiting);
        if !ours {
            // Another host or a person decided meanwhile: the move ends and
            // leaves custody and the agent alone.
            record.restart_on_rollback = false;
        }
        record.step = MoveStep::RolledBack;
        record.outcome = Some(MoveOutcome::Revoked);
        record.reason = Some(reason.to_owned());
        record.updated_at = timestamp_now();
        let custody = fenced.then(|| Custody {
            epoch: record.epoch_from,
            state: CustodyState::Owner,
            move_id: Some(record.move_id.clone()),
            peer: Some(record.peer.clone()),
            since: record.updated_at.clone(),
        });
        self.commit_move_step(custody, &record).await
    }

    /// Resumes the agent a rolled-back move stopped, at most once: the flag is
    /// cleared before the launch, so a restart in between leaves the session for
    /// a person to resume instead of launching it twice.
    async fn finish_rollback(&self, move_id: &str) -> Result<(), ProtocolError> {
        let mut record = self.load_move(move_id).await?;
        if !record.restart_on_rollback || record.step != MoveStep::RolledBack {
            return Ok(());
        }
        record.restart_on_rollback = false;
        record.updated_at = timestamp_now();
        self.commit_move_step(None, &record).await?;
        let id = SessionId(record.session_id);
        if self.has_no_runtime(&id).await {
            self.resume(&id).await?;
        }
        Ok(())
    }

    /// Whether the end of the session's runtime is proven.
    async fn has_ended(&self, id: &SessionId) -> bool {
        let sessions = self.inner.sessions.read().await;
        sessions
            .get(id)
            .is_some_and(|entry| is_terminal(entry.info.state))
    }

    /// Whether the session's runtime has ended or was lost.
    async fn has_no_runtime(&self, id: &SessionId) -> bool {
        let sessions = self.inner.sessions.read().await;
        sessions.get(id).is_some_and(|entry| {
            is_terminal(entry.info.state)
                || entry
                    .info
                    .runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.state == RuntimeState::Lost)
        })
    }

    /// Records the target's answer to a commit: `committed` hands the session
    /// over, `revoked` returns it to this host.
    ///
    /// # Errors
    ///
    /// Returns `move_state_invalid` unless the move is releasing, or the store
    /// error.
    pub async fn resolve_source_move(
        &self,
        move_id: &str,
        outcome: MoveOutcome,
    ) -> Result<(), ProtocolError> {
        let id = SessionId(self.load_move(move_id).await?.session_id);
        {
            let _guard = self.lock_lifecycle(&id).await;
            let mut record = self.load_move(move_id).await?;
            if record.role != MoveRole::Source || record.step != MoveStep::Releasing {
                return Err(move_error(format!("move {move_id} is not releasing")));
            }
            let ours = custody_is_of(self.entry_custody(&id).await?.as_ref(), &record);
            if outcome == MoveOutcome::Revoked {
                self.commit_rollback(record, "revoked_by_target").await?;
            } else {
                record.step = MoveStep::Away;
                record.outcome = Some(outcome);
                record.reason = None;
                record.updated_at = timestamp_now();
                let custody = ours.then(|| Custody {
                    epoch: record.epoch_to,
                    state: CustodyState::Away,
                    move_id: Some(record.move_id.clone()),
                    peer: Some(record.peer.clone()),
                    since: record.updated_at.clone(),
                });
                self.commit_move_step(custody, &record).await?;
            }
        }
        self.finish_rollback(move_id).await
    }

    /// `session.take_back`: a person returns ownership to this host when the
    /// other host cannot answer. The other copy is told once it is reachable.
    ///
    /// # Errors
    ///
    /// Returns `session_take_back_refused` without confirmation, for a session
    /// that was not moved and for a move that can still be cancelled;
    /// `session_not_found`; or the store error.
    pub async fn take_back(
        &self,
        params: &SessionTakeBackParams,
    ) -> Result<SessionTakeBackResult, ProtocolError> {
        if !params.confirm {
            return Err(ProtocolError::session_take_back_refused("unconfirmed"));
        }
        let id = &params.session_id;
        self.ensure_not_external(id).await?;
        let _guard = self.lock_lifecycle(id).await;
        let Some(custody) = self.entry_custody(id).await? else {
            return Err(ProtocolError::session_take_back_refused("not_moved"));
        };
        match custody.state {
            CustodyState::Releasing
            | CustodyState::Away
            | CustodyState::Superseded
            | CustodyState::Conflict => {}
            CustodyState::Fenced => {
                return Err(ProtocolError::session_take_back_refused("move_running"));
            }
            _ => return Err(ProtocolError::session_take_back_refused("not_moved")),
        }
        let session_id = id.0.clone();
        let owned = self
            .with_store(move |store| store.highest_owned_epoch(&session_id))
            .await?;
        let epoch = custody.epoch.max(owned).saturating_add(1);
        let (Some(move_id), Some(peer)) = (custody.move_id.clone(), custody.peer.clone()) else {
            return Err(move_error(format!(
                "session {} names no move and no other host",
                id.0
            )));
        };
        let now = timestamp_now();
        let stored = {
            let move_id = move_id.clone();
            self.with_store(move |store| store.load_move(&move_id))
                .await?
        };
        let mut record = stored.unwrap_or_else(|| MoveRecord {
            schema_version: crate::store::STORE_SCHEMA_VERSION,
            move_id: move_id.clone(),
            session_id: id.0.clone(),
            role: MoveRole::Source,
            epoch_from: custody.epoch,
            epoch_to: custody.epoch,
            peer: peer.clone(),
            step: MoveStep::TakenBack,
            manifest_digest: None,
            reason: None,
            requested_by: MoveRequester::Owner,
            outcome: None,
            restart_on_rollback: false,
            notice_epoch: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            peer_acknowledged: false,
        });
        record.step = MoveStep::TakenBack;
        record.peer = peer.clone();
        record.notice_epoch = Some(epoch);
        record.peer_acknowledged = false;
        record.restart_on_rollback = false;
        record.updated_at.clone_from(&now);
        let custody = Custody {
            epoch,
            state: CustodyState::Owner,
            move_id: Some(move_id),
            peer: Some(peer),
            since: now,
        };
        self.commit_move_step(Some(custody), &record).await?;
        info!(
            session_id = %id.0,
            session.epoch = epoch,
            "session taken back; the other host is told when it is reachable"
        );
        Ok(SessionTakeBackResult {
            session: self.inspect(id).await?,
        })
    }

    /// Applies another host's claim that `owner` owns the session at `epoch`.
    ///
    /// # Errors
    ///
    /// Returns `session_not_found`, the store error, or the error of stopping a
    /// superseded copy (custody is already persisted then).
    pub async fn apply_owner_claim(
        &self,
        id: &SessionId,
        epoch: u64,
        owner: HostRef,
    ) -> Result<ClaimEffect, ProtocolError> {
        let _guard = self.lock_lifecycle(id).await;
        self.apply_owner_claim_locked(id, epoch, owner).await
    }

    /// [`Self::apply_owner_claim`] for a caller that holds the lifecycle lock.
    async fn apply_owner_claim_locked(
        &self,
        id: &SessionId,
        epoch: u64,
        owner: HostRef,
    ) -> Result<ClaimEffect, ProtocolError> {
        let custody = self.entry_custody(id).await?;
        let local_epoch = custody.as_ref().map_or(0, |custody| custody.epoch);
        // The host this record names as the owner; `None` is this host.
        let local_owner = custody
            .as_ref()
            .filter(|custody| !matches!(custody.state, CustodyState::Owner | CustodyState::Fenced))
            .and_then(|custody| custody.peer.as_ref());
        let agrees = local_owner.is_some_and(|peer| peer.host_id == owner.host_id);
        // A claim this copy already follows is applied again: the earlier one
        // may not have reached the disk or stopped the runtime.
        let followed = custody
            .as_ref()
            .filter(|_| epoch == local_epoch && agrees)
            .map(|custody| custody.state);
        let (state, effect) = match followed {
            Some(CustodyState::Superseded) => (CustodyState::Superseded, ClaimEffect::Superseded),
            Some(CustodyState::Conflict) => (CustodyState::Conflict, ClaimEffect::Conflict),
            _ if epoch < local_epoch || (epoch == local_epoch && agrees) => {
                return Ok(ClaimEffect::Unchanged);
            }
            _ if epoch > local_epoch => (CustodyState::Superseded, ClaimEffect::Superseded),
            _ => (CustodyState::Conflict, ClaimEffect::Conflict),
        };
        let now = timestamp_now();
        let custody = Custody {
            epoch,
            state,
            move_id: custody.and_then(|custody| custody.move_id),
            peer: Some(owner),
            since: now,
        };
        let durable = self.commit_custody(id, custody).await;
        // The copy is stopped even when the record may not be on disk.
        if effect == ClaimEffect::Superseded {
            self.stop_forbidden_runtime(id).await?;
        }
        durable.map(|()| effect)
    }

    /// The durable answer of the move `move_id` for its source `source`,
    /// revoking a move this host has not committed, also one it has never
    /// heard of. `None` when the answer could not be made durable.
    ///
    /// # Errors
    ///
    /// Returns `bad_request` for a malformed id or epoch,
    /// `move_peer_not_allowed` when the move is not one `source` sent here, or
    /// the store error.
    pub async fn resolve_incoming_move(
        &self,
        session_id: &SessionId,
        move_id: &str,
        epoch_to: u64,
        source: HostRef,
    ) -> Result<Option<HandoverOutcome>, ProtocolError> {
        let epoch_from = checked_move_ids(session_id, move_id, epoch_to)?;
        let _guard = self.lock_lifecycle(session_id).await;
        self.resolve_incoming_locked(session_id, move_id, epoch_from, epoch_to, source)
            .await
    }

    /// [`Self::resolve_incoming_move`] for a caller that holds the lifecycle
    /// lock.
    async fn resolve_incoming_locked(
        &self,
        session_id: &SessionId,
        move_id: &str,
        epoch_from: u64,
        epoch_to: u64,
        source: HostRef,
    ) -> Result<Option<HandoverOutcome>, ProtocolError> {
        if let Some(known) = self.find_move(move_id).await? {
            if known.role != MoveRole::Target
                || known.session_id != session_id.0
                || !same_host(&known.peer, &source)
            {
                return Err(ProtocolError::move_peer_not_allowed("not_the_move_source"));
            }
        }
        let now = timestamp_now();
        let unseen = MoveRecord {
            schema_version: crate::store::STORE_SCHEMA_VERSION,
            move_id: move_id.to_owned(),
            session_id: session_id.0.clone(),
            role: MoveRole::Target,
            epoch_from,
            epoch_to,
            peer: source,
            step: MoveStep::Revoked,
            manifest_digest: None,
            reason: None,
            requested_by: MoveRequester::Owner,
            outcome: None,
            restart_on_rollback: false,
            notice_epoch: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            peer_acknowledged: false,
        };
        let resolved = {
            let _persist = self.inner.persist_lock.lock().await;
            self.with_store(move |store| store.resolve_move(&unseen, &now))
                .await?
        };
        Ok(match resolved {
            ResolveResult::Settled(MoveOutcome::Committed) => Some(HandoverOutcome::Committed),
            ResolveResult::Settled(MoveOutcome::Revoked) => Some(HandoverOutcome::Revoked),
            ResolveResult::NotSettled => None,
        })
    }

    /// Applies the take-back notice of `source` to this host's copy.
    ///
    /// Only a host that is the other end of a recorded move of the session may
    /// send it. A move of the caller that this host has not committed is
    /// revoked first, so it cannot commit after the notice.
    ///
    /// # Errors
    ///
    /// Returns `bad_request`, `move_peer_not_allowed`, the store error,
    /// `session_store_failed` while the outcome is not surely on disk, or the
    /// error of stopping the superseded copy.
    pub async fn supersede_from_peer(
        &self,
        session_id: &SessionId,
        move_id: &str,
        epoch: u64,
        source: HostRef,
    ) -> Result<SupersedeEffect, ProtocolError> {
        let epoch_from = checked_move_ids(session_id, move_id, epoch)?;
        // One lock over the check, the revocation and the claim: a commit of
        // the move cannot land between them.
        let _guard = self.lock_lifecycle(session_id).await;
        let moves = self.load_moves().await?;
        let recorded = moves
            .iter()
            .any(|record| record.session_id == session_id.0 && same_host(&record.peer, &source));
        if !recorded {
            return if self.entry_custody(session_id).await.is_ok() {
                Err(ProtocolError::move_peer_not_allowed(
                    "no_move_with_this_host",
                ))
            } else {
                Ok(SupersedeEffect::Unchanged)
            };
        }
        // Also a move already settled is resolved, which makes its answer
        // durable.
        let sent_from_here = moves
            .iter()
            .any(|record| record.move_id == move_id && record.role == MoveRole::Source);
        if !sent_from_here
            && self
                .resolve_incoming_locked(session_id, move_id, epoch_from, epoch, source.clone())
                .await?
                .is_none()
        {
            return Err(not_durable_error("the move is not revoked yet"));
        }
        if self.entry_custody(session_id).await.is_err() {
            return Ok(SupersedeEffect::Unchanged);
        }
        Ok(
            match self
                .apply_owner_claim_locked(session_id, epoch, source)
                .await?
            {
                ClaimEffect::Unchanged => SupersedeEffect::Unchanged,
                ClaimEffect::Superseded => SupersedeEffect::Superseded,
                ClaimEffect::Conflict => SupersedeEffect::Conflict,
            },
        )
    }

    async fn find_move(&self, move_id: &str) -> Result<Option<MoveRecord>, ProtocolError> {
        let move_id = move_id.to_owned();
        self.with_store(move |store| store.load_move(&move_id))
            .await
    }

    /// Persists a custody change that no move step goes with.
    async fn commit_custody(&self, id: &SessionId, custody: Custody) -> Result<(), ProtocolError> {
        let persist = self.inner.persist_lock.lock().await;
        let mut written = self.write_custody(id, &custody).await?;
        if matches!(written, StoreMutation::CommittedDurabilityUncertain { .. }) {
            // A second rewrite reaches the disk after a transient sync failure.
            written = self.write_custody(id, &custody).await?;
        }
        let not_durable = match written {
            StoreMutation::CommittedDurabilityUncertain { error, .. } => Some(error),
            StoreMutation::Synced(_) => None,
        };
        let published = {
            let mut sessions = self.inner.sessions.write().await;
            sessions.get_mut(id).map(|entry| {
                self.set_entry_custody(entry, Some(custody), None);
                entry.published_info()
            })
        };
        drop(persist);
        if let Some(info) = published {
            self.emit(protocol::event::SESSION_UPDATED, &info);
        }
        match not_durable {
            None => Ok(()),
            Some(error) => Err(not_durable_error(&error)),
        }
    }

    async fn write_custody(
        &self,
        id: &SessionId,
        custody: &Custody,
    ) -> Result<StoreMutation<bool>, ProtocolError> {
        let session_id = id.0.clone();
        let custody = custody.clone();
        self.with_store(move |store| store.replace_custody(&session_id, &custody))
            .await
    }

    /// Stops the runtime of a copy whose custody forbids one. The caller holds
    /// the lifecycle lock.
    pub(super) async fn stop_forbidden_runtime(&self, id: &SessionId) -> Result<(), ProtocolError> {
        let live = {
            let sessions = self.inner.sessions.read().await;
            sessions.get(id).is_some_and(|entry| {
                forbids_runtime(entry.custody.as_deref()) && !is_terminal(entry.info.state)
            })
        };
        if !live {
            return Ok(());
        }
        self.stop_for_move(id).await
    }

    async fn stop_for_move(&self, id: &SessionId) -> Result<(), ProtocolError> {
        if self.stop_unavailable_runtime(id).await?.is_some() {
            return Ok(());
        }
        self.stop_with_intent(
            id,
            DesiredState::Stopped,
            TransactionKind::Stop,
            UnansweredStop::Escalate,
            None,
        )
        .await
        .map(drop)
    }

    /// Ends the moves the previous daemon left, as their persisted steps say.
    /// Runs after reconciliation, before the daemon serves requests.
    pub(super) async fn settle_moves_at_startup(&self) {
        if self.inner.store.is_none() {
            return;
        }
        let records = match self.load_moves().await {
            Ok(records) => records,
            Err(error) => {
                warn!(error = %error, "move records cannot be read; fenced sessions stay fenced");
                return;
            }
        };
        for record in &records {
            self.refresh_custody_view(record).await;
        }
        for record in records {
            let move_id = record.move_id.clone();
            if let Err(error) = self.settle_move(record).await {
                warn!(
                    move_id,
                    error = %error,
                    "a move could not be ended at startup; recovery: take the session back or \
                     resume it once the cause is removed"
                );
            }
        }
    }

    /// Shows the step and reason of `record` on the session whose custody
    /// names it.
    async fn refresh_custody_view(&self, record: &MoveRecord) {
        let mut sessions = self.inner.sessions.write().await;
        let Some(entry) = sessions.get_mut(&SessionId(record.session_id.clone())) else {
            return;
        };
        if let Some(custody) = entry
            .custody
            .as_ref()
            .filter(|custody| custody.move_id.as_deref() == Some(&record.move_id))
        {
            entry.info.custody = Some(Box::new(view(custody, Some(record))));
        }
    }

    async fn settle_move(&self, record: MoveRecord) -> Result<(), ProtocolError> {
        let id = SessionId(record.session_id.clone());
        match (record.role, record.step) {
            (MoveRole::Source, MoveStep::Fenced | MoveStep::Captured | MoveStep::Staged) => {
                self.rollback_source_move(&record.move_id, DAEMON_RESTARTED)
                    .await
            }
            (MoveRole::Source, MoveStep::Stopping) => {
                {
                    let _guard = self.lock_lifecycle(&id).await;
                    if !self.has_no_runtime(&id).await {
                        if let Err(error) = self.stop_for_move(&id).await {
                            // Nothing was sent, so ownership returns here and
                            // the runtime follows the lost-runtime rules.
                            warn!(
                                session_id = %id.0,
                                error = %error,
                                "the stop of a moving session is unconfirmed; the move ends \
                                 without resuming it"
                            );
                            let mut unconfirmed = record.clone();
                            unconfirmed.restart_on_rollback = false;
                            self.commit_move_step(None, &unconfirmed).await?;
                        }
                    }
                }
                self.rollback_source_move(&record.move_id, DAEMON_RESTARTED)
                    .await
            }
            (MoveRole::Source, MoveStep::RolledBack) => self.finish_rollback(&record.move_id).await,
            (MoveRole::Target, MoveStep::Committed) => {
                let mut starting = record;
                starting.step = MoveStep::Starting;
                starting.updated_at = timestamp_now();
                self.commit_move_step(None, &starting).await?;
                self.resume(&id).await.map(drop)
            }
            (MoveRole::Target, MoveStep::Starting) => {
                let mut lost = record;
                lost.step = MoveStep::StartFailed;
                lost.reason = Some(DAEMON_RESTARTED.to_owned());
                lost.updated_at = timestamp_now();
                self.commit_move_step(None, &lost).await
            }
            _ => Ok(()),
        }
    }

    /// The custody of the session a durable record describes, as the view of an
    /// entry rebuilt from it.
    pub(super) async fn record_custody_view(
        &self,
        record: &SessionRecord,
    ) -> Option<Box<SessionCustody>> {
        let custody = record.custody.as_deref()?;
        let moved = self.custody_move(Some(custody)).await;
        Some(Box::new(view(custody, moved.as_ref())))
    }
}
