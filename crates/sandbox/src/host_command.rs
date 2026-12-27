//! `host`: one request of the daemon about the provider of its host.
//!
//! The daemon runs this as a program of its own for each request, so the jails
//! a request needs are never started from inside the daemon. A request is one
//! JSON value on standard input, a reply one JSON line on standard output.

use std::io::{self, Read, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::firecracker::{Firecracker, Images};
use crate::import::Answer;
use crate::probe::ToolProbeFailure;
use crate::tools::ToolDisk;
use crate::{InstanceId, LoginUse, Plan, Readiness, ReapOutcome, SandboxError};

/// Longest request read; a plan is far smaller.
const MAX_REQUEST_BYTES: u64 = 64 * 1024;

/// What the daemon asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// The provider's state directory.
    pub state_directory: PathBuf,
    /// The files the provider runs.
    pub images: Images,
    /// What to do with them.
    pub action: Action,
}

/// One operation of the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Whether the host can take the files, before they are downloaded.
    Preflight {
        /// Room the files take.
        needed_bytes: u64,
    },
    /// Whether the host can run a sandbox now.
    Probe,
    /// Checks the installed files and the host, and records both.
    Setup,
    /// Writes the seed image of a repository the daemon made.
    Seed {
        /// The bare repository.
        repository: PathBuf,
        /// The image, left as it is when already there.
        disk: PathBuf,
    },
    /// Writes down an instance and creates its session disk.
    Prepare {
        /// The machine of the instance.
        plan: Box<Plan>,
    },
    /// Readies a stopped instance to run again on its session disk.
    Resume {
        /// The instance.
        instance: InstanceId,
        /// The login the session runs with now, as the daemon resolved it
        /// from the login store. Without one the instance keeps the login its
        /// plan names.
        login: Option<LoginUse>,
    },
    /// Ends an instance and removes it with its session disk.
    Remove {
        /// The instance.
        instance: InstanceId,
    },
    /// Imports what the guest of an instance exported, in the import jail.
    Import {
        /// The instance.
        instance: InstanceId,
        /// The bare repository of its seed.
        seed: PathBuf,
        /// Where the accepted packs go.
        packs: PathBuf,
    },
    /// Asks the running machine of an instance for an export of what it has
    /// now.
    Export {
        /// The instance.
        instance: InstanceId,
    },
    /// Names the instances of which a process runs. Signals nothing.
    Running,
    /// Ends what a lost worker left of an instance.
    Reap {
        /// The instance.
        instance: InstanceId,
    },
    /// Asks which programs of the tool disks do not start.
    ///
    /// The machine boots with the root image of the request and the tool disks
    /// of this action, with no network, no seed and no login. Each program of
    /// the folders of a disk is started with `--version`; only a program the
    /// loader refuses is a failure.
    ProbeTools {
        /// The tool disks to probe.
        disks: Vec<ToolDisk>,
    },
}

/// What the daemon is told.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Reply {
    /// The host can run a sandbox.
    Ready {
        /// Version of the virtual machine monitor.
        version: String,
    },
    /// The operation succeeded.
    Done,
    /// The instance is written down and can be launched.
    Prepared {
        /// The arguments of the supervisor that name it.
        arguments: Vec<String>,
    },
    /// What the import jail made of an export.
    Imported {
        /// Its answer.
        answer: Answer,
        /// Whether nothing on the instance's disk is newer than the export.
        complete: bool,
    },
    /// The instance has no export to import.
    NothingExported,
    /// Whether the running machine stored an export.
    Exported {
        /// `false` when no machine takes the request or nothing arrived.
        published: bool,
    },
    /// The instances of which a process runs, or may.
    Running {
        /// Their names.
        instances: Vec<String>,
    },
    /// Every process of the instance is gone.
    Gone,
    /// Some process of the instance may be left.
    Uncertain {
        /// Why it cannot tell.
        reason: String,
    },
    /// The host cannot run a sandbox.
    Unavailable {
        /// What is missing.
        what: String,
        /// One step the owner can copy to fix it.
        remedy: String,
    },
    /// A machine would start without a protection it requires.
    NotApplied {
        /// The protection that is missing.
        reason: String,
    },
    /// The login of a session is not the one the session may run with.
    LoginRefused {
        /// What differs.
        message: String,
    },
    /// The operation failed otherwise.
    Failed {
        /// What happened.
        message: String,
    },
    /// What the probe found.
    ToolsProbed {
        /// The programs that did not start.
        failed: Vec<ToolProbeFailure>,
    },
}

impl From<SandboxError> for Reply {
    fn from(error: SandboxError) -> Self {
        match error {
            SandboxError::Unavailable { what, remedy } => Self::Unavailable { what, remedy },
            SandboxError::NotApplied { reason } => Self::NotApplied { reason },
            SandboxError::LoginRefused { message } => Self::LoginRefused { message },
            other => Self::Failed {
                message: other.to_string(),
            },
        }
    }
}

/// Reads one request, carries it out and writes the reply.
///
/// # Errors
///
/// Returns the error of a request that cannot be read or a reply that cannot be
/// written. A failed operation is a reply.
pub fn serve(input: impl Read, mut output: impl Write) -> io::Result<()> {
    let request: Request = serde_json::from_reader(input.take(MAX_REQUEST_BYTES))?;
    let provider = Firecracker {
        state_directory: request.state_directory,
        images: request.images,
        supervisor: std::env::current_exe()?,
    };
    let reply = answer(&provider, request.action).unwrap_or_else(Reply::from);
    serde_json::to_writer(&mut output, &reply)?;
    output.write_all(b"\n")?;
    output.flush()
}

fn answer(provider: &Firecracker, action: Action) -> Result<Reply, SandboxError> {
    Ok(match action {
        Action::Preflight { needed_bytes } => {
            provider.preflight(needed_bytes)?;
            Reply::Done
        }
        Action::Probe => match provider.probe() {
            Readiness::Ready { version, .. } => Reply::Ready { version },
            Readiness::Missing { what, remedy } => Reply::Unavailable { what, remedy },
        },
        Action::Setup => {
            provider.setup()?;
            Reply::Done
        }
        Action::Seed { repository, disk } => {
            provider.seed(&repository, &disk)?;
            Reply::Done
        }
        Action::Prepare { plan } => {
            provider.prepare(&plan)?;
            prepared(provider, &plan.instance)?
        }
        Action::Resume { instance, login } => {
            provider.resume(&instance, login)?;
            prepared(provider, &instance)?
        }
        Action::Import {
            instance,
            seed,
            packs,
        } => match provider.import(&instance, &seed, &packs)? {
            Some((answer, complete)) => Reply::Imported { answer, complete },
            None => Reply::NothingExported,
        },
        Action::Export { instance } => Reply::Exported {
            published: provider.request_export(&instance)?,
        },
        Action::Running => Reply::Running {
            instances: provider
                .running()?
                .iter()
                .map(|instance| instance.as_str().to_owned())
                .collect(),
        },
        Action::Remove { instance } => ended(provider.remove(&instance)?),
        Action::Reap { instance } => ended(provider.reap(&instance)?),
        Action::ProbeTools { disks } => Reply::ToolsProbed {
            failed: provider.probe_tools(&disks)?,
        },
    })
}

/// The reply that names a readied instance.
fn prepared(provider: &Firecracker, instance: &InstanceId) -> Result<Reply, SandboxError> {
    let arguments = provider
        .launch(instance)?
        .args
        .into_iter()
        .map(std::ffi::OsString::into_string)
        .collect::<Result<_, _>>()
        .map_err(|_bytes| SandboxError::Unavailable {
            what: "the sandbox directory is not named in UTF-8".to_owned(),
            remedy: "Move the data directory".to_owned(),
        })?;
    Ok(Reply::Prepared { arguments })
}

fn ended(outcome: ReapOutcome) -> Reply {
    match outcome {
        ReapOutcome::Gone => Reply::Gone,
        ReapOutcome::Uncertain { reason } => Reply::Uncertain { reason },
    }
}
