//! Recovery binding: importing a worker's identity and native reference
//! into a durable record.

// Rust guideline compliant 2026-10-12

use super::{
    clear_activity, identity_claim_expiry_is_valid, parse_reference_kind, reported_hook_schema,
    same_claim, stored_under_other_kind, validate_native_reference, ActiveAgentOrigin,
    ActiveAgentReport, AncestryMatcher, ClaimKey, ClaimOrigin, DesiredState, InspectSnapshot,
    NativeReferenceProvenance, PendingRelease, ProcessInspector, ProtocolError, PtyRelation,
    ReleasedIdentityClaim, ResumeBinding, RuntimeRef, RuntimeState, SessionEntry, SessionId,
    SessionRecord, SessionRefKind, SessionState, StateSource, TurnEvents, WorkerIdentityProjection,
    WorkerMetadataApplyOutcome,
};

pub(super) fn merge_persisted_recovery(
    record: &mut SessionRecord,
    mut binding: crate::store::ResumeBinding,
) -> Result<(), &'static str> {
    if binding.agent != record.info.agent || binding.agent_base != record.info.agent_base {
        return Err("resume_binding_agent_mismatch");
    }
    if let Some(recovery) = record.recovery.as_ref() {
        if recovery.agent != binding.agent
            || recovery.agent_base != binding.agent_base
            || recovery.native_launch != binding.native_launch
        {
            return Err("resume_binding_shape_mismatch");
        }
    }

    // A sequenced native identity in the session record is authoritative over
    // the separately persisted resume projection. The session write commits
    // first, so a crash or I/O failure can legitimately leave the resume
    // projection one report behind. Every replacement of the reference carries
    // an ordering key, so a keyed record is the newer side.
    if record.native_identity_ordering.is_some() {
        if let Some(recovery) = record.recovery.as_ref().filter(|recovery| {
            recovery.native_session_id.is_some() || recovery.native_session_path.is_some()
        }) {
            binding
                .native_session_id
                .clone_from(&recovery.native_session_id);
            binding
                .native_session_path
                .clone_from(&recovery.native_session_path);
            binding.native_reference_provenance = recovery.native_reference_provenance;
        }
    }

    let persisted_kind = binding.reference_kind();
    let record_kind = record
        .recovery
        .as_ref()
        .and_then(ResumeBinding::reference_kind);
    let kind = persisted_kind.or(record_kind);
    let (native_id, native_path) = match (
        kind,
        binding.native_session_id.as_deref(),
        binding.native_session_path.as_deref(),
    ) {
        (Some(SessionRefKind::Id) | None, Some(native), None) => (
            Some(
                validate_native_reference(SessionRefKind::Id, native)
                    .ok_or("resume_binding_reference_invalid")?,
            ),
            None,
        ),
        (Some(SessionRefKind::Path) | None, None, Some(native)) => (
            None,
            Some(
                validate_native_reference(SessionRefKind::Path, native)
                    .ok_or("resume_binding_reference_invalid")?,
            ),
        ),
        (_, None, None) => return Ok(()),
        _ => return Err("resume_binding_reference_kind_mismatch"),
    };

    if record
        .info
        .native_session_id
        .as_ref()
        .is_some_and(|existing| Some(existing) != native_id.as_ref())
        || record
            .info
            .native_session_path
            .as_ref()
            .is_some_and(|existing| Some(existing) != native_path.as_ref())
    {
        return Err("resume_binding_reference_mismatch");
    }
    if let Some(recovery) = record.recovery.as_ref() {
        if recovery
            .native_session_id
            .as_ref()
            .is_some_and(|existing| Some(existing) != native_id.as_ref())
            || recovery
                .native_session_path
                .as_ref()
                .is_some_and(|existing| Some(existing) != native_path.as_ref())
        {
            return Err("resume_binding_reference_mismatch");
        }
    }

    record.info.native_session_id.clone_from(&native_id);
    record.info.native_session_path.clone_from(&native_path);
    let recovery = record.recovery.get_or_insert(binding);
    recovery.native_session_id = native_id;
    recovery.native_session_path = native_path;
    Ok(())
}

pub(super) fn import_worker_identities(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
) -> Result<WorkerIdentityProjection, &'static str> {
    let mut candidate = record.clone();
    let projection = apply_worker_identities(&mut candidate, snapshot)?;
    *record = candidate;
    Ok(projection)
}

/// What a worker identity projection changed in a session entry.
#[derive(Debug, Clone, Copy)]
pub(super) struct ProjectedIdentity {
    /// The native reference or the active identity changed.
    pub(super) any: bool,
    /// The active identity changed: agent, process, references or origin.
    pub(super) active: bool,
}

/// Records that the identity revision `revision` of worker instance
/// `instance` is committed. A snapshot without a revision (a worker that
/// predates it) sets no fence, and a new worker instance starts a new one.
pub(super) fn advance_identity_fence(
    entry: &mut SessionEntry,
    instance: Option<&str>,
    revision: Option<u64>,
) {
    let (Some(instance), Some(revision)) = (instance, revision) else {
        return;
    };
    match &mut entry.identity_fence {
        Some(fence) if fence.worker_instance_id == instance => {
            fence.revision = fence.revision.max(revision);
        }
        fence => {
            *fence = Some(super::super::IdentityFence {
                worker_instance_id: instance.to_owned(),
                revision,
            });
        }
    }
}

/// The identity revision a snapshot carries, with the worker instance that
/// counted it; absent for a worker that predates revisions.
pub(super) fn snapshot_revision(snapshot: &InspectSnapshot) -> Option<super::super::IdentityFence> {
    Some(super::super::IdentityFence {
        worker_instance_id: snapshot.worker_instance_id.as_ref()?.to_string(),
        revision: snapshot.active_identity_revision?,
    })
}

/// Whether a claim this daemon recorded in memory outranks what the worker
/// journaled: the snapshot is at or below the revision the claim was recorded
/// over, on the same worker instance, or its change is the operation the claim
/// was recorded after without knowing its revision. A claim released from
/// memory keeps that floor in its tombstone.
pub(super) fn memory_claim_holds(
    entry: &SessionEntry,
    snapshot: &InspectSnapshot,
    projection: &WorkerIdentityProjection,
) -> bool {
    let (over, shadow) = match entry.active_agent.as_ref() {
        Some(active) if !active.observed => match &active.origin {
            ClaimOrigin::Memory { over, shadow, .. } => (over.as_ref(), shadow.as_slice()),
            ClaimOrigin::Journaled { .. } => (None, &[][..]),
        },
        Some(_) => (None, &[][..]),
        None => match entry.last_agent_report.as_ref().map(|last| &last.origin) {
            Some(ClaimOrigin::Memory { over, shadow, .. }) => (over.as_ref(), shadow.as_slice()),
            _ => (None, &[][..]),
        },
    };
    let below = over
        .zip(snapshot_revision(snapshot))
        .is_some_and(|(over, revision)| {
            revision.worker_instance_id == over.worker_instance_id
                && revision.revision <= over.revision
        });
    let shadowed = shadow.iter().any(|shadow| {
        if shadow.released {
            projection.release.as_ref().is_some_and(|release| {
                release.provider == shadow.key.provider
                    && release.process.pid == shadow.key.pid
                    && release.process.start_identity == shadow.key.start_identity
                    && release.sequence == shadow.key.sequence
            })
        } else {
            projection
                .active
                .as_ref()
                .and_then(|active| active.origin.key())
                == Some(&shadow.key)
        }
    });
    below || shadowed
}

/// Whether the release a snapshot carries is one this daemon forwarded for a
/// claim it never projected: the entry holds no claim and the release waits
/// for its commit, so its public order must be recorded although the release
/// names no claim the record holds.
pub(super) fn release_ends_unprojected_claim(
    entry: &SessionEntry,
    projection: &WorkerIdentityProjection,
    previous: Option<&ActiveAgentReport>,
) -> bool {
    let Some(release) = &projection.release else {
        return false;
    };
    previous.is_none() && waiting_release(entry, release).is_some()
}

/// Whether `pending` is the forwarded release the snapshot carries.
pub(super) fn is_release_of(pending: &PendingRelease, release: &ReleasedIdentityClaim) -> bool {
    pending.provider == release.provider
        && pending.pid == release.process.pid
        && pending.start_identity == release.process.start_identity
        && pending.sequence == release.sequence
}

/// The forwarded release `release` carries, whether it holds the release slot
/// or lost it to a later operation.
pub(super) fn waiting_release<'a>(
    entry: &'a SessionEntry,
    release: &ReleasedIdentityClaim,
) -> Option<&'a PendingRelease> {
    entry
        .pending_release
        .as_deref()
        .into_iter()
        .chain(
            entry
                .displaced_pending
                .iter()
                .filter_map(|operation| match operation {
                    crate::session::claim::Unacknowledged::Release(pending) => Some(&**pending),
                    crate::session::claim::Unacknowledged::Report(_) => None,
                }),
        )
        .filter(|pending| is_release_of(pending, release))
        .max_by_key(|pending| pending.admitted)
}

/// Makes the worker's journal the source of the entry's report: the claim the
/// worker holds replaces the daemon's record of it, and a release clears the
/// activity the released report supplied.
///
/// A projection that carries the claim the entry already has changes nothing,
/// so a periodic sync does not renew a claim.
#[expect(
    clippy::too_many_lines,
    reason = "claim adoption and release adoption share one view of the entry and its pendings"
)]
pub(super) fn adopt_projected_claim(
    entry: &mut SessionEntry,
    projection: &WorkerIdentityProjection,
    snapshot: &InspectSnapshot,
    turns: &TurnEvents,
) {
    let previous = entry.active_agent.take();
    if let Some(active) = &projection.active {
        let mut adopted = ActiveAgentReport {
            activity_reported: previous.as_ref().is_some_and(|previous| {
                previous.activity_reported && same_claim(&previous.origin, &active.origin)
            }),
            ..active.clone()
        };
        let waiting = entry
            .pending_activity
            .as_deref()
            .into_iter()
            .chain(
                entry
                    .displaced_pending
                    .iter()
                    .filter_map(|operation| match operation {
                        crate::session::claim::Unacknowledged::Report(pending) => Some(&**pending),
                        crate::session::claim::Unacknowledged::Release(_) => None,
                    }),
            )
            .filter(|pending| match &active.origin {
                ClaimOrigin::Journaled { key, .. } => pending.key == *key,
                ClaimOrigin::Memory { .. } => false,
            })
            .max_by_key(|pending| pending.admitted);
        if let ClaimOrigin::Journaled { key, public, .. } = &mut adopted.origin {
            // The public order of the newest report for this claim: the one
            // that waits for its commit, else the one the entry already holds.
            if let Some(pending) = waiting {
                *public = Some(pending.public.clone());
            } else if let Some(ClaimOrigin::Journaled {
                key: held,
                public: held_public,
                ..
            }) = previous.as_ref().map(|previous| &previous.origin)
            {
                if held == key {
                    public.clone_from(held_public);
                }
            }
        }
        // A revision-less (offline journal snapshot) worker cannot be
        // forwarded to, so a public report of the process it journaled stays
        // the active claim.
        let unrevised = snapshot.active_identity_revision.is_none();
        let replaces = previous
            .as_ref()
            .is_none_or(|previous| adopted.replaces(previous));
        if let Some(mut held) = previous.filter(|previous| {
            previous.origin == adopted.origin
                || (unrevised
                    && !previous.observed
                    && matches!(previous.origin, ClaimOrigin::Memory { .. })
                    && previous.agent == adopted.agent
                    && previous.pid == adopted.pid
                    && previous
                        .start_identity
                        .zip(adopted.start_identity)
                        .is_none_or(|(held, current)| held == current))
        }) {
            // The label is re-resolved on every snapshot; the report keeps its
            // time and order.
            held.agent.clone_from(&adopted.agent);
            if let Some(last) = entry
                .last_agent_report
                .as_mut()
                .filter(|last| last.origin.key() == held.origin.key())
            {
                last.agent.clone_from(&adopted.agent);
            }
            entry.active_agent = Some(held);
        } else {
            if replaces {
                entry.agent_left(turns);
            }
            entry.active_agent = Some(adopted.clone());
            entry.last_agent_report = Some(adopted);
        }
    } else if projection.release.is_some()
        && !projection.release_names_held
        && !release_ends_unprojected_claim(entry, projection, previous.as_ref())
    {
        // A release of another process ends nothing the entry holds.
        entry.active_agent = previous;
    } else {
        if previous.is_some() {
            entry.agent_left(turns);
        }
        if previous
            .as_ref()
            .is_some_and(|previous| previous.activity_reported)
        {
            clear_activity(&mut entry.info);
            entry.info.state_source = StateSource::Process;
        }
        let pending = projection.release.as_ref().and_then(|release| {
            let found = waiting_release(entry, release).cloned();
            entry
                .pending_release
                .take_if(|pending| is_release_of(pending, release));
            entry.displaced_pending.retain(|operation| match operation {
                crate::session::claim::Unacknowledged::Release(pending) => {
                    !is_release_of(pending, release)
                }
                crate::session::claim::Unacknowledged::Report(_) => true,
            });
            found
        });
        entry.last_agent_report = projection.release.as_ref().map(|release| {
            let mut tombstone = release_tombstone(snapshot, release);
            // The caller's public order outranks the worker's: a report it
            // made before the release stays released.
            if let Some(pending) = pending {
                tombstone.source = pending.public.source;
                tombstone.agent = pending.agent;
                tombstone.seq = pending.public.seq;
            }
            tombstone
        });
    }
}

pub(super) fn apply_identity_projection(
    entry: &mut SessionEntry,
    candidate: &SessionRecord,
    projection: &WorkerIdentityProjection,
    snapshot: &InspectSnapshot,
    turns: &TurnEvents,
) -> ProjectedIdentity {
    let held = projection.privately_reported && memory_claim_holds(entry, snapshot, projection);
    let provenance = candidate
        .recovery
        .as_ref()
        .map(|binding| binding.native_reference_provenance);
    let provenance_changed =
        provenance.is_some_and(|provenance| provenance != entry.snapshot.reference_provenance);
    let native_changed = provenance_changed
        || entry.info.native_session_id != candidate.info.native_session_id
        || entry.info.native_session_path != candidate.info.native_session_path;
    let active_changed = projection.privately_reported
        && !held
        && (super::super::active_agent_origin(entry) != candidate.active_agent_origin
            || entry.info.active_agent != candidate.info.active_agent
            || entry.info.active_agent_base != candidate.info.active_agent_base
            || entry.info.active_agent_pid != candidate.info.active_agent_pid
            || entry.info.active_agent_session_id != candidate.info.active_agent_session_id
            || entry.info.active_agent_session_path != candidate.info.active_agent_session_path);
    if projection.privately_reported && !held {
        adopt_projected_claim(entry, projection, snapshot, turns);
    }
    if !native_changed && !active_changed {
        return ProjectedIdentity {
            any: false,
            active: false,
        };
    }
    entry
        .info
        .native_session_id
        .clone_from(&candidate.info.native_session_id);
    entry
        .info
        .native_session_path
        .clone_from(&candidate.info.native_session_path);
    if let Some(provenance) = provenance {
        entry.snapshot.reference_provenance = provenance;
    }
    if active_changed {
        entry
            .info
            .active_agent
            .clone_from(&candidate.info.active_agent);
        entry
            .info
            .active_agent_base
            .clone_from(&candidate.info.active_agent_base);
        entry.info.active_agent_pid = candidate.info.active_agent_pid;
        entry
            .info
            .active_agent_session_id
            .clone_from(&candidate.info.active_agent_session_id);
        entry
            .info
            .active_agent_session_path
            .clone_from(&candidate.info.active_agent_session_path);
    }
    ProjectedIdentity {
        any: true,
        active: active_changed,
    }
}

/// How a session record relates to the worker runtime a snapshot came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkerMetadataCurrency {
    /// The record names the snapshot's worker and runtime as live.
    Current,
    /// The record names the snapshot's worker and runtime but has not caught
    /// up with its live state; applying the snapshot later can succeed.
    NotYet,
    /// The record no longer names the snapshot's worker and runtime as a
    /// running session, so no later attempt can apply the snapshot.
    Superseded(&'static str),
}

impl WorkerMetadataCurrency {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Superseded(reason), _) | (_, Self::Superseded(reason)) => {
                Self::Superseded(reason)
            }
            (Self::NotYet, _) | (_, Self::NotYet) => Self::NotYet,
            (Self::Current, Self::Current) => Self::Current,
        }
    }
}

pub(super) fn runtime_currency(
    state: RuntimeState,
    worker_id: Option<&str>,
    worker_instance_id: Option<&str>,
    expected_worker_id: &str,
    expected_worker_instance_id: Option<&str>,
) -> WorkerMetadataCurrency {
    if worker_id != Some(expected_worker_id) || worker_instance_id != expected_worker_instance_id {
        return WorkerMetadataCurrency::Superseded("worker_replaced");
    }
    match state {
        RuntimeState::Live => WorkerMetadataCurrency::Current,
        RuntimeState::Starting | RuntimeState::Reconnecting | RuntimeState::Unknown => {
            WorkerMetadataCurrency::NotYet
        }
        RuntimeState::Terminal
        | RuntimeState::Lost
        | RuntimeState::Conflict
        | RuntimeState::Incompatible => WorkerMetadataCurrency::Superseded("runtime_ended"),
    }
}

pub(super) fn worker_metadata_record_currency(
    record: &SessionRecord,
    worker_id: &str,
    worker_instance_id: Option<&str>,
) -> WorkerMetadataCurrency {
    let Some(runtime) = record.info.runtime.as_ref() else {
        return WorkerMetadataCurrency::Superseded("runtime_missing");
    };
    if record.desired_state != DesiredState::Running {
        return WorkerMetadataCurrency::Superseded("stop_requested");
    }
    let state = match record.info.state {
        SessionState::Running => WorkerMetadataCurrency::Current,
        SessionState::Starting => WorkerMetadataCurrency::NotYet,
        SessionState::Stopped | SessionState::Done | SessionState::Failed => {
            WorkerMetadataCurrency::Superseded("session_ended")
        }
    };
    let transaction = if record.transaction.is_some() {
        WorkerMetadataCurrency::NotYet
    } else {
        WorkerMetadataCurrency::Current
    };
    state
        .combine(transaction)
        .combine(runtime_currency(
            runtime.state,
            runtime.worker_id.as_deref(),
            runtime.worker_instance_id.as_deref(),
            worker_id,
            worker_instance_id,
        ))
        .combine(runtime_currency(
            record.runtime.state,
            record.runtime.worker_id.as_deref(),
            record.runtime.worker_instance_id.as_deref(),
            worker_id,
            worker_instance_id,
        ))
}

/// The outcome that ends an apply on a record that is not current, or `None`
/// when the apply proceeds. A superseded snapshot is dropped for good and says
/// why.
pub(super) fn metadata_currency_outcome(
    id: &SessionId,
    currency: WorkerMetadataCurrency,
) -> Option<WorkerMetadataApplyOutcome> {
    match currency {
        WorkerMetadataCurrency::Current => None,
        WorkerMetadataCurrency::NotYet => {
            tracing::debug!(session_id = %id.0, "worker metadata waits for the record to be current");
            Some(WorkerMetadataApplyOutcome::Retryable(
                super::super::WorkerMetadataRetryCause::NotCurrent,
            ))
        }
        WorkerMetadataCurrency::Superseded(reason) => {
            tracing::warn!(session_id = %id.0, reason, "worker metadata discarded: the record no longer names this worker as running");
            Some(WorkerMetadataApplyOutcome::Discarded)
        }
    }
}

pub(super) fn metadata_write_failure_outcome(error: &ProtocolError) -> WorkerMetadataApplyOutcome {
    match error.code.as_str() {
        "session_runtime_commit_stale" => WorkerMetadataApplyOutcome::Retryable(
            super::super::WorkerMetadataRetryCause::NotCurrent,
        ),
        _ => WorkerMetadataApplyOutcome::Retryable(super::super::WorkerMetadataRetryCause::Commit),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::session) enum IdentityValidationFailure {
    Retryable(&'static str),
    Permanent(&'static str),
}

impl IdentityValidationFailure {
    pub(in crate::session) fn reason_and_retryability(self) -> (&'static str, bool) {
        match self {
            Self::Retryable(reason) => (reason, true),
            Self::Permanent(reason) => (reason, false),
        }
    }

    pub(super) fn is_missing_root(self) -> bool {
        self == Self::Permanent("identity_process_root_missing")
    }
}

/// The processes a worker's identity claims must find in its PTY tree.
#[derive(Debug, Clone, Copy)]
pub(in crate::session) struct IdentityClaims {
    /// The PTY root the worker reports.
    pub(super) root: Option<pohunek_worker_protocol::ProcessIdentity>,
    /// The process of the immutable launch identity.
    pub(super) launch: Option<pohunek_worker_protocol::ProcessIdentity>,
    /// The process of the live active identity.
    pub(super) active: Option<pohunek_worker_protocol::ProcessIdentity>,
    /// The matcher the active identity is held to: its schema's, or the core
    /// matcher, the strictest one, when the schema is absent or unknown (such
    /// a snapshot is refused when its identities are applied).
    pub(super) active_matcher: AncestryMatcher,
}

impl IdentityClaims {
    /// The claims a worker reports in its inspection snapshot.
    pub(in crate::session) fn from_snapshot(snapshot: &InspectSnapshot) -> Self {
        Self {
            root: snapshot.child_process,
            launch: snapshot.launch_identity.as_ref().map(|claim| claim.process),
            active: snapshot.active_identity.as_ref().map(|claim| claim.process),
            active_matcher: reported_hook_schema(snapshot.hook_schema.as_deref())
                .ok()
                .flatten()
                .map_or(AncestryMatcher::CORE, |schema| schema.ancestry),
        }
    }

    /// Whether any claim beyond the root needs validating.
    pub(super) fn has_claims(&self) -> bool {
        self.launch.is_some() || self.active.is_some()
    }
}

pub(super) fn validate_worker_identity_processes(
    inspector: &dyn ProcessInspector,
    snapshot: &InspectSnapshot,
) -> Result<(), IdentityValidationFailure> {
    validate_identity_claims(inspector, &IdentityClaims::from_snapshot(snapshot))
}

/// Validates `claims` against the live process tree below the claimed root.
///
/// Startup adoption and the upgrade preflight both decide through this
/// function, so a claim is judged the same wherever its evidence came from.
pub(in crate::session) fn validate_identity_claims(
    inspector: &dyn ProcessInspector,
    claims: &IdentityClaims,
) -> Result<(), IdentityValidationFailure> {
    let root = claims
        .root
        .ok_or(IdentityValidationFailure::Permanent("worker_child_missing"))?;
    let expected_root = crate::procwatch::ProcessIdentity {
        pid: root.pid,
        start_identity: crate::procwatch::StartIdentity::new(root.start_identity),
    };
    if !inspector.is_running(expected_root).map_err(|_error| {
        IdentityValidationFailure::Retryable("identity_process_inspection_failed")
    })? {
        return Err(IdentityValidationFailure::Permanent(
            "identity_process_root_missing",
        ));
    }
    let current_root = inspector
        .process(root.pid)
        .map_err(|_error| {
            IdentityValidationFailure::Retryable("identity_process_inspection_failed")
        })?
        .ok_or(IdentityValidationFailure::Permanent(
            "identity_process_root_missing",
        ))?;
    let descendants = inspector.descendants(root.pid).map_err(|_error| {
        IdentityValidationFailure::Retryable("identity_process_inspection_failed")
    })?;
    claim_process_facts(claims, &current_root, &descendants)
        .map_err(IdentityValidationFailure::Permanent)
}

#[cfg(test)]
pub(super) fn validate_worker_identity_process_facts(
    snapshot: &InspectSnapshot,
    current_root: &crate::procwatch::ProcessFact,
    descendants: &[crate::procwatch::ProcessFact],
) -> Result<(), &'static str> {
    claim_process_facts(
        &IdentityClaims::from_snapshot(snapshot),
        current_root,
        descendants,
    )
}

pub(super) fn claim_process_facts(
    claims: &IdentityClaims,
    current_root: &crate::procwatch::ProcessFact,
    descendants: &[crate::procwatch::ProcessFact],
) -> Result<(), &'static str> {
    let root = claims.root.ok_or("worker_child_missing")?;
    if current_root.pid != root.pid || current_root.start_identity.get() != root.start_identity {
        return Err("identity_process_root_reused");
    }
    let relation = |process: &pohunek_worker_protocol::ProcessIdentity| {
        PtyRelation::from_in_tree(
            (process.pid == root.pid && process.start_identity == root.start_identity)
                || descendants.iter().any(|fact| {
                    fact.pid == process.pid && fact.start_identity.get() == process.start_identity
                }),
        )
    };
    // The launch identity is core-owned and always held to the core matcher.
    if claims
        .launch
        .as_ref()
        .is_some_and(|process| !AncestryMatcher::CORE.admits(relation(process)))
    {
        return Err("launch_identity_process_invalid");
    }
    if claims
        .active
        .as_ref()
        .is_some_and(|process| !claims.active_matcher.admits(relation(process)))
    {
        return Err("active_identity_process_invalid");
    }
    // A release is validated against the live PTY tree before the worker
    // commits it. It is durable history after that point: the released process
    // may legitimately be gone before the daemon observes or reloads it.
    Ok(())
}

pub(super) fn active_report_from_record(record: &SessionRecord) -> Option<ActiveAgentReport> {
    let info = &record.info;
    let agent = info.active_agent.clone()?;
    // A record before schema 10 keeps no origin. procwatch records an observed
    // agent under its own runtime id, while a reported agent carries its
    // profile's name, so such an agent named like its runtime is treated as
    // observed.
    let observed = match record.active_agent_origin {
        Some(ActiveAgentOrigin::Observed) => true,
        Some(ActiveAgentOrigin::Reported) => false,
        None => {
            let base = info.active_agent_base.as_ref().unwrap_or(&info.agent_base);
            agent == super::super::agent_kind_label(base)
        }
    };
    Some(ActiveAgentReport {
        source: "persisted".to_owned(),
        agent,
        seq: None,
        pid: info.active_agent_pid,
        start_identity: None,
        reported_at: crate::time::now(),
        activity_reported: false,
        observed,
        origin: ClaimOrigin::memory(),
    })
}

pub(super) fn clear_active_identity(record: &mut SessionRecord) {
    record.active_agent_origin = None;
    let info = &mut record.info;
    info.active_agent = None;
    info.active_agent_base = None;
    info.active_agent_pid = None;
    info.active_agent_session_id = None;
    info.active_agent_session_path = None;
}

pub(super) fn release_tombstone(
    snapshot: &InspectSnapshot,
    release: &ReleasedIdentityClaim,
) -> ActiveAgentReport {
    ActiveAgentReport {
        source: format!("worker:{}", snapshot.worker_id),
        agent: release.provider.clone(),
        seq: None,
        pid: Some(release.process.pid),
        start_identity: Some(release.process.start_identity),
        reported_at: crate::time::now(),
        activity_reported: false,
        observed: false,
        origin: ClaimOrigin::memory(),
    }
}

pub(super) fn apply_worker_identities(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
) -> Result<WorkerIdentityProjection, &'static str> {
    apply_worker_identities_with(
        record,
        snapshot,
        reported_hook_schema(snapshot.hook_schema.as_deref()),
    )
}

/// Projects the identities of `snapshot` under `schema`, the outcome of
/// resolving the snapshot's hook schema id.
///
/// An unresolvable schema is an error only when the snapshot reports an
/// active identity or a release that needs one.
pub(super) fn apply_worker_identities_with(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    schema: Result<Option<&'static pohunek_worker_protocol::HookSchema>, &'static str>,
) -> Result<WorkerIdentityProjection, &'static str> {
    if snapshot.active_identity.is_some() && snapshot.active_identity_release.is_some() {
        return Err("active_identity_state_ambiguous");
    }
    let instance = snapshot
        .worker_instance_id
        .as_ref()
        .map(ToString::to_string);
    let journaled = snapshot.native_reference.as_ref();
    let journaled_reference_accepted = journaled_reference_matches_ordering(record, snapshot);
    apply_worker_launch_identity(
        record,
        snapshot.launch_identity.as_ref(),
        instance.as_deref(),
        journaled_reference_accepted,
    )?;

    let Some(identity) = &snapshot.active_identity else {
        let Some(release) = snapshot.active_identity_release.clone() else {
            return Ok(WorkerIdentityProjection::unreported());
        };
        let schema = schema?;
        let launch_runtime = super::super::agent_kind_label(&record.info.agent_base);
        if !schema.is_some_and(|schema| {
            schema.allows(pohunek_worker_protocol::HookAction::IdentityRelease)
                && schema.admits_identity_provider(&release.provider, Some(launch_runtime))
        }) {
            return Err("active_identity_release_provider_invalid");
        }
        // A forwarded claim shows its profile label as the active agent; the
        // release names the provider, which the active base keeps.
        let release_matches = (record.info.active_agent.as_deref() == Some(&release.provider)
            || record.info.active_agent_base == Some(RuntimeRef::from_wire(&release.provider)))
            && record.info.active_agent_pid == Some(release.process.pid);
        if release_matches {
            clear_active_identity(record);
        }
        return Ok(WorkerIdentityProjection {
            active: None,
            release: Some(release),
            release_names_held: release_matches,
            privately_reported: true,
        });
    };
    let agent_base = RuntimeRef::from_wire(&identity.provider);
    let forwarded = identity.origin == Some(pohunek_worker_protocol::ClaimOrigin::Forwarded);
    if forwarded && (identity.reference_kind.is_some() || identity.native_reference.is_some()) {
        return Err("active_identity_forwarded_reference_invalid");
    }
    let reference = verify_active_identity_reference(record, schema, identity)?;
    let (active_id, active_path) = match reference {
        Some((kind, native)) => {
            if journaled.is_none() {
                apply_active_native_reference(record, snapshot, identity, kind, &native);
            }
            match kind {
                SessionRefKind::Id => (Some(native), None),
                SessionRefKind::Path => (None, Some(native)),
            }
        }
        None if forwarded => forwarded_session_annotation(identity),
        None => (None, None),
    };
    record.active_agent_origin = Some(ActiveAgentOrigin::Reported);
    record.info.active_agent = Some(identity.provider.clone());
    record.info.active_agent_base = Some(agent_base);
    record.info.active_agent_pid = Some(identity.process.pid);
    record.info.active_agent_session_id = active_id;
    record.info.active_agent_session_path = active_path;
    Ok(WorkerIdentityProjection {
        active: Some(ActiveAgentReport {
            source: format!("worker:{}", snapshot.worker_id),
            agent: identity.provider.clone(),
            seq: None,
            pid: Some(identity.process.pid),
            start_identity: Some(identity.process.start_identity),
            reported_at: crate::time::now(),
            activity_reported: false,
            observed: false,
            origin: ClaimOrigin::Journaled {
                key: ClaimKey {
                    provider: identity.provider.clone(),
                    pid: identity.process.pid,
                    start_identity: identity.process.start_identity,
                    sequence: identity.sequence,
                },
                revision: snapshot_revision(snapshot),
                public: None,
            },
        }),
        release: None,
        release_names_held: false,
        privately_reported: true,
    })
}

/// The session annotation of a forwarded claim, as the active agent's session
/// id or path. It is a public annotation: it never becomes a native reference.
/// An annotation the daemon would refuse on the public socket is dropped.
pub(super) fn forwarded_session_annotation(
    identity: &pohunek_worker_protocol::ActiveIdentityClaim,
) -> (Option<String>, Option<String>) {
    use pohunek_worker_protocol::ReportedSessionKind;

    let Some(session) = identity.reported_session.as_ref() else {
        return (None, None);
    };
    match session.kind {
        ReportedSessionKind::Id => (
            validate_native_reference(SessionRefKind::Id, &session.value),
            session
                .transcript_path
                .as_deref()
                .and_then(|path| validate_native_reference(SessionRefKind::Path, path)),
        ),
        ReportedSessionKind::Path => (
            None,
            validate_native_reference(SessionRefKind::Path, &session.value),
        ),
    }
}

/// Validates the reference part of a worker's active identity claim exactly as
/// the live identity import does: the claim must still be leased, the hook
/// schema must admit the provider for the launch runtime, and the claim's
/// frozen reference kind must carry a value.
///
/// Returns the validated reference, or `None` when the claim reports no
/// reference at all (a provider-activity report).
pub(super) fn verify_active_identity_reference(
    record: &SessionRecord,
    schema: Result<Option<&'static pohunek_worker_protocol::HookSchema>, &'static str>,
    identity: &pohunek_worker_protocol::ActiveIdentityClaim,
) -> Result<Option<(SessionRefKind, String)>, &'static str> {
    if !identity_claim_expiry_is_valid(&identity.expires_at) {
        return Err("active_identity_expired_or_overlong");
    }
    let schema = schema?
        .filter(|schema| schema.allows(pohunek_worker_protocol::HookAction::IdentityReport))
        .filter(|schema| {
            schema.admits_identity_provider(
                &identity.provider,
                Some(super::super::agent_kind_label(&record.info.agent_base)),
            )
        })
        .ok_or("active_identity_provider_invalid")?;
    match (
        identity.reference_kind.as_deref(),
        identity.native_reference.as_deref(),
    ) {
        (Some(kind), Some(reference)) => {
            let kind = Some(kind)
                .filter(|kind| schema.admits_reference_kind(kind))
                .and_then(parse_reference_kind)
                .ok_or("active_identity_reference_kind_invalid")?;
            // A12 & A13: sandboxed sessions accept only safe id references.
            if record.info.sandbox.is_some()
                && (kind != SessionRefKind::Id
                    || !super::super::sandbox_create::is_safe_guest_reference(reference))
            {
                return Ok(None);
            }
            let native = validate_native_reference(kind, reference)
                .ok_or("active_identity_reference_invalid")?;
            Ok(Some((kind, native)))
        }
        (None, None) => Ok(None),
        _ => Err("active_identity_reference_incomplete"),
    }
}

pub(super) fn journaled_reference_matches_ordering(
    record: &SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
) -> bool {
    let Some(reference) = snapshot.native_reference.as_ref() else {
        return false;
    };
    let instance = snapshot
        .worker_instance_id
        .as_ref()
        .map(ToString::to_string);
    record.runtime.worker_instance_id.as_deref() == instance.as_deref()
        && snapshot
            .launch_identity
            .as_ref()
            .is_some_and(|launch| launch.process == reference.process)
        && reference.provider == super::super::agent_kind_label(&record.info.agent_base)
        && record.recovery.as_ref().is_some_and(|binding| {
            binding.reference_kind() == parse_reference_kind(&reference.reference_kind)
        })
        && record
            .native_identity_ordering
            .as_ref()
            .is_some_and(|ordering| {
                Some(ordering.worker_instance_id.as_str()) == instance.as_deref()
                    && ordering.worker_sequence == Some(reference.sequence)
                    && ordering.pid == reference.process.pid
                    && ordering.pid_start_identity == reference.process.start_identity
                    && match reference.reference_kind.as_str() {
                        "id" => record.info.native_session_id.as_deref(),
                        "path" => record.info.native_session_path.as_deref(),
                        _ => None,
                    } == Some(reference.native_reference.as_str())
            })
}

pub(super) fn apply_worker_launch_identity(
    record: &mut SessionRecord,
    identity: Option<&pohunek_worker_protocol::ReportedLaunchIdentity>,
    worker_instance_id: Option<&str>,
    journaled_reference: bool,
) -> Result<(), &'static str> {
    let Some(identity) = identity else {
        return Ok(());
    };
    let replaced = apply_launch_identity(
        record,
        &identity.provider,
        &identity.reference_kind,
        &identity.native_reference,
        &identity.process,
        worker_instance_id,
        journaled_reference,
    )?;
    // A claim has no sequence of its own: a reference it replaces is keyed to
    // its generation with no report mark, which every real report outranks.
    let keyed_here = record
        .native_identity_ordering
        .as_ref()
        .is_some_and(|ordering| Some(ordering.worker_instance_id.as_str()) == worker_instance_id);
    let assigned = record.recovery.as_ref().is_some_and(is_assigned_runtime);
    if let (true, true, false, Some(instance)) =
        (replaced, assigned, keyed_here, worker_instance_id)
    {
        record.native_identity_ordering = Some(crate::store::NativeIdentityOrdering::unsequenced(
            instance,
            identity.process.pid,
            identity.process.start_identity,
        ));
    }
    Ok(())
}

/// Whether the recovery binding's runtime assigns its reference at launch.
pub(super) fn is_assigned_runtime(binding: &ResumeBinding) -> bool {
    binding
        .native_launch
        .as_ref()
        .is_some_and(|launch| launch.assigned().is_some())
}

/// Binds the launch identity a worker accepted to the record's recovery, or
/// names the contradiction.
pub(super) fn apply_launch_identity(
    record: &mut SessionRecord,
    provider: &str,
    reference_kind: &str,
    native_reference: &str,
    process: &pohunek_worker_protocol::ProcessIdentity,
    worker_instance_id: Option<&str>,
    journaled_reference: bool,
) -> Result<bool, &'static str> {
    let expected_provider = super::super::agent_kind_label(&record.info.agent_base);
    if provider != expected_provider {
        return Err("launch_identity_provider_mismatch");
    }
    let kind =
        parse_reference_kind(reference_kind).ok_or("launch_identity_reference_kind_invalid")?;
    let binding = record
        .recovery
        .as_mut()
        .ok_or("launch_identity_recovery_missing")?;
    // A12 & A13: for sandboxed sessions, accept only safe id references and
    // preserve the first recorded launch identity. Run before kind/value
    // validation so a guest path or unsafe claim never fails adoption.
    if record.info.sandbox.is_some()
        && (kind != SessionRefKind::Id
            || !super::super::sandbox_create::is_safe_guest_reference(native_reference)
            || record.info.native_session_id.is_some())
    {
        return Ok(false);
    }
    // A binding whose launch spec the migration could not restore has no kind
    // to compare; only a reference stored under the other kind contradicts the
    // report.
    let contradicts = match binding.reference_kind() {
        Some(bound) => bound != kind,
        None => stored_under_other_kind(
            record.info.native_session_id.as_deref(),
            record.info.native_session_path.as_deref(),
            binding,
            kind,
        ),
    };
    if contradicts {
        return Err("launch_identity_reference_kind_mismatch");
    }
    let native = validate_native_reference(kind, native_reference)
        .ok_or("launch_identity_reference_invalid")?;
    let existing = match kind {
        SessionRefKind::Id => record.info.native_session_id.as_deref(),
        SessionRefKind::Path => record.info.native_session_path.as_deref(),
    };
    let differs = existing.is_some_and(|existing| existing != native);
    // A current journaled report of the verified launch process supersedes
    // the immutable first launch claim, including after an in-agent switch.
    if journaled_reference {
        return Ok(false);
    }
    // A report from the verified launch process in this generation has
    // already superseded its first claim. An assigned runtime keeps its
    // existing generation-ordering behavior.
    if binding.native_reference_provenance != NativeReferenceProvenance::Assigned && differs {
        if record
            .native_identity_ordering
            .as_ref()
            .is_some_and(|ordering| {
                Some(ordering.worker_instance_id.as_str()) == worker_instance_id
                    && (is_assigned_runtime(binding)
                        || (ordering.pid == process.pid
                            && ordering.pid_start_identity == process.start_identity))
            })
        {
            return Ok(false);
        }
        if !is_assigned_runtime(binding) {
            return Err("launch_identity_reference_mismatch");
        }
    }
    binding.native_reference_provenance = NativeReferenceProvenance::Reported;
    match kind {
        SessionRefKind::Id => {
            record.info.native_session_id = Some(native.clone());
            record.info.native_session_path = None;
            binding.native_session_id = Some(native);
            binding.native_session_path = None;
        }
        SessionRefKind::Path => {
            record.info.native_session_path = Some(native.clone());
            record.info.native_session_id = None;
            binding.native_session_path = Some(native);
            binding.native_session_id = None;
        }
    }
    Ok(true)
}

/// Imports the native reference the worker journaled for its launch process
/// into `record`.
///
/// The reference is trusted by its generation binding, never by the liveness
/// of any process: the snapshot must belong to the record's own worker
/// instance and the reference must name the launch process the worker
/// verified. Anything unprovable leaves the stored reference alone. Every
/// path that applies a worker snapshot or commits terminal recovery metadata
/// calls it exactly once.
pub(in crate::session) fn import_native_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
) {
    let Some(reference) = snapshot.native_reference.as_ref() else {
        return;
    };
    let recorded = record.runtime.worker_instance_id.as_deref();
    let same_generation = recorded.is_some()
        && snapshot
            .worker_instance_id
            .as_ref()
            .map(pohunek_worker_protocol::WorkerInstanceId::as_str)
            == recorded;
    let bound_to_launch = snapshot
        .launch_identity
        .as_ref()
        .is_some_and(|launch| launch.process == reference.process);
    if same_generation && bound_to_launch {
        let _ = apply_journaled_native_reference(record, snapshot, reference);
    }
}

/// Imports a terminal snapshot's native reference, keeping the launch
/// process's active claim when the durable field is absent.
///
/// The journaled reference is the ordered record and always wins when the
/// worker reports it. A worker that predates that field keeps a conversation
/// switch only as its leased active identity claim, so a switch committed
/// between the last metadata import and the terminal transition would be lost
/// on recovery. When the durable field is absent, the fallback imports the
/// verified active claim's reference with the same proofs the live identity
/// import applies — the snapshot's worker instance, the verified launch
/// process and the ordering of the generation — and never imports a claim the
/// live import would refuse. Every terminal or final import of a worker
/// snapshot calls it in place of [`import_native_reference`].
pub(in crate::session) fn import_terminal_native_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    schema: Result<Option<&'static pohunek_worker_protocol::HookSchema>, &'static str>,
) {
    import_native_reference(record, snapshot);
    if snapshot.native_reference.is_some() {
        // The worker journaled the ordered record the live metadata import
        // would have applied; the active claim never outranks it here.
        return;
    }
    let Some(identity) = snapshot.active_identity.as_ref() else {
        return;
    };
    match verify_active_identity_reference(record, schema, identity) {
        Ok(Some((kind, native))) => {
            apply_active_native_reference(record, snapshot, identity, kind, &native);
        }
        // A claim without a reference, or one the live import would refuse,
        // imports nothing.
        Ok(None) => {}
        Err(reason) => {
            tracing::warn!(
                session_id = %record.session_id,
                reason,
                "rejected terminal worker active identity claim; its native reference is not imported"
            );
        }
    }
}

/// Imports the native reference the worker journaled for its verified launch
/// process.
///
/// It is the ordered record of every report of the launch process and has no
/// lease, so a switch made while the daemon was absent is still read. Runtimes
/// that report their reference through a hook use the same proof.
pub(super) fn apply_journaled_native_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    reference: &pohunek_worker_protocol::ReportedNativeReference,
) -> Result<(), &'static str> {
    let kind =
        parse_reference_kind(&reference.reference_kind).ok_or("native_reference_kind_invalid")?;
    let native = validate_native_reference(kind, &reference.native_reference)
        .ok_or("native_reference_invalid")?;
    adopt_worker_reference(
        record,
        snapshot,
        &reference.provider,
        &reference.process,
        reference.sequence,
        kind,
        &native,
    );
    Ok(())
}

/// Imports the reference the launch process reports as its active identity,
/// for a worker that journals no separate native reference.
///
/// The worker rejects every launch claim after its first, so a conversation
/// switch inside the agent (`/clear`, in-session resume) reaches such a daemon
/// only as the active identity, for as long as its lease lasts.
pub(super) fn apply_active_native_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    identity: &pohunek_worker_protocol::ActiveIdentityClaim,
    kind: SessionRefKind,
    native: &str,
) {
    adopt_worker_reference(
        record,
        snapshot,
        &identity.provider,
        &identity.process,
        identity.sequence,
        kind,
        native,
    );
}

/// Supersedes the stored reference with one the launch process reported
/// through the worker.
///
/// It applies when the report names the launch runtime, is bound to the
/// verified launch process (never a nested agent), carries the frozen
/// reference kind and is newer than the last worker report accepted for the
/// runtime generation. The replacement carries its ordering key.
pub(super) fn adopt_worker_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    provider: &str,
    process: &pohunek_worker_protocol::ProcessIdentity,
    sequence: u64,
    kind: SessionRefKind,
    native: &str,
) {
    let Some(binding) = record.recovery.as_mut() else {
        return;
    };
    let assigned = is_assigned_runtime(binding);
    let Some(worker_instance_id) = snapshot
        .worker_instance_id
        .as_ref()
        .map(ToString::to_string)
    else {
        return;
    };
    if record.runtime.worker_instance_id.as_deref() != Some(worker_instance_id.as_str()) {
        return;
    }
    // A hook launch in a new generation must first confirm the reference it
    // was asked to resume. Its later reports may then switch conversations.
    if !assigned
        && record
            .native_identity_ordering
            .as_ref()
            .is_none_or(|ordering| ordering.worker_instance_id != worker_instance_id)
        && match kind {
            SessionRefKind::Id => record.info.native_session_id.as_deref(),
            SessionRefKind::Path => record.info.native_session_path.as_deref(),
        }
        .is_some_and(|existing| {
            snapshot
                .launch_identity
                .as_ref()
                .is_none_or(|launch| launch.native_reference != existing)
        })
    {
        return;
    }
    if binding.reference_kind() != Some(kind)
        || provider != super::super::agent_kind_label(&record.info.agent_base)
        || (if assigned {
            snapshot
                .launch_identity
                .as_ref()
                .map_or(snapshot.child_process.as_ref(), |launch| {
                    Some(&launch.process)
                })
                != Some(process)
        } else {
            snapshot
                .launch_identity
                .as_ref()
                .map(|launch| &launch.process)
                != Some(process)
        })
    {
        return;
    }
    if !super::super::native_report_is_current(
        record.native_identity_ordering.as_ref(),
        &worker_instance_id,
        sequence,
        crate::store::ReportTransport::Worker,
    ) {
        return;
    }
    // A12 & A13: for sandboxed sessions, accept only safe id references and
    // preserve the first recorded launch identity.
    if record.info.sandbox.is_some()
        && (kind != SessionRefKind::Id
            || !super::super::sandbox_create::is_safe_guest_reference(native)
            || record.info.native_session_id.is_some())
    {
        return;
    }
    match kind {
        SessionRefKind::Id => {
            record.info.native_session_id = Some(native.to_owned());
            record.info.native_session_path = None;
            binding.native_session_id = Some(native.to_owned());
            binding.native_session_path = None;
        }
        SessionRefKind::Path => {
            record.info.native_session_path = Some(native.to_owned());
            record.info.native_session_id = None;
            binding.native_session_path = Some(native.to_owned());
            binding.native_session_id = None;
        }
    }
    binding.native_reference_provenance = NativeReferenceProvenance::Reported;
    record.native_identity_ordering = Some(crate::store::NativeIdentityOrdering::accepting(
        record.native_identity_ordering.as_ref(),
        &worker_instance_id,
        process.pid,
        process.start_identity,
        crate::store::ReportTransport::Worker,
        sequence,
    ));
}

/// Prefix of the conflict reasons that say a record disagrees with its stored
/// resume binding (see [`merge_persisted_recovery`]).
pub(super) const RESUME_BINDING_CONFLICT_PREFIX: &str = "resume_binding_";

/// Whether `reason` is a conflict between a record and its stored resume
/// binding.
///
/// Only startup merges the binding into the record, so a background re-check
/// of the record cannot repeat that decision and must not re-adopt a runtime
/// the merge quarantined.
pub(in crate::session) fn is_resume_binding_conflict(reason: &str) -> bool {
    reason.starts_with(RESUME_BINDING_CONFLICT_PREFIX)
}

#[cfg(test)]
mod sandbox_tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use pohunek_worker_protocol::{
        hook_schema, ActiveIdentityClaim, Dimensions, ProcessIdentity, ReportedLaunchIdentity,
        ReportedNativeReference, RuntimePhase as WorkerRuntimePhase, SessionId as WorkerSessionId,
        WorkerId, WorkerInstanceId,
    };
    use protocol::{
        CwdSource, SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider, SessionInfo,
        SessionRuntime, SessionSandbox,
    };
    use time::format_description::well_known::Rfc3339;
    use time::OffsetDateTime;

    use super::*;
    use crate::agent::NativeSessionLaunch;
    use crate::store::{RuntimeRecord, StoredInputRules};

    const PRIMARY_REF: &str = "11111111-1111-4111-8111-111111111111";
    const NESTED_REF: &str = "22222222-2222-4222-8222-222222222222";
    const INSTANCE_1: &str = "runtime-sandbox-1";
    const INSTANCE_2: &str = "runtime-sandbox-2";

    #[expect(
        clippy::too_many_lines,
        reason = "one full literal of the sandboxed persisted record"
    )]
    fn sandboxed_claude_record(instance: &str) -> SessionRecord {
        let now = "2026-12-27T09:00:00Z".to_owned();
        let launch =
            NativeSessionLaunch::from_templates(SessionRefKind::Id, &["--resume", "{reference}"])
                .expect("valid test templates");
        SessionRecord {
            create_request: None,
            launch_rights: None,
            worker_process: None,
            custody: None,
            schema_version: 1,
            session_id: "s-sandbox-identity".to_owned(),
            desired_state: DesiredState::Running,
            transaction: None,
            active_agent_origin: None,
            native_identity_ordering: None,
            info: SessionInfo {
                blocked_kind: None,
                agent_error: None,
                activity_epoch: None,
                activity_revision: None,
                spawned_by: None,
                attention_isolated_by: None,
                initial_input: None,
                recovery_note: None,
                id: SessionId("s-sandbox-identity".to_owned()),
                external: Some(false),
                name: None,
                agent: "claude".to_owned(),
                agent_base: RuntimeRef::claude(),
                agent_display_name: None,
                cwd: PathBuf::from("/work"),
                cwd_source: Some(CwdSource::Launch),
                pid: 50,
                runtime: Some(SessionRuntime {
                    state: RuntimeState::Live,
                    runtime_generation: protocol::RuntimeGeneration::new(1),
                    worker_id: Some("worker-sandbox".to_owned()),
                    worker_instance_id: Some(instance.to_owned()),
                    started_at: Some(now.clone()),
                    last_connected_at: Some(now.clone()),
                    loss_reason: None,
                    exit: None,
                    loss_cause: None,
                    loss_detected_at: None,
                    loss_group: None,
                    generation_recorded: None,
                }),
                cols: 120,
                rows: 30,
                state: SessionState::Running,
                state_source: StateSource::Process,
                activity: None,
                subagents: Vec::new(),
                background: None,
                active_agent: None,
                active_agent_base: None,
                active_agent_pid: None,
                active_agent_session_id: None,
                active_agent_session_path: None,
                native_session_id: None,
                native_session_path: None,
                native_last_activity_at: None,
                project_id: None,
                project_label: None,
                is_linked_worktree: None,
                repo: None,
                branch: None,
                worktree_path: None,
                warnings: Vec::new(),
                capability_refusals: None,
                children: None,
                placement: None,
                output_force_closed: false,
                preparation: None,
                custody: None,
                metadata: BTreeMap::new(),
                created_at: now.clone(),
                updated_at: now,
                ended_at: None,
                exit_code: None,
                capabilities: protocol::SessionCapabilities {
                    resume: true,
                    fork: false,
                    ..Default::default()
                },
                agent_options: BTreeMap::new(),
                skip_repo_hooks: false,
                attach_ownership: None,
                sandbox: Some(Box::new(SessionSandbox {
                    provider: SandboxProvider::Firecracker,
                    kind: SandboxKind::Vm,
                    network: SandboxNetwork::Public,
                    attestation: SandboxAttestation::Channel,
                    login: None,
                    login_use: None,
                    image: "0".repeat(64),
                    base_commit: "0".repeat(40),
                    branch: "sandbox/test".to_owned(),
                    result: None,
                    fully_exported: false,
                    only_memory_left: false,
                    taken: None,
                    refused: Vec::new(),
                })),
            },
            recovery: Some(ResumeBinding {
                spawned_by: None,
                session_id: "s-sandbox-identity".to_owned(),
                name: None,
                agent: "claude".to_owned(),
                agent_base: RuntimeRef::claude(),
                cwd: PathBuf::from("/work"),
                cols: 120,
                rows: 30,
                native_session_id: None,
                native_session_path: None,
                project_id: None,
                is_linked_worktree: None,
                metadata: BTreeMap::new(),
                program: "claude".to_owned(),
                args: Vec::new(),
                input_rules: StoredInputRules::default(),
                native_launch: Some(launch),
                launch_binding: crate::agent::host::LaunchPin::Unpinned,
                native_reference_provenance: NativeReferenceProvenance::default(),
                profile_revision: None,
                native_launch_unresolved: false,
                launch_checkout: None,
                context_pin: None,
                agent_options: BTreeMap::new(),
                skip_repo_hooks: false,
            }),
            runtime: RuntimeRecord {
                state: RuntimeState::Live,
                worker_id: Some("worker-sandbox".to_owned()),
                worker_instance_id: Some(instance.to_owned()),
                service_id: None,
                generation: None,
                executable: None,
                reason: None,
            },
        }
    }

    fn claim_expiry() -> String {
        (OffsetDateTime::now_utc() + time::Duration::seconds(30))
            .format(&Rfc3339)
            .expect("format expiry")
    }

    fn snapshot_with_claim(
        instance: &str,
        kind: &str,
        reference: &str,
        sequence: u64,
    ) -> InspectSnapshot {
        let process = ProcessIdentity {
            pid: 50,
            start_identity: 500,
        };
        InspectSnapshot {
            session_id: WorkerSessionId::new("s-sandbox-identity").expect("session id"),
            worker_id: WorkerId::new("worker-sandbox").expect("worker id"),
            worker_instance_id: Some(WorkerInstanceId::new(instance).expect("instance id")),
            phase: WorkerRuntimePhase::Running,
            worker_process: ProcessIdentity {
                pid: 40,
                start_identity: 400,
            },
            child_process: Some(process),
            dimensions: Some(Dimensions::new(120, 30).expect("dimensions")),
            history_start_offset: 0,
            next_offset: 0,
            exit: None,
            launch_identity: Some(ReportedLaunchIdentity {
                provider: "claude".to_owned(),
                process,
                reference_kind: kind.to_owned(),
                native_reference: reference.to_owned(),
            }),
            active_identity: Some(ActiveIdentityClaim {
                provider: "claude".to_owned(),
                process,
                sequence,
                expires_at: claim_expiry(),
                reference_kind: Some(kind.to_owned()),
                native_reference: Some(reference.to_owned()),
                agent: None,
                origin: None,
                reported_session: None,
            }),
            active_identity_release: None,
            native_reference: Some(ReportedNativeReference {
                provider: "claude".to_owned(),
                process,
                sequence,
                reference_kind: kind.to_owned(),
                native_reference: reference.to_owned(),
            }),
            subagents: Vec::new(),
            hook_schema: Some("identity-subagent-v1".to_owned()),
            background: None,
            active_identity_revision: None,
            prompt_accepted_sequence: None,
            drains_streams_on_terminal_ack: false,
            placement: None,
        }
    }

    #[test]
    fn sandbox_hook_claims_keep_first_id_and_ignore_nested_unsafe_and_path_claims() {
        let schema = Ok(hook_schema("identity-subagent-v1"));
        let mut record = sandboxed_claude_record(INSTANCE_1);

        // Before the first safe id is stored, unsafe id and path claims are
        // ignored without failing adoption or populating active_agent_session_path.
        for (kind, reference) in [
            ("id", "../escape"),
            ("id", "/etc/passwd"),
            ("id", "a/b"),
            ("id", ".hidden"),
            ("id", ""),
            ("path", "/work/transcript.jsonl"),
        ] {
            let snapshot = snapshot_with_claim(INSTANCE_1, kind, reference, 1);
            let outcome = apply_worker_identities_with(&mut record, &snapshot, schema);
            assert!(
                outcome.is_ok(),
                "sandboxed claim ({kind}, {reference:?}) must not fail adoption: {outcome:?}"
            );
            assert_eq!(record.info.native_session_id, None);
            assert_eq!(record.info.native_session_path, None);
            assert_eq!(record.info.active_agent_session_path, None);
            assert_eq!(record.info.active_agent_session_id, None);
        }

        // First safe id claim on generation 1 is accepted and survives stop.
        let primary = snapshot_with_claim(INSTANCE_1, "id", PRIMARY_REF, 2);
        apply_worker_identities_with(&mut record, &primary, schema)
            .expect("first safe sandboxed id claim must succeed");
        import_terminal_native_reference(&mut record, &primary, schema);
        assert_eq!(record.info.native_session_id.as_deref(), Some(PRIMARY_REF));
        assert_eq!(
            record
                .recovery
                .as_ref()
                .and_then(|binding| binding.native_session_id.as_deref()),
            Some(PRIMARY_REF)
        );

        // Simulate resume on generation 2 where nested, unsafe, or path claims
        // arrive first: none may error or overwrite PRIMARY_REF.
        record.runtime.worker_instance_id = Some(INSTANCE_2.to_owned());
        if let Some(rt) = record.info.runtime.as_mut() {
            rt.worker_instance_id = Some(INSTANCE_2.to_owned());
        }
        record.info.active_agent_session_id = None;
        record.info.active_agent_session_path = None;
        for (idx, (kind, reference)) in [
            ("id", NESTED_REF),
            ("id", "../escape"),
            ("id", "/etc/passwd"),
            ("id", "a/b"),
            ("id", ".hidden"),
            ("id", ""),
            ("path", "/work/transcript.jsonl"),
        ]
        .into_iter()
        .enumerate()
        {
            let seq = u64::try_from(idx + 1).expect("small index");
            let snapshot = snapshot_with_claim(INSTANCE_2, kind, reference, seq);
            let outcome = apply_worker_identities_with(&mut record, &snapshot, schema);
            assert!(
                outcome.is_ok(),
                "resume claim ({kind}, {reference:?}) must not fail adoption: {outcome:?}"
            );
            import_terminal_native_reference(&mut record, &snapshot, schema);
            assert_eq!(record.info.native_session_id.as_deref(), Some(PRIMARY_REF));
            assert_eq!(record.info.native_session_path, None);
            assert_eq!(record.info.active_agent_session_path, None);
            assert_eq!(
                record
                    .recovery
                    .as_ref()
                    .and_then(|binding| binding.native_session_id.as_deref()),
                Some(PRIMARY_REF)
            );
        }
    }

    #[test]
    fn sandbox_verify_active_identity_reference_drops_unsafe_and_path_claims() {
        let schema = Ok(hook_schema("identity-subagent-v1"));
        let record = sandboxed_claude_record(INSTANCE_1);
        for (kind, reference) in [
            ("id", "../escape"),
            ("id", "/etc/passwd"),
            ("id", "a/b"),
            ("id", ".hidden"),
            ("id", ""),
            ("path", "/work/transcript.jsonl"),
        ] {
            let claim = ActiveIdentityClaim {
                provider: "claude".to_owned(),
                process: ProcessIdentity {
                    pid: 50,
                    start_identity: 500,
                },
                sequence: 1,
                expires_at: claim_expiry(),
                reference_kind: Some(kind.to_owned()),
                native_reference: Some(reference.to_owned()),
                agent: None,
                origin: None,
                reported_session: None,
            };
            assert_eq!(
                verify_active_identity_reference(&record, schema, &claim),
                Ok(None),
                "claim ({kind}, {reference:?}) must be dropped for sandboxed sessions"
            );
        }
    }
}
