//! The Claude launch-hook handler.
//!
//! Pohunek registers nothing in the Claude config home: every launch gets
//! three session-private files through the launch-input seam (see
//! [`super::launch_input`]), the two reporter scripts of the v1 install and a
//! `claude-hooks.json` document that registers the same eight hooks against
//! those private paths, and the launch arguments
//! `--settings {file:claude-hooks.json}`. Claude merges those hook entries
//! with the ones in the user's `settings.json`, so a user hook keeps running
//! beside the managed ones and nothing is written under the config home.
//!
//! While the config home still registers the hooks of a v1 install, the
//! launch does not inject, because an identical handler command in two
//! settings files is never deduplicated (the registered commands name
//! different paths) and the agent would then fire every event twice. The
//! launch instead carries a session warning, and the doctor reports
//! `legacy_hooks_installed`; both name
//! `pohunek integration uninstall --agent claude` as the remedy. Nothing is
//! uninstalled automatically.
//!
//! `integration install` and `status` only inspect: the staged update changes
//! nothing, so `--skill` still installs the agent skill into the config home.
//! `uninstall` delegates to the v1 uninstall, which removes only the entries
//! and assets the v1 install owns.

use std::path::{Path, PathBuf};

use pohunek_worker_protocol::HookAction;
use protocol::{
    ErrorClass, IntegrationAgentStatus, IntegrationInstallState, IntegrationRecovery,
    IntegrationUninstallReport, ProtocolError, RuntimeRef, EXPECTED_INTEGRATION_VERSION,
};
use serde_json::{Map, Value};

use super::handler::{AssetManifest, DaemonHandler, StagedUpdate};
use super::launch_input::{
    FileKind, LaunchContributor, LaunchInput, LaunchInputContext, PrivateFile,
};
use super::{InstallPaths, StatusAgent, UNRESOLVED_HOME_WARNING};
use crate::integration::commit::StepGate;

/// Registry id of the handler.
pub(super) const HANDLER_ID: &str = "claude-launch-hook-v1";

/// The install-delivery handler whose package versions may stay retained
/// beside this one's: both speak the same hook schema, and a launch injects
/// nothing while that handler's hooks are registered, so a session of either
/// version reports exactly once.
pub(super) const COEXISTING_HANDLER_ID: &str = "claude-hook-v1";

/// Runtime id the handler reports for.
const RUNTIME_ID: &str = "claude";

/// Name of the per-session state reporter script below the launch-input
/// prefix.
const STATE_FILE: &str = "claude-state.sh";

/// Name of the per-session notification script below the launch-input prefix.
const NOTIFY_FILE: &str = "claude-notify.sh";

/// Name of the per-session hook registration document below the launch-input
/// prefix.
const SETTINGS_FILE: &str = "claude-hooks.json";

/// The argument the launch uses to load the private registration document.
const SETTINGS_FLAG: &str = "--settings";

/// Start of the status warning that names a still-registered v1 install.
///
/// The doctor classifies warnings by their exact start, so the text after the
/// prefix never takes part in classification, and the session warning
/// dispatcher looks for this prefix only.
pub(crate) const LEGACY_HOOKS_WARNING_PREFIX: &str =
    "the installed Claude hook scripts are still registered in settings.json";

/// Start of the status warning that names the user's own `disableAllHooks`.
///
/// Same classification contract as [`LEGACY_HOOKS_WARNING_PREFIX`].
pub(crate) const HOOKS_DISABLED_WARNING_PREFIX: &str =
    "the user's Claude settings disable all hooks";

/// Start of the status warning of a `settings.json` the bounded inspection
/// cannot read or parse.
///
/// Same classification contract as [`LEGACY_HOOKS_WARNING_PREFIX`].
pub(crate) const UNINSPECTED_WARNING_PREFIX: &str = "the Claude settings could not be inspected";

/// The key in the user's `settings.json` that turns every hook off.
const DISABLE_ALL_HOOKS_KEY: &str = "disableAllHooks";

/// What the bounded inspection of the launch's config home found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HomeInspection {
    /// `settings.json` exists (or the home is absent) and registers none of
    /// the owned commands, and no `disableAllHooks` is set.
    Clean,
    /// `settings.json` still registers a command of the v1 install.
    LegacyRegistered,
    /// The user's settings set `disableAllHooks`, so no hook reports.
    HooksDisabled,
    /// Both of the above.
    LegacyRegisteredAndDisabled,
    /// The inspection could not decide: the home is not safely readable, the
    /// settings file is not safely readable, or it does not parse.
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

    /// Whether the user's settings disable every hook.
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
                "{HOOKS_DISABLED_WARNING_PREFIX} (`{DISABLE_ALL_HOOKS_KEY}` in settings.json), so the hooks report nothing until the user removes the key"
            ));
        }
        warnings
    }
}

/// The Claude launch-hook handler and its launch contributor.
#[derive(Debug)]
pub(super) struct ClaudeLaunchHook;

/// The registered instance.
pub(super) static CLAUDE_LAUNCH_HOOK: ClaudeLaunchHook = ClaudeLaunchHook;

impl LaunchContributor for ClaudeLaunchHook {
    fn contribute(&self, ctx: &LaunchInputContext<'_>) -> Result<LaunchInput, ProtocolError> {
        refuse_conflicting_args(ctx.args)?;
        let inspection = ctx.config_home.map_or(HomeInspection::Clean, inspect_home);
        if inspection.legacy_registered() {
            // The v1 hooks are used instead; injection would fire every event
            // twice.
            return Ok(LaunchInput::default());
        }
        // An undecided inspection cannot rule out a v1 registration in a file
        // Claude still reads, so it injects only while no v1 script is left
        // in the home: without one, a registration it cannot see would run
        // nothing, and a launch without hooks would report nothing. The launch
        // carries the status warning that names the file either way.
        if let (HomeInspection::Undecided(_), Some(home)) = (&inspection, ctx.config_home) {
            if !legacy_scripts(home).is_empty() {
                return Ok(LaunchInput::default());
            }
        }
        let state_path = ctx.file_path(STATE_FILE);
        let notify_path = ctx.file_path(NOTIFY_FILE);
        let document = hooks_document(&state_path, &notify_path)?;
        Ok(LaunchInput {
            root_args: vec![
                SETTINGS_FLAG.to_owned(),
                format!("{{file:{SETTINGS_FILE}}}"),
            ],
            files: vec![
                PrivateFile {
                    name: STATE_FILE.to_owned(),
                    bytes: super::CLAUDE_HOOK_ASSET.as_bytes().to_vec(),
                    kind: FileKind::Executable,
                },
                PrivateFile {
                    name: NOTIFY_FILE.to_owned(),
                    bytes: super::CLAUDE_NOTIFY_HOOK_ASSET.as_bytes().to_vec(),
                    kind: FileKind::Executable,
                },
                PrivateFile {
                    name: SETTINGS_FILE.to_owned(),
                    bytes: document,
                    kind: FileKind::Data,
                },
            ],
            ..LaunchInput::default()
        })
    }
}

/// `integration_launch_arg_conflict` for an argument that already sets
/// [`SETTINGS_FLAG`].
fn arg_conflict(arg: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        super::muse::ARG_CONFLICT_CODE,
        format!("the launch arguments already set {arg:?}, which the launch hook injection needs to set itself"),
        Some(format!(
            "remove {SETTINGS_FLAG} from the runtime or profile arguments; put the extra settings into the user's settings.json or a profile the agent accepts"
        )),
    )
}

/// Refuses arguments that already set [`SETTINGS_FLAG`], in the pair and
/// joined form.
///
/// Only the exact spellings match, so `--setting-sources` stays passable.
fn refuse_conflicting_args(args: &[String]) -> Result<(), ProtocolError> {
    for arg in args {
        if arg == SETTINGS_FLAG || arg.starts_with("--settings=") {
            return Err(arg_conflict(arg));
        }
    }
    Ok(())
}

/// Builds the hook registration document for the private scripts at
/// `state_path` and `notify_path`.
///
/// The document carries only the `hooks` key: no `disableAllHooks`, which
/// would override the user's own choice by precedence, and no other key the
/// daemon has no business setting.
fn hooks_document(state_path: &Path, notify_path: &Path) -> Result<Vec<u8>, ProtocolError> {
    let mut hooks = Map::new();
    super::add_claude_hook_registrations(&mut hooks, state_path, notify_path)?;
    let mut document = Map::new();
    document.insert(String::from("hooks"), Value::Object(hooks));
    let body = super::json_pretty(&settings_display_path(state_path), &Value::Object(document))?;
    let mut bytes = body.into_bytes();
    bytes.push(b'\n');
    Ok(bytes)
}

/// The path error messages of the registration document name, derived from the
/// state script's path so it stays session-private.
fn settings_display_path(state_path: &Path) -> PathBuf {
    state_path.with_file_name(SETTINGS_FILE)
}

/// Inspects `settings.json` of `home` for a still-registered v1 install and
/// the user's own hook switch.
///
/// A home that does not exist has no registration, so a fresh host injects
/// without one. The read is otherwise bounded and trusted: the file is opened
/// without following symlinks, and ownership, type and mode are checked
/// before it is read.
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
    let directory = match super::TrustedDir::open(home, "Claude config directory") {
        Ok(directory) => directory,
        Err(error) => return HomeInspection::Undecided(error.msg),
    };
    let file = match directory.read_optional("settings.json", "Claude settings.json") {
        Ok(file) => file,
        Err(error) => return HomeInspection::Undecided(error.msg),
    };
    let Some(file) = file else {
        return HomeInspection::Clean;
    };
    let settings_path = home.join("settings.json");
    let settings = match super::parse_json_object_or_empty(Some(&file.content), &settings_path) {
        Ok(settings) => settings,
        Err(error) => return HomeInspection::Undecided(error.msg),
    };
    let legacy = registered_commands(&settings, home);
    let disabled = settings
        .get(DISABLE_ALL_HOOKS_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match (legacy, disabled) {
        (false, false) => HomeInspection::Clean,
        (true, false) => HomeInspection::LegacyRegistered,
        (false, true) => HomeInspection::HooksDisabled,
        (true, true) => HomeInspection::LegacyRegisteredAndDisabled,
    }
}

/// Whether any hook command in `settings` is one the v1 installer owns for
/// `home`.
///
/// The owned set is the one `integration uninstall` removes, retired
/// registrations of earlier versions included, so whatever keeps the launch
/// from injecting is exactly what the named remedy takes away.
fn registered_commands(settings: &Value, home: &Path) -> bool {
    let Some(hooks) = settings.get("hooks").and_then(Value::as_object) else {
        return false;
    };
    let state_path =
        super::managed_hook_path(home, StatusAgent::Claude, super::STATE_HOOK_INSTALL_NAME);
    let notify_path =
        super::managed_hook_path(home, StatusAgent::Claude, super::NOTIFY_HOOK_INSTALL_NAME);
    let owned: Vec<String> = super::claude_state_hook_commands(&state_path)
        .into_iter()
        .chain(super::claude_notify_hook_commands(&notify_path))
        .collect();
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
    .map(|name| super::managed_hook_path(home, StatusAgent::Claude, name))
    .filter(|path| std::fs::symlink_metadata(path).is_ok())
    .map(|path| super::path_text(&path))
    .collect()
}

/// A staged update that changes nothing: the hooks are injected per launch.
#[derive(Debug)]
struct StagedClaudeLaunch {
    manifest: AssetManifest,
}

impl StagedUpdate for StagedClaudeLaunch {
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

impl DaemonHandler for ClaudeLaunchHook {
    fn id(&self) -> &'static str {
        HANDLER_ID
    }

    fn reported_actions(&self) -> &'static [HookAction] {
        super::CLAUDE_REPORTED_ACTIONS
    }

    fn quarantine_subdirs(&self) -> &'static [&'static str] {
        // A v1 install may have left quarantine entries under `hooks/`; the
        // uninstall this handler delegates to cleans them.
        &["hooks"]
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
                // registration names `settings.json`, which tells the
                // upgrade planner that the home still holds installed hooks.
                let mut report = status(
                    true,
                    IntegrationInstallState::Current,
                    IntegrationRecovery::None,
                    inspection.warnings(),
                );
                if inspection.legacy_registered() {
                    report.registration_paths = vec![super::path_text(&dir.join("settings.json"))];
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
        super::validate_config_dir(dir.to_path_buf(), "Claude config directory")?;
        if super::config_path_kind(dir) == super::ConfigPath::Symlink {
            return Err(super::config_dir_is_symlink(dir));
        }
        if !dir.is_dir() {
            return Err(super::config_dir_missing(StatusAgent::Claude, dir));
        }
        Ok(Box::new(StagedClaudeLaunch {
            manifest: AssetManifest {
                version: EXPECTED_INTEGRATION_VERSION,
                active_version: None,
                actions: super::CLAUDE_REPORTED_ACTIONS.to_vec(),
            },
        }))
    }

    fn uninstall(
        &self,
        runtime: &RuntimeRef,
        dir: &Path,
    ) -> Result<IntegrationUninstallReport, ProtocolError> {
        let mut report = super::uninstall::uninstall_claude(dir)?;
        report.agent = runtime.clone();
        Ok(report)
    }

    fn injects_hooks_at_launch(&self) -> bool {
        true
    }

    fn launch_contributor(&self) -> Option<&'static dyn LaunchContributor> {
        Some(&CLAUDE_LAUNCH_HOOK)
    }
}
