//! Serves one hook report: parses it, attests the reporter peer before the
//! state lock, and applies it under the lock.
//!
//! The request shapes and the dispatch that answers them live here so that
//! `server.rs` keeps the connection loops and the shared state helpers the
//! handlers call. The prompt-acceptance and subagent-snapshot appliers stay
//! in `super` and take the attestation proof this module produces.

// Rust guideline compliant 2026-10-14

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWrite;
use tracing::{event, Level};

use super::hook_peer::{attest_hook_reporter, hook_claim_valid};
use super::launch_claim::verify_launch_claim;
use pohunek_worker_protocol::{
    is_task_text, is_valid_agent_type, ControlWriter, EventKind, HookAction,
    RuntimePhase as WireRuntimePhase, SubagentField, WorkerInstanceId,
};

use super::{
    admit_hook, admit_reporter, admitted_ancestry, admitted_subagent_rule, apply_launch_report,
    apply_prompt_accepted, apply_subagent_snapshot, hook_claim_admissible, identity_pins,
    identity_sequence_is_fresh, is_reporter, journal_identity, log_background_cleared,
    log_subagent_outcome, native_reference_admitted, persist, reject_identity,
    report_background_clear, reported_start_identity, reporter_exited, root_report_from_root,
    start_subagent, stop_subagent, subagent_mark, timestamp, unix_ms, valid_identity_expiry,
    PromptAcceptedClaim, Reporter, Shared, StopPolicy, SubagentClaim, SubagentOutcome,
    SubagentReason, AGENT_CHANGED, MAX_SUBAGENT_ID_BYTES,
};
use crate::background;
use crate::identity::{PeerContext, RejectReason};
use crate::journal::{
    ActiveIdentity, ChildIdentity, LaunchIdentity, NativeReferenceClaim, PendingLaunchClaim,
    ReleasedIdentity, SubagentPhase as JournalSubagentPhase,
};
use crate::launch::{LaunchClaimStatus, Verification};
use crate::notification;
use crate::WorkerError;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HookRequest {
    IdentityReport {
        #[serde(rename = "runtime_id")]
        worker_instance_id: String,
        provider: String,
        pid: u32,
        /// Kernel start identity of the reported process. A report under
        /// [`LaunchProcess::RootInProcess`] may omit it; the worker then uses
        /// the identity of the kernel peer, which that rule requires to be the
        /// root itself. Every other rule requires the field.
        start_identity: Option<u64>,
        sequence: u64,
        expires_at: String,
        reference_kind: Option<String>,
        native_reference: Option<String>,
        /// How the provider session started, as the hook forwards it. Only
        /// `startup` and `resume` clear the background snapshot.
        #[serde(default)]
        session_source: Option<String>,
    },
    IdentityRelease {
        #[serde(rename = "runtime_id")]
        worker_instance_id: String,
        provider: String,
        pid: u32,
        /// As for [`HookRequest::IdentityReport`].
        start_identity: Option<u64>,
        sequence: u64,
        /// Why the session ended, as the hook forwards it. `clear` keeps the
        /// background snapshot, because the same process starts the session again.
        #[serde(default)]
        release_reason: Option<String>,
    },
    SubagentStart {
        #[serde(rename = "runtime_id")]
        worker_instance_id: String,
        provider: String,
        pid: u32,
        start_identity: u64,
        sequence: u64,
        subagent_id: String,
        parent_id: Option<String>,
        agent_type: Option<String>,
    },
    SubagentStop {
        #[serde(rename = "runtime_id")]
        worker_instance_id: String,
        provider: String,
        pid: u32,
        start_identity: u64,
        sequence: u64,
        subagent_id: String,
        outcome: Option<JournalSubagentPhase>,
    },
    SubagentSnapshot(SnapshotRequest),
    PromptAccepted {
        #[serde(rename = "runtime_id")]
        worker_instance_id: String,
        provider: String,
        pid: u32,
        /// As for [`HookRequest::IdentityReport`].
        start_identity: Option<u64>,
        /// Monotonic time taken when the hook started, before it read its input.
        sequence: u64,
        expires_at: String,
    },
    NotificationCreate {
        #[serde(rename = "runtime_id")]
        worker_instance_id: String,
        provider: String,
        pid: u32,
        start_identity: u64,
        sequence: u64,
        params: serde_json::Value,
    },
}

/// A provider's list of its live background tasks, reported by the agent
/// process at the end of a main-agent turn.
#[derive(Debug, Deserialize)]
pub(super) struct SnapshotRequest {
    #[serde(rename = "runtime_id")]
    pub(super) worker_instance_id: String,
    pub(super) provider: String,
    pub(super) pid: u32,
    pub(super) start_identity: u64,
    /// Monotonic time taken when the hook started, before it read its input.
    pub(super) sequence: u64,
    pub(super) tasks: Vec<SnapshotTask>,
}

/// One task of a [`SnapshotRequest`], as the provider labels it.
#[derive(Deserialize)]
pub(super) struct SnapshotTask {
    /// Task id; for a background subagent it equals the subagent id.
    pub(super) id: String,
    /// Provider task-type label, matched against [`super::AGENTLESS_TASK_TYPES`].
    #[serde(rename = "type")]
    pub(super) task_type: String,
    /// Provider task status; validated but not interpreted.
    pub(super) status: String,
    /// Sanitized task description. Kept as raw JSON so that a wrong-typed
    /// value drops this field alone.
    #[serde(default)]
    pub(super) label: Option<serde_json::Value>,
    /// Program name of a shell task, never its arguments.
    #[serde(default)]
    pub(super) program: Option<serde_json::Value>,
    /// Provider agent type of a subagent task.
    #[serde(default)]
    pub(super) agent_type: Option<serde_json::Value>,
}

impl std::fmt::Debug for SnapshotTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The optional fields are provider text, so only their presence is shown.
        f.debug_struct("SnapshotTask")
            .field("id", &self.id)
            .field("task_type", &self.task_type)
            .field("status", &self.status)
            .field("label", &self.label.as_ref().map(|_| "[REDACTED]"))
            .field("program", &self.program.as_ref().map(|_| "[REDACTED]"))
            .field(
                "agent_type",
                &self.agent_type.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

#[derive(Debug, Serialize)]
struct HookResponse {
    ok: bool,
    launch_identity_accepted: bool,
    launch_identity_status: LaunchClaimStatus,
}

/// Answers a hook report the worker refuses before it is admitted.
async fn write_refusal<W>(writer: &mut ControlWriter<W>) -> Result<(), WorkerError>
where
    W: AsyncWrite + Unpin + Send,
{
    writer
        .write(&HookResponse {
            ok: false,
            launch_identity_accepted: false,
            launch_identity_status: LaunchClaimStatus::NotApplicable,
        })
        .await
        .map_err(|error| WorkerError::Protocol(error.to_string()))
}

pub(super) async fn serve_identity_hook<W>(
    shared: Arc<Shared>,
    writer: &mut ControlWriter<W>,
    value: serde_json::Value,
    peer: &PeerContext,
) -> Result<(), WorkerError>
where
    W: AsyncWrite + Unpin + Send,
{
    serve_identity_hook_with_probe(Arc::clone(&shared), writer, value, peer, |claim| {
        verify_launch_claim(Arc::clone(&shared), claim.clone())
    })
    .await
}

#[expect(
    clippy::too_many_lines,
    reason = "identity report and release share one validated response path"
)]
pub(super) async fn serve_identity_hook_with_probe<W>(
    shared: Arc<Shared>,
    writer: &mut ControlWriter<W>,
    value: serde_json::Value,
    peer: &PeerContext,
    mut verify: impl FnMut(&PendingLaunchClaim) -> Verification + Send,
) -> Result<(), WorkerError>
where
    W: AsyncWrite + Unpin + Send,
{
    let request: HookRequest =
        serde_json::from_value(value).map_err(|error| WorkerError::Protocol(error.to_string()))?;
    let mut launch_identity_status = LaunchClaimStatus::NotApplicable;
    let answer_started = Instant::now();
    let reports_identity = matches!(request, HookRequest::IdentityReport { .. });
    let mut identity_timing = IdentityTiming::default();
    let (accepted, launch_identity_accepted, worker_instance_id, subagent_outcome) = match request {
        HookRequest::IdentityReport {
            worker_instance_id,
            provider,
            pid,
            start_identity,
            sequence,
            expires_at,
            reference_kind,
            native_reference,
            session_source,
        } => {
            let start_identity = match reported_start_identity(&shared, peer, start_identity) {
                Ok(start_identity) => start_identity,
                Err(reason) => {
                    reject_identity(&shared, "identity_report", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let attested = match attest_hook_reporter(
                peer,
                Reporter {
                    pid,
                    start_identity,
                },
            ) {
                Ok(attested) => attested,
                Err(reason) => {
                    reject_identity(&shared, "identity_report", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let lock_started = Instant::now();
            let mut state = shared.state.lock().await;
            identity_timing.lock_wait = lock_started.elapsed();
            let current_runtime = state.worker_instance_id.as_ref().map(ToString::to_string);
            let admitted = admit_hook(
                state.hook_schema,
                HookAction::IdentityReport,
                &provider,
                state.launch_agent_base.as_deref(),
            );
            let inadmissible = hook_claim_admissible(
                admitted.as_ref().err().copied(),
                current_runtime.as_deref() == Some(worker_instance_id.as_str()),
                state.phase == WireRuntimePhase::Running,
            )
            .or_else(|| (!valid_identity_expiry(&expires_at)).then_some(RejectReason::ClaimExpired))
            .or_else(|| {
                admitted
                    .is_ok_and(|schema| {
                        !native_reference_admitted(
                            schema,
                            reference_kind.as_deref(),
                            native_reference.as_deref(),
                        )
                    })
                    .then_some(RejectReason::NativeReferenceInvalid)
            });
            if let Some(reason) = inadmissible {
                reject_identity(&shared, "identity_report", reason, peer);
                (false, false, current_runtime, None)
            } else {
                let ancestry = admitted_ancestry(admitted)?;
                let pty = state.pty.as_ref().ok_or_else(|| {
                    WorkerError::Protocol("runtime is not initialized".to_owned())
                })?;
                let root_identity = pty.identity().clone();
                let process_valid = hook_claim_valid(
                    &shared,
                    "identity_report",
                    peer,
                    ancestry,
                    &attested,
                    root_identity.pid,
                ) && root_report_from_root(&shared, peer, pid, &root_identity);
                let reporting = Reporter {
                    pid,
                    start_identity,
                };
                let sequence_valid = identity_sequence_is_fresh(
                    &state.journal,
                    &state.identity_marks,
                    reporting,
                    sequence,
                );
                let pinned = identity_pins(&root_identity, state.journal.launch_identity.as_ref());
                // Before the launch identity exists only the PTY root is pinned,
                // and under the named-for-provider rule the launch process can be
                // one of its descendants, so a report that may establish the
                // launch identity is not refused for the reporter bound before
                // its claim is verified.
                let launch_candidate = state.journal.launch_identity.is_none()
                    && reference_kind.is_some()
                    && native_reference.is_some()
                    && state.launch_agent_base.as_deref() == Some(provider.as_str());
                let room = process_valid
                    && sequence_valid
                    && if launch_candidate {
                        state.identity_marks.make_room(
                            reporting,
                            &pinned,
                            shared.config.identity_reporters,
                            reporter_exited,
                        )
                    } else {
                        admit_reporter(
                            &shared,
                            "identity_report",
                            &mut state.identity_marks,
                            reporting,
                            &pinned,
                            peer,
                        )
                    };
                // A launch candidate beyond the bound is kept only when its claim
                // establishes the launch identity, which pins the reporter, so the
                // unpinned marks stay within the bound.
                let beyond_bound = process_valid && sequence_valid && launch_candidate && !room;
                // The background snapshot follows its reporting process, so an
                // admitted, process-valid report clears it even when the identity
                // rules below refuse the report.
                let background_clear = process_valid
                    .then(|| {
                        report_background_clear(
                            &state.journal,
                            pid,
                            start_identity,
                            sequence,
                            session_source.as_deref(),
                            false,
                        )
                    })
                    .flatten();
                if !sequence_valid {
                    reject_identity(
                        &shared,
                        "identity_report",
                        RejectReason::SequenceStale,
                        peer,
                    );
                }
                let mut deferred_claims = None;
                let admitted = if process_valid && sequence_valid && (room || beyond_bound) {
                    let mut journal = state.journal.clone();
                    let process = ChildIdentity {
                        pid,
                        process_group: root_identity.process_group,
                        start_identity: start_identity.to_string(),
                    };
                    journal.record_active_identity(ActiveIdentity {
                        provider: provider.clone(),
                        process: process.clone(),
                        sequence,
                        expires_at: expires_at.clone(),
                        reference_kind: reference_kind.clone(),
                        native_reference: native_reference.clone(),
                        agent: None,
                        origin: None,
                        reported_session: None,
                    });
                    // Accepted as the active identity, a report of another process
                    // clears the owner's snapshot whatever its own clock reads.
                    // That clock is not ordered against the owner's, so the
                    // worker's own clock is the barrier: an owner snapshot taken
                    // before this report arrived is stale. The owner's own session
                    // start is ordered by its sequence.
                    let background_cleared = background_clear
                        .or_else(|| {
                            report_background_clear(
                                &journal,
                                pid,
                                start_identity,
                                sequence,
                                session_source.as_deref(),
                                true,
                            )
                        })
                        .and_then(|reason| {
                            let barrier = if reason == AGENT_CHANGED {
                                background::monotonic_nanos()
                            } else {
                                sequence
                            };
                            background::clear_at(&mut journal, barrier).then_some(reason)
                        });
                    if let (Some(reference_kind), Some(native_reference), Some(launch_base)) = (
                        reference_kind,
                        native_reference,
                        state.launch_agent_base.as_ref(),
                    ) {
                        if &provider == launch_base {
                            let reported = NativeReferenceClaim {
                                provider: provider.clone(),
                                process: process.clone(),
                                sequence,
                                reference_kind: reference_kind.clone(),
                                native_reference: native_reference.clone(),
                            };
                            let claim = PendingLaunchClaim {
                                retry_pending: true,
                                worker_instance_id,
                                root: journal_identity(&root_identity),
                                identity: LaunchIdentity {
                                    provider,
                                    process,
                                    reference_kind,
                                    native_reference,
                                },
                                expires_at,
                                sequence,
                                latest_reference: None,
                            };
                            launch_identity_status = apply_launch_report(
                                &shared,
                                &mut journal,
                                claim,
                                reported,
                                &mut verify,
                            )
                            .await?;
                        }
                    }
                    if beyond_bound && launch_identity_status != LaunchClaimStatus::Accepted {
                        reject_identity(
                            &shared,
                            "identity_report",
                            RejectReason::IdentityReportersExhausted,
                            peer,
                        );
                        // A launch claim whose verification was deferred keeps its
                        // bounded pending entry, so the retry can still establish
                        // the launch identity and pin the process; nothing else of
                        // the report is kept.
                        if launch_identity_status == LaunchClaimStatus::Pending {
                            deferred_claims = Some(journal.pending_launch_claims);
                        } else {
                            launch_identity_status = LaunchClaimStatus::NotApplicable;
                        }
                        None
                    } else {
                        Some((journal, background_cleared))
                    }
                } else {
                    None
                };
                if let Some((mut journal, background_cleared)) = admitted {
                    journal.updated_at = timestamp();
                    let persist_started = Instant::now();
                    let persisted = persist(shared.journal.clone(), journal.clone()).await;
                    identity_timing.persist += persist_started.elapsed();
                    persisted?;
                    state.journal = journal;
                    state.identity_marks.record(reporting, sequence);
                    if let Some(reason) = background_cleared {
                        log_background_cleared(&shared, reason);
                    }
                    (
                        true,
                        launch_identity_status == LaunchClaimStatus::Accepted,
                        current_runtime,
                        None,
                    )
                } else {
                    let mut journal = state.journal.clone();
                    let deferred = deferred_claims.is_some();
                    if let Some(claims) = deferred_claims {
                        journal.pending_launch_claims = claims;
                    }
                    let cleared =
                        background_clear.is_some() && background::clear_at(&mut journal, sequence);
                    if deferred || cleared {
                        journal.updated_at = timestamp();
                        let persist_started = Instant::now();
                        let persisted = persist(shared.journal.clone(), journal.clone()).await;
                        identity_timing.persist += persist_started.elapsed();
                        persisted?;
                        state.journal = journal;
                        if let (true, Some(reason)) = (cleared, background_clear) {
                            log_background_cleared(&shared, reason);
                        }
                    }
                    (false, false, current_runtime, None)
                }
            }
        }
        HookRequest::IdentityRelease {
            worker_instance_id,
            provider,
            pid,
            start_identity,
            sequence,
            release_reason,
        } => {
            let start_identity = match reported_start_identity(&shared, peer, start_identity) {
                Ok(start_identity) => start_identity,
                Err(reason) => {
                    reject_identity(&shared, "identity_release", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let attested = match attest_hook_reporter(
                peer,
                Reporter {
                    pid,
                    start_identity,
                },
            ) {
                Ok(attested) => attested,
                Err(reason) => {
                    reject_identity(&shared, "identity_release", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let mut state = shared.state.lock().await;
            let current_runtime = state.worker_instance_id.as_ref().map(ToString::to_string);
            let admitted = admit_hook(
                state.hook_schema,
                HookAction::IdentityRelease,
                &provider,
                state.launch_agent_base.as_deref(),
            );
            let inadmissible = hook_claim_admissible(
                admitted.as_ref().err().copied(),
                current_runtime.as_deref() == Some(worker_instance_id.as_str()),
                true,
            );
            if let Some(reason) = inadmissible {
                reject_identity(&shared, "identity_release", reason, peer);
                (false, false, current_runtime, None)
            } else {
                let ancestry = admitted_ancestry(admitted)?;
                let pty = state.pty.as_ref().ok_or_else(|| {
                    WorkerError::Protocol("runtime is not initialized".to_owned())
                })?;
                let root_identity = pty.identity().clone();
                let process_valid = hook_claim_valid(
                    &shared,
                    "identity_release",
                    peer,
                    ancestry,
                    &attested,
                    root_identity.pid,
                ) && root_report_from_root(&shared, peer, pid, &root_identity);
                // A `/clear` ends the session and starts it again in the same
                // process, so only the other reasons end the snapshot's owner.
                let owner_released = process_valid
                    && release_reason.as_deref() != Some("clear")
                    && sequence > state.journal.background_sequence
                    && state
                        .journal
                        .background_owner
                        .as_ref()
                        .is_some_and(|owner| {
                            owner.pid == pid && owner.start_identity == start_identity.to_string()
                        });
                let reporting = Reporter {
                    pid,
                    start_identity,
                };
                let pinned = identity_pins(&root_identity, state.journal.launch_identity.as_ref());
                let fresh = process_valid
                    && identity_sequence_is_fresh(
                        &state.journal,
                        &state.identity_marks,
                        reporting,
                        sequence,
                    )
                    && admit_reporter(
                        &shared,
                        "identity_release",
                        &mut state.identity_marks,
                        reporting,
                        &pinned,
                        peer,
                    );
                let released_process = if fresh {
                    state
                        .journal
                        .active_identity
                        .as_ref()
                        .filter(|active| {
                            active.provider == provider && is_reporter(&active.process, reporting)
                        })
                        .map(|active| active.process.clone())
                } else {
                    None
                };
                if let Some(process) = released_process {
                    let mut journal = state.journal.clone();
                    journal.release_active_identity(ReleasedIdentity {
                        provider,
                        process,
                        sequence,
                    });
                    let background_cleared =
                        owner_released && background::clear_at(&mut journal, sequence);
                    journal.updated_at = timestamp();
                    persist(shared.journal.clone(), journal.clone()).await?;
                    state.journal = journal;
                    state.identity_marks.record(reporting, sequence);
                    if background_cleared {
                        log_background_cleared(&shared, "release");
                    }
                    (true, false, current_runtime, None)
                } else {
                    // A fresh release of a process that is not active ends no
                    // identity and is answered `ok: false`, but it still makes
                    // that process's earlier claims stale when they are
                    // delivered after it.
                    if fresh {
                        state.identity_marks.record(reporting, sequence);
                    }
                    if owner_released {
                        // The identity release was not accepted, for example after a
                        // `clear` release whose session start never arrived. The owner
                        // still ends its snapshot.
                        let mut journal = state.journal.clone();
                        if background::clear_at(&mut journal, sequence) {
                            journal.updated_at = timestamp();
                            persist(shared.journal.clone(), journal.clone()).await?;
                            state.journal = journal;
                            log_background_cleared(&shared, "release");
                        }
                    }
                    (false, false, current_runtime, None)
                }
            }
        }
        HookRequest::SubagentStart {
            worker_instance_id,
            provider,
            pid,
            start_identity,
            sequence,
            subagent_id,
            parent_id,
            agent_type,
        } => {
            let occurred_at_ms = unix_ms();
            let attested = match attest_hook_reporter(
                peer,
                Reporter {
                    pid,
                    start_identity,
                },
            ) {
                Ok(attested) => attested,
                Err(reason) => {
                    reject_identity(&shared, "subagent_start", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let mut state = shared.state.lock().await;
            let current_runtime = state.worker_instance_id.as_ref().map(ToString::to_string);
            let admitted = admit_hook(
                state.hook_schema,
                HookAction::SubagentStart,
                &provider,
                state.launch_agent_base.as_deref(),
            );
            let inadmissible = hook_claim_admissible(
                admitted.as_ref().err().copied(),
                current_runtime.as_deref() == Some(worker_instance_id.as_str()),
                state.phase == WireRuntimePhase::Running,
            )
            .or_else(|| {
                let fields_admitted = admitted.is_ok_and(|schema| {
                    schema.admits_subagents()
                        && (parent_id.is_none()
                            || schema.admits_subagent_field(SubagentField::ParentId))
                        && (agent_type.is_none()
                            || schema.admits_subagent_field(SubagentField::AgentType))
                });
                let text_valid = fields_admitted
                    && is_task_text(&subagent_id, MAX_SUBAGENT_ID_BYTES)
                    && parent_id
                        .as_deref()
                        .is_none_or(|value| is_task_text(value, MAX_SUBAGENT_ID_BYTES))
                    && agent_type.as_deref().is_none_or(is_valid_agent_type);
                (!text_valid).then_some(RejectReason::SubagentClaimInvalid)
            });
            if let Some(reason) = inadmissible {
                reject_identity(&shared, "subagent_start", reason, peer);
            }
            let valid = inadmissible.is_none();
            let process_valid = admitted.is_ok_and(|schema| {
                state.pty.as_ref().is_some_and(|pty| {
                    hook_claim_valid(
                        &shared,
                        "subagent_start",
                        peer,
                        schema.ancestry,
                        &attested,
                        pty.identity().pid,
                    )
                })
            });
            if !valid || !process_valid {
                (false, false, current_runtime, None)
            } else {
                let (_, rule) = admitted_subagent_rule(admitted)?;
                let state = &mut *state;
                let claim = SubagentClaim {
                    action: "start",
                    provider: &provider,
                    id: &subagent_id,
                    sequence,
                };
                let mut journal = state.journal.clone();
                let outcome = start_subagent(
                    &mut journal,
                    rule,
                    claim,
                    parent_id.as_deref(),
                    agent_type.as_deref(),
                    state.orphan_stops.sequence(&provider, &subagent_id),
                    occurred_at_ms,
                );
                if outcome.persists() {
                    journal.updated_at = timestamp();
                    persist(shared.journal.clone(), journal.clone()).await?;
                    state.journal = journal;
                    // An advanced duplicate start begins a new run of the same
                    // id, so its reporter owns the run as an applied start's
                    // does.
                    state.subagent_evidence.record_start(
                        &provider,
                        &subagent_id,
                        Reporter {
                            pid,
                            start_identity,
                        },
                    );
                }
                if outcome == SubagentOutcome::Applied {
                    state.orphan_stops.forget(&provider, &subagent_id);
                } else {
                    log_subagent_outcome(&shared, claim, outcome);
                }
                (
                    outcome.acknowledged(),
                    false,
                    current_runtime,
                    Some(outcome),
                )
            }
        }
        HookRequest::SubagentStop {
            worker_instance_id,
            provider,
            pid,
            start_identity,
            sequence,
            subagent_id,
            outcome,
        } => {
            let occurred_at_ms = unix_ms();
            let attested = match attest_hook_reporter(
                peer,
                Reporter {
                    pid,
                    start_identity,
                },
            ) {
                Ok(attested) => attested,
                Err(reason) => {
                    reject_identity(&shared, "subagent_stop", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let mut state = shared.state.lock().await;
            let current_runtime = state.worker_instance_id.as_ref().map(ToString::to_string);
            let admitted = admit_hook(
                state.hook_schema,
                HookAction::SubagentStop,
                &provider,
                state.launch_agent_base.as_deref(),
            );
            let inadmissible = hook_claim_admissible(
                admitted.as_ref().err().copied(),
                current_runtime.as_deref() == Some(worker_instance_id.as_str()),
                state.phase == WireRuntimePhase::Running,
            )
            .or_else(|| {
                let outcome_admitted = admitted.is_ok_and(|schema| {
                    schema.admits_subagents()
                        && (outcome.is_none()
                            || schema.admits_subagent_field(SubagentField::Outcome))
                });
                let text_valid = outcome_admitted
                    && is_task_text(&subagent_id, MAX_SUBAGENT_ID_BYTES)
                    && outcome.is_none_or(|phase| phase != JournalSubagentPhase::Running);
                (!text_valid).then_some(RejectReason::SubagentClaimInvalid)
            });
            if let Some(reason) = inadmissible {
                reject_identity(&shared, "subagent_stop", reason, peer);
            }
            let valid = inadmissible.is_none();
            let process_valid = admitted.is_ok_and(|schema| {
                state.pty.as_ref().is_some_and(|pty| {
                    hook_claim_valid(
                        &shared,
                        "subagent_stop",
                        peer,
                        schema.ancestry,
                        &attested,
                        pty.identity().pid,
                    )
                })
            });
            if !valid || !process_valid {
                (false, false, current_runtime, None)
            } else {
                let (schema, rule) = admitted_subagent_rule(admitted)?;
                let state = &mut *state;
                let claim = SubagentClaim {
                    action: "stop",
                    provider: &provider,
                    id: &subagent_id,
                    sequence,
                };
                let mut journal = state.journal.clone();
                let effect = stop_subagent(
                    &mut journal,
                    rule,
                    StopPolicy {
                        requires_start: schema.stop_requires_start(&provider),
                        is_turn: schema.stop_is_turn(&provider),
                    },
                    claim,
                    outcome.unwrap_or(JournalSubagentPhase::Completed),
                    occurred_at_ms,
                );
                if effect.persists() {
                    journal.updated_at = timestamp();
                    persist(shared.journal.clone(), journal.clone()).await?;
                    state.journal = journal;
                    state.subagent_evidence.retain_recorded(&state.journal);
                }
                if effect != SubagentOutcome::Applied {
                    if effect.reason() == Some(SubagentReason::StopWithoutStart) {
                        state
                            .orphan_stops
                            .record(&provider, &subagent_id, subagent_mark(sequence));
                    }
                    log_subagent_outcome(&shared, claim, effect);
                }
                (effect.acknowledged(), false, current_runtime, Some(effect))
            }
        }
        HookRequest::SubagentSnapshot(snapshot) => {
            let attested = match attest_hook_reporter(
                peer,
                Reporter {
                    pid: snapshot.pid,
                    start_identity: snapshot.start_identity,
                },
            ) {
                Ok(attested) => attested,
                Err(reason) => {
                    reject_identity(&shared, "subagent_snapshot", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let ok = apply_subagent_snapshot(&shared, snapshot, &attested, peer).await?;
            return writer
                .write(&HookResponse {
                    ok,
                    launch_identity_accepted: false,
                    launch_identity_status: LaunchClaimStatus::NotApplicable,
                })
                .await
                .map_err(|error| WorkerError::Protocol(error.to_string()));
        }
        HookRequest::PromptAccepted {
            worker_instance_id,
            provider,
            pid,
            start_identity,
            sequence,
            expires_at,
        } => {
            let start_identity = match reported_start_identity(&shared, peer, start_identity) {
                Ok(start_identity) => start_identity,
                Err(reason) => {
                    reject_identity(&shared, "prompt_accepted", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let attested = match attest_hook_reporter(
                peer,
                Reporter {
                    pid,
                    start_identity,
                },
            ) {
                Ok(attested) => attested,
                Err(reason) => {
                    reject_identity(&shared, "prompt_accepted", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let ok = apply_prompt_accepted(
                &shared,
                &attested,
                PromptAcceptedClaim {
                    worker_instance_id: &worker_instance_id,
                    provider: &provider,
                    reporter: Reporter {
                        pid,
                        start_identity,
                    },
                    sequence,
                    expires_at: &expires_at,
                },
                peer,
            )
            .await;
            return writer
                .write(&HookResponse {
                    ok,
                    launch_identity_accepted: false,
                    launch_identity_status: LaunchClaimStatus::NotApplicable,
                })
                .await
                .map_err(|error| WorkerError::Protocol(error.to_string()));
        }
        HookRequest::NotificationCreate {
            worker_instance_id,
            provider,
            pid,
            start_identity,
            sequence,
            params,
        } => {
            let attested = match attest_hook_reporter(
                peer,
                Reporter {
                    pid,
                    start_identity,
                },
            ) {
                Ok(attested) => attested,
                Err(reason) => {
                    reject_identity(&shared, "notification_create", reason, peer);
                    return write_refusal(writer).await;
                }
            };
            let line = {
                let state = shared.state.lock().await;
                let current_runtime = state.worker_instance_id.as_ref().map(ToString::to_string);
                let admitted = admit_hook(
                    state.hook_schema,
                    HookAction::Notification,
                    &provider,
                    state.launch_agent_base.as_deref(),
                );
                let inadmissible = hook_claim_admissible(
                    admitted.as_ref().err().copied(),
                    current_runtime.as_deref() == Some(worker_instance_id.as_str()),
                    state.phase == WireRuntimePhase::Running,
                );
                if let Some(reason) = inadmissible {
                    reject_identity(&shared, "notification_create", reason, peer);
                    None
                } else if !admitted.is_ok_and(|schema| {
                    state.pty.as_ref().is_some_and(|pty| {
                        hook_claim_valid(
                            &shared,
                            "notification_create",
                            peer,
                            schema.ancestry,
                            &attested,
                            pty.identity().pid,
                        )
                    })
                }) {
                    None
                } else {
                    let line = state.public_protocol_version.and_then(|version| {
                        notification::build_request_line(
                            shared.session_id.as_str(),
                            version,
                            sequence,
                            params,
                            shared.config.max_notification_params_bytes,
                        )
                    });
                    if line.is_none() {
                        reject_identity(
                            &shared,
                            "notification_create",
                            RejectReason::NotificationInvalid,
                            peer,
                        );
                    }
                    line
                }
            };
            let delivered = match line {
                Some(line) => {
                    notification::deliver(
                        &shared.daemon_socket_path,
                        &line,
                        shared.config.notification_forward_timeout,
                    )
                    .await
                }
                None => false,
            };
            return writer
                .write(&HookResponse {
                    ok: delivered,
                    launch_identity_accepted: false,
                    launch_identity_status: LaunchClaimStatus::NotApplicable,
                })
                .await
                .map_err(|error| WorkerError::Protocol(error.to_string()));
        }
    };
    // A subagent claim emits only when it was applied; an ignored claim still
    // answers `ok` without an event, even when it persisted a newer sequence.
    let changed = subagent_outcome.map_or(accepted, |outcome| outcome == SubagentOutcome::Applied);
    if changed {
        if let Some(worker_instance_id) =
            worker_instance_id.and_then(|value| WorkerInstanceId::new(value).ok())
        {
            if subagent_outcome.is_some() {
                shared.emit(EventKind::SubagentsChanged { worker_instance_id });
            } else {
                shared.emit(EventKind::IdentityChanged { worker_instance_id });
            }
        }
    }
    let written = writer
        .write(&HookResponse {
            ok: accepted,
            launch_identity_accepted,
            launch_identity_status,
        })
        .await
        .map_err(|error| WorkerError::Protocol(error.to_string()));
    if reports_identity {
        log_identity_answered(
            &shared,
            accepted,
            written.is_ok(),
            &identity_timing,
            answer_started.elapsed(),
        );
    }
    written
}

/// Time an identity report spent before its answer, split by cause.
#[derive(Default)]
struct IdentityTiming {
    /// Wait for the shared worker state lock.
    lock_wait: Duration,
    /// Durable journal writes, fsync included.
    persist: Duration,
}

/// Logs how long the worker took to answer one identity report, from the
/// parsed request to the written response, so a reporter that misses its hook
/// deadline can be compared with the worker's side.
fn log_identity_answered(
    shared: &Shared,
    accepted: bool,
    delivered: bool,
    timing: &IdentityTiming,
    answer: Duration,
) {
    event!(
        name: "worker.identity.answered",
        Level::INFO,
        worker.id = %shared.worker_id,
        session.id = %shared.session_id,
        identity.operation = "identity_report",
        identity.accepted = accepted,
        identity.delivered = delivered,
        identity.lock_wait_us = micros(timing.lock_wait),
        identity.persist_us = micros(timing.persist),
        identity.answer_us = micros(answer),
        "identity report answered in {{identity.answer_us}} us, journal write {{identity.persist_us}} us",
    );
}

/// Microseconds of `duration`, saturating at `u64::MAX`.
fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}
