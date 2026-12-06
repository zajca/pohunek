//! The Codex launch-hook handler.
//!
//! Pohunek registers nothing in the Codex config home: every launch gets two
//! session-private reporter scripts through the launch-input seam (see
//! [`super::launch_input`]) and one `-c hooks=<inline table>` override that
//! registers the managed hooks against those private paths. The override forms
//! Codex's own `SessionFlags` config layer, which Codex discovers beside the
//! user's `hooks.json` and `config.toml` hooks, so a user hook keeps running
//! next to the managed ones and nothing is written under the config home.
//!
//! A hook that is not managed must be trusted before Codex runs it. The same
//! override therefore carries the trust record of every managed hook under
//! `hooks.state`, keyed `/<session-flags>/config.toml:<event>:0:0`, which is
//! the key Codex derives for a hook of the `SessionFlags` layer. The user's
//! own `hooks.state` records are never touched, and
//! `--dangerously-bypass-hook-trust` is never used: it would also run the
//! untrusted `.codex/hooks.json` of a cloned repository. No `notify` override
//! is injected, because `-c notify` would replace the user's own array.
//!
//! While the config home still registers the hooks of a v1 install, the
//! launch does not inject, because an identical handler command in two hook
//! sources is never deduplicated (the registered commands name different
//! paths) and the agent would then fire every event twice. The launch carries
//! a session warning instead, and the doctor reports `legacy_hooks_installed`;
//! both name `pohunek integration uninstall --agent codex` as the remedy.
//! Nothing is uninstalled automatically. The launch still passes
//! `--no-daemon`, which keeps a session's app-server a child of its own TUI.
//!
//! `integration install` and `status` only inspect: the staged update changes
//! nothing, so `--skill` still installs the agent skill into the config home.
//! `uninstall` delegates to the v1 uninstall, which removes only the entries,
//! assets and trust records the v1 install owns.

use std::path::{Path, PathBuf};

use pohunek_worker_protocol::HookAction;
use protocol::{
    ErrorClass, IntegrationAgentStatus, IntegrationInstallState, IntegrationRecovery,
    IntegrationUninstallReport, ProtocolError, RuntimeRef, EXPECTED_INTEGRATION_VERSION,
};
use serde_json::Value;
use toml_edit::{DocumentMut, Item};

use super::handler::{AssetManifest, DaemonHandler, StagedUpdate};
use super::launch_input::{
    FileKind, LaunchContributor, LaunchInput, LaunchInputContext, PrivateFile,
};
use super::{model_request, InstallPaths, StatusAgent, HOOK_TIMEOUT_SECS, UNRESOLVED_HOME_WARNING};
use crate::integration::commit::StepGate;

/// Registry id of the handler.
pub(super) const HANDLER_ID: &str = "codex-launch-hook-v1";

/// The install-delivery handler whose package versions may stay retained
/// beside this one's: both speak the same hook schema, and a launch injects
/// nothing while that handler's hooks are registered, so a session of either
/// version reports exactly once.
pub(super) const COEXISTING_HANDLER_ID: &str = "codex-hook-v1";

/// Runtime id the handler reports for.
const RUNTIME_ID: &str = "codex";

/// Name of the per-session state reporter script below the launch-input
/// prefix.
const STATE_FILE: &str = "codex-state.sh";

/// Name of the per-session notification script below the launch-input prefix.
const NOTIFY_FILE: &str = "codex-notify.sh";

/// The `-c` spellings the launch uses to pass the hook registration, and the
/// ones a profile argument may already use.
const CONFIG_FLAGS: [&str; 2] = ["-c", "--config"];

/// The config key the launch sets, and the namespace below it a profile may
/// not set either.
const HOOKS_KEY: &str = "hooks";

/// The source path Codex derives trust keys from for the hooks of its
/// `SessionFlags` layer.
const SESSION_FLAGS_SOURCE: &str = "/<session-flags>/config.toml";

/// Start of the status warning that names a still-registered v1 install.
///
/// The doctor classifies warnings by their exact start, so the text after the
/// prefix never takes part in classification, and the session warning
/// dispatcher looks for this prefix only.
pub(crate) const LEGACY_HOOKS_WARNING_PREFIX: &str =
    "the installed Codex hook scripts are still registered in hooks.json";

/// Start of the status warning that names the user's own `features.hooks =
/// false`.
///
/// Same classification contract as [`LEGACY_HOOKS_WARNING_PREFIX`].
pub(crate) const HOOKS_DISABLED_WARNING_PREFIX: &str = "the user's Codex config turns hooks off";

/// Start of the status warning of a `hooks.json` or `config.toml` the bounded
/// inspection cannot read or parse.
///
/// Same classification contract as [`LEGACY_HOOKS_WARNING_PREFIX`].
pub(crate) const UNINSPECTED_WARNING_PREFIX: &str = "the Codex config could not be inspected";

/// What the bounded inspection of the launch's config home found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HomeInspection {
    /// The home is absent, or `hooks.json` registers none of the owned
    /// commands and no `features.hooks = false` is set.
    Clean,
    /// `hooks.json` still registers a command of the v1 install.
    LegacyRegistered,
    /// The user's config sets `features.hooks = false`, so no hook reports.
    HooksDisabled,
    /// Both of the above.
    LegacyRegisteredAndDisabled,
    /// The inspection could not decide: the home is not safely readable, or a
    /// file does not parse.
    Undecided(String),
}

impl HomeInspection {
    /// Whether a v1 install is still registered.
    fn legacy_registered(&self) -> bool {
        matches!(
            self,
            HomeInspection::LegacyRegistered | HomeInspection::LegacyRegisteredAndDisabled
        )
    }

    /// Whether the user's config turns every hook off.
    fn hooks_disabled(&self) -> bool {
        matches!(
            self,
            HomeInspection::HooksDisabled | HomeInspection::LegacyRegisteredAndDisabled
        )
    }

    /// The status warnings of this inspection, in report order.
    fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.legacy_registered() {
            warnings.push(format!(
                "{LEGACY_HOOKS_WARNING_PREFIX}, so the launch does not inject hooks and the installed ones are used instead until they are uninstalled"
            ));
        }
        if self.hooks_disabled() {
            warnings.push(format!(
                "{HOOKS_DISABLED_WARNING_PREFIX} (`features.hooks = false` in config.toml), so the hooks report nothing until the user removes the key"
            ));
        }
        warnings
    }
}

/// The Codex launch-hook handler and its launch contributor.
#[derive(Debug)]
pub(super) struct CodexLaunchHook;

/// The registered instance.
pub(super) static CODEX_LAUNCH_HOOK: CodexLaunchHook = CodexLaunchHook;

impl LaunchContributor for CodexLaunchHook {
    fn contribute(&self, ctx: &LaunchInputContext<'_>) -> Result<LaunchInput, ProtocolError> {
        refuse_conflicting_args(ctx.args)?;
        let no_daemon = super::provider_handlers::no_daemon_args(ctx.args);
        let inspection = ctx.config_home.map_or(HomeInspection::Clean, inspect_home);
        if inspection.legacy_registered() {
            // The v1 hooks are used instead; injection would fire every event
            // twice.
            return Ok(LaunchInput {
                root_args: no_daemon,
                ..LaunchInput::default()
            });
        }
        // An undecided inspection cannot rule out a v1 registration in a file
        // Codex still reads, so it injects only while no v1 script is left in
        // the home: without one, a registration it cannot see would run
        // nothing, and a launch without hooks would report nothing. The launch
        // carries the status warning that names the file either way.
        if let (HomeInspection::Undecided(_), Some(home)) = (&inspection, ctx.config_home) {
            if !legacy_scripts(home).is_empty() {
                return Ok(LaunchInput {
                    root_args: no_daemon,
                    ..LaunchInput::default()
                });
            }
        }
        let state_path = ctx.file_path(STATE_FILE);
        let notify_path = ctx.file_path(NOTIFY_FILE);
        let registration = hooks_override(&state_path, &notify_path)?;
        let mut root_args = no_daemon;
        root_args.extend([CONFIG_FLAGS[0].to_owned(), registration]);
        Ok(LaunchInput {
            root_args,
            files: vec![
                PrivateFile {
                    name: STATE_FILE.to_owned(),
                    bytes: super::CODEX_HOOK_ASSET.as_bytes().to_vec(),
                    kind: FileKind::Executable,
                },
                PrivateFile {
                    name: NOTIFY_FILE.to_owned(),
                    bytes: super::CODEX_NOTIFY_HOOK_ASSET.as_bytes().to_vec(),
                    kind: FileKind::Executable,
                },
            ],
            ..LaunchInput::default()
        })
    }
}

/// `integration_launch_arg_conflict` for an argument that already sets a key
/// the launch hook injection needs to set itself.
fn arg_conflict(arg: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        super::muse::ARG_CONFLICT_CODE,
        format!("the launch arguments already set {arg:?}, which the launch hook injection needs to set itself"),
        Some(format!(
            "remove the `{HOOKS_KEY}` override from the runtime or profile arguments; put the hooks into the user's hooks.json or config.toml instead"
        )),
    )
}

/// Whether the `-c` value `value` sets the `hooks` key or a key below it.
///
/// The key is what precedes the first `=`, trimmed, because Codex accepts
/// `-c 'hooks = {...}'` as well.
fn sets_hooks_key(value: &str) -> bool {
    let key = value.split_once('=').map_or(value, |(key, _)| key).trim();
    key == HOOKS_KEY
        || key
            .strip_prefix(HOOKS_KEY)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Refuses arguments that already set the `hooks` key through `-c` or
/// `--config`, in the pair, joined (`--config=`, `-c<value>`) and
/// `hooks`-prefixed forms.
///
/// Only the `hooks` key matches, so every other `-c` override stays passable.
fn refuse_conflicting_args(args: &[String]) -> Result<(), ProtocolError> {
    let mut previous_is_flag = false;
    for arg in args {
        let conflicting = if previous_is_flag {
            sets_hooks_key(arg)
        } else if let Some(value) = arg.strip_prefix("--config=") {
            sets_hooks_key(value)
        } else if let Some(value) = arg.strip_prefix("-c") {
            // Clap reads `-c=<value>` and `-c<value>` alike.
            let value = value.strip_prefix('=').unwrap_or(value);
            !value.is_empty() && !value.starts_with('-') && sets_hooks_key(value)
        } else {
            false
        };
        if conflicting {
            return Err(arg_conflict(arg));
        }
        previous_is_flag = CONFIG_FLAGS.contains(&arg.as_str());
    }
    Ok(())
}

/// Builds the `hooks=<inline table>` override for the private scripts at
/// `state_path` and `notify_path`.
///
/// Each handler and its trust hash derive from the same managed-hook value, so
/// the registered handler and the hash Codex recomputes for it cannot drift
/// apart: a hash that differs from Codex's would leave the hook silently
/// untrusted. Every managed event holds exactly one group with one handler, so
/// each trust key ends in `:0:0`.
fn hooks_override(state_path: &Path, notify_path: &Path) -> Result<String, ProtocolError> {
    let invalid = |detail: String| {
        ProtocolError::new(
            ErrorClass::Runtime,
            "integration_settings_invalid",
            format!("failed to render the Codex hook registration: {detail}"),
            None,
        )
    };
    let mut hooks = toml::Table::new();
    let mut state = toml::Table::new();
    for managed in super::codex_managed_hooks(state_path, notify_path) {
        let handler = toml::Value::try_from(model_request::command_handler(
            managed.event,
            &managed.command,
        ))
        .map_err(|error| invalid(error.to_string()))?;
        let mut group = toml::Table::new();
        group.insert(String::from("hooks"), toml::Value::Array(vec![handler]));
        hooks.insert(
            managed.event.to_owned(),
            toml::Value::Array(vec![toml::Value::Table(group)]),
        );
        let trusted_hash = super::codex_command_hook_trusted_hash(
            managed.trust_event,
            &managed.command,
            HOOK_TIMEOUT_SECS,
            None,
        )?;
        let mut record = toml::Table::new();
        record.insert(
            String::from("trusted_hash"),
            toml::Value::String(trusted_hash),
        );
        state.insert(
            format!("{SESSION_FLAGS_SOURCE}:{}:0:0", managed.trust_event),
            toml::Value::Table(record),
        );
    }
    hooks.insert(String::from("state"), toml::Value::Table(state));
    Ok(format!("{HOOKS_KEY}={}", toml::Value::Table(hooks)))
}

/// Inspects `hooks.json` and `config.toml` of `home` for a still-registered v1
/// install and the user's own hook switch.
///
/// A home that does not exist has no registration, so a fresh host injects
/// without one. The reads are otherwise bounded and trusted: each file is
/// opened without following symlinks, and ownership, type and mode are
/// checked before it is read.
fn inspect_home(home: &Path) -> HomeInspection {
    match std::fs::symlink_metadata(home) {
        // A fresh host has no config home yet; nothing can be registered.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return HomeInspection::Clean;
        }
        Err(error) => {
            return HomeInspection::Undecided(format!("could not be inspected: {error}"));
        }
        Ok(_) => {}
    }
    let directory = match super::TrustedDir::open(home, "Codex config directory") {
        Ok(directory) => directory,
        Err(error) => return HomeInspection::Undecided(error.msg),
    };
    let hooks_file = match directory.read_optional("hooks.json", "Codex hooks.json") {
        Ok(file) => file,
        Err(error) => return HomeInspection::Undecided(error.msg),
    };
    let legacy = match hooks_file {
        None => false,
        Some(file) => {
            let path = home.join("hooks.json");
            match super::parse_json_object_or_empty(Some(&file.content), &path) {
                Ok(registration) => registered_commands(&registration, home),
                Err(error) => return HomeInspection::Undecided(error.msg),
            }
        }
    };
    let config_file = match directory.read_optional("config.toml", "Codex config.toml") {
        Ok(file) => file,
        Err(error) => return HomeInspection::Undecided(error.msg),
    };
    let disabled = match config_file {
        None => false,
        Some(file) => match file.content.parse::<DocumentMut>() {
            Ok(document) => hooks_switched_off(&document),
            Err(error) => {
                return HomeInspection::Undecided(format!(
                    "{}: invalid TOML in Codex config.toml: {}",
                    home.join("config.toml").display(),
                    super::toml_error_summary(&file.content, &error)
                ))
            }
        },
    };
    match (legacy, disabled) {
        (false, false) => HomeInspection::Clean,
        (true, false) => HomeInspection::LegacyRegistered,
        (false, true) => HomeInspection::HooksDisabled,
        (true, true) => HomeInspection::LegacyRegisteredAndDisabled,
    }
}

/// Whether `document` sets `features.hooks` to an explicit `false`.
///
/// Codex runs hooks by default, so only an explicit `false` turns them off;
/// an absent key is the normal state of a launch-injected host.
fn hooks_switched_off(document: &DocumentMut) -> bool {
    document
        .as_table()
        .get("features")
        .and_then(Item::as_table_like)
        .and_then(|features| features.get("hooks"))
        .and_then(Item::as_bool)
        == Some(false)
}

/// Whether any hook command in the `hooks.json` document `registration` is
/// one the v1 installer owns for `home`.
///
/// The owned set is the one `integration uninstall` removes, so whatever keeps
/// the launch from injecting is exactly what the named remedy takes away.
fn registered_commands(registration: &Value, home: &Path) -> bool {
    let Some(hooks) = registration.get("hooks").and_then(Value::as_object) else {
        return false;
    };
    let state_path =
        super::managed_hook_path(home, StatusAgent::Codex, super::STATE_HOOK_INSTALL_NAME);
    let notify_path =
        super::managed_hook_path(home, StatusAgent::Codex, super::NOTIFY_HOOK_INSTALL_NAME);
    let mut owned = model_request::codex_state_hook_commands(&state_path);
    owned.extend(super::codex_notify_hook_commands(&notify_path));
    hooks
        .values()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|entry| entry.get("hooks").and_then(Value::as_array))
        .flatten()
        .any(|hook| super::is_owned_command(hook, &owned))
}

/// The reporter scripts a v1 install left in `home`, registered or not.
///
/// The launch ignores them; status lists them so the upgrade planner and the
/// operator still see a home that holds hooks `integration uninstall` removes.
fn legacy_scripts(home: &Path) -> Vec<String> {
    [
        super::STATE_HOOK_INSTALL_NAME,
        super::NOTIFY_HOOK_INSTALL_NAME,
    ]
    .into_iter()
    .map(|name| super::managed_hook_path(home, StatusAgent::Codex, name))
    .filter(|path| std::fs::symlink_metadata(path).is_ok())
    .map(|path| super::path_text(&path))
    .collect()
}

/// A staged update that changes nothing: the hooks are injected per launch.
#[derive(Debug)]
struct StagedCodexLaunch {
    manifest: AssetManifest,
}

impl StagedUpdate for StagedCodexLaunch {
    fn manifest(&self) -> &AssetManifest {
        &self.manifest
    }

    fn activate(self: Box<Self>, _gate: StepGate<'_>) -> Result<InstallPaths, ProtocolError> {
        Ok(InstallPaths {
            hook_path: PathBuf::new(),
            config_paths: Vec::new(),
            cleanup_incomplete: Vec::new(),
        })
    }
}

impl DaemonHandler for CodexLaunchHook {
    fn id(&self) -> &'static str {
        HANDLER_ID
    }

    fn reported_actions(&self) -> &'static [HookAction] {
        super::CODEX_REPORTED_ACTIONS
    }

    fn quarantine_subdirs(&self) -> &'static [&'static str] {
        &[]
    }

    fn inspect_provider(&self, home: Result<&Path, &ProtocolError>) -> IntegrationAgentStatus {
        let agent = RuntimeRef::from_wire(RUNTIME_ID);
        let status = |available, state, recovery, warnings: Vec<String>| IntegrationAgentStatus {
            skill: None,
            agent: agent.clone(),
            available,
            expected_asset_paths: Vec::new(),
            present_asset_paths: Vec::new(),
            registration_paths: Vec::new(),
            installed_version: None,
            expected_version: EXPECTED_INTEGRATION_VERSION,
            state,
            recovery,
            warnings,
            home: None,
        };
        let dir = match home {
            Ok(dir) => dir,
            Err(error) => {
                let detail = match &error.recover {
                    Some(recover) => format!("({}; {recover})", error.code),
                    None => format!("({})", error.code),
                };
                // The injection does not read the home, but the legacy
                // inspection needs it; without it a still-registered v1
                // install cannot be ruled out.
                return status(
                    true,
                    IntegrationInstallState::Outdated,
                    IntegrationRecovery::RepairConfiguration,
                    vec![format!("{UNRESOLVED_HOME_WARNING} {detail}")],
                );
            }
        };
        match inspect_home(dir) {
            inspection @ (HomeInspection::Clean
            | HomeInspection::LegacyRegistered
            | HomeInspection::HooksDisabled
            | HomeInspection::LegacyRegisteredAndDisabled) => {
                // A still-registered v1 install and a user-disabled hook
                // switch are choices to undo, not failures: the status stays
                // current and the warnings name the undo. Only a v1
                // registration names `hooks.json`, which tells the upgrade
                // planner that the home still holds installed hooks.
                let mut report = status(
                    true,
                    IntegrationInstallState::Current,
                    IntegrationRecovery::None,
                    inspection.warnings(),
                );
                if inspection.legacy_registered() {
                    report.registration_paths = vec![super::path_text(&dir.join("hooks.json"))];
                }
                report.present_asset_paths = legacy_scripts(dir);
                report
            }
            HomeInspection::Undecided(detail) => {
                let leftovers = legacy_scripts(dir);
                let consequence = if leftovers.is_empty() {
                    "so the launch injects its hooks"
                } else {
                    "and an earlier install left its scripts in the home, so the launch does not inject hooks"
                };
                let mut report = status(
                    true,
                    IntegrationInstallState::Outdated,
                    IntegrationRecovery::RepairConfiguration,
                    vec![format!(
                        "{UNINSPECTED_WARNING_PREFIX} ({detail}), {consequence}"
                    )],
                );
                report.present_asset_paths = leftovers;
                report
            }
        }
    }

    fn stage(&self, dir: &Path) -> Result<Box<dyn StagedUpdate>, ProtocolError> {
        super::validate_config_dir(dir.to_path_buf(), "Codex config directory")?;
        if super::config_path_kind(dir) == super::ConfigPath::Symlink {
            return Err(super::config_dir_is_symlink(dir));
        }
        if !dir.is_dir() {
            return Err(super::config_dir_missing(StatusAgent::Codex, dir));
        }
        Ok(Box::new(StagedCodexLaunch {
            manifest: AssetManifest {
                version: EXPECTED_INTEGRATION_VERSION,
                active_version: None,
                actions: super::CODEX_REPORTED_ACTIONS.to_vec(),
            },
        }))
    }

    fn uninstall(
        &self,
        runtime: &RuntimeRef,
        dir: &Path,
    ) -> Result<IntegrationUninstallReport, ProtocolError> {
        let mut report = super::uninstall::uninstall_codex(dir)?;
        report.agent = runtime.clone();
        Ok(report)
    }

    fn injects_hooks_at_launch(&self) -> bool {
        true
    }

    fn launch_contributor(&self) -> Option<&'static dyn LaunchContributor> {
        Some(&CODEX_LAUNCH_HOOK)
    }
}
