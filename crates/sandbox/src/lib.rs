//! Sandboxed sessions: the provider contract, the machine plan and the jail
//! every host process of a sandbox runs in.
//!
//! A sandbox runs a session's program in a virtual machine with no network
//! card and no shared folder. Providers are compiled in: the provider is the
//! security boundary, so there is no plugin interface for it.

// Rust guideline compliant 2026-12-22

#![forbid(unsafe_code)]

mod artifact;
mod checkout;
mod contract;
pub mod control;
mod deadline;
pub mod egress;
pub mod filter;
pub mod firecracker;
pub mod gate;
mod handoff;
mod host;
pub mod host_command;
pub mod import;
pub mod initrd;
pub mod jail;
pub mod login;
mod plan;
pub mod probe;
pub mod relay;
pub mod tools;

pub use artifact::{verify, Stamp};
pub use checkout::{Checkout, ExtraRef};
pub use contract::{
    LaunchCommand, Provider, Readiness, ReapOutcome, SandboxError, StopOutcome, VmLimits,
};
pub use host::{jail_refusal, Vendor};
pub use plan::{
    Artifact, ClaudeHandover, Digest, InstanceId, LoginUse, Plan, PlanError, VsockPort, MAX_CPUS,
    MAX_MEMORY_MIB, MIN_MEMORY_MIB,
};

/// Keeps build-time feature markers linked into the final binary so release
/// checks can inspect shipped executables under link-time dead stripping.
pub fn retain_build_markers() {
    #[cfg(feature = "stand-in-origins")]
    let _ = std::hint::black_box(login::STAND_IN_ORIGINS_MARKER);
}
