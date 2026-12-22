//! Scenarios of the sandbox crate.

mod files;
mod gate;
#[cfg(target_os = "linux")]
mod jail;
mod plan;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod vm;
