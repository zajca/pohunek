//! The recovery preflight shared by `session.resume` and `session.loss_groups`.
//!
//! [`SessionRegistry::recovery_preflight`] runs every check of a native
//! recovery that does not write or launch anything, in the order the resume
//! runs them. `session.resume` consumes its result and launches; the read-only
//! `session.loss_groups` method reports its verdict per lost session, so a
//! dry run can never promise a recovery the resume would refuse.

// Rust guideline compliant 2026-06-26

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::sync::{Arc, Mutex, PoisonError};

use protocol::{
    LaunchBinding, LossGroup, ProtocolError, RecoveryCandidate, RecoveryOutcome, RecoveryRelaunch,
    RuntimeState, SessionId, SessionInfo, SessionLossGroupsParams, SessionLossGroupsResult,
    MAX_LOSS_GROUP_SESSIONS,
};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use super::resume::{
    binding_native_launch, verify_recovery_reference, ProfileChange, RelaunchPlan,
};
use super::target::PtyRegistration;
use super::{
    agent_not_resumable, is_terminal, runtime_error, session_not_found, Generation, ResumeBinding,
    SessionRegistry,
};
use crate::agent::host::{self, RuntimeDefinition};
use crate::agent::ValidatedLaunchProgram;
use crate::capabilities::dispatch::OwnerLocations;
use crate::capabilities::ProbeEnvironment;
use crate::store::{NativeIdentityOrdering, SessionRecord};

/// Cause key of a member whose loss carries no recorded cause at all.
const UNKNOWN_LOSS_CAUSE: &str = "unknown";

/// What decides a launch validation: the runtime binding (identity and
/// provenance, so two package versions of one runtime differ), the program
/// resolved and the environment the version probe runs in.
#[derive(PartialEq, Eq, Hash)]
struct ProbeKey {
    binding: LaunchBinding,
    program: String,
    launch_path: Option<OsString>,
    owner_locations: OwnerLocations,
    search_path: Option<OsString>,
}

/// The launch validations of one `session.loss_groups` call.
///
/// Members that share a runtime, program and probe environment share one
/// version probe, so the preflight of a host-wide loss spawns one probe per
/// distinct runtime and not one per lost session.
#[derive(Default)]
pub(super) struct ProbeMemo {
    entries: Mutex<HashMap<ProbeKey, Result<Option<ValidatedLaunchProgram>, ProtocolError>>>,
}

impl ProbeMemo {
    /// The validation of `program` under `environment`, probing at most once
    /// per distinct key.
    pub(super) fn validate(
        &self,
        definition: &RuntimeDefinition,
        program: &str,
        environment: &ProbeEnvironment,
    ) -> Result<Option<ValidatedLaunchProgram>, ProtocolError> {
        let key = ProbeKey {
            binding: definition.binding().clone(),
            program: program.to_owned(),
            launch_path: environment.launch_path.clone(),
            owner_locations: environment.owner_locations.clone(),
            search_path: environment.search_path.clone(),
        };
        if let Some(known) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return known.clone();
        }
        let validated =
            host::validate_launch_runtime(definition, host::Spawn::Program(program), environment);
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, validated.clone());
        validated
    }
}

/// What a recovery replaces: the previous runtime generation of a lost or
/// terminal session, read while the checks run.
pub(super) struct RecoverySeed {
    previous_worker_id: Option<String>,
    previous_worker_instance_id: Option<String>,
    previous_cleanup_unconfirmed: bool,
    previous_job: Option<Generation>,
    previous_runtime_generation: protocol::RuntimeGeneration,
    created_at: String,
    previous_native_report: Option<Box<NativeIdentityOrdering>>,
    runtime_watch_cancel: CancellationToken,
}

impl RecoverySeed {
    /// Whether the lost runtime's marker cleanup still needs proof, which the
    /// launch settles with a fresh sweep the preflight does not run.
    pub(super) const fn cleanup_unconfirmed(&self) -> bool {
        self.previous_cleanup_unconfirmed
    }

    /// The registration that replaces the seed's runtime under `transaction_id`.
    pub(super) fn into_registration(self, transaction_id: String) -> PtyRegistration {
        PtyRegistration::Recover {
            transaction_id,
            previous_worker_id: self.previous_worker_id,
            previous_worker_instance_id: self.previous_worker_instance_id,
            previous_cleanup_unconfirmed: self.previous_cleanup_unconfirmed,
            previous_job: self.previous_job,
            previous_runtime_generation: self.previous_runtime_generation,
            created_at: self.created_at,
            previous_native_report: self.previous_native_report,
            runtime_watch_cancel: self.runtime_watch_cancel,
        }
    }
}

/// A recovery that passed every check before its launch.
pub(super) struct PreparedRecovery {
    pub(super) binding: ResumeBinding,
    pub(super) seed: RecoverySeed,
    pub(super) relaunch: RelaunchPlan,
}

/// What one session read under the registry lock tells a recovery.
struct RecoverySnapshot {
    binding: ResumeBinding,
    definition: Arc<RuntimeDefinition>,
    seed: RecoverySeed,
    record: SessionRecord,
}

impl SessionRegistry {
    /// Runs every pre-launch check of a native recovery of `id` and plans its
    /// relaunch, without writing or launching anything.
    ///
    /// The checks run in the order `session.resume` has always run them: the
    /// frozen capability, the runtime state, the native launch spec, the hook
    /// journal evidence, then the relaunch plan with its profile resolution.
    ///
    /// # Errors
    ///
    /// Returns the typed refusal `session.resume` returns at the first check
    /// that fails.
    pub(super) async fn recovery_preflight(
        &self,
        id: &SessionId,
        change: ProfileChange,
        search_path: &crate::runtime::SearchPath,
        probes: Option<&ProbeMemo>,
    ) -> Result<PreparedRecovery, ProtocolError> {
        let RecoverySnapshot {
            binding,
            definition,
            seed,
            record,
        } = self.recovery_snapshot(id).await?;
        let launch = binding_native_launch(&binding, &definition)
            .ok_or_else(|| agent_not_resumable(&binding.agent))?;
        self.hook_recovery_journal_error(&record, &binding, &launch)
            .await?;
        #[cfg(test)]
        self.hold_definition().await;
        let relaunch =
            self.plan_relaunch(&binding, definition, launch, change, search_path, probes)?;
        Ok(PreparedRecovery {
            binding,
            seed,
            relaunch,
        })
    }

    async fn recovery_snapshot(&self, id: &SessionId) -> Result<RecoverySnapshot, ProtocolError> {
        let sessions = self.inner.sessions.read().await;
        let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
        let binding = Self::resume_binding_from_entry(id, entry);
        // The runtime is resolved before the capability gate: a session whose
        // runtime is not installed reports that, and its binding stays as is.
        let definition = self.binding_definition(&binding)?;
        if !entry.info.capabilities.resume {
            return Err(agent_not_resumable(&entry.info.agent));
        }
        let runtime_state = entry.info.runtime.as_ref().map(|runtime| runtime.state);
        let eligible = matches!(
            runtime_state,
            Some(RuntimeState::Terminal | RuntimeState::Lost)
        ) || (runtime_state.is_none() && is_terminal(entry.info.state));
        if !eligible {
            let state = runtime_state.map_or_else(
                || format!("{:?}", entry.info.state).to_lowercase(),
                |state| format!("{state:?}").to_lowercase(),
            );
            return Err(runtime_error(
                "session_runtime_not_recoverable",
                format!(
                    "session {} runtime is {state}; native recovery requires terminal or lost",
                    id.0
                ),
            ));
        }
        let runtime = entry.info.runtime.as_ref();
        let seed = RecoverySeed {
            previous_worker_id: runtime.and_then(|runtime| runtime.worker_id.clone()),
            previous_worker_instance_id: runtime
                .and_then(|runtime| runtime.worker_instance_id.clone()),
            previous_cleanup_unconfirmed: runtime.is_some_and(|runtime| {
                runtime.state == RuntimeState::Lost
                    && runtime.loss_reason.as_deref()
                        == Some(super::supervision::RUNTIME_LOST_CLEANUP_UNCONFIRMED)
            }),
            previous_job: entry.job.clone(),
            previous_runtime_generation: runtime
                .map_or(protocol::RuntimeGeneration::new(0), |runtime| {
                    runtime.runtime_generation
                }),
            created_at: entry.info.created_at.clone(),
            previous_native_report: entry.last_native_report.clone().map(Box::new),
            runtime_watch_cancel: entry.runtime_watch_cancel.clone(),
        };
        let record = Self::session_record(id, entry, entry.desired_state, None);
        Ok(RecoverySnapshot {
            binding,
            definition,
            seed,
            record,
        })
    }

    /// What `session.resume` would do for `id`, decided without a launch.
    ///
    /// Runs [`Self::recovery_preflight`] and the native reference check the
    /// launch runs, without the lifecycle guard the launch holds.
    ///
    /// # Errors
    ///
    /// Returns the typed refusal `session.resume` would return.
    async fn would_resume(
        &self,
        id: &SessionId,
        search_path: &crate::runtime::SearchPath,
        probes: &ProbeMemo,
    ) -> Result<RecoveryVerdict, ProtocolError> {
        self.ensure_not_external(id).await?;
        let prepared = self
            .recovery_preflight(id, ProfileChange::Refuse, search_path, Some(probes))
            .await?;
        verify_recovery_reference(&prepared.binding, &prepared.relaunch).await?;
        Ok(RecoveryVerdict {
            advisory: prepared
                .seed
                .cleanup_unconfirmed()
                .then(|| super::supervision::RUNTIME_LOST_CLEANUP_UNCONFIRMED.to_owned()),
        })
    }

    /// Lists the lost sessions by loss group and, when asked, reports for each
    /// what `session.resume` would do.
    ///
    /// Read-only: nothing is persisted, launched or emitted.
    ///
    /// # Errors
    ///
    /// Returns `bad_request` for more than one selector, an unparsable
    /// `since`, or more than [`MAX_LOSS_GROUP_SESSIONS`] ids, and
    /// `session_not_found` for an id no session has.
    pub async fn loss_groups(
        &self,
        params: &SessionLossGroupsParams,
    ) -> Result<SessionLossGroupsResult, ProtocolError> {
        let selection = Selection::parse(params)?;
        let listed = self.list().await;
        if let Selection::Ids(ids) = &selection {
            if let Some(missing) = ids
                .iter()
                .find(|id| !listed.iter().any(|session| &session.id == *id))
            {
                return Err(session_not_found(&missing.0));
            }
        }
        let mut lost: Vec<SessionInfo> = listed
            .into_iter()
            .filter(|session| selection.admits(session))
            .collect();
        lost.sort_by(|left, right| detection_order(left).cmp(&detection_order(right)));

        let mut groups = group_members(&lost);
        let ungrouped: Vec<SessionId> = lost
            .iter()
            .filter(|session| loss_group_of(session).is_none())
            .map(|session| session.id.clone())
            .collect();

        let members = if params.preflight {
            let candidates = self.preflight_members(&mut lost).await;
            let recoverable = recoverable_per_group(&candidates);
            for group in &mut groups {
                group.recoverable = Some(recoverable.get(&group.id).copied().unwrap_or(0));
            }
            Some(candidates)
        } else {
            None
        };
        Ok(SessionLossGroupsResult {
            groups,
            ungrouped,
            members,
        })
    }

    /// The preflight of every member in `lost`, in the order given.
    async fn preflight_members(&self, lost: &mut [SessionInfo]) -> Vec<RecoveryCandidate> {
        self.enrich_native_activity(lost).await;
        let search_path = self.refreshed_search_path().await;
        let probes = ProbeMemo::default();
        let mut candidates = Vec::with_capacity(lost.len());
        for session in lost.iter() {
            let verdict = self.would_resume(&session.id, &search_path, &probes).await;
            candidates.push(candidate(session, verdict));
        }
        candidates
    }
}

/// The answer of a successful dry run.
struct RecoveryVerdict {
    /// An error code the resume may still return because it needs an effect
    /// the dry run does not perform.
    advisory: Option<String>,
}

/// The sessions one call selects.
enum Selection {
    Every,
    Since(OffsetDateTime),
    Group(String),
    Ids(Vec<SessionId>),
}

impl Selection {
    fn parse(params: &SessionLossGroupsParams) -> Result<Self, ProtocolError> {
        let selectors = usize::from(params.since.is_some())
            + usize::from(params.group.is_some())
            + usize::from(params.session_ids.is_some());
        if selectors > 1 {
            return Err(ProtocolError::bad_request(
                "session.loss_groups takes at most one of since, group and session_ids",
            ));
        }
        if let Some(since) = &params.since {
            let parsed = OffsetDateTime::parse(since, &Rfc3339).map_err(|error| {
                ProtocolError::bad_request(format!(
                    "session.loss_groups since is not an RFC 3339 time: {error}"
                ))
            })?;
            return Ok(Self::Since(parsed));
        }
        if let Some(group) = &params.group {
            return Ok(Self::Group(group.clone()));
        }
        if let Some(ids) = &params.session_ids {
            if ids.len() > MAX_LOSS_GROUP_SESSIONS {
                return Err(ProtocolError::bad_request(format!(
                    "session.loss_groups names {} sessions, above the {MAX_LOSS_GROUP_SESSIONS} session cap",
                    ids.len()
                )));
            }
            return Ok(Self::Ids(ids.clone()));
        }
        Ok(Self::Every)
    }

    /// Whether `session` is lost and selected.
    fn admits(&self, session: &SessionInfo) -> bool {
        let Some(runtime) = session.runtime.as_ref() else {
            return false;
        };
        if runtime.state != RuntimeState::Lost || session.external == Some(true) {
            return false;
        }
        match self {
            Self::Every => true,
            Self::Since(since) => detected_at(session).is_some_and(|time| time >= *since),
            Self::Group(group) => runtime.loss_group.as_deref() == Some(group.as_str()),
            Self::Ids(ids) => ids.contains(&session.id),
        }
    }
}

fn loss_group_of(session: &SessionInfo) -> Option<&str> {
    session.runtime.as_ref()?.loss_group.as_deref()
}

fn detected_at(session: &SessionInfo) -> Option<OffsetDateTime> {
    let text = session.runtime.as_ref()?.loss_detected_at.as_deref()?;
    OffsetDateTime::parse(text, &Rfc3339).ok()
}

/// Detection time first, with an unrecorded time last, then id.
fn detection_order(session: &SessionInfo) -> (bool, Option<OffsetDateTime>, &str) {
    let time = detected_at(session);
    (time.is_none(), time, session.id.0.as_str())
}

/// The cause a member counts under: the manager's verdict, else the loss
/// cause, else the reason the loss was classified with.
fn cause_key(session: &SessionInfo) -> String {
    let Some(runtime) = session.runtime.as_ref() else {
        return UNKNOWN_LOSS_CAUSE.to_owned();
    };
    runtime
        .exit
        .as_ref()
        .map(|exit| exit.cause.clone())
        .or_else(|| runtime.loss_cause.clone())
        .or_else(|| runtime.loss_reason.clone())
        .unwrap_or_else(|| UNKNOWN_LOSS_CAUSE.to_owned())
}

/// Groups the sorted `lost` sessions that carry a group, oldest group first.
fn group_members(lost: &[SessionInfo]) -> Vec<LossGroup> {
    let mut by_group: BTreeMap<&str, Vec<&SessionInfo>> = BTreeMap::new();
    for session in lost {
        if let Some(group) = loss_group_of(session) {
            by_group.entry(group).or_default().push(session);
        }
    }
    let mut groups: Vec<LossGroup> = by_group
        .into_iter()
        .map(|(id, members)| {
            let detected: Vec<&str> = members
                .iter()
                .filter_map(|member| member.runtime.as_ref()?.loss_detected_at.as_deref())
                .collect();
            let mut causes = BTreeMap::new();
            for member in &members {
                *causes.entry(cause_key(member)).or_insert(0_u32) += 1;
            }
            LossGroup {
                id: id.to_owned(),
                first_detected_at: detected.first().copied().unwrap_or_default().to_owned(),
                last_detected_at: detected.last().copied().unwrap_or_default().to_owned(),
                earliest_ended_at: members
                    .iter()
                    .filter_map(|member| member.runtime.as_ref()?.exit.as_ref()?.ended_at.clone())
                    .min(),
                causes,
                members: members.iter().map(|member| member.id.clone()).collect(),
                recoverable: None,
            }
        })
        .collect();
    groups.sort_by(|left, right| {
        (&left.first_detected_at, &left.id).cmp(&(&right.first_detected_at, &right.id))
    });
    groups
}

fn recoverable_per_group(candidates: &[RecoveryCandidate]) -> BTreeMap<String, u32> {
    let mut counts = BTreeMap::new();
    for candidate in candidates {
        if let (Some(group), RecoveryOutcome::WouldRecover) =
            (candidate.loss_group.as_ref(), candidate.outcome)
        {
            *counts.entry(group.clone()).or_insert(0) += 1;
        }
    }
    counts
}

/// The report line of one session from its dry-run verdict.
fn candidate(
    session: &SessionInfo,
    verdict: Result<RecoveryVerdict, ProtocolError>,
) -> RecoveryCandidate {
    let runtime = session.runtime.as_ref();
    let (outcome, reason, relaunch) = match verdict {
        Ok(verdict) => (RecoveryOutcome::WouldRecover, verdict.advisory, None),
        Err(error) => (
            RecoveryOutcome::NotRecoverable,
            Some(error.code),
            Some(RecoveryRelaunch {
                agent: session.agent.clone(),
                cwd: session.cwd.clone(),
                name: session.name.clone(),
                project_id: session.project_id.clone(),
                worktree_path: session.worktree_path.clone(),
            }),
        ),
    };
    RecoveryCandidate {
        session_id: session.id.clone(),
        name: session.name.clone(),
        agent: session.agent.clone(),
        cwd: session.cwd.clone(),
        loss_group: runtime.and_then(|runtime| runtime.loss_group.clone()),
        loss_detected_at: runtime.and_then(|runtime| runtime.loss_detected_at.clone()),
        loss_message: session.loss_message().unwrap_or_default(),
        outcome,
        reason,
        native_session_id: session.native_session_id.clone(),
        native_session_path: session.native_session_path.clone(),
        native_last_activity_at: session.native_last_activity_at.clone(),
        relaunch,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use protocol::{PackageDigest, PackageId, PackageIdentity, PackageVersion, RuntimeId};

    use super::*;
    use crate::agent::host::{DefinitionOrigin, DefinitionParts, InputReadiness, LaunchProgram};
    use crate::agent::InputRules;
    use crate::detect::generic_shell_manifest;

    const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

    /// A package runtime `acme` served by package version `version`.
    fn definition_at(version: &str) -> RuntimeDefinition {
        RuntimeDefinition::new(DefinitionParts {
            runtime_id: RuntimeId::parse("acme").expect("valid runtime id"),
            origin: DefinitionOrigin::Package {
                package: PackageIdentity {
                    id: PackageId::parse("acme.runtime").expect("valid package id"),
                    version: PackageVersion::parse(version).expect("valid version"),
                },
                digest: PackageDigest::parse(DIGEST).expect("valid digest"),
            },
            display_name: "Acme".to_owned(),
            program: LaunchProgram::Fixed("/bin/sh".to_owned()),
            default_args: Vec::new(),
            input_rules: InputRules::unrestricted(false, Duration::ZERO),
            input_readiness: InputReadiness::BracketedPaste,
            submit_delay_configurable: false,
            manifest: Arc::new(generic_shell_manifest().clone()),
            native: None,
            prompt_arg: false,
            version_probe_parser: None,
            version_probe_policy: None,
            integration: None,
        })
        .expect("valid package definition")
    }

    fn probe_environment() -> ProbeEnvironment {
        let base = crate::runtime::environment::base_environment(
            pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST,
            &crate::runtime::environment::EnvironmentSource::Process,
        )
        .expect("the default allowlist builds");
        ProbeEnvironment::for_launch(&base, &[], crate::agent::process_search_path().as_deref())
    }

    fn cached(probes: &ProbeMemo) -> usize {
        probes
            .entries
            .lock()
            .expect("the memo is not poisoned")
            .len()
    }

    /// Members pinned to different package versions of one runtime never
    /// share a cached verdict; members of one version do.
    #[test]
    fn package_versions_of_one_runtime_do_not_share_a_verdict() {
        let probes = ProbeMemo::default();
        let environment = probe_environment();
        let older = definition_at("1.0.0");
        let newer = definition_at("1.0.1");

        let _ = probes.validate(&older, "/bin/sh", &environment);
        let _ = probes.validate(&older, "/bin/sh", &environment);
        assert_eq!(cached(&probes), 1, "one version shares its verdict");

        let _ = probes.validate(&newer, "/bin/sh", &environment);
        assert_eq!(cached(&probes), 2, "another version is validated itself");
    }
}
