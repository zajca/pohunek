//! Live host-capability snapshot builder for `host.inspect`.
//!
//! Builds a [`HostCapabilities`] describing what this host can do right now:
//! which protocol version the daemon speaks, which agent kinds it supports,
//! which agent runtimes are actually installed (probed against `PATH`), and
//! whether git-backed worktree sessions are available. Presence and path are
//! resolved fresh on every request; the version probes behind them are shared
//! through a [`ProbeCache`] keyed by the probed file's identity, so a program
//! replaced on disk is probed again at once and an unchanged one at most once
//! per configured lifetime.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use protocol::{
    AgentRuntime, HostCapabilities, ProtocolError, RuntimeId, RuntimeRef, PROTOCOL_VERSION,
};
use tracing::debug;

use crate::agent::host::{
    is_data_driven, runtime_feature_ids, LaunchProgram, ProbeVersion, RuntimeDefinition,
    RuntimeRegistry, Spawn, VersionAssessment, VersionProbePolicy, VersionRefusal,
    RESERVED_RUNTIME_IDS, SUPPORTED_RUNTIME_API,
};
use crate::agent::profile::options;
use crate::agent::{which_executable, ProfileRegistry, ResolvedAgent, ValidatedLaunchProgram};
use crate::bounded_run::{self, HomeScope, RunLimits, RunOutcome, RunSpec, StderrPolicy};
use crate::integration::Home;
use crate::runtime::environment::effective_variable;
use pohunek_worker_protocol::BaseEnv;

pub(crate) mod dispatch;
mod probe_cache;

pub(crate) use probe_cache::{ProbeCache, ProbeRequest};

/// Maximum wall time for a local version probe, including interpreter startup.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The clock a version probe's deadline and the doctor's shared probe budget
/// are read from.
///
/// The system clock unless a host embeds the daemon with another one, which
/// lets a scenario reach a probe's full deadline, or spend a probe's share of
/// the doctor's aggregate budget, without waiting for it.
#[derive(Clone)]
pub struct ProbeClock(Arc<dyn Fn() -> Instant + Send + Sync>);

impl ProbeClock {
    /// A clock that reads `now`.
    pub fn new(now: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self(Arc::new(now))
    }

    pub(crate) fn now(&self) -> Instant {
        (self.0)()
    }
}

impl Default for ProbeClock {
    fn default() -> Self {
        Self::new(Instant::now)
    }
}

impl PartialEq for ProbeClock {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ProbeClock {}

impl std::fmt::Debug for ProbeClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProbeClock")
    }
}
/// Maximum stdout the version probe may write or retain.
const VERSION_OUTPUT_LIMIT: usize = 4 * 1024;

/// Version-probe parsers the daemon compiles in, selected by the parser id a
/// runtime definition names under `version_probe.parser`.
///
/// The compiled parsers ([`crate::agent::host::DATA_DRIVEN_PARSERS`]:
/// `semver-v1`, `semver-line-v1`, `semver-revision-line-v1` and
/// `semver-prerelease-line-v1`) are data-driven:
/// the declared arguments print one `MAJOR.MINOR.PATCH` release (with a
/// `-R<n>[.<m>]` revision or a `-<prerelease>` suffix for the last two), bare
/// or inside the declared line template, that must lie in the declared range,
/// so a package update moves the range without a daemon release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VersionProbe<'a>(&'a VersionProbePolicy);

impl<'a> VersionProbe<'a> {
    /// Resolves a definition's parser id, or `None` for an id this daemon does
    /// not compile in or a data-driven parser without its policy.
    fn for_definition(definition: &'a RuntimeDefinition) -> Option<Self> {
        is_data_driven(definition.version_probe_parser()?.as_str())
            .then(|| definition.version_probe_policy().map(Self))
            .flatten()
    }

    /// The version the declared grammar reads from raw probe `output`.
    fn read_version(self, output: &str) -> Option<ProbeVersion> {
        self.0.read_output(output)
    }
}

/// Position of a runtime id in the reported inventory: the reserved ids (the
/// shell and the official aliases) keep their documented order, every other
/// runtime follows in id order.
fn inventory_rank(runtime_id: &RuntimeId) -> usize {
    RESERVED_RUNTIME_IDS
        .iter()
        .position(|reserved| *reserved == runtime_id.as_str())
        .unwrap_or(RESERVED_RUNTIME_IDS.len())
}

/// Build the live capability snapshot for this host.
///
/// `supported_agents` is every runtime the registry serves (the built-in shell
/// and every installed, enabled and selected package runtime) plus every
/// resolvable host agent profile (Part C). `runtimes` reports, per agent, whether
/// its backing program is present on `PATH`: a runtime launched through the
/// host's login shell is always available (no path), and every other runtime
/// probes its (possibly-overridden) program. A runtime whose definition names a
/// version-probe parser additionally reports its version and whether the daemon
/// accepts it. Probing uses the same executable check as the launch path
/// ([`which_executable`]) so "available" agrees with what a launch would accept.
/// A version probe runs under the `PATH` the launch would see: `base_env` (the
/// environment the daemon forwards to agents) overridden by the profile's own
/// environment. The probes of all entries are collected first and run once per
/// distinct program, in parallel, through `cache`; blocking work, so an async
/// caller runs this on a blocking thread.
/// `git_available` reflects a `git` probe and currently also gates worktree support.
#[must_use]
pub(crate) fn host_capabilities(
    daemon_version: &str,
    profiles: &ProfileRegistry,
    base_env: &BaseEnv,
    search_path: Option<&OsStr>,
    cache: &ProbeCache,
) -> HostCapabilities {
    host_capabilities_for(
        daemon_version,
        profiles,
        &profiles.runtimes().registry(),
        base_env,
        search_path,
        cache,
    )
}

/// The capability snapshot without any runtime inventory: the feature flags,
/// the daemon version, `git` and the runtime API report, with empty `supported_agents` and `runtimes`.
///
/// This is what `host.inspect` answers for a client that only needs the flags;
/// it resolves and probes no program besides `git`.
#[must_use]
pub(crate) fn host_capability_flags(
    daemon_version: &str,
    search_path: Option<&OsStr>,
) -> HostCapabilities {
    capability_snapshot(daemon_version, Vec::new(), Vec::new(), search_path)
}

/// [`host_capabilities`] through a probe cache of its own, so a call never
/// sees a result an earlier call stored.
#[cfg(test)]
pub(crate) fn host_capabilities_uncached(
    daemon_version: &str,
    profiles: &ProfileRegistry,
    base_env: &BaseEnv,
) -> HostCapabilities {
    host_capabilities(
        daemon_version,
        profiles,
        base_env,
        crate::agent::process_search_path().as_deref(),
        &ProbeCache::new(pohunek_service_config::DEFAULT_INVENTORY_PROBE),
    )
}

/// [`host_capabilities_for`] through a probe cache of its own.
#[cfg(test)]
fn host_capabilities_for_uncached(
    daemon_version: &str,
    profiles: &ProfileRegistry,
    registry: &RuntimeRegistry,
    base_env: &BaseEnv,
) -> HostCapabilities {
    host_capabilities_for(
        daemon_version,
        profiles,
        registry,
        base_env,
        crate::agent::process_search_path().as_deref(),
        &ProbeCache::new(pohunek_service_config::DEFAULT_INVENTORY_PROBE),
    )
}

/// A runtime entry whose version probe is still to be read from the probe
/// results: the entry sits at `index` of the inventory.
struct PendingProbe {
    index: usize,
    request: ProbeRequest,
    policy: VersionProbePolicy,
}

/// [`host_capabilities`] against an explicit runtime registry.
///
/// Version-manager lookups are memoized per inventory (see [`dispatch::LookupMemo`]),
/// so profiles that share one shim name behind one install trigger one
/// lookup, not one per profile.
fn host_capabilities_for(
    daemon_version: &str,
    profiles: &ProfileRegistry,
    registry: &RuntimeRegistry,
    base_env: &BaseEnv,
    search_path: Option<&OsStr>,
    cache: &ProbeCache,
) -> HostCapabilities {
    let mut definitions: Vec<&Arc<RuntimeDefinition>> = registry.definitions().collect();
    // The sort is stable, so runtimes outside the reserved set stay in id order.
    definitions.sort_by_key(|definition| inventory_rank(definition.runtime_id()));

    let mut supported_agents = Vec::with_capacity(definitions.len());
    let mut runtimes = Vec::with_capacity(definitions.len());
    let mut pending = Vec::new();
    let mut memo = dispatch::LookupMemo::default();
    for definition in definitions {
        let agent = definition.runtime_id().as_str();
        let agent_base = RuntimeRef::from(definition.runtime_id().clone());
        let planned = match definition.program() {
            // A host-shell runtime needs no named binary on PATH.
            LaunchProgram::HostShell(_) => (
                AgentRuntime {
                    agent: agent.to_owned(),
                    agent_base: Some(agent_base),
                    available: true,
                    path: None,
                    version: None,
                    supported: None,
                    version_untested: false,
                    config_home_id: None,
                    display_name: None,
                    audience: None,
                    options: Vec::new(),
                },
                None,
            ),
            LaunchProgram::Fixed(program) => probe_definition(
                agent,
                agent_base,
                definition,
                program,
                &ProbeEnvironment::for_launch(base_env, &[], search_path),
                &mut memo,
            ),
        };
        let entry = place_runtime(&mut runtimes, &mut pending, planned);
        entry.config_home_id = config_home_id(profiles, definition, base_env, &[]);
        supported_agents.push(agent.to_owned());
    }

    // Host profiles: each resolvable profile is a launchable agent name; probe its
    // resolved program exactly as its base runtime, so availability is consistent.
    for agent in profiles.enumerate() {
        // A pinned profile is described by the definition it launches from,
        // and is unavailable once that package cannot launch a fresh session.
        let launchable = profiles.runtimes().verify_launchable(&agent.definition);
        let agent_base = RuntimeRef::from(agent.base.clone());
        let planned = match (&launchable, agent.profile.as_ref()) {
            (Err(_), _) => (unavailable_runtime(&agent.name, agent_base), None),
            (Ok(()), Some(profile)) => probe_definition(
                &agent.name,
                agent_base,
                &agent.definition,
                &profile.program,
                &ProbeEnvironment::for_launch(base_env, &profile.env, search_path),
                &mut memo,
            ),
            (Ok(()), None) => probe_definition(
                &agent.name,
                agent_base,
                &agent.definition,
                agent.definition.program().as_str(),
                &ProbeEnvironment::for_launch(base_env, &[], search_path),
                &mut memo,
            ),
        };
        let entry = place_runtime(&mut runtimes, &mut pending, planned);
        enrich_agent_labels(entry, &agent);
        // A locked preset offers no choice to a picker; a launch of it
        // refuses any selection.
        if let Some(profile) = agent
            .profile
            .as_ref()
            .filter(|profile| !profile.preset.as_ref().is_some_and(|preset| preset.locked))
        {
            entry.options = options::inspected(&profile.options);
        }
        if launchable.is_ok() {
            if let Some(profile) = agent.profile.as_ref() {
                entry.config_home_id =
                    config_home_id(profiles, &agent.definition, base_env, &profile.env);
            }
        }
        supported_agents.push(agent.name);
    }
    for profile in profiles.unavailable_pinned() {
        runtimes.push(unavailable_runtime(
            &profile.name,
            RuntimeRef::from(profile.base),
        ));
        supported_agents.push(profile.name);
    }

    let requests: Vec<&ProbeRequest> = pending.iter().map(|probe| &probe.request).collect();
    let outputs = cache.fetch(&requests, Instant::now());
    let versions = apply_probe_outputs(&mut runtimes, &pending, outputs);
    // A floor is judged against the version the probe read under the runtime's
    // own grammar, as a launch does; an entry without one (no probe, the host
    // shell) fails every floor closed.
    for (entry, version) in runtimes.iter_mut().zip(&versions) {
        options::apply_floors(&mut entry.options, version.as_ref());
    }

    capability_snapshot(daemon_version, supported_agents, runtimes, search_path)
}

/// Reads each pending probe's raw `outputs` with its runtime's own grammar and
/// range, and records the version and support on the inventory entry.
///
/// Returns the version read for every entry, `None` where no probe read one.
fn apply_probe_outputs(
    runtimes: &mut [AgentRuntime],
    pending: &[PendingProbe],
    outputs: Vec<Option<String>>,
) -> Vec<Option<ProbeVersion>> {
    let mut versions = vec![None; runtimes.len()];
    for (probe, output) in pending.iter().zip(outputs) {
        let parsed = output
            .as_deref()
            .and_then(|output| VersionProbe(&probe.policy).read_version(output));
        let entry = &mut runtimes[probe.index];
        entry.version = parsed.as_ref().map(ToString::to_string);
        entry.supported = Some(
            parsed
                .as_ref()
                .is_some_and(|version| probe.policy.supports(version)),
        );
        // A forward-compatible newer release is outside the declared range
        // (`supported: Some(false)`) but launches untested (#2917); mark it so
        // clients can tell it from a refused release. A denied release reads
        // neither supported nor untested.
        entry.version_untested = parsed.as_ref().is_some_and(|version| {
            !probe.policy.supports(version) && probe.policy.is_forward_compatible(version)
        });
        versions[probe.index] = parsed;
    }
    versions
}

/// Appends `planned` to the inventory, queues its probe, and returns the entry.
fn place_runtime<'a>(
    runtimes: &'a mut Vec<AgentRuntime>,
    pending: &mut Vec<PendingProbe>,
    (runtime, probe): PlannedRuntime,
) -> &'a mut AgentRuntime {
    if let Some((request, policy)) = probe {
        pending.push(PendingProbe {
            index: runtimes.len(),
            request,
            policy,
        });
    }
    runtimes.push(runtime);
    runtimes
        .last_mut()
        .expect("the entry was pushed just above")
}

/// Copy the presentation labels of resolved profile `agent` onto its
/// inventory `entry`: the `display_name` when the profile sets one (absent
/// otherwise, so clients show the agent name) and the `audience` only when
/// the profile sets one (absent on the wire means owner).
///
/// Only a resolvable profile carries labels — bare runtimes keep the absent
/// form, and an unresolvable pinned profile has no validated labels to copy —
/// so every labelled entry names a profile a launch would accept.
fn enrich_agent_labels(entry: &mut AgentRuntime, agent: &ResolvedAgent) {
    let Some(profile) = agent.profile.as_ref() else {
        return;
    };
    entry.display_name.clone_from(&profile.display_name);
    entry.audience = profile.audience;
}

/// The feature flags every snapshot carries around the inventory.
fn capability_snapshot(
    daemon_version: &str,
    supported_agents: Vec<String>,
    runtimes: Vec<AgentRuntime>,
    search_path: Option<&OsStr>,
) -> HostCapabilities {
    let git_available = which_on_path("git", search_path).is_some();

    HostCapabilities {
        daemon_version: daemon_version.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        supported_agents,
        runtimes,
        git_available,
        // Worktree-per-session is implemented on top of `git worktree`, so its
        // availability currently follows git's presence on the host.
        worktree_supported: git_available,
        terminal_read_supported: true,
        output_read_supported: true,
        session_wait_supported: true,
        session_search_supported: true,
        session_wait_turn_supported: true,
        session_new_cwd_supported: true,
        session_new_input_ack_supported: true,
        session_new_secret_env_supported: true,
        session_new_request_id_supported: true,
        session_new_context_pin_supported: true,
        session_new_fetch_ref_supported: true,
        session_new_agent_options_supported: true,
        session_new_skip_repo_hooks_supported: true,
        session_new_sandbox_supported: false,
        session_attention_isolation_supported: true,
        session_list_tree_filters_supported: true,
        session_retention_selector_supported: true,
        session_remove_tree_supported: true,
        session_loss_groups_supported: true,
        session_adopt_supported: true,
        session_move_supported: false,
        session_screen_links_supported: true,
        session_claim_ownership_supported: true,
        // The recommended role for a first attach comes from service config;
        // the `host.inspect` handler fills it in.
        attach_default_ownership: None,
        // The heartbeat bounds come from service config; the `host.inspect`
        // handler fills them in.
        subscribe_heartbeat: None,
        session_new_branch_source_supported: true,
        package_install_commands_supported: true,
        package_setup_supported: true,
        package_create_profile_program_supported: true,
        package_install_index_supported: false,
        package_install_index_context_supported: false,
        package_index_apply_supported: false,
        package_bind_profile_expected_supported: true,
        package_create_profile_supported: true,
        package_create_profile_options_supported: true,
        package_create_preset_supported: true,
        package_remove_profile_supported: true,
        integration_agent_skill_supported: true,
        // Filled by the `host.inspect` handler from the registry's config dir.
        host_hooks: None,
        runtime_api: Some(SUPPORTED_RUNTIME_API),
        runtime_features: runtime_feature_ids().map(str::to_owned).collect(),
    }
}

/// The opaque identifier of the config home a launch of `definition` with
/// the profile environment `profile_env` gives its agent.
///
/// The home is resolved by the same rule the integration lifecycle and the
/// transcript observer use ([`Home::resolve`]). `None` when the runtime
/// declares no config home, the home cannot be resolved, or the host cannot
/// key the identifier: an inventory never fails on it.
fn config_home_id(
    profiles: &ProfileRegistry,
    definition: &RuntimeDefinition,
    base_env: &BaseEnv,
    profile_env: &[(String, String)],
) -> Option<String> {
    let declared = definition.config_home()?;
    let home = match Home::resolve(declared, base_env, profile_env) {
        Ok(home) => home,
        Err(error) => {
            debug!(
                runtime = definition.runtime_id().as_str(),
                code = %error.code,
                "config home does not resolve; reporting no config_home_id"
            );
            return None;
        }
    };
    profiles
        .revision_keys()
        .config_home_id(&home.identity())
        .ok()
}

/// The entry of an agent name that has nothing to launch right now.
fn unavailable_runtime(agent: &str, agent_base: RuntimeRef) -> AgentRuntime {
    AgentRuntime {
        agent: agent.to_owned(),
        agent_base: Some(agent_base),
        available: false,
        path: None,
        version: None,
        supported: None,
        version_untested: false,
        config_home_id: None,
        display_name: None,
        audience: None,
        options: Vec::new(),
    }
}

/// A runtime entry plus the version probe still to run for it, when it has one.
type PlannedRuntime = (AgentRuntime, Option<(ProbeRequest, VersionProbePolicy)>);

/// Probe `program` for `definition`, honouring its version-probe parser.
///
/// `memo` carries the version-manager answers of the inventory being
/// planned, so two profiles behind one shim share one lookup.
fn probe_definition(
    agent: &str,
    agent_base: RuntimeRef,
    definition: &RuntimeDefinition,
    program: &str,
    environment: &ProbeEnvironment,
    memo: &mut dispatch::LookupMemo,
) -> PlannedRuntime {
    match definition.version_probe_parser() {
        Some(_) => {
            plan_versioned_runtime(agent, agent_base, program, definition, environment, memo)
        }
        None => (
            probe_runtime(
                agent,
                agent_base,
                program,
                environment.search_path.as_deref(),
            ),
            None,
        ),
    }
}

/// Probe `PATH` for an agent's backing program and build its runtime entry.
///
/// `available` is true exactly when the program resolves to an **executable** on
/// `PATH` (the launch-path check, [`which_executable`]); the resolved path is
/// reported when found.
fn probe_runtime(
    agent: &str,
    agent_base: RuntimeRef,
    binary: &str,
    search_path: Option<&OsStr>,
) -> AgentRuntime {
    match which_executable(binary, search_path) {
        Some(path) => AgentRuntime {
            agent: agent.to_owned(),
            agent_base: Some(agent_base),
            available: true,
            path: Some(path.display().to_string()),
            version: None,
            supported: None,
            version_untested: false,
            config_home_id: None,
            display_name: None,
            audience: None,
            options: Vec::new(),
        },
        None => AgentRuntime {
            agent: agent.to_owned(),
            agent_base: Some(agent_base),
            available: false,
            path: None,
            version: None,
            supported: None,
            version_untested: false,
            config_home_id: None,
            display_name: None,
            audience: None,
            options: Vec::new(),
        },
    }
}

/// Resolve an executable for the compiled parser `definition` names and plan
/// its version probe, without running it.
///
/// A present runtime always reports `supported` once the probe result is
/// read: `Some(true)` only for an accepted version, `Some(false)` for any
/// other version, unparseable output or a parser id this daemon does not
/// compile in (which plans no probe, so the entry starts at `Some(false)`).
fn plan_versioned_runtime(
    agent: &str,
    agent_base: RuntimeRef,
    binary: &str,
    definition: &RuntimeDefinition,
    environment: &ProbeEnvironment,
    memo: &mut dispatch::LookupMemo,
) -> PlannedRuntime {
    let Some(program) = ValidatedLaunchProgram::resolve(binary, environment.search_path.as_deref())
    else {
        return (
            AgentRuntime {
                agent: agent.to_owned(),
                agent_base: Some(agent_base),
                available: false,
                path: None,
                version: None,
                supported: None,
                version_untested: false,
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
            None,
        );
    };
    // A version-manager shim resolves to the executable the manager names,
    // read-only and offline; the probe request runs against that file, while
    // the entry keeps the launched link path. Nothing installed means the
    // agent is present but unsupported, with no probe planned. Any other
    // program probes under its own link path, so an `argv[0]` dispatcher
    // behind a link reports the release its own name selects; a plain link
    // to another executable probes the link itself.
    let probe_program = match dispatch::classify(program.as_path()) {
        dispatch::Dispatch::Direct => Some(program.as_path().to_path_buf()),
        dispatch::Dispatch::Mise { manager, bin_name } => memo
            .resolve(
                &manager,
                &bin_name,
                &environment.owner_locations,
                environment.launch_path.as_deref(),
                VERSION_PROBE_TIMEOUT,
                &Instant::now,
            )
            .ok(),
    };
    let Some(probe_program) = probe_program else {
        return (
            AgentRuntime {
                agent: agent.to_owned(),
                agent_base: Some(agent_base),
                available: true,
                path: Some(program.as_path().display().to_string()),
                version: None,
                supported: Some(false),
                version_untested: false,
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
            None,
        );
    };

    let probe = VersionProbe::for_definition(definition).map(|probe| {
        (
            ProbeRequest::new(
                &probe_program,
                probe.0.args(),
                environment.launch_path.as_deref(),
                definition.launch_env(),
            ),
            probe.0.clone(),
        )
    });
    (
        AgentRuntime {
            agent: agent.to_owned(),
            agent_base: Some(agent_base),
            available: true,
            path: Some(program.as_path().display().to_string()),
            version: None,
            supported: Some(false),
            version_untested: false,
            config_home_id: None,
            display_name: None,
            audience: None,
            options: Vec::new(),
        },
        probe,
    )
}

/// Plans and runs one runtime's version probe through a probe cache of its
/// own, returning the finished inventory entry.
#[cfg(test)]
fn probe_versioned_runtime(
    agent: &str,
    agent_base: RuntimeRef,
    binary: &str,
    definition: &RuntimeDefinition,
    environment: &ProbeEnvironment,
) -> AgentRuntime {
    probed_entry(plan_versioned_runtime(
        agent,
        agent_base,
        binary,
        definition,
        environment,
        &mut dispatch::LookupMemo::default(),
    ))
}

/// Runs the probe of `planned`, if any, through a probe cache of its own.
#[cfg(test)]
fn probed_entry((runtime, probe): PlannedRuntime) -> AgentRuntime {
    let mut runtimes = vec![runtime];
    let pending: Vec<PendingProbe> = probe
        .into_iter()
        .map(|(request, policy)| PendingProbe {
            index: 0,
            request,
            policy,
        })
        .collect();
    let requests: Vec<&ProbeRequest> = pending.iter().map(|probe| &probe.request).collect();
    let cache = ProbeCache::new(pohunek_service_config::DEFAULT_INVENTORY_PROBE);
    let outputs = cache.fetch(&requests, Instant::now());
    apply_probe_outputs(&mut runtimes, &pending, outputs);
    runtimes.remove(0)
}

/// The environment a version probe runs in: the `PATH` the launched agent
/// will see and the owner location variables a version-manager lookup
/// resolves against.
#[derive(Debug, Clone)]
pub(crate) struct ProbeEnvironment {
    /// The `PATH` the launched agent will see; the probe runs under it.
    pub(crate) launch_path: Option<OsString>,
    /// The owner location variables a version-manager lookup resolves
    /// against, selected from the base environment and profile pairs the
    /// launched agent will see.
    pub(crate) owner_locations: dispatch::OwnerLocations,
    /// The `PATH` the daemon resolves the agent executable on: its registry's
    /// search path.
    pub(crate) search_path: Option<OsString>,
}

impl ProbeEnvironment {
    /// Builds the probe environment of one launch: the `PATH` the launched
    /// agent will see, read from the daemon's base environment overridden by
    /// the profile pairs, and the owner location variables selected from
    /// those same two sources. `search_path` is where the daemon resolves the
    /// executable.
    pub(crate) fn for_launch(
        base: &BaseEnv,
        profile_env: &[(String, String)],
        search_path: Option<&OsStr>,
    ) -> Self {
        Self {
            search_path: search_path.map(OsStr::to_os_string),
            launch_path: effective_variable(base, profile_env, SEARCH_PATH_VAR),
            owner_locations: dispatch::OwnerLocations::from_launch(base, profile_env),
        }
    }
}

/// [`crate::agent::host::validate_launch_runtime`] for an already resolved definition.
///
/// # Errors
///
/// Returns `agent_binary_missing`, naming only the program's file name, when
/// the program does not resolve to an executable, and
/// `agent_runtime_unsupported` when the probe rejects an executable that
/// exists or the definition names a parser this daemon does not provide.
///
/// `environment` carries the `PATH` the launched agent will see; the probe
/// runs under it.
pub(crate) fn validate_definition_launch(
    definition: &RuntimeDefinition,
    spawn: Spawn<'_>,
    environment: &ProbeEnvironment,
) -> Result<Option<ValidatedLaunchProgram>, ProtocolError> {
    validate_definition_launch_with_timeout(definition, spawn, environment, VERSION_PROBE_TIMEOUT)
}

/// Validate a launch definition using the caller's remaining version-probe budget.
pub(crate) fn validate_definition_launch_with_timeout(
    definition: &RuntimeDefinition,
    spawn: Spawn<'_>,
    environment: &ProbeEnvironment,
    timeout: Duration,
) -> Result<Option<ValidatedLaunchProgram>, ProtocolError> {
    validate_definition_launch_with_clock(definition, spawn, environment, timeout, &Instant::now)
}

/// [`validate_definition_launch_with_timeout`] reading the probe's deadline
/// from `now`.
fn validate_definition_launch_with_clock(
    definition: &RuntimeDefinition,
    spawn: Spawn<'_>,
    environment: &ProbeEnvironment,
    timeout: Duration,
    now: &impl Fn() -> Instant,
) -> Result<Option<ValidatedLaunchProgram>, ProtocolError> {
    validate_definition_launch_detailed_with_clock(definition, spawn, environment, timeout, now)
        .map_err(|failure| match failure {
            LaunchValidationFailure::Missing => {
                ProtocolError::agent_binary_missing(reported_program(definition, spawn))
            }
            LaunchValidationFailure::Refused(refusal) => unsupported_version_error(refusal),
            LaunchValidationFailure::ProbeDeadline => probe_timed_out_error(),
            LaunchValidationFailure::DispatchUnresolved => {
                ProtocolError::agent_runtime_dispatch_unresolved()
            }
            LaunchValidationFailure::Unsupported | LaunchValidationFailure::ProbeTimedOut => {
                ProtocolError::agent_runtime_unsupported()
            }
        })
}

/// The `agent_runtime_unsupported` refusal for a probe that ran to its full
/// deadline, naming [`VERSION_PROBE_TIMEOUT`].
pub(crate) fn probe_timed_out_error() -> ProtocolError {
    ProtocolError::agent_runtime_probe_timed_out(VERSION_PROBE_TIMEOUT.as_secs())
}

/// The `agent_runtime_unsupported` refusal for probe output that ran to
/// completion: it names the parsed release and the supported range, or that
/// the output did not parse, and never the output itself.
pub(crate) fn unsupported_version_error(refusal: VersionRefusal) -> ProtocolError {
    match refusal {
        VersionRefusal::Unparseable => ProtocolError::agent_runtime_version_unparseable(),
        VersionRefusal::OutOfRange(range) => ProtocolError::agent_runtime_version_out_of_range(
            &range.version,
            &range.min,
            range.below.as_ref(),
        ),
        VersionRefusal::PrereleaseBelowMin(range) => {
            ProtocolError::agent_runtime_version_prerelease_below_min(
                &range.version,
                &range.version.release(),
                &range.min,
            )
        }
        VersionRefusal::Denied(range) => {
            ProtocolError::agent_runtime_version_denied(&range.version)
        }
    }
}

/// The program name a missing-executable refusal reports: the file name of
/// the spawned program, so a configured absolute path never reaches the
/// error, else the runtime id.
fn reported_program<'a>(definition: &'a RuntimeDefinition, spawn: Spawn<'a>) -> &'a str {
    match spawn {
        Spawn::Program(binary) => Path::new(binary).file_name().and_then(OsStr::to_str),
        Spawn::HostShell => None,
    }
    .unwrap_or_else(|| definition.runtime_id().as_str())
}

/// Why a launch-time validation failed, retaining a shortened-budget timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaunchValidationFailure {
    /// The program does not resolve to an executable; no probe ran.
    Missing,
    /// The probe exited successfully, and its output names no supported
    /// release.
    Refused(VersionRefusal),
    /// The probe failed (a non-zero exit or a setup failure), or the
    /// definition names a parser this daemon does not provide.
    Unsupported,
    /// The probe ran to its full [`VERSION_PROBE_TIMEOUT`] deadline without
    /// exiting.
    ProbeDeadline,
    /// The probe outran a budget shorter than [`VERSION_PROBE_TIMEOUT`].
    ProbeTimedOut,
    /// The program is a version-manager shim whose manager names no
    /// installed release of the agent, so the probe never ran. The version
    /// check never installs or updates a tool.
    DispatchUnresolved,
}

impl LaunchValidationFailure {
    /// Maps a version-manager lookup failure onto a validation failure: an
    /// empty install set reports no installed release, while a deadline
    /// follows the shortened-budget rule and every other lookup failure
    /// reads as a failed probe.
    fn from_dispatch(failure: dispatch::DispatchFailure, shortened_budget: bool) -> Self {
        match failure {
            dispatch::DispatchFailure::Unresolved => Self::DispatchUnresolved,
            dispatch::DispatchFailure::TimedOut if shortened_budget => Self::ProbeTimedOut,
            dispatch::DispatchFailure::TimedOut => Self::ProbeDeadline,
            dispatch::DispatchFailure::Invalid | dispatch::DispatchFailure::Unavailable => {
                Self::Unsupported
            }
        }
    }
}

/// Validate a launch definition and preserve whether its version probe timed out.
///
/// The spawned program is resolved first for every launch, so a missing
/// executable is told apart from one the probe rejects. A bare host-shell
/// launch ([`Spawn::HostShell`]) is the exception: it spawns the configured
/// shell command, which its launch resolves. A runtime with a version probe
/// is never a host shell, so such a launch is refused rather than unprobed.
pub(crate) fn validate_definition_launch_with_timeout_detailed(
    definition: &RuntimeDefinition,
    spawn: Spawn<'_>,
    environment: &ProbeEnvironment,
    timeout: Duration,
    clock: &ProbeClock,
) -> Result<Option<ValidatedLaunchProgram>, LaunchValidationFailure> {
    validate_definition_launch_detailed_with_clock(definition, spawn, environment, timeout, &|| {
        clock.now()
    })
}

/// [`validate_definition_launch_with_timeout_detailed`] reading the probe's
/// deadline from `now`.
fn validate_definition_launch_detailed_with_clock(
    definition: &RuntimeDefinition,
    spawn: Spawn<'_>,
    environment: &ProbeEnvironment,
    timeout: Duration,
    now: &impl Fn() -> Instant,
) -> Result<Option<ValidatedLaunchProgram>, LaunchValidationFailure> {
    let probed = definition.version_probe_parser().is_some();
    let binary = match spawn {
        Spawn::HostShell if probed => return Err(LaunchValidationFailure::Unsupported),
        Spawn::HostShell => return Ok(None),
        Spawn::Program(binary) => binary,
    };
    if !probed {
        // The same resolution the launch applies to a program it spawns by
        // name: an executable on the daemon's `PATH` with a UTF-8 path.
        return if which_executable(binary, environment.search_path.as_deref())
            .is_some_and(|path| path.to_str().is_some())
        {
            Ok(None)
        } else {
            Err(LaunchValidationFailure::Missing)
        };
    }
    let shortened_budget = timeout < VERSION_PROBE_TIMEOUT;
    let mut timeout = timeout.min(VERSION_PROBE_TIMEOUT);

    let program = ValidatedLaunchProgram::resolve(binary, environment.search_path.as_deref())
        .ok_or(LaunchValidationFailure::Missing)?;
    let Some(probe) = VersionProbe::for_definition(definition) else {
        return Err(LaunchValidationFailure::Unsupported);
    };
    let policy = probe.0;
    // A version-manager shim dispatches on its own link name, so running
    // the link reports the manager's own release. `mise which` names the
    // installed executable the shim would run; that executable is probed in
    // the private sandbox, and the recorded release is the one the manager
    // named, while the launch keeps execing the shim link.
    let probe_path = match dispatch::classify(program.as_path()) {
        dispatch::Dispatch::Direct => program.as_path().to_path_buf(),
        dispatch::Dispatch::Mise { manager, bin_name } => {
            let lookup_started = now();
            let installed = dispatch::resolve(
                &manager,
                &bin_name,
                &environment.owner_locations,
                environment.launch_path.as_deref(),
                timeout,
                now,
            )
            .map_err(|failure| LaunchValidationFailure::from_dispatch(failure, shortened_budget))?;
            timeout = timeout.saturating_sub(now().saturating_duration_since(lookup_started));
            installed
        }
    };
    let outcome = spawn_and_collect_probe(
        &probe_path,
        policy,
        environment.launch_path.as_deref(),
        definition.launch_env(),
        timeout,
        &[],
        now,
    );
    match outcome {
        // A forward-compatible newer release launches untested (#2917): the
        // version is recorded and the declared range rides along so the
        // launch warns once; true refusals keep the existing error.
        ProbeOutcome::Output(output) => match policy.assess_output(&output) {
            VersionAssessment::Supported(version) => Ok(Some(program.with_version(version))),
            VersionAssessment::Untested {
                version,
                min,
                below,
            } => Ok(Some(
                program.with_version(version).with_untested((min, below)),
            )),
            VersionAssessment::Refused(refusal) => Err(LaunchValidationFailure::Refused(refusal)),
        },
        ProbeOutcome::TimedOut if shortened_budget => Err(LaunchValidationFailure::ProbeTimedOut),
        ProbeOutcome::TimedOut => Err(LaunchValidationFailure::ProbeDeadline),
        ProbeOutcome::Failed | ProbeOutcome::Unavailable => {
            Err(LaunchValidationFailure::Unsupported)
        }
    }
}

/// How a version probe ended.
///
/// Callers that only need the version text collapse every non-`Output` case to
/// `None`; the distinction lets tests tell the output-limit termination apart
/// from the probe's own deadline.
#[derive(Debug)]
enum ProbeOutcome {
    /// The child exited successfully; carries the retained stdout.
    Output(String),
    /// The child exited unsuccessfully, including termination by a signal, or
    /// wrote more than the output limit.
    Failed,
    /// The deadline expired and the child's process group was terminated.
    TimedOut,
    /// The probe could not be set up, polled or read.
    Unavailable,
}

/// The environment variable that holds the executable search path.
const SEARCH_PATH_VAR: &str = "PATH";

/// Runs the probe `request` describes and returns its stdout, or `None` for
/// every outcome that is not a successful exit.
fn run_request(request: &ProbeRequest) -> Option<String> {
    match collect_probe(
        request.program(),
        request.args(),
        request.launch_path(),
        request.launch_env(),
        VERSION_PROBE_TIMEOUT,
        &[],
        &Instant::now,
    ) {
        ProbeOutcome::Output(output) => Some(output),
        ProbeOutcome::Failed | ProbeOutcome::TimedOut | ProbeOutcome::Unavailable => None,
    }
}

/// Runs `path` with the arguments `policy` declares under a runtime-neutral
/// environment plus `launch_path`, the `PATH` the launch sees, and collects
/// its bounded output.
fn spawn_and_collect_probe(
    path: &std::path::Path,
    policy: &VersionProbePolicy,
    launch_path: Option<&OsStr>,
    launch_env: &[(String, String)],
    timeout: Duration,
    seeded_env: &[(&str, &str)],
    now: &impl Fn() -> Instant,
) -> ProbeOutcome {
    collect_probe(
        path,
        policy.args(),
        launch_path,
        launch_env,
        timeout,
        seeded_env,
        now,
    )
}

/// Runs `path` with `args` through the bounded runner and collects at most
/// [`VERSION_OUTPUT_LIMIT`] bytes of its stdout.
///
/// Output past the limit ends the probe's process group and counts as a failed
/// probe; stderr is discarded.
fn collect_probe(
    path: &std::path::Path,
    args: &[String],
    launch_path: Option<&OsStr>,
    launch_env: &[(String, String)],
    timeout: Duration,
    seeded_env: &[(&str, &str)],
    now: &impl Fn() -> Instant,
) -> ProbeOutcome {
    // The runtime's `[launch_env]` pairs are the runner's fixed environment: a
    // program that self-updates unless one is set needs it during the probe
    // too. The launch `PATH` finds the interpreter of a script probe
    // (`#!/usr/bin/env node`); every other variable stays isolated.
    let spec = RunSpec {
        program: path,
        args,
        search_path: launch_path,
        env: launch_env,
        home: HomeScope::Private,
        seeded_env,
        limits: RunLimits::new(timeout, VERSION_OUTPUT_LIMIT),
        stderr: StderrPolicy::Discard,
        stdin: None,
        cwd: None,
    };
    match bounded_run::run(&spec, now, None) {
        RunOutcome::Exited(output) if output.status().success() => {
            ProbeOutcome::Output(output.stdout_lossy())
        }
        RunOutcome::Exited(_) | RunOutcome::Overflow => ProbeOutcome::Failed,
        RunOutcome::TimedOut => ProbeOutcome::TimedOut,
        RunOutcome::Cancelled | RunOutcome::Unavailable => ProbeOutcome::Unavailable,
    }
}

/// Resolve a binary name against the `PATH` environment variable.
///
/// A small dependency-free `which`: splits `PATH`, joins the name, and returns
/// the first executable file. Mirrors the agent launch-path probe rather than
/// reporting a non-executable placeholder as available.
fn which_on_path(name: &str, search_path: Option<&OsStr>) -> Option<std::path::PathBuf> {
    which_on_path_value(name, search_path?)
}

fn which_on_path_value(name: &str, path_var: &OsStr) -> Option<std::path::PathBuf> {
    hostcheck::resolve_executable(name, Some(path_var))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use pohunek_test_support::wait::{poll_until, HANG_GUARD};

    use super::*;
    use crate::agent::host::fixture::{official_host, official_profile_pin, OfficialFixtureSource};
    use crate::agent::host::{BuiltinSource, DefinitionOrigin};
    use crate::bounded_run::RunSandbox;
    use crate::procwatch::{HostInspector, Pid, ProcessFact, ProcessIdentity, ProcessInspector};

    /// How long fixture processes block; well beyond `HANG_GUARD` so a fixture
    /// can only end through the probe, never by exiting on its own.
    const FIXTURE_HOLD: Duration = Duration::from_secs(HANG_GUARD.as_secs() * 5);

    /// The daemon's own `PATH`, as a launch without a profile override sees it.
    fn process_path() -> Option<OsString> {
        std::env::var_os(SEARCH_PATH_VAR)
    }

    /// The base environment the daemon forwards to agents in this process.
    fn process_base() -> BaseEnv {
        crate::runtime::environment::base_environment(
            pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST,
            &crate::runtime::environment::EnvironmentSource::Process,
        )
        .expect("the default allowlist builds")
    }

    /// A probe environment for a launch with an explicit `PATH`: the base
    /// environment plus that path, without a profile override.
    fn probe_env(base: &BaseEnv, path: Option<&OsStr>) -> ProbeEnvironment {
        ProbeEnvironment {
            search_path: path.map(OsStr::to_os_string),
            launch_path: path.map(OsStr::to_os_string),
            owner_locations: dispatch::OwnerLocations::from_launch(base, &[]),
        }
    }

    /// An empty profile registry (no host-config layer) for the base-kind tests.
    fn no_profiles() -> ProfileRegistry {
        ProfileRegistry::default()
    }

    fn temp_agents_dir() -> crate::test_support::ScopedDir {
        crate::test_support::scoped_dir("pohunek-caps-")
    }

    #[test]
    fn shell_runtime_is_always_available() {
        let caps = host_capabilities_uncached("0.0.0", &no_profiles(), &process_base());
        let shell = caps
            .runtimes
            .iter()
            .find(|runtime| runtime.agent == "shell")
            .expect("shell runtime is reported");
        assert!(shell.available, "shell runtime must always be available");
        assert!(
            shell.path.is_none(),
            "shell runtime carries no resolved path"
        );
        assert_eq!(shell.agent_base, Some(RuntimeRef::shell()));
    }

    #[test]
    fn host_capabilities_enumerates_resolvable_profiles_and_probes_their_program() {
        let dir = temp_agents_dir();
        // A profile whose program is a real executable so availability is true.
        std::fs::write(
            dir.join("my-claude.toml"),
            format!(
                "base = \"claude\"\n{}program = \"/bin/sh\"\n",
                official_profile_pin("claude")
            ),
        )
        .expect("write profile");
        let caps = host_capabilities_uncached(
            "0.0.0",
            &ProfileRegistry::with_runtimes(Some(dir.clone()), official_host()),
            &process_base(),
        );

        assert!(
            caps.supported_agents.contains(&"my-claude".to_owned()),
            "a resolvable profile is a supported agent: {:?}",
            caps.supported_agents
        );
        let runtime = caps
            .runtimes
            .iter()
            .find(|runtime| runtime.agent == "my-claude")
            .expect("profile runtime is probed");
        // The availability invariant holds for profile programs too.
        assert_eq!(runtime.available, runtime.path.is_some());
        assert!(runtime.available, "/bin/sh resolves as executable");
        assert_eq!(runtime.agent_base, Some(RuntimeRef::claude()));
    }

    #[test]
    fn path_probe_ignores_non_executable_files() {
        let dir = temp_agents_dir();
        let git = dir.join("git");
        std::fs::write(&git, "#!/bin/sh\n").expect("write fake git");
        let mut perms = std::fs::metadata(&git).expect("metadata").permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&git, perms).expect("chmod fake git");

        assert!(
            which_on_path_value("git", dir.as_os_str()).is_none(),
            "capability probing must match launch probing and require executable files"
        );
    }

    /// A package-served definition whose `[runtime]` table carries `probe` as
    /// its `version_probe` value.
    fn probed_definition(probe: &str) -> RuntimeDefinition {
        let document = format!(
            r#"schema = 1
id = "acme.runtime.tool"
version = "1.0.0"
runtime_api = 1

[runtime]
id = "tool"
name = "Tool"
program = "tool"
args = []
detect_manifest = "any"
version_probe = {probe}

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = false

[fork]
supported = false

[native_reference]
strategy = "none"
"#
        );
        RuntimeDefinition::from_toml(
            &document,
            |package| DefinitionOrigin::Package {
                package,
                digest: protocol::PackageDigest::parse(&format!("sha256:{}", "3".repeat(64)))
                    .expect("digest"),
            },
            |_| Ok(Arc::new(crate::detect::generic_shell_manifest().clone())),
        )
        .expect("valid definition")
    }

    /// The `hermes` definition the official Hermes package serves, with its
    /// version probe.
    fn hermes_definition() -> Arc<RuntimeDefinition> {
        let registry = test_registry();
        Arc::clone(
            registry
                .resolve(&RuntimeId::hermes())
                .expect("hermes registered"),
        )
    }

    fn probe_hermes_for_test(binary: &str) -> AgentRuntime {
        probe_versioned_runtime(
            "hermes",
            RuntimeRef::hermes(),
            binary,
            &hermes_definition(),
            &probe_env(&process_base(), process_path().as_deref()),
        )
    }

    const SEMVER_PROBE: &str =
        r#"{ parser = "semver-v1", args = ["--version"], min = "1.0.0", below = "1.1.0" }"#;

    /// Registry of the built-in shell and the official Codex, Claude and
    /// Hermes packages, whose shell runtime launches a fixed program, so the
    /// inventory does not depend on the host's `$SHELL`.
    fn test_registry() -> RuntimeRegistry {
        RuntimeRegistry::from_sources(&[&BuiltinSource::new("/bin/sh"), &OfficialFixtureSource])
            .expect("the fixture registry builds")
    }

    #[test]
    fn invalid_login_shell_never_breaks_the_registry_or_non_shell_runtimes() {
        let oversized = "s".repeat(crate::agent::host::MAX_ARG_BYTES + 1);
        for shell in [
            Some(String::new()),
            Some(oversized),
            Some("/bin/s\nh".to_owned()),
            Some("/bin/s\u{7f}h".to_owned()),
            None,
        ] {
            let registry = RuntimeRegistry::from_sources(&[
                &BuiltinSource::from_login_shell(shell),
                &OfficialFixtureSource,
            ])
            .expect("an invalid login shell must not fail the registry");
            let caps =
                host_capabilities_for_uncached("0.0.0", &no_profiles(), &registry, &process_base());
            let names: Vec<&str> = caps.runtimes.iter().map(|r| r.agent.as_str()).collect();
            assert_eq!(names, RESERVED_RUNTIME_IDS);
            let shell_def = registry
                .resolve(&RuntimeId::parse("shell").expect("id"))
                .expect("shell registered");
            assert_eq!(shell_def.program().as_str(), "/bin/sh");
            registry
                .resolve(&RuntimeId::hermes())
                .expect("hermes registered");
        }
        let valid = BuiltinSource::from_login_shell(Some("/usr/bin/zsh".to_owned()));
        let registry = RuntimeRegistry::from_sources(&[&valid]).expect("registry");
        let shell_def = registry
            .resolve(&RuntimeId::parse("shell").expect("id"))
            .expect("shell registered");
        assert_eq!(shell_def.program().as_str(), "/usr/bin/zsh");
    }

    #[test]
    fn inventory_lists_reserved_runtimes_in_reserved_order_with_their_wire_shape() {
        let caps = host_capabilities_for_uncached(
            "0.0.0",
            &no_profiles(),
            &test_registry(),
            &process_base(),
        );
        let order: Vec<&str> = caps.runtimes.iter().map(|r| r.agent.as_str()).collect();
        assert_eq!(order, RESERVED_RUNTIME_IDS);
        assert_eq!(caps.supported_agents, RESERVED_RUNTIME_IDS);

        let bases: Vec<RuntimeRef> = caps
            .runtimes
            .iter()
            .map(|r| r.agent_base.clone().expect("base reported"))
            .collect();
        assert_eq!(
            bases,
            [
                RuntimeRef::shell(),
                RuntimeRef::codex(),
                RuntimeRef::claude(),
                RuntimeRef::hermes()
            ]
        );
        // Only a runtime with a version-probe parser reports a policy; the
        // official fixture keeps only the Hermes package's probe.
        for runtime in &caps.runtimes {
            assert_eq!(
                runtime.supported.is_some(),
                runtime.agent == "hermes" && runtime.available,
                "{}",
                runtime.agent
            );
        }
    }

    #[test]
    fn unknown_parser_id_reports_unsupported_in_inventory() {
        let dir = temp_agents_dir();
        let program = dir.join("tool");
        write_test_executable(&program, "#!/bin/sh\necho 'Hermes Agent v0.20.0'\n");
        let definition = probed_definition(r#"{ parser = "not-compiled" }"#);

        let runtime = probe_versioned_runtime(
            "custom",
            RuntimeRef::hermes(),
            &program.display().to_string(),
            &definition,
            &probe_env(&process_base(), process_path().as_deref()),
        );
        assert!(runtime.available);
        assert_eq!(runtime.version, None);
        assert_eq!(runtime.supported, Some(false));
    }

    #[test]
    fn profile_over_hermes_base_is_probed_with_the_hermes_parser() {
        let dir = temp_agents_dir();
        let hermes = dir.join("hermes-bin");
        write_test_executable(&hermes, "#!/bin/sh\necho 'Hermes Agent v1.0.0 (future)'\n");
        std::fs::write(
            dir.join("hermes-review.toml"),
            format!(
                "base = \"hermes\"\n{}program = \"{}\"\n",
                official_profile_pin("hermes"),
                hermes.display()
            ),
        )
        .expect("write profile");
        let caps = host_capabilities_for_uncached(
            "0.0.0",
            &ProfileRegistry::with_runtimes(Some(dir.clone()), official_host()),
            &test_registry(),
            &process_base(),
        );
        let runtime = caps
            .runtimes
            .iter()
            .find(|runtime| runtime.agent == "hermes-review")
            .expect("profile runtime reported");
        assert_eq!(runtime.agent_base, Some(RuntimeRef::hermes()));
        assert_eq!(runtime.version.as_deref(), Some("1.0.0"));
        assert_eq!(runtime.supported, Some(false));
    }

    #[test]
    fn hermes_inventory_distinguishes_supported_unsupported_and_missing() {
        let dir = temp_agents_dir();
        let hermes = dir.join("hermes");

        write_test_executable(
            &hermes,
            "#!/bin/sh\necho 'Hermes Agent v0.20.0 (2026.8.3)'\n",
        );
        let supported = probe_hermes_for_test(&hermes.display().to_string());
        assert!(supported.available);
        assert_eq!(supported.agent_base, Some(RuntimeRef::hermes()));
        assert_eq!(supported.version.as_deref(), Some("0.20.0"));
        assert_eq!(supported.supported, Some(true));

        write_test_executable(&hermes, "#!/bin/sh\necho 'Hermes Agent v1.0.0 (future)'\n");
        let wrong = probe_hermes_for_test(&hermes.display().to_string());
        assert!(wrong.available);
        assert_eq!(wrong.version.as_deref(), Some("1.0.0"));
        assert_eq!(wrong.supported, Some(false));

        write_test_executable(&hermes, "#!/bin/sh\necho 'unexpected output'\n");
        let unparseable = probe_hermes_for_test(&hermes.display().to_string());
        assert!(unparseable.available);
        assert_eq!(unparseable.version, None);
        assert_eq!(unparseable.supported, Some(false));

        let missing = probe_hermes_for_test(&dir.join("missing").display().to_string());
        assert!(!missing.available);
        assert_eq!(missing.agent_base, Some(RuntimeRef::hermes()));
        assert_eq!(missing.path, None);
        assert_eq!(missing.version, None);
        assert_eq!(missing.supported, None);
    }

    #[test]
    fn hermes_launch_policy_accepts_only_the_pinned_runtime() {
        let dir = temp_agents_dir();
        let hermes = dir.join("hermes-wrapper");
        let binary = hermes.display().to_string();
        let definition = hermes_definition();
        let validate = |binary: &str| {
            // timing-allowed: #499 pre-existing carrier call site (daaf6049a); the probe budget only bounds a hung fake agent
            validate_definition_launch(
                &definition,
                Spawn::Program(binary),
                &probe_env(&process_base(), process_path().as_deref()),
            )
        };

        write_test_executable(
            &hermes,
            "#!/bin/sh\necho 'Hermes Agent v0.20.0 (2026.8.3)'\n",
        );
        let validated = validate(&binary)
            .expect("pinned Hermes runtime")
            .expect("Hermes has a validated program");
        assert_eq!(
            validated.as_path(),
            hermes.canonicalize().expect("canonical Hermes fixture")
        );

        // The range runs up to the next major: a later 0.x release launches.
        write_test_executable(
            &hermes,
            "#!/bin/sh\necho 'Hermes Agent v0.21.0 (2026.9.1)'\n",
        );
        validate(&binary)
            .expect("a later 0.x Hermes release")
            .expect("Hermes has a validated program");

        // An out-of-range release is named with the declared range; output
        // that does not parse is never echoed.
        for (output, expected, forbidden) in [
            (
                "Hermes Agent v1.0.0 (future)",
                "reports version 1.0.0, outside its runtime's supported range",
                "(future)",
            ),
            (
                "unexpected output",
                "does not match its runtime's declared format",
                "unexpected output",
            ),
        ] {
            write_test_executable(&hermes, &format!("#!/bin/sh\necho '{output}'\n"));
            let error = validate(&binary).expect_err("incompatible Hermes runtime");
            assert_eq!(error.code, "agent_runtime_unsupported");
            assert!(error.msg.contains(expected), "{error:?}");
            assert!(!error.msg.contains(forbidden), "{error:?}");
            assert!(!error.msg.contains(&binary));
            assert!(error.recover.is_some(), "{error:?}");
        }

        let missing = dir.join("missing").display().to_string();
        let error = validate(&missing).expect_err("missing Hermes runtime");
        assert_eq!(error.code, "agent_binary_missing");
        assert!(!error.msg.contains(&missing));
    }

    /// Runs `path` as the probe of [`SEMVER_PROBE`] under the daemon's own
    /// `PATH`, with `seeded_env` set before the probe clears the environment.
    fn run_semver_probe(
        path: &Path,
        timeout: Duration,
        seeded_env: &[(&str, &str)],
        now: &impl Fn() -> Instant,
    ) -> ProbeOutcome {
        let definition = probed_definition(SEMVER_PROBE);
        let policy = definition.version_probe_policy().expect("policy");
        spawn_and_collect_probe(
            path,
            policy,
            process_path().as_deref(),
            &[],
            timeout,
            seeded_env,
            now,
        )
    }

    #[test]
    fn version_probe_clears_ambient_state_and_isolates_all_writable_paths() {
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        let marker = dir.join("isolation.txt");
        write_test_executable(
            &tool,
            &format!(
                "#!/bin/sh\n\
                 [ \"${{POHUNEK_PROBE_SENTINEL+x}}\" != x ] || exit 20\n\
                 [ \"${{PYTHONPATH+x}}\" != x ] || exit 21\n\
                 [ \"${{PYTHONHOME+x}}\" != x ] || exit 22\n\
                 [ \"${{VIRTUAL_ENV+x}}\" != x ] || exit 23\n\
                 [ \"${{CONDA_PREFIX+x}}\" != x ] || exit 24\n\
                 [ \"${{UV_PROJECT_ENVIRONMENT+x}}\" != x ] || exit 25\n\
                 [ \"$PATH\" = '{probe_path}' ] || exit 26\n\
                 [ \"${{HERMES_HOME+x}}\" != x ] || exit 27\n\
                 [ \"${{HOME##*/}}\" = home ] || exit 30\n\
                 [ \"${{XDG_CONFIG_HOME##*/}}\" = xdg-config ] || exit 32\n\
                 [ \"${{XDG_CACHE_HOME##*/}}\" = xdg-cache ] || exit 33\n\
                 [ \"${{XDG_DATA_HOME##*/}}\" = xdg-data ] || exit 34\n\
                 [ \"${{XDG_STATE_HOME##*/}}\" = xdg-state ] || exit 35\n\
                 [ \"${{XDG_RUNTIME_DIR##*/}}\" = xdg-runtime ] || exit 36\n\
                 [ \"${{TMPDIR##*/}}\" = tmp ] || exit 37\n\
                 probe_cwd=$(pwd) || exit 39\n\
                 [ \"${{probe_cwd##*/}}\" = cwd ] || exit 40\n\
                 for private_dir in \"$HOME\" \"$XDG_CONFIG_HOME\" \
                   \"$XDG_CACHE_HOME\" \"$XDG_DATA_HOME\" \"$XDG_STATE_HOME\" \
                   \"$XDG_RUNTIME_DIR\" \"$TMPDIR\"; do\n\
                   [ -d \"$private_dir\" ] || exit 41\n\
                 done\n\
                 printf 'isolated' > {marker}\n\
                 echo 1.0.0\n",
                marker = marker.display(),
                probe_path = std::env::var(SEARCH_PATH_VAR).expect("the test process has a PATH"),
            ),
        );

        let seeded_env = [
            ("PATH", "ambient-path-sentinel"),
            ("HOME", "ambient-home-sentinel"),
            ("HERMES_HOME", "ambient-hermes-sentinel"),
            ("XDG_CONFIG_HOME", "ambient-xdg-sentinel"),
            ("XDG_CACHE_HOME", "ambient-xdg-sentinel"),
            ("XDG_DATA_HOME", "ambient-xdg-sentinel"),
            ("XDG_STATE_HOME", "ambient-xdg-sentinel"),
            ("XDG_RUNTIME_DIR", "ambient-xdg-sentinel"),
            ("PYTHONPATH", "ambient-python-sentinel"),
            ("PYTHONHOME", "ambient-python-sentinel"),
            ("VIRTUAL_ENV", "ambient-python-sentinel"),
            ("CONDA_PREFIX", "ambient-python-sentinel"),
            ("UV_PROJECT_ENVIRONMENT", "ambient-python-sentinel"),
            ("POHUNEK_PROBE_SENTINEL", "present"),
        ];
        // timing-allowed: #964 pre-existing probe call site (b26d8edf1); the budget only bounds a hung fake
        let outcome = run_semver_probe(&tool, VERSION_PROBE_TIMEOUT, &seeded_env, &Instant::now);
        assert!(matches!(outcome, ProbeOutcome::Output(_)), "{outcome:?}");
        assert_eq!(
            std::fs::read_to_string(marker).expect("isolation marker"),
            "isolated"
        );
    }

    #[test]
    fn version_probe_directories_are_owner_private() {
        let sandbox = RunSandbox::create().expect("create probe sandbox");
        for path in std::iter::once(sandbox.root()).chain(sandbox.private_dirs()) {
            let mode = std::fs::metadata(path)
                .expect("private directory metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let root = sandbox.root().to_path_buf();
        drop(sandbox);
        assert!(!root.exists(), "probe sandbox must be removed on drop");
    }

    #[test]
    fn version_probe_honors_its_timeout_argument() {
        const STEPS: u32 = 4;
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        write_test_executable(
            &tool,
            &format!("#!/bin/sh\nsleep {}\n", FIXTURE_HOLD.as_secs()),
        );
        // The fake clock advances by a quarter of the timeout on every read. The
        // first read starts the deadline; the child never exits, so the probe
        // must stop on exactly the read that reaches `start + timeout`.
        let timeout = Duration::from_secs(8);
        let start = Instant::now();
        let reads = Cell::new(0_u32);
        let clock = || {
            let read = reads.get();
            reads.set(read + 1);
            start + (timeout / STEPS) * read
        };

        let outcome = run_semver_probe(&tool, timeout, &[], &clock);

        assert!(matches!(outcome, ProbeOutcome::TimedOut), "{outcome:?}");
        assert_eq!(
            reads.get(),
            STEPS + 1,
            "the probe must expire when the clock reaches start + timeout"
        );
    }

    #[test]
    fn a_probe_that_reaches_its_full_deadline_is_refused_with_its_own_message() {
        const STEPS: u32 = 4;
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        let binary = tool.display().to_string();
        write_test_executable(
            &tool,
            &format!("#!/bin/sh\nsleep {}\n", FIXTURE_HOLD.as_secs()),
        );
        let definition = probed_definition(SEMVER_PROBE);
        // The fake clock advances by a quarter of the deadline on every read, so
        // the probe ends on the read that reaches it without waiting.
        let start = Instant::now();
        let reads = Cell::new(0_u32);
        let clock = || {
            let read = reads.get();
            reads.set(read + 1);
            start + (VERSION_PROBE_TIMEOUT / STEPS) * read
        };

        let error = validate_definition_launch_with_clock(
            &definition,
            Spawn::Program(&binary),
            &probe_env(&process_base(), process_path().as_deref()),
            VERSION_PROBE_TIMEOUT,
            &clock,
        )
        .expect_err("a probe that never exits is refused");
        assert_eq!(error.code, "agent_runtime_unsupported");
        assert!(
            error
                .msg
                .contains("version check did not finish within 2 seconds"),
            "{error:?}"
        );
        assert!(!error.msg.contains(&binary), "{error:?}");
        assert!(error.recover.is_some(), "{error:?}");

        // A budget shorter than the deadline that runs out is the doctor's
        // budget, not the probe's deadline.
        reads.set(0);
        let shortened = validate_definition_launch_detailed_with_clock(
            &definition,
            Spawn::Program(&binary),
            &probe_env(&process_base(), process_path().as_deref()),
            VERSION_PROBE_TIMEOUT / 2,
            &clock,
        );
        assert_eq!(
            shortened.err(),
            Some(LaunchValidationFailure::ProbeTimedOut)
        );
    }

    #[test]
    fn version_probe_timeout_kills_descendants() {
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        let pid_file = dir.join("descendant.pid");
        // Both sleepers are started before the descendant records its pid, so
        // the whole tree exists when the test observes it.
        write_test_executable(
            &tool,
            &format!(
                "#!/bin/sh\n\
                 sleep {hold} &\n\
                 sh -c 'echo $$ > {pid_file}; exec sleep {hold}' &\n\
                 wait\n",
                pid_file = pid_file.display(),
                hold = FIXTURE_HOLD.as_secs(),
            ),
        );
        let inspector = HostInspector::new();
        let own_group = process_group_of(inspector, std::process::id());
        let tree = RefCell::new(Vec::new());
        let _leak_guard = TreeGuard {
            inspector,
            tree: &tree,
        };

        // The deadline is driven by a clock that expires only once the test has
        // observed the live process tree: the first read starts the deadline and
        // the next one waits for the descendant's pid, records the tree with its
        // start identities, checks the kernel's process groups, and then reports
        // the deadline as reached. No attempt can time out before the tree exists.
        let timeout = Duration::from_secs(1);
        let start = Instant::now();
        let reads = Cell::new(0_u32);
        let clock = || {
            let read = reads.get();
            reads.set(read + 1);
            if read == 0 {
                return start;
            }
            if tree.borrow().is_empty() {
                observe_probe_tree(inspector, &pid_file, own_group, &tree);
            }
            start + timeout
        };
        let outcome = run_semver_probe(&tool, timeout, &[], &clock);
        assert!(matches!(outcome, ProbeOutcome::TimedOut), "{outcome:?}");

        poll_until("the probe's process tree to be terminated", || {
            let running = tree.borrow().iter().any(|identity| {
                inspector
                    .is_running(*identity)
                    .expect("inspect the probe's process tree")
            });
            (!running).then_some(())
        });
    }

    /// Waits for the fixture's descendant, records the probe child and every
    /// process below it, then asserts the probe isolated them in a group of
    /// their own.
    ///
    /// The tree is recorded before the assertions so a failed assertion still
    /// leaves it to the caller's [`TreeGuard`].
    fn observe_probe_tree(
        inspector: HostInspector,
        pid_file: &Path,
        own_group: Pid,
        tree: &RefCell<Vec<ProcessIdentity>>,
    ) {
        let descendant = poll_until("the descendant to record its pid", || {
            std::fs::read_to_string(pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<Pid>().ok())
        });
        let fact = inspector
            .process(descendant)
            .expect("inspect the descendant")
            .expect("the descendant is live while the probe waits");
        let leader = fact.ppid;
        let mut identities = vec![inspector
            .identity(leader)
            .expect("inspect the probe child")
            .expect("the probe child is live")];
        identities.extend(
            inspector
                .descendants(leader)
                .expect("inspect the probe child's descendants")
                .iter()
                .map(ProcessFact::identity),
        );
        tree.replace(identities);
        assert_probe_isolation(fact.pgid, leader, own_group);
    }

    /// Asserts the descendant runs in a group led by the probe child that is not
    /// the test's own, so terminating the group cannot reach the test run.
    fn assert_probe_isolation(group: Pid, leader: Pid, own_group: Pid) {
        assert_ne!(
            group, own_group,
            "the probe must not leave its child in the caller's process group"
        );
        assert_eq!(
            group, leader,
            "the probe must run its child as the leader of a new process group"
        );
    }

    fn process_group_of(inspector: HostInspector, pid: Pid) -> Pid {
        inspector
            .process(pid)
            .expect("inspect process")
            .expect("process is live")
            .pgid
    }

    /// Kills the recorded probe tree on drop, so a failed assertion or wait does
    /// not leak the fixture's long-running sleepers.
    ///
    /// Each process is signalled only while its exact identity (pid and start
    /// identity) is still running, so a recycled pid is never signalled; the
    /// check-then-kill gap is the only residual race. Signalling by pid never
    /// reaches the test's own process group.
    struct TreeGuard<'tree> {
        inspector: HostInspector,
        tree: &'tree RefCell<Vec<ProcessIdentity>>,
    }

    impl Drop for TreeGuard<'_> {
        fn drop(&mut self) {
            for identity in self.tree.borrow().iter() {
                if !matches!(self.inspector.is_running(*identity), Ok(true)) {
                    continue;
                }
                let Ok(pid) = i32::try_from(identity.pid) else {
                    continue;
                };
                // SAFETY: the pid was observed as a member of the fixture's tree
                // and its start identity was just re-verified.
                #[expect(unsafe_code, reason = "cleanup of leaked test processes")]
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    #[test]
    fn version_probe_output_is_bounded() {
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        write_test_executable(&tool, "#!/bin/sh\nhead -c 1048576 /dev/zero\nexit 0\n");

        // The deadline is far beyond any plausible scheduling delay, and the
        // script exits successfully, so a `Failed` outcome can only come from
        // the output limit ending the probe, never from its own timeout or exit
        // status.
        let outcome = run_semver_probe(&tool, HANG_GUARD, &[], &Instant::now);

        assert!(matches!(outcome, ProbeOutcome::Failed), "{outcome:?}");
    }

    #[test]
    fn version_probe_output_at_the_limit_is_kept() {
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        write_test_executable(
            &tool,
            &format!("#!/bin/sh\nhead -c {VERSION_OUTPUT_LIMIT} /dev/zero | tr '\\0' '1'\n"),
        );

        let outcome = run_semver_probe(&tool, HANG_GUARD, &[], &Instant::now);

        assert!(
            matches!(&outcome, ProbeOutcome::Output(output) if output.len() == VERSION_OUTPUT_LIMIT),
            "{outcome:?}"
        );
    }

    #[test]
    fn hermes_profile_executable_override_must_be_executable() {
        let dir = temp_agents_dir();
        let non_executable = dir.join("hermes-wrapper");
        std::fs::write(&non_executable, "#!/bin/sh\n").expect("write wrapper");
        std::fs::write(
            dir.join("hermes-work.toml"),
            format!(
                "base = \"hermes\"\n{}program = \"{}\"\nargs = [\"chat\"]\n",
                official_profile_pin("hermes"),
                non_executable.display()
            ),
        )
        .expect("write profile");

        let caps = host_capabilities_uncached(
            "0.0.0",
            &ProfileRegistry::with_runtimes(Some(dir.clone()), official_host()),
            &process_base(),
        );
        let runtime = caps
            .runtimes
            .iter()
            .find(|runtime| runtime.agent == "hermes-work")
            .expect("Hermes profile runtime");
        assert!(!runtime.available);
        assert_eq!(runtime.agent_base, Some(RuntimeRef::hermes()));
        assert_eq!(runtime.supported, None);
    }

    fn write_test_executable(path: &Path, body: &str) {
        std::fs::write(path, body).expect("write executable");
        let mut permissions = std::fs::metadata(path).expect("metadata").permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions).expect("set executable mode");
    }

    #[test]
    fn semver_probe_reports_and_validates_the_declared_range() {
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        let binary = tool.display().to_string();
        let definition = probed_definition(SEMVER_PROBE);

        write_test_executable(&tool, "#!/bin/sh\necho 1.0.2\n");
        let supported = probe_versioned_runtime(
            "tool",
            RuntimeRef::from_wire("tool"),
            &binary,
            &definition,
            &probe_env(&process_base(), process_path().as_deref()),
        );
        assert!(supported.available);
        assert_eq!(supported.version.as_deref(), Some("1.0.2"));
        assert_eq!(supported.supported, Some(true));
        // timing-allowed: #499 pre-existing carrier call site (daaf6049a); the probe budget only bounds a hung fake agent
        let validated = validate_definition_launch(
            &definition,
            Spawn::Program(&binary),
            &probe_env(&process_base(), process_path().as_deref()),
        )
        .expect("a release inside the range launches")
        .expect("the probed executable is pinned");
        assert_eq!(validated.as_path(), tool.canonicalize().expect("canonical"));

        for (output, version) in [
            ("0.99.0", Some("0.99.0")),
            ("2.0.0", Some("2.0.0")),
            ("pi 1.0.2", None),
            ("1.0.2-beta", None),
            ("", None),
        ] {
            write_test_executable(&tool, &format!("#!/bin/sh\necho '{output}'\n"));
            let runtime = probe_versioned_runtime(
                "tool",
                RuntimeRef::from_wire("tool"),
                &binary,
                &definition,
                &probe_env(&process_base(), process_path().as_deref()),
            );
            assert!(runtime.available, "{output:?}");
            assert_eq!(runtime.version.as_deref(), version, "{output:?}");
            assert_eq!(runtime.supported, Some(false), "{output:?}");
            assert!(!runtime.version_untested, "{output:?}");
            // timing-allowed: #499 pre-existing carrier call site (daaf6049a); the probe budget only bounds a hung fake agent
            let error = validate_definition_launch(
                &definition,
                Spawn::Program(&binary),
                &probe_env(&process_base(), process_path().as_deref()),
            )
            .expect_err("a release outside the range is refused");
            assert_eq!(error.code, "agent_runtime_unsupported");
            match version {
                Some(version) => assert!(
                    error
                        .msg
                        .contains(&format!("reports version {version}, outside")),
                    "{error:?}"
                ),
                None => assert!(!error.msg.contains(output) || output.is_empty()),
            }
        }

        write_test_executable(&tool, "#!/bin/sh\necho 1.0.2\nexit 3\n");
        let failing = probe_versioned_runtime(
            "tool",
            RuntimeRef::from_wire("tool"),
            &binary,
            &definition,
            &probe_env(&process_base(), process_path().as_deref()),
        );
        assert_eq!(
            failing.supported,
            Some(false),
            "a failing probe is unsupported"
        );

        let missing = probe_versioned_runtime(
            "tool",
            RuntimeRef::from_wire("tool"),
            &dir.join("missing").display().to_string(),
            &definition,
            &probe_env(&process_base(), process_path().as_deref()),
        );
        assert!(!missing.available);
        assert_eq!(missing.supported, None);
    }

    #[test]
    fn a_boundary_release_in_the_minimums_major_launches_untested() {
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        let binary = tool.display().to_string();
        let definition = probed_definition(SEMVER_PROBE);

        // A release at `below` in the same major as `min` launches untested
        // (#2917): `supported` stays false, `version_untested` marks it.
        write_test_executable(&tool, "#!/bin/sh\necho 1.1.0\n");
        let untested = probe_versioned_runtime(
            "tool",
            RuntimeRef::from_wire("tool"),
            &binary,
            &definition,
            &probe_env(&process_base(), process_path().as_deref()),
        );
        assert_eq!(untested.version.as_deref(), Some("1.1.0"));
        assert_eq!(untested.supported, Some(false));
        assert!(untested.version_untested, "1.1.0 launches untested");
        // timing-allowed: #499 pre-existing carrier call site (daaf6049a); the probe budget only bounds a hung fake agent
        let validated = validate_definition_launch(
            &definition,
            Spawn::Program(&binary),
            &probe_env(&process_base(), process_path().as_deref()),
        )
        .expect("a forward-compatible release launches")
        .expect("the probed executable is pinned");
        assert_eq!(validated.as_path(), tool.canonicalize().expect("canonical"));
        assert!(
            validated.untested_range().is_some(),
            "the untested launch records its range"
        );
    }

    /// Two interpreter directories whose `interp` shim prints a release inside
    /// (`in_range`) and outside (`out_of_range`) the probe range, and a script
    /// that runs whichever `interp` the `PATH` it is started under finds.
    struct InterpreterFixture {
        _root: crate::test_support::ScopedDir,
        tool: PathBuf,
        in_range: PathBuf,
        out_of_range: PathBuf,
    }

    fn interpreter_fixture() -> InterpreterFixture {
        let root = temp_agents_dir();
        let in_range = root.join("in-range");
        let out_of_range = root.join("out-of-range");
        for (dir, version) in [(&in_range, "1.0.2"), (&out_of_range, "2.0.0")] {
            std::fs::create_dir(dir).expect("interpreter dir");
            write_test_executable(&dir.join("interp"), &format!("#!/bin/sh\necho {version}\n"));
        }
        let tool = root.join("tool");
        write_test_executable(&tool, "#!/usr/bin/env interp\n");
        InterpreterFixture {
            tool,
            in_range,
            out_of_range,
            _root: root,
        }
    }

    fn version_under(
        fixture: &InterpreterFixture,
        definition: &RuntimeDefinition,
        launch_path: &Path,
    ) -> Option<String> {
        probe_versioned_runtime(
            "tool",
            RuntimeRef::from_wire("tool"),
            &fixture.tool.display().to_string(),
            definition,
            &probe_env(&process_base(), Some(launch_path.as_os_str())),
        )
        .version
    }

    #[test]
    fn semver_probe_resolves_the_interpreter_on_the_launch_path() {
        let fixture = interpreter_fixture();
        let definition = probed_definition(SEMVER_PROBE);

        assert_eq!(
            version_under(&fixture, &definition, &fixture.in_range).as_deref(),
            Some("1.0.2")
        );
        assert_eq!(
            version_under(&fixture, &definition, &fixture.out_of_range).as_deref(),
            Some("2.0.0")
        );
        let binary = fixture.tool.display().to_string();
        assert!(
            // timing-allowed: #499 pre-existing carrier call site (daaf6049a); the probe budget only bounds a hung fake agent
            validate_definition_launch(
                &definition,
                Spawn::Program(&binary),
                &probe_env(&process_base(), Some(fixture.in_range.as_os_str()))
            )
            .is_ok(),
            "an interpreter inside the range launches"
        );
        // timing-allowed: #499 pre-existing carrier call site (daaf6049a); the probe budget only bounds a hung fake agent
        let error = validate_definition_launch(
            &definition,
            Spawn::Program(&binary),
            &probe_env(&process_base(), Some(fixture.out_of_range.as_os_str())),
        )
        .expect_err("an interpreter outside the range is refused");
        assert_eq!(error.code, "agent_runtime_unsupported");
    }

    #[test]
    fn a_profile_path_override_decides_the_interpreter_the_inventory_probes() {
        let fixture = interpreter_fixture();
        let definition = probed_definition(SEMVER_PROBE);
        let binary = fixture.tool.display().to_string();
        let daemon_base = |dir: &Path| {
            BaseEnv::new(std::collections::BTreeMap::from([(
                "PATH".to_owned(),
                dir.display().to_string(),
            )]))
            .expect("base environment")
        };
        let profile_path = |dir: &Path| vec![("PATH".to_owned(), dir.display().to_string())];
        let supported = |base: &BaseEnv, profile_env: &[(String, String)]| {
            probed_entry(probe_definition(
                "tool",
                RuntimeRef::from_wire("tool"),
                &definition,
                &binary,
                &ProbeEnvironment::for_launch(
                    base,
                    profile_env,
                    crate::agent::process_search_path().as_deref(),
                ),
                &mut dispatch::LookupMemo::default(),
            ))
            .supported
        };

        // The profile PATH wins over the daemon's, in both directions.
        assert_eq!(
            supported(
                &daemon_base(&fixture.out_of_range),
                &profile_path(&fixture.in_range)
            ),
            Some(true)
        );
        assert_eq!(
            supported(
                &daemon_base(&fixture.in_range),
                &profile_path(&fixture.out_of_range)
            ),
            Some(false)
        );
        // Without an override the base environment's PATH decides.
        assert_eq!(supported(&daemon_base(&fixture.in_range), &[]), Some(true));
        assert_eq!(
            supported(&daemon_base(&fixture.out_of_range), &[]),
            Some(false)
        );
        // A launch without any PATH has no interpreter to find.
        assert_eq!(supported(&BaseEnv::default(), &[]), Some(false));
    }

    #[test]
    fn semver_probe_passes_the_declared_arguments_and_only_the_search_path() {
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        let marker = dir.join("isolation.txt");
        write_test_executable(
            &tool,
            &format!(
                "#!/bin/sh\n\
                 [ \"$#\" = 2 ] || exit 20\n\
                 [ \"$1\" = -V ] || exit 21\n\
                 [ \"$2\" = --plain ] || exit 22\n\
                 [ \"${{POHUNEK_PROBE_SENTINEL+x}}\" != x ] || exit 23\n\
                 [ \"${{PI_CODING_AGENT_DIR+x}}\" != x ] || exit 24\n\
                 [ \"${{HERMES_HOME+x}}\" != x ] || exit 25\n\
                 [ \"${{PYTHONNOUSERSITE+x}}\" != x ] || exit 26\n\
                 [ \"$PATH\" = '{path}' ] || exit 27\n\
                 [ \"${{HOME##*/}}\" = home ] || exit 28\n\
                 [ \"${{XDG_CONFIG_HOME##*/}}\" = xdg-config ] || exit 29\n\
                 [ \"${{TMPDIR##*/}}\" = tmp ] || exit 30\n\
                 [ -d \"$HOME\" ] || exit 31\n\
                 printf 'isolated' > {marker}\n\
                 echo 1.0.2\n",
                marker = marker.display(),
                path = std::env::var("PATH").expect("the test process has a PATH"),
            ),
        );
        let definition = probed_definition(
            r#"{ parser = "semver-v1", args = ["-V", "--plain"], min = "1.0.0", below = "1.1.0" }"#,
        );
        let policy = definition.version_probe_policy().expect("policy");
        let seeded_env = [
            ("POHUNEK_PROBE_SENTINEL", "ambient"),
            ("PI_CODING_AGENT_DIR", "ambient"),
            ("HOME", "ambient-home-sentinel"),
        ];
        let outcome = spawn_and_collect_probe(
            &tool,
            policy,
            process_path().as_deref(),
            &[],
            HANG_GUARD,
            &seeded_env,
            &Instant::now,
        );
        assert!(
            matches!(&outcome, ProbeOutcome::Output(output) if output.trim() == "1.0.2"),
            "{outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&marker).expect("marker"),
            "isolated"
        );
    }

    #[test]
    fn line_probe_reports_each_official_banner_inside_the_declared_range() {
        let dir = temp_agents_dir();
        let tool = dir.join("tool");
        let binary = tool.display().to_string();
        for (line, banner, version) in [
            ("codex-cli {version}", "codex-cli 0.160.0", "0.160.0"),
            (
                "{version} (Claude Code)",
                "2.1.289 (Claude Code)",
                "2.1.289",
            ),
            (
                "Hermes Agent v{version} {annotation}",
                "Hermes Agent v0.20.0 (2026.8.3)\nProject: /x",
                "0.20.0",
            ),
        ] {
            let definition = probed_definition(&format!(
                r#"{{ parser = "semver-line-v1", args = ["--version"], min = "0.1.0", below = "3.0.0", line = "{line}" }}"#
            ));
            write_test_executable(&tool, &format!("#!/bin/sh\nprintf '%s\\n' '{banner}'\n"));
            let runtime = probe_versioned_runtime(
                "tool",
                RuntimeRef::from_wire("tool"),
                &binary,
                &definition,
                &probe_env(&process_base(), process_path().as_deref()),
            );
            assert_eq!(runtime.version.as_deref(), Some(version), "{line}");
            assert_eq!(runtime.supported, Some(true), "{line}");
            assert!(
                // timing-allowed: #499 pre-existing carrier call site (daaf6049a); the probe budget only bounds a hung fake agent
                validate_definition_launch(
                    &definition,
                    Spawn::Program(&binary),
                    &probe_env(&process_base(), process_path().as_deref())
                )
                .is_ok(),
                "{line}"
            );

            let below = probed_definition(&format!(
                r#"{{ parser = "semver-line-v1", args = ["--version"], min = "0.1.0", below = "0.2.0", line = "{line}" }}"#
            ));
            let out_of_range = probe_versioned_runtime(
                "tool",
                RuntimeRef::from_wire("tool"),
                &binary,
                &below,
                &probe_env(&process_base(), process_path().as_deref()),
            );
            assert_eq!(out_of_range.version.as_deref(), Some(version), "{line}");
            assert_eq!(out_of_range.supported, Some(false), "{line}");
        }

        let definition = probed_definition(
            r#"{ parser = "semver-line-v1", args = ["--version"], min = "0.1.0", below = "3.0.0", line = "codex-cli {version}" }"#,
        );
        for banner in ["2.1.289 (Claude Code)", "codex-cli 0.160.0-rc.1", ""] {
            write_test_executable(&tool, &format!("#!/bin/sh\necho '{banner}'\n"));
            let runtime = probe_versioned_runtime(
                "tool",
                RuntimeRef::from_wire("tool"),
                &binary,
                &definition,
                &probe_env(&process_base(), process_path().as_deref()),
            );
            assert_eq!(runtime.version, None, "{banner:?}");
            assert_eq!(runtime.supported, Some(false), "{banner:?}");
            // timing-allowed: #499 pre-existing carrier call site (daaf6049a); the probe budget only bounds a hung fake agent
            let error = validate_definition_launch(
                &definition,
                Spawn::Program(&binary),
                &probe_env(&process_base(), process_path().as_deref()),
            )
            .expect_err("an unreadable banner is refused");
            assert_eq!(error.code, "agent_runtime_unsupported");
        }
    }

    #[test]
    fn line_probe_descriptors_are_validated_with_the_package() {
        let document = |probe: &str| {
            format!(
                "schema = 1\nid = \"acme.runtime.tool\"\nversion = \"1.0.0\"\nruntime_api = 1\n\n\
                 [runtime]\nid = \"tool\"\nname = \"Tool\"\nprogram = \"tool\"\nargs = []\n\
                 detect_manifest = \"any\"\nversion_probe = {probe}\n\n\
                 [input]\nbracketed_paste = false\nsubmit_delay_ms = 0\ntext_policy = \"unrestricted\"\n\n\
                 [resume]\nsupported = false\n\n[fork]\nsupported = false\n\n\
                 [native_reference]\nstrategy = \"none\"\n"
            )
        };
        let parse = |probe: &str| {
            RuntimeDefinition::from_toml(
                &document(probe),
                |package| DefinitionOrigin::Package {
                    package,
                    digest: protocol::PackageDigest::parse(&format!("sha256:{}", "3".repeat(64)))
                        .expect("digest"),
                },
                |_| Ok(Arc::new(crate::detect::generic_shell_manifest().clone())),
            )
        };
        let common = r#"args = ["--version"], min = "1.0.0", below = "2.0.0""#;
        parse(&format!(
            r#"{{ parser = "semver-line-v1", {common}, line = "codex-cli {{version}}" }}"#
        ))
        .expect("a valid template parses");

        let rejected = [
            // The parser needs its template; the bare parser takes none.
            format!(r#"{{ parser = "semver-line-v1", {common} }}"#),
            format!(r#"{{ parser = "semver-v1", {common}, line = "codex-cli {{version}}" }}"#),
            format!(r#"{{ parser = "not-compiled", {common}, line = "codex-cli {{version}}" }}"#),
            r#"{ parser = "semver-line-v1", line = "codex-cli {version}" }"#.to_owned(),
            // Over-broad or unparsable templates.
            format!(r#"{{ parser = "semver-line-v1", {common}, line = "{{version}}" }}"#),
            format!(r#"{{ parser = "semver-line-v1", {common}, line = "" }}"#),
            format!(r#"{{ parser = "semver-line-v1", {common}, line = "codex-cli" }}"#),
            format!(r#"{{ parser = "semver-line-v1", {common}, line = "a {{version}} {{x}}" }}"#),
            format!(
                r#"{{ parser = "semver-line-v1", {common}, line = "a {{version}} {{annotation}} b" }}"#
            ),
            // Unknown keys stay refused.
            format!(
                r#"{{ parser = "semver-line-v1", {common}, line = "a {{version}}", regex = "x" }}"#
            ),
        ];
        for invalid in &rejected {
            assert!(
                matches!(
                    parse(invalid),
                    Err(crate::agent::host::DefinitionError::Field { .. }
                        | crate::agent::host::DefinitionError::Malformed { .. })
                ),
                "{invalid}"
            );
        }
        let field = |probe: &str| match parse(probe) {
            Err(crate::agent::host::DefinitionError::Field { field, .. }) => field,
            other => panic!("expected a field error for {probe}, got {other:?}"),
        };
        assert_eq!(
            field(&format!(
                r#"{{ parser = "semver-line-v1", {common}, line = "{{version}}" }}"#
            )),
            "runtime.version_probe.line"
        );
        assert_eq!(
            field(&format!(r#"{{ parser = "semver-line-v1", {common} }}"#)),
            "runtime.version_probe.line"
        );
        assert_eq!(
            field(&format!(
                r#"{{ parser = "semver-v1", {common}, line = "a {{version}}" }}"#
            )),
            "runtime.version_probe.line"
        );
    }

    #[test]
    fn semver_parser_without_its_policy_or_with_foreign_fields_is_not_a_definition() {
        let document = |probe: &str| {
            format!(
                "schema = 1\nid = \"acme.runtime.tool\"\nversion = \"1.0.0\"\nruntime_api = 1\n\n\
                 [runtime]\nid = \"tool\"\nname = \"Tool\"\nprogram = \"tool\"\nargs = []\n\
                 detect_manifest = \"any\"\nversion_probe = {probe}\n\n\
                 [input]\nbracketed_paste = false\nsubmit_delay_ms = 0\ntext_policy = \"unrestricted\"\n\n\
                 [resume]\nsupported = false\n\n[fork]\nsupported = false\n\n\
                 [native_reference]\nstrategy = \"none\"\n"
            )
        };
        let parse = |probe: &str| {
            RuntimeDefinition::from_toml(
                &document(probe),
                |package| DefinitionOrigin::Package {
                    package,
                    digest: protocol::PackageDigest::parse(&format!("sha256:{}", "3".repeat(64)))
                        .expect("digest"),
                },
                |_| Ok(Arc::new(crate::detect::generic_shell_manifest().clone())),
            )
        };
        for invalid in [
            r#"{ parser = "semver-v1" }"#,
            r#"{ parser = "semver-v1", args = ["--version"], below = "1.1.0" }"#,
            r#"{ parser = "not-compiled", args = ["--version"], min = "1.0.0", below = "1.1.0" }"#,
            r#"{ parser = "semver-v1", args = ["--version"], min = "1.1.0", below = "1.0.0" }"#,
        ] {
            assert!(
                matches!(
                    parse(invalid),
                    Err(crate::agent::host::DefinitionError::Field { .. })
                ),
                "{invalid}"
            );
        }
        parse(SEMVER_PROBE).expect("the data-driven probe parses");
        parse(r#"{ parser = "not-compiled" }"#)
            .expect("a parser id the daemon does not compile in parses; a launch refuses it");
    }
}

#[cfg(test)]
mod config_home_tests;
