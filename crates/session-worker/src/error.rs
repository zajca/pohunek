//! Defines the worker's top-level typed error.

// Rust guideline compliant 2026-09-24

use std::path::PathBuf;

use crate::identity::RejectReason;
use crate::{ConfigError, JournalError, PtyError, ServiceConfigError};

/// Failure while starting or serving one worker.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    /// Worker policy is invalid.
    #[error("invalid worker configuration: {0}")]
    Config(#[from] ConfigError),
    /// XDG path resolution failed.
    #[error("failed to resolve worker paths: {0}")]
    Paths(#[from] pohunek_platform::paths::PathError),
    /// A trusted descriptor-relative filesystem operation failed.
    #[error("trusted filesystem operation failed: {0}")]
    TrustedFilesystem(#[from] pohunek_platform::filesystem::FsError),
    /// A session identifier is unsafe.
    #[error("invalid managed session id `{0}`")]
    InvalidSessionId(String),
    /// A worker identifier is unsafe.
    #[error("invalid worker id `{0}`")]
    InvalidWorkerId(String),
    /// A worker generation token is malformed.
    #[error("invalid worker generation `{0}`")]
    InvalidGeneration(String),
    /// The service configuration file cannot be trusted.
    #[error(transparent)]
    ServiceConfig(#[from] ServiceConfigError),
    /// The running worker executable could not be identified.
    #[error("cannot identify the worker executable: {source}")]
    Executable {
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// A required filesystem operation failed.
    #[error("worker filesystem operation failed for {}: {source}", path.display())]
    Filesystem {
        /// Affected path.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Bounded structured logging could not be initialized.
    #[error("failed to initialize bounded worker logging: {0}")]
    Logging(#[from] pohunek_platform::logging::Error),
    /// The private Unix endpoint failed.
    #[error("worker socket operation failed for {}: {source}", path.display())]
    Socket {
        /// Affected socket path.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Durable worker state failed.
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// PTY setup or operation failed.
    #[error(transparent)]
    Pty(#[from] PtyError),
    /// Private protocol handling failed.
    #[error("worker protocol failed: {0}")]
    Protocol(String),
    /// Processes marked with a runtime ID could not be proven gone.
    #[error("runtime {runtime_id} cleanup is unconfirmed: {detail}")]
    RuntimeCleanup {
        /// Runtime whose marked processes were swept.
        runtime_id: String,
        /// Why the sweep could not confirm the cleanup.
        detail: String,
    },
    /// The connecting peer could not be bound to a trusted process identity.
    #[error("worker peer identity rejected: {reason}")]
    PeerIdentity {
        /// Stable, payload-free rejection code.
        reason: RejectReason,
    },
    /// No valid controller initialized the worker in time.
    #[error("worker initialization deadline elapsed")]
    InitializeTimeout,
}
