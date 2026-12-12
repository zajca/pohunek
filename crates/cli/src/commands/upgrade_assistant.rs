//! The assistant package step of `pohunek service upgrade`: after a committed
//! core upgrade it installs the `pohunek.context.assistant` version the signed
//! plugin index lists for the new core.
//!
//! The step resolves the package through the same index path `pohunek setup`
//! uses, so the daemon still verifies the signature, revocations, freshness and
//! digest. Every outcome is reported and none fails or rolls back the upgrade:
//! the core is already committed when the step runs.

// Rust guideline compliant 2026-11-21

use crate::client::Client;
use crate::commands::plugin::{self, Error};
use crate::commands::plugin_index;
use crate::commands::service::assistant_state;
use crate::commands::setup_assistant::{self, Decision, PACKAGE_ID, UPDATE_COMMAND};
use crate::commands::setup_host::SETUP_RESPONSE_TIMEOUT;
use crate::error::CliError;
use crate::paths::Paths;
use crate::service::report::{
    AssistantInstall, AssistantInstallResult, AssistantPackageStatus, UpgradeReport,
};
use crate::target::LOCAL_HOST;

/// What the caller decided about the step.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options<'a> {
    /// `--no-assistant-package`: ask no index and install nothing.
    pub opt_out: bool,
    /// `--repair`: the run restores a version directory and installs nothing.
    pub repair: bool,
    /// The plugin index to read; the official one when `None`.
    pub index_url: Option<&'a str>,
}

/// `report` with the assistant package state of the upgraded installation,
/// after the install the gate allows. Never returns an error.
pub(crate) async fn reconcile(
    mut report: UpgradeReport,
    paths: Result<Paths, CliError>,
    options: &Options<'_>,
) -> UpgradeReport {
    let core = report.to_version.clone();
    let paths = match paths {
        Ok(paths) => paths,
        Err(error) => {
            report.assistant = Some(assistant_state(&core, Err(error)).await);
            return report;
        }
    };
    let before = assistant_state(&core, Ok(paths.clone())).await;
    let install = attempt(
        &report,
        &before.status,
        before.version.as_deref(),
        &paths,
        options,
    )
    .await;
    // An attempt that failed after the daemon installed the package still
    // leaves the daemon's state as the report's truth.
    let attempted = install.as_ref().is_some_and(|install| {
        matches!(
            install.result,
            AssistantInstallResult::Installed | AssistantInstallResult::Failed
        )
    });
    let mut state = if attempted {
        assistant_state(&core, Ok(paths)).await
    } else {
        before
    };
    // `Outdated` only against the listing the step asked: when the step
    // ran, refused or held, and the index lists a newer version than the
    // selection, the package is outdated against that listing (#2835).
    // The listing version rides on the outcome, so no second index read
    // happens; a step that asked no index (opt-out, no forward move,
    // current serving selection) leaves the state the daemon read
    // decides.
    if let Some(install) = &install {
        mark_outdated(&mut state, install);
    }
    state.install = install;
    report.assistant = Some(state);
    report
}

/// Re-reads a `Current` state as `Outdated` when the step's listing
/// (`install.version`) is newer than the selected one. Only the step
/// that ran and read the index supplies a version, so a current, held
/// or opted-out run keeps its no-index contract.
fn mark_outdated(
    state: &mut crate::service::report::AssistantPackageReport,
    install: &AssistantInstall,
) {
    if state.status != AssistantPackageStatus::Current {
        return;
    }
    let (Some(selected), Some(listed)) = (&state.version, &install.version) else {
        return;
    };
    if setup_assistant::is_older(selected, listed) {
        state.status = AssistantPackageStatus::Outdated;
        state.detail = Some(listed.clone());
        state.command = Some(UPDATE_COMMAND.to_owned());
    }
}

/// Whether the upgrade moved the core forward to this build's version, the
/// only run whose package the index can be asked for.
fn moved_forward(report: &UpgradeReport, repair: bool) -> bool {
    let (Ok(from), Ok(to)) = (
        semver::Version::parse(&report.from_version),
        semver::Version::parse(&report.to_version),
    ) else {
        return false;
    };
    let build = semver::Version::parse(crate::service::VERSION).ok();
    !report.unchanged
        && !repair
        && build.is_some_and(|build| build == to)
        && to.cmp_precedence(&from).is_gt()
}

/// What the step did, or `None` when it had nothing to do.
async fn attempt(
    report: &UpgradeReport,
    status: &AssistantPackageStatus,
    selected_version: Option<&str>,
    paths: &Paths,
    options: &Options<'_>,
) -> Option<AssistantInstall> {
    if *status == AssistantPackageStatus::Unchecked {
        return None;
    }
    if options.opt_out {
        return Some(outcome(
            AssistantInstallResult::Skipped,
            Some("--no-assistant-package was given".to_owned()),
            Some(UPDATE_COMMAND.to_owned()),
        ));
    }
    if !moved_forward(report, options.repair) {
        return None;
    }
    // The daemon read alone cannot tell a serving selection that is the
    // listed version from one the index has moved past (#2835: `Current`
    // from that read only means a selection exists). The step therefore
    // runs whenever the core moved forward and asks the index once;
    // `decide` keeps a selection that is not older than the listing and
    // the outcome reports it `current`, and a selection that does not
    // serve (disabled, revoked, faulted) reaches the hold, refusal or
    // repair instead of silence. An unchecked daemon asked nothing.
    Some(install(&report.to_version, selected_version, paths, options).await)
}

/// Installs the version the index lists for `core` unless the owner holds the
/// package or the installed version already is the listed one.
async fn install(
    core: &str,
    selected_version: Option<&str>,
    paths: &Paths,
    options: &Options<'_>,
) -> AssistantInstall {
    let mut client =
        match Client::connect_with_request_timeout(LOCAL_HOST, paths, SETUP_RESPONSE_TIMEOUT).await
        {
            Ok(client) => client,
            Err(error) => return failed(error.to_string()),
        };
    let listed = match plugin::list(&mut client).await {
        Ok(listed) => listed,
        Err(error) => return failed(error.to_string()),
    };
    // The same hold `decide` takes after the index is read, checked before
    // it so a held package asks no index at all. Any installed revoked or
    // faulted digest of the package yields the pre-index hold: the listed
    // digest may be among them and `decide` judges the listed digest's
    // revoked or fault ahead of the hold, and a revoked or faulted selected
    // version needs the listing to name an undo command the daemon accepts.
    // The listing is unknown before the index is read, so a revoked or
    // faulted digest that turns out not to be the listed one costs the index
    // request; when that request then fails, the step falls back to the
    // pre-index hold whenever it names a command that works without the
    // listing, and otherwise reports `not_published` (nothing listed for
    // this core) or `failed` — a revoked or faulted disabled selection and
    // a no-selection state with no healthy installed version are the states
    // where no such command exists.
    let gated = listed.packages.iter().any(|info| {
        info.package.id.to_string() == PACKAGE_ID && (info.revoked || info.fault.is_some())
    });
    if !gated {
        if let Some(hold) = setup_assistant::owner_hold(&listed.packages, PACKAGE_ID, None) {
            return held_outcome(hold);
        }
    }
    let wanted = match setup_assistant::request(None) {
        Ok(wanted) => wanted,
        Err(error) => return failed(error.to_string()),
    };
    let (resolved, selection) =
        match plugin_index::resolve_selection(&wanted, options.index_url, None).await {
            Ok(pair) => pair,
            Err(error) => {
                // While gated, a resolve failure falls back to the pre-index
                // hold when it names a command that works without the listing.
                if gated {
                    if let Some(hold) = pre_index_fallback(&listed.packages) {
                        return held_outcome(hold);
                    }
                }
                if plugin_index::is_unlisted_for_core(&error)
                    || matches!(error, Error::IndexPlatformUnsupported { .. })
                {
                    // No entry fits this core or this platform: the index does not
                    // publish the package for this host yet.
                    return not_published(core, selected_version);
                }
                // No listing could be read (the index is unreachable or
                // unreadable). A serving selection stays `current` — not
                // compared, never `failed` — because the upgrade must not
                // turn an already-current package into a failure over an
                // index it cannot reach (#2835 round 4). A selection that
                // does not serve still reports the failure.
                if let Some(selected) = selected_version {
                    let serving = listed.packages.iter().any(|info| {
                        info.package.id.to_string() == PACKAGE_ID
                            && info.package.version.to_string() == selected
                            && setup_assistant::serves(info)
                    });
                    if serving {
                        return not_compared_outcome(selected, &error);
                    }
                }
                return failed(error.to_string());
            }
        };
    let version = resolved.version.to_string();
    let digest = resolved.digest.as_str().to_owned();
    match setup_assistant::decide(&listed.packages, &resolved) {
        // The installed version is at least the one the index lists for
        // this core: current, with nothing to install (the
        // forward-compatible case: a later core minor with no new
        // package release).
        Decision::Keep(info) => current_outcome(info.package.version.as_ref(), &version),
        Decision::Revoked(detail) => failed_for(&version, detail),
        Decision::Held(hold) => held_outcome_for(&version, hold),
        Decision::Install { replaces } => {
            if let Err(error) = setup_assistant::can_install_context(&mut client).await {
                return failed_for(&version, error.to_string());
            }
            let staged = match plugin_index::stage_selected(selection).await {
                Ok(staged) => staged,
                Err(error) => return failed_for(&version, error.to_string()),
            };
            match setup_assistant::install_staged(&mut client, &digest, staged).await {
                Ok(()) => installed_outcome(version, digest, replaces),
                Err(failure) => {
                    // An install that restored a faulted root changed the
                    // daemon's state under the owner's hold without enabling
                    // anything; the re-read lets the one decision speak and
                    // the hold report, exactly as setup's apply does.
                    if failure.root_restored {
                        if let Ok(listed) = plugin::list(&mut client).await {
                            if let Decision::Held(hold) =
                                setup_assistant::decide(&listed.packages, &resolved)
                            {
                                return held_outcome_for(&version, hold);
                            }
                        }
                    }
                    failed_for(&version, failure.detail)
                }
            }
        }
    }
}

/// The `held` outcome for a hold the upgrade leaves as it is. `listed`
/// is the version the index lists for this core, carried so the report
/// state can be read outdated against it without a second index read.
fn held_outcome_for(listed: &str, hold: setup_assistant::OwnerHold) -> AssistantInstall {
    AssistantInstall {
        result: AssistantInstallResult::Held,
        version: Some(listed.to_owned()),
        digest: None,
        replaced_version: None,
        replaced_digest: None,
        detail: Some(format!(
            "{}, which the upgrade leaves as it is",
            hold.detail
        )),
        command: Some(hold.command),
    }
}

/// The `held` outcome before the index was read (a pre-index hold).
fn held_outcome(hold: setup_assistant::OwnerHold) -> AssistantInstall {
    outcome(
        AssistantInstallResult::Held,
        Some(format!(
            "{}, which the upgrade leaves as it is",
            hold.detail
        )),
        Some(hold.command),
    )
}

/// The pre-index hold when it names a command that works without the
/// listing — a healthy disabled selection, or a no-selection hold over a
/// healthy installed version — used as the fallback when a gated index
/// cannot be read.
fn pre_index_fallback(packages: &[protocol::PackageInfo]) -> Option<setup_assistant::OwnerHold> {
    let hold = setup_assistant::owner_hold(packages, PACKAGE_ID, None)?;
    let selected = packages
        .iter()
        .find(|info| info.selected && info.package.id.to_string() == PACKAGE_ID);
    let works = match selected {
        Some(info) => !info.enabled && !info.revoked && info.fault.is_none(),
        None => true,
    };
    works.then_some(hold)
}

fn installed_outcome(
    version: String,
    digest: String,
    replaced: Option<&protocol::PackageInfo>,
) -> AssistantInstall {
    AssistantInstall {
        result: AssistantInstallResult::Installed,
        version: Some(version),
        digest: Some(digest),
        replaced_version: replaced.map(|info| info.package.version.to_string()),
        replaced_digest: replaced.map(|info| info.digest.as_str().to_owned()),
        detail: None,
        command: None,
    }
}

fn outcome(
    result: AssistantInstallResult,
    detail: Option<String>,
    command: Option<String>,
) -> AssistantInstall {
    AssistantInstall {
        result,
        version: None,
        digest: None,
        replaced_version: None,
        replaced_digest: None,
        detail,
        command,
    }
}

fn failed(detail: String) -> AssistantInstall {
    outcome(
        AssistantInstallResult::Failed,
        Some(detail),
        Some(UPDATE_COMMAND.to_owned()),
    )
}

/// A failure after the index was read: carries the listed version like
/// [`held_outcome_for`], for the outdated state.
fn failed_for(listed: &str, detail: String) -> AssistantInstall {
    AssistantInstall {
        result: AssistantInstallResult::Failed,
        version: Some(listed.to_owned()),
        digest: None,
        replaced_version: None,
        replaced_digest: None,
        detail: Some(detail),
        command: Some(UPDATE_COMMAND.to_owned()),
    }
}

/// The `current` outcome when the step read the listing: names the
/// installed (selected) version, and words the installed-newer-than-
/// listed case separately from the exactly-listed one.
fn current_outcome(installed: &str, listed: &str) -> AssistantInstall {
    // `decide` keeps only selections serving and not older than the
    // listing, so `installed` is the listed version or newer.
    let detail = if installed == listed {
        format!(
            "the installed {PACKAGE_ID} {installed} is the version the plugin index \
             lists for this core"
        )
    } else {
        format!(
            "the installed {PACKAGE_ID} {installed} is newer than the version {listed} \
             the plugin index lists for this core; left as it is"
        )
    };
    AssistantInstall {
        result: AssistantInstallResult::Current,
        version: Some(installed.to_owned()),
        digest: None,
        replaced_version: None,
        replaced_digest: None,
        detail: Some(detail),
        command: Some(UPDATE_COMMAND.to_owned()),
    }
}

/// The `current` outcome when no listing could be read: the serving
/// selection is reported as it stands, not compared against any listing.
/// Carries the selected version so `mark_outdated` finds nothing newer.
fn not_compared_outcome(selected: &str, cause: &Error) -> AssistantInstall {
    AssistantInstall {
        result: AssistantInstallResult::Current,
        version: Some(selected.to_owned()),
        digest: None,
        replaced_version: None,
        replaced_digest: None,
        detail: Some(format!(
            "the installed {PACKAGE_ID} {selected} is left as it is: not compared: {cause}"
        )),
        command: Some(UPDATE_COMMAND.to_owned()),
    }
}

fn not_published(core: &str, selected_version: Option<&str>) -> AssistantInstall {
    let newer =
        selected_version.map_or_else(String::new, |version| format!(" newer than {version}"));
    outcome(
        AssistantInstallResult::NotPublished,
        Some(format!(
            "the plugin index lists no {PACKAGE_ID}{newer} for pohunek {core}"
        )),
        Some(UPDATE_COMMAND.to_owned()),
    )
}
