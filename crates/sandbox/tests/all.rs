//! Scenarios of the sandbox crate.

mod files;
mod filter;
mod gate;
#[cfg(target_os = "linux")]
mod jail;
mod plan;
#[cfg(target_os = "linux")]
mod relay;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod vm;
