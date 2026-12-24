//! The released files sandboxed sessions boot, as `scripts/sandbox-vm.pin.toml`
//! pins them.

// Rust guideline compliant 2026-12-22

use protocol::{SandboxDownload, SandboxFile, SandboxPacking};
use serde::Deserialize;

const PIN_FILE: &str = include_str!("../../../../scripts/sandbox-vm.pin.toml");

/// Names under which the files are installed.
pub(super) const MONITOR: &str = "firecracker";
pub(super) const HELPER: &str = "cpu-template-helper";
pub(super) const KERNEL: &str = "kernel-x86_64";
pub(super) const ROOT_DISK: &str = "rootfs-x86_64.ext4";

#[derive(Debug, Deserialize)]
struct Firecracker {
    url: String,
    sha256: String,
    bytes: u64,
    monitor_member: String,
    monitor_sha256: String,
    monitor_bytes: u64,
    helper_member: String,
    helper_sha256: String,
    helper_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct Kernel {
    url: String,
    sha256: String,
    bytes: u64,
}

#[derive(Debug, Deserialize)]
struct Rootfs {
    url: String,
    sha256: String,
    bytes: u64,
    unpacked_sha256: String,
    unpacked_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct PinFile {
    firecracker: Firecracker,
    kernel: Kernel,
    rootfs: Rootfs,
}

/// Every download with the files it provides.
///
/// # Panics
///
/// Panics when the embedded pin file is not understood, which a build cannot
/// ship: every scenario of the setup reads it.
pub(super) fn downloads() -> Vec<SandboxDownload> {
    let pins: PinFile = toml::from_str(PIN_FILE).expect("the embedded pin file is well formed");
    let file = |name: &str, member: Option<String>, sha256: String, bytes: u64| SandboxFile {
        name: name.to_owned(),
        member,
        sha256,
        bytes,
    };
    let firecracker = pins.firecracker;
    let kernel = pins.kernel;
    let rootfs = pins.rootfs;
    vec![
        SandboxDownload {
            url: firecracker.url,
            sha256: firecracker.sha256,
            bytes: firecracker.bytes,
            packing: SandboxPacking::TarGzip,
            files: vec![
                file(
                    MONITOR,
                    Some(firecracker.monitor_member),
                    firecracker.monitor_sha256,
                    firecracker.monitor_bytes,
                ),
                file(
                    HELPER,
                    Some(firecracker.helper_member),
                    firecracker.helper_sha256,
                    firecracker.helper_bytes,
                ),
            ],
        },
        SandboxDownload {
            url: kernel.url,
            sha256: kernel.sha256.clone(),
            bytes: kernel.bytes,
            packing: SandboxPacking::Plain,
            files: vec![file(KERNEL, None, kernel.sha256, kernel.bytes)],
        },
        SandboxDownload {
            url: rootfs.url,
            sha256: rootfs.sha256,
            bytes: rootfs.bytes,
            packing: SandboxPacking::Zstd,
            files: vec![file(
                ROOT_DISK,
                None,
                rootfs.unpacked_sha256,
                rootfs.unpacked_bytes,
            )],
        },
    ]
}
