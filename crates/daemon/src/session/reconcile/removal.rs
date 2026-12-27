//! Removal intents, cleanup confirmation and terminal retirement.
//
// The methods live in their own module so the reconciliation entry points
// stay reviewable; they are one impl block of `SessionRegistry`.

// Rust guideline compliant 2026-10-12

use super::{
    classify_terminal_journals, count_unaccepted, describe_unreadable_candidates,
    import_terminal_native_reference, is_conflict_proven_removal, job_identity_mismatch,
    map_worker_subagents, record_accepted_process, scan_session_journals, with_settle_window,
    Cleanup, DesiredState, InspectSnapshot, JournalEvidence, JournalPhase, Lifecycle,
    ProtocolError, Retirement, RuntimeState, SessionId, SessionRecord, SessionRegistry,
    SessionRuntime, SessionState, SocketEvidence, StateSource, TerminalJournalClassification,
    UnconfirmedCleanup, UnconfirmedProcess, WorkerBounds, WorkerJournalScan, WorkerKey,
    IDENTITY_MISMATCH, MAX_ACCEPTED_UNCONFIRMED_PROCESSES, SUPERVISION_AMBIGUOUS,
    SUPERVISION_UNAVAILABLE, UNREADABLE_CANDIDATES_RECOVER,
};

impl SessionRegistry {
    /// Settles a preparing create whose runtime is proven ended: its child
    /// exited (a worker may still retain the final output) or its terminal
    /// journal says so.
    ///
    /// The job of `generation` is retired first, so no runtime of the create
    /// can still use its checkout; the worktree and binding are compensated
    /// next and the record goes last ([`Self::compensate_abandoned_create`]).
    /// A retirement the supervisor cannot confirm keeps the session
    /// `runtime_supervision_unavailable` for the supervision retry, and an
    /// incomplete compensation leaves it `create_compensation_pending` for the
    /// same retry, which schedules itself.
    ///
    /// Returns whether the session needs the background re-check.
    pub(super) async fn settle_ended_create(
        &self,
        record: SessionRecord,
        generation: Option<&super::super::Generation>,
        lifecycle: Option<&Lifecycle<'_>>,
        retry: bool,
    ) -> bool {
        let id = SessionId(record.session_id.clone());
        if self
            .retire_terminal_generation(&id.0, generation, lifecycle, None)
            .await
            != Retirement::Done
        {
            if !retry || self.classification_unpersisted(&record.session_id) {
                // An uncommitted classification leaves the session pending
                // all the same.
                let _persisted = self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Reconnecting,
                        SUPERVISION_UNAVAILABLE,
                    )
                    .await;
            }
            return true;
        }
        self.compensate_abandoned_create(&id).await;
        false
    }

    /// Collects the worker processes a removal of `id` must prove gone.
    ///
    /// Reads every journal of the session from a fresh scan, the same one
    /// reconciliation uses, independent of which worker the record names:
    /// a preparing record names no worker, and several journals may claim
    /// one generation. Each journal of `generation` whose runtime has not
    /// ended contributes its worker process. A worker journaled under
    /// another generation must already be gone, since retiring `generation`
    /// cannot stop it. A worker journals before it owns a PTY, so a
    /// successful scan without such journals proves no PTY to orphan.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_ambiguous` when the journals cannot be
    /// scanned or one of them is unreadable, or a foreign-generation worker
    /// cannot be inspected, and `runtime_identity_mismatch` when a journal
    /// records a malformed worker identity or a worker of another generation
    /// still runs.
    pub(in crate::session) async fn removal_worker_processes(
        &self,
        id: &SessionId,
        generation: &super::super::Generation,
    ) -> Result<Vec<crate::procwatch::ProcessIdentity>, ProtocolError> {
        let ambiguous = |detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                SUPERVISION_AMBIGUOUS,
                format!("session {} runtime cannot be released: {detail}", id.0),
                None,
            )
        };
        let mismatch = |detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                IDENTITY_MISMATCH,
                format!("session {} runtime cannot be released: {detail}", id.0),
                None,
            )
        };
        let scan = self.session_journals(&id.0).await.map_err(ambiguous)?;
        if scan.conflict {
            return Err(ambiguous(
                "the session has an unreadable or mismatched worker journal".to_owned(),
            ));
        }
        let mut workers = Vec::new();
        for journal in scan.evidence.iter().filter(|journal| {
            !matches!(
                journal.phase,
                JournalPhase::Terminal | JournalPhase::NeverInitialized
            )
        }) {
            let identity = journal.worker().identity().map_err(mismatch)?;
            if journal.generation == generation.generation() {
                workers.push(identity);
                continue;
            }
            match self.inner.inspector.is_running(identity) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(mismatch(format!(
                        "worker {} of generation {} is still running",
                        journal.worker_id, journal.generation
                    )));
                }
                Err(error) => {
                    return Err(ambiguous(format!(
                        "worker {} of generation {} cannot be inspected: {error}",
                        journal.worker_id, journal.generation
                    )));
                }
            }
        }
        Ok(workers)
    }

    /// Proves that the runtime a conflicted session records is the one a stop
    /// may end: the journal of the recorded generation names the recorded
    /// worker, and the job the supervisor shows under the generation's service
    /// id is that worker's.
    ///
    /// A stop acts on a service id, which a foreign or rewritten job can hold,
    /// so nothing is retired on unproven identity.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_ambiguous` when the journals cannot be
    /// scanned or one is unreadable, `runtime_supervision_unavailable` when
    /// the job cannot be inspected, and `runtime_identity_mismatch` when no
    /// journal of the generation names the recorded worker, the journal does
    /// not name the recorded runtime (`worker_instance_id`), or the job is not
    /// that worker's.
    pub(in crate::session) async fn prove_conflicted_runtime(
        &self,
        id: &SessionId,
        generation: &super::super::Generation,
        worker_id: &str,
        worker_instance_id: Option<&str>,
        lifecycle: &Lifecycle<'_>,
    ) -> Result<(), ProtocolError> {
        let refusal = |code: &str, detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                code,
                format!("session {} cannot be stopped: {detail}", id.0),
                None,
            )
        };
        let scan = self
            .session_journals(&id.0)
            .await
            .map_err(|detail| refusal(SUPERVISION_AMBIGUOUS, detail))?;
        let journal = scan
            .journal_of_generation(generation.generation())
            .map_err(|detail| refusal(SUPERVISION_AMBIGUOUS, detail))?
            .filter(|journal| journal.worker_id == worker_id)
            .ok_or_else(|| {
                refusal(
                    IDENTITY_MISMATCH,
                    format!(
                        "no worker journal of generation {} names worker {worker_id}",
                        generation.generation()
                    ),
                )
            })?;
        // The stop sweeps the runtime the journal proves; a recorded runtime
        // the journal does not name could belong to any other session.
        if let Some(recorded) = worker_instance_id {
            if journal.worker().worker_instance_id != Some(recorded) {
                return Err(refusal(
                    IDENTITY_MISMATCH,
                    format!(
                        "the record names runtime {recorded}, which the journal of worker {worker_id} does not"
                    ),
                ));
            }
        }
        match lifecycle.inspect(generation).await {
            Ok(Some(observation)) => {
                if let Some(detail) =
                    job_identity_mismatch(&observation, generation, Some(&journal.worker()))
                {
                    return Err(refusal(IDENTITY_MISMATCH, detail));
                }
            }
            // No job holds the worker, so retiring cannot end it: a worker
            // that still runs is refused before anything is written.
            Ok(None) => {
                let identity = journal
                    .worker()
                    .identity()
                    .map_err(|detail| refusal(IDENTITY_MISMATCH, detail))?;
                match self.inner.inspector.is_running(identity) {
                    Ok(false) => {}
                    Ok(true) => {
                        return Err(refusal(
                            SUPERVISION_AMBIGUOUS,
                            format!(
                                "no supervisor job holds worker process {}, which still runs",
                                identity.pid
                            ),
                        ));
                    }
                    Err(error) => {
                        return Err(refusal(
                            SUPERVISION_AMBIGUOUS,
                            format!(
                                "worker process {} cannot be inspected: {error}",
                                identity.pid
                            ),
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(refusal(
                    SUPERVISION_UNAVAILABLE,
                    format!(
                        "job {} cannot be inspected: {error}",
                        generation.service_id()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Retires `generation` for the removal of `id` and proves every worker
    /// that may still own one of its PTYs gone.
    ///
    /// Removal deletes the only record of the generation, so the workers are
    /// collected from a fresh journal scan ([`Self::removal_worker_processes`])
    /// and must be gone after the job is retired
    /// ([`Lifecycle::retire_for_removal`]).
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_unavailable` when the supervisor cannot
    /// retire the job, and `runtime_supervision_ambiguous` or
    /// `runtime_identity_mismatch` when a worker is not proven gone.
    pub(in crate::session) async fn retire_generation_for_removal(
        &self,
        id: &SessionId,
        generation: &super::super::Generation,
        lifecycle: &Lifecycle<'_>,
    ) -> Result<(), ProtocolError> {
        let workers = self.removal_worker_processes(id, generation).await?;
        lifecycle
            .retire_for_removal(generation, &workers)
            .await
            .map_err(crate::runtime::lifecycle::PreviousLive::into_error)
    }

    /// Refuses a consented removal that would skip the identity proof while
    /// the daemon holds evidence that a worker of the session may still run.
    ///
    /// The evidence is a worker answering or claiming the session's slot (the
    /// slot sockets under the runtime root), an unreadable or mismatched
    /// journal, or a non-terminal journal whose worker process runs. The record and the
    /// journals are kept in every refused case.
    ///
    /// # Errors
    ///
    /// Returns `runtime_identity_mismatch` for a worker that answers, claims
    /// the slot or still runs, and `runtime_supervision_ambiguous` when the
    /// evidence cannot be read.
    pub(in crate::session) async fn ensure_no_worker_may_run(
        &self,
        id: &SessionId,
    ) -> Result<(), ProtocolError> {
        let error = |code: &'static str, detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                code,
                format!(
                    "session {} runtime cannot be removed without its identity proof: {detail}",
                    id.0
                ),
                None,
            )
        };
        let record = self
            .load_durable_session_record(id)
            .await?
            .ok_or_else(|| error(SUPERVISION_AMBIGUOUS, "its record is not stored".to_owned()))?;
        match self.session_socket_evidence(&record).await {
            SocketEvidence::Absent => {}
            SocketEvidence::Unknown(detail) => return Err(error(SUPERVISION_AMBIGUOUS, detail)),
            SocketEvidence::Worker(_) | SocketEvidence::Unusable(..) | SocketEvidence::Multiple => {
                return Err(error(
                    IDENTITY_MISMATCH,
                    "a worker answers or claims the session's runtime slot".to_owned(),
                ));
            }
        }
        let scan = self
            .session_journals(&id.0)
            .await
            .map_err(|detail| error(SUPERVISION_AMBIGUOUS, detail))?;
        if scan.conflict {
            return Err(error(
                SUPERVISION_AMBIGUOUS,
                "the session has an unreadable or mismatched worker journal".to_owned(),
            ));
        }
        for journal in scan.evidence.iter().filter(|journal| {
            !matches!(
                journal.phase,
                JournalPhase::Terminal | JournalPhase::NeverInitialized
            )
        }) {
            let identity = journal
                .worker()
                .identity()
                .map_err(|detail| error(IDENTITY_MISMATCH, detail))?;
            match self.inner.inspector.is_running(identity) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(error(
                        IDENTITY_MISMATCH,
                        format!(
                            "worker {} of its journal is still running",
                            journal.worker_id
                        ),
                    ));
                }
                Err(inspect) => {
                    return Err(error(
                        SUPERVISION_AMBIGUOUS,
                        format!(
                            "worker {} cannot be inspected: {inspect}",
                            journal.worker_id
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Confirms cleanup of the exact journaled runtime before native recovery.
    ///
    /// The record's runtime id is not a signal permit by itself: only a
    /// matching journal of its generation proves which markers may be swept.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_ambiguous` when journal evidence is missing
    /// or inconsistent, or when the marker sweep cannot confirm cleanup.
    pub(in crate::session) async fn confirm_recovery_cleanup(
        &self,
        id: &SessionId,
        generation: Option<&super::super::Generation>,
        worker_id: Option<&str>,
        worker_instance_id: Option<&str>,
    ) -> Result<(), ProtocolError> {
        let refusal = |detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                SUPERVISION_AMBIGUOUS,
                format!("session {} cannot be recovered: {detail}", id.0),
                Some("inspect and end the previous runtime's marked processes, then retry session.resume".to_owned()),
            )
        };
        let (Some(generation), Some(worker_id), Some(worker_instance_id)) =
            (generation, worker_id, worker_instance_id)
        else {
            return Err(refusal(
                "the previous runtime has no complete journal identity".to_owned(),
            ));
        };
        let scan = self.session_journals(&id.0).await.map_err(refusal)?;
        let journal = scan
            .journal_of_generation(generation.generation())
            .map_err(refusal)?
            .filter(|journal| {
                journal.worker_id == worker_id
                    && journal.worker().worker_instance_id == Some(worker_instance_id)
            })
            .ok_or_else(|| {
                refusal(
                    "the recorded worker and runtime do not match a journal of their generation"
                        .to_owned(),
                )
            })?;
        let worker = journal.worker();
        worker.identity().map_err(refusal)?;
        let outcome = self
            .sweep_lost_runtime_detailed(&id.0, worker_instance_id, worker.bounds())
            .await;
        if outcome.cleanup == Cleanup::Deferred {
            return Err(refusal(
                "marked process sweep was deferred by the startup budget".to_owned(),
            ));
        }
        if outcome.cleanup == Cleanup::Unconfirmed {
            let mut detail = "marked process cleanup is still unconfirmed".to_owned();
            if outcome.only_unreadable_candidates_blocked() {
                detail = format!(
                    "{detail}; processes whose environment cannot be read may belong to it: {}",
                    describe_unreadable_candidates(&outcome.unreadable)
                );
            }
            return Err(refusal(detail));
        }
        Ok(())
    }

    /// Proves that no marked process of a runtime the removal of `id`
    /// forgets is left.
    ///
    /// Removal deletes the only record of the session's runtimes, and a
    /// descendant that left the worker's process group (launchd kills only
    /// the group) is reaped by nothing but the marker sweep. Every runtime
    /// the record names (`worker_instance_id`) or a journal of `generation` records,
    /// terminal journals included, is swept. A journaled runtime is bounded
    /// by its worker's start identity. A runtime only the record names also
    /// requires a matching session marker, because its runtime marker alone
    /// could belong to another session. Callers sweep only
    /// once every worker of the generation is proven gone, so no live
    /// worker is still starting marked processes.
    ///
    /// With `proof_skipped` (a consented removal that had no recorded
    /// generation to prove) the journals of every generation of the session
    /// are swept, each runtime within its worker's bounds.
    ///
    /// Under [`UnconfirmedCleanup::Accept`] a runtime whose sweep is
    /// unconfirmed solely because of unreadable-marker processes does not
    /// fail the sweep: those processes are returned (all runtimes
    /// concatenated, each with the runtime that first listed it) and never
    /// signalled.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_ambiguous` when the journals cannot be
    /// scanned or one of them is unreadable, or a sweep cannot confirm that
    /// every marked process exited and `cleanup` does not cover why. The
    /// caller keeps the record and its removal intent.
    pub(in crate::session) async fn sweep_removed_runtimes(
        &self,
        id: &SessionId,
        generation: Option<&super::super::Generation>,
        worker_instance_id: Option<&str>,
        cleanup: UnconfirmedCleanup,
        proof_skipped: bool,
    ) -> Result<Vec<(UnconfirmedProcess, String)>, ProtocolError> {
        let ambiguous = |detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                SUPERVISION_AMBIGUOUS,
                format!("session {} runtime cannot be released: {detail}", id.0),
                None,
            )
        };
        self.clear_unreadable_blockers(id);
        // The marker requirement applies only to a runtime no journal names.
        let mut runtimes: Vec<(String, WorkerBounds, bool)> = Vec::new();
        if generation.is_some() || proof_skipped {
            let scan = self.session_journals(&id.0).await.map_err(ambiguous)?;
            if scan.conflict {
                return Err(ambiguous(
                    "the session has an unreadable or mismatched worker journal".to_owned(),
                ));
            }
            for journal in scan.evidence.iter().filter(|journal| {
                generation.is_none_or(|generation| journal.generation == generation.generation())
            }) {
                let worker = journal.worker();
                let Some(journaled) = worker.worker_instance_id else {
                    continue;
                };
                // A malformed start identity proves no bystander foreign, so
                // the sweep then treats every unreadable marker as the
                // runtime's own.
                let bounds = worker.bounds();
                match runtimes.iter_mut().find(|(known, _, _)| known == journaled) {
                    // Several workers journaling one runtime cannot tell
                    // which one started it, so a fact bounds it only when
                    // every one of them agrees on it.
                    Some((_, known, _)) => *known = std::mem::take(known).agreeing(&bounds),
                    None => runtimes.push((journaled.to_owned(), bounds, false)),
                }
            }
        }
        if let Some(worker_instance_id) = worker_instance_id {
            if !runtimes
                .iter()
                .any(|(known, _, _)| known == worker_instance_id)
            {
                runtimes.push((worker_instance_id.to_owned(), WorkerBounds::NONE, true));
            }
        }
        // The runtimes of one removal share one settle window, so the removal
        // waits at most one sweep grace for unreadable-marker processes.
        with_settle_window(async {
            // Each accepted process with the runtime that first listed it. The
            // caller logs them once the removal has completed.
            let mut accepted: Vec<(UnconfirmedProcess, String)> = Vec::new();
            for (worker_instance_id, bounds, requires_session_marker) in runtimes {
                let outcome = if requires_session_marker {
                    self.sweep_unjournaled_removed_runtime_detailed(&id.0, &worker_instance_id)
                        .await
                } else {
                    self.sweep_lost_runtime_detailed(&id.0, &worker_instance_id, bounds)
                        .await
                };
                if outcome.cleanup == Cleanup::Deferred {
                    let message = format!(
                        "session {} runtime sweep of {worker_instance_id} was deferred by the startup budget",
                        id.0
                    );
                    return Err(deferred_sweep_error(message));
                }
                if outcome.cleanup != Cleanup::Unconfirmed {
                    continue;
                }
                if cleanup == UnconfirmedCleanup::Accept && outcome.only_unreadable_candidates_blocked()
                {
                    for (index, candidate) in outcome.unreadable.iter().enumerate() {
                        record_accepted_process(&mut accepted, candidate, &worker_instance_id);
                        // Stops at the first excess process so the work stays
                        // bounded however many candidates a host has.
                        if accepted.len() > MAX_ACCEPTED_UNCONFIRMED_PROCESSES {
                            let found = accepted.len()
                                + count_unaccepted(&accepted, &outcome.unreadable[index + 1..]);
                            let mut error = ambiguous(format!(
                                "at least {found} unreadable processes may belong to its runtimes, more than the {MAX_ACCEPTED_UNCONFIRMED_PROCESSES} one removal can accept"
                            ));
                            error.recover = Some(UNREADABLE_CANDIDATES_RECOVER.to_owned());
                            return Err(error);
                        }
                    }
                    continue;
                }
                let mut error = ambiguous(format!(
                    "processes of runtime {worker_instance_id} are not proven gone"
                ));
                if outcome.only_unreadable_candidates_blocked() {
                    error.msg = format!(
                        "{}; processes whose environment cannot be read may belong to it: {}",
                        error.msg,
                        describe_unreadable_candidates(&outcome.unreadable)
                    );
                    self.note_unreadable_blockers(
                        id,
                        generation.map(super::super::Generation::generation),
                        &outcome.unreadable,
                    );
                    error.recover = Some(UNREADABLE_CANDIDATES_RECOVER.to_owned());
                }
                return Err(error);
            }
            Ok(accepted)
        })
        .await
    }

    /// Finishes the durable removal intent of `record` once its runtime is
    /// proven ended or stopped.
    ///
    /// The exact recorded generation is retired and its workers proven gone,
    /// then [`Self::release_removed_session`] sweeps the session's runtimes
    /// and deletes everything the session owns, the durable record last. The
    /// sweep always refuses on unconfirmed cleanup
    /// ([`UnconfirmedCleanup::Refuse`]): only an explicit `session.remove`
    /// call consents to it.
    /// Without a supervisor or a recorded generation there is no job to
    /// retire. Returns whether the removal needs the background re-check: a
    /// generation the supervisor cannot retire keeps the session
    /// `runtime_supervision_unavailable`, a worker or a marked process not
    /// proven gone keeps it `runtime_supervision_ambiguous`, and a failed
    /// cleanup keeps it `runtime_supervision_unavailable`; each re-check
    /// reaches this finalizer again from fresh evidence. A worker of another
    /// generation that still runs is an identity conflict and is not retried.
    ///
    /// A Remove intent with the conflict-proven transaction phase
    /// (`PROVEN_CONFLICT_REMOVAL_PHASE`, a conflict removal whose identity
    /// was proven once, then interrupted) is re-proven
    /// ([`Self::prove_conflicted_runtime`]) before any retirement: the job
    /// under the service ID may have changed while the daemon was down, and a
    /// foreign or replaced job is never retired.
    pub(super) async fn finish_removal_intent(
        &self,
        record: SessionRecord,
        generation: Option<&super::super::Generation>,
        lifecycle: Option<&Lifecycle<'_>>,
        retry: bool,
    ) -> bool {
        let id = SessionId(record.session_id.clone());
        if let (Some(generation), Some(lifecycle)) = (generation, lifecycle) {
            if let Err(error) = self
                .retire_removal_intent(&id, &record, generation, lifecycle)
                .await
            {
                return self.settle_failed_removal(record, &error, retry).await;
            }
        }
        let worker_instance_id = record.runtime.worker_instance_id.clone();
        match self
            .release_removed_session(
                &id,
                generation,
                worker_instance_id.as_deref(),
                UnconfirmedCleanup::Refuse,
                false,
            )
            .await
        {
            Ok(_released) => false,
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to finish reconciled removal");
                let (state, reason) = if error.code == SUPERVISION_AMBIGUOUS {
                    (RuntimeState::Conflict, SUPERVISION_AMBIGUOUS)
                } else {
                    (RuntimeState::Reconnecting, SUPERVISION_UNAVAILABLE)
                };
                self.mark_pending(record, state, reason, retry).await;
                true
            }
        }
    }

    /// Re-proves a conflict-proven Remove intent's recorded identity before
    /// its retirement, then retires its recorded generation.
    ///
    /// The re-proof ([`Self::prove_conflicted_runtime`]) judges the recorded
    /// worker ID and runtime against a fresh journal scan and the job the
    /// supervisor currently shows under the service ID, as a live removal
    /// does, so a foreign or replaced job is never retired.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prove_conflicted_runtime`] and
    /// [`Self::retire_generation_for_removal`], and
    /// `runtime_identity_mismatch` when the intent names no complete worker
    /// identity.
    pub(super) async fn retire_removal_intent(
        &self,
        id: &SessionId,
        record: &SessionRecord,
        generation: &super::super::Generation,
        lifecycle: &Lifecycle<'_>,
    ) -> Result<(), ProtocolError> {
        if is_conflict_proven_removal(record) {
            Box::pin(self.reprove_conflict_removal_intent(id, record, generation, lifecycle))
                .await?;
        }
        if let Err(error) =
            Box::pin(self.retire_generation_for_removal(id, generation, lifecycle)).await
        {
            tracing::warn!(
                session_id = %id.0,
                service_id = %generation.service_id(),
                error = %error,
                "removal intent waits for its generation to be retired"
            );
            return Err(error);
        }
        Ok(())
    }

    /// Re-proves a conflict-proven Remove intent's recorded identity before
    /// its retirement.
    ///
    /// The recorded worker ID and runtime are judged against a fresh journal
    /// scan and the job the supervisor currently shows under the service ID,
    /// as [`Self::prove_conflicted_runtime`] does for a live removal.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prove_conflicted_runtime`], and
    /// `runtime_identity_mismatch` when the record names no worker.
    pub(super) async fn reprove_conflict_removal_intent(
        &self,
        id: &SessionId,
        record: &SessionRecord,
        generation: &super::super::Generation,
        lifecycle: &Lifecycle<'_>,
    ) -> Result<(), ProtocolError> {
        let worker_id = record.runtime.worker_id.as_deref();
        let worker_instance_id = record.runtime.worker_instance_id.as_deref();
        Box::pin(async {
            match (worker_id, worker_instance_id) {
                (Some(worker_id), Some(worker_instance_id)) => {
                    self.prove_conflicted_runtime(
                        id,
                        generation,
                        worker_id,
                        Some(worker_instance_id),
                        lifecycle,
                    )
                    .await
                }
                // The proof pinned a recorded worker; a record without one can no
                // longer be proven.
                _ => Err(ProtocolError::new(
                    protocol::ErrorClass::Runtime,
                    IDENTITY_MISMATCH,
                    format!(
                        "session {} cannot be removed: its removal intent names no complete worker identity",
                        id.0
                    ),
                    None,
                )),
            }
        })
        .await
    }

    /// Shows `record` after a failed removal retirement or identity proof.
    ///
    /// Identity conflicts are not retried; everything else waits for a
    /// re-check that reaches the finalizer again from fresh evidence.
    pub(super) async fn settle_failed_removal(
        &self,
        record: SessionRecord,
        error: &ProtocolError,
        retry: bool,
    ) -> bool {
        let (state, reason) = match error.code.as_str() {
            SUPERVISION_UNAVAILABLE => (RuntimeState::Reconnecting, SUPERVISION_UNAVAILABLE),
            SUPERVISION_AMBIGUOUS => (RuntimeState::Conflict, SUPERVISION_AMBIGUOUS),
            _ => {
                return !self
                    .insert_unavailable_record(record, RuntimeState::Conflict, IDENTITY_MISMATCH)
                    .await;
            }
        };
        self.mark_pending(record, state, reason, retry).await;
        true
    }

    /// Reads the journal of exactly `key`'s generation from a fresh scan.
    ///
    /// # Errors
    ///
    /// Returns why the journal cannot be decided: the scan failed, a journal
    /// file of the session is unreadable, or several journals name the
    /// generation.
    pub(in crate::session) async fn generation_journal(
        &self,
        key: &WorkerKey,
    ) -> Result<Option<JournalEvidence>, String> {
        let scan = self.session_journals(key.session_id()).await?;
        scan.journal_of_generation(key.generation())
            .map(Option::<&JournalEvidence>::cloned)
    }

    /// The snapshot the journal of exactly `record`'s runtime generation
    /// stands for, or `None` when that journal is absent, ambiguous or
    /// unreadable.
    pub(in crate::session) async fn generation_journal_snapshot(
        &self,
        record: &SessionRecord,
    ) -> Option<InspectSnapshot> {
        self.generation_journal_snapshot_checked(record)
            .await
            .ok()
            .flatten()
    }

    /// Reads an exact generation without treating failed evidence as absence.
    ///
    /// Explicit recovery must propagate the reason; terminal import may use
    /// [`Self::generation_journal_snapshot`] to leave a target unchanged.
    pub(in crate::session) async fn generation_journal_snapshot_checked(
        &self,
        record: &SessionRecord,
    ) -> Result<Option<InspectSnapshot>, String> {
        let Some(generation) = record.runtime.generation.as_deref() else {
            return Ok(None);
        };
        let scan = self.session_journals(&record.session_id).await?;
        scan.journal_of_generation(generation)?
            .map(|journal| journal.snapshot().map_err(str::to_owned))
            .transpose()
    }

    /// Whether this generation journal carries an unpromoted native claim.
    /// An unreadable or ambiguous journal is never classified as absent.
    ///
    /// The claim is read from the durable journal itself, not from the
    /// snapshot it builds: the snapshot filters an active claim whose lease
    /// has expired, while the report the agent made stays in the journal. A
    /// diagnostic must not turn the verification failure it expired from into
    /// a claim of absence, so an expired unpromoted claim still reads as
    /// present. The snapshot is still built first, so malformed evidence
    /// remains an error instead of a false absence.
    pub(in crate::session) async fn generation_has_native_claim(
        &self,
        record: &SessionRecord,
    ) -> Result<bool, String> {
        let Some(generation) = record.runtime.generation.as_deref() else {
            return Ok(false);
        };
        let scan = self.session_journals(&record.session_id).await?;
        let Some(journal) = scan.journal_of_generation(generation)? else {
            return Ok(false);
        };
        journal.snapshot().map_err(str::to_owned)?;
        Ok(journal
            .active_identity
            .as_ref()
            .is_some_and(|claim| claim.native_reference.is_some())
            || journal.native_reference_claim.is_some())
    }

    /// Scans the worker journals of session `id` alone.
    ///
    /// Returns why the scan failed instead of an empty scan: a failed scan is
    /// no proof that the session never journaled. A session without a journal
    /// directory yields an empty scan. Only startup reconciliation
    /// ([`scan_all_worker_journals`]) and the upgrade preflight read every
    /// session's journals.
    pub(super) async fn session_journals(&self, id: &str) -> Result<WorkerJournalScan, String> {
        let Some(state_root) = self.inner.config.worker_state_root.clone() else {
            return Ok(WorkerJournalScan::default());
        };
        let session_id = id.to_owned();
        match tokio::task::spawn_blocking(move || scan_session_journals(&state_root, &session_id))
            .await
        {
            Ok(Ok(scan)) => Ok(scan),
            Ok(Err(error)) => {
                tracing::warn!(session_id = id, error = %error, "failed to scan durable worker journals");
                Err(format!("worker journals cannot be scanned: {error}"))
            }
            Err(error) => {
                tracing::warn!(session_id = id, error = %error, "durable worker journal scan task panicked");
                Err(format!("worker journal scan failed: {error}"))
            }
        }
    }

    /// Retires the job of a generation whose terminal journal proves it ended.
    ///
    /// Retirement acts on the service ID, which a replaced or rewritten job
    /// can hold, so the job is inspected first and retired only when it is
    /// provably the generation's ([`job_identity_mismatch`], with the worker's
    /// process identity when the caller has one). An absent job counts as
    /// retired; a raced or unreachable job, or a failed retirement, is logged
    /// and left [`Retirement::Pending`] for the background re-check; a job that
    /// is not the generation's is [`Retirement::Refused`] and never touched.
    /// With no generation or supervisor there is nothing to retire.
    pub(in crate::session) async fn retire_terminal_generation(
        &self,
        session_id: &str,
        generation: Option<&super::super::Generation>,
        lifecycle: Option<&Lifecycle<'_>>,
        worker: Option<Result<pohunek_platform::process::ProcessIdentity, String>>,
    ) -> Retirement {
        let (Some(generation), Some(lifecycle)) = (generation, lifecycle) else {
            return Retirement::Done;
        };
        match lifecycle.inspect(generation).await {
            Ok(None) => return Retirement::Done,
            Ok(Some(observation)) => {
                if let Some(detail) = crate::runtime::lifecycle::job_identity_mismatch(
                    &observation,
                    generation,
                    worker,
                ) {
                    tracing::warn!(
                        name: "session.terminal.retirement_refused",
                        session_id,
                        service_id = %generation.service_id(),
                        detail = %detail,
                        "the job is not the terminal generation's; it is not retired"
                    );
                    return Retirement::Refused;
                }
            }
            Err(error) => {
                tracing::warn!(
                    session_id,
                    service_id = %generation.service_id(),
                    error = %error,
                    "the terminal worker job cannot be inspected before its retirement"
                );
                return Retirement::Pending;
            }
        }
        match lifecycle.retire(generation).await {
            Ok(()) => Retirement::Done,
            Err(error) => {
                tracing::warn!(
                    session_id,
                    service_id = %generation.service_id(),
                    error = %error,
                    "failed to retire the terminal worker generation"
                );
                Retirement::Pending
            }
        }
    }

    /// Re-attempts the retirement of a terminal record's generation.
    ///
    /// Used by the supervision retry, with the session's lifecycle lock held,
    /// for a session whose terminal entry kept its generation's job. The
    /// generation is retired only while its journal still proves it terminal
    /// exactly as reconciliation did and no worker answers on the session's
    /// socket; the entry itself is never changed. Returns whether the session
    /// no longer needs a retry: incomplete evidence or a failed retirement
    /// keeps it pending, while evidence that proves nothing leaves the job to
    /// the next startup reconciliation.
    pub(in crate::session) async fn retry_terminal_retirement(
        &self,
        record: &SessionRecord,
    ) -> bool {
        // A malformed generation was already classified; nothing names a job.
        let Ok(Some(generation)) =
            super::super::Generation::from_record(&record.session_id, &record.runtime)
        else {
            return true;
        };
        let Ok(lifecycle) = self.lifecycle() else {
            return true;
        };
        match self.session_socket_evidence(record).await {
            SocketEvidence::Absent => {}
            SocketEvidence::Unknown(_) => return false,
            SocketEvidence::Worker(_) | SocketEvidence::Unusable(..) | SocketEvidence::Multiple => {
                return true;
            }
        }
        let Ok(scan) = self.session_journals(&record.session_id).await else {
            return false;
        };
        let scoped = scan.scoped_to(Some(&generation));
        let TerminalJournalClassification::Exact(evidence) =
            classify_terminal_journals(&scoped, record)
        else {
            tracing::warn!(
                session_id = %record.session_id,
                service_id = %generation.service_id(),
                "terminal generation is no longer proven by its journal; its job is left to the next reconciliation"
            );
            return true;
        };
        self.retire_terminal_generation(
            &record.session_id,
            Some(&generation),
            Some(&lifecycle),
            Some(evidence.worker().identity()),
        )
        .await
            != Retirement::Pending
    }

    /// Records the terminal outcome the journal proves; returns whether it was
    /// committed.
    pub(super) async fn import_terminal_journal(
        &self,
        mut record: SessionRecord,
        evidence: JournalEvidence,
    ) -> bool {
        let runtime_generation = record
            .info
            .runtime
            .as_ref()
            .map_or(protocol::RuntimeGeneration::new(1), |runtime| {
                runtime.runtime_generation
            });
        record.transaction = None;
        // An ended runtime has no background tasks left to report.
        record.info.background = None;
        let schema = self
            .record_hook_schema(&record, evidence.hook_schema.as_deref())
            .and_then(|schema| map_worker_subagents(&evidence.subagents, schema));
        match schema {
            Ok(subagents) => record.info.subagents = subagents,
            Err(reason) => {
                tracing::warn!(session_id = %record.session_id, reason, "rejected terminal worker subagent journal");
            }
        }
        match evidence.snapshot() {
            Ok(snapshot) => {
                let schema = self.record_hook_schema(&record, snapshot.hook_schema.as_deref());
                import_terminal_native_reference(&mut record, &snapshot, schema);
            }
            Err(reason) => {
                tracing::warn!(session_id = %record.session_id, reason, "unreadable terminal worker journal; its native reference is not imported");
            }
        }
        record.info.pid = evidence.child.as_ref().map_or(0, |child| child.pid);
        if let Some(cols) = evidence.cols {
            record.info.cols = cols;
        }
        if let Some(rows) = evidence.rows {
            record.info.rows = rows;
        }
        let stopped_by_intent = record.desired_state != DesiredState::Running;
        if let Some(outcome) = evidence.outcome {
            record.info.exit_code = outcome.exit_code;
            if outcome.output_forced_closed {
                super::super::note_output_force_closed(&mut record.info);
            }
            record.info.state = if stopped_by_intent {
                SessionState::Stopped
            } else if outcome.success && outcome.signal.is_none() {
                SessionState::Done
            } else {
                SessionState::Failed
            };
        } else {
            record.info.state = if stopped_by_intent {
                SessionState::Stopped
            } else {
                SessionState::Failed
            };
        }
        record.info.state_source = StateSource::Process;
        record.runtime.state = RuntimeState::Terminal;
        record.runtime.worker_id = Some(evidence.worker_id.clone());
        record
            .runtime
            .worker_instance_id
            .clone_from(&evidence.worker_instance_id);
        record.runtime.reason = None;
        record.info.runtime = Some(SessionRuntime {
            state: RuntimeState::Terminal,
            runtime_generation,
            worker_id: Some(evidence.worker_id),
            worker_instance_id: evidence.worker_instance_id,
            started_at: record
                .info
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.started_at.clone()),
            last_connected_at: None,
            loss_reason: None,
            exit: None,
            loss_cause: None,
            loss_detected_at: None,
            loss_group: None,
            generation_recorded: None,
        });
        self.insert_unavailable_record(record, RuntimeState::Terminal, "worker_journal_terminal")
            .await
    }

    /// Checks whether the marked processes of every runtime of `generation`
    /// are proven gone, the cleanup a stop requires before it can end.
    ///
    /// The sweep covers only runtimes the journals of the generation prove
    /// and never accepts unreadable-marker processes. Without a generation
    /// there is nothing to sweep.
    pub(super) async fn stop_cleanup(
        &self,
        session_id: &str,
        generation: Option<&super::super::Generation>,
    ) -> StopCleanup {
        if generation.is_none() {
            return StopCleanup::Confirmed;
        }
        match self
            .sweep_removed_runtimes(
                &SessionId(session_id.to_owned()),
                generation,
                None,
                UnconfirmedCleanup::Refuse,
                false,
            )
            .await
        {
            Ok(_accepted) => StopCleanup::Confirmed,
            Err(error) if error.code == SUPERVISION_UNAVAILABLE => {
                tracing::info!(
                    session_id,
                    error = %error,
                    "the stop cleanup sweep was deferred by the startup budget"
                );
                StopCleanup::Deferred
            }
            Err(error) => {
                tracing::warn!(
                    session_id,
                    error = %error,
                    "the stop waits for its cleanup to be confirmed"
                );
                StopCleanup::Unconfirmed
            }
        }
    }
}

/// Outcome of checking a stop's runtime cleanup before ending the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StopCleanup {
    /// Every runtime of the generation is proven gone.
    Confirmed,
    /// The startup budget ran out before the sweep finished.
    Deferred,
    /// Cleanup could not be confirmed for another reason.
    Unconfirmed,
}

impl StopCleanup {
    /// Pending runtime state and reason when the stop must wait for cleanup.
    pub(super) fn pending(self) -> Option<(RuntimeState, &'static str)> {
        match self {
            Self::Confirmed => None,
            Self::Deferred => Some((RuntimeState::Reconnecting, SUPERVISION_UNAVAILABLE)),
            Self::Unconfirmed => Some((RuntimeState::Conflict, SUPERVISION_AMBIGUOUS)),
        }
    }
}

/// Error returned when a removal sweep is deferred by the startup budget.
fn deferred_sweep_error(message: String) -> ProtocolError {
    ProtocolError::new(
        protocol::ErrorClass::Runtime,
        crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE,
        message,
        None,
    )
}
