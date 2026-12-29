//! Whether this host can run sandboxed sessions, and the setup of its files.
//!
//! The daemon checks every file against the pins built into it and keeps it
//! under its digest. What needs a jail runs in `pohunek-sandbox host`, a
//! program of its own for each request.

// Rust guideline compliant 2026-12-22

pub(crate) mod budget;
mod config;
/// The hold a test takes of the copy of one file, so that a stalled copy can
/// be seen. Only a build with the `test-util` feature has it.
#[cfg(feature = "test-util")]
pub mod hold;
mod kernel;
pub(crate) mod login;
mod pins;
mod probe;
mod results;
mod seed;
mod tools;

pub use budget::{Budget, DEFAULT_CREATE_BUDGET, DEFAULT_PART_DEADLINE, INSTANCE_RESERVE};
pub(crate) use results::{limit_result_git, ResultsHold};
pub use results::{Imported, RESULT_REF, SNAPSHOT_REF};
pub use tools::{MAX_TOOL_BYTES, TOOL_SPARE_BYTES};

use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use pohunek_sandbox::control::GuestUser;
use pohunek_sandbox::egress::Policy;
use pohunek_sandbox::firecracker::Images;
use pohunek_sandbox::host_command::{Action, Reply, Request};
use pohunek_sandbox::{initrd, Artifact, Checkout, Digest, InstanceId, LoginUse, Plan, VsockPort};
use pohunek_worker_protocol::SandboxLaunch;
use protocol::{
    DoctorCheck, DoctorStatus, ErrorClass, ProtocolError, SandboxDownload, SandboxFile,
    SandboxLimits, SandboxSetupState, SandboxStatus, SANDBOX_LOGIN_REFUSED_CODE,
    SANDBOX_UNAVAILABLE_CODE,
};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use crate::runtime::lifecycle::SessionLocks;

/// Longest `doctor` looks at the folders of `[sandbox] read`: well within what
/// its client waits for the whole report.
const DOCTOR_FOLDERS_WAIT: Duration = Duration::from_secs(4);

/// Longest one request of the provider may take. A setup boots the template
/// check and hashes the root image.
const REQUEST_DEADLINE: Duration = Duration::from_secs(600);
/// Read buffer of a file being installed.
const COPY_BYTES: usize = 1024 * 1024;
/// Directory of the seeds, under the sandbox directory.
const SEEDS: &str = "seeds";
/// The session disk of an instance, in its directory of the provider.
const SESSION_DISK: &str = "session.ext4";
/// Directory of the installed files, under the sandbox directory.
const IMAGES: &str = "images";
/// The provider's state directory, under the sandbox directory.
const STATE: &str = "state";
/// The guest's initial ramdisk, built from the installed guest helper.
const INITRD: &str = "initrd";
/// The provider's record of its last setup, in its state directory.
const SETUP_RECORD: &str = "setup.json";
/// Name under which a file is written before its digest is known to be right.
const PARTIAL_EXTENSION: &str = "partial";
/// Least room a new session needs before anything of it is built: the
/// session disk and the images are sparse, and grow past this at once.
const MIN_FREE_BYTES: u64 = 256 * 1024 * 1024;
/// Owner-only modes of what is installed.
const DIRECTORY_MODE: u32 = 0o700;
const PROGRAM_MODE: u32 = 0o500;
const DATA_MODE: u32 = 0o400;

/// Where a daemon keeps and finds what sandboxed sessions need.
#[derive(Debug, Clone)]
pub struct SandboxHostConfig {
    /// Owner-only directory of the installed files and the provider's state.
    pub directory: PathBuf,
    /// The statically linked `pohunek-sandbox`.
    pub supervisor: PathBuf,
    /// The statically linked `pohunek-sandbox-guest`.
    pub guest: PathBuf,
    /// Processors and memory of a session's machine, and the size of its disk.
    pub machine: MachineSize,
    /// Shortest time between two exports a session is asked for because it
    /// turned idle: what a lost machine loses of its work, against one export
    /// of the whole tree.
    pub idle_export_interval: std::time::Duration,
    /// The owner's home directory: the program has the same path inside, and
    /// the tool folders are read from below it.
    pub home: PathBuf,
    /// Folders the owner adds to what a session sees, read only.
    pub read: Vec<PathBuf>,
    /// Longest a whole create may take: the seed, reading the tool folders,
    /// copying one of them, and starting the instance. A repository or folder
    /// on a mount that does not answer would otherwise hold every later create.
    pub create_budget: Duration,
    /// Longest each individual part of a create may take.
    pub part_deadline: Duration,
    /// Room a file system keeps free beyond what a tool disk takes while it
    /// is built: [`TOOL_SPARE_BYTES`], unless a scenario sets the room a disk
    /// has.
    pub tool_spare_bytes: u64,
    /// Root of the host's file system, below which its kernel release is read.
    pub host_root: PathBuf,
    /// What a session may reach, as the `[sandbox]` section of the service
    /// file says.
    pub network: Policy,
    /// Why the `[sandbox]` section of the service file was refused, naming
    /// the offending key. A host with a reason runs no sandboxed session.
    pub config_error: Option<String>,
}

/// What a session's machine is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MachineSize {
    /// Virtual processors.
    pub cpus: u8,
    /// Memory in MiB.
    pub memory_mib: u32,
    /// Size of the sparse session disk in MiB.
    pub disk_mib: u32,
}

/// What a session works on inside its machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    /// The host's `git`, which reads the repository.
    pub git: PathBuf,
    /// The owner's repository.
    pub repository: PathBuf,
    /// The clone inside, its base commit and branch and who commits there.
    pub checkout: Checkout,
}

/// An instance ready for its worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// What of the owner's tools is not inside, one sentence each.
    pub notes: Vec<String>,
    /// What the worker launches.
    pub launch: SandboxLaunch,
    /// SHA-256 of the root image it boots.
    pub image: String,
    /// Guest path of the agent executable when prepared for a sandbox recipe.
    pub guest_program: Option<PathBuf>,
}

/// The sandbox of one host.
#[derive(Debug)]
pub struct SandboxHost {
    config: SandboxHostConfig,
    downloads: Vec<SandboxDownload>,
    /// One status or setup at a time: both may install and check files.
    turn: tokio::sync::Mutex<()>,
    /// One build of seeds and tool disks at a time, held until the instance
    /// that names them is recorded. Apart from `turn`, so that a slow build
    /// holds up no status, resume or removal. Never taken under `turn` but
    /// without waiting.
    build: tokio::sync::Mutex<()>,
    /// Numbers the staging directories, so that a copy that was given up on
    /// writes into none of a later build.
    staged: AtomicU64,
    /// The result repository and export of each session: whoever imports, reads
    /// or removes them holds it. Taken before `turn`, never after.
    results: SessionLocks,
}

/// The files of one setup, as the provider takes them.
struct Files {
    images: Images,
    ramdisk: Vec<u8>,
}

/// Locks `mutex`, waiting no longer than `budget` leaves when one is given.
///
/// # Errors
///
/// Returns a `sandbox_unavailable` error when the budget is spent or the lock
/// is not free before it runs out.
async fn lock_within<'a, T>(
    mutex: &'a tokio::sync::Mutex<T>,
    budget: Option<Budget>,
    what: &str,
) -> Result<tokio::sync::MutexGuard<'a, T>, ProtocolError> {
    let Some(budget) = budget else {
        return Ok(mutex.lock().await);
    };
    let left = budget.remaining();
    if left.is_zero() {
        return Err(unavailable(
            &format!("sandbox create timed out waiting for {what}"),
            "retry once the other sandbox operation finishes",
        ));
    }
    tokio::time::timeout(left, mutex.lock())
        .await
        .map_err(|_elapsed| {
            unavailable(
                &format!("sandbox create timed out waiting for {what}"),
                "retry once the other sandbox operation finishes",
            )
        })
}

impl SandboxHost {
    /// The owner as the program is inside: the daemon's own user, under the
    /// home the configuration names.
    fn guest_user(&self) -> Option<GuestUser> {
        let uid = nix::unistd::getuid();
        // An account the host's files do not list still has its number.
        let name = nix::unistd::User::from_uid(uid)
            .ok()
            .flatten()
            .map_or_else(String::new, |user| user.name);
        GuestUser::of(
            &name,
            uid.as_raw(),
            nix::unistd::getgid().as_raw(),
            self.config.home.to_str()?,
        )
    }

    /// Owner-only directory storing sandbox login files (`<data-dir>/sandbox/logins`).
    #[must_use]
    pub fn logins_dir(&self) -> PathBuf {
        self.config.directory.join(login::LOGINS_DIRECTORY)
    }

    /// [`SandboxHostConfig::idle_export_interval`].
    pub(crate) fn idle_export_interval(&self) -> std::time::Duration {
        self.config.idle_export_interval
    }

    /// The downloads of the files this host installs, which a scenario sets to
    /// the files it wrote itself. Only a build with the `test-util` feature
    /// has this.
    #[cfg(feature = "test-util")]
    pub fn set_downloads(&mut self, downloads: Vec<SandboxDownload>) {
        self.downloads = downloads;
    }

    /// The sandbox that keeps its files as `config` says.
    #[must_use]
    pub fn new(config: SandboxHostConfig) -> Self {
        Self {
            config,
            downloads: pins::downloads(),
            turn: tokio::sync::Mutex::new(()),
            build: tokio::sync::Mutex::new(()),
            staged: AtomicU64::new(0),
            results: SessionLocks::default(),
        }
    }

    /// Starts the create budget this host was configured with.
    #[must_use]
    pub fn start_budget(&self) -> Budget {
        Budget::start(self.config.create_budget, self.config.part_deadline)
    }

    /// What a session of this host may reach, as the `[sandbox]` section says.
    #[must_use]
    pub(crate) fn policy(&self) -> &Policy {
        &self.config.network
    }

    /// Where the host stands. Nothing is installed or recorded here: every
    /// caller may ask.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error when the host cannot be asked.
    pub async fn status(&self) -> Result<SandboxStatus, ProtocolError> {
        let status = self.standing(None).await?;
        if status.state != SandboxSetupState::Ready {
            return Ok(self.described(status));
        }
        let images = self.files().await.ok().map(|files| files.images);
        Ok(self.described_with(status, images.as_ref()))
    }

    /// [`Self::status`] of a host about to start a session: one that was set up
    /// has its checks run again first, where they no longer hold, with every
    /// wait bounded by `budget`.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error when the host cannot be asked, a
    /// check fails, or the budget runs out.
    pub async fn status_for_launch(
        &self,
        budget: Option<Budget>,
    ) -> Result<SandboxStatus, ProtocolError> {
        if let Some(status) = self.refused() {
            return Ok(self.described(status));
        }
        let mut images = None;
        {
            let _turn = lock_within(&self.turn, budget, "the sandbox turn lock").await?;
            if let Ok(files) = self.files().await {
                self.recheck(&files, budget).await?;
                images = Some(files.images);
            }
        }
        let status = self.standing(budget).await?;
        Ok(self.described_with(status, images.as_ref()))
    }

    /// Runs the checks of the setup again when the host was set up and they no
    /// longer hold, as after an update of its kernel or of Pohunek. Nothing is
    /// fetched: the files are those that are installed.
    async fn recheck(&self, files: &Files, budget: Option<Budget>) -> Result<(), ProtocolError> {
        if !self.state_directory().join(SETUP_RECORD).is_file() || !self.absent().is_empty() {
            return Ok(());
        }
        if matches!(
            self.ask(&files.images, Action::Probe, budget).await?,
            Reply::Ready { .. }
        ) {
            return Ok(());
        }
        let status = self.check(files).await?;
        if status.state == SandboxSetupState::Ready {
            return Ok(());
        }
        Err(unavailable(
            status.what.as_deref().unwrap_or("the sandbox is not ready"),
            status
                .remedy
                .as_deref()
                .unwrap_or("run `pohunek sandbox setup`"),
        ))
    }

    /// `status` with what this host gives a session and what to know of it.
    fn described(&self, status: SandboxStatus) -> SandboxStatus {
        let size = self.config.machine;
        let image = self
            .downloads
            .iter()
            .flat_map(|download| &download.files)
            .find(|file| file.name == pins::ROOT_DISK)
            .map(|file| file.sha256.clone());
        SandboxStatus {
            limits: Some(SandboxLimits {
                cpus: size.cpus,
                memory_mib: size.memory_mib,
                disk_mib: size.disk_mib,
            }),
            image,
            kernel_warning: kernel::warning(&self.config.host_root),
            ..status
        }
    }

    /// `described`, with what the tool disks leave out as the cache and the
    /// disks give it. Reads files only.
    fn described_with(&self, status: SandboxStatus, images: Option<&Images>) -> SandboxStatus {
        let status = self.described(status);
        if status.state != SandboxSetupState::Ready {
            return status;
        }
        let Some(images) = images else {
            return status;
        };
        SandboxStatus {
            tools_left_out: self.left_out_tools(images),
            ..status
        }
    }

    async fn standing(&self, budget: Option<Budget>) -> Result<SandboxStatus, ProtocolError> {
        if let Some(status) = self.refused() {
            return Ok(status);
        }
        let _turn = lock_within(&self.turn, budget, "the sandbox turn lock").await?;
        let files = match self.files().await {
            Ok(files) => files,
            Err(status) => return Ok(*status),
        };
        let mut missing = self.absent();
        let mut found = None;
        if missing.is_empty() {
            match self.ask(&files.images, Action::Probe, budget).await? {
                Reply::Ready { version } => return Ok(ready(version)),
                // A damaged file has to be fetched again.
                reply => {
                    found = Some(reply);
                    missing = self.broken().await?;
                }
            }
        }
        let preflight = Action::Preflight {
            needed_bytes: needed_bytes(&missing),
        };
        match self.ask(&files.images, preflight, budget).await? {
            Reply::Done => {}
            reply => return stopped(reply),
        }
        let what = match found {
            Some(Reply::Unavailable { what, .. }) => what,
            _ => "the sandbox is not set up".to_owned(),
        };
        Ok(SandboxStatus {
            state: SandboxSetupState::NotSetUp,
            what: Some(what),
            remedy: Some("run `pohunek sandbox setup`".to_owned()),
            version: None,
            tools_left_out: Vec::new(),
            downloads: missing,
            limits: None,
            image: None,
            kernel_warning: None,
        })
    }

    /// Writes the seed of `work` and the instance of session `id`.
    ///
    /// The session runs with `login`, as the daemon resolved it from the
    /// login store. Without one the session runs without a login.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error for a host that is not ready or a
    /// file that cannot be written.
    pub async fn prepare(
        &self,
        id: &str,
        work: &Work,
        login: Option<LoginUse>,
    ) -> Result<Prepared, ProtocolError> {
        self.prepare_with_budget(id, work, login, self.start_budget())
            .await
    }

    /// [`Self::prepare`] under `budget`: every lock wait, the seed build and
    /// the provider request are bounded by it.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error for a host that is not ready, a
    /// file that cannot be written, or a budget that runs out.
    pub async fn prepare_with_budget(
        &self,
        id: &str,
        work: &Work,
        login: Option<LoginUse>,
        budget: Budget,
    ) -> Result<Prepared, ProtocolError> {
        self.prepare_inner(id, work, login, None, budget).await
    }

    /// [`Self::prepare_with_budget`] for an agent runtime whose recipe names
    /// candidate program install layouts.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::prepare_with_budget`] plus
    /// `sandbox_agent_unsupported` when no program layout matches or is allowed.
    pub async fn prepare_agent_with_budget(
        &self,
        id: &str,
        work: &Work,
        login: Option<LoginUse>,
        runtime_id: &str,
        programs: &[crate::agent::host::SandboxProgram],
        budget: Budget,
    ) -> Result<Prepared, ProtocolError> {
        self.prepare_inner(id, work, login, Some((runtime_id, programs)), budget)
            .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "prepares seed, tool disks, optional program disk, plan and instance in one lock scope"
    )]
    async fn prepare_inner(
        &self,
        id: &str,
        work: &Work,
        login: Option<LoginUse>,
        agent: Option<(&str, &[crate::agent::host::SandboxProgram])>,
        budget: Budget,
    ) -> Result<Prepared, ProtocolError> {
        if let Some(refusal) = self.refusal() {
            return Err(refusal);
        }
        let turn = lock_within(&self.turn, Some(budget), "the sandbox turn lock").await?;
        let not_ready = |status: Box<SandboxStatus>| {
            unavailable(
                status.what.as_deref().unwrap_or("the sandbox is not ready"),
                status
                    .remedy
                    .as_deref()
                    .unwrap_or("run `pohunek sandbox setup`"),
            )
        };
        let files = self.files().await.map_err(not_ready)?;
        if !self.absent().is_empty() {
            return Err(unavailable(
                "the sandbox is not set up",
                "run `pohunek sandbox setup`",
            ));
        }
        self.recheck(&files, Some(budget)).await?;
        drop(turn);
        let _build =
            lock_within(&self.build, Some(budget), "another sandbox build to finish").await?;
        let failed = |what: String| {
            unavailable(&what, "run `pohunek sandbox status` to see what is missing")
        };
        let instance = InstanceId::new(id).map_err(|error| failed(error.to_string()))?;
        let seed = self.seed(&files.images, work, budget).await?;
        let mut notes = Vec::new();
        let pinned = self.pinned_toolchain(work, Some(budget)).await;
        let mut tool_disks = self
            .tool_disks(&files.images, pinned, &mut notes, Some(budget))
            .await?;
        let guest_program = match agent {
            Some((runtime_id, programs)) => {
                let program = self
                    .program_disk(
                        &files.images,
                        runtime_id,
                        programs,
                        &mut notes,
                        Some(budget),
                    )
                    .await?;
                let max_regular = pohunek_sandbox::tools::MAX_TOOL_DISKS.saturating_sub(1);
                if tool_disks.len() > max_regular {
                    tool_disks.truncate(max_regular);
                    notes.push(
                        "a tool disk was left out to make room for the agent program disk"
                            .to_owned(),
                    );
                }
                tool_disks.push(program.disk);
                Some(program.exec)
            }
            None => None,
        };
        let image = files.images.root_disk.sha256.as_str().to_owned();
        let size = self.config.machine;
        let plan = Plan {
            instance: instance.clone(),
            kernel: files.images.kernel.clone(),
            initrd: files.images.initrd.clone(),
            read_only_disks: vec![files.images.root_disk.clone(), seed],
            session_disk: self
                .state_directory()
                .join("instances")
                .join(instance.as_str())
                .join(SESSION_DISK),
            session_disk_mib: size.disk_mib,
            checkout: Some(work.checkout.clone()),
            user: self.guest_user(),
            tool_disks,
            network: Some(self.config.network.clone()),
            login: login.clone(),
            vsock: {
                let mut ports = vec![
                    VsockPort::Control,
                    VsockPort::Terminal,
                    VsockPort::Hooks,
                    VsockPort::Net,
                    VsockPort::Git,
                ];
                if login.is_some() {
                    ports.push(VsockPort::Login);
                }
                ports
            },
            cpus: size.cpus,
            memory_mib: size.memory_mib,
        };
        let prepare = Action::Prepare {
            plan: Box::new(plan),
        };
        match self.ask(&files.images, prepare, Some(budget)).await? {
            Reply::Prepared { arguments } => Ok(Prepared {
                launch: SandboxLaunch {
                    instance: instance.as_str().to_owned(),
                    supervisor: self.config.supervisor.clone(),
                    arguments,
                },
                image,
                notes,
                guest_program,
            }),
            reply => Err(refused(reply)),
        }
    }

    /// The disk of the seed of `work`, built where the host has none. The
    /// caller holds `build`.
    async fn seed(
        &self,
        images: &Images,
        work: &Work,
        budget: Budget,
    ) -> Result<Artifact, ProtocolError> {
        let failed = |what: String| {
            unavailable(&what, "run `pohunek sandbox status` to see what is missing")
        };
        let seeds = self.config.directory.join(SEEDS);
        create_private_directory(&seeds).map_err(|error| failed(error.to_string()))?;
        require_room(&seeds)?;
        let commit = &work.checkout.commit;
        let extra = work
            .checkout
            .extra_ref
            .as_ref()
            .map(|extra| extra.commit.as_str());
        let built = seed::repository(&work.git, &seeds, &work.repository, commit, extra);
        let allowed = budget.part();
        if allowed.is_zero() {
            return Err(unavailable(
                "sandbox create ran out of budget before building the seed",
                "start the session again",
            ));
        }
        let repository = tokio::time::timeout(allowed, built)
            .await
            .map_err(|_elapsed| {
                unavailable(
                    &format!("the seed was not built within {} s", allowed.as_secs()),
                    &format!(
                        "see that `git -C {} rev-list --objects {commit}` ends, then start the \
                         session again",
                        work.repository.display()
                    ),
                )
            })?
            .map_err(|error| seed_refusal(&work.repository, &seeds, &error))?;
        let disk = repository.with_extension("ext4");
        let request = Action::Seed {
            repository,
            disk: disk.clone(),
        };
        match self.ask(images, request, Some(budget)).await? {
            Reply::Done => self.hashed(disk).await,
            reply => Err(refused(reply)),
        }
    }

    /// Resolves the executable path of an agent recipe on this host without
    /// rebuilding its program disk (used on resume).
    ///
    /// # Errors
    ///
    /// Returns `sandbox_agent_unsupported` when no allowed program layout
    /// matches.
    pub fn resolve_program_path(
        &self,
        runtime_id: &str,
        programs: &[crate::agent::host::SandboxProgram],
    ) -> Result<PathBuf, ProtocolError> {
        let (_source, exec) = tools::resolve_program_layout(
            &self.config.home,
            std::slice::from_ref(&self.config.directory),
            runtime_id,
            programs,
        )
        .map_err(|reason| tools::agent_unsupported(format!("{runtime_id}: {reason}")))?;
        Ok(exec)
    }

    /// Writes rendered hook and recipe files into the instance directory as
    /// `guest-files.json` (mode 0600). They never pass through
    /// `pohunek-sandbox host` or enter any jail.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error if the instance id is invalid,
    /// the files fail size/path/mode validation, or writing fails.
    pub fn write_guest_files(
        &self,
        id: &str,
        files: &[pohunek_sandbox::control::GuestFile],
    ) -> Result<(), ProtocolError> {
        let instance = InstanceId::new(id)
            .map_err(|error| unavailable(&error.to_string(), "report this session"))?;
        let directory = self
            .state_directory()
            .join("instances")
            .join(instance.as_str());
        pohunek_sandbox::firecracker::write_guest_files(&directory, files).map_err(|error| {
            unavailable(
                &format!("cannot write guest files for `{id}`: {error}"),
                "reduce recipe/hook file sizes and start the session again",
            )
        })
    }

    /// The launch that runs session `id` again on its session disk.
    ///
    /// The instance keeps the plan it was created with — including its network
    /// policy, machine size, and tool disks — rather than re-applying updated
    /// `[sandbox]` settings from the service file; only the kernel, initrd,
    /// and the validated `login` grant are updated.
    ///
    /// The session runs with `login`, as the daemon resolved it from the
    /// login store. Without one the instance keeps the login its plan names.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error for a host that is not ready, for
    /// a refused `[sandbox]` section, and for an instance of which something is
    /// gone, and a `sandbox_login_refused` error for a login the session may
    /// not run with.
    pub async fn resume(
        &self,
        id: &str,
        login: Option<LoginUse>,
    ) -> Result<SandboxLaunch, ProtocolError> {
        if let Some(refusal) = self.refusal() {
            return Err(refusal);
        }
        let _turn = self.turn.lock().await;
        let (files, instance) = self.addressed(id).await?;
        self.recheck(&files, None).await?;
        let request = Action::Resume {
            instance: instance.clone(),
            login,
        };
        match self.ask(&files.images, request, None).await? {
            Reply::Prepared { arguments } => Ok(SandboxLaunch {
                instance: instance.as_str().to_owned(),
                supervisor: self.config.supervisor.clone(),
                arguments,
            }),
            reply => Err(refused(reply)),
        }
    }

    /// The sessions whose machine runs, or may. A host that was never set up
    /// has none. Signals nothing and changes no file.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error when the host cannot be asked.
    pub async fn running(&self) -> Result<Vec<String>, ProtocolError> {
        if !self.state_directory().join(SETUP_RECORD).is_file() {
            return Ok(Vec::new());
        }
        let Ok(files) = self.files().await else {
            return Ok(Vec::new());
        };
        match self.ask(&files.images, Action::Running, None).await? {
            Reply::Running { instances } => Ok(instances),
            reply => Err(refused(reply)),
        }
    }

    /// Ends what a lost worker left of the instance of session `id`. Its disks
    /// stay.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error unless every process of the
    /// instance is gone.
    pub async fn reap(&self, id: &str) -> Result<(), ProtocolError> {
        let (files, instance) = self.addressed(id).await?;
        self.end(&files.images, Action::Reap { instance }).await
    }

    /// Ends the instance of session `id` and removes it with its session disk.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error unless every process of the
    /// instance is gone and its files are removed.
    pub async fn remove(&self, id: &str) -> Result<(), ProtocolError> {
        let _results = self.hold_results(id).await;
        let _turn = self.turn.lock().await;
        let (files, instance) = self.addressed(id).await?;
        self.end(
            &files.images,
            Action::Remove {
                instance: instance.clone(),
            },
        )
        .await?;
        // A result left behind costs room only; the removal is done.
        if let Err(error) = self.discard_results(&instance) {
            tracing::warn!(error = %error, "the sandbox result of a removed session is kept");
        }
        // A build in progress has disks no record names yet; a later removal
        // takes what is left.
        if let Ok(_build) = self.build.try_lock() {
            let seeds = self.config.directory.join(SEEDS);
            let instances = self.state_directory().join("instances");
            // A seed left behind costs room only; the removal is done.
            match tokio::task::spawn_blocking(move || seed::prune(&seeds, &instances)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(error = %error, "unused sandbox seeds are kept"),
                Err(error) => tracing::warn!(error = %error, "unused sandbox seeds are kept"),
            }
            self.prune_tools().await;
        }
        Ok(())
    }

    async fn addressed(&self, id: &str) -> Result<(Files, InstanceId), ProtocolError> {
        let files = self.files().await.map_err(|status| {
            unavailable(
                status.what.as_deref().unwrap_or("the sandbox is not ready"),
                status
                    .remedy
                    .as_deref()
                    .unwrap_or("run `pohunek sandbox status`"),
            )
        })?;
        let instance = InstanceId::new(id)
            .map_err(|error| unavailable(&error.to_string(), "report this session"))?;
        Ok((files, instance))
    }

    async fn end(&self, images: &Images, action: Action) -> Result<(), ProtocolError> {
        match self.ask(images, action, None).await? {
            Reply::Gone => Ok(()),
            Reply::Uncertain { reason } => Err(unavailable(
                &format!("the sandbox may still run: {reason}"),
                "end its processes, then try again",
            )),
            reply => Err(refused(reply)),
        }
    }

    /// The artifact of a file this host wrote, with the digest it has now.
    async fn hashed(&self, path: PathBuf) -> Result<Artifact, ProtocolError> {
        let failed = |what: String| unavailable(&what, "remove the seed and try again");
        tokio::task::spawn_blocking(move || {
            let mut file = File::open(&path)?;
            let mut hash = Sha256::new();
            let mut buffer = vec![0; COPY_BYTES];
            loop {
                let read = file.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                hash.update(&buffer[..read]);
            }
            let sha256 = Digest::new(hexadecimal(&hash.finalize())).map_err(io::Error::other)?;
            Ok::<_, io::Error>(Artifact { path, sha256 })
        })
        .await
        .map_err(|error| failed(error.to_string()))?
        .map_err(|error| failed(error.to_string()))
    }

    /// The status of a host whose `[sandbox]` section was refused, naming the
    /// offending key, or `None` for a host that may run a sandbox.
    fn refused(&self) -> Option<SandboxStatus> {
        let error = self.refusal()?;
        Some(SandboxStatus {
            state: SandboxSetupState::Unavailable,
            what: Some(error.msg),
            remedy: error.recover,
            version: None,
            tools_left_out: Vec::new(),
            downloads: Vec::new(),
            limits: None,
            image: None,
            kernel_warning: None,
        })
    }

    /// The refusal of a host whose `[sandbox]` section was refused, naming the
    /// offending key.
    fn refusal(&self) -> Option<ProtocolError> {
        let reason = self.config.config_error.as_deref()?;
        Some(unavailable(
            &format!("the sandbox is not available: {reason}"),
            "fix the [sandbox] section of the service file, then start the session again",
        ))
    }

    /// The home of the owner, whose tools a sandbox gets.
    pub(crate) fn home(&self) -> &Path {
        &self.config.home
    }

    /// The `daemon.doctor` check of a host that was set up, or `None` for one
    /// that never was. The only paths in its text are folders of
    /// `[sandbox] read`.
    pub(crate) async fn doctor_check(&self) -> Option<DoctorCheck> {
        if !self.state_directory().join(SETUP_RECORD).is_file() {
            return None;
        }
        let (status, detail) = match self.status().await {
            Ok(status) if status.state == SandboxSetupState::Ready => {
                match self.read_folder_problem(DOCTOR_FOLDERS_WAIT).await {
                    None => (DoctorStatus::Ok, "sandboxed sessions can start".to_owned()),
                    Some(problem) => (DoctorStatus::Warn, problem),
                }
            }
            _ => (
                DoctorStatus::Warn,
                "the sandbox was set up and is not ready; run `pohunek sandbox status`".to_owned(),
            ),
        };
        Some(DoctorCheck::new("sandbox", status, detail))
    }

    /// Installs the files `source` holds, checks the host and records it.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error for a file that is absent from
    /// `source` or is not the pinned one, or that cannot be installed.
    pub async fn setup(&self, source: Option<&Path>) -> Result<SandboxStatus, ProtocolError> {
        if let Some(status) = self.refused() {
            return Ok(self.described(status));
        }
        let turn = self.turn.lock().await;
        let files = match self.files().await {
            Ok(files) => files,
            Err(status) => return Ok(self.described(*status)),
        };
        let missing = self.broken().await?;
        let preflight = Action::Preflight {
            needed_bytes: needed_bytes(&missing),
        };
        match self.ask(&files.images, preflight, None).await? {
            Reply::Done => {}
            reply => return stopped(reply).map(|status| self.described(status)),
        }
        if !missing.is_empty() {
            let Some(source) = source.filter(|source| source.is_absolute()) else {
                return Err(unavailable(
                    "the setup names no directory with the files",
                    "run `pohunek sandbox setup` on this host",
                ));
            };
            let source = source.to_path_buf();
            let images = self.config.directory.join(IMAGES);
            let wanted: Vec<SandboxFile> = missing
                .into_iter()
                .flat_map(|download| download.files)
                .collect();
            blocking(move || {
                for file in &wanted {
                    // A download brings all its files; an installed one stays.
                    if !is_released(&images.join(&file.sha256).join(&file.name), file)? {
                        install(&source.join(&file.name), &images, file)?;
                    }
                }
                Ok(())
            })
            .await?;
        }
        let status = self.check(&files).await?;
        drop(turn);
        if status.state != SandboxSetupState::Ready {
            return Ok(self.described(status));
        }
        let build = self.build.lock().await;
        let disks = self.build_known_tools(&files.images).await;
        self.probe_tools(&files.images, &disks).await;
        drop(build);
        Ok(self.described_with(
            SandboxStatus {
                tools_left_out: Vec::new(),
                ..status
            },
            Some(&files.images),
        ))
    }

    /// Writes the ramdisk and runs the provider's setup over the installed
    /// files.
    async fn check(&self, files: &Files) -> Result<SandboxStatus, ProtocolError> {
        let path = files.images.initrd.path.clone();
        let ramdisk = files.ramdisk.clone();
        blocking(move || {
            if fs::read(&path).is_ok_and(|content| content == ramdisk) {
                return Ok(());
            }
            write_checked(&path, DATA_MODE, |output| output.write_all(&ramdisk))
        })
        .await?;
        match self.ask(&files.images, Action::Setup, None).await? {
            Reply::Done => {}
            reply => return stopped(reply),
        }
        match self.ask(&files.images, Action::Probe, None).await? {
            Reply::Ready { version } => Ok(ready(version)),
            reply => stopped(reply),
        }
    }

    /// The files of this daemon, or the status of a host that lacks its sandbox
    /// programs.
    async fn files(&self) -> Result<Files, Box<SandboxStatus>> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(Box::new(SandboxStatus {
                state: SandboxSetupState::Unavailable,
                what: Some("sandboxes run on Linux x86_64 only".to_owned()),
                remedy: Some("start the session without a sandbox".to_owned()),
                version: None,
                tools_left_out: Vec::new(),
                downloads: Vec::new(),
                limits: None,
                image: None,
                kernel_warning: None,
            }));
        }
        let absent = |program: &Path| {
            Box::new(SandboxStatus {
                state: SandboxSetupState::Unavailable,
                what: Some(format!("{} is not installed", program.display())),
                remedy: Some(
                    "install a Pohunek release that ships the sandbox programs".to_owned(),
                ),
                version: None,
                tools_left_out: Vec::new(),
                downloads: Vec::new(),
                limits: None,
                image: None,
                kernel_warning: None,
            })
        };
        if !self.config.supervisor.is_file() {
            return Err(absent(&self.config.supervisor));
        }
        let guest = tokio::fs::read(&self.config.guest)
            .await
            .map_err(|_unread| absent(&self.config.guest))?;
        let ramdisk = initrd::archive(&guest);
        let digest = hexadecimal(&Sha256::digest(&ramdisk));
        let images = self.config.directory.join(IMAGES);
        let installed = |name: &str| {
            let file = self
                .downloads
                .iter()
                .flat_map(|download| &download.files)
                .find(|file| file.name == name)
                .expect("the pins name every installed file");
            artifact(&images, name, &file.sha256)
        };
        Ok(Files {
            images: Images {
                monitor: installed(pins::MONITOR),
                template_helper: installed(pins::HELPER),
                kernel: installed(pins::KERNEL),
                initrd: artifact(&images, INITRD, &digest),
                root_disk: installed(pins::ROOT_DISK),
            },
            ramdisk,
        })
    }

    /// The downloads of which some file is not there.
    fn absent(&self) -> Vec<SandboxDownload> {
        let images = self.config.directory.join(IMAGES);
        self.downloads
            .iter()
            .filter(|download| {
                download
                    .files
                    .iter()
                    .any(|file| !images.join(&file.sha256).join(&file.name).is_file())
            })
            .cloned()
            .collect()
    }

    /// The downloads of which some file is not there with its pinned content.
    /// Reads every installed file.
    async fn broken(&self) -> Result<Vec<SandboxDownload>, ProtocolError> {
        let images = self.config.directory.join(IMAGES);
        let downloads = self.downloads.clone();
        let failed = |what: String| unavailable(&what, "run `pohunek sandbox setup` again");
        tokio::task::spawn_blocking(move || {
            let mut broken = Vec::new();
            for download in downloads {
                for file in &download.files {
                    if !is_released(&images.join(&file.sha256).join(&file.name), file)? {
                        broken.push(download);
                        break;
                    }
                }
            }
            Ok::<_, io::Error>(broken)
        })
        .await
        .map_err(|error| failed(error.to_string()))?
        .map_err(|error| failed(error.to_string()))
    }

    fn state_directory(&self) -> PathBuf {
        self.config.directory.join(STATE)
    }

    /// Runs one request in `pohunek-sandbox host`, within what `budget` leaves.
    async fn ask(
        &self,
        images: &Images,
        action: Action,
        budget: Option<Budget>,
    ) -> Result<Reply, ProtocolError> {
        let deadline = budget.map_or(REQUEST_DEADLINE, |b| b.cap(REQUEST_DEADLINE));
        self.ask_within(images, action, deadline).await
    }

    /// Runs one request in `pohunek-sandbox host` within `deadline`.
    ///
    /// A caller that spends the create's tool share passes that share, so that
    /// a stalled request cannot eat the room the instance is kept.
    async fn ask_within(
        &self,
        images: &Images,
        action: Action,
        deadline: Duration,
    ) -> Result<Reply, ProtocolError> {
        if deadline.is_zero() {
            return Err(unavailable(
                "sandbox create ran out of budget before calling the provider",
                "start the session again",
            ));
        }
        let request = Request {
            state_directory: self.state_directory(),
            images: images.clone(),
            action,
        };
        let failed = |what: String| unavailable(&what, "run `pohunek sandbox setup` again");
        let input = serde_json::to_vec(&request).map_err(|error| failed(error.to_string()))?;
        let exchange = async {
            let mut child = tokio::process::Command::new(&self.config.supervisor)
                .arg("host")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(&input).await?;
            }
            child.wait_with_output().await
        };
        let output = tokio::time::timeout(deadline, exchange)
            .await
            .map_err(|_elapsed| failed("pohunek-sandbox did not answer in time".to_owned()))?
            .map_err(|error| failed(format!("pohunek-sandbox cannot run: {error}")))?;
        serde_json::from_slice(&output.stdout).map_err(|_unread| {
            failed(format!(
                "pohunek-sandbox gave no answer ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        })
    }
}

fn ready(version: String) -> SandboxStatus {
    SandboxStatus {
        state: SandboxSetupState::Ready,
        what: None,
        remedy: None,
        version: Some(version),
        tools_left_out: Vec::new(),
        downloads: Vec::new(),
        limits: None,
        image: None,
        kernel_warning: None,
    }
}

/// Refuses a session where its files would fill the disk at once.
fn require_room(directory: &Path) -> Result<(), ProtocolError> {
    let shown = directory.display();
    let space = rustix::fs::statvfs(directory).map_err(|error| {
        unavailable(
            &format!("the room in {shown} cannot be read: {error}"),
            "run `pohunek doctor`",
        )
    })?;
    let free = space.f_bavail.saturating_mul(space.f_frsize);
    if free >= MIN_FREE_BYTES {
        return Ok(());
    }
    Err(unavailable(
        &format!(
            "{shown} has {} MiB free and a session takes at least {} MiB",
            free / (1024 * 1024),
            MIN_FREE_BYTES / (1024 * 1024)
        ),
        &format!("free space on the file system of {shown}, then start the session again"),
    ))
}

/// Why no seed of `repository` was built, with the step that helps.
fn seed_refusal(repository: &Path, seeds: &Path, error: &io::Error) -> ProtocolError {
    let said = error.to_string();
    if said.contains("No space left on device") {
        let shown = seeds.display();
        let free = rustix::fs::statvfs(seeds).map_or_else(
            |error| format!("its free space cannot be read: {error}"),
            |space| {
                let free = space.f_bavail.saturating_mul(space.f_frsize);
                format!("{} MiB free", free / (1024 * 1024))
            },
        );
        return unavailable(
            &format!("the seed cannot be built in {shown}, {free}: {said}"),
            &format!("free space on the file system of {shown}, then start the session again"),
        );
    }
    let remedy = if said.contains("lazy fetching disabled") || said.contains("promisor") {
        format!(
            "run `git -C {} fetch --refetch --no-filter origin` to complete this partial clone",
            repository.display()
        )
    } else {
        "run `pohunek sandbox status` to see what is missing".to_owned()
    };
    unavailable(&format!("the seed cannot be built: {said}"), &remedy)
}

/// The error of a request the provider did not carry out.
fn refused(reply: Reply) -> ProtocolError {
    match stopped(reply) {
        Ok(status) => unavailable(
            status.what.as_deref().unwrap_or("the sandbox is not ready"),
            status
                .remedy
                .as_deref()
                .unwrap_or("run `pohunek sandbox setup`"),
        ),
        Err(error) => error,
    }
}

/// The status of a host the provider cannot use, from its reply.
fn stopped(reply: Reply) -> Result<SandboxStatus, ProtocolError> {
    let (what, remedy) =
        match reply {
            Reply::Unavailable { what, remedy } => (what, remedy),
            Reply::NotApplied { reason } => (
                reason,
                "start sessions on this host without a sandbox".to_owned(),
            ),
            Reply::LoginRefused { message } => return Err(ProtocolError::new(
                ErrorClass::Daemon,
                SANDBOX_LOGIN_REFUSED_CODE,
                message,
                Some(
                    "run the session with the login it was created with, or start a new session"
                        .to_owned(),
                ),
            )),
            Reply::Failed { message } => (message, "run `pohunek sandbox setup` again".to_owned()),
            other => {
                return Err(unavailable(
                    &format!("pohunek-sandbox answered {other:?}"),
                    "install the daemon and pohunek-sandbox of one release",
                ))
            }
        };
    Ok(SandboxStatus {
        state: SandboxSetupState::Unavailable,
        what: Some(what),
        remedy: Some(remedy),
        version: None,
        tools_left_out: Vec::new(),
        downloads: Vec::new(),
        limits: None,
        image: None,
        kernel_warning: None,
    })
}

/// A `sandbox_unavailable` error with its one remedy.
pub(crate) fn unavailable(what: &str, remedy: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_UNAVAILABLE_CODE,
        what,
        Some(remedy.to_owned()),
    )
}

/// Room a setup takes: every download, and its files twice, as the client
/// unpacks them before the daemon installs its own copy.
fn needed_bytes(downloads: &[SandboxDownload]) -> u64 {
    downloads
        .iter()
        .map(|download| {
            download.bytes + 2 * download.files.iter().map(|file| file.bytes).sum::<u64>()
        })
        .sum()
}

/// Whether `path` holds the pinned content of `file`.
fn is_released(path: &Path, file: &SandboxFile) -> io::Result<bool> {
    let mut input = match File::open(path) {
        Ok(input) => input,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if input.metadata()?.len() != file.bytes {
        return Ok(false);
    }
    let mut hash = Sha256::new();
    let mut buffer = vec![0; COPY_BYTES];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hexadecimal(&hash.finalize()) == file.sha256)
}

fn artifact(images: &Path, name: &str, sha256: &str) -> Artifact {
    Artifact {
        path: images.join(sha256).join(name),
        sha256: Digest::new(sha256).expect("a pinned or computed digest"),
    }
}

async fn blocking(
    work: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> Result<(), ProtocolError> {
    let failed = |what: String| unavailable(&what, "run `pohunek sandbox setup` again");
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| failed(error.to_string()))?
        .map_err(|error| failed(error.to_string()))
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(DIRECTORY_MODE)
        .create(path)
}

/// Copies `source` to its place under `images`, if it is the pinned file.
fn install(source: &Path, images: &Path, file: &SandboxFile) -> io::Result<()> {
    let target = images.join(&file.sha256).join(&file.name);
    let mode = if file.name == pins::MONITOR || file.name == pins::HELPER {
        PROGRAM_MODE
    } else {
        DATA_MODE
    };
    let mut input = File::open(source)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", source.display())))?;
    write_checked(&target, mode, |output| {
        let mut hash = Sha256::new();
        let mut buffer = vec![0; COPY_BYTES];
        let mut copied = 0_u64;
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            copied += read as u64;
            // A file of another size is refused before it fills the disk.
            if copied > file.bytes {
                break;
            }
            hash.update(&buffer[..read]);
            output.write_all(&buffer[..read])?;
        }
        if copied != file.bytes || hexadecimal(&hash.finalize()) != file.sha256 {
            return Err(io::Error::other(format!(
                "{} is not the released file: its size or SHA-256 differs",
                source.display()
            )));
        }
        Ok(())
    })
}

/// Puts at `path` what `write` produces, and nothing when it fails.
fn write_checked(
    path: &Path,
    mode: u32,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("a file has no directory"))?;
    create_private_directory(directory)?;
    let partial = path.with_extension(PARTIAL_EXTENSION);
    let produced = (|| {
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&partial)?;
        write(&mut file)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&partial, path)
    })();
    if produced.is_err() {
        // Already failed; a leftover partial file is overwritten next time.
        let _ = fs::remove_file(&partial);
    }
    produced
}

fn hexadecimal(digest: &[u8]) -> String {
    use std::fmt::Write as _;
    digest.iter().fold(String::new(), |mut text, byte| {
        // Writing into a `String` cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use protocol::SandboxPacking;

    use super::*;

    fn test_host(
        root: &Path,
        config_error: Option<String>,
        network: Policy,
    ) -> (SandboxHost, PathBuf) {
        let sandbox = root.join("sandbox");
        let images = sandbox.join("images");
        let mut downloads = Vec::new();
        for (name, content) in [
            ("firecracker", "monitor"),
            ("cpu-template-helper", "helper"),
            ("kernel-x86_64", "kernel"),
            ("rootfs-x86_64.ext4", "rootfs"),
        ] {
            let bytes = content.as_bytes();
            let sha256 = hexadecimal(&Sha256::digest(bytes));
            let folder = images.join(&sha256);
            fs::create_dir_all(&folder).expect("create image folder");
            fs::write(folder.join(name), bytes).expect("write image file");
            downloads.push(SandboxDownload {
                url: format!("https://example.invalid/{name}"),
                sha256: sha256.clone(),
                bytes: bytes.len() as u64,
                packing: SandboxPacking::Plain,
                files: vec![SandboxFile {
                    name: name.to_owned(),
                    member: None,
                    sha256,
                    bytes: bytes.len() as u64,
                }],
            });
        }
        let guest = root.join("guest");
        fs::write(&guest, "guest").expect("write guest");
        let log = root.join("requests.jsonl");
        let supervisor = root.join("supervisor");
        pohunek_test_support::fs::write_executable(
            &supervisor,
            format!(
                "#!/bin/sh\nrequest=$(cat)\nprintf '%s\\n' \"$request\" >> '{}'\n\
                 case \"$request\" in\n\
                   *'\"action\":{{\"name\":\"probe\"'*) printf '{{\"result\":\"ready\",\"version\":\"1.2.3\"}}' ;;\n\
                   *'\"action\":{{\"name\":\"resume\"'*) printf '{{\"result\":\"prepared\",\"arguments\":[\"--instance\",\"s-01\"]}}' ;;\n\
                   *) printf '{{\"result\":\"done\"}}' ;;\n\
                 esac\n",
                log.display()
            ),
        )
        .expect("write supervisor");
        let mut host = SandboxHost::new(SandboxHostConfig {
            directory: sandbox,
            supervisor,
            guest,
            machine: MachineSize {
                cpus: 1,
                memory_mib: 512,
                disk_mib: 256,
            },
            idle_export_interval: Duration::from_mins(10),
            home: root.join("home"),
            read: Vec::new(),
            create_budget: DEFAULT_CREATE_BUDGET,
            part_deadline: DEFAULT_PART_DEADLINE,
            tool_spare_bytes: TOOL_SPARE_BYTES,
            host_root: root.to_path_buf(),
            network,
            config_error,
        });
        host.downloads = downloads;
        (host, log)
    }

    #[tokio::test]
    async fn setup_and_resume_refuse_invalid_sandbox_config() {
        let directory = pohunek_test_support::tempdir().expect("tempdir");
        let (host, log) = test_host(
            directory.path(),
            Some("unknown key `bogus`".to_owned()),
            Policy::default(),
        );

        let status = host.setup(None).await.expect("setup returns status");
        assert_eq!(status.state, SandboxSetupState::Unavailable, "{status:?}");
        assert!(
            status
                .what
                .as_deref()
                .is_some_and(|what| what.contains("bogus")),
            "{status:?}"
        );
        assert!(
            !log.exists(),
            "setup must not invoke the supervisor when config is refused"
        );

        let error = host
            .resume("s-01REFUSED", None)
            .await
            .expect_err("resume must refuse invalid config");
        assert_eq!(error.code, "sandbox_unavailable", "{error:?}");
        assert!(error.msg.contains("bogus"), "{error:?}");
        assert!(
            !log.exists(),
            "resume must not invoke the supervisor when config is refused"
        );
    }

    #[tokio::test]
    async fn resume_keeps_recorded_policy_instead_of_sending_updated_network() {
        let directory = pohunek_test_support::tempdir().expect("tempdir");
        let updated = Policy {
            ports: vec![443],
            names: Some(vec!["updated.example".to_owned()]),
        };
        let (host, log) = test_host(directory.path(), None, updated);

        let launch = host
            .resume("s-01POLICY", None)
            .await
            .expect("resume succeeds");
        assert_eq!(launch.instance, "s-01POLICY");
        let requests = fs::read_to_string(&log).expect("requests log");
        let resume_line = requests
            .lines()
            .find(|line| line.contains("\"name\":\"resume\""))
            .expect("resume request recorded");
        assert!(
            !resume_line.contains("updated.example"),
            "resume must not re-apply updated [sandbox] network policy: {resume_line}"
        );
    }
}
