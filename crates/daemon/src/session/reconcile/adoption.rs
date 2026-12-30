//! Startup adoption of live workers and record classification.
//
// The methods live in their own module so the reconciliation entry points
// stay reviewable; they are one impl block of `SessionRegistry`.

// Rust guideline compliant 2026-10-12

use super::{
    active_report_from_record, cancelled_initial_input, clear_active_identity, current_time_millis,
    deferred_drop_from_record, discover_runtime_slots, discovery_failure_entry, event,
    import_native_reference, import_terminal_native_reference, import_worker_background,
    import_worker_identities, import_worker_subagents, info_worker_id, initial_input_owner,
    inventory_reason, log_background_drops, mpsc, no_listener_on_socket, observed_worker,
    persisted_identity_mismatch, present_unavailable_record, recovery_not_advanced,
    reported_hook_schema, runtime_identity_conflict, snapshot_revision,
    terminalize_running_subagents, timestamp_now, uncommitted_create,
    validate_worker_identity_processes, warn_unavailable, watch, with_observed_worker, Arc,
    CancellationToken, ControlCode, DesiredState, DetectorConfig, DetectorConfigUpdate,
    DetectorInputs, DetectorScope, DiscoveredWorker, HashMap, HashSet, InspectSnapshot, LossCause,
    LossProof, Mutex, ObservedAgent, Path, ProbeFailure, ProfileRights, RescanSignal,
    ResumeSnapshot, RuntimeDefinition, RuntimeHandle, RuntimeInventoryEntry,
    RuntimeInventoryStatus, RuntimePhase, RuntimeState, RuntimeWatchIdentity, SessionEntry,
    SessionId, SessionInitialInput, SessionInitialInputDrop, SessionInitialInputState,
    SessionRecord, SessionRegistry, SessionRuntime, SessionState, StateSource, Unavailability,
    VecDeque, Worker, WorkerDiscovery, WorkerError, WorkerIdentityProjection, IDENTITY_MISMATCH,
    RUNTIME_IDENTITY_MISMATCH, SUPERVISION_UNAVAILABLE, UNREACHABLE_SOCKET, WORKER_CONNECT_RETRY,
    WORKER_GENERATION_NOT_ADVANCED,
};

impl SessionRegistry {
    /// Classifies the session's socket from the startup inventory.
    ///
    /// A socket nothing answers on (a crashed worker leaves its socket file
    /// behind) is no evidence either way; the supervisor and journal decide.
    pub(super) async fn inventory_state_for_slot(
        &self,
        slot: &str,
    ) -> Option<(RuntimeState, &'static str)> {
        self.inner
            .runtime_inventory
            .lock()
            .await
            .iter()
            .filter(|entry| entry.reason.as_deref() != Some(UNREACHABLE_SOCKET))
            .find(|entry| {
                entry.runtime_slot == slot
                    || entry
                        .claimed_session_id
                        .as_deref()
                        .is_some_and(|id| id == slot)
            })
            .map(|entry| match entry.status {
                RuntimeInventoryStatus::Incompatible => {
                    (RuntimeState::Incompatible, "worker_protocol_incompatible")
                }
                RuntimeInventoryStatus::Conflict
                | RuntimeInventoryStatus::IdentityMismatch
                | RuntimeInventoryStatus::Orphaned
                | RuntimeInventoryStatus::Unknown => (RuntimeState::Conflict, IDENTITY_MISMATCH),
                RuntimeInventoryStatus::Managed => {
                    (RuntimeState::Reconnecting, "worker_unavailable")
                }
            })
    }

    /// Reconciles `record` with the worker that answers on its socket.
    ///
    /// Returns whether the session needs the background re-check: its durable
    /// intent (removal, stop, or an abandoned create's settlement) is not
    /// finished yet.
    pub(super) async fn reconcile_record(
        &self,
        record: SessionRecord,
        candidate: Option<(Worker, InspectSnapshot)>,
        retry: bool,
    ) -> bool {
        let id = SessionId(record.session_id.clone());
        let Some((worker, snapshot)) = candidate else {
            return !self
                .insert_lost_record(record, "worker_unavailable", LossProof::Unproven, None)
                .await;
        };

        if runtime_identity_conflict(
            &record,
            snapshot.worker_id.as_str(),
            snapshot
                .worker_instance_id
                .as_ref()
                .map(pohunek_worker_protocol::WorkerInstanceId::as_str),
        ) {
            self.mark_pending(
                with_observed_worker(record, &snapshot),
                RuntimeState::Conflict,
                RUNTIME_IDENTITY_MISMATCH,
                retry,
            )
            .await;
            return true;
        }
        if recovery_not_advanced(&record, snapshot.worker_id.as_str()) {
            return !self
                .insert_lost_record(
                    record,
                    WORKER_GENERATION_NOT_ADVANCED,
                    LossProof::Unproven,
                    None,
                )
                .await;
        }

        if record.desired_state == DesiredState::Removed {
            return Box::pin(self.finish_reconciled_removal(worker, record, retry)).await;
        }

        // A worker still `Stopping` may own its PTY through the stop grace or
        // wait for its terminal journal commit, so a stop intent is replayed
        // there too; the replay returns only once the outcome is committed.
        let replays_stop = record.desired_state == DesiredState::Stopped
            && snapshot.phase == RuntimePhase::Stopping;
        if !replays_stop
            && !matches!(
                snapshot.phase,
                RuntimePhase::Running | RuntimePhase::Starting
            )
        {
            if uncommitted_create(&record) {
                // The worker only retains the final output of a create that
                // never committed; the session is settled without it. The
                // caller bound the worker to the record's generation.
                drop(worker);
                let generation =
                    super::super::Generation::from_record(&record.session_id, &record.runtime)
                        .ok()
                        .flatten();
                let lifecycle = self.lifecycle().ok();
                return self
                    .settle_ended_create(record, generation.as_ref(), lifecycle.as_ref(), retry)
                    .await;
            }
            let generation =
                super::super::Generation::from_record(&record.session_id, &record.runtime)
                    .ok()
                    .flatten();
            let exited = snapshot.phase == RuntimePhase::Exited;
            let imported = self.import_ended_worker(record, &snapshot).await;
            // The outcome is durable, so the worker that still serves its
            // exited runtime is released and its job retired.
            if imported && exited {
                self.acknowledge_committed_terminal(&id, worker, generation)
                    .await;
            }
            return !imported;
        }

        if record.desired_state == DesiredState::Stopped {
            return Box::pin(self.finish_reconciled_stop(&id, worker, record, retry)).await;
        }

        Box::pin(self.adopt_live_record(id, worker, record, snapshot, retry)).await
    }

    /// Records the outcome of an answering worker whose runtime is no longer
    /// live: `terminal` with its exit when it exited, `lost` otherwise, with
    /// its final subagent snapshot.
    pub(super) async fn import_ended_worker(
        &self,
        mut record: SessionRecord,
        snapshot: &InspectSnapshot,
    ) -> bool {
        let projected = InspectSnapshot {
            hook_schema: self.effective_hook_schema_id(&record, snapshot),
            ..snapshot.clone()
        };
        let snapshot = &projected;
        let state = if snapshot.phase == RuntimePhase::Exited {
            RuntimeState::Terminal
        } else {
            RuntimeState::Lost
        };
        match import_worker_subagents(snapshot) {
            Ok(subagents) if !subagents.is_empty() || record.info.subagents.is_empty() => {
                record.info.subagents = subagents;
            }
            Ok(_) => {}
            Err(reason) => {
                return self
                    .insert_unavailable_record(record, RuntimeState::Conflict, reason)
                    .await;
            }
        }
        terminalize_running_subagents(&mut record.info.subagents, current_time_millis());
        record.info.background = None;
        import_terminal_native_reference(
            &mut record,
            snapshot,
            reported_hook_schema(snapshot.hook_schema.as_deref()),
        );
        // An exited runtime has completed any stop it was asked for; a durable
        // stop intent decides the outcome even when the worker saw the root exit
        // before the stop request. A lost runtime proves nothing about its
        // transaction, so that one stays for the next reconciliation.
        let exited = snapshot.phase == RuntimePhase::Exited;
        if exited {
            record.transaction = None;
        }
        let stopped_by_intent = exited && record.desired_state != DesiredState::Running;
        if let Some(exit) = &snapshot.exit {
            record.info.exit_code = exit.code;
            record.info.state = if exit.stopped_by_user || stopped_by_intent {
                SessionState::Stopped
            } else if exit.code == Some(0) && exit.signal.is_none() {
                SessionState::Done
            } else {
                SessionState::Failed
            };
            record.info.state_source = StateSource::Process;
            if exit.output_forced_closed {
                super::super::note_output_force_closed(&mut record.info);
            }
        } else if exited {
            // The wire does not require an exit status with `Exited`.
            record.info.state = if stopped_by_intent {
                SessionState::Stopped
            } else {
                SessionState::Failed
            };
            record.info.state_source = StateSource::Process;
        }
        if state == RuntimeState::Lost {
            // The worker still answers: a `Stopping` or `Faulted` runtime may
            // still own processes, so nothing proves the session's end.
            self.insert_lost_record(record, "worker_runtime_terminal", LossProof::Unproven, None)
                .await
        } else {
            self.insert_unavailable_record(record, state, "worker_runtime_terminal")
                .await
        }
    }

    /// Connects every worker socket under the runtime root.
    ///
    /// Returns why the runtime root could not be enumerated instead of an
    /// empty result: a failed enumeration is no proof that a socket is absent.
    /// Each socket is bounded by the connect deadline; one that does not
    /// answer in time is reported as unresponsive rather than absent.
    pub(super) async fn discover_workers(
        &self,
        records: &[SessionRecord],
    ) -> Result<WorkerDiscovery, String> {
        let Some(runtime_root) = self.inner.config.worker_runtime_root.clone() else {
            return Ok(WorkerDiscovery::default());
        };
        let slots = match tokio::task::spawn_blocking(move || discover_runtime_slots(&runtime_root))
            .await
        {
            Ok(Ok(slots)) => slots,
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "failed to enumerate durable worker runtime root");
                return Err(format!("worker runtime root cannot be enumerated: {error}"));
            }
            Err(error) => {
                tracing::warn!(error = %error, "durable worker discovery task panicked");
                return Err(format!("worker runtime root discovery failed: {error}"));
            }
        };

        let mut candidates = Vec::new();
        let mut inventory = Vec::new();
        let mut unresponsive = HashMap::new();
        for (slot, socket) in slots {
            match self.connect_and_inspect(&socket).await {
                Ok((worker, snapshot)) => candidates.push(DiscoveredWorker {
                    slot,
                    worker,
                    snapshot,
                }),
                Err(ProbeFailure::Failed(error)) => {
                    // A refused or vanished endpoint is no identity evidence:
                    // supervisor and journal proof decide the session, so no
                    // contradictory inventory entry exists. Other failures
                    // (unreadable or unowned path, real protocol/identity
                    // mismatch) still quarantine.
                    if no_listener_on_socket(&error) {
                        tracing::debug!(slot = %slot, error = %error, "no durable worker listens");
                    } else {
                        inventory.push(discovery_failure_entry(slot, &error));
                    }
                }
                // Nothing proves who answers there, so the slot is not
                // inventoried; the session it names stays pending.
                Err(ProbeFailure::Unresponsive(detail)) => {
                    unresponsive.insert(slot, detail);
                }
            }
        }

        let logical: HashMap<&str, &SessionRecord> = records
            .iter()
            .map(|record| (record.session_id.as_str(), record))
            .collect();
        let mut claim_counts = HashMap::<String, usize>::new();
        for candidate in &candidates {
            *claim_counts
                .entry(candidate.snapshot.session_id.to_string())
                .or_default() += 1;
        }

        let mut grouped = HashMap::<String, Vec<DiscoveredWorker>>::new();
        let mut refused = HashMap::new();
        for candidate in candidates {
            let claimed = candidate.snapshot.session_id.to_string();
            let record = logical.get(claimed.as_str()).copied();
            let status = if candidate.slot != claimed {
                RuntimeInventoryStatus::IdentityMismatch
            } else if claim_counts.get(&claimed).copied().unwrap_or_default() > 1 {
                RuntimeInventoryStatus::Conflict
            } else if let Some(record) = record {
                if persisted_identity_mismatch(record, &candidate.snapshot) {
                    RuntimeInventoryStatus::IdentityMismatch
                } else {
                    RuntimeInventoryStatus::Managed
                }
            } else {
                RuntimeInventoryStatus::Orphaned
            };
            let reason = inventory_reason(status);
            inventory.push(RuntimeInventoryEntry {
                runtime_slot: candidate.slot.clone(),
                claimed_session_id: Some(claimed.clone()),
                worker_id: Some(candidate.snapshot.worker_id.to_string()),
                worker_instance_id: candidate
                    .snapshot
                    .worker_instance_id
                    .as_ref()
                    .map(ToString::to_string),
                status,
                reason,
            });
            if status == RuntimeInventoryStatus::Managed {
                grouped.entry(claimed).or_default().push(candidate);
            } else if let Some(worker) = observed_worker(&candidate.snapshot) {
                refused.insert(candidate.slot, worker);
            }
        }
        inventory.sort_by(|left, right| left.runtime_slot.cmp(&right.runtime_slot));
        Ok(WorkerDiscovery {
            workers: grouped,
            inventory,
            unresponsive,
            refused,
        })
    }

    /// Connects a discovered worker socket and inspects its worker.
    ///
    /// Negotiation, controller acquisition (including waiting out a previous
    /// daemon's lease), and the inspection share one absolute deadline of
    /// `worker_connect_deadline`, so a socket that accepts and then stops
    /// answering cannot stall reconciliation or the lifecycle lock its caller
    /// holds.
    pub(super) async fn connect_and_inspect(
        &self,
        socket_path: &Path,
    ) -> Result<(Worker, InspectSnapshot), ProbeFailure> {
        let deadline = tokio::time::Instant::now() + self.inner.config.worker_connect_deadline;
        let worker = self
            .connect_discovered_worker(socket_path, deadline)
            .await?;
        match tokio::time::timeout_at(deadline, worker.inspect()).await {
            Ok(Ok(snapshot)) => Ok((worker, snapshot)),
            Ok(Err(error)) => Err(ProbeFailure::Failed(error)),
            Err(_elapsed) => Err(self.unresponsive(socket_path)),
        }
    }

    /// Connects a discovered worker socket before `deadline`.
    ///
    /// A `ControllerBusy` rejection is retried until `deadline`; when the
    /// deadline cuts a retry short, that rejection is the result.
    pub(super) async fn connect_discovered_worker(
        &self,
        socket_path: &Path,
        deadline: tokio::time::Instant,
    ) -> Result<Worker, ProbeFailure> {
        let mut busy = None;
        loop {
            let attempt = tokio::time::timeout_at(
                deadline,
                Worker::connect_discovered_via(
                    self.worker_dialer().clone(),
                    socket_path,
                    self.daemon_instance_id(),
                ),
            )
            .await
            .inspect(|connected| {
                if let Ok(worker) = connected {
                    worker.set_exchange_deadlines(self.inner.config.worker_exchange_deadlines);
                }
            });
            match attempt {
                Ok(Ok(worker)) => return Ok(worker),
                Ok(Err(
                    error @ WorkerError::Rejected {
                        code: ControlCode::ControllerBusy,
                        ..
                    },
                )) => {
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(ProbeFailure::Failed(error));
                    }
                    tracing::debug!(
                        path = %socket_path.display(),
                        error = %error,
                        "waiting for the previous daemon discovery lease to close"
                    );
                    busy = Some(error);
                    tokio::time::sleep(WORKER_CONNECT_RETRY.min(deadline - now)).await;
                }
                Ok(Err(error)) => return Err(ProbeFailure::Failed(error)),
                Err(_elapsed) => {
                    return Err(
                        busy.map_or_else(|| self.unresponsive(socket_path), ProbeFailure::Failed)
                    );
                }
            }
        }
    }

    /// Reports a worker socket that did not answer within the deadline.
    pub(super) fn unresponsive(&self, socket_path: &Path) -> ProbeFailure {
        let deadline = self.inner.config.worker_connect_deadline;
        tracing::warn!(
            path = %socket_path.display(),
            deadline_ms = deadline.as_millis(),
            "durable worker socket did not answer before the connect deadline; nothing is touched"
        );
        ProbeFailure::Unresponsive(format!(
            "worker socket did not answer within {}ms",
            deadline.as_millis()
        ))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "worker adoption reconstructs one complete observer-backed session entry"
    )]
    /// Adopts the live `worker` as the session's runtime.
    ///
    /// Returns whether the session needs the background re-check: a worker
    /// that answers but cannot be adopted leaves the session `Conflict`, and
    /// the re-check classifies it from fresh evidence once the worker or its
    /// job is gone.
    pub(in crate::session) async fn adopt_live_record(
        &self,
        id: SessionId,
        worker: Worker,
        mut record: SessionRecord,
        snapshot: pohunek_worker_protocol::InspectSnapshot,
        retry: bool,
    ) -> bool {
        let snapshot = InspectSnapshot {
            hook_schema: self.effective_hook_schema_id(&record, &snapshot),
            ..snapshot
        };
        let native_recovery = record.transaction.as_ref().and_then(|transaction| {
            (transaction.kind == crate::store::TransactionKind::Recover)
                .then(|| transaction.previous_worker_instance_id.clone())
        });
        let worker_process = snapshot.worker_process;
        let Some(child) = snapshot.child_process else {
            return !self
                .insert_lost_record(
                    record,
                    "worker_child_missing",
                    // A worker still `Starting` has not spawned its child yet.
                    if snapshot.phase == RuntimePhase::Starting {
                        LossProof::Unproven
                    } else {
                        LossProof::Ended
                    },
                    None,
                )
                .await;
        };
        let job = match super::super::Generation::from_record(&record.session_id, &record.runtime) {
            Ok(job) => job,
            Err(error) => {
                return !self
                    .insert_unavailable_record(record, RuntimeState::Conflict, error.code.as_str())
                    .await;
            }
        };
        let mut retry_identity = false;
        let mut root_missing_during_drain = false;
        if snapshot.launch_identity.is_some() || snapshot.active_identity.is_some() {
            if let Err(failure) =
                validate_worker_identity_processes(&*self.inner.inspector, &snapshot)
            {
                let (reason, retryable) = failure.reason_and_retryability();
                if failure.is_missing_root() {
                    tracing::debug!(
                        session_id = %id.0,
                        reason,
                        "preserving durable identity while an adopted worker drains its PTY"
                    );
                    root_missing_during_drain = true;
                } else if retryable {
                    tracing::debug!(
                        session_id = %id.0,
                        reason,
                        "deferring startup worker identity validation"
                    );
                    retry_identity = true;
                } else {
                    self.mark_pending(record, RuntimeState::Conflict, reason, retry)
                        .await;
                    return true;
                }
            }
        }
        import_native_reference(&mut record, &snapshot);
        let identity_applied = !(root_missing_during_drain || retry_identity);
        let adopted_fence = identity_applied
            .then(|| snapshot_revision(&snapshot))
            .flatten();
        let identity_projection = if identity_applied {
            match import_worker_identities(&mut record, &snapshot) {
                Ok(mut projection) => {
                    let pin = record
                        .recovery
                        .as_ref()
                        .map(|binding| binding.launch_binding.clone())
                        .unwrap_or_default();
                    let pinned = self
                        .inner
                        .profiles
                        .runtimes()
                        .pinned_definition(&record.info.agent_base, &pin);
                    self.relabel_forwarded_identity(
                        &mut record,
                        &mut projection,
                        &snapshot,
                        pinned.as_ref(),
                    );
                    projection
                }
                Err(reason) => {
                    self.mark_pending(record, RuntimeState::Conflict, reason, retry)
                        .await;
                    return true;
                }
            }
        } else {
            clear_active_identity(&mut record);
            WorkerIdentityProjection::unreported()
        };
        record.info.subagents = match import_worker_subagents(&snapshot) {
            Ok(subagents) => subagents,
            Err(reason) => {
                self.mark_pending(record, RuntimeState::Conflict, reason, retry)
                    .await;
                return true;
            }
        };
        // A rejected background keeps the record's own snapshot, so a reconciled
        // record never shows a snapshot the worker did not validate.
        match import_worker_background(&snapshot) {
            Ok((background, drops)) => {
                log_background_drops(&id, drops);
                record.info.background = background;
            }
            Err(reason) => {
                tracing::warn!(session_id = %id.0, reason, "rejected worker background snapshot");
            }
        }
        let active_agent = identity_projection
            .active
            .or_else(|| active_report_from_record(&record));
        let detector_output = match self.open_detector_output(&worker, &id).await {
            Ok(output) => output,
            Err(error) => {
                return !self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Reconnecting,
                        error.code.as_str(),
                    )
                    .await;
            }
        };
        let now = timestamp_now();
        let worker_instance_id = snapshot
            .worker_instance_id
            .as_ref()
            .map(ToString::to_string);
        let runtime_generation = record
            .info
            .runtime
            .as_ref()
            .map_or(protocol::RuntimeGeneration::new(1), |runtime| {
                runtime.runtime_generation
            });
        record.info.pid = child.pid;
        if let Some(dimensions) = snapshot.dimensions {
            record.info.cols = dimensions.columns();
            record.info.rows = dimensions.rows();
        }
        record.info.state = SessionState::Running;
        record.info.ended_at = None;
        record.info.state_source = StateSource::Process;
        record.info.runtime = Some(SessionRuntime {
            state: RuntimeState::Live,
            runtime_generation,
            worker_id: Some(snapshot.worker_id.to_string()),
            worker_instance_id: worker_instance_id.clone(),
            started_at: record
                .info
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.started_at.clone())
                .or_else(|| Some(record.info.created_at.clone())),
            last_connected_at: Some(now.clone()),
            loss_reason: None,
            exit: None,
            loss_cause: None,
            loss_detected_at: None,
            loss_group: None,
            generation_recorded: None,
        });
        record.info.updated_at = now;
        // A deferred marker of a kept create means the restarted daemon no
        // longer holds the prompt text: the adopted live entry records the
        // drop reason, never the text.
        let adopted_deferred_drop = deferred_drop_from_record(&record);
        record.transaction = None;
        record.runtime.state = RuntimeState::Live;
        record.runtime.worker_id = Some(snapshot.worker_id.to_string());
        record.runtime.worker_instance_id = worker_instance_id;
        record.runtime.reason = None;

        let recovery = record.recovery.clone();
        let input_rules = recovery.as_ref().map_or_else(
            || {
                super::super::input_rules_for_agent(
                    self.inner.profiles.runtimes(),
                    &record.info.agent_base,
                    &self.inner.config,
                )
            },
            |binding| {
                crate::agent::recovered_input_rules(
                    self.inner.profiles.runtimes(),
                    &binding.agent_base,
                    &binding.launch_binding,
                    binding.input_rules,
                )
            },
        );
        let snapshot = recovery
            .as_ref()
            .map_or_else(ResumeSnapshot::empty, ResumeSnapshot::from_binding);
        let pin = recovery
            .as_ref()
            .map(|binding| binding.launch_binding.clone())
            .unwrap_or_default();
        let manifest_override = match self
            .inner
            .profiles
            .runtimes()
            .definition_for_pin(&record.info.agent_base, &pin)
        {
            Ok(pinned) => self
                .inner
                .profiles
                .resolve_agent_pinned(&record.info.agent, &pinned),
            Err(_unresolved) => self.inner.profiles.resolve_agent(&record.info.agent),
        }
        .ok()
        .and_then(|resolved| resolved.profile.and_then(|profile| profile.manifest));
        let mut default_detector_config = DetectorConfig::for_pinned(
            self.inner.profiles.runtimes(),
            &record.info.agent_base,
            &pin,
            manifest_override,
        );
        let pinned = self
            .inner
            .profiles
            .runtimes()
            .pinned_definition(&record.info.agent_base, &pin);
        // The launch name is not stored: a reconciled session takes its
        // current name, which is the launch name unless it was renamed since.
        let launch_name =
            super::super::launch_input::launch_name(pinned.as_deref(), record.info.name.as_deref());
        default_detector_config.launch_name.clone_from(&launch_name);
        // The release is not stored. Every launch the package accepted ran at or
        // above its minimum, so that bound stands in for the release: a gate
        // whose `authority_from` is at or below the minimum is open, and the
        // records stay authoritative across a daemon restart.
        // The bound is used only when it opens the gate: a lower bound below
        // `authority_from` would report a release the session may not run.
        let runtime_version = pinned
            .as_deref()
            .and_then(RuntimeDefinition::version_probe_policy)
            .map(package::version_probe::VersionProbePolicy::min)
            .filter(|bound| {
                crate::detect::AuthorityGate::evaluate(
                    default_detector_config.manifest.as_deref(),
                    Some(bound.clone()),
                    false,
                )
                .open
            });
        default_detector_config.runtime_version = runtime_version.clone();
        let probe_answered_at_reattach = default_detector_config.answers_program_status_probe();
        let mut restored_detector_config = self
            .active_agent_detector_config(&record.info, pinned.as_ref(), active_agent.as_ref())
            .unwrap_or_else(|| default_detector_config.clone());
        if super::super::program_status_app(&restored_detector_config)
            == super::super::program_status_app(&default_detector_config)
        {
            restored_detector_config.runtime_version = runtime_version.clone();
        } else {
            restored_detector_config.gate_waived =
                super::super::program_status_app(&restored_detector_config).is_some();
        }
        restored_detector_config
            .launch_name
            .clone_from(&launch_name);
        let detector_cancel = self.background_token();
        let procwatch_cancel = self.background_token();
        let runtime_watch_cancel = self.background_token();
        let procwatch_rescan = RescanSignal::new(self.inner.settle.gate(&id));
        let (detector_resize, detector_resize_rx) =
            watch::channel((record.info.rows, record.info.cols));
        let (detector_config, detector_config_rx) = watch::channel(DetectorConfigUpdate {
            generation: 0,
            config: self.apply_detector_startup_grace(restored_detector_config),
        });
        let (detector_preview, detector_preview_rx) = mpsc::channel(1);
        let (input_ready_tx, input_ready) = watch::channel(false);
        let mut info = record.info.clone();
        info.custody = Box::pin(self.record_custody_view(&record)).await;
        if adopted_deferred_drop.is_some() {
            info.initial_input = Some(SessionInitialInput {
                state: SessionInitialInputState::Dropped,
                reason: Some(SessionInitialInputDrop::DaemonRestart),
            });
        }
        let entry = SessionEntry {
            info: info.clone(),
            activity_revision: 0,
            entry_incarnation: super::super::next_entry_incarnation(),
            agent_incarnation: 0,
            activity_evidence: VecDeque::new(),
            hook_agent_error: None,
            prompt_acceptances: VecDeque::new(),
            prompt_sequence_seen: None,
            input_gate: Arc::new(Mutex::new(())),
            identity_commit: Arc::new(Mutex::new(())),
            // The snapshot's identity state was applied above, so its revision
            // is the newest this entry has committed.
            identity_fence: adopted_fence,
            #[cfg(feature = "test-util")]
            detection_startup_grace: self.inner.config.detection_startup_grace,
            identity_observed: None,
            pending_activity: None,
            pending_release: None,
            displaced_pending: Vec::new(),
            not_durable_logged: HashSet::new(),
            runtime: RuntimeHandle::Worker(worker.clone()),
            job,
            generation_malformed: false,
            desired_state: DesiredState::Running,
            detector_cancel: detector_cancel.clone(),
            detector_resize,
            detector_config,
            detector_preview,
            input_ready,
            initial_input_done: cancelled_initial_input(),
            default_detector_config,
            launch_name,
            runtime_version,
            hook_spoke: None,
            probe_answered: probe_answered_at_reattach,
            pinned,
            procwatch_cancel: procwatch_cancel.clone(),
            runtime_watch_cancel: runtime_watch_cancel.clone(),
            procwatch_rescan: Arc::clone(&procwatch_rescan),
            procwatch_scan: Arc::new(Mutex::new(())),
            stopping: false,
            stop_transaction_id: None,
            input_rules,
            snapshot,
            active_agent: active_agent.clone(),
            foreground_process_group: None,
            last_agent_report: active_agent,
            last_native_report: record.native_identity_ordering.clone(),
            observed_agents: Vec::<ObservedAgent>::new(),
            bound_reporter: None,
            cwd_observed_at: crate::time::now(),
            reference_launch: None,
            initial_input_owner: initial_input_owner(&record),
            deferred_initial_input: adopted_deferred_drop
                .or_else(|| deferred_drop_from_record(&record)),
            // A note of a relaunch is live-only state of this daemon run, so an
            // entry restored from a record never carries one.
            recovery_note: None,
            create_request: record.create_request.clone(),
            root_process: Some(crate::procwatch::ProcessIdentity {
                pid: child.pid,
                start_identity: crate::procwatch::StartIdentity::new(child.start_identity),
            }),
            worker_root: Some(crate::procwatch::ProcessIdentity {
                pid: worker_process.pid,
                start_identity: crate::procwatch::StartIdentity::new(worker_process.start_identity),
            }),
            recorded_worker: super::super::RecordedWorker::Unrecorded,
            custody: record.custody.clone(),
            launch_rights: record
                .launch_rights
                .as_ref()
                .map(|held| Box::new(ProfileRights::from_record(held))),
        };
        let listed = record.clone();
        // Boxed so the entry does not widen the futures of the callers.
        match Box::pin(self.write_record_and_install(&id, record, entry)).await {
            Ok(metadata) => info.metadata = metadata,
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to commit reconciled worker");
                Box::pin(self.list_pending(&listed)).await;
                return true;
            }
        }
        let expected = RuntimeWatchIdentity::from_info(&info)
            .expect("reconciled live runtime has a complete watcher identity");
        self.spawn_detector(DetectorInputs {
            scope: DetectorScope {
                id: id.clone(),
                runtime: expected.clone(),
            },
            output: detector_output,
            initial_size: (info.rows, info.cols),
            cancel: detector_cancel,
            resize: detector_resize_rx,
            config: detector_config_rx,
            preview: detector_preview_rx,
            input_ready: input_ready_tx,
            initial_input_done: cancelled_initial_input(),
        });
        if root_missing_during_drain {
            // No scan loop serves this entry, so its requests are not counted.
            procwatch_rescan.gate().close();
        } else {
            self.spawn_procwatch(
                id.clone(),
                expected.clone(),
                crate::procwatch::ProcessIdentity {
                    pid: child.pid,
                    start_identity: crate::procwatch::StartIdentity::new(child.start_identity),
                },
                procwatch_cancel,
                procwatch_rescan,
            );
        }
        self.rewatch_adopted_start(&id);
        self.spawn_worker_exit_watcher(id, worker, expected, runtime_watch_cancel);
        if let Some(previous_worker_instance_id) = native_recovery {
            self.emit_native_recovered(&info, previous_worker_instance_id);
        } else {
            self.emit(event::SESSION_RUNTIME_RECONNECTED, &info);
        }
        false
    }

    /// Persists `record` as classified `state` for `reason`, shows it, and
    /// announces it.
    ///
    /// Logs the classification's one WARN ([`warn_unavailable`]) once it is
    /// applied.
    ///
    /// Returns whether the classification was committed. A failed write
    /// changes nothing the registry shows, except that a session without an
    /// entry is listed as `runtime_supervision_unavailable` in memory, so it
    /// is never absent from the registry; the caller keeps the session
    /// pending for the re-check.
    #[must_use = "an uncommitted classification must keep the session pending"]
    pub(in crate::session) async fn insert_unavailable_record(
        &self,
        record: SessionRecord,
        state: RuntimeState,
        reason: &str,
    ) -> bool {
        Box::pin(self.insert_classified_record(record, Unavailability::other(state), reason)).await
    }

    /// [`Self::insert_unavailable_record`] for a `Lost` runtime, with what the
    /// caller proved about its end.
    #[must_use = "an uncommitted classification must keep the session pending"]
    pub(super) async fn insert_lost_record(
        &self,
        record: SessionRecord,
        reason: &str,
        proof: LossProof,
        exit: Option<protocol::RuntimeExit>,
    ) -> bool {
        Box::pin(self.insert_classified_record(record, Unavailability::lost(proof, exit), reason))
            .await
    }

    /// [`Self::insert_lost_record`] for a worker generation proven ended,
    /// with the journal's explanation of a loss that has no manager verdict.
    #[must_use = "an uncommitted classification must keep the session pending"]
    pub(super) async fn insert_ended_record(
        &self,
        record: SessionRecord,
        reason: &str,
        proof: LossProof,
        exit: Option<protocol::RuntimeExit>,
        loss_cause: Option<LossCause>,
    ) -> bool {
        let classification = Unavailability::lost(proof, exit).with_loss_cause(loss_cause);
        Box::pin(self.insert_classified_record(record, classification, reason)).await
    }

    #[must_use = "an uncommitted classification must keep the session pending"]
    pub(super) async fn insert_classified_record(
        &self,
        record: SessionRecord,
        classification: Unavailability,
        reason: &str,
    ) -> bool {
        let state = classification.state();
        let id = SessionId(record.session_id.clone());
        let stored_runtime = record.info.runtime.clone();
        let stored_state = record.info.state;
        let (classified, entry) = self.unavailable_entry(record.clone(), &classification, reason);
        // Boxed so the entry does not widen the futures of the callers.
        let entry = Box::new(entry);
        let mut info = entry.published_info();
        // A placeholder that already logged this very classification does not
        // log it again once the write succeeds.
        let logged = self
            .inner
            .unpersisted_classifications
            .lock()
            .expect("unpersisted classifications are never poisoned")
            .get(&id.0)
            .is_some_and(|(shown, shown_reason)| *shown == state && shown_reason == reason);
        let had_background = self
            .inner
            .sessions
            .write()
            .await
            .get(&id)
            .is_some_and(|current| current.info.background.is_some());
        // Boxed so the entry does not widen the futures of the callers.
        match Box::pin(self.write_record_and_install(&id, classified, *entry)).await {
            Ok(metadata) => info.metadata = metadata,
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to persist runtime classification");
                Box::pin(self.list_pending(&record)).await;
                return false;
            }
        }
        if !logged {
            warn_unavailable(&id.0, info_worker_id(&info), state, reason, "");
        }
        let event_name = match state {
            RuntimeState::Conflict => event::SESSION_RUNTIME_CONFLICT,
            RuntimeState::Lost | RuntimeState::Incompatible => event::SESSION_RUNTIME_LOST,
            RuntimeState::Starting
            | RuntimeState::Live
            | RuntimeState::Reconnecting
            | RuntimeState::Terminal
            | RuntimeState::Unknown => event::SESSION_UPDATED,
        };
        // A record that was lost in the same generation and state is loaded
        // unchanged at every start: a baseline, not a new loss. Any other
        // change, including the proof of a stored unproven loss, is a live
        // event whose dedupe the notification projector decides.
        let loaded_unchanged = stored_runtime
            .as_ref()
            .zip(info.runtime.as_ref())
            .is_some_and(|(stored, current)| {
                stored.state == RuntimeState::Lost
                    && current.state == RuntimeState::Lost
                    && stored.runtime_generation == current.runtime_generation
            })
            && stored_state == info.state;
        if loaded_unchanged {
            self.emit_replayed(event_name, &info);
        } else {
            self.emit(event_name, &info);
        }
        if had_background {
            self.emit_background_state(&info);
        }
        true
    }

    /// Lists a session without an entry as `runtime_supervision_unavailable`
    /// in memory, so a classification that could not be committed never
    /// leaves it absent from the registry and the re-check finds it.
    pub(super) async fn list_pending(&self, record: &SessionRecord) {
        let id = SessionId(record.session_id.clone());
        if self.inner.sessions.write().await.contains_key(&id) {
            return;
        }
        let (_, placeholder) = self.unavailable_entry(
            record.clone(),
            &Unavailability::other(RuntimeState::Reconnecting),
            SUPERVISION_UNAVAILABLE,
        );
        let info = placeholder.info.clone();
        let shown = (
            RuntimeState::Reconnecting,
            SUPERVISION_UNAVAILABLE.to_owned(),
        );
        if !self
            .install_placeholder_entry(&id, placeholder, shown)
            .await
        {
            return;
        }
        warn_unavailable(
            &id.0,
            info_worker_id(&info),
            RuntimeState::Reconnecting,
            SUPERVISION_UNAVAILABLE,
            "",
        );
    }

    /// Whether the classification of `id` is shown only by a placeholder.
    pub(super) fn classification_unpersisted(&self, id: &str) -> bool {
        self.inner
            .unpersisted_classifications
            .lock()
            .expect("unpersisted classifications are never poisoned")
            .contains_key(id)
    }

    /// Classifies `record` as `state` for `reason` and builds the in-memory
    /// entry that shows it, returning the classified record with it.
    ///
    /// A kept create whose worker is gone keeps no marker behind: a deferred
    /// marker loses its prompt text on a restart and a
    /// delivering marker is finished with the worker.
    #[expect(
        clippy::too_many_lines,
        reason = "one struct literal initializes every entry field"
    )]
    pub(in crate::session) fn unavailable_entry(
        &self,
        record: SessionRecord,
        classification: &Unavailability,
        reason: &str,
    ) -> (SessionRecord, SessionEntry) {
        // A deferred marker of a kept create means the restarted daemon no
        // longer holds the prompt text: the entry records the drop reason
        // never the text. Read before the marker is
        // settled below: the classified record keeps no create marker
        // behind, or a later reconcile would replay the drop from the old
        // record as a rollback.
        let deferred_initial_input = deferred_drop_from_record(&record);
        // The marker of a kept create is settled by the classification: a
        // deferred marker loses its prompt text when the daemon restarts
        // and a delivering marker is finished once
        // the worker is gone. Keeping either would replay the drop or the
        // rollback on every reconcile while the entry claims a reason.
        let mut record = record;
        if record.transaction.as_ref().is_some_and(|transaction| {
            transaction.is_initial_input() || transaction.is_deferred_initial_input()
        }) {
            record.transaction = None;
        }
        let state = classification.state();
        let now = timestamp_now();
        let was_lost = record
            .info
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.state == RuntimeState::Lost);
        let runtime = record.info.runtime.get_or_insert(SessionRuntime {
            state,
            runtime_generation: protocol::RuntimeGeneration::new(1),
            worker_id: record.runtime.worker_id.clone(),
            worker_instance_id: record.runtime.worker_instance_id.clone(),
            started_at: None,
            last_connected_at: None,
            loss_reason: Some(reason.to_owned()),
            exit: None,
            loss_cause: None,
            loss_detected_at: None,
            loss_group: None,
            generation_recorded: None,
        });
        classification.apply_exit(runtime);
        self.inner.loss_groups.stamp(runtime, state, was_lost, &now);
        runtime.state = state;
        runtime.loss_reason = (state != RuntimeState::Terminal).then(|| reason.to_owned());
        record.runtime.state = state;
        record.runtime.reason.clone_from(&runtime.loss_reason);
        present_unavailable_record(&mut record, classification);
        super::super::settle_ended_at(&mut record.info, &now);
        record.info.updated_at = now;
        let recovery = record.recovery.clone();
        let input_rules = recovery.as_ref().map_or_else(
            || {
                super::super::input_rules_for_agent(
                    self.inner.profiles.runtimes(),
                    &record.info.agent_base,
                    &self.inner.config,
                )
            },
            |binding| {
                crate::agent::recovered_input_rules(
                    self.inner.profiles.runtimes(),
                    &binding.agent_base,
                    &binding.launch_binding,
                    binding.input_rules,
                )
            },
        );
        let relaunch = recovery
            .as_ref()
            .map_or_else(ResumeSnapshot::empty, ResumeSnapshot::from_binding);
        let pin = recovery
            .as_ref()
            .map(|binding| binding.launch_binding.clone())
            .unwrap_or_default();
        let default_detector_config = DetectorConfig::for_pinned(
            self.inner.profiles.runtimes(),
            &record.info.agent_base,
            &pin,
            None,
        );
        let (detector_resize, _) = watch::channel((record.info.rows, record.info.cols));
        let (detector_config, _) = watch::channel(DetectorConfigUpdate {
            generation: 0,
            config: self.apply_detector_startup_grace(default_detector_config.clone()),
        });
        let (detector_preview, _) = mpsc::channel::<super::super::DetectionPreviewRequest>(1);
        let (_, input_ready) = watch::channel(false);
        let mut info = record.info.clone();
        // The move step is filled in once the move records are read.
        info.custody = record
            .custody
            .as_ref()
            .map(|custody| Box::new(super::super::custody::view(custody, None, false)));
        info.initial_input = None;
        let recorded_generation =
            super::super::Generation::from_record(&record.session_id, &record.runtime);
        // The boot is read once so the worker-root placement and the
        // other-boot judgement cannot disagree within one restore.
        let recorded =
            super::super::recorded_worker_process(&record, self.current_boot_id().as_deref());
        let entry = SessionEntry {
            info,
            activity_revision: 0,
            entry_incarnation: super::super::next_entry_incarnation(),
            agent_incarnation: 0,
            activity_evidence: VecDeque::new(),
            hook_agent_error: None,
            prompt_acceptances: VecDeque::new(),
            prompt_sequence_seen: None,
            input_gate: Arc::new(Mutex::new(())),
            identity_commit: Arc::new(Mutex::new(())),
            identity_fence: None,
            #[cfg(feature = "test-util")]
            detection_startup_grace: self.inner.config.detection_startup_grace,
            identity_observed: None,
            pending_activity: None,
            pending_release: None,
            displaced_pending: Vec::new(),
            not_durable_logged: HashSet::new(),
            runtime: RuntimeHandle::Unavailable(state),
            // A malformed job reference is not adoptable evidence; the runtime is
            // already classified unavailable, so the entry keeps no job.
            job: recorded_generation.clone().ok().flatten(),
            generation_malformed: recorded_generation.is_err(),
            desired_state: record.desired_state,
            detector_cancel: CancellationToken::new(),
            detector_resize,
            detector_config,
            detector_preview,
            input_ready,
            initial_input_done: cancelled_initial_input(),
            default_detector_config,
            launch_name: None,
            runtime_version: None,
            hook_spoke: None,
            probe_answered: false,
            pinned: self
                .inner
                .profiles
                .runtimes()
                .pinned_definition(&record.info.agent_base, &pin),
            procwatch_cancel: CancellationToken::new(),
            runtime_watch_cancel: CancellationToken::new(),
            procwatch_rescan: RescanSignal::detached(self.inner.settle.gate(&record.info.id)),
            procwatch_scan: Arc::new(Mutex::new(())),
            stopping: false,
            stop_transaction_id: None,
            input_rules,
            snapshot: relaunch,
            active_agent: None,
            foreground_process_group: None,
            last_agent_report: None,
            last_native_report: record.native_identity_ordering.clone(),
            observed_agents: Vec::new(),
            bound_reporter: None,
            cwd_observed_at: crate::time::now(),
            reference_launch: None,
            initial_input_owner: initial_input_owner(&record),
            deferred_initial_input,
            recovery_note: None,
            create_request: record.create_request.clone(),
            root_process: None,
            worker_root: match recorded {
                super::super::RecordedProcess::Current(worker_root) => worker_root,
                super::super::RecordedProcess::OtherBoot
                | super::super::RecordedProcess::BootUnknown => None,
            },
            recorded_worker: match recorded {
                // An unreadable boot identity leaves the entry unrecorded:
                // the session is unverified until the runtime is settled
                // (reattached or lost), so a transient read error cannot
                // keep owner rights.
                super::super::RecordedProcess::Current(_)
                | super::super::RecordedProcess::BootUnknown => {
                    super::super::RecordedWorker::Unrecorded
                }
                super::super::RecordedProcess::OtherBoot => super::super::RecordedWorker::OtherBoot,
            },
            custody: record.custody.clone(),
            launch_rights: record
                .launch_rights
                .as_ref()
                .map(|held| Box::new(ProfileRights::from_record(held))),
        };
        (record, entry)
    }

    /// Replays the durable stop intent of `record` through its answering
    /// worker.
    ///
    /// Only a stop that returns the runtime's terminal outcome proves the PTY
    /// ended; the record is then committed `stopped`. A stop without an
    /// outcome or a failed stop keeps the session
    /// `runtime_supervision_unavailable` with its intent and returns `true`
    /// for the background re-check, which reconnects the worker and replays
    /// the stop again.
    pub(super) async fn finish_reconciled_stop(
        &self,
        id: &SessionId,
        worker: Worker,
        record: SessionRecord,
        retry: bool,
    ) -> bool {
        let transaction_id = record
            .transaction
            .as_ref()
            .map_or_else(|| format!("stop-reconcile-{}", id.0), |tx| tx.id.clone());
        let transaction = match pohunek_worker_protocol::TransactionId::new(transaction_id) {
            Ok(transaction) => transaction,
            Err(error) => {
                return !self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Conflict,
                        &format!("invalid_stop_transaction:{error}"),
                    )
                    .await;
            }
        };
        match worker.stop(transaction).await {
            Ok(Some(exit)) => {
                let generation =
                    super::super::Generation::from_record(&record.session_id, &record.runtime)
                        .ok()
                        .flatten();
                let mut terminal = record;
                if let Ok(final_snapshot) = worker.inspect().await {
                    let snapshot = InspectSnapshot {
                        hook_schema: self.effective_hook_schema_id(&terminal, &final_snapshot),
                        ..final_snapshot
                    };
                    import_terminal_native_reference(
                        &mut terminal,
                        &snapshot,
                        reported_hook_schema(snapshot.hook_schema.as_deref()),
                    );
                }
                terminal.transaction = None;
                terminal.info.state = SessionState::Stopped;
                terminal.info.exit_code = exit.code;
                if exit.output_forced_closed {
                    super::super::note_output_force_closed(&mut terminal.info);
                }
                terminal
                    .info
                    .runtime
                    .get_or_insert(SessionRuntime {
                        state: RuntimeState::Terminal,
                        runtime_generation: protocol::RuntimeGeneration::new(1),
                        worker_id: terminal.runtime.worker_id.clone(),
                        worker_instance_id: terminal.runtime.worker_instance_id.clone(),
                        started_at: None,
                        last_connected_at: None,
                        loss_reason: None,
                        exit: None,
                        loss_cause: None,
                        loss_detected_at: None,
                        loss_group: None,
                        generation_recorded: None,
                    })
                    .state = RuntimeState::Terminal;
                let imported = self
                    .insert_unavailable_record(
                        terminal,
                        RuntimeState::Terminal,
                        "worker_runtime_terminal",
                    )
                    .await;
                if imported {
                    self.acknowledge_committed_terminal(id, worker, generation)
                        .await;
                }
                !imported
            }
            Ok(None) => {
                tracing::warn!(session_id = %id.0, "worker returned no terminal outcome for the replayed stop");
                self.mark_pending(
                    record,
                    RuntimeState::Reconnecting,
                    SUPERVISION_UNAVAILABLE,
                    retry,
                )
                .await;
                true
            }
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to replay the durable stop intent");
                self.mark_pending(
                    record,
                    RuntimeState::Reconnecting,
                    SUPERVISION_UNAVAILABLE,
                    retry,
                )
                .await;
                true
            }
        }
    }

    /// Replays the durable removal intent of `record` through its answering
    /// worker.
    ///
    /// Only a stop that returns the runtime's terminal outcome proves the PTY
    /// ended; the removal is then finished by [`Self::finish_removal_intent`],
    /// which retires the exact generation (the worker otherwise retains its
    /// final output) before the record is deleted. A stop without an outcome
    /// or a failed stop keeps the session `runtime_supervision_unavailable`
    /// and returns `true` for the background re-check, which reconnects the
    /// worker and replays the intent again.
    pub(super) async fn finish_reconciled_removal(
        &self,
        worker: Worker,
        record: SessionRecord,
        retry: bool,
    ) -> bool {
        let id = SessionId(record.session_id.clone());
        let transaction_id = record
            .transaction
            .as_ref()
            .map_or_else(|| format!("remove-reconcile-{}", id.0), |tx| tx.id.clone());
        let transaction = match pohunek_worker_protocol::TransactionId::new(transaction_id) {
            Ok(transaction) => transaction,
            Err(error) => {
                return !self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Conflict,
                        &format!("invalid_remove_transaction:{error}"),
                    )
                    .await;
            }
        };
        match worker.stop(transaction).await {
            Ok(Some(_exit)) => {}
            Ok(None) => {
                tracing::warn!(session_id = %id.0, "worker returned no terminal outcome for the replayed removal");
                self.mark_pending(
                    record,
                    RuntimeState::Reconnecting,
                    SUPERVISION_UNAVAILABLE,
                    retry,
                )
                .await;
                return true;
            }
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to stop the worker of a replayed removal");
                self.mark_pending(
                    record,
                    RuntimeState::Reconnecting,
                    SUPERVISION_UNAVAILABLE,
                    retry,
                )
                .await;
                return true;
            }
        }
        // `reconcile_logical` already rejected a malformed generation.
        let generation = super::super::Generation::from_record(&record.session_id, &record.runtime)
            .ok()
            .flatten();
        let lifecycle = self.lifecycle().ok();
        Box::pin(self.finish_removal_intent(record, generation.as_ref(), lifecycle.as_ref(), retry))
            .await
    }
}
