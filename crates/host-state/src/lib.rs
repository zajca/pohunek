//! Owner-private durable host-state filesystem primitives.
//!
//! This crate owns path-safe record I/O, the host-state process lock, and the
//! strict identity, approval-key, and governance record codecs. It never
//! depends on the daemon: the daemon mounts it at its historical `host_state`
//! module path, so every host-state format shares the same no-follow,
//! owner-only, crash-safe implementation.

// Rust guideline compliant 2026-09-04

mod approval_key;
mod persistence;
pub mod records;
mod repository;

#[doc(inline)]
pub use persistence::{HostStateDir, HostStateError, HostStateLock, MAX_RECORD_BYTES};
#[doc(inline)]
pub use repository::{HostStateRepository, HostStateRepositoryError, HostStateSnapshot};
