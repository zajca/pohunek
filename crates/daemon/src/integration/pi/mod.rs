//! The Pi launch-hook handler.
//!
//! Pohunek writes nothing into the Pi config home: every launch gets one
//! session-private extension through the launch-input seam (see
//! [`super::launch_input`]) and the launch argument `-e <private extension>`.
//! Pi loads explicit `-e` paths beside the extensions it discovers, and
//! `--no-extensions` does not drop them, so a user's own extensions keep
//! running and nothing under the config home changes.
//!
//! The extension reports from the Pi root process itself: `session_start`
//! sends an identity report with the id Pi assigned, `input` sends prompt
//! acceptance before the agent processes the prompt, and `session_shutdown`
//! releases the identity except on `/reload`, where the replacement runtime
//! keeps the same claim. The worker verifies those reports with the
//! `RootInProcess` launch rule of `identity-prompt-v1`, so a descendant can
//! never speak for the root. Pi's activity stays with its own program-status
//! records and screen rules; the extension draws nothing and reports no
//! activity.
//!
//! `integration install`, `status` and `uninstall` only inspect: there is no
//! hook asset to install, so the staged update changes nothing.
//!
//! The handler is self-contained: removing Pi support deletes this module and
//! its rows in the handler registry, the `mod pi;` line in the integration
//! module, the `pi_launch_hook` scenarios with their `mod` line in the session
//! tests, and the handler count in the closed-set assertion of
//! `handler_tests`. The `integration-pi-launch-hook-v1` row of the append-only
//! feature table and the `identity-prompt-v1` provider lists stay: a descriptor
//! that names the handler is then refused because the build provides none.

// Rust guideline compliant 2026-11-01

use std::path::{Path, PathBuf};

use pohunek_worker_protocol::HookAction;
use protocol::{
    IntegrationAgentStatus, IntegrationInstallState, IntegrationRecovery,
    IntegrationUninstallReport, IntegrationUninstallState, ProtocolError, RuntimeRef,
    EXPECTED_INTEGRATION_VERSION,
};

use super::handler::{AssetManifest, DaemonHandler, StagedUpdate};
use super::launch_input::{
    FileKind, LaunchContributor, LaunchInput, LaunchInputContext, PrivateFile,
};
use super::{InstallPaths, UNRESOLVED_HOME_WARNING};
use crate::integration::commit::StepGate;

/// Registry id of the handler.
pub(super) const HANDLER_ID: &str = "pi-launch-hook-v1";

/// Runtime id the handler reports for.
const RUNTIME_ID: &str = "pi";

/// Name of the per-session extension below the launch-input prefix.
///
/// Pi receives it as `-e <path>`; the file is data, not an executable image.
const EXTENSION_FILE: &str = "pi-pohunek.js";

/// The argument Pi uses to load one explicit extension path.
const EXTENSION_FLAG: &str = "-e";

/// Hook operations the extension reports.
const REPORTED_ACTIONS: &[HookAction] = &[
    HookAction::IdentityReport,
    HookAction::IdentityRelease,
    HookAction::PromptAccepted,
];

/// The extension every launch writes, compiled into the daemon.
///
/// It stays an asset of the daemon rather than of the runtime package, so the
/// package keeps its two descriptor files and there is no package asset to
/// drift from the handler.
pub(crate) const EXTENSION: &str = include_str!("extension.js");

/// The Pi launch-hook handler and its launch contributor.
#[derive(Debug)]
pub(super) struct PiLaunchHook;

/// The registered instance.
pub(super) static PI_LAUNCH_HOOK: PiLaunchHook = PiLaunchHook;

impl LaunchContributor for PiLaunchHook {
    fn contribute(&self, _ctx: &LaunchInputContext<'_>) -> Result<LaunchInput, ProtocolError> {
        // `-e` is additive and `--no-extensions` keeps explicit paths, so there
        // is no argument the launch could conflict with and nothing to refuse.
        Ok(LaunchInput {
            root_args: vec![
                EXTENSION_FLAG.to_owned(),
                format!("{{file:{EXTENSION_FILE}}}"),
            ],
            files: vec![PrivateFile {
                name: EXTENSION_FILE.to_owned(),
                bytes: EXTENSION.as_bytes().to_vec(),
                kind: FileKind::Data,
            }],
            ..LaunchInput::default()
        })
    }
}

/// A staged update that changes nothing: the extension is injected per launch.
#[derive(Debug)]
struct StagedPiLaunch {
    manifest: AssetManifest,
}

impl StagedUpdate for StagedPiLaunch {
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

impl DaemonHandler for PiLaunchHook {
    fn id(&self) -> &'static str {
        HANDLER_ID
    }

    fn reported_actions(&self) -> &'static [HookAction] {
        REPORTED_ACTIONS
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
        match home {
            // Nothing is installed in the home, so a missing or an existing
            // one is current: the launch carries the extension itself.
            Ok(_) => status(
                true,
                IntegrationInstallState::Current,
                IntegrationRecovery::None,
                Vec::new(),
            ),
            Err(error) => {
                let detail = match &error.recover {
                    Some(recover) => format!("({}; {recover})", error.code),
                    None => format!("({})", error.code),
                };
                status(
                    true,
                    IntegrationInstallState::Outdated,
                    IntegrationRecovery::RepairConfiguration,
                    vec![format!("{UNRESOLVED_HOME_WARNING} {detail}")],
                )
            }
        }
    }

    fn stage(&self, _dir: &Path) -> Result<Box<dyn StagedUpdate>, ProtocolError> {
        // No file is written into the home, so neither a missing home nor a
        // symlinked one is a reason to refuse an install that installs nothing.
        Ok(Box::new(StagedPiLaunch {
            manifest: AssetManifest {
                version: EXPECTED_INTEGRATION_VERSION,
                active_version: None,
                actions: REPORTED_ACTIONS.to_vec(),
            },
        }))
    }

    fn uninstall(
        &self,
        runtime: &RuntimeRef,
        _dir: &Path,
    ) -> Result<IntegrationUninstallReport, ProtocolError> {
        Ok(IntegrationUninstallReport {
            skill: None,
            agent: runtime.clone(),
            state: IntegrationUninstallState::NotInstalled,
            removed_paths: Vec::new(),
            updated_paths: Vec::new(),
            preserved_paths: Vec::new(),
            cleanup_incomplete: Vec::new(),
            home: None,
        })
    }

    fn injects_hooks_at_launch(&self) -> bool {
        true
    }

    fn uses_config_home(&self) -> bool {
        false
    }

    fn launch_contributor(&self) -> Option<&'static dyn LaunchContributor> {
        Some(&PI_LAUNCH_HOOK)
    }
}
