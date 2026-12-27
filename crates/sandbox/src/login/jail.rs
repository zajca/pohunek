//! Jail setup of the login HTTP proxy role.
//!
//! The proxy shares the host's network, so it restricts its own sockets before
//! it starts any other thread: only IPv4, IPv6 and netlink route sockets stay
//! open, with no Unix sockets, socket pairs or `io_uring`. It also keeps itself
//! out of core dumps and tracing.

// Rust guideline compliant 2026-12-22

use std::io;

/// Restricts what the proxy process can do with itself before it serves.
///
/// It disables core dumps, marks the process not dumpable and installs the
/// socket filter of [`crate::egress::restrict_sockets`]. Call it before the
/// first other thread exists.
///
/// # Errors
///
/// Returns an error when a resource limit, `prctl` or the socket filter is
/// refused.
pub fn restrict() -> io::Result<()> {
    no_core_dump()?;
    not_dumpable()?;
    restrict_sockets()
}

#[cfg(target_os = "linux")]
fn restrict_sockets() -> io::Result<()> {
    crate::egress::restrict_sockets()
}

#[cfg(not(target_os = "linux"))]
fn restrict_sockets() -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(target_os = "linux")]
fn no_core_dump() -> io::Result<()> {
    rustix::process::setrlimit(
        rustix::process::Resource::Core,
        rustix::process::Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    )?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn no_core_dump() -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(target_os = "linux")]
fn not_dumpable() -> io::Result<()> {
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn not_dumpable() -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}
