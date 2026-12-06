//! Typed payloads of the runtime package lifecycle methods.
//!
//! The `package.*` methods let the owner inspect and change the runtime
//! packages installed on the host the daemon runs on. They are local-only: the
//! daemon answers them on its local Unix control socket and refuses them on a
//! remote overlay connection, because installing a package extends the
//! owner's launch authority on that machine. A package is addressed by its
//! archive digest; the digest is the content address of the verified root the
//! daemon launches from.
//!
//! The payloads never carry file contents, package paths or secret values: a
//! package root is described by its identity, its trust origin and typed
//! health, never by where it sits on disk.

// Rust guideline compliant 2026-10-12

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    CommandName, ErrorClass, PackageDigest, PackageId, PackageIdentity, ProfileDigest,
    ProtocolError, RuntimeId, SessionId, SetupInfo,
};

/// How an installed package was authorized.
///
/// Mirrors the trust the registry recorded at install time. `explicit_digest`
/// and `link` are local third-party trust; only `official` came through the
/// signed catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageOrigin.ts"))]
pub enum PackageOrigin {
    /// Authorized through the signed official catalog.
    Official,
    /// Installed from an archive the owner pinned by digest.
    ExplicitDigest,
    /// Copied from a developer directory with `package.link`.
    Link,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(PackageOrigin);

/// Why an installed package cannot serve its runtime.
///
/// Typed and text-free so it is safe to log and to show; the daemon log keeps
/// the precise verification cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageFault.ts"))]
pub enum PackageFault {
    /// The package root is missing from disk.
    RootMissing,
    /// The package root has missing, added or modified content or manifest.
    RootModified,
    /// A root entry has the wrong type, mode, owner or link count.
    RootUnsafe,
    /// The root could not be read.
    RootUnreadable,
    /// The package has no `runtime.toml`.
    DescriptorMissing,
    /// The runtime descriptor is not a valid runtime definition.
    DescriptorInvalid,
    /// The descriptor names another package identity than the registry
    /// recorded.
    IdentityMismatch,
    /// The package claims a runtime id the host does not allow it to serve.
    RuntimeNotClaimable,
    /// Another package claims the same runtime id.
    RuntimeConflict,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(PackageFault);

/// Why a package that is not selected cannot become the selected one now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "PackageSelectionBlockReason.ts")
)]
pub enum PackageSelectionBlockReason {
    /// A retained reference (a live, lost or resumable session or a host
    /// profile pin, or an unreadable store line that may pin any installed
    /// version) uses another version of the same package whose
    /// integration handler or hook schema differs, or cannot be determined.
    /// Selecting the package would make the runtime's integration serve two
    /// incompatible handler or schema declarations at once.
    IncompatibleWithRetained,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(PackageSelectionBlockReason);

/// A package that stays installed but not selected, and what holds it back.
///
/// The state is derived from the registry and the references that exist now,
/// never stored: it disappears on the first listing after the last reference
/// to `retained` is gone, and the package is then selectable again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageSelectionBlock.ts"))]
pub struct PackageSelectionBlock {
    /// Why the package cannot be selected.
    pub reason: PackageSelectionBlockReason,
    /// The referenced digest of the same package whose integration the package
    /// is not compatible with; the lowest such digest when several are.
    pub retained: PackageDigest,
}

/// One installed package as the registry records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageInfo.ts"))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the wire form reports independent facts about one installed package"
)]
pub struct PackageInfo {
    /// Digest of the package archive, its content address.
    pub digest: PackageDigest,
    /// Package id and exact version.
    pub package: PackageIdentity,
    /// How the package was authorized.
    pub origin: PackageOrigin,
    /// Whether fresh launches may use the package.
    pub enabled: bool,
    /// Whether the package is the one bare requests of its id resolve to.
    pub selected: bool,
    /// Install time, seconds since the Unix epoch.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub installed_at_unix_seconds: u64,
    /// The runtime the package serves; absent when its descriptor cannot be
    /// loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime_id: Option<RuntimeId>,
    /// Why the package cannot serve; absent when its root verified and its
    /// descriptor loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fault: Option<PackageFault>,
    /// Whether a live, lost or resumable session or a host profile pins the
    /// digest, which keeps it from being uninstalled.
    pub referenced: bool,
    /// Why an installed, unselected package cannot be selected yet; absent
    /// when it is selected or may be selected now. The package stays installed
    /// and never serves a fresh launch while this is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub selection_blocked: Option<PackageSelectionBlock>,
    /// Whether a recorded catalog revoked the digest of this official package.
    /// A revoked package serves no fresh launch, resume or selection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub revoked: bool,
}

/// What a package's runtime descriptor declares, for review before and after
/// installation.
///
/// The program, the fixed arguments and every argument template the daemon can
/// add to a launch (reference passing, resume, the first prompt) are
/// exactly what it will run as the owner, so the owner can review all of them
/// before consenting to an install. The descriptor carries no environment
/// values, setup commands or hooks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageRuntimeInfo.ts"))]
pub struct PackageRuntimeInfo {
    /// The runtime the package serves.
    pub runtime_id: RuntimeId,
    /// Presentation name of the runtime.
    pub display_name: String,
    /// Program the runtime launches.
    pub program: String,
    /// Fixed launch arguments.
    pub args: Vec<String>,
    /// Arguments core appends at a fresh launch to pass the generated native
    /// reference; `{reference}` marks where the reference goes. Absent when
    /// the runtime does not assign its reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub launch_args: Option<Vec<String>>,
    /// Arguments of a native resume, with `{reference}` for the reference.
    /// Absent when the runtime cannot resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub resume_args: Option<Vec<String>>,
    /// Whether the first prompt of a session is appended to the launch
    /// arguments instead of being typed into the terminal. A prompt that
    /// starts with `-` or is a single bare word (ASCII letters, digits,
    /// `-`, `_`, `.`, `:`) is always typed into the terminal.
    pub prompt_argument: bool,
    /// The core-owned version probe the runtime names, if any. The probe runs
    /// the resolved program with arguments core fixes, never package data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub version_probe: Option<String>,
    /// Whether the runtime supports native resume.
    pub resumable: bool,
    /// Always `false`: runtimes cannot fork. The field stays for clients of
    /// earlier releases, which require it.
    pub forkable: bool,
    /// The core-owned integration handler the runtime names, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub integration_handler: Option<String>,
    /// The core-owned hook schema the runtime names, if any. It decides which
    /// hook reports sessions of the runtime may make and must be driven by
    /// `integration_handler`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub hook_schema: Option<String>,
}

/// Who may call a package command.
///
/// Declared by the package and consented to by the owner at install; the
/// daemon enforces it by the transport a call arrives on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "CommandExposure.ts"))]
pub enum CommandExposure {
    /// Only the owner's local control socket reaches the command.
    Local,
    /// The command is also callable by every overlay peer the overlay policy
    /// admits.
    Peers,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one. A client
    /// reads it as the widest exposure.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(CommandExposure);

/// One command a package's descriptor exports, for review before and after
/// installation.
///
/// The program and the fixed arguments are exactly what the daemon runs as the
/// owner when the command is called; a call carries no argument, environment
/// or input of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "CommandInfo.ts"))]
pub struct CommandInfo {
    /// Command name, unique within the package.
    pub name: CommandName,
    /// Package-relative path of the executable the command runs.
    pub program: String,
    /// Fixed arguments, passed literally.
    ///
    /// An argument may contain Unicode format characters (bidirectional
    /// controls, zero-width characters), which the descriptor checks accept. A
    /// consumer that shows the arguments for consent escapes them first, as
    /// the `pohunek` CLI does by printing each argument in its debug form.
    pub args: Vec<String>,
    /// Who may call the command.
    pub expose: CommandExposure,
}

/// How an archive is trusted when it is installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageTrust.ts"))]
pub enum PackageTrust {
    /// The owner pins the archive by digest: local third-party trust. It can
    /// never authorize an official runtime alias.
    ExplicitDigest {
        /// The digest the archive must have.
        digest: PackageDigest,
    },
    /// The signed catalog at `catalog_path` authorizes the archive as an
    /// official package.
    Catalog {
        /// Absolute path of the catalog document on the daemon host.
        catalog_path: String,
    },
    /// The signed plugin index at `index_path` authorizes the archive as an
    /// official plugin package.
    ///
    /// A client sends it only to a host that advertises
    /// `HostCapabilities::package_install_index_supported`; an older daemon
    /// refuses the unknown kind at params decoding.
    Index {
        /// Absolute path of the index document on the daemon host.
        index_path: String,
    },
}

/// Parameters for `package.install`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageInstallParams.ts"))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "wire parameters: each flag is an independent request option"
)]
pub struct PackageInstallParams {
    /// Absolute path of the package archive on the daemon host.
    pub archive_path: String,
    /// How the archive is authorized.
    pub trust: PackageTrust,
    /// Whether the package starts enabled.
    pub enable: bool,
    /// Whether the package becomes the selected one for its package id.
    pub select: bool,
    /// Validate and report without changing anything.
    pub dry_run: bool,
    /// The client renders the package's exported commands for consent. The
    /// daemon refuses an archive whose descriptor declares commands when this
    /// is absent, so a client that cannot show a command's program, arguments
    /// and exposure never installs one unseen. Clients send it only to a host
    /// that advertises `HostCapabilities::package_install_commands_supported`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub accept_commands: bool,
}

/// Parameters for `package.link`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageLinkParams.ts"))]
pub struct PackageLinkParams {
    /// Absolute path of the package directory on the daemon host. Its content
    /// is copied into content-addressed storage; the daemon never loads the
    /// directory itself. The installed package starts disabled and unselected.
    pub directory: String,
    /// Validate and report without changing anything.
    pub dry_run: bool,
    /// Same opt-in as [`PackageInstallParams::accept_commands`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub accept_commands: bool,
}

/// What an install did to the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageInstallStatus.ts"))]
pub enum PackageInstallStatus {
    /// A dry run: the package validated and nothing changed.
    Preview,
    /// The package was extracted and recorded.
    Installed,
    /// The package was already recorded with a verified root.
    AlreadyInstalled,
    /// The package was recorded but its root was missing and was extracted
    /// again.
    RootRestored,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(PackageInstallStatus);

/// Result of `package.install` and `package.link`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageInstallResult.ts"))]
pub struct PackageInstallResult {
    /// What the call did.
    pub status: PackageInstallStatus,
    /// The package as recorded (or as it would be recorded for a preview).
    pub package: PackageInfo,
    /// What the package's runtime descriptor declares; absent for a package
    /// that exports commands only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime: Option<PackageRuntimeInfo>,
    /// The commands the descriptor exports, with their program, arguments and
    /// exposure; absent when it exports none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<CommandInfo>>", optional))]
    pub commands: Vec<CommandInfo>,
    /// The setup entries the descriptor exports, with their program,
    /// arguments and description; absent when it exports none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<SetupInfo>>", optional))]
    pub setup: Vec<SetupInfo>,
    /// Whether the daemon rebuilt its runtime registry after the change.
    pub reloaded: bool,
}

/// Parameters for `package.set_enabled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageSetEnabledParams.ts"))]
pub struct PackageSetEnabledParams {
    /// The package to change.
    pub digest: PackageDigest,
    /// The enabled state to record.
    pub enabled: bool,
}

/// Parameters for `package.select`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageSelectParams.ts"))]
pub struct PackageSelectParams {
    /// The installed package bare requests of its id resolve to afterwards.
    pub digest: PackageDigest,
}

/// Result of `package.set_enabled` and `package.select`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageChangeResult.ts"))]
pub struct PackageChangeResult {
    /// The package after the change.
    pub package: PackageInfo,
    /// Whether the daemon rebuilt its runtime registry after the change.
    pub reloaded: bool,
}

/// Parameters for `package.uninstall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageUninstallParams.ts"))]
pub struct PackageUninstallParams {
    /// The package to remove.
    pub digest: PackageDigest,
    /// Remove a package whose root fails verification. A root that verifies
    /// is refused on this path; uninstall it normally.
    pub remove_modified: bool,
}

/// Result of `package.uninstall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageUninstallResult.ts"))]
pub struct PackageUninstallResult {
    /// The removed package.
    pub digest: PackageDigest,
    /// Whether the daemon rebuilt its runtime registry after the removal.
    pub reloaded: bool,
}

/// Parameters for `package.bind_profile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageBindProfileParams.ts"))]
pub struct PackageBindProfileParams {
    /// Name of the host agent profile: its file name under the agents
    /// directory without `.toml`.
    pub profile: String,
    /// The installed package to pin; it must serve the profile's base runtime
    /// and load without a fault. Absent means the selected, enabled package
    /// that serves the base runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub digest: Option<PackageDigest>,
    /// The pin the caller expects the profile to hold now. When the profile's
    /// current pin differs, the bind is refused with
    /// `package_profile_pin_changed` and nothing is written, a dry run
    /// included. Absent means no condition. A client sends it only when
    /// `host.inspect` reports `HostCapabilities::package_bind_profile_expected_supported`;
    /// an older daemon rejects the unknown parameter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub expected_previous: Option<ExpectedPin>,
    /// Validate and report without changing the profile.
    pub dry_run: bool,
}

/// The pin a profile bind expects to replace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ExpectedPin.ts"))]
pub enum ExpectedPin {
    /// The profile pins no package.
    Unpinned,
    /// The profile pins the package with this digest.
    Pinned {
        /// The digest of the pinned package.
        digest: PackageDigest,
    },
}

/// What a profile bind did to the profile file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageBindStatus.ts"))]
pub enum PackageBindStatus {
    /// A dry run: the pin would change and nothing was written.
    Preview,
    /// The profile now pins the package.
    Bound,
    /// The profile already pinned the package; nothing was written.
    Unchanged,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(PackageBindStatus);

/// Result of `package.bind_profile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageBindProfileResult.ts"))]
pub struct PackageBindProfileResult {
    /// What the call did.
    pub status: PackageBindStatus,
    /// The profile name.
    pub profile: String,
    /// The base runtime the profile extends.
    pub base: RuntimeId,
    /// The digest the profile pinned before the call; absent when it pinned
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub previous: Option<PackageDigest>,
    /// The package the profile pins afterwards (or would pin, for a preview).
    pub package: PackageInfo,
    /// What the package's runtime descriptor declares.
    pub runtime: PackageRuntimeInfo,
    /// Whether the new pin is live. The daemon reads profile files at every
    /// resolution, so a bound profile takes effect at once; a preview and an
    /// unchanged profile report `false`.
    pub reloaded: bool,
}

/// Parameters for `package.create_profile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "PackageCreateProfileParams.ts")
)]
pub struct PackageCreateProfileParams {
    /// Name of the new host agent profile: its file name under the agents
    /// directory without `.toml`.
    pub profile: String,
    /// The base runtime the profile extends: `shell` or a package-served
    /// runtime. A package-served base is pinned to the selected, enabled
    /// package that serves it.
    pub base: RuntimeId,
    /// Absolute path of the agent's config home. It is written as
    /// `[env] <config_home.env> = "<home>"`, where the variable is the one the
    /// base runtime declares. The profile `[env]` holds nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub home: Option<String>,
    /// Launch arguments appended to the program, written as `args`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub args: Vec<String>,
    /// Names of the secret variables a `session.new` fills, written as
    /// `secret_env`. Names only; the values never reach the profile.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub secret_env: Vec<String>,
    /// TOML text whose only root key is `options`: the `[options.<id>]`
    /// tables of the new profile, written after `secret_env` and validated
    /// with the load rules of a launch. Send it only when the daemon reports
    /// `package_create_profile_options_supported`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub options_toml: Option<String>,
    /// Absolute path of the launch program, written as `program`. The daemon
    /// accepts only a plain absolute path of a regular executable file that
    /// only the owner or root can write. Send it only when the daemon reports
    /// `package_create_profile_program_supported`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub program: Option<String>,
    /// The digest of the existing profile file this call replaces. Required
    /// when the name exists; refused when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub replace: Option<ProfileDigest>,
    /// Validate and report without writing.
    pub dry_run: bool,
}

/// Parameters for `package.create_preset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageCreatePresetParams.ts"))]
pub struct PackageCreatePresetParams {
    /// Name of the new preset: its file name under the agents directory
    /// without `.toml`.
    pub profile: String,
    /// The host profile the preset launches; a full profile file, not a
    /// preset or a bare runtime.
    pub parent: String,
    /// Choice id by option id; each must be declared by the parent. An option
    /// it does not name takes the parent's default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<BTreeMap<String, String>>", optional))]
    pub options: BTreeMap<String, String>,
    /// Whether a launch of the preset refuses an option selection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub locked: bool,
    /// The digest of the existing profile file this call replaces. Required
    /// when the name exists; refused when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub replace: Option<ProfileDigest>,
    /// Validate and report without writing.
    pub dry_run: bool,
}

/// What a profile creation did to the profile file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "PackageCreateProfileStatus.ts")
)]
pub enum PackageCreateProfileStatus {
    /// A dry run: nothing was written.
    Preview,
    /// A new profile file was written.
    Created,
    /// An existing profile file was replaced.
    Replaced,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(PackageCreateProfileStatus);

/// Result of `package.create_profile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "PackageCreateProfileResult.ts")
)]
pub struct PackageCreateProfileResult {
    /// What the call did.
    pub status: PackageCreateProfileStatus,
    /// The profile name.
    pub profile: String,
    /// The base runtime the profile extends.
    pub base: RuntimeId,
    /// The package the profile pins; absent for the built-in `shell`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub package: Option<PackageInfo>,
    /// What the pinned package's runtime descriptor declares; absent for the
    /// built-in `shell`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime: Option<PackageRuntimeInfo>,
    /// The name of the `[env]` variable that carries `home`; absent when no
    /// home was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub home_env: Option<String>,
    /// The exact bytes of the profile file. Its values are the home path,
    /// arguments that passed the credential check, secret names and, with
    /// `options_toml`, the `[options]` tables: labels, choice arguments and
    /// choice `env` values that passed the load rules. A preset's text holds
    /// its labels, its parent, its choices and `locked`. The choice `env`
    /// values are profile values: like the file itself, never log them.
    pub text: String,
    /// Digest of `text`.
    pub file_digest: ProfileDigest,
    /// Digest of the file this call replaced; absent for a new profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub previous: Option<ProfileDigest>,
}

/// Parameters for `package.remove_profile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "PackageRemoveProfileParams.ts")
)]
pub struct PackageRemoveProfileParams {
    /// Name of the host profile or preset: its file name under the agents
    /// directory without `.toml`.
    pub profile: String,
    /// The digest of the profile file's current bytes, as
    /// `plugin profile list --json --all` reports it; any other file version
    /// is left as found.
    pub digest: ProfileDigest,
}

/// Result of `package.remove_profile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "PackageRemoveProfileResult.ts")
)]
pub struct PackageRemoveProfileResult {
    /// The removed profile's name.
    pub profile: String,
    /// Digest of the removed file.
    pub file_digest: ProfileDigest,
}

/// Result of `package.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageListResult.ts"))]
pub struct PackageListResult {
    /// Number of committed registry changes.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub generation: u64,
    /// Installed packages in ascending digest order.
    pub packages: Vec<PackageInfo>,
}

/// Parameters for `package.inspect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageInspectParams.ts"))]
pub struct PackageInspectParams {
    /// The installed package to inspect.
    pub digest: PackageDigest,
}

/// Result of `package.inspect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageInspectResult.ts"))]
pub struct PackageInspectResult {
    /// The package record and its health.
    pub package: PackageInfo,
    /// What the descriptor declares; absent when the descriptor cannot be
    /// loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime: Option<PackageRuntimeInfo>,
    /// The commands the descriptor exports, with their program, arguments and
    /// exposure; absent when the descriptor exports none or cannot be loaded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<CommandInfo>>", optional))]
    pub commands: Vec<CommandInfo>,
    /// The setup entries the descriptor exports; absent when it exports none
    /// or cannot be loaded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<SetupInfo>>", optional))]
    pub setup: Vec<SetupInfo>,
    /// Set when the descriptor loaded and exports no runtime (commands only,
    /// or a context directory), so a missing `runtime` is not a fault. A reply without it says nothing about the
    /// descriptor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub commands_only: bool,
}

/// Parameters for `plugin.index.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PluginIndexApplyParams.ts"))]
pub struct PluginIndexApplyParams {
    /// Absolute path of the staged plugin index document on the daemon host.
    pub index_path: String,
    /// Replace a damaged `index-state.json` (explicit operator step).
    /// Defaults to `false`; when absent the field is omitted on the wire.
    #[serde(default, skip_serializing_if = "is_false")]
    pub repair_state: bool,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if expects &bool"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// Result of `plugin.index.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PluginIndexApplyResult.ts"))]
pub struct PluginIndexApplyResult {
    /// The recorded index sequence.
    pub sequence: u64,
    /// The schema of the stored document.
    pub schema_version: u64,
    /// Unix second from which the stored document expires.
    pub expires_at: u64,
    /// Number of entries the stored document lists.
    pub entries: u64,
    /// Daemon-clock second the document was stored at.
    pub stored_at: u64,
}

/// Parameters for `package.doctor`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageDoctorParams.ts"))]
pub struct PackageDoctorParams {
    /// Restrict the report to the versions of one package id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub package: Option<PackageId>,
}

/// What a doctor finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageFindingKind.ts"))]
pub enum PackageFindingKind {
    /// An installed package cannot serve its runtime; see `fault`.
    Fault,
    /// A package root sits on disk without a registry record. Installing the
    /// same archive again adopts it after verification.
    UnregisteredRoot,
    /// A session or host profile pins a digest the registry does not record.
    PinnedNotInstalled,
    /// An installed, unselected package cannot be selected while a retained
    /// reference uses an incompatible version of the same package; see
    /// `blocked_by`.
    SelectionBlocked,
    /// An installed official package carries a digest that a recorded catalog
    /// revoked. It serves no fresh launch, resume or selection; sessions that
    /// already run from it keep running.
    Revoked,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(PackageFindingKind);

/// One doctor finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageFinding.ts"))]
pub struct PackageFinding {
    /// What the finding is about.
    pub kind: PackageFindingKind,
    /// The package digest concerned.
    pub digest: PackageDigest,
    /// The recorded identity; absent for an unregistered root or an unknown
    /// pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub package: Option<PackageIdentity>,
    /// The typed fault of a [`PackageFindingKind::Fault`] finding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fault: Option<PackageFault>,
    /// Whether a session or host profile pins the digest.
    pub referenced: bool,
    /// The retained digest a [`PackageFindingKind::SelectionBlocked`] finding
    /// waits on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub blocked_by: Option<PackageDigest>,
    /// The sessions that still run from the digest of a
    /// [`PackageFindingKind::Revoked`] finding; empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<SessionId>>"))]
    pub running_sessions: Vec<SessionId>,
}

/// Result of `package.doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PackageDoctorResult.ts"))]
pub struct PackageDoctorResult {
    /// Number of committed registry changes.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub generation: u64,
    /// Every problem found; empty when everything verified.
    pub findings: Vec<PackageFinding>,
}

/// Why a `package.*` request was refused.
///
/// Each kind is one stable wire error code. The messages are fixed text: they
/// carry no path, no archive or package content and no caller-supplied value,
/// so they are safe to log and to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PackageErrorKind {
    /// The request arrived on a remote overlay connection.
    LocalOnly,
    /// The archive is not a valid canonical package archive, breaks a limit
    /// or has another digest than the trust names.
    ArchiveInvalid,
    /// The archive file, package directory or catalog could not be read or is
    /// not an absolute path.
    SourceUnreadable,
    /// The trust does not authorize the archive.
    Untrusted,
    /// The host has no catalog trust anchor, so an official package cannot
    /// be authorized.
    TrustUnavailable,
    /// The host's catalog trust anchor exists but cannot be trusted, so an
    /// official package cannot be authorized.
    TrustAnchorInvalid,
    /// The package does not support this core version or platform.
    Incompatible,
    /// The package's runtime descriptor is not a valid runtime definition.
    DescriptorInvalid,
    /// The package id is inside the reserved official `pohunek.` namespace, so
    /// it installs only from the release catalog or the official plugin index.
    PackageIdReserved,
    /// The package claims a runtime id it may not serve.
    RuntimeNotClaimable,
    /// Another package or a built-in runtime serves the runtime id.
    RuntimeConflict,
    /// The digest is not installed.
    NotInstalled,
    /// The package id and version are installed from another archive.
    IdentityInstalled,
    /// The digest is installed under another package identity.
    IdentityConflict,
    /// A session or host profile still pins the digest.
    Referenced,
    /// A metadata-store line that may pin the digest cannot be read, so the
    /// removal cannot be proven safe.
    RetentionUncertain,
    /// The recorded package root fails verification.
    RootInvalid,
    /// The recorded package root verifies, so it is not removed as modified.
    RootIntact,
    /// Another writer holds the package registry.
    Busy,
    /// The package registry or its storage failed.
    RegistryFailed,
    /// The registry holds the maximum number of packages.
    LimitReached,
    /// The change was committed but the runtime registry was not rebuilt.
    ReloadFailed,
    /// The host has no agent profile of the requested name.
    ProfileNotFound,
    /// The profile name fails the daemon's name rule (a single segment of at
    /// most 128 bytes), so a file stored under that name exists but cannot be
    /// loaded or removed. The name is never echoed. Answers the shared
    /// `invalid_name` wire code.
    ProfileNameInvalid,
    /// The profile cannot be rewritten: it fails the daemon's profile
    /// acceptance rule, is a symbolic or hard link, or is not valid TOML.
    ProfileUnusable,
    /// The profile's base runtime is served by a built-in, so there is no
    /// package to pin.
    ProfileBaseBuiltin,
    /// The requested package cannot be pinned by the profile: it is not
    /// installed, is faulted, does not serve the base runtime, or no unique
    /// selected package serves it.
    ProfileTargetInvalid,
    /// The profile changed while it was being rewritten and was left as found.
    ProfileChanged,
    /// The profile's current pin is not the one the request expected to
    /// replace; nothing was changed.
    ProfilePinChanged,
    /// The package's integration handler or hook schema is not compatible with
    /// a version of the same package that is retained by a session or profile
    /// pin, or that is selected; nothing was changed.
    IntegrationIncompatible,
    /// The profile name exists and the request did not name the file digest it
    /// replaces; nothing was written.
    ProfileExists,
    /// The digest the request named is not the existing profile file's digest;
    /// nothing was changed.
    ProfileDigestMismatch,
    /// An argument looks like a credential literal; nothing was written.
    ProfileCredentialLiteral,
    /// The home path is not an absolute plain path, or the base runtime
    /// declares a config home subdirectory; nothing was written.
    ProfileHomeInvalid,
    /// The base runtime declares no config home, so it takes no `home`.
    ProfileHomeUnsupported,
    /// The program is not an absolute path of plain components naming a
    /// regular executable file that its owner or root owns and nobody else can
    /// write, or it is a symbolic link; nothing was written.
    ProfileProgramInvalid,
    /// The agents directory or one of its ancestors is a symbolic link or is
    /// not owner-private; nothing was written.
    ProfileDirUnsafe,
    /// The name is a built-in runtime such as `shell`, which has no profile
    /// file to remove.
    ProfileBuiltin,
    /// The name is a runtime an installed package serves, which has no
    /// profile file to remove.
    ProfilePackageRuntime,
    /// A running session uses the profile; nothing was removed.
    ProfileInUse,
    /// A preset names the profile as its parent; nothing was removed.
    ProfileHasPresets,
    /// The descriptor requires a runtime feature this core does not implement,
    /// or uses a key or compiled id of a feature it does not require.
    RuntimeFeatureUnsupported,
    /// The descriptor declares commands and the request did not opt in with
    /// `accept_commands`, so the client may not be able to show them for
    /// consent.
    CommandsClientUnsupported,
    /// A recorded catalog revoked the package digest, so it serves no fresh
    /// launch, resume or selection until the operator selects another
    /// version.
    Revoked,
    /// The file of recorded revoked package digests cannot be read, so
    /// catalog-authorized packages are refused and no catalog can be recorded
    /// until it is repaired.
    RevocationsUnreadable,
    /// The staged plugin index is invalid or unverifiable.
    IndexInvalid,
    /// The staged plugin index is expired.
    IndexExpired,
    /// The staged plugin index is older than the recorded high-water mark.
    IndexRollback,
    /// The host has no stored plugin index to apply.
    IndexChannelMissing,
    /// The plugin index state file cannot be read, so the reserved runtime
    /// ids cannot be checked and a local install is refused fail-closed.
    IndexStateUnreadable,
}

impl PackageErrorKind {
    /// The stable wire error code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::LocalOnly => "local_only_method",
            Self::ArchiveInvalid => "package_archive_invalid",
            Self::SourceUnreadable => "package_source_unreadable",
            Self::Untrusted => "package_untrusted",
            Self::TrustUnavailable => "official_trust_unavailable",
            Self::TrustAnchorInvalid => "official_trust_anchor_invalid",
            Self::Incompatible => "package_incompatible",
            Self::DescriptorInvalid => "package_descriptor_invalid",
            Self::PackageIdReserved => "package_id_reserved",
            Self::RuntimeNotClaimable => "package_runtime_not_claimable",
            Self::RuntimeConflict => "package_runtime_conflict",
            Self::NotInstalled => "package_not_installed",
            Self::IdentityInstalled => "package_identity_installed",
            Self::IdentityConflict => "package_identity_conflict",
            Self::Referenced => "package_referenced",
            Self::RetentionUncertain => "package_retention_uncertain",
            Self::RootInvalid => "package_root_invalid",
            Self::RootIntact => "package_root_intact",
            Self::Busy => "package_registry_busy",
            Self::RegistryFailed => "package_registry_failed",
            Self::LimitReached => "package_limit_reached",
            Self::ReloadFailed => "package_reload_failed",
            Self::ProfileNotFound => "package_profile_not_found",
            Self::ProfileNameInvalid => "invalid_name",
            Self::ProfileUnusable => "package_profile_unusable",
            Self::ProfileBaseBuiltin => "package_profile_base_builtin",
            Self::ProfileTargetInvalid => "package_profile_target_invalid",
            Self::ProfileChanged => "package_profile_changed",
            Self::ProfilePinChanged => "package_profile_pin_changed",
            Self::ProfileExists => "package_profile_exists",
            Self::ProfileDigestMismatch => "package_profile_digest_mismatch",
            Self::ProfileCredentialLiteral => "package_profile_credential_literal",
            Self::ProfileHomeInvalid => "package_profile_home_invalid",
            Self::ProfileHomeUnsupported => "package_profile_home_unsupported",
            Self::ProfileProgramInvalid => "package_profile_program_invalid",
            Self::ProfileDirUnsafe => "package_profile_dir_unsafe",
            Self::ProfileBuiltin => "package_profile_builtin",
            Self::ProfilePackageRuntime => "package_profile_package_runtime",
            Self::ProfileInUse => "package_profile_in_use",
            Self::ProfileHasPresets => "package_profile_has_presets",
            Self::IntegrationIncompatible => "package_integration_incompatible",
            Self::RuntimeFeatureUnsupported => "runtime_feature_unsupported",
            Self::CommandsClientUnsupported => "package_commands_client_unsupported",
            Self::Revoked => "package_revoked",
            Self::RevocationsUnreadable => "package_revocations_unreadable",
            Self::IndexInvalid => "package_index_invalid",
            Self::IndexExpired => "package_index_expired",
            Self::IndexRollback => "package_index_rollback",
            Self::IndexChannelMissing => "package_index_channel_missing",
            Self::IndexStateUnreadable => "package_index_state_unreadable",
        }
    }

    #[allow(clippy::too_many_lines, reason = "one match arms per error kind")]
    const fn message(self) -> &'static str {
        match self {
            Self::LocalOnly => {
                "runtime package methods are served on the local control socket only"
            }
            Self::ArchiveInvalid => "the package archive is invalid or does not match its digest",
            Self::SourceUnreadable => {
                "the package source or catalog is not an absolute readable path"
            }
            Self::Untrusted => "the package is not authorized by the supplied trust",
            Self::TrustUnavailable => "this host has no catalog trust anchor for official packages",
            Self::TrustAnchorInvalid => {
                "this host's catalog trust anchor cannot be trusted, so official packages are refused"
            }
            Self::Incompatible => "the package does not support this core version or platform",
            Self::DescriptorInvalid => "the package runtime descriptor is not valid",
            Self::PackageIdReserved => {
                "the package id is in the reserved official namespace and installs only from the release catalog or the plugin index"
            }
            Self::RuntimeNotClaimable => "the package may not serve the runtime id it claims",
            Self::RuntimeConflict => "another package or a built-in runtime serves the runtime id",
            Self::NotInstalled => "the package is not installed",
            Self::IdentityInstalled => {
                "the package id and version are already installed from another archive"
            }
            Self::IdentityConflict => "the digest is installed under another package identity",
            Self::Referenced => "a session or host profile still pins the package digest",
            Self::RetentionUncertain => {
                "an unreadable metadata-store line may pin the package digest, so it is not removed"
            }
            Self::RootInvalid => "the installed package root fails verification",
            Self::RootIntact => {
                "the installed package root verifies and is not removed as modified"
            }
            Self::Busy => "the package registry is locked by another writer",
            Self::RegistryFailed => "the package registry or its storage failed",
            Self::LimitReached => "the package registry holds the maximum number of packages",
            Self::ReloadFailed => {
                "the change was committed but the runtime registry was not rebuilt"
            }
            Self::ProfileNotFound => "the host has no agent profile of that name",
            Self::ProfileNameInvalid => {
                "the profile name is not a single segment of at most 128 bytes, so the file stored under it exists but cannot be loaded or removed"
            }
            Self::ProfileUnusable => {
                "the agent profile cannot be rewritten: it fails the profile acceptance rule or is not valid TOML"
            }
            Self::ProfileBaseBuiltin => {
                "the profile's base runtime is served by a built-in, so there is no package to pin"
            }
            Self::ProfileTargetInvalid => {
                "the package cannot be pinned by the profile: it is not installed, is faulted, does not serve the base runtime, or is not the unique selected package"
            }
            Self::ProfileChanged => {
                "the agent profile changed while it was being rewritten and was left as found"
            }
            Self::ProfilePinChanged => {
                "the agent profile pins another package than the request expected to replace, and was left as found"
            }
            Self::ProfileExists => {
                "an agent profile of that name exists and the request did not name its digest"
            }
            Self::ProfileDigestMismatch => {
                "the agent profile is not the file version the request named, and was left as found"
            }
            Self::ProfileCredentialLiteral => {
                "an argument or the home path looks like a credential literal, so no profile was written"
            }
            Self::ProfileHomeInvalid => {
                "the home must be an absolute path of plain components, and the base runtime must declare a plain config home"
            }
            Self::ProfileHomeUnsupported => {
                "the base runtime declares no config home, so the profile takes no home"
            }
            Self::ProfileProgramInvalid => {
                "the program must be an absolute executable file that only its owner or root can write, not a symbolic link"
            }
            Self::ProfileDirUnsafe => {
                "the agents directory or one of its ancestors is a symbolic link or not private to the owner"
            }
            Self::ProfileBuiltin => {
                "the name is a built-in runtime, not a host profile file, so there is nothing to remove"
            }
            Self::ProfilePackageRuntime => {
                "the name is a runtime an installed package serves, not a host profile file, so there is nothing to remove"
            }
            Self::ProfileInUse => {
                "a running session uses the agent profile, so it was left as found"
            }
            Self::ProfileHasPresets => {
                "a preset names the agent profile as its parent, so it was left as found"
            }
            Self::IntegrationIncompatible => {
                "the package's integration handler or hook schema is not compatible with another version of it that is still referenced or selected"
            }
            Self::RuntimeFeatureUnsupported => {
                "the package descriptor requires a runtime feature this core does not support, or uses one without requiring it"
            }
            Self::CommandsClientUnsupported => {
                "the package exports commands and this client did not opt in to reviewing them"
            }
            Self::Revoked => "a recorded package catalog revoked this package digest",
            Self::RevocationsUnreadable => {
                "the recorded revoked package digests cannot be read, so catalog-authorized packages are refused"
            }
            Self::IndexInvalid => "the plugin index is invalid or unverifiable",
            Self::IndexExpired => "the plugin index has expired",
            Self::IndexRollback => "the plugin index is older than the recorded one",
            Self::IndexChannelMissing => "this host has no plugin index channel file beside the daemon executable",
            Self::IndexStateUnreadable => {
                "the plugin index state cannot be read, so the reserved runtime ids cannot be checked"
            },
        }
    }

    const fn recover(self) -> &'static str {
        match self {
            Self::LocalOnly => "run the command on the host that runs the daemon",
            Self::ArchiveInvalid => "rebuild the archive and pass its digest again",
            Self::SourceUnreadable => "pass an absolute path the daemon user can read",
            Self::Untrusted => "check the digest or catalog, or install with an explicit digest",
            Self::TrustUnavailable => "install with an explicit digest instead",
            Self::TrustAnchorInvalid => {
                "run `pohunek doctor` for the fault, fix or reinstall the release bundle's trust anchor file, and restart the daemon"
            }
            Self::Incompatible => "install a package built for this release",
            Self::DescriptorInvalid => "fix the package's runtime.toml and rebuild it",
            Self::PackageIdReserved => {
                "install the package from the release catalog or through the official plugin index"
            }
            Self::RuntimeNotClaimable => {
                "only a catalog-authorized package may serve codex, claude or hermes, and shell is never claimable"
            }
            Self::RuntimeConflict => "disable or uninstall the package that serves the runtime id",
            Self::NotInstalled => "list installed packages and use an installed digest",
            Self::IdentityInstalled => "bump the package version or uninstall the old archive",
            Self::IdentityConflict => "use the digest of the installed package",
            Self::Referenced => "stop or remove the sessions and profiles that pin the digest",
            Self::RetentionUncertain => {
                "stop the daemon, move the unreadable line named in the daemon log out of metadata.jsonl into a backup file, and start the daemon"
            }
            Self::RootInvalid => "reinstall the package, or remove it as modified",
            Self::RootIntact => "uninstall the package without the modified-root option",
            Self::Busy => "retry in a moment",
            Self::RegistryFailed => "run the package doctor and check the state directory",
            Self::LimitReached => "uninstall packages that are no longer needed",
            Self::ReloadFailed => "run the package doctor, then retry or restart the daemon",
            Self::ProfileNotFound => "list the profiles with `pohunek plugin profile list`",
            Self::ProfileNameInvalid => {
                "rename the profile file to a valid name of at most 128 bytes, then retry"
            }
            Self::ProfileUnusable => {
                "make the profile a regular owner-private TOML file with a valid base, then retry"
            }
            Self::ProfileBaseBuiltin => "a profile on a built-in base needs no package pin",
            Self::ProfileTargetInvalid => {
                "install, enable and select a package that serves the base runtime, or pass the digest of one"
            }
            Self::ProfileChanged | Self::ProfilePinChanged => {
                "run the command again to review the profile as it is now"
            }
            Self::ProfileExists => {
                "pass `--replace` with the digest from `pohunek plugin profile list --json`, or choose another name"
            }
            Self::ProfileDigestMismatch => {
                "read the current digest with `pohunek plugin profile list --json` and repeat the command"
            }
            Self::ProfileCredentialLiteral => {
                "remove the literal; pass secrets by name with `--secret-env`"
            }
            Self::ProfileHomeInvalid => {
                "pass an absolute path without `~`, `.` or `..` components"
            }
            Self::ProfileHomeUnsupported => "create the profile without `--home`",
            Self::ProfileProgramInvalid => {
                "pass the absolute path of the executable itself, not a link, and make it writable by you only"
            }
            Self::ProfileDirUnsafe => {
                "make the agents directory a real directory owned by you and writable by you only"
            }
            Self::ProfileBuiltin => "a built-in runtime cannot be removed; name a host profile file",
            Self::ProfilePackageRuntime => {
                "disable or uninstall the package with `pohunek plugin disable` or `pohunek plugin uninstall` instead"
            }
            Self::ProfileInUse => "stop the sessions that run the profile, then retry",
            Self::ProfileHasPresets => {
                "remove the presets of the profile first; `pohunek plugin profile list --all` shows them as `preset of <name>`"
            }
            Self::IntegrationIncompatible => {
                "stop or remove the sessions and unpin the profiles that use the other version, or uninstall it, then retry"
            }
            Self::RuntimeFeatureUnsupported => {
                "upgrade pohunek to a release that implements the feature, or list every feature the descriptor uses in `requires`"
            }
            Self::CommandsClientUnsupported => {
                "upgrade the pohunek CLI or SDK to a release that shows package commands for consent"
            }
            Self::Revoked => {
                "select another installed version with `pohunek plugin select`, or install a release that carries a new package"
            }
            Self::RevocationsUnreadable => {
                "fix the mode or owner of `revoked-digests.json` in the plugin root, or restore a copy of it, then retry; a damaged file, or one a newer release wrote, is cleared by removing it and installing the latest release catalog again, which records its revocations anew (a revocation that no later catalog repeats is lost)"
            }
            Self::IndexInvalid => "stage a signed plugin index document and apply it again",
            Self::IndexExpired | Self::IndexRollback => "refresh the plugin index with `pohunek plugin index refresh`",
            Self::IndexChannelMissing => "run `pohunek plugin index refresh`, or install with an explicit digest instead",
            Self::IndexStateUnreadable => {
                "run `pohunek plugin index refresh --repair-state` to replace the damaged state file, then retry; fix a wrong mode or owner first"
            },
        }
    }

    /// The broad error class.
    #[must_use]
    pub const fn class(self) -> ErrorClass {
        match self {
            Self::LocalOnly | Self::Busy | Self::ReloadFailed => ErrorClass::Daemon,
            Self::TrustUnavailable | Self::TrustAnchorInvalid => ErrorClass::Configuration,
            _ => ErrorClass::Runtime,
        }
    }
}

impl From<PackageErrorKind> for ProtocolError {
    fn from(kind: PackageErrorKind) -> Self {
        Self::new(
            kind.class(),
            kind.code(),
            kind.message(),
            Some(kind.recover().to_owned()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest() -> PackageDigest {
        PackageDigest::parse(&format!("sha256:{}", "a".repeat(64))).expect("valid digest")
    }

    #[test]
    fn trust_is_tagged_and_rejects_unknown_fields() {
        let trust = PackageTrust::ExplicitDigest { digest: digest() };
        let value = serde_json::to_value(&trust).expect("serialize");
        assert_eq!(value["kind"], "explicit_digest");
        assert_eq!(
            serde_json::from_value::<PackageTrust>(value).expect("round trip"),
            trust
        );
        let unknown = serde_json::json!({
            "kind": "catalog",
            "catalog_path": "/c.json",
            "extra": true
        });
        serde_json::from_value::<PackageTrust>(unknown).expect_err("rejected");
    }

    #[test]
    fn install_params_reject_unknown_fields_and_missing_flags() {
        let ok = serde_json::json!({
            "archive_path": "/p.tar.zst",
            "trust": { "kind": "explicit_digest", "digest": digest() },
            "enable": true,
            "select": true,
            "dry_run": false
        });
        serde_json::from_value::<PackageInstallParams>(ok.clone()).expect("complete params");
        let mut extra = ok.clone();
        extra["argv"] = serde_json::json!(["sh"]);
        serde_json::from_value::<PackageInstallParams>(extra).expect_err("rejected");
        let mut missing = ok;
        missing.as_object_mut().expect("object").remove("dry_run");
        serde_json::from_value::<PackageInstallParams>(missing).expect_err("rejected");
    }

    #[test]
    fn bind_profile_params_reject_unknown_fields_and_missing_flags() {
        let ok = serde_json::json!({ "profile": "work", "dry_run": true });
        let parsed =
            serde_json::from_value::<PackageBindProfileParams>(ok.clone()).expect("no digest");
        assert_eq!(parsed.digest, None);
        let mut with_digest = ok.clone();
        with_digest["digest"] = serde_json::json!(digest());
        let parsed = serde_json::from_value::<PackageBindProfileParams>(with_digest.clone())
            .expect("with digest");
        assert_eq!(parsed.digest, Some(digest()));
        assert_eq!(
            serde_json::to_value(&parsed).expect("serialize"),
            with_digest
        );
        let mut extra = ok.clone();
        extra["path"] = serde_json::json!("/x");
        serde_json::from_value::<PackageBindProfileParams>(extra).expect_err("rejected");
        let mut missing = ok;
        missing.as_object_mut().expect("object").remove("dry_run");
        serde_json::from_value::<PackageBindProfileParams>(missing).expect_err("rejected");
        assert_eq!(
            serde_json::to_value(PackageBindStatus::Unchanged).expect("serialize"),
            "unchanged"
        );
    }

    #[test]
    fn error_codes_are_unique_and_convert_with_recovery() {
        use std::collections::BTreeSet;
        let kinds = [
            PackageErrorKind::LocalOnly,
            PackageErrorKind::ArchiveInvalid,
            PackageErrorKind::SourceUnreadable,
            PackageErrorKind::Untrusted,
            PackageErrorKind::TrustUnavailable,
            PackageErrorKind::TrustAnchorInvalid,
            PackageErrorKind::Incompatible,
            PackageErrorKind::DescriptorInvalid,
            PackageErrorKind::PackageIdReserved,
            PackageErrorKind::RuntimeNotClaimable,
            PackageErrorKind::RuntimeConflict,
            PackageErrorKind::NotInstalled,
            PackageErrorKind::IdentityInstalled,
            PackageErrorKind::IdentityConflict,
            PackageErrorKind::Referenced,
            PackageErrorKind::RetentionUncertain,
            PackageErrorKind::RootInvalid,
            PackageErrorKind::RootIntact,
            PackageErrorKind::Busy,
            PackageErrorKind::RegistryFailed,
            PackageErrorKind::LimitReached,
            PackageErrorKind::ReloadFailed,
            PackageErrorKind::ProfileNotFound,
            PackageErrorKind::ProfileUnusable,
            PackageErrorKind::ProfileBaseBuiltin,
            PackageErrorKind::ProfileTargetInvalid,
            PackageErrorKind::ProfileChanged,
            PackageErrorKind::ProfilePinChanged,
            PackageErrorKind::IntegrationIncompatible,
            PackageErrorKind::ProfileExists,
            PackageErrorKind::ProfileDigestMismatch,
            PackageErrorKind::ProfileCredentialLiteral,
            PackageErrorKind::ProfileHomeInvalid,
            PackageErrorKind::ProfileHomeUnsupported,
            PackageErrorKind::ProfileProgramInvalid,
            PackageErrorKind::ProfileDirUnsafe,
            PackageErrorKind::ProfileBuiltin,
            PackageErrorKind::ProfilePackageRuntime,
            PackageErrorKind::ProfileInUse,
            PackageErrorKind::ProfileHasPresets,
            PackageErrorKind::RuntimeFeatureUnsupported,
            PackageErrorKind::CommandsClientUnsupported,
            PackageErrorKind::Revoked,
            PackageErrorKind::RevocationsUnreadable,
        ];
        let codes: BTreeSet<_> = kinds.iter().map(|kind| kind.code()).collect();
        assert_eq!(codes.len(), kinds.len());
        for kind in kinds {
            let error = ProtocolError::from(kind);
            assert_eq!(error.code, kind.code());
            assert!(error.recover.is_some());
            assert!(!error.msg.contains('/'), "messages carry no paths");
        }
        assert_eq!(
            ProtocolError::from(PackageErrorKind::LocalOnly).class,
            ErrorClass::Daemon
        );
    }

    #[test]
    fn faults_and_origins_use_snake_case_wire_names() {
        assert_eq!(
            serde_json::to_value(PackageFault::RuntimeNotClaimable).expect("serialize"),
            "runtime_not_claimable"
        );
        assert_eq!(
            serde_json::to_value(PackageOrigin::ExplicitDigest).expect("serialize"),
            "explicit_digest"
        );
        assert_eq!(
            serde_json::to_value(PackageFindingKind::PinnedNotInstalled).expect("serialize"),
            "pinned_not_installed"
        );
    }

    #[test]
    fn selection_block_is_additive_and_uses_snake_case_wire_names() {
        let info = serde_json::json!({
            "digest": digest(),
            "package": { "id": "acme.runtime.pi", "version": "1.0.0" },
            "origin": "explicit_digest",
            "enabled": true,
            "selected": false,
            "installed_at_unix_seconds": 1,
            "referenced": false
        });
        let plain: PackageInfo = serde_json::from_value(info.clone()).expect("no block");
        assert_eq!(plain.selection_blocked, None);
        let round = serde_json::to_value(&plain).expect("serialize");
        assert!(
            round.get("selection_blocked").is_none(),
            "absent stays absent"
        );

        let mut blocked = info;
        blocked["selection_blocked"] = serde_json::json!({
            "reason": "incompatible_with_retained",
            "retained": digest()
        });
        let parsed: PackageInfo = serde_json::from_value(blocked.clone()).expect("blocked");
        assert_eq!(
            parsed.selection_blocked.as_ref().map(|block| block.reason),
            Some(PackageSelectionBlockReason::IncompatibleWithRetained)
        );
        assert_eq!(serde_json::to_value(&parsed).expect("serialize"), blocked);
        assert_eq!(
            serde_json::to_value(PackageFindingKind::SelectionBlocked).expect("serialize"),
            "selection_blocked"
        );
    }
}
