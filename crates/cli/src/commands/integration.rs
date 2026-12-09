//! `pohunek integration` lifecycle commands.
//!
//! Codex and Claude hook install, uninstall, status, and doctor are daemon RPCs
//! (install and uninstall always target the local daemon; status and doctor
//! follow `--host`). Hermes is an owner-local plugin lifecycle and deliberately
//! never contacts the daemon.

// Rust guideline compliant 2026-10-12

use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use protocol::{
    method, AgentSkillChange, AgentSkillRemoval, AgentSkillReport, AgentSkillState,
    AgentSkillStatus, ErrorClass, IntegrationDoctorParams, IntegrationDoctorResult,
    IntegrationFindingSeverity, IntegrationHome, IntegrationHomeFailure, IntegrationInstallParams,
    IntegrationInstallResult, IntegrationInstallState, IntegrationSelector,
    IntegrationStatusParams, IntegrationStatusResult, IntegrationUninstallParams,
    IntegrationUninstallResult, IntegrationUninstallState, ProtocolError, RuntimeId, RuntimeRef,
};
use serde::Serialize;

use crate::client::Client;
use crate::error::CliError;
use crate::hermes_integration::assets;
use crate::hermes_integration::doctor;
use crate::hermes_integration::error::Error as HermesError;
use crate::hermes_integration::lifecycle::{
    self, InstallRequest, LifecycleState, Provenance, UninstallRequest,
};
use crate::hermes_integration::policy::{
    self, AccessMode, Policy, PolicyInput, WildcardConfirmation, DEFAULT_REQUEST_TIMEOUT_MS,
    MAX_CONCURRENCY, MAX_OUTPUT_BYTES, MAX_SCREEN_BYTES, MAX_TIMEOUT_MS,
};
use crate::hermes_integration::runner::HermesRunner;
use crate::hermes_integration::target::{ProfileName, TargetContext, TargetSelection};
use crate::paths::Paths;
use crate::service::report::IntegrationReinstall;
use crate::target::LOCAL_HOST;
use pohunek_service_config::runtimes::IntegrationAction;

/// The maximum number of absolute PATH entries examined for the Hermes binary.
///
/// This bounds attacker-controlled environment parsing while preserving normal
/// shell layouts; relative PATH entries are never considered.
const MAX_ABSOLUTE_PATH_ENTRIES: usize = 64;
/// The executable basename accepted from an absolute PATH entry.
const HERMES_EXECUTABLE_NAME: &str = "hermes";
/// The only home environment input used to derive the default Hermes root.
const HOME_ENVIRONMENT_VARIABLE: &str = "HOME";
/// The directory of named Hermes profiles below the default Hermes root.
const HERMES_PROFILES_DIR: &str = "profiles";
/// Planned status of a marked Hermes home whose plugin the apply updates.
pub(crate) const HERMES_UPDATE: &str = "update";
/// Planned status of a marked Hermes home that is already current, which the
/// apply leaves as it is.
pub(crate) const HERMES_CURRENT: &str = "current";

/// Agent selector accepted by `integration --agent`.
///
/// `hermes` keeps its local CLI-run lifecycle; any other value, `codex` and
/// `claude` included, is a runtime id the daemon resolves to the integration
/// handler its definition names, so a runtime id that no installed runtime
/// backs is refused by the daemon with its typed error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HookAgentArg {
    /// Install or manage the Hermes operator plugin locally.
    Hermes,
    /// A runtime the daemon resolves through its definition's handler.
    Runtime(RuntimeId),
}

/// Agent names the selector handles in the CLI itself (the local Hermes
/// operator lifecycle), offered to help and completion.
const BUILTIN_AGENT_NAMES: [&str; 1] = ["hermes"];

impl std::str::FromStr for HookAgentArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "hermes" => Ok(Self::Hermes),
            other => RuntimeId::parse(other)
                .map(Self::Runtime)
                .map_err(|error| format!("`{other}` is not a runtime id ({error})")),
        }
    }
}

/// Clap parser of [`HookAgentArg`] that offers [`BUILTIN_AGENT_NAMES`] as
/// possible values without restricting the argument to them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HookAgentParser;

impl clap::builder::TypedValueParser for HookAgentParser {
    type Value = HookAgentArg;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        _arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let text = value.to_str().ok_or_else(|| {
            cmd.clone().error(
                clap::error::ErrorKind::InvalidUtf8,
                "the agent is not UTF-8",
            )
        })?;
        text.parse().map_err(|message: String| {
            cmd.clone()
                .error(clap::error::ErrorKind::ValueValidation, message)
        })
    }

    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        Some(Box::new(
            BUILTIN_AGENT_NAMES
                .into_iter()
                .map(clap::builder::PossibleValue::new),
        ))
    }
}

/// The parser of `--agent` values.
pub(crate) fn hook_agent_parser() -> HookAgentParser {
    HookAgentParser
}

impl From<HookAgentArg> for RuntimeRef {
    fn from(value: HookAgentArg) -> Self {
        match value {
            HookAgentArg::Hermes => RuntimeRef::hermes(),
            HookAgentArg::Runtime(id) => RuntimeRef::from_wire(id.as_str()),
        }
    }
}

/// Explicit access mode parsed from the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum AccessModeArg {
    /// Permit observation-only tools.
    #[value(name = "read_only")]
    ReadOnly,
    /// Permit observation and constrained session management.
    Manage,
    /// Permit every registered tool.
    Full,
}

impl From<AccessModeArg> for AccessMode {
    fn from(value: AccessModeArg) -> Self {
        match value {
            AccessModeArg::ReadOnly => AccessMode::ReadOnly,
            AccessModeArg::Manage => AccessMode::Manage,
            AccessModeArg::Full => AccessMode::Full,
        }
    }
}

/// One explicitly supplied Hermes target and executable selection.
#[derive(Debug, Clone)]
pub(crate) struct HermesOptions {
    /// Named Hermes profile, if selected.
    pub(crate) profile: Option<String>,
    /// Absolute custom Hermes home, if selected.
    pub(crate) home: Option<PathBuf>,
    /// Explicit fixed Hermes executable, if selected.
    pub(crate) hermes_bin: Option<PathBuf>,
    /// Explicit fixed Pohunek executable, if selected.
    pub(crate) pohunek_bin: Option<PathBuf>,
    /// Optional replacement access mode for install or update.
    pub(crate) access_mode: Option<AccessModeArg>,
    /// Optional replacement host allowlist for install or update.
    pub(crate) allowed_hosts: Vec<String>,
    /// Optional per-tool timeout for install or update.
    pub(crate) tool_timeout_ms: Option<u32>,
    /// Optional session-creation response timeout for install or update.
    pub(crate) request_timeout_ms: Option<u32>,
    /// Optional maximum tool-output size for install or update.
    pub(crate) max_output_bytes: Option<u32>,
    /// Optional maximum terminal-screen size for install or update.
    pub(crate) max_screen_bytes: Option<u32>,
    /// Optional maximum concurrent tool count for install or update.
    pub(crate) max_concurrency: Option<u8>,
    /// Explicit acknowledgement for a newly supplied wildcard host.
    pub(crate) confirm_wildcard: bool,
    /// Explicit acknowledgement for modifying or removing changed managed files.
    pub(crate) confirm_modified: bool,
}

impl HermesOptions {
    /// Whether this invocation supplied any Hermes-only setting.
    #[must_use]
    pub(crate) fn is_explicit(&self) -> bool {
        self.profile.is_some()
            || self.home.is_some()
            || self.hermes_bin.is_some()
            || self.pohunek_bin.is_some()
            || self.access_mode.is_some()
            || !self.allowed_hosts.is_empty()
            || self.tool_timeout_ms.is_some()
            || self.request_timeout_ms.is_some()
            || self.max_output_bytes.is_some()
            || self.max_screen_bytes.is_some()
            || self.max_concurrency.is_some()
            || self.confirm_wildcard
            || self.confirm_modified
    }

    fn validate_for_action(&self, action: HermesAction) -> Result<(), CliError> {
        if self.profile.is_some() == self.home.is_some() {
            return Err(hermes_usage(
                "select exactly one of `--hermes-profile` or `--hermes-home`",
            ));
        }
        let unsupported = match action {
            HermesAction::Install | HermesAction::Update => false,
            HermesAction::Status | HermesAction::Doctor => {
                self.pohunek_bin.is_some()
                    || self.access_mode.is_some()
                    || !self.allowed_hosts.is_empty()
                    || self.tool_timeout_ms.is_some()
                    || self.request_timeout_ms.is_some()
                    || self.max_output_bytes.is_some()
                    || self.max_screen_bytes.is_some()
                    || self.max_concurrency.is_some()
                    || self.confirm_wildcard
                    || self.confirm_modified
            }
            HermesAction::Uninstall => {
                self.pohunek_bin.is_some()
                    || self.access_mode.is_some()
                    || !self.allowed_hosts.is_empty()
                    || self.tool_timeout_ms.is_some()
                    || self.request_timeout_ms.is_some()
                    || self.max_output_bytes.is_some()
                    || self.max_screen_bytes.is_some()
                    || self.max_concurrency.is_some()
                    || self.confirm_wildcard
            }
        };
        if unsupported {
            return Err(hermes_usage(
                "the supplied option is not valid for this Hermes action",
            ));
        }
        if action == HermesAction::Install
            && (self.access_mode.is_none() || self.allowed_hosts.is_empty())
        {
            return Err(hermes_usage(
                "Hermes install requires `--access-mode` and at least one `--allow-host`",
            ));
        }
        Ok(())
    }
}

/// A Hermes lifecycle operation dispatched entirely in the CLI process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HermesAction {
    /// Install the managed plugin and its explicit policy.
    Install,
    /// Inspect the managed plugin lifecycle state.
    Status,
    /// Run the deterministic diagnostic inventory.
    Doctor,
    /// Atomically replace the managed plugin policy and assets.
    Update,
    /// Remove only marker-owned managed files.
    Uninstall,
}

impl HermesAction {
    fn label(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Status => "status",
            Self::Doctor => "doctor",
            Self::Update => "update",
            Self::Uninstall => "uninstall",
        }
    }
}

/// Which config home of a Codex or Claude runtime a command acts on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HomeSelectionArgs {
    /// Host profile whose config home is selected.
    pub(crate) profile: Option<String>,
    /// Every distinct config home of the selected runtime.
    pub(crate) all_profiles: bool,
}

impl HomeSelectionArgs {
    /// Whether the invocation names a home other than the runtime's own.
    #[must_use]
    pub(crate) fn is_selected(&self) -> bool {
        self.profile.is_some() || self.all_profiles
    }

    /// Refuses a home selection for the Hermes plugin, which lives in a Hermes
    /// home chosen with `--hermes-profile` or `--hermes-home`.
    ///
    /// # Errors
    ///
    /// A typed configuration error when a selector is present.
    pub(crate) fn refuse_for_hermes(&self) -> Result<(), CliError> {
        if self.is_selected() {
            return Err(CliError::Protocol(ProtocolError::new(
                ErrorClass::Configuration,
                "integration_profile_not_for_hermes",
                "`--profile` and `--all-profiles` select Codex or Claude config homes, not a Hermes home"
                    .to_owned(),
                Some("use `--hermes-profile` or `--hermes-home` for Hermes".to_owned()),
            )));
        }
        Ok(())
    }
}

/// `integration_home_selectors_unsupported`: the daemon predates `--profile` and
/// `--all-profiles`, so it would act on the runtime's own home.
fn selectors_unsupported() -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        "integration_home_selectors_unsupported",
        "the daemon does not support `--profile` and `--all-profiles`; it would act on the default config home instead"
            .to_owned(),
        Some("update and restart the pohunek daemon to the release of this CLI".to_owned()),
    ))
}

/// The unsupported-selector error for a daemon that rejected the selectors as
/// unknown fields; any other error is unchanged.
fn unsupported_if_rejected(error: CliError, home: &HomeSelectionArgs) -> CliError {
    match error {
        CliError::Protocol(inner) if home.is_selected() && inner.code == "bad_request" => {
            selectors_unsupported()
        }
        other => other,
    }
}

/// Proves, with a read-only request on `client`, that the daemon honors the
/// home selectors before a mutation that carries them is sent.
///
/// A daemon that predates the selectors ignores them on install and returns no
/// `home_selectors` marker (or rejects them as unknown fields), and a request
/// it ignored the selectors of would change the wrong home. Nothing is sent
/// when no selector is set.
async fn require_selector_support(
    client: &mut Client,
    agent: Option<RuntimeRef>,
    home: &HomeSelectionArgs,
) -> Result<(), CliError> {
    if !home.is_selected() {
        return Ok(());
    }
    let probe = IntegrationStatusParams {
        agent,
        profile: home.profile.clone(),
        all_profiles: home.all_profiles,
    };
    match client.call::<method::IntegrationStatus>(probe).await {
        Ok(result) if result.home_selectors => Ok(()),
        Ok(_) => Err(selectors_unsupported()),
        Err(CliError::Protocol(error)) if error.code == "bad_request" => {
            Err(selectors_unsupported())
        }
        Err(error) => Err(error),
    }
}

/// The error for `--skill` against a daemon that predates the agent skill
/// install: nothing is sent, because the daemon would reject the parameter.
fn skill_daemon_unsupported() -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        "integration_agent_skill_daemon_unsupported",
        "the local daemon is too old for `--skill`".to_owned(),
        Some("run `pohunek service upgrade`, then repeat the command".to_owned()),
    ))
}

/// The error for `--skill` together with `--agent hermes`: the Hermes plugin
/// has its own CLI-owned lifecycle and no agent skill location.
pub(crate) fn skill_unsupported_for_hermes() -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        "integration_agent_skill_unsupported",
        "Hermes declares no agent skill location, so `--skill` does not apply to it".to_owned(),
        Some("remove `--skill`, or name `--agent claude` or `--agent codex`".to_owned()),
    ))
}

/// Proves that the daemon implements the agent skill install before a request
/// that carries it is sent.
async fn require_skill_support(client: &mut Client) -> Result<(), CliError> {
    let capabilities = client
        .host_inspect_with(protocol::HostInspectParams {
            skip_runtime_probes: Some(true),
        })
        .await?;
    if capabilities.integration_agent_skill_supported {
        Ok(())
    } else {
        Err(skill_daemon_unsupported())
    }
}

/// How a result names the config home it describes.
fn home_label(home: &IntegrationHome) -> String {
    let mut parts = Vec::new();
    if home.bare {
        parts.push("default".to_owned());
    }
    parts.extend(
        home.profiles
            .iter()
            .map(|profile| format!("profile {profile}")),
    );
    parts.join(", ")
}

/// Run the original daemon-backed Codex or Claude hook installation.
///
/// Returns whether every selected home was installed.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, rejects the request, or
/// returns an unexpected payload.
pub(crate) async fn run_install(
    paths: &Paths,
    agent: Option<HookAgentArg>,
    home: &HomeSelectionArgs,
    skill: bool,
    json: bool,
) -> Result<bool, CliError> {
    let result = install_with_options(paths, agent, home, skill, None).await?;

    if json {
        print!("{}", crate::commands::render_json(&result)?);
    } else {
        print!("{}", render_install_human(&result));
    }
    let skill_refused = result.installed.iter().any(|report| {
        report
            .skill
            .as_ref()
            .is_some_and(|skill| skill.state == AgentSkillChange::Refused)
    });
    Ok(result.failed.is_empty() && !skill_refused)
}

/// Installs the daemon-backed hook of `agent` through the local daemon and
/// returns its result without printing it.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, rejects the request, or
/// returns an unexpected payload.
pub(crate) async fn install_hooks(
    paths: &Paths,
    agent: Option<HookAgentArg>,
    home: &HomeSelectionArgs,
) -> Result<IntegrationInstallResult, CliError> {
    install_with_options(
        paths,
        agent,
        home,
        false,
        Some(crate::commands::setup_host::SETUP_RESPONSE_TIMEOUT),
    )
    .await
}

/// [`install_hooks`] that also installs the agent skill when `skill` is set,
/// after proving that the daemon implements it.
///
/// # Errors
///
/// As [`install_hooks`], and a typed error for a daemon that predates the skill
/// install, to which nothing is sent.
async fn install_with_options(
    paths: &Paths,
    agent: Option<HookAgentArg>,
    home: &HomeSelectionArgs,
    skill: bool,
    request_timeout: Option<std::time::Duration>,
) -> Result<IntegrationInstallResult, CliError> {
    let params = IntegrationInstallParams {
        skill,
        agent: agent.map(Into::into),
        profile: home.profile.clone(),
        all_profiles: home.all_profiles,
    };
    // Installing hooks is inherently a *local* daemon operation: it writes into
    // this machine's agent config dirs. Always use the local transport regardless
    // of any `--host` flag.
    let mut client = match request_timeout {
        Some(timeout) => Client::connect_with_request_timeout(LOCAL_HOST, paths, timeout).await?,
        None => Client::connect(LOCAL_HOST, paths).await?,
    };
    if skill {
        require_skill_support(&mut client).await?;
    }
    require_selector_support(&mut client, params.agent.clone(), home).await?;
    client.call::<method::IntegrationInstall>(params).await
}

/// Run the read-only Codex and Claude integration status RPC.
///
/// # Errors
///
/// Returns [`CliError`] if the effective host daemon is unreachable or rejects the call.
pub(crate) async fn run_status(
    host: &str,
    paths: &Paths,
    agent: Option<HookAgentArg>,
    home: &HomeSelectionArgs,
    json: bool,
) -> Result<(), CliError> {
    let params = IntegrationStatusParams {
        agent: agent.map(Into::into),
        profile: home.profile.clone(),
        all_profiles: home.all_profiles,
    };
    let mut client = Client::connect(host, paths).await?;
    let result: IntegrationStatusResult = client
        .call::<method::IntegrationStatus>(params)
        .await
        .map_err(|error| unsupported_if_rejected(error, home))?;
    if home.is_selected() && !result.home_selectors {
        return Err(selectors_unsupported());
    }

    if json {
        print!("{}", crate::commands::render_json(&result)?);
    } else {
        print!("{}", render_status_human(host, &result));
    }
    Ok(())
}

/// Run the daemon-backed Codex and Claude hook removal.
///
/// Returns whether every selected home was removed from.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, rejects the request, or
/// returns an unexpected payload.
pub(crate) async fn run_uninstall(
    paths: &Paths,
    agent: HookAgentArg,
    home: &HomeSelectionArgs,
    skill_only: bool,
    json: bool,
) -> Result<bool, CliError> {
    let params = IntegrationUninstallParams {
        skill_only,
        agent: agent.into(),
        profile: home.profile.clone(),
        all_profiles: home.all_profiles,
    };
    // Removal edits this machine's agent config dirs, so it always uses the
    // local transport regardless of any `--host` flag.
    let mut client = Client::connect(LOCAL_HOST, paths).await?;
    if skill_only {
        require_skill_support(&mut client).await?;
    }
    require_selector_support(&mut client, Some(params.agent.clone()), home).await?;
    let result: IntegrationUninstallResult =
        client.call::<method::IntegrationUninstall>(params).await?;

    if json {
        print!("{}", crate::commands::render_json(&result)?);
    } else {
        print!("{}", render_uninstall_human(&result, skill_only));
    }
    Ok(result.failed.is_empty())
}

/// Run the read-only Codex and Claude integration doctor RPC.
///
/// Returns whether every diagnosed agent is free of error findings.
///
/// # Errors
///
/// Returns [`CliError`] if the effective host daemon is unreachable or rejects the call.
pub(crate) async fn run_doctor(
    host: &str,
    paths: &Paths,
    agent: Option<HookAgentArg>,
    home: &HomeSelectionArgs,
    json: bool,
) -> Result<bool, CliError> {
    let params = IntegrationDoctorParams {
        agent: agent.map(Into::into),
        profile: home.profile.clone(),
        all_profiles: home.all_profiles,
    };
    let mut client = Client::connect(host, paths).await?;
    let result: IntegrationDoctorResult = client
        .call::<method::IntegrationDoctor>(params)
        .await
        .map_err(|error| unsupported_if_rejected(error, home))?;
    if home.is_selected() && !result.home_selectors {
        return Err(selectors_unsupported());
    }

    if json {
        print!("{}", crate::commands::render_json(&result)?);
    } else {
        print!("{}", render_doctor_human(&result));
    }
    Ok(result.ok)
}

/// Runs a Hermes lifecycle operation without resolving the daemon runtime path.
///
/// # Errors
///
/// Returns a stable typed error before filesystem mutation when an explicit
/// input is missing or unsafe, and maps lifecycle failures without paths or
/// child-process output.
pub(crate) fn run_hermes(
    action: HermesAction,
    options: &HermesOptions,
    json: bool,
) -> Result<bool, CliError> {
    options.validate_for_action(action)?;
    let target = resolve_target(options)?;
    let policy_path = policy_path(&target)?;
    let mut runner = HermesRunner::new(&resolve_hermes_executable(options.hermes_bin.as_deref())?)
        .map_err(hermes_error)?;

    let result = match action {
        HermesAction::Install => {
            let bundle = selected_source(&policy_path)?.map_err(hermes_error)?;
            let policy = install_policy(options)?;
            let lifecycle = lifecycle::install(
                &mut runner,
                &InstallRequest::new(
                    &target,
                    &policy_path,
                    &policy,
                    options.confirm_modified,
                    &bundle,
                ),
            )
            .map_err(hermes_error)?;
            result(action, &target, &lifecycle, Some(&policy), None)
        }
        HermesAction::Status => {
            let source = selected_source(&policy_path)?;
            let lifecycle = lifecycle::inspect(&mut runner, &target, &policy_path, source.as_ref())
                .map_err(hermes_error)?;
            let policy = lifecycle
                .installed
                .then(|| Policy::load_private(&policy_path))
                .transpose()
                .map_err(hermes_error)?;
            result(action, &target, &lifecycle, policy.as_ref(), None)
        }
        HermesAction::Doctor => {
            let source = selected_source(&policy_path)?;
            let diagnosis = doctor::diagnose(&mut runner, &target, &policy_path, source.as_ref());
            let lifecycle = lifecycle_from_doctor(&diagnosis);
            result(action, &target, &lifecycle, None, Some(diagnosis.report))
        }
        HermesAction::Update => {
            let bundle = selected_source(&policy_path)?.map_err(hermes_error)?;
            let (lifecycle, policy) = lifecycle::update(
                &mut runner,
                &target,
                &policy_path,
                options.confirm_modified,
                &bundle,
                |existing| update_policy(options, existing),
            )
            .map_err(hermes_error)?;
            result(action, &target, &lifecycle, Some(&policy), None)
        }
        // Uninstall verifies ownership from the marker and installed bytes alone.
        HermesAction::Uninstall => {
            let lifecycle = lifecycle::uninstall(
                &mut runner,
                &UninstallRequest::new(&target, &policy_path, options.confirm_modified),
            )
            .map_err(hermes_error)?;
            result(action, &target, &lifecycle, None, None)
        }
    };

    if json {
        print!("{}", crate::commands::render_json(&result)?);
    } else {
        print!("{}", render_hermes_human(&result));
    }
    Ok(result.doctor.as_ref().is_none_or(|report| report.ok))
}

/// Snapshots the operator source before any lifecycle lock is taken.
fn selected_source(policy_path: &Path) -> Result<Result<assets::Bundle, HermesError>, CliError> {
    Ok(assets::selected_bundle(&Paths::plugins_dir()?, policy_path))
}

/// Returns the typed unsupported-action error before any daemon connection.
pub(crate) fn unsupported_action(agent: Option<HookAgentArg>) -> CliError {
    let agent = agent.map_or_else(|| "none".to_owned(), agent_name);
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        "integration_action_unsupported",
        format!("integration lifecycle action is supported only for Hermes, not {agent}"),
        Some("pass `--agent hermes` for update".to_owned()),
    ))
}

/// Returns the typed error for Hermes-only flags on a non-Hermes install.
pub(crate) fn hermes_options_require_hermes() -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        "integration_hermes_options_require_hermes",
        "Hermes integration options require `--agent hermes`".to_owned(),
        Some("pass `--agent hermes` or remove Hermes-specific options".to_owned()),
    ))
}

fn resolve_target(
    options: &HermesOptions,
) -> Result<crate::hermes_integration::target::ResolvedTarget, CliError> {
    let selection = match (&options.profile, &options.home) {
        (Some(profile), None) => {
            TargetSelection::Profile(ProfileName::new(profile.clone()).map_err(hermes_error)?)
        }
        (None, Some(home)) => TargetSelection::CustomHome(home.clone()),
        (None, None) => {
            return Err(hermes_usage(
                "select exactly one of `--hermes-profile` or `--hermes-home`",
            ));
        }
        (Some(_), Some(_)) => return Err(hermes_error(HermesError::UnsafeTarget)),
    };
    resolve_hermes_selection(&env_home()?, selection)
}

/// Resolves one Hermes home selection below `home`, the user's home directory.
fn resolve_hermes_selection(
    home: &Path,
    selection: TargetSelection,
) -> Result<crate::hermes_integration::target::ResolvedTarget, CliError> {
    let context = TargetContext::new(
        home.join(".hermes"),
        home.to_path_buf(),
        nearest_git_workspace().into_iter().collect(),
    )
    .map_err(hermes_error)?;
    context.resolve(selection).map_err(hermes_error)
}

/// The home directory of the process, the one the CLI's own commands use.
fn env_home() -> Result<PathBuf, CliError> {
    env::var_os(HOME_ENVIRONMENT_VARIABLE)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| CliError::MissingEnv {
            var: HOME_ENVIRONMENT_VARIABLE.to_owned(),
        })
}

/// The resolved environment an upgrade reinstalls integrations in.
///
/// Built from the installation's own resolved paths, so the daemon socket and
/// the Hermes homes are the ones the rest of the CLI uses, never the process
/// environment of whoever runs the upgrade.
#[derive(Debug, Clone)]
pub struct IntegrationEnv {
    /// The CLI paths of the daemon connection.
    pub(crate) paths: Paths,
    /// The user's home directory, which holds the default Hermes root.
    pub(crate) home: Option<PathBuf>,
    /// The application state directory: the Hermes policy lives below it and
    /// the package store is its `plugins` directory.
    pub(crate) state_dir: PathBuf,
}

/// Reinstalls the integrations an upgrade listed, after the new daemon is ready.
///
/// Each runtime's daemon-backed hook goes through `integration.install`.
/// With a `hermes_search_path`, Hermes is reinstalled with the `hermes`
/// executable found on it, only in homes that carry the pohunek ownership
/// marker: the default home and its named profiles are the candidates, and a
/// home without the marker is reported as a gap with the command that installs
/// it, because nothing is written into a home this installation does not own.
///
/// Failures are reported per integration; the caller never rolls back for them.
pub(crate) async fn reinstall_after_upgrade(
    env: &IntegrationEnv,
    actions: &[IntegrationAction],
    hermes_search_path: Option<&OsStr>,
) -> Vec<IntegrationReinstall> {
    let mut results = Vec::new();
    for action in actions {
        results.push(reinstall_runtime(&env.paths, action).await);
    }
    if let Some(search_path) = hermes_search_path {
        results.extend(reinstall_hermes_homes(env, search_path));
    }
    results
}

/// Installs one listed hook home's daemon-backed hook and reports its outcome.
///
/// A home the release lists for a host profile is reinstalled in that profile's
/// config home; the default home is the one the runtime uses without a profile.
async fn reinstall_runtime(paths: &Paths, action: &IntegrationAction) -> IntegrationReinstall {
    let integration = match &action.profile {
        Some(profile) => format!("{} profile {profile}", action.runtime),
        None => action.runtime.clone(),
    };
    let agent = match action.runtime.parse::<HookAgentArg>() {
        Ok(agent) => agent,
        Err(error) => {
            return IntegrationReinstall {
                integration,
                status: "failed",
                detail: Some(error),
            }
        }
    };
    let selection = HomeSelectionArgs {
        profile: action.profile.clone(),
        all_profiles: false,
    };
    match install_hooks(paths, Some(agent), &selection).await {
        Ok(result) if result.failed.is_empty() => IntegrationReinstall {
            integration,
            status: "installed",
            detail: None,
        },
        Ok(result) => IntegrationReinstall {
            integration,
            status: "failed",
            detail: Some(
                result
                    .failed
                    .iter()
                    .map(|failure| failure.error.msg.clone())
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
        },
        Err(error) => IntegrationReinstall {
            integration,
            status: "failed",
            detail: Some(error.to_string()),
        },
    }
}

/// What the upgrade does for one Hermes home: report it, or update its plugin.
#[derive(Debug)]
pub(crate) enum HermesPlan {
    /// Nothing is written: a failure to plan, or the gap of a home without the marker.
    Done(IntegrationReinstall),
    /// The home carries the marker; its plugin is updated.
    Update(HermesUpdate),
}

/// A Hermes home whose plugin the upgrade updates.
#[derive(Debug)]
pub(crate) struct HermesUpdate {
    integration: String,
    target: crate::hermes_integration::target::ResolvedTarget,
    policy_path: PathBuf,
}

/// A Hermes home to plan: its integration name, the selector that names it
/// on the command line, and the target it resolves to.
type HermesSelection = (String, String, TargetSelection);

/// The Hermes homes below an environment: the default home, then every named
/// profile of it, with the selector that names each.
///
/// A profiles directory that cannot be listed is a failure of its own. The
/// homes it would have named are not planned, and the failure says so.
struct HermesHomes {
    /// The user's home, or `None` when it is not known.
    home: Option<PathBuf>,
    /// The homes to plan, in order.
    selections: Vec<HermesSelection>,
    /// The failures of finding the homes.
    failures: Vec<IntegrationReinstall>,
    /// The note that a host without a Hermes home is skipped. A preview that
    /// showed a home reports its disappearance as a failure instead.
    skipped: Vec<IntegrationReinstall>,
}

/// Finds the Hermes homes below `env`.
fn hermes_homes(env: &IntegrationEnv) -> HermesHomes {
    let Some(home) = env.home.as_deref() else {
        return HermesHomes {
            home: None,
            selections: Vec::new(),
            skipped: Vec::new(),
            failures: vec![IntegrationReinstall {
                integration: "hermes".to_owned(),
                status: "failed",
                detail: Some(
                    CliError::MissingEnv {
                        var: HOME_ENVIRONMENT_VARIABLE.to_owned(),
                    }
                    .to_string(),
                ),
            }],
        };
    };
    let root = home.join(".hermes");
    // Only a Hermes home that exists is a target; on a host without Hermes the
    // upgrade has nothing to reinstall and says so instead of resolving a path
    // that was never created.
    if matches!(fs::symlink_metadata(&root), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return HermesHomes {
            home: Some(home.to_path_buf()),
            selections: Vec::new(),
            failures: Vec::new(),
            skipped: vec![IntegrationReinstall {
                integration: "hermes".to_owned(),
                status: "gap",
                detail: Some(format!(
                    "Hermes is not installed (no {}), skipped",
                    root.display()
                )),
            }],
        };
    }
    let mut selections = vec![(
        "hermes".to_owned(),
        format!("--hermes-home {}", root.display()),
        TargetSelection::CustomHome(root.clone()),
    )];
    let mut failures = Vec::new();
    let profiles_dir = root.join(HERMES_PROFILES_DIR);
    match hermes_profile_names(&profiles_dir) {
        Ok(names) => {
            for profile in names {
                if let Ok(name) = ProfileName::new(profile.clone()) {
                    selections.push((
                        format!("hermes profile {profile}"),
                        format!("--hermes-profile {profile}"),
                        TargetSelection::Profile(name),
                    ));
                }
            }
        }
        Err(error) => failures.push(IntegrationReinstall {
            integration: "hermes profiles".to_owned(),
            status: "failed",
            detail: Some(format!(
                "cannot list {}: {error}; its profile homes were not planned",
                profiles_dir.display()
            )),
        }),
    }
    HermesHomes {
        home: Some(home.to_path_buf()),
        selections,
        failures,
        skipped: Vec::new(),
    }
}

/// Plans the Hermes reinstall of every home below `env`, as the upgrade does,
/// and updates each marked home with the `hermes` found on `search_path`.
fn reinstall_hermes_homes(env: &IntegrationEnv, search_path: &OsStr) -> Vec<IntegrationReinstall> {
    let found = hermes_homes(env);
    let Some(home) = found.home else {
        return found.failures;
    };
    let plugins = env.state_dir.join(pohunek_platform::paths::PLUGINS_SUBDIR);
    let mut results = found.failures;
    results.extend(found.skipped);
    results.extend(
        found.selections.into_iter().map(
            |(integration, selector, selection)| match plan_hermes_home(
                integration,
                &selector,
                selection,
                &home,
                &env.state_dir,
            ) {
                HermesPlan::Done(result) => result,
                HermesPlan::Update(update) => execute_hermes_update(&update, &plugins, search_path),
            },
        ),
    );
    results
}

/// Reinstalls exactly the Hermes homes a preview showed, and no others, with
/// the `hermes` executable found on `search_path`.
///
/// A previewed home that is a gap stays a gap. A previewed home that is
/// marked is updated, and one that was current is checked again and left as
/// it is; a current home that changed since is reported and not written. A
/// home that was a gap in the preview and carries the marker now is not
/// updated, because the owner did not see it marked. A previewed home that can
/// no longer be found is reported, and a home that appeared after the preview
/// is not touched.
pub(crate) fn reinstall_previewed_hermes_homes(
    env: &IntegrationEnv,
    previewed: &[IntegrationReinstall],
    search_path: &OsStr,
) -> Vec<IntegrationReinstall> {
    let found = hermes_homes(env);
    let Some(home) = found.home else {
        return found.failures;
    };
    let plugins = env.state_dir.join(pohunek_platform::paths::PLUGINS_SUBDIR);
    let mut results = found.failures;
    let mut selections = found.selections;
    for shown in previewed {
        let Some(index) = selections
            .iter()
            .position(|(integration, _, _)| *integration == shown.integration)
        else {
            results.push(IntegrationReinstall {
                integration: shown.integration.clone(),
                status: "failed",
                detail: Some(
                    "this Hermes home was in the preview and can no longer be found; nothing was written"
                        .to_owned(),
                ),
            });
            continue;
        };
        let (integration, selector, selection) = selections.swap_remove(index);
        results.push(
            match plan_hermes_home(integration, &selector, selection, &home, &env.state_dir) {
                // A home marked in the preview that is unmarked now is a failure:
                // the owner was shown an update, and nothing was written.
                HermesPlan::Done(result)
                    if matches!(shown.status, HERMES_UPDATE | HERMES_CURRENT)
                        && result.status == "gap" =>
                {
                    IntegrationReinstall {
                        integration: result.integration,
                        status: "failed",
                        detail: Some(
                            "this home was marked in the preview and is not marked now; nothing was written"
                                .to_owned(),
                        ),
                    }
                }
                HermesPlan::Done(result) => result,
                HermesPlan::Update(update) if shown.status == HERMES_UPDATE => {
                    execute_hermes_update(&update, &plugins, search_path)
                }
                HermesPlan::Update(update) if shown.status == HERMES_CURRENT => {
                    if hermes_home_is_current(&update, &plugins, search_path) {
                        IntegrationReinstall {
                            integration: update.integration,
                            status: HERMES_CURRENT,
                            detail: None,
                        }
                    } else {
                        IntegrationReinstall {
                            integration: update.integration,
                            status: "failed",
                            detail: Some(
                                "this home was current in the preview and has changed since; nothing was written, re-run `pohunek setup`"
                                    .to_owned(),
                            ),
                        }
                    }
                }
                HermesPlan::Update(update) => IntegrationReinstall {
                    integration: update.integration,
                    status: "failed",
                    detail: Some(
                        "this home was a gap in the preview and carries the pohunek marker now; nothing was written"
                            .to_owned(),
                    ),
                },
            },
        );
    }
    results
}

/// Every Hermes home the apply acts on, planned without writing anything, with
/// the `hermes` executable found on `search_path`.
///
/// A home with the pohunek marker is `update`, the same home the apply
/// updates, or `current` when its plugin already is the selected package's,
/// intact and enabled, and `selection_changes` is false: the apply then writes
/// nothing to it. A run that changes the selected Hermes package plans every
/// marked home as `update`. A home without the marker is a `gap` with the
/// command that installs it. A home that cannot be planned, or a profiles
/// directory that cannot be listed, is `failed`.
pub(crate) fn hermes_home_plan(
    env: &IntegrationEnv,
    search_path: &OsStr,
    selection_changes: bool,
) -> Vec<IntegrationReinstall> {
    let found = hermes_homes(env);
    let Some(home) = found.home else {
        return found.failures;
    };
    let plugins = env.state_dir.join(pohunek_platform::paths::PLUGINS_SUBDIR);
    let mut results = found.failures;
    results.extend(found.skipped);
    results.extend(
        found.selections.into_iter().map(
            |(integration, selector, selection)| match plan_hermes_home(
                integration,
                &selector,
                selection,
                &home,
                &env.state_dir,
            ) {
                HermesPlan::Done(result) => result,
                HermesPlan::Update(update) => {
                    let status = if !selection_changes
                        && hermes_home_is_current(&update, &plugins, search_path)
                    {
                        HERMES_CURRENT
                    } else {
                        HERMES_UPDATE
                    };
                    IntegrationReinstall {
                        integration: update.integration,
                        status,
                        detail: None,
                    }
                }
            },
        ),
    );
    results
}

/// Whether the plugin of a marked Hermes home is installed from the selected
/// package, unmodified and enabled, with a usable policy and no leftover of an
/// interrupted transaction, as the `hermes` found on `search_path` reports it,
/// and that `hermes` is a release the selected package supports, as an update
/// would require.
/// It writes nothing: it runs the read-only `hermes --version` and
/// `hermes plugins list --json` and the installed-plugin probe.
///
/// Any failure to tell is `false`: the home is then planned as an update,
/// whose apply reports the failure.
fn hermes_home_is_current(update: &HermesUpdate, plugins: &Path, search_path: &OsStr) -> bool {
    let Ok(executable) = resolve_hermes_from_path(search_path) else {
        return false;
    };
    let Ok(mut runner) = HermesRunner::new(&executable) else {
        return false;
    };
    let Ok(bundle) = assets::selected_bundle(plugins, &update.policy_path) else {
        return false;
    };
    if runner
        .verify_version(&update.target, &bundle.version_probe)
        .is_err()
    {
        return false;
    }
    if Policy::load_private(&update.policy_path).is_err() {
        return false;
    }
    lifecycle::inspect(
        &mut runner,
        &update.target,
        &update.policy_path,
        Ok(&bundle),
    )
    .is_ok_and(|state| {
        state.installed
            && state.enabled
            && !state.modified
            && !state.outdated
            && !state.package_source_missing
            && state.package_source_error.is_none()
            && !state.stale_stage
            && !state.stale_backup
    })
}

/// Names of the directories below a Hermes profiles directory, sorted.
///
/// A missing directory names no profile. Any other failure to read it is an
/// error, so no profile home is silently left out.
fn hermes_profile_names(profiles: &Path) -> std::io::Result<Vec<String>> {
    let entries = match fs::read_dir(profiles) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            if let Ok(name) = entry.file_name().into_string() {
                names.push(name);
            }
        }
    }
    names.sort();
    Ok(names)
}

/// Plans the reinstall of one Hermes home: an update when its marker exists,
/// otherwise the gap that names the command installing it by hand.
pub(crate) fn plan_hermes_home(
    integration: String,
    selector: &str,
    selection: TargetSelection,
    home: &Path,
    state_dir: &Path,
) -> HermesPlan {
    let failed = |detail: String| {
        HermesPlan::Done(IntegrationReinstall {
            integration: integration.clone(),
            status: "failed",
            detail: Some(detail),
        })
    };
    let target = match resolve_hermes_selection(home, selection) {
        Ok(target) => target,
        Err(error) => return failed(error.to_string()),
    };
    let marker = target.plugin_root().join(assets::MARKER_NAME);
    let owned = fs::symlink_metadata(&marker).is_ok_and(|metadata| metadata.is_file());
    if !owned {
        return HermesPlan::Done(IntegrationReinstall {
            integration,
            status: "gap",
            detail: Some(format!(
                "no pohunek marker in this home; install it with `pohunek integration install --agent hermes {selector} --access-mode <mode> --allow-host <host>`"
            )),
        });
    }
    match policy::policy_path(state_dir, &target) {
        Ok(policy_path) => HermesPlan::Update(HermesUpdate {
            integration,
            target,
            policy_path,
        }),
        Err(error) => failed(hermes_error(error).to_string()),
    }
}

/// Updates the plugin of a planned Hermes home from the package store at
/// `plugins`, with the `hermes` executable found on `search_path`.
fn execute_hermes_update(
    update: &HermesUpdate,
    plugins: &Path,
    search_path: &OsStr,
) -> IntegrationReinstall {
    let failed = |detail: String| IntegrationReinstall {
        integration: update.integration.clone(),
        status: "failed",
        detail: Some(detail),
    };
    let executable = match resolve_hermes_from_path(search_path) {
        Ok(executable) => executable,
        Err(error) => return failed(error.to_string()),
    };
    let mut runner = match HermesRunner::new(&executable) {
        Ok(runner) => runner,
        Err(error) => return failed(hermes_error(error).to_string()),
    };
    let bundle = match assets::selected_bundle(plugins, &update.policy_path) {
        Ok(bundle) => bundle,
        Err(error) => return failed(hermes_error(error).to_string()),
    };
    // The policy is kept as it is on disk: a reinstall changes only the plugin.
    let policy_path = update.policy_path.clone();
    match lifecycle::update(
        &mut runner,
        &update.target,
        &update.policy_path,
        false,
        &bundle,
        |_current| Policy::load_private(&policy_path),
    ) {
        Ok(_) => IntegrationReinstall {
            integration: update.integration.clone(),
            status: "installed",
            detail: None,
        },
        Err(error) => failed(hermes_error(error).to_string()),
    }
}

fn hermes_usage(message: &str) -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        "integration_hermes_usage",
        message.to_owned(),
        Some("run `pohunek integration <action> --help` for the action-specific syntax".to_owned()),
    ))
}

fn nearest_git_workspace() -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    cwd.ancestors().find_map(|candidate| {
        fs::symlink_metadata(candidate.join(".git"))
            .ok()
            .and_then(|marker| (marker.is_dir() || marker.is_file()).then(|| candidate.to_owned()))
    })
}

fn policy_path(
    target: &crate::hermes_integration::target::ResolvedTarget,
) -> Result<PathBuf, CliError> {
    let state_home = pohunek_platform::paths::state_home().map_err(|error| match error {
        pohunek_platform::paths::PathError::MissingEnv { var } => CliError::MissingEnv { var },
        other => CliError::Paths(other),
    })?;
    policy::policy_path(&state_home.join(pohunek_platform::paths::APP_DIR), target)
        .map_err(hermes_error)
}

fn resolve_hermes_executable(explicit: Option<&Path>) -> Result<PathBuf, CliError> {
    if let Some(path) = explicit {
        if !path.is_absolute() {
            return Err(hermes_error(HermesError::RelativePath));
        }
        return Ok(path.to_owned());
    }
    let Some(path) = env::var_os("PATH") else {
        return Err(hermes_error(HermesError::InvalidHermesExecutable));
    };
    resolve_hermes_from_path(&path)
}

fn resolve_hermes_from_path(path: &std::ffi::OsStr) -> Result<PathBuf, CliError> {
    for entry in env::split_paths(path)
        .filter(|entry| entry.is_absolute())
        .take(MAX_ABSOLUTE_PATH_ENTRIES)
    {
        let candidate = entry.join(HERMES_EXECUTABLE_NAME);
        if fs::symlink_metadata(&candidate).is_ok() {
            return Ok(candidate);
        }
    }
    Err(hermes_error(HermesError::InvalidHermesExecutable))
}

fn install_policy(options: &HermesOptions) -> Result<Policy, CliError> {
    let access_mode = options
        .access_mode
        .ok_or_else(|| hermes_error(HermesError::InvalidPolicy))?;
    if options.allowed_hosts.is_empty() {
        return Err(hermes_error(HermesError::InvalidPolicy));
    }
    new_policy(
        options,
        access_mode.into(),
        options.allowed_hosts.clone(),
        options.confirm_wildcard,
        None,
    )
    .map_err(hermes_error)
}

fn update_policy(options: &HermesOptions, existing: &Policy) -> Result<Policy, HermesError> {
    let access_mode = options
        .access_mode
        .map_or_else(|| existing.access_mode(), Into::into);
    let supplied_hosts = !options.allowed_hosts.is_empty();
    let hosts = if supplied_hosts {
        options.allowed_hosts.clone()
    } else {
        existing.allowed_hosts().map(str::to_owned).collect()
    };
    new_policy(
        options,
        access_mode,
        hosts,
        // Existing wildcard entries were explicitly confirmed at install time;
        // only a replacement host list must acknowledge a wildcard again.
        !supplied_hosts || options.confirm_wildcard,
        Some(existing),
    )
}

fn new_policy(
    options: &HermesOptions,
    access_mode: AccessMode,
    allowed_hosts: Vec<String>,
    confirm_wildcard: bool,
    existing: Option<&Policy>,
) -> Result<Policy, HermesError> {
    let pohunek_cli = match (options.pohunek_bin.clone(), existing) {
        (Some(path), _) => path,
        (None, Some(policy)) => policy.pohunek_cli().to_owned(),
        (None, None) => env::current_exe().map_err(HermesError::from)?,
    };
    // Policies always use the range of the shape this binary prints, exactly the
    // current version, so updates repair drift that the operator plugin's
    // `cli.py::_validate_envelope` (`runtime-packages/hermes/operator/`) rejects
    // as `pohunek_cli_incompatible`.
    let versions = protocol::CURRENT_PROTOCOL_VERSIONS;
    let protocol_min =
        i32::try_from(versions.minimum().get()).map_err(|_error| HermesError::InvalidPolicy)?;
    let protocol_max =
        i32::try_from(versions.maximum().get()).map_err(|_error| HermesError::InvalidPolicy)?;
    if existing.is_some_and(|policy| {
        policy.protocol_min() != protocol_min || policy.protocol_max() != protocol_max
    }) {
        tracing::info!(
            name: "hermes.integration.protocol_range.refresh",
            protocol_min,
            protocol_max,
            "refreshing stored Hermes policy protocol range"
        );
    }
    Policy::new(PolicyInput {
        pohunek_cli,
        protocol_min,
        protocol_max,
        access_mode,
        allowed_hosts,
        tool_timeout_ms: options
            .tool_timeout_ms
            .or_else(|| existing.map(Policy::tool_timeout_ms))
            .unwrap_or(MAX_TIMEOUT_MS),
        request_timeout_ms: options
            .request_timeout_ms
            .or_else(|| existing.map(Policy::request_timeout_ms))
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS),
        max_output_bytes: options
            .max_output_bytes
            .or_else(|| existing.map(Policy::max_output_bytes))
            .unwrap_or(MAX_OUTPUT_BYTES),
        max_screen_bytes: options
            .max_screen_bytes
            .or_else(|| existing.map(Policy::max_screen_bytes))
            .unwrap_or(MAX_SCREEN_BYTES),
        max_concurrency: options
            .max_concurrency
            .or_else(|| existing.map(Policy::max_concurrency))
            .unwrap_or(MAX_CONCURRENCY),
        wildcard_confirmation: WildcardConfirmation::new(confirm_wildcard),
    })
}

fn hermes_error(error: HermesError) -> CliError {
    CliError::Hermes { error }
}

fn agent_name(agent: HookAgentArg) -> String {
    RuntimeRef::from(agent).as_wire().to_owned()
}

fn agent_label(agent: &RuntimeRef) -> &str {
    agent.as_wire()
}

/// The lines that describe the homes whose transaction failed.
fn render_failures(output: &mut String, failed: &[IntegrationHomeFailure]) {
    for failure in failed {
        let _ = writeln!(
            output,
            "failed {} ({}): {}: {}",
            agent_label(&failure.agent),
            home_label(&failure.home),
            failure.error.code,
            failure.error.msg
        );
        if let Some(recover) = &failure.error.recover {
            let _ = writeln!(output, "  fix: {recover}");
        }
    }
}

fn render_install_human(result: &IntegrationInstallResult) -> String {
    if result.installed.is_empty() && result.failed.is_empty() {
        return "no agent hooks installed\n".to_owned();
    }
    let mut output = String::new();
    for report in &result.installed {
        let home = report
            .home
            .as_ref()
            .map_or_else(String::new, |home| format!(" ({})", home_label(home)));
        if report.hook_path.is_empty() {
            let _ = writeln!(
                output,
                "{} hooks{home} are set up for each launch; nothing was written",
                agent_label(&report.agent)
            );
        } else {
            let _ = writeln!(
                output,
                "installed {} hook{home}: {}",
                agent_label(&report.agent),
                report.hook_path
            );
        }
        for path in &report.config_paths {
            let _ = writeln!(output, "  config: {path}");
        }
        for leftover in &report.cleanup_incomplete {
            let _ = writeln!(output, "  cleanup incomplete: {leftover}");
        }
        if let Some(skill) = &report.skill {
            render_skill_install(&mut output, skill);
        }
    }
    render_failures(&mut output, &result.failed);
    output
}

fn render_skill_install(output: &mut String, skill: &AgentSkillReport) {
    let verb = match skill.state {
        AgentSkillChange::Created => "installed",
        AgentSkillChange::Unchanged => "already current",
        AgentSkillChange::Refreshed => "refreshed",
        AgentSkillChange::Refused => "refused",
        AgentSkillChange::Unknown => "unknown outcome for",
    };
    let _ = writeln!(output, "  agent skill {verb}: {}", skill.path);
    if let Some(error) = &skill.error {
        let _ = writeln!(output, "    {}", error.msg);
        if let Some(recover) = &error.recover {
            let _ = writeln!(output, "    fix: {recover}");
        }
    }
}

fn skill_state_label(state: AgentSkillState) -> &'static str {
    match state {
        AgentSkillState::Absent => "absent",
        AgentSkillState::Current => "current",
        AgentSkillState::Stale => "stale",
        AgentSkillState::Modified => "modified",
        AgentSkillState::Foreign => "foreign",
        AgentSkillState::Unsafe => "unsafe",
        AgentSkillState::Unsupported => "unsupported",
        AgentSkillState::Unknown => "unknown",
    }
}

fn render_skill_status(output: &mut String, skill: &AgentSkillStatus) {
    let shared = if skill.shared {
        " (shared by every home)"
    } else {
        ""
    };
    match &skill.path {
        Some(path) => {
            let _ = writeln!(
                output,
                "  skill: {}{shared}: {path}",
                skill_state_label(skill.state)
            );
        }
        None => {
            let _ = writeln!(output, "  skill: {}", skill_state_label(skill.state));
        }
    }
}

fn render_uninstall_human(result: &IntegrationUninstallResult, skill_only: bool) -> String {
    let mut output = String::new();
    for report in &result.uninstalled {
        let agent = match &report.home {
            Some(home) => format!("{} ({})", agent_label(&report.agent), home_label(home)),
            None => agent_label(&report.agent).to_owned(),
        };
        if skill_only {
            let _ = writeln!(output, "{agent}:");
        } else {
            match report.state {
                IntegrationUninstallState::NotInstalled => {
                    let _ = writeln!(
                        output,
                        "{agent}: no managed hooks installed, nothing removed"
                    );
                }
                IntegrationUninstallState::Removed => {
                    let _ = writeln!(output, "{agent}: removed managed hooks");
                }
                IntegrationUninstallState::Unchanged => {
                    let _ = writeln!(output, "{agent}: managed hooks left in place");
                }
                IntegrationUninstallState::Unknown => {
                    let _ = writeln!(output, "{agent}: unknown uninstall state");
                }
            }
        }
        for path in &report.removed_paths {
            let _ = writeln!(output, "  removed: {path}");
        }
        for path in &report.updated_paths {
            let _ = writeln!(output, "  updated registration: {path}");
        }
        for path in &report.preserved_paths {
            let _ = writeln!(output, "  preserved (not installer-owned): {path}");
        }
        for leftover in &report.cleanup_incomplete {
            let _ = writeln!(output, "  cleanup incomplete: {leftover}");
        }
        if let Some(skill) = report.skill {
            let line = match skill {
                AgentSkillRemoval::Removed => "removed the agent skill",
                AgentSkillRemoval::NotInstalled => "no agent skill installed",
                AgentSkillRemoval::LeftForeign => {
                    "left the agent skill alone: pohunek did not install it or its path is unsafe"
                }
                AgentSkillRemoval::KeptShared => {
                    "kept the agent skill: every home of the agent shares it; remove it with --all-profiles or the bare runtime"
                }
                AgentSkillRemoval::Unknown => "unknown agent skill outcome",
            };
            let _ = writeln!(output, "  {line}");
        }
    }
    render_failures(&mut output, &result.failed);
    output
}

fn render_doctor_human(result: &IntegrationDoctorResult) -> String {
    let mut output = String::new();
    for agent in &result.agents {
        let verdict = if agent.ok { "ok" } else { "needs attention" };
        let home = agent
            .home
            .as_ref()
            .map_or_else(String::new, |home| format!(" ({})", home_label(home)));
        let _ = writeln!(output, "{}{home}: {verdict}", agent_label(&agent.agent));
        for finding in &agent.findings {
            let severity = match finding.severity {
                IntegrationFindingSeverity::Info => "info",
                IntegrationFindingSeverity::Warning => "warning",
                IntegrationFindingSeverity::Error => "error",
                IntegrationFindingSeverity::Unknown => "unknown",
            };
            let code = serde_json::to_value(finding.code)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default();
            let _ = writeln!(output, "  [{severity}] {code}: {}", finding.summary);
            if let Some(remediation) = &finding.remediation {
                let _ = writeln!(output, "    fix: {remediation}");
            }
        }
    }
    output
}

fn render_status_human(host: &str, result: &IntegrationStatusResult) -> String {
    if result.agents.is_empty() {
        return "no agents selected\n".to_owned();
    }
    let mut output = String::from("AGENT       AVAILABLE  STATE          INSTALLED  EXPECTED\n");
    for report in &result.agents {
        let _ = writeln!(
            output,
            "{:<11} {:<9} {:<14} {:<10} {}",
            agent_label(&report.agent),
            report.available,
            state_label(report.state),
            installed_version_label(report.installed_version),
            report.expected_version,
        );
        if let Some(home) = &report.home {
            let _ = writeln!(output, "  home: {}", home_label(home));
        }
        for path in &report.expected_asset_paths {
            let _ = writeln!(output, "  expected asset: {path}");
        }
        for path in &report.present_asset_paths {
            let _ = writeln!(output, "  present asset: {path}");
        }
        for path in &report.registration_paths {
            let _ = writeln!(output, "  registration: {path}");
        }
        for warning in &report.warnings {
            let warning = qualify_status_warning(host, warning);
            let _ = writeln!(output, "  warning: {warning}");
        }
        if let Some(skill) = &report.skill {
            render_skill_status(&mut output, skill);
        }
        match report.recovery {
            protocol::IntegrationRecovery::None => {}
            protocol::IntegrationRecovery::Reinstall => {
                let agent = recovery_selector(report);
                if host.is_empty() || host == LOCAL_HOST {
                    let _ = writeln!(
                        output,
                        "  hint: run `pohunek integration install --agent {agent}` to repair"
                    );
                } else {
                    let _ = writeln!(
                        output,
                        "  hint: on daemon host `{host}`, run `pohunek integration install --agent {agent}` directly to repair"
                    );
                }
            }
            protocol::IntegrationRecovery::RepairConfiguration => {
                if host.is_empty() || host == LOCAL_HOST {
                    let _ = writeln!(
                        output,
                        "  hint: inspect and repair the reported provider configuration before reinstalling"
                    );
                } else {
                    let _ = writeln!(
                        output,
                        "  hint: inspect and repair the reported provider configuration directly on daemon host `{host}` before reinstalling there"
                    );
                }
            }
            protocol::IntegrationRecovery::Unknown => {
                let _ = writeln!(
                    output,
                    "  hint: the daemon reports a recovery this client does not know; upgrade the client"
                );
            }
        }
    }
    output
}

/// The `--agent` value of a recovery command, followed by the `--profile` the
/// daemon verified reaches the home the report describes.
fn recovery_selector(report: &protocol::IntegrationAgentStatus) -> String {
    let agent = agent_label(&report.agent);
    match report.home.as_ref().and_then(|home| home.selector.as_ref()) {
        Some(IntegrationSelector::Profile { name }) => format!("{agent} --profile {name}"),
        Some(IntegrationSelector::Default) | None => agent.to_owned(),
    }
}

fn qualify_status_warning(host: &str, warning: &str) -> String {
    if host.is_empty() || host == LOCAL_HOST {
        return warning.to_owned();
    }
    let qualified = warning.replacen(
        "run `pohunek integration install",
        &format!("on daemon host `{host}`, run `pohunek integration install"),
        1,
    );
    if qualified != warning {
        return qualified;
    }
    warning.replacen(
        "running `pohunek integration install",
        &format!("running on daemon host `{host}`: `pohunek integration install"),
        1,
    )
}

fn state_label(state: IntegrationInstallState) -> &'static str {
    match state {
        IntegrationInstallState::NotInstalled => "not_installed",
        IntegrationInstallState::Current => "current",
        IntegrationInstallState::Outdated => "outdated",
        IntegrationInstallState::Unknown => "unknown",
    }
}

fn installed_version_label(installed: Option<u32>) -> String {
    installed.map_or_else(|| "none".to_owned(), |version| version.to_string())
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "the serialized lifecycle contract intentionally exposes independent findings"
)]
#[derive(Debug, Serialize)]
struct HermesResult {
    action: &'static str,
    target_kind: &'static str,
    target_label: String,
    installed: bool,
    enabled: bool,
    modified: bool,
    outdated: bool,
    package_source_missing: bool,
    package_source_error: Option<&'static str>,
    stale_stage: bool,
    stale_backup: bool,
    access_mode: Option<AccessMode>,
    allowed_host_count: Option<usize>,
    doctor: Option<doctor::Report>,
    /// The source the installed plugin's ownership marker records, or `null`
    /// when no managed plugin is installed.
    provenance: Option<HermesProvenance>,
}

/// The recorded source of an installed Hermes plugin, as the envelope reports it.
#[derive(Debug, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
enum HermesProvenance {
    /// Rendered from an operator payload that a CLI binary carried; reported
    /// from existing markers only.
    Embedded,
    /// Rendered from the selected official runtime package.
    Package {
        package_id: String,
        package_digest: String,
    },
}

impl From<&Provenance> for HermesProvenance {
    fn from(provenance: &Provenance) -> Self {
        match provenance {
            Provenance::Embedded => Self::Embedded,
            Provenance::Package { id, digest } => Self::Package {
                package_id: id.clone(),
                package_digest: digest.clone(),
            },
        }
    }
}

fn result(
    action: HermesAction,
    target: &crate::hermes_integration::target::ResolvedTarget,
    lifecycle: &LifecycleState,
    policy: Option<&Policy>,
    doctor: Option<doctor::Report>,
) -> HermesResult {
    let (target_kind, target_label) = match target.invocation() {
        crate::hermes_integration::target::HermesInvocation::Profile(profile) => {
            ("profile", profile.as_str().to_owned())
        }
        crate::hermes_integration::target::HermesInvocation::CustomHome => {
            ("custom_home", "custom".to_owned())
        }
    };
    HermesResult {
        action: action.label(),
        target_kind,
        target_label,
        installed: lifecycle.installed,
        enabled: lifecycle.enabled,
        modified: lifecycle.modified,
        outdated: lifecycle.outdated,
        package_source_missing: lifecycle.package_source_missing,
        package_source_error: lifecycle
            .package_source_error
            .as_ref()
            .map(crate::error::hermes_error_code),
        stale_stage: lifecycle.stale_stage,
        stale_backup: lifecycle.stale_backup,
        access_mode: policy.map(Policy::access_mode),
        allowed_host_count: policy.map(|policy| policy.allowed_hosts().len()),
        doctor,
        provenance: lifecycle.provenance.as_ref().map(HermesProvenance::from),
    }
}

fn lifecycle_from_doctor(diagnosis: &doctor::Diagnosis) -> LifecycleState {
    let has_status = |code: &str, status: doctor::Status| {
        diagnosis
            .report
            .checks
            .iter()
            .any(|check| check.code == code && check.status == status)
    };
    LifecycleState {
        installed: has_status("plugin_ownership", doctor::Status::Pass),
        enabled: has_status("plugin_enabled", doctor::Status::Pass),
        modified: has_status("plugin_ownership", doctor::Status::Pass)
            && has_status("asset_integrity", doctor::Status::Fail),
        outdated: has_status("plugin_ownership", doctor::Status::Pass)
            && has_status("asset_current", doctor::Status::Fail),
        package_source_missing: diagnosis.package_source_missing,
        package_source_error: diagnosis.package_source_error.clone(),
        stale_stage: has_status("stale_stage", doctor::Status::Fail),
        stale_backup: has_status("stale_backup", doctor::Status::Fail),
        provenance: diagnosis.provenance.clone(),
    }
}

fn render_hermes_human(result: &HermesResult) -> String {
    let mut output = format!(
        "Hermes {}: {} {} (installed={}, enabled={}, modified={}, outdated={}, package_source_missing={}, package_source_error={})\n",
        result.action,
        result.target_kind,
        result.target_label,
        result.installed,
        result.enabled,
        result.modified,
        result.outdated,
        result.package_source_missing,
        result.package_source_error.unwrap_or("none"),
    );
    if let (Some(access_mode), Some(allowed_host_count)) =
        (result.access_mode, result.allowed_host_count)
    {
        let _ = writeln!(
            output,
            "policy: access_mode={access_mode:?}, allowed_hosts={allowed_host_count}"
        );
    }
    match result.provenance.as_ref() {
        Some(HermesProvenance::Embedded) => {
            let _ = writeln!(output, "source: embedded");
        }
        Some(HermesProvenance::Package {
            package_id,
            package_digest,
        }) => {
            let _ = writeln!(output, "source: package {package_id} {package_digest}");
        }
        None => {}
    }
    if let Some(report) = result.doctor.as_ref() {
        let _ = writeln!(output, "doctor: ok={}", report.ok);
        for check in report
            .checks
            .iter()
            .filter(|check| check.status != doctor::Status::Pass)
        {
            let _ = writeln!(
                output,
                "doctor: {}={:?}; recovery: {}",
                check.code, check.status, check.recovery_hint
            );
        }
        for check in &report.checks {
            if let Some(note) = check.note {
                let _ = writeln!(output, "doctor: {}: note: {note}", check.code);
            }
        }
    }
    output
}

#[cfg(test)]
mod status_tests {
    use super::render_status_human;
    use crate::target::LOCAL_HOST;
    use protocol::{
        IntegrationAgentStatus, IntegrationInstallState, IntegrationRecovery,
        IntegrationStatusResult, RuntimeRef,
    };

    #[test]
    fn renders_status_table_with_paths_warnings_and_versions() {
        let result = IntegrationStatusResult {
            home_selectors: false,
            agents: vec![
                IntegrationAgentStatus {
                    skill: None,
                    home: None,
                    agent: RuntimeRef::claude(),
                    available: true,
                    expected_asset_paths: vec![
                        "/home/u/.claude/hooks/pohunek-agent-state.sh".to_owned(),
                        "/home/u/.claude/hooks/pohunek-agent-notify.sh".to_owned(),
                    ],
                    present_asset_paths: vec![
                        "/home/u/.claude/hooks/pohunek-agent-state.sh".to_owned(),
                        "/home/u/.claude/hooks/pohunek-agent-notify.sh".to_owned(),
                    ],
                    registration_paths: vec!["/home/u/.claude/settings.json".to_owned()],
                    installed_version: Some(4),
                    expected_version: 4,
                    state: IntegrationInstallState::Current,
                    recovery: IntegrationRecovery::None,
                    warnings: Vec::new(),
                },
                IntegrationAgentStatus {
                    skill: None,
                    home: None,
                    agent: RuntimeRef::codex(),
                    available: true,
                    expected_asset_paths: vec![
                        "/home/u/.codex/pohunek-agent-state.sh".to_owned(),
                        "/home/u/.codex/pohunek-agent-notify.sh".to_owned(),
                    ],
                    present_asset_paths: vec!["/home/u/.codex/pohunek-agent-state.sh".to_owned()],
                    registration_paths: vec![
                        "/home/u/.codex/hooks.json".to_owned(),
                        "/home/u/.codex/config.toml".to_owned(),
                    ],
                    installed_version: None,
                    expected_version: 4,
                    state: IntegrationInstallState::Outdated,
                    recovery: IntegrationRecovery::Reinstall,
                    warnings: vec!["managed notification hook is missing".to_owned()],
                },
            ],
        };

        let output = render_status_human(LOCAL_HOST, &result);

        let rows: Vec<&str> = output
            .lines()
            .filter(|line| line.starts_with("claude "))
            .collect();
        assert!(rows.len() == 1 && rows[0].contains("current") && rows[0].ends_with('4'));
        assert!(output.contains("  expected asset: /home/u/.claude/hooks/pohunek-agent-state.sh"));
        assert!(output.contains("  present asset: /home/u/.claude/hooks/pohunek-agent-notify.sh"));
        assert!(output.contains("  registration: /home/u/.claude/settings.json"));
        let rows: Vec<&str> = output
            .lines()
            .filter(|line| line.starts_with("codex "))
            .collect();
        assert!(rows.len() == 1 && rows[0].contains("outdated") && rows[0].contains("none"));
        assert!(output.contains("  warning: managed notification hook is missing"));
        assert!(
            output.contains("  hint: run `pohunek integration install --agent codex` to repair")
        );
    }

    #[test]
    fn configuration_recovery_never_recommends_reinstall() {
        let result = IntegrationStatusResult {
            home_selectors: false,
            agents: vec![IntegrationAgentStatus {
                skill: None,
                home: None,
                agent: RuntimeRef::codex(),
                available: true,
                expected_asset_paths: Vec::new(),
                present_asset_paths: Vec::new(),
                registration_paths: vec!["/home/u/.codex/config.toml".to_owned()],
                installed_version: None,
                expected_version: 4,
                state: IntegrationInstallState::Outdated,
                recovery: IntegrationRecovery::RepairConfiguration,
                warnings: vec!["Codex config.toml is malformed".to_owned()],
            }],
        };

        let output = render_status_human(LOCAL_HOST, &result);

        assert!(output.contains(
            "  hint: inspect and repair the reported provider configuration before reinstalling"
        ));
        assert!(!output.contains("pohunek integration install"));
    }

    #[test]
    fn remote_status_qualifies_install_commands_with_the_daemon_host() {
        let result = IntegrationStatusResult { home_selectors: false,
            agents: vec![IntegrationAgentStatus { home: None,
                skill: None,
                agent: RuntimeRef::codex(),
                available: true,
                expected_asset_paths: Vec::new(),
                present_asset_paths: Vec::new(),
                registration_paths: Vec::new(),
                installed_version: Some(3),
                expected_version: 4,
                state: IntegrationInstallState::Outdated,
                recovery: IntegrationRecovery::Reinstall,
                warnings: vec![
                    "managed state hook permissions drifted; run `pohunek integration install --agent codex` to restore them".to_owned(),
                    "managed asset parent is unsafe; repair its permissions before running `pohunek integration install --agent codex`".to_owned(),
                ],
            }],
        };

        let output = render_status_human("buildbox", &result);

        assert!(output.contains(
            "warning: managed state hook permissions drifted; on daemon host `buildbox`, run `pohunek integration install --agent codex` to restore them"
        ));
        assert!(output.contains(
            "hint: on daemon host `buildbox`, run `pohunek integration install --agent codex` directly to repair"
        ));
        assert!(output.contains(
            "warning: managed asset parent is unsafe; repair its permissions before running on daemon host `buildbox`: `pohunek integration install --agent codex`"
        ));
        assert!(!output.contains("pohunek --host buildbox integration install"));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    use protocol::{
        ErrorClass, IntegrationHome, IntegrationHomeFailure, IntegrationInstallReport,
        IntegrationInstallResult, IntegrationUninstallReport, IntegrationUninstallResult,
        IntegrationUninstallState, ProtocolError, RuntimeRef,
    };

    use super::{
        lifecycle_from_doctor, render_doctor_human, render_install_human, render_uninstall_human,
        AccessModeArg,
    };
    use crate::hermes_integration::doctor;
    use crate::hermes_integration::lifecycle::LifecycleState;
    use crate::hermes_integration::policy::{
        AccessMode, Policy, PolicyInput, WildcardConfirmation, DEFAULT_REQUEST_TIMEOUT_MS,
        MAX_CONCURRENCY, MAX_OUTPUT_BYTES, MAX_SCREEN_BYTES, MAX_TIMEOUT_MS,
    };

    fn hermes_options() -> super::HermesOptions {
        super::HermesOptions {
            profile: None,
            home: None,
            hermes_bin: None,
            pohunek_bin: None,
            access_mode: None,
            allowed_hosts: vec![],
            tool_timeout_ms: None,
            request_timeout_ms: None,
            max_output_bytes: None,
            max_screen_bytes: None,
            max_concurrency: None,
            confirm_wildcard: false,
            confirm_modified: false,
        }
    }

    fn private_directory(path: &Path) {
        fs::create_dir_all(path).expect("create private directory");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .expect("set private directory mode");
    }

    /// Returns a private fixture directory guard and a private child directory of
    /// it; the guard removes everything when it drops, also when a test fails.
    fn temporary_directory(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let guard = pohunek_test_support::tempdir().expect("create fixture directory");
        let path = guard.path().join(tag);
        private_directory(&path);
        (guard, path)
    }

    fn doctor_report(statuses: &[(&'static str, doctor::Status)]) -> doctor::Report {
        let checks: Vec<doctor::Check> = statuses
            .iter()
            .copied()
            .map(|(code, status)| doctor::Check {
                code,
                status,
                recovery_hint: "test recovery",
                note: None,
            })
            .collect();
        let ok = checks
            .iter()
            .all(|check| check.status == doctor::Status::Pass);
        doctor::Report { ok, checks }
    }

    #[test]
    fn renders_install_reports_with_hook_and_config_paths() {
        let result = IntegrationInstallResult {
            failed: Vec::new(),
            installed: vec![
                IntegrationInstallReport {
                    skill: None,
                    home: None,
                    agent: RuntimeRef::claude(),
                    hook_path: "/home/u/.claude/hooks/pohunek-agent-state.sh".to_owned(),
                    config_paths: vec!["/home/u/.claude/settings.json".to_owned()],
                    cleanup_incomplete: vec![],
                },
                IntegrationInstallReport {
                    skill: None,
                    home: None,
                    agent: RuntimeRef::codex(),
                    hook_path: "/home/u/.codex/pohunek-agent-state.sh".to_owned(),
                    config_paths: vec![
                        "/home/u/.codex/hooks.json".to_owned(),
                        "/home/u/.codex/config.toml".to_owned(),
                    ],
                    cleanup_incomplete: vec![],
                },
            ],
        };

        let output = render_install_human(&result);

        assert!(output
            .contains("installed claude hook: /home/u/.claude/hooks/pohunek-agent-state.sh\n"));
        assert!(output.contains("  config: /home/u/.claude/settings.json\n"));
        assert!(output.contains("installed codex hook: /home/u/.codex/pohunek-agent-state.sh\n"));
        assert!(output.contains("  config: /home/u/.codex/hooks.json\n"));
        assert!(output.contains("  config: /home/u/.codex/config.toml\n"));
    }

    #[test]
    fn renders_the_home_of_each_report_and_the_failed_homes() {
        let work = IntegrationHome {
            selector: None,
            profiles: vec!["work".to_owned()],
            bare: false,
        };
        let shared = IntegrationHome {
            selector: None,
            profiles: vec!["alt".to_owned(), "work".to_owned()],
            bare: true,
        };
        let result = IntegrationInstallResult {
            installed: vec![IntegrationInstallReport {
                skill: None,
                agent: RuntimeRef::claude(),
                hook_path: "/p/work/hooks/pohunek-agent-state.sh".to_owned(),
                config_paths: vec![],
                cleanup_incomplete: vec![],
                home: Some(work.clone()),
            }],
            failed: vec![IntegrationHomeFailure {
                agent: RuntimeRef::claude(),
                home: shared,
                error: ProtocolError::new(
                    ErrorClass::Runtime,
                    "integration_settings_invalid",
                    "settings.json is not valid JSON",
                    Some("repair the file".to_owned()),
                ),
            }],
        };

        let output = render_install_human(&result);

        assert!(output.contains("installed claude hook (profile work): /p/work/hooks/"));
        assert!(output.contains(
            "failed claude (default, profile alt, profile work): integration_settings_invalid: settings.json is not valid JSON\n  fix: repair the file\n"
        ));
        let removal = IntegrationUninstallResult {
            uninstalled: vec![IntegrationUninstallReport {
                skill: None,
                agent: RuntimeRef::claude(),
                state: IntegrationUninstallState::NotInstalled,
                removed_paths: vec![],
                updated_paths: vec![],
                preserved_paths: vec![],
                cleanup_incomplete: vec![],
                home: Some(work),
            }],
            failed: vec![],
        };
        assert!(render_uninstall_human(&removal, false)
            .starts_with("claude (profile work): no managed hooks installed"));
        let only_failures = IntegrationInstallResult {
            installed: vec![],
            failed: result.failed,
        };
        assert!(
            render_install_human(&only_failures)
                .starts_with("failed claude (default, profile alt, profile work): "),
            "a request that only failed reports its failures, not an empty install"
        );
    }

    #[test]
    fn lifecycle_from_doctor_derives_state_only_from_decisive_checks() {
        use doctor::Status::{Fail, NotRun, Pass};

        // A named case: the doctor check statuses and the lifecycle they imply.
        type Case<'a> = (
            &'a str,
            &'a [(&'static str, doctor::Status)],
            LifecycleState,
        );

        let state = |installed, enabled, modified, stale_stage, stale_backup| LifecycleState {
            installed,
            enabled,
            modified,
            outdated: false,
            package_source_missing: false,
            package_source_error: None,
            stale_stage,
            stale_backup,
            provenance: None,
        };
        let cases: [Case<'_>; 5] = [
            (
                "checks that did not run report nothing",
                &[
                    ("plugin_ownership", NotRun),
                    ("asset_integrity", NotRun),
                    ("plugin_enabled", NotRun),
                    ("stale_stage", NotRun),
                    ("stale_backup", NotRun),
                ],
                state(false, false, false, false, false),
            ),
            (
                "a failed stale-stage check reports only the stale stage",
                &[("stale_stage", Fail), ("stale_backup", NotRun)],
                state(false, false, false, true, false),
            ),
            (
                "passed checks report an installed, enabled, clean plugin",
                &[
                    ("plugin_ownership", Pass),
                    ("asset_integrity", Pass),
                    ("plugin_enabled", Pass),
                    ("stale_stage", Pass),
                    ("stale_backup", Pass),
                ],
                state(true, true, false, false, false),
            ),
            (
                "an asset integrity check that did not run is not a modification",
                &[("plugin_ownership", Pass), ("asset_integrity", NotRun)],
                state(true, false, false, false, false),
            ),
            (
                "a failed asset integrity check of an owned plugin is a modification",
                &[("plugin_ownership", Pass), ("asset_integrity", Fail)],
                state(true, false, true, false, false),
            ),
        ];
        for (case, statuses, expected) in cases {
            assert_eq!(
                lifecycle_from_doctor(&doctor::Diagnosis {
                    report: doctor_report(statuses),
                    package_source_missing: false,
                    package_source_error: None,
                    provenance: None,
                }),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn bounded_path_resolution_uses_only_absolute_entries() {
        let (_guard, root) = temporary_directory("path-resolution");
        let relative = root.join("relative");
        let absolute = root.join("absolute");
        private_directory(&relative);
        private_directory(&absolute);
        fs::write(relative.join("hermes"), b"not selected").expect("relative candidate");
        fs::write(absolute.join("hermes"), b"selected").expect("absolute candidate");
        let path =
            std::env::join_paths([Path::new("relative"), absolute.as_path()]).expect("test PATH");
        assert_eq!(
            super::resolve_hermes_from_path(&path).expect("absolute candidate"),
            absolute.join("hermes")
        );
    }

    #[test]
    fn install_requires_policy_inputs_and_new_wildcards_need_confirmation() {
        let base = hermes_options();
        assert_eq!(
            super::install_policy(&base)
                .expect_err("missing access mode")
                .to_protocol_error()
                .code,
            "hermes_invalid_policy"
        );
        let wildcard = super::HermesOptions {
            access_mode: Some(AccessModeArg::Manage),
            allowed_hosts: vec!["*".to_owned()],
            ..base
        };
        assert_eq!(
            super::install_policy(&wildcard)
                .expect_err("new wildcard needs confirmation")
                .to_protocol_error()
                .code,
            "hermes_wildcard_confirmation_required"
        );
    }

    #[test]
    fn install_policy_uses_explicit_bounds_or_ceiling_defaults() {
        let explicit = super::install_policy(&super::HermesOptions {
            access_mode: Some(AccessModeArg::Manage),
            allowed_hosts: vec!["local".to_owned()],
            tool_timeout_ms: Some(MAX_TIMEOUT_MS / 2),
            request_timeout_ms: Some(MAX_TIMEOUT_MS / 4),
            max_output_bytes: Some(MAX_OUTPUT_BYTES / 2),
            max_screen_bytes: Some(MAX_SCREEN_BYTES / 2),
            max_concurrency: Some(MAX_CONCURRENCY / 2),
            ..hermes_options()
        })
        .expect("explicit policy bounds");
        assert_eq!(explicit.tool_timeout_ms(), MAX_TIMEOUT_MS / 2);
        assert_eq!(explicit.request_timeout_ms(), MAX_TIMEOUT_MS / 4);
        assert_eq!(explicit.max_output_bytes(), MAX_OUTPUT_BYTES / 2);
        assert_eq!(explicit.max_screen_bytes(), MAX_SCREEN_BYTES / 2);
        assert_eq!(explicit.max_concurrency(), MAX_CONCURRENCY / 2);

        let defaults = super::install_policy(&super::HermesOptions {
            access_mode: Some(AccessModeArg::Manage),
            allowed_hosts: vec!["local".to_owned()],
            ..hermes_options()
        })
        .expect("default policy bounds");
        assert_eq!(defaults.tool_timeout_ms(), MAX_TIMEOUT_MS);
        assert_eq!(defaults.request_timeout_ms(), DEFAULT_REQUEST_TIMEOUT_MS);
        assert_eq!(defaults.max_output_bytes(), MAX_OUTPUT_BYTES);
        assert_eq!(defaults.max_screen_bytes(), MAX_SCREEN_BYTES);
        assert_eq!(defaults.max_concurrency(), MAX_CONCURRENCY);
    }

    #[test]
    fn update_policy_inherits_or_replaces_bounds() {
        let existing = super::install_policy(&super::HermesOptions {
            access_mode: Some(AccessModeArg::Manage),
            allowed_hosts: vec!["local".to_owned()],
            tool_timeout_ms: Some(MAX_TIMEOUT_MS / 2),
            request_timeout_ms: Some(MAX_TIMEOUT_MS / 4),
            max_output_bytes: Some(MAX_OUTPUT_BYTES / 2),
            max_screen_bytes: Some(MAX_SCREEN_BYTES / 2),
            max_concurrency: Some(MAX_CONCURRENCY / 2),
            ..hermes_options()
        })
        .expect("existing policy");

        let inherited =
            super::update_policy(&hermes_options(), &existing).expect("inherited policy bounds");
        assert_eq!(inherited.tool_timeout_ms(), existing.tool_timeout_ms());
        assert_eq!(
            inherited.request_timeout_ms(),
            existing.request_timeout_ms()
        );
        assert_eq!(inherited.max_output_bytes(), existing.max_output_bytes());
        assert_eq!(inherited.max_screen_bytes(), existing.max_screen_bytes());
        assert_eq!(inherited.max_concurrency(), existing.max_concurrency());

        let replaced = super::update_policy(
            &super::HermesOptions {
                tool_timeout_ms: Some(MAX_TIMEOUT_MS / 4),
                request_timeout_ms: Some(MAX_TIMEOUT_MS / 8),
                max_output_bytes: Some(MAX_OUTPUT_BYTES / 4),
                max_screen_bytes: Some(MAX_SCREEN_BYTES / 4),
                max_concurrency: Some(MAX_CONCURRENCY / 4),
                ..hermes_options()
            },
            &existing,
        )
        .expect("replacement policy bounds");
        assert_eq!(replaced.tool_timeout_ms(), MAX_TIMEOUT_MS / 4);
        assert_eq!(replaced.request_timeout_ms(), MAX_TIMEOUT_MS / 8);
        assert_eq!(replaced.max_output_bytes(), MAX_OUTPUT_BYTES / 4);
        assert_eq!(replaced.max_screen_bytes(), MAX_SCREEN_BYTES / 4);
        assert_eq!(replaced.max_concurrency(), MAX_CONCURRENCY / 4);
    }

    #[test]
    fn update_policy_refreshes_the_supported_protocol_range() {
        let versions = protocol::CURRENT_PROTOCOL_VERSIONS;
        let current_min = i32::try_from(versions.minimum().get()).expect("protocol minimum");
        let current_max = i32::try_from(versions.maximum().get()).expect("protocol maximum");
        let old_version = current_min.checked_sub(1).expect("older protocol version");
        let existing = Policy::new(PolicyInput {
            pohunek_cli: std::env::current_exe().expect("test executable"),
            protocol_min: old_version,
            protocol_max: old_version,
            access_mode: AccessMode::Manage,
            allowed_hosts: vec!["local".to_owned()],
            tool_timeout_ms: MAX_TIMEOUT_MS / 2,
            request_timeout_ms: MAX_TIMEOUT_MS / 4,
            max_output_bytes: MAX_OUTPUT_BYTES / 2,
            max_screen_bytes: MAX_SCREEN_BYTES / 2,
            max_concurrency: MAX_CONCURRENCY / 2,
            wildcard_confirmation: WildcardConfirmation::new(false),
        })
        .expect("old installed policy");

        let updated = super::update_policy(&hermes_options(), &existing)
            .expect("policy with refreshed protocol range");

        assert_eq!(updated.protocol_min(), current_min);
        assert_eq!(updated.protocol_max(), current_max);
        assert_eq!(updated.tool_timeout_ms(), existing.tool_timeout_ms());
    }

    #[test]
    fn every_hermes_action_requires_an_explicit_target_and_rejects_irrelevant_flags() {
        let no_target = hermes_options();
        for action in [
            super::HermesAction::Install,
            super::HermesAction::Status,
            super::HermesAction::Doctor,
            super::HermesAction::Update,
            super::HermesAction::Uninstall,
        ] {
            assert_eq!(
                no_target
                    .validate_for_action(action)
                    .expect_err("explicit target required")
                    .to_protocol_error()
                    .code,
                "integration_hermes_usage"
            );
        }
        let status_with_policy_flag = super::HermesOptions {
            profile: Some("default".to_owned()),
            access_mode: Some(AccessModeArg::Manage),
            ..no_target
        };
        assert_eq!(
            status_with_policy_flag
                .validate_for_action(super::HermesAction::Status)
                .expect_err("status cannot replace policy")
                .to_protocol_error()
                .code,
            "integration_hermes_usage"
        );

        for options in [
            super::HermesOptions {
                profile: Some("default".to_owned()),
                tool_timeout_ms: Some(MAX_TIMEOUT_MS),
                ..hermes_options()
            },
            super::HermesOptions {
                profile: Some("default".to_owned()),
                max_output_bytes: Some(MAX_OUTPUT_BYTES),
                ..hermes_options()
            },
            super::HermesOptions {
                profile: Some("default".to_owned()),
                max_screen_bytes: Some(MAX_SCREEN_BYTES),
                ..hermes_options()
            },
            super::HermesOptions {
                profile: Some("default".to_owned()),
                max_concurrency: Some(MAX_CONCURRENCY),
                ..hermes_options()
            },
        ] {
            assert!(options.is_explicit());
            for action in [
                super::HermesAction::Status,
                super::HermesAction::Doctor,
                super::HermesAction::Uninstall,
            ] {
                assert_eq!(
                    options
                        .validate_for_action(action)
                        .expect_err("policy bound is invalid for read/remove action")
                        .to_protocol_error()
                        .code,
                    "integration_hermes_usage"
                );
            }
        }
    }

    #[test]
    fn update_preserves_a_confirmed_wildcard_without_reconfirming_it() {
        let existing = super::install_policy(&super::HermesOptions {
            access_mode: Some(AccessModeArg::Manage),
            allowed_hosts: vec!["*".to_owned()],
            confirm_wildcard: true,
            ..hermes_options()
        })
        .expect("confirmed stored wildcard policy");
        let updated = super::update_policy(
            &super::HermesOptions {
                access_mode: Some(AccessModeArg::Full),
                ..hermes_options()
            },
            &existing,
        )
        .expect("stored wildcard is preserved");
        assert_eq!(
            updated.access_mode(),
            crate::hermes_integration::policy::AccessMode::Full
        );
        assert_eq!(updated.allowed_hosts().collect::<Vec<_>>(), ["*"]);
    }

    #[test]
    fn hermes_output_is_json_enveloped_and_never_includes_a_custom_home_path() {
        let output = super::HermesResult {
            action: "status",
            target_kind: "custom_home",
            target_label: "custom".to_owned(),
            installed: true,
            enabled: true,
            modified: false,
            outdated: false,
            package_source_missing: false,
            package_source_error: None,
            stale_stage: false,
            stale_backup: false,
            access_mode: None,
            allowed_host_count: None,
            doctor: None,
            provenance: None,
        };
        let human = super::render_hermes_human(&output);
        assert!(human.contains("custom_home custom"));
        assert!(!human.contains("/private/"));
        let json = crate::commands::render_json(&output).expect("JSON result");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse JSON result");
        assert_eq!(value["ok"]["action"], "status");
        assert!(!json.contains("/private/"));
    }

    #[test]
    fn doctor_human_output_marks_severity_code_and_fix() {
        use protocol::{
            IntegrationAgentDoctor, IntegrationAgentStatus, IntegrationDoctorResult,
            IntegrationFinding, IntegrationFindingCode, IntegrationFindingSeverity,
            IntegrationRecovery,
        };

        let status = IntegrationAgentStatus {
            skill: None,
            home: None,
            agent: RuntimeRef::codex(),
            available: true,
            expected_asset_paths: vec![],
            present_asset_paths: vec![],
            registration_paths: vec![],
            installed_version: None,
            expected_version: protocol::EXPECTED_INTEGRATION_VERSION,
            state: protocol::IntegrationInstallState::Outdated,
            recovery: IntegrationRecovery::Reinstall,
            warnings: vec![],
        };
        let result = IntegrationDoctorResult {
            home_selectors: false,
            ok: false,
            agents: vec![IntegrationAgentDoctor {
                home: None,
                agent: RuntimeRef::codex(),
                ok: false,
                status: Some(status),
                findings: vec![
                    IntegrationFinding {
                        code: IntegrationFindingCode::HookRuntimeMacosShim,
                        severity: IntegrationFindingSeverity::Error,
                        summary: "stub only".to_owned(),
                        remediation: Some("run `xcode-select --install`".to_owned()),
                    },
                    IntegrationFinding {
                        code: IntegrationFindingCode::AgentNotInstalled,
                        severity: IntegrationFindingSeverity::Info,
                        summary: "absent".to_owned(),
                        remediation: None,
                    },
                ],
            }],
        };

        assert_eq!(
            render_doctor_human(&result),
            "codex: needs attention\n  [error] hook_runtime_macos_shim: stub only\n    fix: run `xcode-select --install`\n  [info] agent_not_installed: absent\n"
        );
    }
    /// Plans the Hermes reinstall of `home`'s default root with `marker`
    /// written into its plugin root or not.
    fn plan_default_home(home: &Path, state_dir: &Path, with_marker: bool) -> super::HermesPlan {
        let root = home.join(".hermes");
        let target = super::resolve_hermes_selection(
            home,
            crate::hermes_integration::target::TargetSelection::CustomHome(root.clone()),
        )
        .expect("resolve the default Hermes home");
        if with_marker {
            fs::create_dir_all(target.plugin_root()).expect("plugin root");
            fs::write(
                target
                    .plugin_root()
                    .join(crate::hermes_integration::assets::MARKER_NAME),
                b"{}",
            )
            .expect("marker");
        }
        super::plan_hermes_home(
            "hermes".to_owned(),
            &format!("--hermes-home {}", root.display()),
            crate::hermes_integration::target::TargetSelection::CustomHome(root),
            home,
            state_dir,
        )
    }

    #[test]
    fn a_hermes_home_with_the_pohunek_marker_is_planned_for_an_update() {
        let temp = pohunek_test_support::tempdir().expect("temporary home");
        let state_dir = temp.path().join("state").join("pohunek");
        let plan = plan_default_home(temp.path(), &state_dir, true);
        let super::HermesPlan::Update(update) = plan else {
            panic!("a marked home is updated, not reported: {plan:?}");
        };
        assert!(update.target.plugin_root().starts_with(temp.path()));
        assert!(update.policy_path.starts_with(&state_dir));
    }

    #[test]
    fn a_hermes_home_without_the_marker_is_a_gap_that_names_the_install_command() {
        let temp = pohunek_test_support::tempdir().expect("temporary home");
        let state_dir = temp.path().join("state").join("pohunek");
        fs::create_dir_all(temp.path().join(".hermes").join("profiles").join("work"))
            .expect("profile");
        let plan = plan_default_home(temp.path(), &state_dir, false);
        let super::HermesPlan::Done(result) = plan else {
            panic!("an unmarked home is never written: {plan:?}");
        };
        assert_eq!(result.status, "gap");
        let detail = result.detail.expect("gap detail");
        assert!(
            detail.contains(&format!(
                "`pohunek integration install --agent hermes --hermes-home {} ",
                temp.path().join(".hermes").display()
            )),
            "{detail}"
        );
        assert!(!temp
            .path()
            .join(".hermes")
            .join(".pohunek-owned.json")
            .exists());
    }

    #[test]
    fn the_reinstall_reads_only_the_homes_it_is_given() {
        let temp = pohunek_test_support::tempdir().expect("temporary home");
        let profiles = temp.path().join(".hermes").join("profiles");
        fs::create_dir_all(profiles.join("work")).expect("profile");
        fs::write(profiles.join("not-a-dir"), b"x").expect("file");
        assert_eq!(
            super::hermes_profile_names(&profiles).expect("list profiles"),
            ["work"]
        );
    }
}
