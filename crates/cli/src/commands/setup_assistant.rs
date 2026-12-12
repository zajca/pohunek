//! The assistant package step of bare `pohunek setup`: the context package
//! `pohunek.context.assistant` that matches this core release.
//!
//! The package is resolved through the signed plugin index by the resolver
//! `plugin install` uses. The CLI parses the index only to pick an entry and
//! show it in the preview; the daemon verifies the signature, revocations,
//! freshness and archive digest when the package installs. Nothing installs
//! without that verification, so every other outcome is a gap: setup finishes
//! its other steps and then reports `setup_incomplete` with the manual command.

// Rust guideline compliant 2026-11-11

use package::OFFICIAL_CONTEXT_PACKAGE_PREFIX;
use protocol::{
    method, HostInspectParams, PackageDigest, PackageId, PackageInstallParams, PackageTrust,
    PackageVersion,
};
use serde::Serialize;

use crate::client::Client;
use crate::commands::plugin;
use crate::commands::plugin_index::{self, PackageRef};
use crate::error::CliError;

/// Package id of the assistant context package.
const ASSISTANT_PACKAGE: &str = "pohunek.context.assistant";

/// The command that installs the package by hand, with the section of
/// `docs/install.md` that explains it.
const MANUAL_COMMAND: &str = "pohunek assistant setup (or `pohunek setup`; docs/install.md, \"Install the assistant package\")";

/// What a setup run does about the assistant package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AssistantStep {
    /// The index lists the package and the apply installs and selects it.
    Install {
        /// The package id.
        package_id: String,
        /// The version the index lists for this core release.
        version: String,
        /// The digest the index lists. The daemon verifies it at install.
        digest: String,
        /// The older version of the package that is selected now and that the
        /// install replaces; absent when no version is selected.
        #[serde(skip_serializing_if = "Option::is_none")]
        replaces: Option<String>,
    },
    /// The package is installed at the listed digest, enabled and selected.
    Present {
        /// The package id.
        package_id: String,
        /// The installed version.
        version: String,
        /// The installed digest.
        digest: String,
    },
    /// The package cannot be installed by this run.
    Gap {
        /// Why, as the failing step reports it.
        detail: String,
        /// The command that installs the package by hand.
        command: String,
    },
    /// The package is installed and the owner's choice stands: nothing
    /// installs and nothing changes. Unlike `Gap`, the step is not an install
    /// obstruction, so every renderer prints `detail` as it is instead of
    /// framing `command` as an install step.
    Hold {
        /// Why the run stops, as a complete sentence that names `command`.
        detail: String,
        /// The commands that undo the owner's choice.
        command: String,
    },
}

/// The text of a gap: why the package is missing and the manual command.
fn describe(detail: &str, command: &str) -> String {
    format!("the assistant package is not installed: {detail}; install it by hand with `{command}`")
}

impl AssistantStep {
    fn gap(detail: impl Into<String>) -> Self {
        Self::Gap {
            detail: detail.into(),
            command: MANUAL_COMMAND.to_owned(),
        }
    }
}

/// The request for the assistant package at `version`, or the newest one this
/// core release can use.
pub(crate) fn request(version: Option<&protocol::PackageVersion>) -> Result<PackageRef, CliError> {
    debug_assert!(ASSISTANT_PACKAGE.starts_with(OFFICIAL_CONTEXT_PACKAGE_PREFIX));
    let text = match version {
        Some(version) => format!("{ASSISTANT_PACKAGE}@{version}"),
        None => ASSISTANT_PACKAGE.to_owned(),
    };
    Ok(PackageRef::parse(&text)?)
}

/// Plans the step: resolves the package through the index and, when a daemon
/// answers on `client`, compares it with what is installed.
///
/// Why a plan is a gap: either the index does not list the package for this
/// core release, or something else stopped the resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GapCause {
    /// The official index does not list the package for this core release.
    NotListed,
    /// Something else stopped the resolution.
    Other,
}

/// A plan never fails: whatever stops the resolution is a gap.
pub(crate) async fn plan(index_url: Option<&str>, client: Option<&mut Client>) -> AssistantStep {
    plan_with_cause(index_url, client, None).await.0
}

/// Plans the step and reports why a gap is a gap, so a caller that knows the
/// daemon version can print the concrete QA-a text for a missing listing,
/// matched against that daemon's core version rather than this build's.
///
/// A plan never fails: whatever stops the resolution is a gap.
pub(crate) async fn plan_with_cause(
    index_url: Option<&str>,
    client: Option<&mut Client>,
    daemon_core: Option<&semver::Version>,
) -> (AssistantStep, Option<GapCause>) {
    let Ok(wanted) = request(None) else {
        return (
            AssistantStep::gap("the package reference is invalid"),
            Some(GapCause::Other),
        );
    };
    let resolved = match plugin_index::resolve(&wanted, index_url, daemon_core).await {
        Ok(resolved) => resolved,
        Err(error) => {
            let cause = if plugin_index::is_unlisted_for_core(&error) {
                GapCause::NotListed
            } else {
                GapCause::Other
            };
            return (AssistantStep::gap(error.to_string()), Some(cause));
        }
    };
    let package_id = resolved.id.to_string();
    let version = resolved.version.to_string();
    let digest = resolved.digest.as_str().to_owned();
    let mut replaces = None;
    if let Some(client) = client {
        if let Err(error) = require_context_install(client).await {
            return (AssistantStep::gap(error.to_string()), Some(GapCause::Other));
        }
        // A daemon that cannot list its packages leaves the plan unable to
        // tell what an install would replace.
        let listed = match plugin::list(client).await {
            Ok(listed) => listed,
            Err(error) => return (AssistantStep::gap(error.to_string()), Some(GapCause::Other)),
        };
        match decide(&listed.packages, &resolved) {
            Decision::Keep(kept) => {
                return (
                    AssistantStep::Present {
                        package_id,
                        version: kept.package.version.to_string(),
                        digest: kept.digest.as_str().to_owned(),
                    },
                    None,
                );
            }
            Decision::Revoked(detail) => {
                return (AssistantStep::gap(detail), Some(GapCause::Other));
            }
            Decision::Held(hold) => {
                return (
                    AssistantStep::Hold {
                        detail: hold_sentence(&hold),
                        command: hold.command,
                    },
                    Some(GapCause::Other),
                );
            }
            Decision::Install {
                replaces: selection,
            } => {
                replaces = selection.map(|info| info.package.version.to_string());
            }
        }
    }
    (
        AssistantStep::Install {
            package_id,
            version,
            digest,
            replaces,
        },
        None,
    )
}

/// What `pohunek setup` and `pohunek service upgrade` do with the assistant
/// package once the index listed a version for this core.
pub(crate) enum Decision<'a> {
    /// A selection that serves and is not older than the listing stays: it is
    /// the assistant the owner runs now.
    Keep(&'a protocol::PackageInfo),
    /// The listed digest is (re)installed; `replaces` is the selection it takes
    /// over, which does not serve or is older than the listing. A listed digest
    /// that is installed with a fault is installed again (the daemon restores
    /// its root) and replaces nothing.
    Install {
        /// The selection the install supersedes.
        replaces: Option<&'a protocol::PackageInfo>,
    },
    /// The listed digest is installed and the owner's disable or selection
    /// choice stands.
    Held(OwnerHold),
    /// The listed digest is revoked; the text says what to wait for.
    Revoked(String),
}

/// The one decision about the assistant package for the version the index
/// `resolved`, read from the daemon's `packages`.
///
/// A serving selection that is not older than the listing is read first, so a
/// digest the owner does not run never replaces a selection that serves. The
/// listed digest itself is judged next: a revoked one is refused and a
/// faulted one is installed again, both ahead of the owner's hold (#2558),
/// because a revoked digest is never something to enable and a faulted
/// install is repaired, not held. The hold is read after them: a version the
/// owner selected and disabled — even one that is revoked or faulted — is
/// left as it is by `pohunek setup` and by `service upgrade` alike, and
/// nothing installs enabled and selected over it; the hold names a command
/// that works in that state. So is an installed package with no selection,
/// and so is a healthy listed digest that their choice keeps disabled or
/// unselected. An installed listed digest is never switched by the caller.
pub(crate) fn decide<'a>(
    packages: &'a [protocol::PackageInfo],
    resolved: &plugin_index::Resolved,
) -> Decision<'a> {
    let package_id = resolved.id.to_string();
    let version = resolved.version.to_string();
    let selected = selected_package(packages, &package_id, &version);
    if let Some(selected) = &selected {
        if serves(selected.info) && !selected.older {
            return Decision::Keep(selected.info);
        }
    }
    let installed = packages
        .iter()
        .find(|info| info.package.id == resolved.id && info.digest == resolved.digest);
    if let Some(info) = installed {
        // A revoked digest is never something to enable and a faulted install
        // is repaired, not held, so both win over the owner's hold: the hold
        // would name `plugin enable` for a digest the daemon refuses to serve.
        if info.revoked {
            return Decision::Revoked(format!(
                "version {version} is revoked; wait for a release whose index lists a newer version"
            ));
        }
        if info.fault.is_some() {
            return Decision::Install { replaces: None };
        }
    }
    if let Some(hold) = owner_hold(packages, &package_id, Some(resolved)) {
        return Decision::Held(hold);
    }
    if let Some(info) = installed {
        // `serves` also needs a selected and enabled package, which the
        // selection rule above has already kept, so what is left is the
        // owner's choice.
        let digest = info.digest.as_str();
        let (state, command) = if info.enabled {
            (
                "not selected",
                format!("pohunek plugin select {package_id} --digest {digest}"),
            )
        } else {
            (
                "disabled",
                format!(
                    "pohunek plugin enable {package_id} --digest {digest} && pohunek plugin select {package_id} --digest {digest}"
                ),
            )
        };
        return Decision::Held(OwnerHold {
            detail: format!("version {version} is installed but {state}"),
            command,
        });
    }
    Decision::Install {
        replaces: selected.map(|selected| selected.info),
    }
}

/// The selected package of one id, compared with the version the index lists.
pub(crate) struct SelectedPackage<'a> {
    /// The daemon's entry for the selected package.
    pub(crate) info: &'a protocol::PackageInfo,
    /// Whether its version is older than the listed one.
    pub(crate) older: bool,
}

/// The selected entry of `package_id` among `packages`, with whether it is
/// older than `listed`. This is the one place that decides whether the
/// installed assistant package is current.
pub(crate) fn selected_package<'a>(
    packages: &'a [protocol::PackageInfo],
    package_id: &str,
    listed: &str,
) -> Option<SelectedPackage<'a>> {
    let info = packages
        .iter()
        .find(|info| info.selected && info.package.id.to_string() == package_id)?;
    let older = is_older(info.package.version.as_ref(), listed);
    Some(SelectedPackage { info, older })
}

/// An owner's choice that `pohunek setup` and the service upgrade leave as
/// they are.
pub(crate) struct OwnerHold {
    /// What the owner set, as a clause.
    pub(crate) detail: String,
    /// The commands that undo the choice.
    pub(crate) command: String,
}

/// The owner's hold on `package_id` among `packages`: it is installed and
/// either no version is selected or the selected version is disabled. A
/// package that is not installed, or whose selected version is enabled, has
/// no hold, so an install may put a newer version of it in place. The
/// owner's disable always wins: a selected version the owner disabled is
/// held even when that version is revoked or faulted, and nothing installs
/// enabled and selected over it. The undo command must work in that state,
/// so a revoked or faulted selection is not undone with `plugin enable` of
/// its own digest (the daemon refuses that); when the listing `listed` is
/// known, the hold builds the undo from the listed digest's installed
/// record — absent means install and select, installed disabled means
/// enable and select, installed enabled means select — and a healthy
/// selection is undone with `plugin enable` of its own digest. With no
/// selection at all, an installed package is held with the `plugin enable`
/// and `plugin select` of the newest installed version that can be enabled
/// — a revoked or faulted one is skipped — and when every installed version
/// is revoked or faulted the hold stands only with the listing known, naming
/// the same undo the listed digest's record gives. Both callers share
/// this rule through [`decide`]; the service upgrade also calls it before
/// the index is read (with no listing yet, behind a gate that yields to any
/// revoked or faulted digest of the package), so a held package asks no
/// index at all.
pub(crate) fn owner_hold(
    packages: &[protocol::PackageInfo],
    package_id: &str,
    listed: Option<&plugin_index::Resolved>,
) -> Option<OwnerHold> {
    let installed = || {
        packages
            .iter()
            .filter(|info| info.package.id.to_string() == package_id)
    };
    match installed().find(|info| info.selected) {
        Some(info) if info.enabled => None,
        Some(info) => {
            // The owner's disable wins even over a revoked or faulted
            // selection. The undo names `plugin enable` of the disabled
            // digest when it is healthy; a revoked or faulted one is undone
            // through the listed digest instead, because the daemon refuses
            // to enable a revoked digest.
            let command = match listed {
                Some(listed) if info.revoked || info.fault.is_some() => {
                    undo_from_listed_record(packages, package_id, listed)
                }
                _ => format!(
                    "pohunek plugin enable {package_id} --digest {}",
                    info.digest.as_str()
                ),
            };
            Some(OwnerHold {
                detail: format!("version {} is selected but disabled", info.package.version),
                command,
            })
        }
        None => {
            // An installed package with no selection is held too. The undo
            // names the `plugin enable` and `plugin select` of the newest
            // installed version that can be enabled: a revoked or faulted
            // one is skipped, so the hold never names an `enable` the daemon
            // refuses. When no installed version is healthy, the hold stands
            // only with the listing known, and the undo is then built from
            // the listed digest's installed record like the revoked or
            // faulted selection above.
            // An installed package with no selection is held; nothing
            // installed at all is not.
            installed().next()?;
            let newest = installed()
                .filter(|info| !info.revoked && info.fault.is_none())
                .max_by(|left, right| {
                    match (
                        semver::Version::parse(left.package.version.as_ref()),
                        semver::Version::parse(right.package.version.as_ref()),
                    ) {
                        (Ok(left), Ok(right)) => left.cmp_precedence(&right),
                        _ => std::cmp::Ordering::Equal,
                    }
                });
            let command = if let Some(newest) = newest {
                format!(
                    "pohunek plugin enable {package_id} --digest {digest} && pohunek plugin select {package_id} --digest {digest}",
                    digest = newest.digest.as_str()
                )
            } else {
                let listed = listed?;
                undo_from_listed_record(packages, package_id, listed)
            };
            Some(OwnerHold {
                detail: "a version is installed and none is selected".to_owned(),
                command,
            })
        }
    }
}

/// The undo command built from the listed digest's installed record: the
/// daemon keeps an already-installed record's flags, so a plain install
/// would not enable it — absent means install and select, installed disabled
/// means enable and select, installed enabled means select alone.
fn undo_from_listed_record(
    packages: &[protocol::PackageInfo],
    package_id: &str,
    listed: &plugin_index::Resolved,
) -> String {
    let digest = listed.digest.as_str();
    let record = packages
        .iter()
        .find(|p| p.package.id == listed.id && p.digest == listed.digest);
    match record {
        None => format!(
            "pohunek plugin install {} --yes && pohunek plugin select {package_id} --digest {digest}",
            listed.pinned()
        ),
        Some(record) if !record.enabled => format!(
            "pohunek plugin enable {package_id} --digest {digest} && pohunek plugin select {package_id} --digest {digest}"
        ),
        Some(_) => format!("pohunek plugin select {package_id} --digest {digest}"),
    }
}

/// Whether `info` is a package that serves fresh launches and bare requests.
pub(crate) fn serves(info: &protocol::PackageInfo) -> bool {
    info.enabled && info.selected && info.fault.is_none() && !info.revoked
}

/// Refuses when the daemon cannot authorize a context package through the
/// index.
async fn require_context_install(client: &mut Client) -> Result<(), CliError> {
    let capabilities = client
        .host_inspect_with(HostInspectParams {
            skip_runtime_probes: Some(true),
        })
        .await?;
    if !capabilities.package_install_index_supported {
        return Err(plugin::Error::IndexUnsupported {
            capability: "package_install_index_supported",
        }
        .into());
    }
    if !capabilities.package_install_index_context_supported {
        return Err(plugin::Error::IndexContextUnsupported.into());
    }
    Ok(())
}

/// What the apply did about the assistant package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AssistantOutcome {
    /// Installed and selected by this run.
    Installed(String),
    /// Already installed at the previewed digest.
    Present,
    /// Not installed, with the reason and the manual command.
    Gap(String),
}

/// The complete sentence a hold renders as: what the owner set, that setup
/// leaves it as it is, and the command that undoes it.
fn hold_sentence(hold: &OwnerHold) -> String {
    format!(
        "{}, which setup leaves as it is; run `{}` to change it",
        hold.detail, hold.command
    )
}

/// Applies `step` through the daemon on `client`, matching entries against
/// `daemon_core` (this build's core version when `None`).
///
/// The archive is resolved again at the previewed version. A digest that
/// differs from the previewed one is refused before anything is sent to the
/// daemon, so what installs is what the owner saw.
pub(crate) async fn apply(
    client: &mut Client,
    step: &AssistantStep,
    index_url: Option<&str>,
    daemon_core: Option<&semver::Version>,
) -> AssistantOutcome {
    match step {
        AssistantStep::Present { .. } => AssistantOutcome::Present,
        // A hold is not an install obstruction: its detail is the complete
        // sentence, the owner's choice stands and nothing installs.
        AssistantStep::Hold { detail, .. } => AssistantOutcome::Gap(detail.clone()),
        AssistantStep::Gap { detail, command } => AssistantOutcome::Gap(describe(detail, command)),
        AssistantStep::Install {
            package_id,
            version,
            digest,
            ..
        } => match install(client, version, digest, index_url, daemon_core).await {
            Ok(()) => AssistantOutcome::Installed(format!("package {package_id}@{version}")),
            Err(failure) => {
                // Only an install that restored a faulted root changed the
                // daemon's state under the owner's hold without enabling
                // anything; then the re-read lets the one decision speak —
                // the hold, not a gap that claims an installed, repaired
                // package is missing. Any other failure keeps its own gap.
                let mut held = None;
                if failure.root_restored {
                    let resolved = PackageId::parse(package_id)
                        .ok()
                        .zip(PackageVersion::parse(version).ok())
                        .zip(PackageDigest::parse(digest).ok())
                        .map(|((id, version), digest)| plugin_index::Resolved {
                            id,
                            version,
                            digest,
                        });
                    if let Some(resolved) = resolved {
                        if let Ok(listed) = plugin::list(client).await {
                            if let Decision::Held(hold) = decide(&listed.packages, &resolved) {
                                held = Some(hold_sentence(&hold));
                            }
                        }
                    }
                }
                match held {
                    Some(sentence) => AssistantOutcome::Gap(sentence),
                    None => AssistantOutcome::Gap(describe(&failure.detail, MANUAL_COMMAND)),
                }
            }
        },
    }
}

/// The command that replaces an older selected package with the version the
/// plugin index lists for this core release.
pub(crate) const UPDATE_COMMAND: &str = "pohunek setup";

/// The package id of the assistant context package.
pub(crate) const PACKAGE_ID: &str = ASSISTANT_PACKAGE;

/// The QA-a text for a gap whose cause is [`GapCause::NotListed`]: the index
/// does not list the assistant package for the daemon's core version.
///
/// The daemon version is rendered in; the text holds no placeholder.
#[must_use]
pub(crate) fn not_listed_text(daemon_version: &str) -> String {
    protocol::ProtocolError::assistant_missing_hint(daemon_version)
}

/// The note for an installed assistant bundle `bundle` when the plugin
/// index lists a newer version `listed` for this core, with the command
/// that updates it; `None` when the installed version is the listed one
/// (the forward-compatible case: a later core minor with no new package
/// release is current, not outdated) or not comparable.
pub(crate) fn outdated_note(bundle: &str, listed: &str) -> Option<String> {
    is_older(bundle, listed).then(|| {
        format!(
            "the assistant package {ASSISTANT_PACKAGE} {bundle} is older than the version \
             {listed} the plugin index lists for this core; run `{UPDATE_COMMAND}` on the \
             host that runs the session to install it (a package you disabled or did not \
             select stays as set and the command names the steps)"
        )
    })
}

/// The launch note for a materialized bundle: why it is older than what the
/// serving daemon's verified stored index lists, or why its content targets
/// a newer core than the serving daemon. The listing comes from the daemon
/// (`assistant.materialize`), never from a CLI-side stored copy, so a launch
/// against a remote daemon is answered about that daemon's host. A bundle
/// older than the listed version keeps the outdated note even when it also
/// names a newer core than the daemon's (the listed version is the newest
/// admitted for that core, so the two never disagree about which to use).
#[must_use]
pub(crate) fn bundle_note(
    bundle: &str,
    daemon_version: &str,
    listed: Option<&protocol::AssistantListing>,
) -> Option<String> {
    let listed_version = listed.and_then(protocol::AssistantListing::version);
    if let Some(listed) = listed_version {
        if is_older(bundle, listed) {
            return outdated_note(bundle, listed);
        }
    }
    core_mismatch_note(bundle, daemon_version, listed_version)
}

/// The note for a bundle whose content targets a newer core minor than the
/// serving daemon's: the bundle's `major.minor` is the core minor it was
/// built against (see the index entry's core range floor), so a mismatch
/// names the bundle's core against the daemon's and, when the daemon lists
/// a version for its own core, names that instead. Non-semantic inputs and
/// an equal or older bundle core stay quiet: a bundle built for an older
/// core is the ordinary compatibility case.
#[must_use]
pub(crate) fn core_mismatch_note(
    bundle: &str,
    daemon_version: &str,
    listed: Option<&str>,
) -> Option<String> {
    let bundle_core = bundle_core_pair(bundle)?;
    let daemon_core = bundle_core_pair(daemon_version)?;
    if bundle_core <= daemon_core {
        return None;
    }
    let remedy = match listed {
        Some(listed) => format!(
            "; run `pohunek plugin select {ASSISTANT_PACKAGE}@{listed}` to use \
             the version the index lists for this daemon's core"
        ),
        None => String::new(),
    };
    Some(format!(
        "the assistant package {ASSISTANT_PACKAGE} {bundle} is built for core \
         {bundle_major}.{bundle_minor} but the daemon that serves it is core \
         {daemon_major}.{daemon_minor}; it still runs, but content built for this \
         daemon's core may know newer daemon behaviour{remedy}",
        bundle_major = bundle_core.0,
        bundle_minor = bundle_core.1,
        daemon_major = daemon_core.0,
        daemon_minor = daemon_core.1,
    ))
}

/// The `(major, minor)` core pair a semantic version names, ignoring patch
/// and prerelease (the daemon version of a development build still names
/// its release triple's pair).
fn bundle_core_pair(version: &str) -> Option<(u64, u64)> {
    let parsed = semver::Version::parse(version).ok()?;
    Some((parsed.major, parsed.minor))
}

/// Whether `current` is a semantic version lower than `listed`; a version
/// that is not semantic is never older.
pub(crate) fn is_older(current: &str, listed: &str) -> bool {
    match (
        semver::Version::parse(current),
        semver::Version::parse(listed),
    ) {
        (Ok(current), Ok(listed)) => current.cmp_precedence(&listed).is_lt(),
        _ => false,
    }
}

/// Installs the previewed package; the error is the detail of the gap.
/// Entries match against `daemon_core` (this build's core version when
/// `None`) so the install stages what the daemon's core can use.
/// Why an install of the previewed package failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstallFailure {
    /// The gap detail.
    pub(crate) detail: String,
    /// Whether the daemon restored a faulted root (repaired the installed
    /// record) instead of recording a new package.
    pub(crate) root_restored: bool,
}

pub(crate) async fn install(
    client: &mut Client,
    version: &str,
    digest: &str,
    index_url: Option<&str>,
    daemon_core: Option<&semver::Version>,
) -> Result<(), InstallFailure> {
    let failure = |detail: String| InstallFailure {
        detail,
        root_restored: false,
    };
    require_context_install(client)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let pinned = protocol::PackageVersion::parse(version)
        .map_err(|error| failure(format!("the previewed version is invalid: {error}")))?;
    let wanted = request(Some(&pinned)).map_err(|error| failure(error.to_string()))?;
    let staged = plugin_index::stage(&wanted, index_url, daemon_core)
        .await
        .map_err(|error| failure(error.to_string()))?;
    if staged.resolved.digest.as_str() != digest {
        return Err(failure(format!(
            "the index now lists digest {} for {}, not the previewed {digest}; nothing was installed",
            staged.resolved.digest.as_str(),
            staged.resolved.pinned()
        )));
    }
    let installed = client
        .call::<method::PackageInstall>(PackageInstallParams {
            archive_path: staged.archive_path.clone(),
            trust: PackageTrust::Index {
                index_path: staged.index_path.clone(),
            },
            enable: true,
            select: true,
            dry_run: false,
            accept_commands: false,
        })
        .await
        .map_err(|error| failure(error.to_string()))?;
    if installed.package.digest.as_str() != digest {
        return Err(failure(
            "the daemon installed a digest other than the previewed one".to_owned(),
        ));
    }
    let listed = plugin::list(client)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let serving = listed
        .packages
        .iter()
        .any(|info| info.digest == staged.resolved.digest && serves(info));
    if serving {
        Ok(())
    } else {
        Err(InstallFailure {
            detail: "the package installed but is not enabled and selected".to_owned(),
            root_restored: installed.status == protocol::PackageInstallStatus::RootRestored,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{bundle_note, core_mismatch_note};
    use protocol::{AssistantListing, AssistantListingUnavailable};

    fn listed(version: &str) -> AssistantListing {
        AssistantListing::Version {
            version: version.to_owned(),
        }
    }

    fn unavailable(cause: AssistantListingUnavailable) -> AssistantListing {
        AssistantListing::Unavailable { unavailable: cause }
    }

    #[test]
    fn bundle_note_names_the_daemon_listed_newer_version() {
        let note = bundle_note("0.45.0", "0.46.1", Some(&listed("0.46.2"))).expect("note");
        assert!(note.contains("0.46.2"), "{note}");
        assert!(note.contains("pohunek.context.assistant 0.45.0"), "{note}");
    }

    #[test]
    fn bundle_note_is_quiet_when_current_or_unlisted() {
        assert_eq!(
            bundle_note("0.46.2", "0.46.1", Some(&listed("0.46.2"))),
            None
        );
        assert_eq!(
            bundle_note(
                "0.45.0",
                "0.46.1",
                Some(&unavailable(AssistantListingUnavailable::NoStoredIndex))
            ),
            None
        );
        assert_eq!(
            bundle_note(
                "0.45.0",
                "0.46.1",
                Some(&unavailable(AssistantListingUnavailable::Expired))
            ),
            None
        );
        assert_eq!(bundle_note("0.45.0", "0.46.1", None), None);
    }

    #[test]
    fn core_mismatch_note_names_bundle_and_daemon_cores() {
        let note = core_mismatch_note("0.46.2", "0.45.3", Some("0.45.0")).expect("note");
        assert!(
            note.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains("core 0.46"),
            "{note}"
        );
        assert!(
            note.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains("core 0.45"),
            "{note}"
        );
        assert!(
            note.contains("pohunek plugin select pohunek.context.assistant@0.45.0"),
            "{note}"
        );
        assert_eq!(core_mismatch_note("0.44.1", "0.45.3", None), None);
        assert_eq!(core_mismatch_note("0.45.9", "0.45.3", None), None);
        assert_eq!(core_mismatch_note("not-semver", "0.45.3", None), None);
    }

    #[test]
    fn bundle_note_falls_back_to_the_core_note_when_not_outdated() {
        let note = bundle_note("0.46.2", "0.45.3", Some(&listed("0.45.0"))).expect("note");
        assert!(
            note.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains("core 0.46"),
            "{note}"
        );
    }
}
