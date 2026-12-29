//! Owns one durable PTY runtime independently from `pohunekd`.
//!
//! The worker keeps the PTY master, child identity, output history, terminal
//! model, input deduplication state, and durable outcome journal alive while the
//! control-plane daemon is absent. Public clients never connect to this crate
//! directly; [`Server`] exposes the private owner-only Unix protocol used by
//! `pohunekd`.

// Three helpers opt back in with a localized `#[expect(unsafe_code)]` and
// document the invariant they rely on. Two live in `pty`: `portable-pty` exposes
// the PTY master only as a raw descriptor, and Darwin's `TIOCOUTQ` query is
// reachable only through rustix's unsafe typed `ioctl`. One lives in
// `child_spawn`: `std::process::Command::pre_exec` is unsafe, and the child-side
// session setup needs libc calls with no safe wrapper. The rest of the crate
// stays free of unsafe code.
#![deny(unsafe_code)]

// Rust guideline compliant 2026-10-14

#[cfg(test)]
pohunek_test_support::hold_image!();

mod background;
mod child_spawn;
mod config;
mod error;
mod handshake;
mod identity;
mod input;
mod journal;
mod launch;
mod lease;
mod master_writer;
mod notification;
mod output;
mod placement;
mod prefix_stream;
mod probe;
mod pty;
mod query;
mod server;
mod service;
mod side_effects;
#[cfg(test)]
mod test_support;

#[doc(inline)]
pub use config::{ConfigError, WorkerConfig};
#[doc(inline)]
pub use error::WorkerError;
#[doc(inline)]
pub use identity::RejectReason;
#[doc(inline)]
pub use input::{
    InputError, InputFragment, InputPlan, InputWriter, WriteCoordinator, WriteReceipt,
};
#[doc(inline)]
pub use journal::{
    ActiveIdentity, ChildIdentity, Journal, JournalError, JournalRecord, LaunchIdentity,
    LoadedJournal, NativeReferenceClaim, OutdatedJournal, PendingLaunchClaim, ReleasedIdentity,
    RuntimeOutcome, RuntimePhase, WorkerManager, WorkerOrigin, JOURNAL_SCHEMA_VERSION,
};
#[doc(inline)]
pub use lease::{ControllerLease, LeaseError, LeaseOwner};
#[doc(inline)]
pub use output::{
    ObservationPage, OutputChunk, OutputEvent, OutputHub, OutputSnapshot, OutputSubscriber,
    RingError, TerminalChunk,
};
#[doc(inline)]
pub use pohunek_terminal::TerminalSnapshot;
#[doc(inline)]
pub use pty::{Command, Exit, ProcessIdentity, PtyError, PtyOwner};
// Test-only seams for the worker's integration tests (M-TEST-UTIL); never
// enabled by a release build.
#[cfg(feature = "test-util")]
pub use query::{AttachStreamGuard, AttachedStreams};
#[cfg(feature = "test-util")]
pub use server::TerminalCommitHold;
#[doc(inline)]
pub use server::{run, wire_terminal, Server, ServerArgs, ServerHandle};
// Measurement seam for tests/output_path_cost.rs; not a client API.
#[doc(hidden)]
pub use server::write_output_event;
#[doc(inline)]
pub use service::{load_service_config, log_unknown_service_keys, ServiceConfigError};
