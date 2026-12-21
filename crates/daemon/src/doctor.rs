//! Daemon-local environment health checks.
//!
//! The host-probe logic is shared with the CLI `doctor` command via the
//! `hostcheck` crate; this module only selects which checks to run on the host
//! that owns the agent runtime and assembles them into a [`DoctorReport`].

use std::borrow::Cow;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hostcheck::{OverlayChecks, StandardCheckInputs, Supervision, WorkerCandidate, WorkerSource};
use package::registry::{PackageProvenance, RetainedDigests};
use protocol::{
    DoctorCheck, DoctorReport, DoctorStatus, IntegrationDoctorParams, IntegrationFindingCode,
    IntegrationInstallState, QuarantineReason, RuntimeId, MAX_CONTROL_LINE_BYTES,
};

use crate::agent::host::VersionRefusal;
use crate::capabilities::ProbeClock;
use crate::catalog_anchor::{AnchorFault, CatalogTrust, IndexTrust};
use crate::governance::{HostGovernanceDiagnostic, HostGovernanceService};
use crate::session::{ActiveSupervision, RejectedLinesState};
use crate::Paths;

/// Name of the check that reports live sessions with a process that left the
/// PTY's POSIX session as a daemon.
const PLACEMENT_ESCAPE_CHECK: &str = "placement_escape";

/// Most sessions the placement check names in its detail.
const MAX_PLACEMENT_SESSIONS_LISTED: usize = 8;

/// Name of the check that states the session rights guardrail and its limit.
const SESSION_RIGHTS_CHECK: &str = "session_rights";

/// Name of the check that reports the metadata-store lines no loader accepts.
const METADATA_STORE_REJECTED_LINES_CHECK: &str = "metadata_store_rejected_lines";

/// The bounded daemon doctor task did not produce a report.
///
/// This deliberately omits Tokio's join details because a task panic payload
/// must not become part of a public diagnostic surface.
#[derive(Debug, thiserror::Error)]
#[error("daemon doctor host-check task failed")]
pub struct DoctorReportError;

/// Build a daemon-local doctor report on the host that owns the agent runtime.
///
/// # Errors
///
/// Returns [`DoctorReportError`] when the bounded blocking host-check task fails.
///
/// `supervision` is the worker supervision the daemon runs with, or `None`
/// when it has none. `catalog_trust` is what the daemon loaded to authorize
/// official packages. `overlays` is the state of the overlays the daemon was
/// started with.
#[expect(
    clippy::too_many_arguments,
    reason = "Each argument is a distinct piece of daemon state the report reads."
)]
pub(crate) async fn report_with_memory(
    paths: &Paths,
    governance: &HostGovernanceService,
    supervision: Option<ActiveSupervision>,
    catalog_trust: &CatalogTrust,
    profiles: &crate::agent::ProfileRegistry,
    base_env: pohunek_worker_protocol::BaseEnv,
    search_path: Option<std::ffi::OsString>,
    overlays: OverlayChecks<'_>,
    include_profile_homes: bool,
    rejected_lines: RejectedLinesState,
    placements: &[(protocol::SessionId, protocol::SessionPlacement)],
    root_findings: &crate::session::rights::RootFindings,
    probe_clock: &ProbeClock,
    probe_budget: Duration,
    referenced: Option<&RetainedDigests>,
    memory_checks: Vec<DoctorCheck>,
) -> Result<DoctorReport, DoctorReportError> {
    let paths = paths.clone();
    let doctor_paths = paths.clone();
    let listener_checks = hostcheck::overlay_checks::listener_checks(overlays);
    let overlay_diagnostics = overlays.diagnostics.to_vec();
    let overlays_from_file = overlays.from_file;
    let mode = supervision_mode(supervision.as_ref());
    let worker_units = supervision.as_ref().is_some_and(|active| active.native);
    let worker = supervision.map(|active| WorkerCandidate {
        path: active.worker_executable,
        source: WorkerSource::Supervision,
    });
    let standard_search_path = search_path.clone();
    let mut checks = tokio::task::spawn_blocking(move || {
        let mut checks = standard_checks(
            &paths,
            worker.as_ref(),
            mode,
            OverlayChecks {
                diagnostics: &overlay_diagnostics,
                from_file: overlays_from_file,
            },
            standard_search_path.as_deref(),
        );
        let readiness = worker_readiness_check(worker.as_ref());
        if let Some(existing) = checks
            .iter_mut()
            .find(|existing| existing.name == hostcheck::WORKER_EXECUTABLE_CHECK)
        {
            *existing = readiness;
        } else {
            checks.push(readiness);
        }
        checks
    })
    .await
    .map_err(|_error| DoctorReportError)?;
    checks.extend(listener_checks);
    let profiles = profiles.clone();
    let probe_clock = probe_clock.clone();
    checks.extend(
        tokio::task::spawn_blocking(move || {
            profile_checks(
                &profiles,
                &base_env,
                include_profile_homes,
                &probe_clock,
                probe_budget,
                search_path.as_deref(),
            )
        })
            .await
            .unwrap_or_else(|_| vec![check("agent_profiles", DoctorStatus::Fail, "Configured agent profiles could not be inspected; check daemon logs and profile ownership.")]),
    );
    checks.extend(governance_checks(governance.diagnose().await));
    checks.push(catalog_trust_check(catalog_trust));
    checks.extend(index_channel_check(catalog_trust));
    checks.push(plugin_index_check(&doctor_paths, catalog_trust, referenced));
    checks.push(rejected_lines_check(rejected_lines));
    checks.push(placement_check(placements));
    checks.push(session_rights_check(worker_units, root_findings));
    checks.extend(memory_checks);
    Ok(bounded_report(checks))
}

/// [`report_with_memory`] for a daemon that reports no memory checks.
///
/// # Errors
///
/// Returns [`DoctorReportError`] when the bounded blocking host-check task fails.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "Each argument is a distinct piece of daemon state the report reads."
)]
pub(crate) async fn report(
    paths: &Paths,
    governance: &HostGovernanceService,
    supervision: Option<ActiveSupervision>,
    catalog_trust: &CatalogTrust,
    profiles: &crate::agent::ProfileRegistry,
    base_env: pohunek_worker_protocol::BaseEnv,
    search_path: Option<std::ffi::OsString>,
    overlays: OverlayChecks<'_>,
    include_profile_homes: bool,
    rejected_lines: RejectedLinesState,
    placements: &[(protocol::SessionId, protocol::SessionPlacement)],
    root_findings: &crate::session::rights::RootFindings,
    probe_clock: &ProbeClock,
    probe_budget: Duration,
    referenced: Option<&RetainedDigests>,
) -> Result<DoctorReport, DoctorReportError> {
    report_with_memory(
        paths,
        governance,
        supervision,
        catalog_trust,
        profiles,
        base_env,
        search_path,
        overlays,
        include_profile_homes,
        rejected_lines,
        placements,
        root_findings,
        probe_clock,
        probe_budget,
        referenced,
        Vec::new(),
    )
    .await
}

/// Space held for the response envelope around the JSON doctor report.
const DOCTOR_RESPONSE_HEADROOM_BYTES: usize = 1024;
const MAX_DOCTOR_REPORT_BYTES: usize = MAX_CONTROL_LINE_BYTES - DOCTOR_RESPONSE_HEADROOM_BYTES;

/// Keep the report inside the control-line limit and make omitted findings explicit.
fn bounded_report(checks: Vec<DoctorCheck>) -> DoctorReport {
    let report = DoctorReport::from_checks(checks.clone());
    if serde_json::to_vec(&report)
        .is_ok_and(|serialized| serialized.len() <= MAX_DOCTOR_REPORT_BYTES)
    {
        return report;
    }

    let truncated = DoctorCheck::new(
        "doctor_checks_truncated",
        DoctorStatus::Fail,
        "Doctor findings exceeded the response-size limit; some checks were omitted.",
    );
    let truncated_bytes = serde_json::to_vec(&truncated).unwrap_or_default();
    let template_bytes =
        serde_json::to_vec(&DoctorReport::from_checks(vec![truncated.clone()])).unwrap_or_default();
    let report_overhead = template_bytes.len().saturating_sub(truncated_bytes.len());
    let mut retained = Vec::new();
    let mut serialized_len = report_overhead.saturating_add(truncated_bytes.len());
    for check in checks {
        let check_bytes = serde_json::to_vec(&check).unwrap_or_default();
        let next_len = serialized_len
            .saturating_add(check_bytes.len())
            .saturating_add(1);
        if next_len > MAX_DOCTOR_REPORT_BYTES {
            break;
        }
        retained.push(check);
        serialized_len = next_len;
    }
    retained.push(truncated);
    DoctorReport::from_checks(retained)
}

/// The launchd-relevant supervision mode: native jobs, direct children, or
/// unknown when the daemon has no worker supervision.
fn supervision_mode(active: Option<&ActiveSupervision>) -> Supervision {
    match active {
        Some(active) if active.native => Supervision::Native,
        Some(_) => Supervision::Subprocess,
        None => Supervision::Unknown,
    }
}

/// The version probes of one doctor run: the entry the budget they share is
/// measured from, that budget, and the clock both the entry and every deadline
/// are read from.
#[derive(Clone, Copy)]
struct DoctorProbes<'a> {
    started: Instant,
    budget: Duration,
    clock: &'a ProbeClock,
    /// Where the daemon resolves agent executables.
    search_path: Option<&'a std::ffi::OsStr>,
}

/// Check configured profile resolution and the readiness of optional providers.
fn profile_checks(
    profiles: &crate::agent::ProfileRegistry,
    base_env: &pohunek_worker_protocol::BaseEnv,
    include_profile_homes: bool,
    clock: &ProbeClock,
    budget: Duration,
    search_path: Option<&std::ffi::OsStr>,
) -> Vec<DoctorCheck> {
    let mut checks = embedded_manifest_checks();
    checks.extend(manifest_override_checks(profiles));
    let probes = DoctorProbes {
        // The entry is read from the same clock the probes are, so a scenario
        // clock bounds the aggregate budget in virtual time and no real-time
        // read can race the host.
        started: clock.now(),
        budget,
        clock,
        search_path,
    };
    let configured = match profiles.doctor_profiles() {
        Ok(configured) => configured,
        Err(detail) => {
            checks.push(check("agent_profiles", DoctorStatus::Fail, detail));
            checks.extend(integration_checks(
                profiles,
                base_env,
                false,
                &[],
                probes.search_path,
            ));
            return checks;
        }
    };
    configured_checks(
        profiles,
        base_env,
        include_profile_homes,
        configured,
        checks,
        probes,
    )
}

fn configured_checks(
    profiles: &crate::agent::ProfileRegistry,
    base_env: &pohunek_worker_protocol::BaseEnv,
    include_profile_homes: bool,
    configured: Vec<(
        String,
        Result<crate::agent::ResolvedAgent, crate::agent::DoctorProfileError>,
    )>,
    mut checks: Vec<DoctorCheck>,
    probes: DoctorProbes<'_>,
) -> Vec<DoctorCheck> {
    let configured_names: std::collections::HashSet<String> =
        configured.iter().map(|(name, _)| name.clone()).collect();
    let hermes_profiles: Vec<String> = configured
        .iter()
        .filter_map(|(name, result)| match result {
            Ok(agent) if agent.base.as_str() == RuntimeId::HERMES => Some(name.clone()),
            _ => None,
        })
        .collect();
    checks.extend(configured_profile_checks(
        profiles, base_env, configured, probes,
    ));
    checks.extend(optional_runtime_checks(
        profiles,
        base_env,
        &configured_names,
        probes,
    ));
    checks.extend(integration_checks(
        profiles,
        base_env,
        include_profile_homes,
        &hermes_profiles,
        probes.search_path,
    ));
    checks
}

fn configured_profile_checks(
    profiles: &crate::agent::ProfileRegistry,
    base_env: &pohunek_worker_protocol::BaseEnv,
    configured: Vec<(
        String,
        Result<crate::agent::ResolvedAgent, crate::agent::DoctorProfileError>,
    )>,
    probes: DoctorProbes<'_>,
) -> Vec<DoctorCheck> {
    configured
        .into_iter()
        .map(|(name, result)| {
            let (result, readiness_lost) = match result {
                Ok(agent) => (
                    profile_runtime_check(profiles, &agent, base_env, probes),
                    agent.override_lacks_screen_readiness(),
                ),
                Err(crate::agent::DoctorProfileError::RuntimeUnavailable) => {
                    (Err(RuntimeFailure::PinnedRuntime), false)
                }
                Err(crate::agent::DoctorProfileError::Invalid) => {
                    (Err(RuntimeFailure::Profile), false)
                }
            };
            let (status, detail) = match result {
                Ok(()) if readiness_lost => (
                    DoctorStatus::Warn,
                    Cow::Borrowed(PROFILE_WITHOUT_SCREEN_READINESS),
                ),
                result => configured_profile_result(result),
            };
            DoctorCheck::new(
                format!("agent_profile_{}", safe_profile_name(&name)),
                status,
                detail,
            )
        })
        .collect()
}

/// Doctor detail of a profile whose override manifest cannot report the screen
/// readiness its base runtime declares (`input.ready = "screen_idle"`).
const PROFILE_WITHOUT_SCREEN_READINESS: &str =
    pohunek_service_config::preflight::PROFILE_WITHOUT_SCREEN_READINESS_DETAIL;

fn configured_profile_result(
    result: Result<(), RuntimeFailure>,
) -> (DoctorStatus, Cow<'static, str>) {
    let (status, detail) = match result {
        Ok(()) => (
            DoctorStatus::Ok,
            "Configured profile and runtime are ready.",
        ),
        Err(RuntimeFailure::OptionalMissing) => (
            DoctorStatus::Fail,
            "The configured profile runtime is unavailable; repair the profile or install its runtime.",
        ),
        Err(RuntimeFailure::PinnedRuntime) => (
            DoctorStatus::Fail,
            "The pinned runtime is unavailable; install or select its pinned package again.",
        ),
        Err(RuntimeFailure::Profile) => (
            DoctorStatus::Fail,
            "The profile is malformed or cannot be resolved securely; repair its file or permissions.",
        ),
        Err(RuntimeFailure::Executable) => (
            DoctorStatus::Fail,
            "The configured executable is missing; install it or repair the profile.",
        ),
        Err(RuntimeFailure::ExecutableRefused(detail)) => {
            return (
                DoctorStatus::Fail,
                Cow::Owned(format!(
                    "The configured executable cannot be used: {detail}; install it in a trusted location or repair the profile."
                )),
            );
        }
        Err(RuntimeFailure::Refused(refusal)) => {
            return (
                DoctorStatus::Fail,
                Cow::Owned(version_refusal_detail("The configured executable", refusal)),
            );
        }
        Err(RuntimeFailure::Untested {
            version,
            min,
            below,
        }) => {
            return (
                DoctorStatus::Warn,
                Cow::Owned(format!(
                    "The configured executable reports version {version}, a forward-compatible release newer than its runtime's declared range [{min}, {below}); it launches untested."
                )),
            );
        }
        Err(RuntimeFailure::Version) => (
            DoctorStatus::Fail,
            "The configured executable's version probe failed; repair the profile or runtime installation. If the configured program is a wrapper, it must answer the runtime package's version-probe arguments without the profile's fixed arguments.",
        ),
        Err(RuntimeFailure::ProbeDeadline) => (
            DoctorStatus::Fail,
            "The configured executable's version check did not finish within its deadline; its version command must finish offline in a cleared environment. If the program is a wrapper or reaches a network service at start, point the profile's program at a launcher whose version command answers without it.",
        ),
        Err(RuntimeFailure::ProbeBudget) => (
            DoctorStatus::Fail,
            "The configured runtime version was not checked because the doctor probe budget was exhausted.",
        ),
        Err(RuntimeFailure::DispatchUnresolved) => (
            DoctorStatus::Fail,
            "The configured program is a version-manager shim with no installed release of the agent; run the agent once in a login shell so its version manager installs it. The version check never installs or updates a tool.",
        ),
    };
    (status, Cow::Borrowed(detail))
}

/// Doctor detail of a probe whose output names no supported release: the
/// parsed release and the declared range, or that the output did not parse.
/// Raw probe output never reaches the detail.
fn version_refusal_detail(subject: &str, refusal: VersionRefusal) -> String {
    match refusal {
        VersionRefusal::OutOfRange(range) => match &range.below {
            Some(below) => format!(
                "{subject} reports version {}, outside its runtime's supported range [{}, {below}); install a release in that range or update the runtime package.",
                range.version, range.min
            ),
            None => format!(
                "{subject} reports version {}, below its runtime's supported minimum {}; install a release at or above it or update the runtime package.",
                range.version, range.min
            ),
        },
        VersionRefusal::Unparseable => format!(
            "{subject}'s version output does not match its runtime's declared format; the configured program must print its release in the format its runtime package declares. If the configured program is a wrapper, it must answer the runtime package's version-probe arguments without the profile's fixed arguments."
        ),
        VersionRefusal::PrereleaseBelowMin(range) => format!(
            "{subject} reports version {}, a pre-release of {} that sorts below its runtime's supported minimum {}; the release it leads to is supported, so install that release or update the runtime package.",
            range.version,
            range.version.release(),
            range.min
        ),
        VersionRefusal::Denied(range) => format!(
            "{subject} reports version {}, which its runtime package denies as a known-broken release; install another supported release or update the runtime package.",
            range.version
        ),
    }
}

fn optional_runtime_checks(
    profiles: &crate::agent::ProfileRegistry,
    base_env: &pohunek_worker_protocol::BaseEnv,
    configured_names: &std::collections::HashSet<String>,
    probes: DoctorProbes<'_>,
) -> Vec<DoctorCheck> {
    crate::agent::host::RESERVED_RUNTIME_IDS
        .iter()
        .copied()
        .filter(|name| *name != protocol::RuntimeId::SHELL && !configured_names.contains(*name))
        .map(|name| {
            let result = profiles
                .resolve_agent(name)
                .map_or(Err(RuntimeFailure::OptionalMissing), |agent| {
                    profile_runtime_check(profiles, &agent, base_env, probes)
                });
            let (status, detail) = optional_runtime_result(result);
            DoctorCheck::new(format!("agent_runtime_{name}"), status, detail)
        })
        .collect()
}

fn optional_runtime_result(
    result: Result<(), RuntimeFailure>,
) -> (DoctorStatus, Cow<'static, str>) {
    let (status, detail) = match result {
        Ok(()) => (DoctorStatus::Ok, "Optional provider runtime is ready."),
        Err(RuntimeFailure::Executable) => (
            DoctorStatus::Warn,
            "Optional provider executable is missing; install it only if you use this agent.",
        ),
        Err(RuntimeFailure::ExecutableRefused(detail)) => {
            return (
                DoctorStatus::Warn,
                Cow::Owned(format!(
                    "Optional provider executable cannot be used: {detail}; repair it only if you use this agent."
                )),
            );
        }
        Err(RuntimeFailure::Refused(refusal)) => {
            return (
                DoctorStatus::Fail,
                Cow::Owned(version_refusal_detail("The optional provider", refusal)),
            );
        }
        Err(RuntimeFailure::Untested {
            version,
            min,
            below,
        }) => {
            return (
                DoctorStatus::Warn,
                Cow::Owned(format!(
                    "The optional provider reports version {version}, a forward-compatible release newer than its runtime's declared range [{min}, {below}); it launches untested."
                )),
            );
        }
        Err(RuntimeFailure::Version) => (
            DoctorStatus::Fail,
            "Optional provider's version probe failed; repair or reinstall the provider. If the configured program is a wrapper, it must answer the runtime package's version-probe arguments without the profile's fixed arguments.",
        ),
        Err(RuntimeFailure::PinnedRuntime) => (
            DoctorStatus::Fail,
            "The pinned runtime is unavailable; install or select its pinned package again.",
        ),
        Err(RuntimeFailure::Profile) => (
            DoctorStatus::Fail,
            "The profile is malformed or cannot be resolved securely; repair its file or permissions.",
        ),
        Err(RuntimeFailure::OptionalMissing) => (
            DoctorStatus::Warn,
            "Optional provider is not installed; install it only if you use this agent.",
        ),
        Err(RuntimeFailure::ProbeDeadline) => (
            DoctorStatus::Fail,
            "Optional provider's version check did not finish within its deadline; its version command must finish offline in a cleared environment. If the program is a wrapper or reaches a network service at start, point the profile's program at a launcher whose version command answers without it.",
        ),
        Err(RuntimeFailure::ProbeBudget) => (
            DoctorStatus::Warn,
            "Optional provider version was not checked because the doctor probe budget was exhausted.",
        ),
        Err(RuntimeFailure::DispatchUnresolved) => (
            DoctorStatus::Warn,
            "The optional provider's program is a version-manager shim with no installed release of the agent; run the agent once in a login shell so its version manager installs it. The version check never installs or updates a tool.",
        ),
    };
    (status, Cow::Borrowed(detail))
}

/// Add redacted hook-integration readiness using the launch-equivalent homes.
fn integration_checks(
    profiles: &crate::agent::ProfileRegistry,
    base_env: &pohunek_worker_protocol::BaseEnv,
    include_profile_homes: bool,
    hermes_profiles: &[String],
    search_path: Option<&std::ffi::OsStr>,
) -> Vec<DoctorCheck> {
    let params = IntegrationDoctorParams {
        agent: None,
        profile: None,
        all_profiles: include_profile_homes,
    };
    let homes = crate::integration::ConfigHomes::new(profiles.clone(), base_env.clone());
    let mut checks = match crate::integration::doctor_in_noted(&homes, params, search_path) {
        Ok(report) => report
            .iter()
            .map(|(diagnosis, note)| integration_agent_check(diagnosis, *note))
            .collect(),
        Err(_) => vec![check(
            "agent_integrations",
            DoctorStatus::Fail,
            "Provider integrations could not be safely inspected; check daemon logs and configuration ownership.",
        )],
    };
    if include_profile_homes {
        checks.extend(hermes_profiles.iter().map(|name| {
            DoctorCheck::new(
                format!("agent_integration_hermes_profile_{}", safe_profile_name(name)),
                DoctorStatus::Warn,
                "Hermes hook integration is unverified; this configured profile uses CLI-managed hooks, and the daemon has no inspection policy for its config home. Review its hook setup with Hermes's supported local tooling.",
            )
        }));
    }
    checks
}

/// Convert one typed integration diagnosis without exposing inspected paths or prose.
fn integration_agent_check(
    diagnosis: &protocol::IntegrationAgentDoctor,
    note: Option<&str>,
) -> DoctorCheck {
    let runtime = diagnosis.agent.as_wire();
    let selector = diagnosis
        .home
        .as_ref()
        .and_then(|home| home.selector.as_ref());
    let profile = match selector {
        Some(protocol::IntegrationSelector::Profile { name }) => Some(name.as_str()),
        Some(protocol::IntegrationSelector::Default) | None => None,
    };
    let target = profile
        .map(|name| format!("_profile_{}", safe_profile_name(name)))
        .unwrap_or_default();
    let name = format!("agent_integration_{runtime}{target}");
    let recovery = profile.map_or_else(
        || format!("pohunek integration install --agent {runtime}"),
        |profile| format!("pohunek integration install --agent {runtime} --profile {profile}"),
    );
    let shared_profiles = diagnosis
        .home
        .as_ref()
        .map_or(0, |home| home.profiles.len().saturating_sub(1));
    let repair_required = diagnosis.status.as_ref().is_some_and(|status| {
        status.recovery == protocol::IntegrationRecovery::RepairConfiguration
    });
    let ambiguous_owner = diagnosis
        .findings
        .iter()
        .any(crate::integration::is_ambiguous_owner);
    // A warning-severity finding names a state with its own fix that is not
    // a broken install, so it never counts as malformed.
    let has_security_or_malformed_finding = diagnosis.findings.iter().any(|finding| {
        !crate::integration::is_ambiguous_owner(finding)
            && finding.severity != protocol::IntegrationFindingSeverity::Warning
            && matches!(
                finding.code,
                IntegrationFindingCode::ConfigRootInvalid
                    | IntegrationFindingCode::ProviderConfigInvalid
                    | IntegrationFindingCode::HookSocketPathInvalid
                    | IntegrationFindingCode::UnsafeInstallerLock
                    | IntegrationFindingCode::DisplacedOriginalLeftBehind
                    | IntegrationFindingCode::QuarantineScanIncomplete
            )
            || (finding.code == IntegrationFindingCode::AssetUnsafe && repair_required)
    });
    // Below a busy inspection, a shared home and a malformed or unsafe one, a
    // warning is reported with its own remedy.
    if diagnosis.status.is_some() && !ambiguous_owner && !has_security_or_malformed_finding {
        if let Some(remedy) = warning_remedy(diagnosis) {
            let detail = format!("Managed integration needs attention: {remedy}.");
            return DoctorCheck::new(name, DoctorStatus::Warn, &detail);
        }
    }
    let (status, detail) = match &diagnosis.status {
        None => (
            DoctorStatus::Warn,
            "Integration inspection is busy; retry doctor after the current install or uninstall finishes.".to_owned(),
        ),
        Some(_) if ambiguous_owner && !has_security_or_malformed_finding => (
            DoctorStatus::Warn,
            format!("The config home is reached by several runtimes through the same integration handler, so it is attributed to none of them; name the runtime with `--agent {runtime}` (for example `{recovery}`) or give the runtimes different config homes."),
        ),
        Some(_) if has_security_or_malformed_finding => (
            DoctorStatus::Fail,
            format!("Provider integration state is malformed, unsafe, or incomplete; repair it before running `{recovery}`."),
        ),
        Some(status) if status.state == IntegrationInstallState::Current && diagnosis.ok => (
            DoctorStatus::Ok,
            "Managed integration is current.".to_owned(),
        ),
        Some(status) if status.state == IntegrationInstallState::NotInstalled => (
            DoctorStatus::Warn,
            format!("Managed integration is absent; install it if hooks are needed with `{recovery}`."),
        ),
        Some(status) => {
            let state = if status.state == IntegrationInstallState::Outdated {
                "outdated"
            } else {
                "unhealthy"
            };
            let shared = if shared_profiles == 0 {
                String::new()
            } else {
                format!(" This home is shared with {shared_profiles} other configured profile(s).")
            };
            let note = note.map(|note| format!(" {note}")).unwrap_or_default();
            (
                DoctorStatus::Warn,
                format!("Managed integration is {state}; repair provider configuration if needed, then run `{recovery}`.{shared}{note}"),
            )
        }
    };
    DoctorCheck::new(name, status, &detail)
}

/// The remedy of the first warning-severity finding of `diagnosis`.
///
/// A warning names a state with its own fix that is not a broken install
/// (for a launch-injected integration: hooks an earlier install left
/// registered, the user's own switch that turns hooks off, settings that cannot
/// be inspected), so its remediation, which names no path, is the check's
/// detail instead of an install. With several, the first is reported.
fn warning_remedy(diagnosis: &protocol::IntegrationAgentDoctor) -> Option<&str> {
    diagnosis
        .findings
        .iter()
        .filter(|finding| finding.severity == protocol::IntegrationFindingSeverity::Warning)
        .find_map(|finding| finding.remediation.as_deref())
}

/// Validate the canonical embedded manifest sources without invoking their panic-on-error loaders.
fn embedded_manifest_checks() -> Vec<DoctorCheck> {
    crate::detect::embedded_manifest_sources()
        .into_iter()
        .map(|(runtime, source)| {
            let (status, detail) = match crate::detect::Manifest::parse_str(source) {
                Ok(_) => (
                    DoctorStatus::Ok,
                    "Embedded detection manifest is valid.".to_owned(),
                ),
                Err(error) => (
                    DoctorStatus::Fail,
                    format!(
                        "Embedded detection manifest is invalid ({}); repair the daemon build input.",
                        crate::detect::bounded_diagnostic(&error.to_string())
                    ),
                ),
            };
            DoctorCheck::new(format!("agent_manifest_embedded_{runtime}"), status, detail)
        })
        .collect()
}

/// Report host overrides validated by the profile layer's launch-equivalent resolver.
fn manifest_override_checks(profiles: &crate::agent::ProfileRegistry) -> Vec<DoctorCheck> {
    match profiles.doctor_manifest_overrides() {
        Ok(overrides) => overrides
            .into_iter()
            .map(|(name, referenced, result)| {
                let (status, detail) = match result {
                    Ok(true) => (
                        DoctorStatus::Ok,
                        "Manifest override is valid and intentionally disables detection."
                            .to_owned(),
                    ),
                    Ok(false) if referenced => (
                        DoctorStatus::Ok,
                        "Manifest override is valid and takes precedence for its configured profile."
                            .to_owned(),
                    ),
                    Ok(false) => (
                        DoctorStatus::Ok,
                        "Unreferenced manifest override is valid.".to_owned(),
                    ),
                    Err(crate::agent::DoctorManifestError::Invalid { detail }) if referenced => (
                        DoctorStatus::Fail,
                        format!(
                            "A configured profile references a missing or invalid manifest override ({detail}); repair the override."
                        ),
                    ),
                    Err(crate::agent::DoctorManifestError::Invalid { detail }) => (
                        DoctorStatus::Warn,
                        format!(
                            "An unreferenced manifest override is invalid ({detail}); repair or remove it."
                        ),
                    ),
                };
                DoctorCheck::new(
                    format!("agent_manifest_override_{}", safe_profile_name(&name)),
                    status,
                    detail,
                )
            })
            .collect(),
        Err(detail) => vec![check(
            "agent_manifest_overrides",
            DoctorStatus::Fail,
            detail,
        )],
    }
}

#[derive(Clone)]
enum RuntimeFailure {
    OptionalMissing,
    Profile,
    PinnedRuntime,
    Executable,
    /// A candidate was found and refused; the detail names it and the check.
    ExecutableRefused(String),
    /// The probe ran and its output names no supported release.
    Refused(VersionRefusal),
    /// The probe read a forward-compatible newer release: it launches
    /// untested, so ready with a warning (#2917).
    Untested {
        version: String,
        min: String,
        below: String,
    },
    /// The probe failed or its parser is not compiled in.
    Version,
    /// The probe ran to its full deadline without exiting.
    ProbeDeadline,
    ProbeBudget,
    /// The program is a version-manager shim whose manager names no
    /// installed release of the agent, so the probe never ran.
    DispatchUnresolved,
}

/// Validate a profile using the same package and provider-version gates as launch.
fn profile_runtime_check(
    profiles: &crate::agent::ProfileRegistry,
    agent: &crate::agent::ResolvedAgent,
    base_env: &pohunek_worker_protocol::BaseEnv,
    probes: DoctorProbes<'_>,
) -> Result<(), RuntimeFailure> {
    profile_runtime_probe(profiles, agent, base_env, probes)
}

fn profile_runtime_probe(
    profiles: &crate::agent::ProfileRegistry,
    agent: &crate::agent::ResolvedAgent,
    base_env: &pohunek_worker_protocol::BaseEnv,
    probes: DoctorProbes<'_>,
) -> Result<(), RuntimeFailure> {
    profiles
        .runtimes()
        .verify_launchable(&agent.definition)
        .map_err(|_error| RuntimeFailure::PinnedRuntime)?;
    let profile_env = agent
        .profile
        .as_ref()
        .map_or(&[][..], |profile| profile.env.as_slice());
    if crate::agent::which_executable(agent.program(), probes.search_path).is_none() {
        return Err(
            crate::agent::executable_refusal(agent.program(), probes.search_path).map_or(
                RuntimeFailure::Executable,
                RuntimeFailure::ExecutableRefused,
            ),
        );
    }
    let probe_timeout = if agent.definition.version_probe_parser().is_some() {
        probes
            .budget
            .saturating_sub(probes.clock.now().saturating_duration_since(probes.started))
    } else {
        Duration::ZERO
    };
    if agent.definition.version_probe_parser().is_some() && probe_timeout.is_zero() {
        return Err(RuntimeFailure::ProbeBudget);
    }
    let environment =
        crate::agent::host::ProbeEnvironment::for_launch(base_env, profile_env, probes.search_path);
    let validated = crate::agent::host::validate_launch_runtime_with_timeout_detailed(
        &agent.definition,
        agent.spawn(),
        &environment,
        probe_timeout,
        probes.clock,
    )
    .map_err(|error| match error {
        crate::capabilities::LaunchValidationFailure::Missing => {
            crate::agent::executable_refusal(agent.program(), probes.search_path).map_or(
                RuntimeFailure::Executable,
                RuntimeFailure::ExecutableRefused,
            )
        }
        crate::capabilities::LaunchValidationFailure::ProbeTimedOut => RuntimeFailure::ProbeBudget,
        crate::capabilities::LaunchValidationFailure::Refused(refusal) => {
            RuntimeFailure::Refused(refusal)
        }
        crate::capabilities::LaunchValidationFailure::ProbeDeadline => {
            RuntimeFailure::ProbeDeadline
        }
        crate::capabilities::LaunchValidationFailure::DispatchUnresolved => {
            RuntimeFailure::DispatchUnresolved
        }
        crate::capabilities::LaunchValidationFailure::Unsupported => RuntimeFailure::Version,
    })?;
    // A forward-compatible release launches untested (#2917): ready, warned.
    if let Some((min, below)) = validated.as_ref().and_then(|p| p.untested_range()) {
        let version = validated
            .as_ref()
            .and_then(|p| p.version())
            .map_or_else(String::new, ToString::to_string);
        return Err(RuntimeFailure::Untested {
            version,
            min: min.to_string(),
            below: below.to_string(),
        });
    }
    Ok(())
}

/// Restrict dynamic check-name components to profile-name characters.
fn safe_profile_name(name: &str) -> String {
    if crate::project::config::validate_name("agent", name).is_ok() {
        name.to_owned()
    } else {
        "invalid_name".to_owned()
    }
}

fn standard_checks(
    paths: &Paths,
    worker: Option<&WorkerCandidate>,
    supervision: Supervision,
    overlays: OverlayChecks<'_>,
    search_path: Option<&std::ffi::OsStr>,
) -> Vec<DoctorCheck> {
    let home_dir = std::env::var_os(pohunek_platform::paths::HOME).map(PathBuf::from);
    hostcheck::standard_checks_on(
        StandardCheckInputs {
            socket_dir: &paths.runtime_dir,
            state_dir: &paths.data_dir,
            log_dir: &paths.log_dir,
            config_dir: &paths.config_dir,
            home_dir: home_dir.as_deref(),
            effective_uid: nix::unistd::Uid::effective().as_raw(),
            worker,
            access_dirs: &[],
            supervision,
            overlays,
        },
        search_path,
    )
}

/// The daemon's active worker executable and protocol readiness.
fn worker_readiness_check(worker: Option<&WorkerCandidate>) -> DoctorCheck {
    let Some(worker) = worker else {
        return check(
            hostcheck::WORKER_EXECUTABLE_CHECK,
            DoctorStatus::Fail,
            "The daemon has no active session worker; configure worker supervision before starting sessions.",
        );
    };
    if !worker.path.is_absolute() || !hostcheck::is_executable_file(&worker.path) {
        return check(
            hostcheck::WORKER_EXECUTABLE_CHECK,
            DoctorStatus::Fail,
            "The active session worker is missing or unsafe; install a trusted worker executable and restart the daemon.",
        );
    }

    match hostcheck::worker_probe::probe_worker(
        &worker.path,
        hostcheck::WORKER_PROBE_DEADLINE,
        crate::runtime::lifecycle::WORKER_JOURNAL_READABLE_SCHEMAS,
        pohunek_worker_protocol::SUPPORTED_RANGE,
    ) {
        Ok(_) => check(
            hostcheck::WORKER_EXECUTABLE_CHECK,
            DoctorStatus::Ok,
            "The active session worker reports a readable journal schema and overlapping worker protocol.",
        ),
        Err(hostcheck::worker_probe::WorkerProbeError::Unsupported) => check(
            hostcheck::WORKER_EXECUTABLE_CHECK,
            DoctorStatus::Warn,
            "The active session worker does not report capabilities; compatibility is unverified.",
        ),
        Err(hostcheck::worker_probe::WorkerProbeError::TimedOut) => check(
            hostcheck::WORKER_EXECUTABLE_CHECK,
            DoctorStatus::Fail,
            "The active session worker did not answer the bounded capability probe; repair or reinstall it.",
        ),
        Err(_) => check(
            hostcheck::WORKER_EXECUTABLE_CHECK,
            DoctorStatus::Fail,
            "The active session worker is malformed or incompatible; repair or reinstall the worker binary.",
        ),
    }
}

/// Name of the check that reports the catalog trust anchor.
const CATALOG_TRUST_CHECK: &str = "catalog_trust_anchor";

/// The check for the anchor that authorizes official packages: an absent
/// anchor is a warning (official packages cannot be installed, the daemon is
/// otherwise unaffected) and an untrusted one a failure.
fn catalog_trust_check(trust: &CatalogTrust) -> DoctorCheck {
    match trust {
        CatalogTrust::Loaded(_) => check(
            CATALOG_TRUST_CHECK,
            DoctorStatus::Ok,
            "The catalog trust anchor is loaded; official packages can be authorized.",
        ),
        CatalogTrust::Absent => check(
            CATALOG_TRUST_CHECK,
            DoctorStatus::Warn,
            "This installation ships no catalog trust anchor; official packages cannot be installed.",
        ),
        CatalogTrust::Invalid(fault) => check(
            CATALOG_TRUST_CHECK,
            DoctorStatus::Fail,
            &invalid_anchor_detail(*fault),
        ),
    }
}

const INDEX_CHANNEL_CHECK: &str = "plugin_index_channel";

/// The check for the plugin index channel beside a loaded anchor: an absent
/// channel is a warning (installs by id are off, the daemon is otherwise
/// unaffected) and an untrusted one a failure. A host without a loaded anchor
/// has no channel to report on.
fn index_channel_check(trust: &CatalogTrust) -> Option<DoctorCheck> {
    let CatalogTrust::Loaded(anchor) = trust else {
        return None;
    };
    Some(match anchor.index() {
        IndexTrust::Loaded(_) => check(
            INDEX_CHANNEL_CHECK,
            DoctorStatus::Ok,
            "The plugin index channel is loaded; plugins can be installed by id.",
        ),
        IndexTrust::Absent => check(
            INDEX_CHANNEL_CHECK,
            DoctorStatus::Warn,
            "Installs by id are off: no plugin index channel beside the daemon; upgrade through the release archive's installer.",
        ),
        IndexTrust::Invalid(fault) => check(
            INDEX_CHANNEL_CHECK,
            DoctorStatus::Fail,
            &format!("{fault}; installs by id are refused until the channel file is fixed and the daemon restarts."),
        ),
    })
}

fn invalid_anchor_detail(fault: AnchorFault) -> String {
    format!("{fault}; official packages are refused until the anchor file is fixed and the daemon restarts.")
}

/// `text` with every control, hidden or separator code point written as its
/// `\u{...}` escape.
///
/// A process name is chosen by the process, and the doctor detail is printed to
/// a terminal.
fn inert_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        if pohunek_worker_protocol::is_hidden_or_separator(character) {
            output.extend(character.escape_unicode());
        } else {
            output.push(character);
        }
    }
    output
}

/// The `placement_escape` check over the placement results of live sessions.
///
/// An escape is a warning, not a failure: the check kills nothing and the
/// finding may be a tool's own daemon. A session whose host withheld evidence
/// is named separately so it is never read as clean.
fn placement_check(
    placements: &[(protocol::SessionId, protocol::SessionPlacement)],
) -> DoctorCheck {
    let named = |outcome: &str| -> Vec<String> {
        placements
            .iter()
            .filter(|(_, placement)| placement.outcome == outcome)
            .take(MAX_PLACEMENT_SESSIONS_LISTED)
            .map(|(id, placement)| {
                if placement.processes.is_empty() {
                    id.0.clone()
                } else {
                    let processes: Vec<String> = placement
                        .processes
                        .iter()
                        .map(|process| format!("{} ({})", process.pid, inert_text(&process.comm)))
                        .collect();
                    format!("{} [{}]", id.0, processes.join(", "))
                }
            })
            .collect()
    };
    let escaped = named("escaped");
    if !escaped.is_empty() {
        return check(
            PLACEMENT_ESCAPE_CHECK,
            DoctorStatus::Warn,
            &format!(
                "A process of a live session left its terminal session as a daemon: {}. The agent may have started a shared host daemon; nothing was stopped.",
                escaped.join("; ")
            ),
        );
    }
    let unobservable = named("unobservable");
    if !unobservable.is_empty() {
        return check(
            PLACEMENT_ESCAPE_CHECK,
            DoctorStatus::Warn,
            &format!(
                "The host withheld process evidence, so the placement of these sessions is unverified: {}.",
                unobservable.join("; ")
            ),
        );
    }
    check(
        PLACEMENT_ESCAPE_CHECK,
        DoctorStatus::Ok,
        &format!(
            "{} live session(s) with a placement check report no escaped process.",
            placements.len()
        ),
    )
}

/// The check that names the limit of the session rights guardrail and the
/// platform mode that places a caller in a session tree. It fails while a live
/// session has no verified root, naming the session.
pub(crate) fn session_rights_check(
    worker_units: bool,
    findings: &crate::session::rights::RootFindings,
) -> DoctorCheck {
    let named = |sessions: &[protocol::SessionId]| {
        sessions
            .iter()
            .take(MAX_PLACEMENT_SESSIONS_LISTED)
            .map(|id| id.0.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !findings.unverified.is_empty() {
        return check(
            SESSION_RIGHTS_CHECK,
            DoctorStatus::Fail,
            &format!(
                "{} live session(s) have no verified root process ({}); a caller outside every session tree is refused as unattributed_caller until the worker is reattached or the session ends; if it stays stuck, restart the daemon job (`pohunek service status` names it; `systemctl --user restart <job>` or `launchctl kickstart -k gui/$(id -u)/<label>`), which reattaches every live worker.",
                findings.unverified.len(),
                named(&findings.unverified)
            ),
        );
    }
    if !findings.unadopted.is_empty() {
        return check(
            SESSION_RIGHTS_CHECK,
            DoctorStatus::Warn,
            &format!(
                "{} session(s) run a worker the daemon does not adopt ({}); its processes keep that session's rights, and removing the session retires them.",
                findings.unadopted.len(),
                named(&findings.unadopted)
            ),
        );
    }
    if !findings.unplaced.is_empty() {
        return check(
            SESSION_RIGHTS_CHECK,
            DoctorStatus::Warn,
            &format!(
                "{} session(s) run a worker the daemon does not adopt and holds no process identity for ({}); their processes keep owner rights, and removing the session retires them.",
                findings.unplaced.len(),
                named(&findings.unplaced)
            ),
        );
    }
    check(
        SESSION_RIGHTS_CHECK,
        DoctorStatus::Ok,
        &format!(
            "guardrail: processes that leave a session tree keep owner rights (see security model); placement: {}",
            crate::session::rights::platform_mode(worker_units)
        ),
    )
}

/// The check that reports the metadata-store lines no loader accepts. It
/// carries counts, never a line's text.
fn rejected_lines_check(state: RejectedLinesState) -> DoctorCheck {
    match state {
        RejectedLinesState::Counted { total: 0, .. } => check(
            METADATA_STORE_REJECTED_LINES_CHECK,
            DoctorStatus::Ok,
            "The metadata store holds no line this build cannot load.",
        ),
        RejectedLinesState::Counted { total, may_pin } => {
            let effect = if may_pin > 0 {
                format!(
                    "{may_pin} of them may pin a runtime package whose pin cannot be read, so package removal and selection fail closed while they stay"
                )
            } else {
                "none of them can pin a runtime package".to_owned()
            };
            check(
                METADATA_STORE_REJECTED_LINES_CHECK,
                DoctorStatus::Warn,
                &format!(
                    "The metadata store keeps {total} line(s) this build cannot load; {effect}. See docs/knowledge/runbooks/runtime-package-recovery.md."
                ),
            )
        }
        RejectedLinesState::Unreadable => check(
            METADATA_STORE_REJECTED_LINES_CHECK,
            DoctorStatus::Fail,
            "The metadata store cannot be read; check the daemon log.",
        ),
    }
}

fn governance_checks(diagnostic: HostGovernanceDiagnostic) -> [DoctorCheck; 6] {
    match diagnostic {
        HostGovernanceDiagnostic::Available(status) => {
            let (consistency, quarantine) = quarantine_checks(status.quarantine());
            [
                check(
                    "host_governance_durability",
                    DoctorStatus::Ok,
                    "Stable host governance is durably loaded.",
                ),
                check(
                    "host_identity_stable",
                    DoctorStatus::Ok,
                    "Stable host identity matches the retained durable state.",
                ),
                check(
                    "host_state_private_storage",
                    DoctorStatus::Ok,
                    "Host-state storage remains owner-private and link-safe.",
                ),
                consistency,
                check(
                    "host_approval_key",
                    DoctorStatus::Ok,
                    "Approval signing material remains separate and verifies locally.",
                ),
                quarantine,
            ]
        }
        HostGovernanceDiagnostic::ReloadRequired => unavailable_checks(
            DoctorStatus::Fail,
            "Durable state requires an explicit daemon reload before governance use.",
        ),
        HostGovernanceDiagnostic::IntegrityFailed => unavailable_checks(
            DoctorStatus::Fail,
            "Durable host governance could not be safely revalidated; inspect owner-private storage.",
        ),
        HostGovernanceDiagnostic::Unavailable => unavailable_checks(
            DoctorStatus::Fail,
            "Host governance is unavailable; restart the daemon and retry inspection.",
        ),
    }
}

fn unavailable_checks(status: DoctorStatus, detail: &str) -> [DoctorCheck; 6] {
    [
        check("host_governance_durability", status, detail),
        check("host_identity_stable", status, detail),
        check("host_state_private_storage", status, detail),
        check("host_governance_consistency", status, detail),
        check("host_approval_key", status, detail),
        check("host_governance_quarantine", status, detail),
    ]
}

fn quarantine_checks(reason: Option<QuarantineReason>) -> (DoctorCheck, DoctorCheck) {
    match reason {
        None => (
            check(
                "host_governance_consistency",
                DoctorStatus::Ok,
                "Governance records are mutually consistent.",
            ),
            check(
                "host_governance_quarantine",
                DoctorStatus::Ok,
                "Host governance is not quarantined.",
            ),
        ),
        Some(QuarantineReason::ProjectionConflict) => quarantine_warning(
            "Relay projection conflicts with durable governance; reconcile the registered relay before use.",
        ),
        Some(QuarantineReason::EnrollmentConflict) => quarantine_warning(
            "Enrollment coordinates conflict; reconcile the registered relay before use.",
        ),
        Some(QuarantineReason::Unknown) => (
            check(
                "host_governance_consistency",
                DoctorStatus::Fail,
                "Host governance is quarantined for a reason this build does not know; upgrade this daemon or reconcile the registered relay before use.",
            ),
            check(
                "host_governance_quarantine",
                DoctorStatus::Fail,
                "Host governance is quarantined for a reason this build does not know.",
            ),
        ),
        Some(QuarantineReason::HostIdentityClone) => (
            check(
                "host_governance_consistency",
                DoctorStatus::Fail,
                "A stable host identity clone was detected; stop the conflicting host before use.",
            ),
            check(
                "host_governance_quarantine",
                DoctorStatus::Fail,
                "Host governance is quarantined for a stable host identity clone.",
            ),
        ),
    }
}

fn quarantine_warning(detail: &'static str) -> (DoctorCheck, DoctorCheck) {
    (
        check("host_governance_consistency", DoctorStatus::Warn, detail),
        check("host_governance_quarantine", DoctorStatus::Warn, detail),
    )
}

fn check(name: &'static str, status: DoctorStatus, detail: &str) -> DoctorCheck {
    DoctorCheck::new(name, status, detail)
}

/// The check for the stored plugin index: verified bytes, freshness and
/// accumulated reserved ids. Read-only; launching and running sessions are
/// never affected by a stored-index fault (warning only), while a revoked or
/// malformed stored document fails the check.
#[allow(
    clippy::too_many_lines,
    reason = "one doctor table branch per stored-index state"
)]
fn plugin_index_check(
    paths: &Paths,
    catalog_trust: &CatalogTrust,
    referenced: Option<&RetainedDigests>,
) -> DoctorCheck {
    const CHECK: &str = "plugin_index";
    const INVALID: &str = "package_index_invalid: run `pohunek plugin index refresh`";
    const STALE: &str = "stale: run `pohunek plugin index refresh`";
    let CatalogTrust::Loaded(anchor) = catalog_trust else {
        return check(CHECK, DoctorStatus::Ok, "not_used");
    };
    let plugins_dir = paths.plugins_dir();
    let Ok(Some(store)) = crate::agent::host::PackageStore::open_existing(&plugins_dir) else {
        return check(CHECK, DoctorStatus::Ok, "not_used");
    };
    let registry = store.registry();
    let Ok(state) = registry.state() else {
        return check(CHECK, DoctorStatus::Fail, INVALID);
    };
    let has_index_origin = state
        .packages()
        .iter()
        .any(|r| r.provenance() == PackageProvenance::Index);
    let mut stored: Option<package::StoredIndex> = None;
    let mut unreadable = false;
    for schema in [1u64, 2u64] {
        match registry.stored_index(schema) {
            Ok(found) => {
                if let Some(found) = found {
                    if stored
                        .as_ref()
                        .is_none_or(|s: &package::StoredIndex| found.stored_at > s.stored_at)
                    {
                        stored = Some(found);
                    }
                }
            }
            Err(_) => unreadable = true,
        }
    }
    // Unreadable stored bytes (oversized, damaged sidecar, wrong mode) is
    // `index_invalid`, never `not_used`.
    if unreadable {
        return check(CHECK, DoctorStatus::Fail, INVALID);
    }
    let Some(stored) = stored else {
        return if has_index_origin {
            check(
                CHECK,
                DoctorStatus::Warn,
                "not_refreshed: run `pohunek plugin index refresh`",
            )
        } else {
            check(CHECK, DoctorStatus::Ok, "not_used")
        };
    };
    if stored.bytes.len() > package::MAX_INDEX_BYTES {
        return check(CHECK, DoctorStatus::Fail, INVALID);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    // Missing endorser with a stored document: a stored copy exists, so the
    // missing channel file does not hide it (no silent stale).
    let endorser = match anchor.index() {
        crate::catalog_anchor::IndexTrust::Loaded(endorser) => endorser.as_ref(),
        _ => return check(CHECK, DoctorStatus::Warn, STALE),
    };
    let Ok(catalog_state) = registry.catalog_state() else {
        return check(CHECK, DoctorStatus::Fail, INVALID);
    };
    let Ok(index_state) = registry.index_state() else {
        return check(
            CHECK,
            DoctorStatus::Fail,
            "package_index_state_unreadable: run `pohunek plugin index refresh --repair-state`; fix wrong mode/owner first",
        );
    };
    // One verification-input source for apply, install and doctor. The stored
    // copy is the official tier document (`official-v1.json`/`official-v2.json`).
    let base = crate::packages::verification_base_revoked(anchor, &catalog_state);
    let verified = package::verify_index(
        &stored.bytes,
        endorser,
        package::IndexScope::Official,
        &base,
        &index_state,
        now,
    );
    let verified = match verified {
        Ok(v) => v,
        Err(error) => {
            return match error {
                package::IndexError::Expired => check(
                    CHECK,
                    DoctorStatus::Warn,
                    "package_index_expired: installed packages keep working",
                ),
                package::IndexError::StaleSequence { .. }
                | package::IndexError::StaleRevocation { .. } => {
                    check(CHECK, DoctorStatus::Warn, STALE)
                }
                _ => check(CHECK, DoctorStatus::Fail, INVALID),
            };
        }
    };
    // Delisted: index-origin installed digest no longer listed under its id.
    // The index has no per-digest revocation, so an unlisted digest is the
    // only withdrawal signal. The selected digest fails; an unselected one
    // that a profile pin or a retained session still references warns; an
    // unselected unreferenced one is superseded and not reported. When the
    // referencing sessions cannot be listed, every unselected digest counts as
    // referenced. Catalog-origin (bundled codex/claude/hermes) records are
    // never checked here: the release catalog is a separate document family.
    let mut failed: Option<(String, String, package::PackageDigest)> = None;
    let mut warned: Option<(String, String)> = None;
    for record in state.packages() {
        if record.provenance() != PackageProvenance::Index {
            continue;
        }
        let digest = record.digest();
        let listed = verified
            .entries()
            .iter()
            .any(|e| e.package_id == record.identity().id && e.digest == *digest);
        if listed {
            continue;
        }
        let named = (
            record.identity().id.to_string(),
            record.identity().version.to_string(),
            digest.clone(),
        );
        let selected = state
            .selected(&record.identity().id)
            .is_none_or(|selected| selected == digest);
        if selected {
            failed.get_or_insert(named);
        } else if referenced.is_none_or(|retained| retained.contains(digest)) {
            let (id, ver, _) = named;
            warned.get_or_insert((id, ver));
        }
    }
    if let Some((id, ver, digest)) = failed {
        let detail = revoked_detail(verified.entries(), &state, &id, &ver, &digest);
        return check(CHECK, DoctorStatus::Fail, &detail);
    }
    if let Some((id, ver)) = warned {
        return check(
            CHECK,
            DoctorStatus::Warn,
            &format!(
                "package_revoked: {id}@{ver} is not selected but still referenced: remove the profile pin or end the session that uses it"
            ),
        );
    }
    // Reserved: local (ExplicitDigest/Link) holding a reserved runtime id.
    // The declared runtime id from the descriptor is used, not the package
    // id suffix: a community package cannot hide by renaming its id.
    // An unreadable descriptor is a package fault reported elsewhere; here
    // it is not treated as reserved.
    let reserved = &index_state.reserved_runtime_ids;
    let mut reserved_hit: Option<(String, String)> = None;
    for record in state.packages() {
        if record.provenance() != PackageProvenance::Local {
            continue;
        }
        let Ok(descriptor) = store.read_descriptor(record.digest(), record.identity()) else {
            continue;
        };
        let Some(runtime_def) = descriptor.runtime() else {
            continue;
        };
        let runtime = runtime_def.runtime_id();
        if crate::packages::is_reserved_runtime_id(reserved, runtime) {
            reserved_hit = Some((record.identity().id.to_string(), runtime.to_string()));
            break;
        }
    }
    if let Some((id, rt)) = reserved_hit {
        return check(
            CHECK,
            DoctorStatus::Warn,
            &format!("runtime_id_reserved_by_official: {id} runtime {rt}"),
        );
    }
    let fresh = now.saturating_sub(stored.stored_at) <= package::index_store::STORED_INDEX_MAX_AGE;
    if fresh {
        check(CHECK, DoctorStatus::Ok, "current")
    } else {
        check(CHECK, DoctorStatus::Warn, STALE)
    }
}

/// The `package_revoked` fail detail for a selected version delisted from
/// the index.
///
/// The named sequence must parse and succeed on this exact state:
///
/// - an admitted version below the selected one is installed by id and
///   selected by version, because `plugin update` refuses a downgrade;
/// - an admitted version above the selected one is installed by id
///   (which picks the highest admitted version) and selected by version
///   or by digest, because `plugin update` takes an archive path, not a
///   package id;
/// - an admitted equal version under another digest first uninstalls the
///   delisted digest by digest selector, then installs by id and selects
///   by version, because the registry refuses a second digest of an
///   installed id and version (`package_identity_installed`);
/// - in the below and above branches, when the admitted version is
///   already installed under an older digest the index no longer admits,
///   the detail first uninstalls that digest by digest selector (with
///   the referenced clause), because the install is refused with
///   `package_identity_installed` while it stays installed; when the
///   admitted digest itself is installed, the select names the digest,
///   because selecting by version alone is refused as ambiguous
///   whenever another digest of the same version is installed;
/// - with no admitted entry for this host, no install can succeed, so the
///   detail names uninstalling the delisted version by version, or
///   selecting another installed version admitted for this host by its
///   digest when one exists.
///
/// A version that is not semantic never orders, so it counts neither as
/// admitted nor as selected ordering. When a semantic admitted entry
/// exists, `install <id>` still picks the highest one by id, so the
/// install-and-select advice applies even when the selected version does
/// not parse. Without one, the detail falls back to the uninstall
/// advice below.
fn revoked_detail(
    entries: &[package::IndexEntry],
    state: &package::registry::RegistryState,
    id: &str,
    ver: &str,
    digest: &package::PackageDigest,
) -> String {
    // Uninstalling a digest a session or profile still references is
    // refused (`StillReferenced`), so every detail that names uninstalling
    // the delisted digest carries this clause.
    const REFERENCED_CLAUSE: &str =
        "If a session or profile still references the delisted digest, \
        remove the profile pin or end the session that uses it first";
    let core = semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .ok()
        .map(|parsed| semver::Version::new(parsed.major, parsed.minor, parsed.patch));
    let platform = package::host_platform();
    let admitted: Vec<&package::IndexEntry> = match (&core, &platform) {
        (Some(core), Some(platform)) => entries
            .iter()
            .filter(|entry| entry.package_id.as_str() == id && entry.supports(core, platform))
            .collect(),
        _ => Vec::new(),
    };
    let selected = semver::Version::parse(ver).ok();
    let highest_semantic = admitted
        .iter()
        .filter_map(|entry| {
            semver::Version::parse(entry.version.as_str())
                .ok()
                .map(|version| (version, entry))
        })
        .max_by(|(left, _), (right, _)| left.cmp_precedence(right));
    if let (Some((highest, entry)), Some(selected)) = (&highest_semantic, &selected) {
        if highest.cmp_precedence(selected).is_lt() {
            return lower_only_detail(state, id, ver, entry);
        }
    }
    if let Some((highest, entry)) = highest_semantic {
        if selected
            .as_ref()
            .is_some_and(|selected| highest.cmp_precedence(selected) == std::cmp::Ordering::Equal)
            && entry.digest != *digest
        {
            let old = digest_selector(digest.as_str());
            return format!(
                "package_revoked: {id}@{ver}: run `pohunek plugin uninstall {id} --digest {old} --yes`, then \
                 `pohunek plugin install {id} --yes`, then \
                 `pohunek plugin select {id} --version {}`, or remove it. {REFERENCED_CLAUSE}",
                entry.version
            );
        }
        let select = select_command(state, id, entry);
        if let Some(old) = other_digest_of_version(state, id, entry) {
            return format!(
                "package_revoked: {id}@{ver}: run `pohunek plugin uninstall {id} --digest {old} --yes`, then \
                 `pohunek plugin install {id} --yes`, then \
                 `{select}`, or remove it. {REFERENCED_CLAUSE}"
            );
        }
        return format!(
            "package_revoked: {id}@{ver}: run `pohunek plugin install {id} --yes`, then \
             `{select}`, or remove it"
        );
    }
    // No admitted version this install by id could pick: a non-semantic
    // admitted entry never resolves unpinned, and an empty admitted set
    // admits nothing for this host.
    let admitted_installed = core
        .as_ref()
        .zip(platform.as_ref())
        .and_then(|(core, platform)| {
            state
                .packages()
                .iter()
                .filter(|record| record.identity().id.as_str() == id)
                .find(|record| {
                    entries.iter().any(|entry| {
                        entry.package_id.as_str() == id
                            && entry.digest == *record.digest()
                            && entry.supports(core, platform)
                    })
                })
                .map(package::registry::PackageRecord::digest)
        });
    match admitted_installed {
        Some(other) if other != digest => format!(
            "package_revoked: {id}@{ver}: the index admits no other version for this host; \
             select the installed admitted version with \
             `pohunek plugin select {id} --digest {}`, or remove it with \
             `pohunek plugin uninstall {id} --version {ver} --yes`. {REFERENCED_CLAUSE}",
            digest_selector(other.as_str())
        ),
        _ => format!(
            "package_revoked: {id}@{ver}: the index admits no version for this host; \
             remove it with `pohunek plugin uninstall {id} --version {ver} --yes`. {REFERENCED_CLAUSE}"
        ),
    }
}

/// The `package_revoked` detail when the index admits only the lower
/// `entry` for this host: `plugin update` does not downgrade, so the
/// pinned install and the select are named, headed by uninstalling an
/// older digest of that version when one is installed.
fn lower_only_detail(
    state: &package::registry::RegistryState,
    id: &str,
    ver: &str,
    entry: &package::IndexEntry,
) -> String {
    const REFERENCED_CLAUSE: &str =
        "If a session or profile still references the delisted digest, \
        remove the profile pin or end the session that uses it first";
    let lower = entry.version.as_str();
    let select = select_command(state, id, entry);
    if let Some(old) = other_digest_of_version(state, id, entry) {
        return format!(
            "package_revoked: {id}@{ver}: the index admits only {lower} for this host; \
             `pohunek plugin update` does not downgrade, so run \
             `pohunek plugin uninstall {id} --digest {old} --yes`, then \
             `pohunek plugin install {id}@{lower} --yes`, then \
             `{select}`, or remove it. {REFERENCED_CLAUSE}"
        );
    }
    format!(
        "package_revoked: {id}@{ver}: the index admits only {lower} for this host; \
         `pohunek plugin update` does not downgrade, so run \
         `pohunek plugin install {id}@{lower} --yes`, then \
         `{select}`, or remove it"
    )
}

/// The digest selector of an installed record carrying the admitted
/// `entry`'s id and version under a digest the index no longer admits,
/// when one exists. Such a record blocks the install: the registry
/// refuses a second digest of an installed id and version
/// (`package_identity_installed`), so its selector heads the named
/// sequence.
fn other_digest_of_version(
    state: &package::registry::RegistryState,
    id: &str,
    entry: &package::IndexEntry,
) -> Option<String> {
    state
        .packages()
        .iter()
        .find(|record| {
            record.identity().id.as_str() == id
                && record.identity().version.as_str() == entry.version.as_str()
                && record.digest() != &entry.digest
        })
        .map(|record| digest_selector(record.digest().as_str()))
}

/// The `plugin select` command naming the admitted `entry`.
///
/// Selecting by version is refused as ambiguous when another installed
/// digest carries the same exact version string, so when the admitted
/// digest is already installed the command selects by digest instead. The
/// registry record rejects a second digest of an installed id and version,
/// so the clash is reachable only defensively; the already-installed
/// admitted digest is an ordinary install no-op.
fn select_command(
    state: &package::registry::RegistryState,
    id: &str,
    entry: &package::IndexEntry,
) -> String {
    let admitted_installed = state
        .packages()
        .iter()
        .any(|record| record.digest() == &entry.digest);
    if admitted_installed {
        format!(
            "pohunek plugin select {id} --digest {}",
            digest_selector(entry.digest.as_str())
        )
    } else {
        format!("pohunek plugin select {id} --version {}", entry.version)
    }
}

/// A full digest for a `--digest` selector, without its `sha256:` prefix.
///
/// The CLI accepts the full form and any hex prefix of at least 12
/// characters; the full digest never guesses.
fn digest_selector(digest: &str) -> String {
    digest.strip_prefix("sha256:").unwrap_or(digest).to_owned()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD};

    use super::*;

    fn outdated_diagnosis(
        agent: protocol::RuntimeRef,
        installed_version: u32,
    ) -> protocol::IntegrationAgentDoctor {
        protocol::IntegrationAgentDoctor {
            agent: agent.clone(),
            ok: true,
            status: Some(protocol::IntegrationAgentStatus {
                skill: None,
                agent,
                available: true,
                expected_asset_paths: Vec::new(),
                present_asset_paths: Vec::new(),
                registration_paths: Vec::new(),
                installed_version: Some(installed_version),
                expected_version: protocol::EXPECTED_INTEGRATION_VERSION,
                state: IntegrationInstallState::Outdated,
                recovery: protocol::IntegrationRecovery::Reinstall,
                warnings: Vec::new(),
                home: None,
            }),
            findings: Vec::new(),
            home: None,
        }
    }

    /// The sentence a handler adds for an outdated install reaches the doctor
    /// text; without one the text is the generic one.
    #[test]
    fn an_outdated_integration_appends_the_note_of_its_handler() {
        let diagnosis = outdated_diagnosis(protocol::RuntimeRef::codex(), 15);
        let noted = integration_agent_check(&diagnosis, Some("The handler's note."));
        assert!(
            noted.detail.ends_with(" The handler's note."),
            "{}",
            noted.detail
        );
        let plain = integration_agent_check(&diagnosis, None);
        assert!(plain.detail.ends_with("`."), "{}", plain.detail);
    }

    fn placement(outcome: &str, comm: &str) -> (protocol::SessionId, protocol::SessionPlacement) {
        (
            protocol::SessionId("s-placement".to_owned()),
            protocol::SessionPlacement {
                outcome: outcome.to_owned(),
                processes: if outcome == "escaped" {
                    vec![protocol::SessionPlacementProcess {
                        pid: 4242,
                        comm: comm.to_owned(),
                    }]
                } else {
                    Vec::new()
                },
            },
        )
    }

    /// The doctor names an escaped process by its pid and name, writes no
    /// control code point of the name raw, and reports `unobservable` sessions
    /// as unverified rather than clean.
    #[test]
    fn the_placement_check_names_escapes_inertly_and_never_reads_unobservable_as_clean() {
        let escaped =
            placement_check(&[placement("escaped", "claude\u{1b}]52;c;AAAA\u{7}\u{1b}[2J")]);
        assert_eq!(escaped.status, DoctorStatus::Warn);
        assert!(
            escaped.detail.contains("4242 (claude"),
            "{}",
            escaped.detail
        );
        assert!(
            !escaped.detail.chars().any(char::is_control),
            "{:?}",
            escaped.detail
        );
        assert!(escaped.detail.contains("\\u{1b}"), "{}", escaped.detail);

        let unverified = placement_check(&[placement("unobservable", "")]);
        assert_eq!(unverified.status, DoctorStatus::Warn);
        assert!(
            unverified.detail.contains("unverified"),
            "{}",
            unverified.detail
        );

        let clean = placement_check(&[placement("clean", "")]);
        assert_eq!(clean.status, DoctorStatus::Ok);
    }

    fn paths_at(root: &Path) -> Paths {
        Paths {
            runtime_dir: root.join("runtime"),
            socket: root.join("runtime").join("daemon.sock"),
            lock: root.join("runtime").join("daemon.lock"),
            log_dir: root.join("logs"),
            state_dir: root.join("state"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            config_home: root.join("config"),
            config_dir: root.join("config").join("pohunek"),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        // The directory lives until the test's thread ends; the path below it
        // does not exist yet.
        crate::test_support::thread_scoped_dir(&format!("pohunek-daemon-doctor-{tag}-"))
            .join("root")
    }

    #[test]
    fn the_supervision_mode_follows_the_active_supervision() {
        let active = |native| ActiveSupervision {
            worker_executable: PathBuf::from("/opt/pohunek-sessiond"),
            native,
        };

        assert_eq!(supervision_mode(Some(&active(true))), Supervision::Native);
        assert_eq!(
            supervision_mode(Some(&active(false))),
            Supervision::Subprocess
        );
        assert_eq!(supervision_mode(None), Supervision::Unknown);
    }

    #[tokio::test]
    async fn report_contains_writable_daemon_paths_and_governance_checks() {
        let root = temp_dir("report");
        let paths = paths_at(&root);

        let service = crate::governance::HostGovernanceService::open_test();
        let report = report(
            &paths,
            &service,
            None,
            &CatalogTrust::Absent,
            &crate::agent::ProfileRegistry::default(),
            pohunek_worker_protocol::BaseEnv::default(),
            crate::agent::process_search_path(),
            OverlayChecks::NONE,
            false,
            RejectedLinesState::Counted {
                total: 0,
                may_pin: 0,
            },
            &[],
            &crate::session::rights::RootFindings::default(),
            &ProbeClock::default(),
            hostcheck::AGENT_RUNTIME_PROBE_BUDGET,
            None,
        )
        .await
        .expect("doctor report");

        assert!(report
            .checks
            .iter()
            .any(|check| check.name == "socket_dir_writable" && check.status == DoctorStatus::Ok));
        assert!(report
            .checks
            .iter()
            .any(|check| check.name == "state_dir_writable" && check.status == DoctorStatus::Ok));
        assert!(report
            .checks
            .iter()
            .any(|check| check.name == "log_dir_writable" && check.status == DoctorStatus::Ok));
        assert_eq!(
            report
                .checks
                .iter()
                .filter(|check| check.name.starts_with("host_"))
                .map(|check| check.name.as_str())
                .collect::<Vec<_>>(),
            [
                "host_governance_durability",
                "host_identity_stable",
                "host_state_private_storage",
                "host_governance_consistency",
                "host_approval_key",
                "host_governance_quarantine",
            ]
        );
    }

    #[test]
    fn the_catalog_trust_check_reports_each_state_with_its_severity() {
        let loaded = package::parse_anchor(&{
            let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
            let root = package::RootKey::new(key.verifying_key().to_bytes(), 1, 2).expect("root");
            package::AnchorFile::new(vec![root], Vec::new())
                .expect("anchor")
                .to_bytes()
                .expect("bytes")
        })
        .expect("parse")
        .into_parts();
        let anchor = crate::session::HostTrustAnchor::new(loaded.0, loaded.1).expect("anchor");
        let check = catalog_trust_check(&CatalogTrust::Loaded(anchor));
        assert_eq!(
            (check.name.as_str(), check.status),
            (CATALOG_TRUST_CHECK, DoctorStatus::Ok)
        );

        let absent = catalog_trust_check(&CatalogTrust::Absent);
        assert_eq!(absent.status, DoctorStatus::Warn);
        assert!(absent.detail.contains("no catalog trust anchor"));

        let invalid = catalog_trust_check(&CatalogTrust::Invalid(AnchorFault::UnsafeFile));
        assert_eq!(invalid.status, DoctorStatus::Fail);
        assert!(invalid.detail.contains("not safe"), "{}", invalid.detail);
        assert!(!invalid.detail.contains('/'), "no path in the detail");
    }

    #[tokio::test]
    async fn an_untrusted_anchor_makes_the_report_fail() {
        let root = temp_dir("untrusted-anchor");
        let paths = paths_at(&root);
        let service = crate::governance::HostGovernanceService::open_test();
        let report = report(
            &paths,
            &service,
            None,
            &CatalogTrust::Invalid(AnchorFault::TooLarge),
            &crate::agent::ProfileRegistry::default(),
            pohunek_worker_protocol::BaseEnv::default(),
            crate::agent::process_search_path(),
            OverlayChecks::NONE,
            false,
            RejectedLinesState::Counted {
                total: 0,
                may_pin: 0,
            },
            &[],
            &crate::session::rights::RootFindings::default(),
            &ProbeClock::default(),
            hostcheck::AGENT_RUNTIME_PROBE_BUDGET,
            None,
        )
        .await
        .expect("doctor report");
        let check = report
            .checks
            .iter()
            .find(|check| check.name == CATALOG_TRUST_CHECK)
            .expect("the trust check is reported");
        assert_eq!(check.status, DoctorStatus::Fail);
        assert_eq!(report.overall, DoctorStatus::Fail);
    }

    #[test]
    fn available_governance_matrix_is_ok_for_never_enrolled_principal_and_team() {
        for (name, owner) in [
            ("never enrolled", None),
            ("principal", Some(principal_owner())),
            ("team", Some(team_owner())),
        ] {
            assert_governance_case(
                name,
                HostGovernanceDiagnostic::Available(available_status(owner)),
                [DoctorStatus::Ok; 6],
                DoctorStatus::Ok,
            );
        }
    }

    #[test]
    fn quarantined_governance_matrix_preserves_warning_and_failure_severities() {
        for (name, reason, statuses, overall) in [
            (
                "projection conflict",
                QuarantineReason::ProjectionConflict,
                warning_statuses(),
                DoctorStatus::Warn,
            ),
            (
                "enrollment conflict",
                QuarantineReason::EnrollmentConflict,
                warning_statuses(),
                DoctorStatus::Warn,
            ),
            (
                "identity clone",
                QuarantineReason::HostIdentityClone,
                identity_clone_statuses(),
                DoctorStatus::Fail,
            ),
        ] {
            assert_governance_case(
                name,
                HostGovernanceDiagnostic::Available(quarantined_status(reason)),
                statuses,
                overall,
            );
        }
    }

    #[test]
    fn unavailable_governance_matrix_fails_every_check() {
        for (name, diagnostic) in [
            ("reload required", HostGovernanceDiagnostic::ReloadRequired),
            (
                "integrity failed",
                HostGovernanceDiagnostic::IntegrityFailed,
            ),
            ("unavailable", HostGovernanceDiagnostic::Unavailable),
        ] {
            assert_governance_case(
                name,
                diagnostic,
                [DoctorStatus::Fail; 6],
                DoctorStatus::Fail,
            );
        }
    }

    fn assert_governance_case(
        name: &str,
        diagnostic: HostGovernanceDiagnostic,
        expected_statuses: [DoctorStatus; 6],
        expected_overall: DoctorStatus,
    ) {
        let checks = governance_checks(diagnostic);
        assert_eq!(
            checks.clone().map(|check| check.name),
            governance_check_names(),
            "{name} check order"
        );
        assert_eq!(
            checks.clone().map(|check| check.status),
            expected_statuses,
            "{name} statuses"
        );
        assert_eq!(
            DoctorReport::from_checks(Vec::from(checks)).overall,
            expected_overall,
            "{name} overall severity"
        );
    }

    fn governance_check_names() -> [&'static str; 6] {
        [
            "host_governance_durability",
            "host_identity_stable",
            "host_state_private_storage",
            "host_governance_consistency",
            "host_approval_key",
            "host_governance_quarantine",
        ]
    }

    fn warning_statuses() -> [DoctorStatus; 6] {
        [
            DoctorStatus::Ok,
            DoctorStatus::Ok,
            DoctorStatus::Ok,
            DoctorStatus::Warn,
            DoctorStatus::Ok,
            DoctorStatus::Warn,
        ]
    }

    fn identity_clone_statuses() -> [DoctorStatus; 6] {
        [
            DoctorStatus::Ok,
            DoctorStatus::Ok,
            DoctorStatus::Ok,
            DoctorStatus::Fail,
            DoctorStatus::Ok,
            DoctorStatus::Fail,
        ]
    }

    fn principal_owner() -> protocol::HostOwner {
        protocol::HostOwner::Principal(
            protocol::PrincipalId::parse(&identifier("principal_", 3)).expect("principal"),
        )
    }

    fn team_owner() -> protocol::HostOwner {
        protocol::HostOwner::Team(protocol::TeamId::parse(&identifier("team_", 4)).expect("team"))
    }

    fn available_status(owner: Option<protocol::HostOwner>) -> protocol::HostGovernanceStatus {
        let enrolled = owner.is_some();
        protocol::HostGovernanceStatus::new(
            protocol::HostId::parse(&identifier("host_", 1)).expect("host"),
            enrolled.then(|| {
                protocol::EnrollmentInfo::new(
                    protocol::RelayId::parse(&identifier("relay_", 2)).expect("relay"),
                    protocol::EnrollmentStatus::Active,
                    protocol::EnrollmentRevision::new(1).expect("revision"),
                )
            }),
            owner,
            enrolled.then(|| protocol::OwnerRevision::new(1).expect("revision")),
            None,
            protocol::ApprovalKeyReference::from_ed25519_verifying_key_bytes([7; 32]),
        )
        .expect("valid available status")
    }

    fn quarantined_status(reason: QuarantineReason) -> protocol::HostGovernanceStatus {
        protocol::HostGovernanceStatus::new(
            protocol::HostId::parse(&identifier("host_", 1)).expect("host"),
            Some(protocol::EnrollmentInfo::new(
                protocol::RelayId::parse(&identifier("relay_", 2)).expect("relay"),
                protocol::EnrollmentStatus::Quarantined,
                protocol::EnrollmentRevision::new(1).expect("revision"),
            )),
            Some(protocol::HostOwner::Principal(
                protocol::PrincipalId::parse(&identifier("principal_", 3)).expect("principal"),
            )),
            Some(protocol::OwnerRevision::new(1).expect("revision")),
            Some(reason),
            protocol::ApprovalKeyReference::from_ed25519_verifying_key_bytes([7; 32]),
        )
        .expect("valid quarantined status")
    }

    fn identifier(prefix: &str, byte: u8) -> String {
        format!("{prefix}{}", BASE64_URL_SAFE_NO_PAD.encode([byte; 32]))
    }
}
