//! Loss classification and running-loss compensation.
//
// The methods live in their own module so the reconciliation entry points
// stay reviewable; they are one impl block of `SessionRegistry`.

// Rust guideline compliant 2026-10-12

use super::{
    classify_unreachable, ended_loss, event, observe, JournalEvidence, Lifecycle,
    LossClassification, RuntimeState, SessionId, SessionRegistry, SweepOutcome, Unavailability,
    Unreachable, CONFLICT, CREATE_COMPENSATION_PENDING, IDENTITY_MISMATCH, RECONNECTING,
    SUPERVISION_AMBIGUOUS, SUPERVISION_UNAVAILABLE,
};

impl SessionRegistry {
    /// Classifies a running session whose worker control connection is gone.
    ///
    /// Runs the unreachable-worker rows of reconciliation for the exact
    /// generation the entry names, under the session's lifecycle lock: a
    /// proven crash sweeps the runtime's marked processes, retires the job,
    /// and is `Lost` only once the job is retired; a job or process that may
    /// still be live is `Conflict` and re-checked in the background; an
    /// unavailable supervisor, or a job it could not retire, leaves the
    /// runtime `Reconnecting` and schedules the background retry. With
    /// `proven_only`, anything short of a proven crash is left `Pending` so
    /// the watcher keeps reconnecting.
    pub(in crate::session) async fn classify_lost_worker(
        &self,
        id: &SessionId,
        expected: &super::super::RuntimeWatchIdentity,
        proven_only: bool,
    ) -> LossClassification {
        let _guard = self.lock_lifecycle(id).await;
        let job = {
            let sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get(id) else {
                return LossClassification::Settled;
            };
            if !expected.matches(entry) || entry.stopping {
                return LossClassification::Settled;
            }
            entry.job.clone()
        };
        let lifecycle = self.lifecycle().ok();
        let decision = self
            .classify_running_generation(id, expected, job.as_ref(), lifecycle.as_ref())
            .await;
        if proven_only
            && !matches!(
                decision,
                Unreachable::Ended {
                    journaled: true,
                    ..
                }
            )
        {
            return LossClassification::Pending;
        }
        let (classification, reason) = match decision {
            Unreachable::Unavailable(detail) => {
                tracing::debug!(session_id = %id.0, detail, "worker supervisor is unavailable; nothing is touched");
                (RECONNECTING, SUPERVISION_UNAVAILABLE)
            }
            Unreachable::Ambiguous(detail) => {
                tracing::debug!(session_id = %id.0, detail, "unreachable worker may still be live; nothing is touched");
                (CONFLICT, SUPERVISION_AMBIGUOUS)
            }
            Unreachable::Mismatch(detail) => {
                tracing::debug!(session_id = %id.0, detail, "unreachable worker identity mismatch; failing closed");
                (CONFLICT, IDENTITY_MISMATCH)
            }
            Unreachable::Ended {
                journaled,
                worker_instance_id,
                bounds,
                loss_cause,
            } => {
                // Only a journaled worker whose process is proven gone proves
                // which runtime died. Without a journal nothing proves what
                // ran, so no process is swept; the ended job is still retired.
                let swept = if journaled {
                    let worker_instance_id =
                        worker_instance_id.unwrap_or_else(|| expected.worker_instance_id.clone());
                    self.sweep_lost_runtime_detailed(&id.0, &worker_instance_id, bounds)
                        .await
                } else {
                    SweepOutcome::complete()
                };
                if swept.cleanup == super::super::supervision::Cleanup::Deferred {
                    (RECONNECTING, SUPERVISION_UNAVAILABLE)
                } else {
                    let (exit, retired) = self
                        .read_exit_and_retire(&id.0, lifecycle.as_ref(), job.as_ref())
                        .await;
                    // `Lost` counts as ended, so a later removal skips retirement:
                    // until the job is retired the session stays unavailable and
                    // the background re-check reaches this classification again.
                    if retired.is_err() {
                        (RECONNECTING, SUPERVISION_UNAVAILABLE)
                    } else {
                        let (proof, reason) = ended_loss(journaled, &swept, loss_cause);
                        (
                            Unavailability::lost(proof, exit).with_loss_cause(loss_cause),
                            reason,
                        )
                    }
                }
            }
        };
        let state = classification.state();
        let outcome = self
            .mark_worker_unavailable(id, expected, classification, reason)
            .await;
        if state == RuntimeState::Lost
            && matches!(
                outcome,
                super::super::RuntimeTransitionOutcome::Applied(_)
                    | super::super::RuntimeTransitionOutcome::IdentityMismatch
            )
        {
            self.forget_exit(&id.0);
        }
        match outcome {
            super::super::RuntimeTransitionOutcome::Applied(_) => {
                // A conflicted runtime is watched too: its worker or job may
                // end without anything else noticing.
                if state == RuntimeState::Conflict || reason == SUPERVISION_UNAVAILABLE {
                    self.schedule_supervision_retry(id);
                }
                LossClassification::Settled
            }
            super::super::RuntimeTransitionOutcome::IdentityMismatch => LossClassification::Settled,
            super::super::RuntimeTransitionOutcome::RetryablePersistenceFailure(_)
            | super::super::RuntimeTransitionOutcome::RetryableConcurrentChange => {
                LossClassification::Pending
            }
        }
    }

    /// Retires the ended job of a crashed worker generation after reading its
    /// verdict, which the retirement resets.
    pub(super) async fn read_exit_and_retire(
        &self,
        session_id: &str,
        lifecycle: Option<&Lifecycle<'_>>,
        job: Option<&super::super::Generation>,
    ) -> (Option<protocol::RuntimeExit>, Result<(), ()>) {
        let (Some(lifecycle), Some(generation)) = (lifecycle, job) else {
            return (None, Ok(()));
        };
        let exit = Box::pin(self.read_exit(session_id, lifecycle, generation)).await;
        let retired = lifecycle.retire(generation).await.map_err(|error| {
            tracing::warn!(
                session_id,
                service_id = %generation.service_id(),
                error = %error,
                "failed to retire the crashed worker generation"
            );
        });
        (exit, retired)
    }

    /// Reads the verdict of the failed job of `generation` before the job is
    /// retired, which resets it.
    ///
    /// A verdict read earlier for the same job and not yet recorded is
    /// returned when the job holds none any more: the classification that
    /// retired it did not commit.
    pub(super) async fn read_exit(
        &self,
        session_id: &str,
        lifecycle: &Lifecycle<'_>,
        generation: &super::super::Generation,
    ) -> Option<protocol::RuntimeExit> {
        let read = lifecycle.exit_evidence(generation).await;
        let service_id = generation.service_id();
        let mut unrecorded = self
            .inner
            .unrecorded_exits
            .lock()
            .expect("unrecorded exits are never poisoned");
        match read {
            Some(exit) => {
                unrecorded.insert(session_id.to_owned(), (service_id, exit.clone()));
                Some(exit)
            }
            None => unrecorded
                .get(session_id)
                .filter(|(job, _)| *job == service_id)
                .map(|(_, exit)| exit.clone()),
        }
    }

    /// Drops the verdict kept for `session_id` once its classification is
    /// committed or superseded.
    pub(super) fn forget_exit(&self, session_id: &str) {
        self.inner
            .unrecorded_exits
            .lock()
            .expect("unrecorded exits are never poisoned")
            .remove(session_id);
    }

    /// Decides what the unreachable worker of a running entry is.
    pub(super) async fn classify_running_generation(
        &self,
        id: &SessionId,
        expected: &super::super::RuntimeWatchIdentity,
        job: Option<&super::super::Generation>,
        lifecycle: Option<&Lifecycle<'_>>,
    ) -> Unreachable {
        let Some(generation) = job else {
            return Unreachable::Mismatch("the session names no worker generation".to_owned());
        };
        let scan = match self.session_journals(&id.0).await {
            Ok(scan) => scan,
            Err(detail) => return Unreachable::Ambiguous(detail),
        };
        // An unreadable journal of the session could be this worker's, so
        // its absence below would prove nothing.
        if scan.conflict {
            return Unreachable::Ambiguous(format!(
                "session {} has an unreadable or mismatched worker journal",
                id.0
            ));
        }
        let journal = scan
            .evidence
            .iter()
            .find(|journal| journal.worker_id == expected.worker_id);
        if let Some(journal) = journal {
            if journal.generation != generation.generation() {
                return Unreachable::Mismatch(format!(
                    "worker journal names generation {} instead of {}",
                    journal.generation,
                    generation.generation()
                ));
            }
        }
        let evidence = observe(lifecycle, generation).await;
        let worker = journal.map(JournalEvidence::worker);
        classify_unreachable(
            &evidence,
            generation,
            worker.as_ref(),
            self.inner.inspector.as_ref(),
        )
    }

    /// Compensates a create that never produced a usable runtime: removes
    /// its worktree and binding, then its record.
    ///
    /// Callers prove the create's generation ended first (never started, or
    /// retired by exact generation), since removing the worktree deletes the
    /// checkout. The record goes last and stays while any checkout of the
    /// session is still on disk or its binding cannot be dropped, so it keeps
    /// guarding the rollback. A compensation that cannot finish leaves the
    /// session listed as `reconnecting` with
    /// [`CREATE_COMPENSATION_PENDING`], and the supervision retry repeats it
    /// in the running daemon ([`Self::try_compensate_create`]); a later
    /// reconciliation of the preparing record repeats it as well, and a
    /// repeat finds nothing left to remove.
    ///
    /// Returns whether the create is fully compensated.
    pub(in crate::session) async fn compensate_abandoned_create(&self, id: &SessionId) -> bool {
        if self.try_compensate_create(id).await {
            return true;
        }
        self.defer_create_compensation(id).await;
        false
    }

    /// Makes one attempt at [`Self::compensate_abandoned_create`].
    ///
    /// A listed entry of the create leaves the registry with its record, and
    /// subscribers see it removed.
    ///
    /// Returns whether the create is fully compensated; `false` keeps the
    /// record and any entry untouched.
    pub(in crate::session) async fn try_compensate_create(&self, id: &SessionId) -> bool {
        self.delete_session_tmpdir(id).await;
        if !self.cleanup_bound_worktree(id).await {
            tracing::warn!(
                session_id = %id.0,
                "abandoned create keeps its record until its worktree and binding are removed"
            );
            return false;
        }
        if let Err(error) = self.release_sandbox(id).await {
            tracing::warn!(
                session_id = %id.0,
                error = %error,
                "abandoned create keeps its record until its sandbox is removed"
            );
            return false;
        }
        if let Err(error) = self.delete_session_record(id).await {
            tracing::warn!(
                session_id = %id.0,
                error = %error,
                "failed to compensate abandoned preparing session"
            );
            return false;
        }
        let removed = self.remove_session_entry(id).await;
        if let Some(entry) = removed {
            let info = entry.published_info();
            self.emit(event::SESSION_REMOVED, &info);
        }
        true
    }

    /// Lists a create whose compensation did not finish as
    /// [`CREATE_COMPENSATION_PENDING`] and hands it to the supervision retry.
    ///
    /// An entry already showing that reason is left, and its subscribers,
    /// untouched. A record that cannot be loaded or classified stays on disk
    /// for the next startup reconciliation.
    pub(super) async fn defer_create_compensation(&self, id: &SessionId) {
        let listed = self
            .inner
            .sessions
            .write()
            .await
            .get(id)
            .is_some_and(|entry| {
                entry.info.runtime.as_ref().is_some_and(|runtime| {
                    runtime.state == RuntimeState::Reconnecting
                        && runtime.loss_reason.as_deref() == Some(CREATE_COMPENSATION_PENDING)
                })
            });
        if !listed {
            match self.load_durable_session_record(id).await {
                Ok(Some(record)) => {
                    // The retry is scheduled below whether or not the listing
                    // was committed.
                    let _persisted = self
                        .insert_unavailable_record(
                            record,
                            RuntimeState::Reconnecting,
                            CREATE_COMPENSATION_PENDING,
                        )
                        .await;
                }
                Ok(None) => return,
                Err(error) => {
                    tracing::warn!(
                        session_id = %id.0,
                        error = %error,
                        "unfinished create record cannot be loaded; the next start compensates it"
                    );
                    return;
                }
            }
        }
        self.schedule_supervision_retry(id);
    }
}
