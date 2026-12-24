//! The source of a move: what its target still has to be asked, and which
//! moves a driver of this daemon carries out.

// Rust guideline compliant 2026-06-26

use pohunek_service_config::MoveLimits;
use protocol::{
    AgentActivity, CustodyState, ErrorClass, HostRef, MoveStep, ProtocolError, SessionId,
    SessionState,
};
use std::sync::atomic::Ordering;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::custody::{custody_is_of, is_pending};
use super::move_archive::awaits_archive;
use super::{timestamp_now, SessionRegistry};
use crate::store::{BackgroundPolicy, Custody, MoveOutcome, MoveRecord, MoveRequester, MoveRole};

/// What the agent of a session that asked to move is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnState {
    /// Not running, or not registered.
    Gone,
    Busy,
    Idle,
}

/// What a source move still needs from its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owed {
    /// Who owns the session: a commit may have been sent, and custody waits.
    Outcome,
    /// That the move given up after content was sent is revoked there.
    Revocation,
    /// That the target learns this host recorded its commit.
    Receipt,
}

/// A source move whose target has something to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsettledMove {
    /// The move.
    pub move_id: String,
    /// The session it moves.
    pub session_id: String,
    /// The target.
    pub peer: HostRef,
    /// Ownership epoch the commit would establish.
    pub epoch_to: u64,
    /// What the target is asked for.
    pub owed: Owed,
}

/// Why a withdrawn move ended.
pub(crate) const MOVE_CANCELLED: &str = "cancelled";

/// Whether the target still has to learn that this host knows of the commit.
fn owes_receipt(record: &MoveRecord) -> bool {
    record.outcome == Some(MoveOutcome::Committed)
        && !record.peer_acknowledged
        && record.notice_epoch.is_none()
}

/// Whether custody lets this host run its copy: none recorded, or its own.
pub(super) fn owns(custody: Option<&Custody>) -> bool {
    custody.is_none_or(|custody| custody.state == CustodyState::Owner)
}

/// Whether custody says this host gave its copy up to another.
pub(super) fn gave_up(custody: Option<&Custody>) -> bool {
    custody.is_some_and(|custody| {
        matches!(custody.state, CustodyState::Away | CustodyState::Superseded)
    })
}

impl SessionRegistry {
    /// A value that changes with every turn the agent of `id` starts.
    pub(crate) fn turn_marker(&self, id: &SessionId) -> Option<u64> {
        self.turn_events()
            .existing_progress(id)
            .and_then(|progress| progress.turn_started_nanos())
    }

    /// The source moves to ask their targets about.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub async fn unsettled_source_moves(&self) -> Result<Vec<UnsettledMove>, ProtocolError> {
        if self.inner.store.is_none() {
            return Ok(Vec::new());
        }
        Ok(self
            .load_moves()
            .await?
            .into_iter()
            .filter(|record| record.role == MoveRole::Source)
            .filter_map(|record| {
                if self.is_move_driven(&record.move_id) {
                    return None;
                }
                let owed = match record.step {
                    MoveStep::Releasing => Owed::Outcome,
                    MoveStep::RolledBack if record.sent.is_some() && !record.peer_acknowledged => {
                        Owed::Revocation
                    }
                    MoveStep::Away if owes_receipt(&record) => Owed::Receipt,
                    _ => return None,
                };
                Some(UnsettledMove {
                    move_id: record.move_id,
                    session_id: record.session_id,
                    peer: record.peer,
                    epoch_to: record.epoch_to,
                    owed,
                })
            })
            .collect())
    }

    /// Records, on either end of the committed move `move_id`, that the other
    /// end knows of the commit. A record that carries a notice keeps it: its
    /// delivery is what is acknowledged then.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub async fn record_receipt(&self, move_id: &str) -> Result<(), ProtocolError> {
        let Some(record) = self.find_move(move_id).await? else {
            return Ok(());
        };
        let _guard = self
            .lock_lifecycle(&SessionId(record.session_id.clone()))
            .await;
        let Some(mut record) = self.find_move(move_id).await? else {
            return Ok(());
        };
        if record.peer_acknowledged || record.notice_epoch.is_some() {
            return Ok(());
        }
        record.peer_acknowledged = true;
        self.commit_move_step(None, &record).await
    }

    /// Why `id`, which this host has no record of, is not here: it moved
    /// away, by the latest move that says so. `None` when no move does.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn departed_to(
        &self,
        id: &SessionId,
    ) -> Result<Option<ProtocolError>, ProtocolError> {
        if self.inner.store.is_none() || self.inner.sessions.read().await.contains_key(id) {
            return Ok(None);
        }
        // A later move that brought the session back outdates the departure.
        let latest = self
            .load_moves()
            .await?
            .into_iter()
            .filter(|record| record.session_id == id.0)
            .max_by_key(|record| record.epoch_to)
            .filter(|record| record.role == MoveRole::Source && record.step == MoveStep::Away);
        Ok(latest.map(|record| {
            if record.forgotten {
                ProtocolError::session_departed()
            } else {
                ProtocolError::session_moved(Some(&record.peer))
            }
        }))
    }

    /// Whether the retention sweep may remove the session `id`: one that moved
    /// away only once its move is settled and the conversation put away here
    /// has expired.
    pub(crate) async fn may_be_swept(&self, id: &SessionId) -> bool {
        let custody = self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .and_then(|entry| entry.custody.as_deref().cloned());
        let Some(custody) = custody.filter(|custody| custody.state == CustodyState::Away) else {
            return true;
        };
        // What cannot be read is not proven settled.
        let Some(move_id) = custody.move_id.as_deref() else {
            return false;
        };
        let Ok(Some(record)) = self.find_move(move_id).await else {
            return false;
        };
        record.peer_acknowledged
            && !awaits_archive(Some(&custody), &record)
            && !self.moves_with_an_archive().await.contains(move_id)
    }

    /// The move of `id` that was asked for and has not started.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn pending_move(
        &self,
        id: &SessionId,
    ) -> Result<Option<MoveRecord>, ProtocolError> {
        if self.inner.store.is_none() {
            return Ok(None);
        }
        Ok(self
            .load_moves()
            .await?
            .into_iter()
            .find(|record| record.session_id == id.0 && is_pending(record)))
    }

    /// Every move a session asked for that has not started.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn pending_requests(&self) -> Result<Vec<MoveRecord>, ProtocolError> {
        if self.inner.store.is_none() {
            return Ok(Vec::new());
        }
        Ok(self
            .load_moves()
            .await?
            .into_iter()
            .filter(|record| is_pending(record) && record.requested_by == MoveRequester::Session)
            .collect())
    }

    /// Source moves that stopped half way while this daemon ran: nothing was
    /// committed and no driver carries them, so their rollback did not get to
    /// the disk.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn stranded_moves(&self) -> Result<Vec<String>, ProtocolError> {
        if self.inner.store.is_none() {
            return Ok(Vec::new());
        }
        Ok(self
            .load_moves()
            .await?
            .into_iter()
            .filter(|record| {
                record.role == MoveRole::Source
                    && record.outcome.is_none()
                    && matches!(
                        record.step,
                        MoveStep::Fenced
                            | MoveStep::Stopping
                            | MoveStep::Captured
                            | MoveStep::Staged
                    )
                    && !self.is_move_driven(&record.move_id)
            })
            .map(|record| record.move_id)
            .collect())
    }

    /// The record of the move `move_id`.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn move_record(
        &self,
        move_id: &str,
    ) -> Result<Option<MoveRecord>, ProtocolError> {
        self.find_move(move_id).await
    }

    /// Withdraws the pending move of `id`.
    ///
    /// # Errors
    ///
    /// Returns `move_not_cancellable` when no move waits, also one that has
    /// started, or the store error.
    pub(crate) async fn cancel_move(&self, id: &SessionId) -> Result<String, ProtocolError> {
        let not_cancellable = || {
            ProtocolError::new(
                ErrorClass::Daemon,
                "move_not_cancellable",
                "no move of the session is waiting to start",
                Some("see it with `pohunek session inspect`".to_owned()),
            )
        };
        let record = self.pending_move(id).await?.ok_or_else(not_cancellable)?;
        self.rollback_source_move(&record.move_id, MOVE_CANCELLED)
            .await
            .map_err(|_started| not_cancellable())?;
        self.clear_move_notice(id);
        Ok(record.move_id)
    }

    /// The running sessions this host owns whose agent is idle.
    pub(crate) async fn idle_sessions(&self) -> Vec<SessionId> {
        self.inner
            .sessions
            .read()
            .await
            .iter()
            .filter(|(_, entry)| {
                owns(entry.custody.as_deref())
                    && entry.info.state == SessionState::Running
                    && entry.info.activity == Some(AgentActivity::Idle)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(crate) async fn turn_state(&self, id: &SessionId) -> TurnState {
        let sessions = self.inner.sessions.read().await;
        match sessions.get(id) {
            Some(entry) if entry.info.state == SessionState::Running => {
                if entry.info.activity == Some(AgentActivity::Idle) {
                    TurnState::Idle
                } else {
                    TurnState::Busy
                }
            }
            _ => TurnState::Gone,
        }
    }

    /// When a move requested now lapses.
    pub(crate) fn request_deadline(&self) -> String {
        let deadline = OffsetDateTime::now_utc() + self.inner.config.move_limits.request_max_age;
        deadline
            .format(&Rfc3339)
            .unwrap_or_else(|_unformatted| timestamp_now())
    }

    /// Gives the registry the place its move notices go.
    pub fn bind_move_notice_sink(&self, sink: crate::notifications::MoveNoticeSink) {
        let _ = self.inner.move_notice_sink.set(sink);
    }

    pub(crate) fn notify_move_request(&self, id: &SessionId, target: &str, ends: &[String]) {
        if let Some(sink) = self.inner.move_notice_sink.get() {
            sink.requested(id, target, ends);
        }
    }

    pub(crate) fn clear_move_notice(&self, id: &SessionId) {
        if let Some(sink) = self.inner.move_notice_sink.get() {
            sink.cleared(id);
        }
    }

    pub(crate) fn notify_move_failed(&self, id: &SessionId, target: &str, reason: &str) {
        if let Some(sink) = self.inner.move_notice_sink.get() {
            sink.failed(id, target, reason);
        }
    }

    /// Removes what a move the settlement ended had staged here.
    pub async fn discard_settled_move(&self, move_id: &str) {
        self.discard_outgoing(move_id).await;
    }

    /// Records that the target knows how the move `move_id` ended.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub async fn acknowledge_move(&self, move_id: &str) -> Result<(), ProtocolError> {
        let Some(record) = self.find_move(move_id).await? else {
            return Ok(());
        };
        let _guard = self
            .lock_lifecycle(&SessionId(record.session_id.clone()))
            .await;
        let Some(mut record) = self.find_move(move_id).await? else {
            return Ok(());
        };
        record.peer_acknowledged = true;
        record.updated_at = timestamp_now();
        self.commit_move_step(None, &record).await
    }

    /// The size, age and time limits of session moves.
    #[must_use]
    pub fn move_limits(&self) -> MoveLimits {
        self.inner.config.move_limits
    }

    /// Resolves once a move record was written since the last call.
    pub async fn move_written(&self) {
        self.inner.move_written.notified().await;
    }

    /// Stops the agent of the move `move_id`, which stands at `stopping` and
    /// still holds the session.
    ///
    /// # Errors
    ///
    /// Returns `move_state_invalid` when the move no longer holds the session,
    /// or the error of the stop.
    pub(crate) async fn stop_source_move(&self, move_id: &str) -> Result<(), ProtocolError> {
        let id = SessionId(self.load_move(move_id).await?.session_id);
        let _guard = self.lock_lifecycle(&id).await;
        let record = self.load_move(move_id).await?;
        let custody = self.entry_custody(&id).await?;
        if record.step != MoveStep::Stopping || !custody_is_of(custody.as_ref(), &record) {
            return Err(ProtocolError::session_moving());
        }
        self.stop_for_move(&id).await
    }

    /// Records on a releasing move that its commit got no answer.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn note_unanswered_commit(&self, move_id: &str) -> Result<(), ProtocolError> {
        let id = SessionId(self.load_move(move_id).await?.session_id);
        let _guard = self.lock_lifecycle(&id).await;
        let mut record = self.load_move(move_id).await?;
        if record.step != MoveStep::Releasing {
            return Ok(());
        }
        record.reason = Some(protocol::MOVE_COMMIT_UNANSWERED.to_owned());
        record.updated_at = timestamp_now();
        self.commit_move_step(None, &record).await
    }

    /// Whether the move `move_id` was asked to end what the agent left
    /// running.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn ends_background(&self, move_id: &str) -> Result<bool, ProtocolError> {
        Ok(self
            .load_move(move_id)
            .await?
            .request
            .is_some_and(|request| request.on_background == BackgroundPolicy::End))
    }

    /// Marks the move `move_id` as carried out by a driver until the returned
    /// value is dropped.
    pub(crate) fn drive_move(&self, move_id: &str) -> DrivenMove {
        self.driven().insert(move_id.to_owned());
        DrivenMove {
            registry: self.clone(),
            move_id: move_id.to_owned(),
            written_before: self.inner.moves_written.load(Ordering::Acquire),
        }
    }

    /// [`Self::drive_move`] unless the move is carried out already.
    pub(crate) fn try_drive_move(&self, move_id: &str) -> Option<DrivenMove> {
        self.driven()
            .insert(move_id.to_owned())
            .then(|| DrivenMove {
                registry: self.clone(),
                move_id: move_id.to_owned(),
                written_before: self.inner.moves_written.load(Ordering::Acquire),
            })
    }

    pub(super) fn is_move_driven(&self, move_id: &str) -> bool {
        self.driven().contains(move_id)
    }

    /// Resolves once no driver carries the move `move_id`.
    #[cfg(test)]
    pub(crate) async fn wait_for_driver(&self, move_id: &str) {
        while self.is_move_driven(move_id) {
            tokio::task::yield_now().await;
        }
    }

    fn driven(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<String>> {
        self.inner
            .moves_driven
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs the driver of a move as a task of the registry, which shutdown
    /// aborts: every step it took is persisted.
    pub(crate) fn spawn_move(
        &self,
        driver: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        drop(self.spawn_background("session_move", driver));
    }
}

/// A move while its driver carries it out.
#[derive(Debug)]
pub(crate) struct DrivenMove {
    registry: SessionRegistry,
    move_id: String,
    /// The move steps written when the driver took over.
    written_before: u64,
}

impl Drop for DrivenMove {
    fn drop(&mut self) {
        self.registry.driven().remove(&self.move_id);
        // What the driver left unfinished is the settlement's, at once when it
        // got anywhere. A driver that wrote nothing must not wake the
        // settlement, which would only start it again.
        if self.registry.inner.moves_written.load(Ordering::Acquire) != self.written_before {
            self.registry.inner.move_written.notify_one();
        }
    }
}
