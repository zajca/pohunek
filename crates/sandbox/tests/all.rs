//! Scenarios of the sandbox crate.

#[cfg(target_os = "linux")]
mod egress;
mod files;
mod filter;
mod gate;
#[cfg(target_os = "linux")]
mod import;
#[cfg(target_os = "linux")]
mod jail;
mod login;
#[cfg(target_os = "linux")]
mod netns;
mod plan;
mod probe;
#[cfg(target_os = "linux")]
mod relay;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod vm;
