//! Per-session activity detector task and activity recording.

use std::sync::Arc;

use super::settle::{Applying, InputGate};
use super::{
    activity_already_recorded, broadcast, debug, event, event_payload, is_terminal, log_lag_warn,
    record_activity_evidence, timestamp_now, ActivityTransition, AgentActivity,
    DetectionPreviewRequest, Detector, DetectorConfig, DetectorConfigUpdate, DetectorInputs,
    DetectorScope, LagWarnThrottle, RuntimeWatchIdentity, SessionEntry, SessionId, SessionRegistry,
    TurnActivity,
};

/// What the detector task answers a `session.detection` request with.
#[derive(Debug)]
pub(super) struct DetectionSnapshot {
    previews: Vec<protocol::DetectionRegionPreview>,
    status: crate::detect::DetectorStatus,
    explain: Option<protocol::DetectionExplain>,
}

#[cfg(test)]
impl DetectionSnapshot {
    /// A snapshot of previews and status that carries no explanation.
    pub(super) fn bare(
        previews: Vec<protocol::DetectionRegionPreview>,
        status: crate::detect::DetectorStatus,
    ) -> Self {
        Self {
            previews,
            status,
            explain: None,
        }
    }
}

/// The sending half of a session's detector output.
///
/// Each chunk is counted as pending input before the detector can see it, and
/// released when the detector has applied it.
#[derive(Debug)]
pub(super) struct DetectorFeed {
    chunks: broadcast::Sender<Vec<u8>>,
    gate: Arc<InputGate>,
}

impl DetectorFeed {
    /// Hands `chunk` to the detector. Fails when the detector is gone.
    pub(super) fn send(
        &self,
        chunk: Vec<u8>,
    ) -> Result<usize, broadcast::error::SendError<Vec<u8>>> {
        self.gate.note();
        let sent = self.chunks.send(chunk);
        if sent.is_err() {
            drop(self.gate.take(1));
        }
        sent
    }
}

/// The receiving half of a session's detector output.
#[derive(Debug)]
pub(super) struct DetectorOutput {
    chunks: broadcast::Receiver<Vec<u8>>,
    gate: Arc<InputGate>,
}

/// Closes the gate with the output, wherever the output is dropped: when the
/// detector ends, when its task is never started, or before it was handed over.
impl Drop for DetectorOutput {
    fn drop(&mut self) {
        self.gate.close();
    }
}

impl DetectorOutput {
    /// A feed and the output it fills, counted on `gate`.
    pub(super) fn channel(capacity: usize, gate: Arc<InputGate>) -> (DetectorFeed, Self) {
        let (chunks, receiver) = broadcast::channel(capacity);
        (
            DetectorFeed {
                chunks,
                gate: Arc::clone(&gate),
            },
            Self {
                chunks: receiver,
                gate,
            },
        )
    }

    /// Receives the next chunk, which stays pending until the guard drops. The
    /// chunks a lag skipped are released here, since the detector never sees them.
    async fn recv(&mut self) -> Result<(Vec<u8>, Applying), broadcast::error::RecvError> {
        match self.chunks.recv().await {
            Ok(chunk) => Ok((chunk, self.gate.take(1))),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                drop(
                    self.gate
                        .take(usize::try_from(skipped).unwrap_or(usize::MAX)),
                );
                Err(broadcast::error::RecvError::Lagged(skipped))
            }
            Err(closed) => Err(closed),
        }
    }
}

fn detection_interval(config: &DetectorConfig) -> tokio::time::Interval {
    let mut tick = tokio::time::interval(config.detection.recheck_after);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick
}

fn apply_detector_config(
    detector: &mut Detector,
    tick: &mut tokio::time::Interval,
    applied_generation: &mut u64,
    update: DetectorConfigUpdate,
) {
    *tick = detection_interval(&update.config);
    tick.reset();
    detector.reconfigure(crate::time::now(), update.config);
    *applied_generation = update.generation;
}

/// Journals a staleness change on the program-status gate target, naming the
/// record state and the screen winner but never the record's text.
fn log_staleness_change(id: &SessionId, change: Option<crate::detect::StalenessChange>) {
    use crate::detect::StalenessChange;
    match change {
        None => {}
        Some(StalenessChange::Began(stale)) => {
            tracing::info!(
                target: "session.program_status.gate",
                session = %id.0,
                record_state = stale.record_state,
                record_age_ms = stale.record_age.as_millis(),
                rule_id = stale.rule_id,
                screen_state = stale.screen_activity.as_str(),
                "held program-status record is stale; the screen decides"
            );
        }
        Some(StalenessChange::Ended { reason }) => {
            let reason = match reason {
                crate::detect::StalenessEnd::Record => "record",
                crate::detect::StalenessEnd::Cleared => "cleared",
                crate::detect::StalenessEnd::Agreement => "agreement",
            };
            tracing::info!(
                target: "session.program_status.gate",
                session = %id.0,
                reason,
                "program-status record authoritative again"
            );
        }
    }
}

/// Journals a usage-limit screen sighting with the OSC 7501 evidence held at
/// that moment, never screen or record text beyond the canonical record.
///
/// The line exists so the next real usage limit leaves evidence even though it
/// cannot be triggered on demand (#2101). It carries the marker, the canonical
/// held record, the record's age and staleness, the latest unmapped 7501 tokens
/// and the published activity. Fields a sighting does not have render empty
/// (`record`, the `unmapped_*` tokens) or `0` (`record_age_ms`). The detector
/// of one runtime launch spends a budget per marker class
/// (`MAX_GENERIC_LIMIT_SIGHTINGS`, `MAX_SPECIFIC_LIMIT_SIGHTINGS`); after a
/// class budget it queues one suppression line naming the class, and that is
/// the last line the launch writes for that class.
fn log_usage_limit_sighting(id: &SessionId, sighting: Option<crate::detect::LimitSighting>) {
    let Some(sighting) = sighting else {
        return;
    };
    let sighting = match sighting {
        crate::detect::LimitSighting::Screen(sighting) => sighting,
        crate::detect::LimitSighting::Suppressed { class, sightings } => {
            tracing::info!(
                target: "session.program_status.limit_screen",
                session = %id.0,
                marker_class = class.as_str(),
                sightings,
                "further usage-limit screen sightings suppressed"
            );
            return;
        }
    };
    let record_age_ms = sighting
        .record_age
        .map_or(0, |age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX));
    let unmapped = sighting.unmapped.as_ref();
    tracing::info!(
        target: "session.program_status.limit_screen",
        session = %id.0,
        marker = sighting.marker,
        record = sighting.record,
        record_age_ms,
        stale = sighting.stale,
        activity = sighting
            .activity
            .map_or("", |activity| activity.as_str()),
        unmapped_reason = unmapped.map_or("", |unmapped| unmapped.reason),
        unmapped_state = unmapped.map_or("", |unmapped| unmapped.state.as_str()),
        unmapped_kind = unmapped.map_or("", |unmapped| unmapped.kind.as_str()),
        unmapped_app = unmapped.map_or("", |unmapped| unmapped.app.as_str()),
        unmapped_has_msg = unmapped.is_some_and(|unmapped| unmapped.has_msg),
        unmapped_has_title = unmapped.is_some_and(|unmapped| unmapped.has_title),
        "usage-limit screen seen"
    );
}

fn reply_to_preview(
    detector: &mut Detector,
    tick: &mut tokio::time::Interval,
    config_rx: &mut tokio::sync::watch::Receiver<DetectorConfigUpdate>,
    applied_generation: &mut u64,
    request: DetectionPreviewRequest,
) {
    if *applied_generation < request.minimum_config_generation
        || config_rx.has_changed().is_ok_and(|changed| changed)
    {
        let update = config_rx.borrow_and_update().clone();
        if update.generation < request.minimum_config_generation {
            let _ = request
                .reply
                .send(Err(protocol::ProtocolError::session_terminal_unavailable()));
            return;
        }
        apply_detector_config(detector, tick, applied_generation, update);
    }

    let now = crate::time::now();
    let _ = request.reply.send(Ok(DetectionSnapshot {
        previews: detector.region_previews(),
        status: detector.status(now),
        explain: Some(detector.explain(now)),
    }));
}

impl SessionRegistry {
    #[expect(
        clippy::too_many_lines,
        reason = "the detector task is one select loop over all of its inputs"
    )]
    pub(super) fn spawn_detector(&self, inputs: DetectorInputs) {
        let DetectorInputs {
            scope,
            output: mut output_rx,
            initial_size: size,
            cancel,
            resize: mut resize_rx,
            config: mut detector_config_rx,
            preview: mut preview_rx,
            input_ready,
            initial_input_done,
        } = inputs;
        let registry = self.clone();
        let progress = self.inner.turns.progress(&scope.id);
        let gate = Arc::clone(&output_rx.gate);
        self.spawn_cooperative("session_detector", async move {
            let DetectorScope { id, runtime } = scope;
            let initial_config = detector_config_rx.borrow().clone();
            let mut applied_config_generation = initial_config.generation;
            let mut tick = detection_interval(&initial_config.config);
            tick.tick().await;
            let (rows, cols) = size;
            let mut detector = Detector::new(rows, cols, crate::time::now(), initial_config.config);
            let mut lag_warn =
                LagWarnThrottle::new(registry.inner.config.detector_lag_warn_interval);

            loop {
                if initial_input_done.is_cancelled() {
                    detector.finish_initial_input();
                }
                tokio::select! {
                    () = cancel.cancelled() => break,
                    changed = detector_config_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let update = detector_config_rx.borrow_and_update().clone();
                        apply_detector_config(
                            &mut detector,
                            &mut tick,
                            &mut applied_config_generation,
                            update,
                        );
                        if !initial_input_done.is_cancelled() {
                            input_ready.send_replace(detector.input_ready());
                        }
                    }
                    request = preview_rx.recv() => {
                        let Some(request) = request else {
                            break;
                        };
                        reply_to_preview(
                            &mut detector,
                            &mut tick,
                            &mut detector_config_rx,
                            &mut applied_config_generation,
                            request,
                        );
                    }
                    _ = tick.tick() => {
                        let _applying = gate.begin();
                        if !initial_input_done.is_cancelled() {
                            input_ready.send_replace(detector.input_ready());
                        }
                        for transition in detector.tick(crate::time::now()) {
                            let fallback = transition
                                .fallback
                                .then(|| current_fallback(&detector))
                                .flatten();
                            registry
                                .record_detector_activity(
                                    &id,
                                    &runtime,
                                    applied_config_generation,
                                    transition,
                                    fallback,
                                )
                                .await;
                        }
                        log_staleness_change(&id, detector.take_staleness_change());
                        // Flush a folded lag batch whose window has elapsed, so a
                        // session that stopped lagging still reports its summary.
                        if let Some(warn_kind) = lag_warn.poll(crate::time::now()) {
                            log_lag_warn(&id, warn_kind);
                        }
                    }
                    changed = resize_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let (rows, cols) = *resize_rx.borrow();
                        detector.resize(rows, cols);
                    }
                    received = output_rx.recv() => {
                        match received {
                            Ok((chunk, _applying)) => {
                                #[cfg(test)]
                                registry.hold_input(&id, "detector_output").await;
                                progress.note_output();
                                if initial_input_done.is_cancelled() {
                                    detector.finish_initial_input();
                                }
                                let transitions = detector.feed(crate::time::now(), &chunk);
                                if !initial_input_done.is_cancelled() {
                                    input_ready.send_replace(detector.input_ready());
                                }
                                for transition in transitions {
                                    let fallback = transition
                                        .fallback
                                        .then(|| current_fallback(&detector))
                                        .flatten();
                                    registry
                                        .record_detector_activity(
                                            &id,
                                            &runtime,
                                            applied_config_generation,
                                            transition,
                                            fallback,
                                        )
                                        .await;
                                }
                                if detector.take_approval_notice()
                                    && detector.status(crate::time::now()).record_state.is_none()
                                {
                                    registry
                                        .record_approval_notice(
                                            &id,
                                            &runtime,
                                            applied_config_generation,
                                        )
                                        .await;
                                }
                                if let Some(path) = detector.take_cwd_hint() {
                                    registry
                                        .record_cwd_hint_scoped(&id, path, Some(&runtime))
                                        .await;
                                }
                                log_staleness_change(&id, detector.take_staleness_change());
                                log_usage_limit_sighting(
                                    &id,
                                    detector.take_usage_limit_sighting(),
                                );
                            }
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                // Skipped chunks are output too.
                                progress.note_output();
                                // Always resync; only the logging is rate-limited
                                // so a runaway session cannot flood the log.
                                if let Some(warn_kind) = lag_warn.observe(crate::time::now(), skipped) {
                                    log_lag_warn(&id, warn_kind);
                                }
                                detector.resync_after_lag();
                                input_ready.send_replace(false);
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }

            // The loop exited (cancel / resize-closed / output-closed): flush any
            // lags folded into the final, not-yet-elapsed window so a session torn
            // down mid-storm still reports its trailing batch instead of dropping it.
            if let Some(warn_kind) = lag_warn.flush() {
                log_lag_warn(&id, warn_kind);
            }
        });
    }

    /// Returns on-demand previews from the live detector task.
    pub async fn detection(
        &self,
        id: &SessionId,
    ) -> Result<protocol::SessionDetectionResult, protocol::ProtocolError> {
        let managed = {
            let sessions = self.inner.sessions.read().await;
            sessions.get(id).map(|entry| {
                (
                    entry.detector_preview.clone(),
                    entry.detector_config.borrow().generation,
                    entry.probe_answered,
                )
            })
        };
        let Some((preview, minimum_config_generation, probe_answered)) = managed else {
            if self.inner.external.contains_id(id).await {
                return Err(protocol::ProtocolError::session_has_no_managed_terminal());
            }
            return Err(super::session_not_found(&id.0));
        };
        let (reply, response) = tokio::sync::oneshot::channel();
        preview
            .send(DetectionPreviewRequest {
                minimum_config_generation,
                reply,
            })
            .await
            .map_err(|_send_error| protocol::ProtocolError::session_terminal_unavailable())?;
        let snapshot = response
            .await
            .map_err(|_receive_error| protocol::ProtocolError::session_terminal_unavailable())??;
        let state_source = {
            let sessions = self.inner.sessions.read().await;
            sessions
                .get(id)
                .and_then(|entry| entry.info.activity.map(|_| entry.info.state_source))
        };
        let mut status = snapshot.status.into_protocol(state_source);
        status.probe_answered = probe_answered;
        let previews = snapshot.previews;

        // The program-status preview stays off the wire while
        // `DetectionRegionKind` is a strict enum, so a client that predates the
        // kind decodes every result.
        let previews = previews
            .into_iter()
            .filter(|preview| preview.kind != protocol::DetectionRegionKind::ProgramStatus)
            .collect();
        Ok(protocol::SessionDetectionResult {
            session_id: id.clone(),
            supported_regions: protocol::DetectionRegionKind::ALL
                .into_iter()
                .filter(|kind| *kind != protocol::DetectionRegionKind::ProgramStatus)
                .collect(),
            previews,
            status: Some(status),
            explain: snapshot.explain,
        })
    }

    #[cfg(test)]
    pub(super) async fn record_activity(&self, id: &SessionId, transition: ActivityTransition) {
        self.record_activity_scoped(id, None, transition, None)
            .await;
    }

    /// Binds where approval notices on session terminals become attention.
    /// Later calls leave the first binding in place.
    pub fn bind_approval_notice_sink(&self, sink: crate::notifications::ApprovalNoticeSink) {
        let _ = self.inner.approval_notice_sink.set(sink);
    }

    /// Notes that a provider hook spoke for `id` in the runtime generation it
    /// runs now.
    pub(crate) async fn note_hook_spoke(&self, id: &SessionId) {
        if let Some(entry) = self.inner.sessions.write().await.get_mut(id) {
            entry.hook_spoke = Some(super::HookSpoke {
                generation: entry
                    .info
                    .runtime
                    .as_ref()
                    .map(|runtime| runtime.runtime_generation),
            });
        }
    }

    /// Turns an approval notice the detector held into attention.
    ///
    /// A notice is a fallback source: it is dropped when a hook already spoke
    /// in the current runtime generation, and the detector drops it before this
    /// call while it holds an authoritative program-status record. It never
    /// changes the session's activity.
    pub(super) async fn record_approval_notice(
        &self,
        id: &SessionId,
        expected: &RuntimeWatchIdentity,
        config_generation: u64,
    ) {
        let Some(sink) = self.inner.approval_notice_sink.get() else {
            return;
        };
        let sessions = self.inner.sessions.write().await;
        let Some(entry) = sessions.get(id) else {
            return;
        };
        if !expected.matches(entry)
            || config_generation < entry.detector_config.borrow().generation
            || entry.stopping
            || is_terminal(entry.info.state)
        {
            return;
        }
        let generation = entry
            .info
            .runtime
            .as_ref()
            .map(|runtime| runtime.runtime_generation);
        if entry.hook_spoke == Some(super::HookSpoke { generation }) {
            debug!(session_id = %id.0, "approval notice ignored: a hook already spoke");
            return;
        }
        sink.approval_required(id);
    }

    pub(super) async fn record_detector_activity(
        &self,
        id: &SessionId,
        expected: &RuntimeWatchIdentity,
        config_generation: u64,
        transition: ActivityTransition,
        fallback: Option<protocol::ProgramStatusFallback>,
    ) {
        self.record_activity_scoped(
            id,
            Some((expected, config_generation)),
            transition,
            fallback,
        )
        .await;
    }

    async fn record_activity_scoped(
        &self,
        id: &SessionId,
        expected: Option<(&RuntimeWatchIdentity, u64)>,
        transition: ActivityTransition,
        fallback: Option<protocol::ProgramStatusFallback>,
    ) {
        let activity_epoch = self.daemon_instance_id().to_owned();
        let updated = {
            let mut sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get_mut(id) else {
                debug!(session_id = %id.0, "detector activity arrived for unknown session");
                return;
            };

            if expected.is_some_and(|(expected, _)| !expected.matches(entry)) {
                debug!(
                    session_id = %id.0,
                    "detector activity arrived for a superseded runtime"
                );
                return;
            }

            // A transition computed under a manifest that a newer config has
            // replaced (a nested agent left meanwhile) must not outlive it: the
            // reconfigured detector starts from no published state and would
            // never retract it.
            if expected.is_some_and(|(_, generation)| {
                generation < entry.detector_config.borrow().generation
            }) {
                debug!(
                    session_id = %id.0,
                    "detector activity arrived for a superseded detector config"
                );
                return;
            }

            if entry.stopping || is_terminal(entry.info.state) {
                return;
            }

            if entry
                .active_agent
                .as_ref()
                .is_some_and(|report| report.activity_reported)
            {
                return;
            }

            // A restated activity is neither a new revision nor an event. A
            // waiter still gets it as evidence newer than its boundary. The
            // waiter is looked up under the session lock: a wait registers
            // before it takes its boundary under that lock, so a boundary this
            // restatement follows always finds its waiter. The effective error
            // includes a hook report the transition itself does not carry.
            let effective_error = entry.effective_agent_error(
                entry.info.activity,
                transition.activity,
                transition.error,
            );
            if !self.has_evidence_waiter(id)
                && entry.info.activity == Some(transition.activity)
                && entry.info.state_source == transition.source
                && entry.info.agent_error == effective_error
                && activity_already_recorded(
                    entry,
                    transition.activity,
                    transition.source,
                    transition.blocked_kind,
                    effective_error,
                )
            {
                // A turn that gave its input evidence back opens here.
                if transition.activity == AgentActivity::Working {
                    self.note_turn_activity(id, entry, &transition);
                }
                return;
            }

            self.note_turn_activity(id, entry, &transition);
            entry.set_activity(
                transition.activity,
                transition.blocked_kind,
                transition.error,
            );
            entry.info.state_source = transition.source;
            entry.info.updated_at = timestamp_now();
            let evidence = record_activity_evidence(
                entry,
                transition.activity,
                transition.source,
                transition.blocked_kind,
                entry.info.agent_error,
                fallback.clone(),
                &activity_epoch,
            );
            let rescan = (transition.activity == AgentActivity::Working)
                .then(|| std::sync::Arc::clone(&entry.procwatch_rescan));
            (rescan, evidence)
        };
        if let Some(rescan) = updated.0 {
            rescan.request();
        }

        let Some(evidence) = updated.1 else {
            return;
        };
        let event = crate::events::event(
            event::AGENT_STATE,
            event_payload(evidence.event(id.clone())),
        );
        self.publish(event);
    }

    /// Hands the activity change `transition` of `entry` to the turn journal, so
    /// a turn that went idle is reported and a failed turn carries its class.
    fn note_turn_activity(
        &self,
        id: &SessionId,
        entry: &SessionEntry,
        transition: &ActivityTransition,
    ) {
        self.inner.turns.note_activity(
            id,
            TurnActivity {
                owner: entry.turn_owner(),
                previous: entry.info.activity,
                next: transition.activity,
                metadata: &entry.info.metadata,
                detector_observed: true,
                error: transition.error.map(|error| error.class),
            },
        );
    }
}

/// The fallback descriptor of the detector's active staleness fallback, when
/// one is active. A transition that starts a fallback always changes the
/// source (the record's `osc_progress` to the screen's), so it is never
/// swallowed as a restatement and the frozen values stay the same on every
/// restated event. `None` when the fallback already ended (a refresh of the
/// still-visible state must never carry a marker for a fallback that is
/// over); the loop never panics on the detector task path.
fn current_fallback(detector: &Detector) -> Option<protocol::ProgramStatusFallback> {
    let stale = detector.status(crate::time::now()).stale?;
    Some(protocol::ProgramStatusFallback {
        record_state: stale.record_state,
        record_age_ms: u64::try_from(stale.record_age.as_millis()).unwrap_or(u64::MAX),
        rule_id: stale.rule_id,
        screen_state: stale.screen_activity,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use protocol::{AgentActivity, DetectionRegionKind, SessionNewParams, StateSource};
    use tokio::sync::{broadcast, mpsc, watch};
    use tokio_util::sync::CancellationToken;

    use super::{
        detection_interval, reply_to_preview, DetectionPreviewRequest, Detector, DetectorConfig,
        DetectorConfigUpdate,
    };
    use crate::detect::{DetectionConfig, Manifest};
    use crate::session::{
        DetectorInputs, DetectorScope, RuntimeWatchIdentity, SessionRegistry,
        SessionRegistryConfig, ShellCommand,
    };
    use crate::test_support::worker_events::EventLog;

    /// Detector recheck cadence of the loop under test.
    const TEST_RECHECK_AFTER: Duration = Duration::from_millis(100);
    /// Age at which a stable visible state is re-emitted by `Detector::tick`.
    const TEST_STABLE_VISIBLE_REFRESH: Duration = Duration::from_millis(800);
    /// Virtual-time bound on waiting for one agent-state event; a missing event
    /// resolves as a deterministic timeout once the paused clock auto-advances.
    const TEST_EVENT_CEILING: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn preview_applies_an_accepted_pending_configuration_first() {
        let initial = DetectorConfig {
            launch_name: None,
            runtime_version: None,
            gate_waived: false,
            input_readiness: crate::agent::host::InputReadiness::default(),
            detection: DetectionConfig::default(),
            manifest: Some(Arc::new(
                Manifest::parse_str(
                    r#"
                    [[rules]]
                    id = "old"
                    state = "idle"
                    priority = 1
                    region = "osc_title"
                    contains = "old"
                    "#,
                )
                .expect("initial manifest parses"),
            )),
        };
        let updated = DetectorConfig {
            launch_name: None,
            runtime_version: None,
            gate_waived: false,
            input_readiness: crate::agent::host::InputReadiness::default(),
            detection: DetectionConfig::default(),
            manifest: Some(Arc::new(
                Manifest::parse_str(
                    r#"
                    [[rules]]
                    id = "new"
                    state = "idle"
                    priority = 1
                    region = "bottom_lines(3)"
                    contains = "new"
                    "#,
                )
                .expect("updated manifest parses"),
            )),
        };
        let (config_tx, mut config_rx) = tokio::sync::watch::channel(DetectorConfigUpdate {
            generation: 0,
            config: initial.clone(),
        });
        let mut detector = Detector::new(24, 80, crate::time::now(), initial.clone());
        let mut tick = detection_interval(&initial);
        tick.tick().await;
        let mut applied_generation = 0;
        config_tx
            .send(DetectorConfigUpdate {
                generation: 1,
                config: updated,
            })
            .expect("detector accepts configuration");
        let (reply, response) = tokio::sync::oneshot::channel();
        reply_to_preview(
            &mut detector,
            &mut tick,
            &mut config_rx,
            &mut applied_generation,
            DetectionPreviewRequest {
                minimum_config_generation: 1,
                reply,
            },
        );

        let previews = response
            .await
            .expect("detector replies")
            .expect("preview succeeds")
            .previews;
        assert_eq!(applied_generation, 1);
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].kind, DetectionRegionKind::BottomLines);
        assert_eq!(previews[0].region, "bottom_lines(3)");
    }

    async fn next_agent_state(
        events: &mut broadcast::Receiver<Arc<protocol::Event>>,
    ) -> protocol::AgentStateEvent {
        tokio::time::timeout(TEST_EVENT_CEILING, async {
            loop {
                let event = events.recv().await.expect("event stream stays open");
                if event.event() == protocol::event::AGENT_STATE {
                    let state: protocol::AgentStateEvent =
                        serde_json::from_value(event.payload().clone())
                            .expect("valid agent state event");
                    // Only the detector under test reports from the screen.
                    if state.source == StateSource::Screen {
                        return state;
                    }
                }
            }
        })
        .await
        .expect("an agent state event arrives before the virtual-time ceiling")
    }

    struct StableDetector {
        registry: SessionRegistry,
        session: protocol::SessionInfo,
        events: broadcast::Receiver<Arc<protocol::Event>>,
        output: super::DetectorFeed,
        cancel: CancellationToken,
        /// Events of the in-process worker, which runs on the test thread.
        worker_events: EventLog,
        _capture: tracing::subscriber::DefaultGuard,
        // Held so the detector loop's resize, config and preview channels stay open.
        _channels: (
            watch::Sender<(u16, u16)>,
            watch::Sender<DetectorConfigUpdate>,
            mpsc::Sender<DetectionPreviewRequest>,
        ),
    }

    impl StableDetector {
        async fn start(manifest: &str) -> Self {
            let worker_events = EventLog::default();
            let capture = worker_events.install();
            // The session ends on its own once it reads a line, so the rig
            // never stops it: a stop that force-closes the output on a loaded
            // host sweeps the whole same-user process table, and an unrelated
            // process with a hidden environment then faults the runtime.
            let registry = SessionRegistry::new(SessionRegistryConfig {
                shell_command: ShellCommand::new("/bin/sh", ["-c", "read line; exit 0"]),
                ..SessionRegistryConfig::default()
            });
            let cwd = pohunek_test_support::tempdir().expect("private session cwd");
            let session = registry
                .create(SessionNewParams {
                    client_request_id: None,
                    name: None,
                    agent: "shell".to_owned(),
                    cwd: Some(cwd.path().to_path_buf()),
                    cols: 80,
                    rows: 24,
                    project: None,
                    repo: None,
                    branch: None,
                    base_branch: None,
                    input: None,
                    extended_input_ready_wait: None,
                    branch_source: None,
                    on_diverged: None,
                    input_ack_timeout_ms: None,
                    metadata: BTreeMap::new(),
                    secret_env: protocol::SessionSecretEnv::default(),
                    context_package_digest: None,
                    fetch_ref: None,
                    agent_options: std::collections::BTreeMap::new(),
                    skip_repo_hooks: false,
                    sandbox: false,
                })
                .await
                .expect("create shell session");
            // The session's own detector would add process-sourced events of
            // its own; the detector under test is the only one.
            registry.inner.sessions.write().await[&session.id]
                .detector_cancel
                .cancel();
            let events = registry.subscribe();

            let config = DetectorConfig {
                launch_name: None,
                runtime_version: None,
                gate_waived: false,
                input_readiness: crate::agent::host::InputReadiness::default(),
                detection: DetectionConfig {
                    recheck_after: TEST_RECHECK_AFTER,
                    confirmations: 1,
                    cap: TEST_EVENT_CEILING,
                    stable_visible_refresh: TEST_STABLE_VISIBLE_REFRESH,
                    startup_grace: Duration::ZERO,
                },
                manifest: Some(Arc::new(
                    Manifest::parse_str(manifest).expect("manifest parses"),
                )),
            };
            let (output, output_rx) =
                super::DetectorOutput::channel(8, registry.inner.settle.gate(&session.id));
            let (resize_tx, resize_rx) = watch::channel((24, 80));
            let (config_tx, config_rx) = watch::channel(DetectorConfigUpdate {
                generation: 0,
                config,
            });
            let (preview_tx, preview_rx) = mpsc::channel(1);
            let (input_ready, _ready_rx) = watch::channel(false);
            let cancel = CancellationToken::new();
            registry.spawn_detector(DetectorInputs {
                scope: DetectorScope {
                    id: session.id.clone(),
                    runtime: RuntimeWatchIdentity::from_info(&session)
                        .expect("created session has a live runtime identity"),
                },
                output: output_rx,
                initial_size: (24, 80),
                cancel: cancel.clone(),
                resize: resize_rx,
                config: config_rx,
                preview: preview_rx,
                input_ready,
                initial_input_done: super::super::CancellationToken::new(),
            });
            Self {
                registry,
                session,
                events,
                output,
                cancel,
                worker_events,
                _capture: capture,
                _channels: (resize_tx, config_tx, preview_tx),
            }
        }

        async fn revision(&self) -> u64 {
            self.registry.inner.sessions.write().await[&self.session.id].activity_revision
        }

        async fn finish(self) {
            tokio::time::resume();
            self.cancel.cancel();
            self.registry
                .input(protocol::SessionInputParams {
                    session_id: self.session.id.clone(),
                    text: "end".to_owned(),
                    wait: None,
                })
                .await
                .expect("send the line that ends the session");
            let ended =
                pohunek_test_support::wait::wait_until("the session to end on its own", || async {
                    let info = self.registry.inspect(&self.session.id).await.ok()?;
                    info.state.is_terminal().then_some(info)
                })
                .await;
            assert_eq!(
                ended.state,
                protocol::SessionState::Done,
                "{ended:?}\nworker events:\n{}",
                self.worker_events.listed("worker.")
            );
        }
    }

    const WORKING_MANIFEST: &str = r#"
        [[rules]]
        id = "visible-working"
        state = "working"
        priority = 1
        region = "whole_recent"
        contains = "compiling workspace"
    "#;

    const IDLE_MANIFEST: &str = r#"
        [[rules]]
        id = "visible-idle"
        state = "idle"
        priority = 1
        region = "whole_recent"
        contains = "ready for input"
    "#;

    /// Whether another `agent_state` event arrives within `window` of virtual time.
    async fn agent_state_within(
        events: &mut broadcast::Receiver<Arc<protocol::Event>>,
        window: Duration,
    ) -> bool {
        tokio::time::timeout(window, async {
            loop {
                let event = events.recv().await.expect("event stream stays open");
                if event.event() == protocol::event::AGENT_STATE
                    && event.payload()["source"] == "screen"
                {
                    return;
                }
            }
        })
        .await
        .is_ok()
    }

    /// The loop must read tokio's clock: the refresh interval only elapses
    /// because paused time was advanced, and a stable state restated across
    /// it is neither a new event nor a new revision.
    #[tokio::test]
    async fn an_idle_session_left_alone_emits_no_further_agent_state() {
        let mut detector = StableDetector::start(IDLE_MANIFEST).await;

        tokio::time::pause();
        detector
            .output
            .send(b"ready for input".to_vec())
            .expect("detector holds the output receiver");
        let first = next_agent_state(&mut detector.events).await;
        assert_eq!(first.activity, AgentActivity::Idle);
        assert_eq!(first.source, StateSource::Screen);
        let revision = detector.revision().await;

        assert!(
            !agent_state_within(&mut detector.events, TEST_STABLE_VISIBLE_REFRESH * 5).await,
            "an unchanged idle state is not restated"
        );
        assert_eq!(detector.revision().await, revision);

        detector.finish().await;
    }

    #[tokio::test]
    async fn a_waiting_input_still_gets_the_idle_state_restated_after_its_boundary() {
        let mut detector = StableDetector::start(IDLE_MANIFEST).await;

        tokio::time::pause();
        detector
            .output
            .send(b"ready for input".to_vec())
            .expect("detector holds the output receiver");
        let first = next_agent_state(&mut detector.events).await;
        let _waiter = detector
            .registry
            .watch_activity_evidence(&detector.session.id);

        tokio::time::advance(TEST_STABLE_VISIBLE_REFRESH).await;
        let restated = next_agent_state(&mut detector.events).await;
        assert_eq!(restated.activity, AgentActivity::Idle);
        assert!(
            restated.revision > first.revision,
            "a registered waiter receives newer evidence of the unchanged state"
        );

        detector.finish().await;
    }

    #[tokio::test]
    async fn a_changed_state_still_publishes_a_new_revision() {
        let mut detector =
            StableDetector::start(&format!("{IDLE_MANIFEST}{WORKING_MANIFEST}")).await;

        tokio::time::pause();
        detector
            .output
            .send(b"ready for input".to_vec())
            .expect("detector holds the output receiver");
        let idle = next_agent_state(&mut detector.events).await;
        detector
            .output
            .send(b"\x1b[2J\x1b[HCompiling workspace".to_vec())
            .expect("detector holds the output receiver");
        let working = next_agent_state(&mut detector.events).await;
        assert_eq!(working.activity, AgentActivity::Working);
        assert!(working.revision > idle.revision);

        detector.finish().await;
    }
}
