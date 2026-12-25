//! The provider contract: `probe`, `prepare`, `launch`, `stop` and `reap`.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use crate::jail::BindMethod;
use crate::plan::{InstanceId, Plan, PlanError};

/// What a sandbox provider does for one host.
///
/// The daemon calls `probe`, `prepare` and `reap`; the worker runs what
/// `launch` returns and calls `stop`. No operation falls back to a weaker
/// isolation: a host that cannot give it gets an error.
pub trait Provider {
    /// Reports whether this host can run a sandbox.
    fn probe(&self) -> Readiness;

    /// Creates what a session needs before its first launch.
    ///
    /// Repeating the call for a prepared instance succeeds without changing it.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError`] when the plan is refused or the instance cannot
    /// be written.
    fn prepare(&self, plan: &Plan) -> Result<(), SandboxError>;

    /// Returns the supervisor command that runs a prepared instance.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Unavailable`] when the host can no longer run it,
    /// and [`SandboxError::Io`] when the instance cannot be read.
    fn launch(&self, instance: &InstanceId) -> Result<LaunchCommand, SandboxError>;

    /// Ends a running instance, giving its program `grace` to exit.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError`] when the instance cannot be addressed.
    fn stop(&self, instance: &InstanceId, grace: Duration) -> Result<StopOutcome, SandboxError>;

    /// Ends what a lost worker left of an instance.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError`] when the instance cannot be addressed.
    fn reap(&self, instance: &InstanceId) -> Result<ReapOutcome, SandboxError>;
}

/// Whether a host can run a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// The host can run one.
    Ready {
        /// Version of the virtual machine monitor.
        version: String,
        /// Largest machine this host is given.
        limits: VmLimits,
        /// How the host's files are given to the jail.
        binding: BindMethod,
    },
    /// Something is missing.
    Missing {
        /// What is missing.
        what: String,
        /// One step the owner can copy to fix it.
        remedy: String,
    },
}

/// Size of the largest machine a provider gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmLimits {
    /// Virtual processors.
    pub cpus: u8,
    /// Memory in MiB.
    pub memory_mib: u32,
}

/// The command that runs one instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCommand {
    /// Absolute path of the supervisor.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<OsString>,
}

/// How a stop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    /// Every process of the instance is gone.
    Stopped,
    /// The provider cannot tell that every process is gone.
    Uncertain {
        /// Why it cannot tell.
        reason: String,
    },
}

/// How a reap ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReapOutcome {
    /// Every process of the instance is gone.
    Gone,
    /// The provider cannot tell that every process is gone.
    Uncertain {
        /// Why it cannot tell.
        reason: String,
    },
}

/// Why a sandbox operation failed.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    /// The host cannot run a sandbox.
    #[error("sandbox unavailable: {what}. {remedy}")]
    Unavailable {
        /// What is missing.
        what: String,
        /// One step the owner can copy to fix it.
        remedy: String,
    },
    /// The machine started without a protection it requires, and was stopped.
    #[error("sandbox not applied: {reason}")]
    NotApplied {
        /// The protection that is missing.
        reason: String,
    },
    /// The plan asks for something a sandbox never does.
    #[error(transparent)]
    Plan(#[from] PlanError),
    /// The login of a session is not the one the session may run with.
    #[error("sandbox login refused: {message}")]
    LoginRefused {
        /// What differs.
        message: String,
    },
    /// A host file of the instance could not be used.
    #[error("sandbox file {}: {source}", path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The underlying failure.
        #[source]
        source: io::Error,
    },
}
