//! Durable session-worker supervision and connections.
//!
//! Production workers are native jobs of the target's service manager
//! (transient systemd user units on Linux, launchd jobs on macOS), one job per
//! worker generation. This module owns job lifecycles and daemon-to-worker
//! connections; it never owns a PTY or agent child process.

// Rust guideline compliant 2026-09-24

mod answer_deadline;
mod client;
pub(crate) mod environment;
mod launcher;
pub mod lifecycle;
pub mod manager_path;
pub(crate) mod retirement;
#[cfg(test)]
mod sim_tests;
mod transport;

pub use client::{
    DataStream, DimensionUpdate, ExchangeDeadlines, ExchangeOrder, ExchangePhase, SentAt,
    StopWaits, Worker, WorkerError,
};
pub(crate) use client::{SearchedOutput, WriteReservation};
pub use environment::{EnvironmentSource, LaunchEnvironment};
#[cfg(test)]
pub use launcher::{InProcessWorkerLauncher, SimWorkerLauncher};
pub use launcher::{
    SubprocessWorkerLauncher, WorkerLaunchError, WorkerLaunchFuture, WorkerLauncher,
};
pub use lifecycle::{SubprocessWorkerEnvironment, SupervisionConfig};
pub(crate) use manager_path::SearchPath;
pub use manager_path::{
    FollowGate, ManagerEnvironment, ManagerFuture, ManagerPath, ManagerReadError,
};
pub use transport::{WorkerDialer, WorkerReadHalf, WorkerStream, WorkerWriteHalf};
