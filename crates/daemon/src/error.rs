//! Typed daemon errors.
//!
//! These cover daemon startup/runtime failures (path resolution, socket setup,
//! single-instance lock, framing). They map to the `configuration`/`daemon`
//! error classes from `docs/architecture.md` "Error Handling". Per the project
//! rule, no runtime-fallible path uses `unwrap()`; everything returns one of
//! these.

use std::io;
use std::net::IpAddr;
use std::path::PathBuf;

/// Daemon-level error.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// A required environment variable is missing. Fail fast, never invent a
    /// path (project rule: no silent invented defaults).
    #[error("required environment variable {var} is not set (no safe default exists)")]
    MissingEnv {
        /// The missing variable name.
        var: String,
    },

    /// A configured application path violates the shared platform contract.
    #[error("invalid application path configuration: {0}")]
    Paths(#[source] pohunek_platform::paths::PathError),

    /// A trusted descriptor-relative filesystem operation failed.
    #[error("trusted filesystem operation failed: {0}")]
    TrustedFilesystem(#[from] pohunek_platform::filesystem::FsError),

    /// An environment variable was present but not one of the accepted values.
    #[error("environment variable {var} has invalid value {value:?}; expected {expected}")]
    InvalidEnv {
        /// The invalid variable name.
        var: String,
        /// The invalid raw value.
        value: String,
        /// Human-readable accepted value set.
        expected: &'static str,
    },

    /// Another daemon already holds the single-instance lock.
    #[error("another pohunek daemon is already running (lock held: {lock})")]
    AlreadyRunning {
        /// The lock file path.
        lock: PathBuf,
    },

    /// Failed to create or set permissions on a directory.
    #[error("failed to prepare directory {path}: {source}")]
    Directory {
        /// The directory path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// The metadata store has a schema this daemon cannot use (newer than the
    /// binary, or without a kept migration path).
    #[error("{0}")]
    StoreSchema(#[from] crate::store::StoreSchemaError),

    /// The metadata store could not be read, backed up, or migrated at startup.
    #[error("failed to migrate metadata store {path}: {source}")]
    StoreMigration {
        /// The store path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// Bounded structured logging could not be initialized.
    #[error("failed to initialize bounded structured logging: {0}")]
    Logging(#[from] pohunek_platform::logging::Error),

    /// The global tracing subscriber was already initialized.
    #[error("failed to install structured logging subscriber: {0}")]
    LoggingSubscriber(String),

    /// Failed to bind, configure, or operate the Unix socket.
    #[error("socket error at {path}: {source}")]
    Socket {
        /// The socket path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// Failed to acquire or operate the single-instance lock file.
    #[error("lock error at {path}: {source}")]
    Lock {
        /// The lock file path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// The resolved overlay bind address was rejected (fails closed). The remote
    /// TCP control listener only ever binds an address inside the selected
    /// overlay's trusted range; any other address is refused before a socket.
    #[error("refusing to bind control listener to non-overlay address {addr}: {reason}")]
    OverlayBind {
        /// The rejected bind address.
        addr: IpAddr,
        /// Why the address was rejected (from the overlay validator).
        reason: String,
    },

    /// `overlays.toml` or the remote port override is unusable.
    ///
    /// The message carries the stable `overlay_configuration_invalid` code the
    /// CLI reports for the same failure, so an operator greps one name.
    #[error("overlay_configuration_invalid: {0}")]
    OverlayConfiguration(#[source] pohunek_client::ClientError),

    /// A configured overlay listener supervisor stopped before daemon shutdown.
    #[error("remote listener supervisor for overlay {overlay} stopped unexpectedly: {reason}")]
    RemoteListenerSupervisor {
        /// Stable overlay identifier for the failed listener supervisor.
        overlay: String,
        /// Whether the supervisor exited normally, panicked, or was cancelled.
        reason: String,
    },

    /// Durable logical sessions could not be loaded for startup reconciliation.
    #[error("session worker reconciliation failed: {0}")]
    Reconcile(#[source] protocol::ProtocolError),

    /// The durable session retention policy could not be loaded.
    #[error("session retention policy could not be loaded: {0}")]
    RetentionPolicy(#[source] protocol::ProtocolError),

    /// Owner-private host governance could not start safely.
    #[error("host governance startup failed: {0}")]
    Governance(#[from] crate::governance::HostGovernanceError),

    /// The daemon command line is malformed.
    #[error("invalid pohunekd arguments: {0}")]
    Arguments(String),

    /// Neither `--service-config` nor the dev/test subprocess mode was chosen,
    /// or both were.
    #[error(
        "worker supervision is not configured: {detail}; run `pohunekd --service-config <absolute service.toml>` \
         (installed by `pohunek service install`) or set POHUNEK_WORKER_LAUNCHER=subprocess for dev/test"
    )]
    SupervisionMode {
        /// What was wrong with the selection.
        detail: &'static str,
    },

    /// `service.toml` is missing, invalid, or belongs to another installation.
    #[error("service configuration is unusable: {0}")]
    ServiceConfig(#[from] pohunek_service_config::ConfigError),

    /// The native worker supervisor could not be reached or configured.
    #[error("native worker supervisor is unavailable: {0}")]
    Supervisor(#[from] pohunek_platform::supervisor::Error),

    /// A configured `[memory_bounds]` value cannot be resolved to byte limits.
    #[error("memory bounds are unusable: {0}")]
    MemoryBounds(#[from] crate::memory_bounds::MemoryBoundsError),

    /// Generic I/O error not tied to a specific resource above.
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

impl From<pohunek_daemon_store::StartupMigrationError> for DaemonError {
    fn from(error: pohunek_daemon_store::StartupMigrationError) -> Self {
        match error {
            pohunek_daemon_store::StartupMigrationError::Schema(schema) => {
                Self::StoreSchema(schema)
            }
            pohunek_daemon_store::StartupMigrationError::Migration { path, source } => {
                Self::StoreMigration { path, source }
            }
        }
    }
}
