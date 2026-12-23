//! `sandbox.status` and `sandbox.setup`: whether a host can run sandboxed
//! sessions, and putting the files they need in place.
//!
//! The daemon names the files it runs with and checks every one against its own
//! pins, so a client only fetches and unpacks them.

// Rust guideline compliant 2026-12-22

use serde::{Deserialize, Serialize};

/// How far a host is from running a sandboxed session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxSetupState.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxSetupState {
    /// This daemon does not run sandboxed sessions.
    Off,
    /// Something of the host is missing.
    Unavailable,
    /// The files are not in place or not checked yet.
    NotSetUp,
    /// A sandbox can start.
    Ready,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxSetupState);

/// How a download is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxPacking.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxPacking {
    /// The download is the file.
    Plain,
    /// The file compressed with Zstandard.
    Zstd,
    /// A gzip-compressed tar archive that holds the files.
    TarGzip,
    /// A value from a newer daemon; the client cannot unpack it.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxPacking);

/// A file the daemon takes from the setup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxFile.ts"))]
pub struct SandboxFile {
    /// Its name in the directory given to `sandbox.setup`.
    pub name: String,
    /// Its path in a [`SandboxPacking::TarGzip`] archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub member: Option<String>,
    /// SHA-256 of the unpacked file, in lowercase hexadecimal.
    pub sha256: String,
    /// Size of the unpacked file in bytes.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes: u64,
}

/// A download that provides files the host does not have yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxDownload.ts"))]
pub struct SandboxDownload {
    /// Where it is fetched from, over HTTPS.
    pub url: String,
    /// SHA-256 of the download, in lowercase hexadecimal.
    pub sha256: String,
    /// Size of the download in bytes.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes: u64,
    /// How the files are packed in it.
    pub packing: SandboxPacking,
    /// The files it provides.
    pub files: Vec<SandboxFile>,
}

/// What the machine of a new session is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLimits.ts"))]
pub struct SandboxLimits {
    /// Virtual processors.
    pub cpus: u8,
    /// Memory in MiB.
    pub memory_mib: u32,
    /// Size of the sparse session disk in MiB.
    pub disk_mib: u32,
}

/// Answer of `sandbox.status` and of a `sandbox.setup` that ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxStatus.ts"))]
pub struct SandboxStatus {
    /// Where the host stands.
    pub state: SandboxSetupState,
    /// What is missing, when something is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub what: Option<String>,
    /// One step the owner can copy to fix it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub remedy: Option<String>,
    /// Version of the virtual machine monitor of a ready host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub version: Option<String>,
    /// What a setup still has to fetch; empty when nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub downloads: Vec<SandboxDownload>,
    /// What of the owner's tools the last build of a ready host left out, one
    /// sentence each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub tools_left_out: Vec<String>,
    /// What the machine of a new session is given; absent where this daemon
    /// runs no sandboxed sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub limits: Option<SandboxLimits>,
    /// SHA-256 of the root image a new session boots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub image: Option<String>,
    /// What to know of the host's kernel, when its version predates fixes a
    /// sandbox relies on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub kernel_warning: Option<String>,
}

/// Parameters of `sandbox.setup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxSetupParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SandboxSetupParams {
    /// Absolute directory on the daemon's host that holds the unpacked files
    /// under their names; empty when `sandbox.status` lists no download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub source_directory: Option<String>,
}
