//! The Firecracker provider: a jailed `microVM` on Linux `x86_64` with no network
//! card and no shared folder.
//!
//! Its state directory holds the record of the setup check and one directory
//! per instance.

mod export;
#[cfg(feature = "roles")]
mod handover;
mod instance;
#[cfg(feature = "roles")]
pub(super) mod login;
mod probe;
mod processes;
mod refusals;
mod run;
mod session;
mod vmm;

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub use run::{run, Session};

use crate::artifact::{io_error, verify, Stamp};
use crate::host::{jail_refusal, kernel_release, Vendor};
use crate::import::{self, Answer, GitProgram};
use crate::jail::{Access, Bubblewrap, Jail, JailError, JailKeeper, RunningJail};
use crate::probe::ToolProbeFailure;
use crate::tools::ToolDisk;
use crate::{
    Artifact, InstanceId, LaunchCommand, LoginUse, Plan, Provider, Readiness, ReapOutcome,
    SandboxError, StopOutcome, VmLimits, MAX_CPUS, MAX_MEMORY_MIB,
};

/// Owner-only mode of the provider's directories.
const DIRECTORY_MODE: u32 = 0o700;
/// Owner-only mode of the provider's files.
const FILE_MODE: u32 = 0o600;
/// Record of the last successful setup, in the state directory.
const SETUP_RECORD: &str = "setup.json";
/// Directory of the instance directories, in the state directory.
const INSTANCES: &str = "instances";
/// Description of one instance, in its directory.
const INSTANCE_RECORD: &str = "instance.json";
/// Rendered hook and recipe files for an instance, mode 0600, never visible
/// inside any jail.
pub const GUEST_FILES_RECORD: &str = "guest-files.json";
/// Socket of the instance directory on which its running supervisor takes
/// requests for an export.
const REQUESTS: &str = "request.sock";
/// What a requested export may take beyond the guest's own deadline.
const REQUEST_MARGIN: Duration = Duration::from_secs(5);
/// Where distributions install the ext4 formatter.
const MKE2FS_LOCATIONS: [&str; 4] = [
    "/usr/sbin/mke2fs",
    "/sbin/mke2fs",
    "/usr/bin/mke2fs",
    "/run/current-system/sw/bin/mke2fs",
];
/// Where distributions install Git, which imports what a guest committed.
const GIT_LOCATIONS: [&str; 3] = ["/usr/bin/git", "/bin/git", "/run/current-system/sw/bin/git"];
const MIB: u64 = 1024 * 1024;
/// Inodes an image with content gets beyond one for each of its files.
const SPARE_INODES: u64 = 4096;
/// Smallest seed image, which also holds the file system's tables.
const MIN_SEED_MIB: u64 = 32;
/// Block size of the images.
const BLOCK_BYTES: u64 = 4096;
/// Processors and memory of the machine the setup check boots a template for.
const CHECK_CPUS: u8 = 1;
const CHECK_MEMORY_MIB: u32 = 512;
/// What a running instance needs in its directory, with its description. The
/// record of what the guest reported at the gate is kept, and so is the lock
/// file: another file under its name would be another lock.
const RUN_DIRECTORIES: [&str; 2] = ["s", "resolver"];
const RUN_FILES: [&str; 5] = [
    "config.json",
    "cpu.json",
    "monitor.json",
    INSTANCE_RECORD,
    GUEST_FILES_RECORD,
];
/// The host's file system root.
pub(crate) const HOST_ROOT: &str = "/";

/// The host files the provider runs a sandbox with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Images {
    /// The virtual machine monitor.
    pub monitor: Artifact,
    /// Firecracker's `cpu-template-helper`, of the same release.
    pub template_helper: Artifact,
    /// Guest kernel.
    pub kernel: Artifact,
    /// Guest helper.
    pub initrd: Artifact,
    /// Guest root disk.
    pub root_disk: Artifact,
}

/// The Firecracker provider of one host.
#[derive(Debug, Clone)]
pub struct Firecracker {
    /// Owner-only directory of the setup record and the instances.
    pub state_directory: PathBuf,
    /// The files it runs.
    pub images: Images,
    /// The `pohunek-sandbox` program.
    pub supervisor: PathBuf,
}

/// What the setup check established.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupRecord {
    vendor: Vendor,
    kernel_release: String,
    /// One stamp per digest setup has checked, so a session prepared with
    /// earlier files still launches without hashing them again.
    stamps: BTreeMap<String, Stamp>,
}

impl SetupRecord {
    fn stamp(&self, artifact: &Artifact) -> Option<&Stamp> {
        self.stamps.get(artifact.sha256.as_str())
    }
}

/// What the supervisor needs to run one instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    plan: Plan,
    monitor: Artifact,
}

impl Firecracker {
    /// Reports whether this host can run a sandbox.
    #[must_use]
    pub fn probe(&self) -> Readiness {
        match self.check_host() {
            Ok((bubblewrap, version)) => Readiness::Ready {
                version,
                limits: VmLimits {
                    cpus: MAX_CPUS,
                    memory_mib: MAX_MEMORY_MIB,
                },
                binding: bubblewrap.binding(),
            },
            Err(SandboxError::Unavailable { what, remedy }) => Readiness::Missing { what, remedy },
            Err(error) => Readiness::Missing {
                what: error.to_string(),
                remedy: "run `pohunek sandbox setup` again".to_owned(),
            },
        }
    }

    /// The host without the setup record: platform, processor, KVM and a jail
    /// that runs the monitor.
    fn check_machine(&self) -> Result<(Vendor, Bubblewrap, String), SandboxError> {
        let (vendor, bubblewrap) = Self::check_processor()?;
        let version = self.monitor_version(&bubblewrap)?;
        self.check_supervisor(&bubblewrap)?;
        Ok((vendor, bubblewrap, version))
    }

    /// What can be told of the host before any file is installed, with
    /// `needed_bytes` of room for the files under the state directory.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Unavailable`] with what is missing.
    pub fn preflight(&self, needed_bytes: u64) -> Result<(), SandboxError> {
        let (_vendor, bubblewrap) = Self::check_processor()?;
        self.check_supervisor(&bubblewrap)?;
        installed(&MKE2FS_LOCATIONS, "mke2fs", "Install e2fsprogs")?;
        installed(&GIT_LOCATIONS, "git", "Install git")?;
        let free = free_bytes(&self.state_directory)
            .map_err(|source| io_error(&self.state_directory, source))?;
        if free < needed_bytes {
            const MIB: u64 = 1024 * 1024;
            return Err(SandboxError::Unavailable {
                what: format!(
                    "{} has {} MiB free and the sandbox files take {} MiB",
                    self.state_directory.display(),
                    free / MIB,
                    needed_bytes.div_ceil(MIB)
                ),
                remedy: "Free the space and run the setup again".to_owned(),
            });
        }
        Ok(())
    }

    /// Platform, processor, KVM and bubblewrap.
    fn check_processor() -> Result<(Vendor, Bubblewrap), SandboxError> {
        let unavailable = |what: &str, remedy: &str| SandboxError::Unavailable {
            what: what.to_owned(),
            remedy: remedy.to_owned(),
        };
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(unavailable(
                "sandboxes run on Linux x86_64 only",
                "Start the session without a sandbox",
            ));
        }
        let vendor = Vendor::of_this_processor().ok_or_else(|| {
            unavailable(
                "the processor vendor has no CPU template",
                "Use a computer with an AMD or Intel processor",
            )
        })?;
        File::options()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(|error| {
                unavailable(
                    &format!("/dev/kvm cannot be opened: {error}"),
                    "Enable virtualization in the firmware and join the group of /dev/kvm",
                )
            })?;
        let bubblewrap = Bubblewrap::discover().map_err(|error| match error {
            JailError::Missing => unavailable("bubblewrap is not installed", "Install bubblewrap"),
            other => unavailable(&other.to_string(), "Install bubblewrap 0.9 or newer"),
        })?;
        // Known now, and otherwise only when work is taken out of a session.
        GitProgram::find(std::env::var_os("PATH").as_deref())?
            .check(Path::new(HOST_ROOT), &bubblewrap)?;
        Ok((vendor, bubblewrap))
    }

    /// Runs the supervisor alone in a jail, as the relay runs.
    fn check_supervisor(&self, bubblewrap: &Bubblewrap) -> Result<(), SandboxError> {
        let unavailable = |what: String| SandboxError::Unavailable {
            what,
            remedy: "Install the statically linked pohunek-sandbox".to_owned(),
        };
        let shown = self.supervisor.display();
        if !self.supervisor.is_file() {
            return Err(unavailable(format!("{shown} is absent")));
        }
        let mut jail = crate::relay::jail(&self.supervisor, None)?;
        jail.args = vec!["check".into()];
        run_jail(bubblewrap, &jail)
            .map(drop)
            .map_err(|error| match error {
                RunError::Jail(error) => jail_error(&error),
                // Only the start of the program inside the jail says that it
                // needs files the jail lacks.
                RunError::Run(error) if error.to_string().contains("execvp") => unavailable(
                    format!("{shown} does not start on its own, as a static program does: {error}"),
                ),
                RunError::Run(error) => {
                    let (what, remedy) = jail_refusal(Path::new(HOST_ROOT), &error.to_string());
                    SandboxError::Unavailable { what, remedy }
                }
            })
    }

    /// Runs the monitor's version command in a jail, which shows that this host
    /// can jail at all.
    fn monitor_version(&self, bubblewrap: &Bubblewrap) -> Result<String, SandboxError> {
        let (monitor, _stamp) = verify(&self.images.monitor, None)?;
        let jail = Jail {
            network: crate::jail::Network::Isolated,
            mounts: vec![crate::jail::Mount {
                source: crate::jail::Source::Opened(monitor),
                inside: "/firecracker".into(),
                access: Access::ReadOnly,
            }],
            program: "/firecracker".into(),
            args: vec!["--version".into()],
            keep_open: None,
            env: Vec::new(),
        };
        let refused = |failure: String| {
            let (what, remedy) = jail_refusal(Path::new(HOST_ROOT), &failure);
            SandboxError::Unavailable { what, remedy }
        };
        let output = run_jail(bubblewrap, &jail).map_err(|error| match error {
            RunError::Jail(error) => jail_error(&error),
            RunError::Run(error) => refused(error.to_string()),
        })?;
        output
            .lines()
            .find_map(|line| line.strip_prefix("Firecracker "))
            .map(str::to_owned)
            .ok_or_else(|| refused(format!("unexpected output: {output}")))
    }

    fn check_host(&self) -> Result<(Bubblewrap, String), SandboxError> {
        let (vendor, bubblewrap, version) = self.check_machine()?;
        let not_set_up = |what: &str| SandboxError::Unavailable {
            what: what.to_owned(),
            remedy: "run `pohunek sandbox setup`".to_owned(),
        };
        let record: SetupRecord = read_json(&self.state_directory.join(SETUP_RECORD))
            .map_err(|_unread| not_set_up("the sandbox is not set up"))?;
        let release = kernel_release(Path::new(HOST_ROOT))
            .map_err(|error| io_error(Path::new(HOST_ROOT), error))?;
        if record.vendor != vendor || record.kernel_release != release {
            return Err(not_set_up(
                "the host kernel or processor changed since the setup",
            ));
        }
        for artifact in [
            &self.images.monitor,
            &self.images.kernel,
            &self.images.initrd,
            &self.images.root_disk,
        ] {
            // The template check of the setup holds for the files it ran with.
            let stamp = record
                .stamp(artifact)
                .ok_or_else(|| not_set_up("the sandbox files changed since the setup"))?;
            verify(artifact, Some(stamp))?;
        }
        Ok((bubblewrap, version))
    }

    /// Checks every file in full and that the host's KVM applies the CPU
    /// template, and records both.
    ///
    /// Run again after a change of the host kernel or processor.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Unavailable`] with what is missing, and
    /// [`SandboxError::NotApplied`] when the template is not applied.
    pub fn setup(&self) -> Result<(), SandboxError> {
        let (vendor, bubblewrap, _version) = self.check_machine()?;
        create_private_directory(&self.state_directory)?;
        let (helper, _helper) = verify(&self.images.template_helper, None)?;
        let (_, monitor) = verify(&self.images.monitor, None)?;
        let (kernel_file, kernel) = verify(&self.images.kernel, None)?;
        let (initrd_file, initrd) = verify(&self.images.initrd, None)?;
        let (_, root_disk) = verify(&self.images.root_disk, None)?;
        self.check_template(
            &bubblewrap,
            vendor,
            &helper,
            &vmm::MachineFiles {
                kernel: kernel_file,
                initrd: initrd_file,
                read_only_disks: Vec::new(),
                session_disk: None,
            },
        )?;
        let release = kernel_release(Path::new(HOST_ROOT))
            .map_err(|error| io_error(Path::new(HOST_ROOT), error))?;
        let record = self.state_directory.join(SETUP_RECORD);
        // An unreadable record only costs hashing the earlier files again.
        let mut stamps = read_json::<SetupRecord>(&record)
            .map(|earlier| earlier.stamps)
            .unwrap_or_default();
        for stamp in [monitor, kernel, initrd, root_disk] {
            stamps.insert(stamp.sha256().as_str().to_owned(), stamp);
        }
        write_json(
            &record,
            &SetupRecord {
                vendor,
                kernel_release: release,
                stamps,
            },
        )
    }

    fn check_template(
        &self,
        bubblewrap: &Bubblewrap,
        vendor: Vendor,
        helper: &std::sync::Arc<crate::jail::OpenedFile>,
        files: &vmm::MachineFiles,
    ) -> Result<(), SandboxError> {
        let plan = Plan {
            instance: InstanceId::new("setup-check")?,
            kernel: self.images.kernel.clone(),
            initrd: self.images.initrd.clone(),
            read_only_disks: Vec::new(),
            session_disk: self.images.root_disk.path.clone(),
            session_disk_mib: 1,
            checkout: None,
            user: None,
            tool_disks: Vec::new(),
            network: None,
            login: None,
            vsock: vec![crate::VsockPort::Control, crate::VsockPort::Terminal],
            cpus: CHECK_CPUS,
            memory_mib: CHECK_MEMORY_MIB,
        };
        let config = self.state_directory.join("check-config.json");
        let template = self.state_directory.join("check-cpu.json");
        let mut checked = vmm::configuration(&plan);
        // The check runs no guest: it has no disk, no socket directory, and
        // takes its template from the command line.
        if let Some(configuration) = checked.as_object_mut() {
            for key in ["vsock", "cpu-config"] {
                configuration.remove(key);
            }
            // Required by the monitor, so left empty rather than removed.
            configuration.insert("drives".to_owned(), serde_json::Value::Array(Vec::new()));
        }
        write_json(&config, &checked)?;
        write_file(&template, vendor.template().as_bytes())?;
        let jail = vmm::jail(
            helper,
            files,
            vec![
                (&config, vmm::CONFIG, Access::ReadOnly),
                (&template, vmm::TEMPLATE, Access::ReadOnly),
            ],
            &[
                "template",
                "verify",
                "--config",
                vmm::CONFIG,
                "--template",
                vmm::TEMPLATE,
            ],
        );
        run_jail(bubblewrap, &jail)
            .map(drop)
            .map_err(|error| match error {
                RunError::Jail(error) => jail_error(&error),
                RunError::Run(error) => SandboxError::NotApplied {
                    reason: format!("the CPU template check failed: {error}"),
                },
            })
    }

    /// Creates the instance directory and the session disk of `plan`.
    ///
    /// Repeating the call with the same plan changes nothing. A stopped
    /// instance also takes another monitor, kernel and guest helper, as they
    /// change with the programs installed on the host; its disks stay.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError`] for a refused plan, another plan under the same
    /// instance id, or a file that cannot be written.
    pub fn prepare(&self, plan: &Plan) -> Result<(), SandboxError> {
        plan.validate()?;
        let directory = self.instance_directory(&plan.instance);
        create_private_directory(&self.state_directory)?;
        create_private_directory(&self.state_directory.join(INSTANCES))?;
        create_private_directory(&directory)?;
        let instance = Instance {
            plan: plan.clone(),
            monitor: self.images.monitor.clone(),
        };
        let record = directory.join(INSTANCE_RECORD);
        // Held while the description of a stopped instance is replaced.
        let mut claim = None;
        if record.exists() {
            let existing: Instance = read_json(&record)?;
            let with_new_programs = Plan {
                kernel: plan.kernel.clone(),
                initrd: plan.initrd.clone(),
                ..existing.plan.clone()
            };
            // The login is not part of the identity of an instance: a resume
            // may run it with the login the store holds now.
            if without_login(&with_new_programs) != without_login(&instance.plan) {
                return Err(io_error(
                    &record,
                    io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "the instance was prepared with another plan",
                    ),
                ));
            }
            if existing != instance {
                claim = Some(
                    instance::claim(&directory).map_err(|source| io_error(&directory, source))?,
                );
            }
        }
        create_session_disk(&plan.session_disk, plan.session_disk_mib)?;
        write_json(&record, &instance)?;
        drop(claim);
        Ok(())
    }

    /// Readies a stopped instance to run again on its session disk, with the
    /// monitor, kernel and guest helper of this core.
    ///
    /// Nothing is created: a session disk or a disk of the plan that is gone
    /// refuses. The login the instance runs with is the one of `login`, which
    /// the daemon resolved from the login store; an instance that runs with
    /// another login than its plan names is refused, so that a session never
    /// reaches an upstream its owner did not allow.
    ///
    /// The resumed instance keeps its original recorded plan — including its
    /// network policy (`plan.network`), machine size, and tool disks — rather
    /// than re-applying updated `[sandbox]` settings; only `kernel`, `initrd`,
    /// and the validated `login` grant are replaced.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Unavailable`] for what is gone,
    /// [`SandboxError::LoginRefused`] for a login the instance may not run
    /// with, and the errors of [`Self::prepare`].
    pub fn resume(
        &self,
        instance: &InstanceId,
        login: Option<LoginUse>,
    ) -> Result<(), SandboxError> {
        let record = self.instance_directory(instance).join(INSTANCE_RECORD);
        let gone = |what: &str, remedy: &str| SandboxError::Unavailable {
            what: what.to_owned(),
            remedy: remedy.to_owned(),
        };
        if !record.is_file() {
            return Err(gone(
                "nothing of the session's sandbox is left",
                "remove the session with `pohunek session rm`",
            ));
        }
        let existing: Instance = read_json(&record)?;
        if !existing.plan.session_disk.is_file() {
            return Err(gone(
                "the session disk is missing",
                "remove the session with `pohunek session rm`",
            ));
        }
        if !existing
            .plan
            .read_only_disks
            .iter()
            .all(|disk| disk.path.is_file())
            || !existing
                .plan
                .tool_disks
                .iter()
                .all(|disk| disk.path.is_file())
        {
            return Err(gone(
                "the image the session was created with is gone",
                "start a new session",
            ));
        }
        let mut plan = Plan {
            kernel: self.images.kernel.clone(),
            initrd: self.images.initrd.clone(),
            ..existing.plan
        };
        if let Some(login) = login {
            let stored = plan
                .login
                .as_ref()
                .ok_or_else(|| SandboxError::LoginRefused {
                    message: "the session was created without a login and may not run with one"
                        .to_owned(),
                })?;
            // The login of the store now: the session runs with its id.
            plan.login = Some(LoginUse::resumed(stored, &login)?);
        }
        self.prepare(&plan)
    }

    /// Asks which programs of the tool disks do not start.
    ///
    /// The machine boots with the root image and the tool disks, with no
    /// network, no seed and no login: it only reads the disks and starts the
    /// programs of their folders with `--version`. Only a program the loader
    /// refuses is a failure.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError`] for a host that cannot run a machine, and
    /// [`SandboxError::NotApplied`] for a guest that reported nothing.
    pub fn probe_tools(&self, disks: &[ToolDisk]) -> Result<Vec<ToolProbeFailure>, SandboxError> {
        probe::probe_tools(self, disks)
    }

    /// Ends an instance and removes its directory with the session disk. Disks
    /// that instances share stay.
    ///
    /// Nothing is removed while some process of the instance may be left.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Io`] when the instance cannot be addressed or
    /// one of its files cannot be removed.
    pub fn remove(&self, instance: &InstanceId) -> Result<ReapOutcome, SandboxError> {
        let directory = self.instance_directory(instance);
        let ended =
            instance::end(&directory, None).map_err(|source| io_error(&directory, source))?;
        if let instance::End::Uncertain(reason) = ended {
            return Ok(ReapOutcome::Uncertain { reason });
        }
        if !directory.exists() {
            return Ok(ReapOutcome::Gone);
        }
        let Some(_held) =
            instance::hold(&directory).map_err(|source| io_error(&directory, source))?
        else {
            return Ok(ReapOutcome::Uncertain {
                reason: "the instance was started again".to_owned(),
            });
        };
        fs::remove_dir_all(&directory).map_err(|source| io_error(&directory, source))?;
        Ok(ReapOutcome::Gone)
    }

    /// Writes the ext4 image at `disk` that holds the files of `repository`,
    /// unless it is already there.
    ///
    /// The repository is one the host made; the guest only reads the image.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError`] when the files cannot be read or the image
    /// cannot be written.
    pub fn seed(&self, repository: &Path, disk: &Path) -> Result<(), SandboxError> {
        if disk.exists() {
            return Ok(());
        }
        let size = tree_bytes(repository).map_err(|source| io_error(repository, source))?;
        // Room for the file system's own tables beside the files.
        let mib = (size.saturating_mul(2) / MIB).saturating_add(MIN_SEED_MIB);
        let mib = u32::try_from(mib).map_err(|_overflow| {
            io_error(repository, io::Error::other("the repository is too large"))
        })?;
        let free = free_bytes(disk).map_err(|source| io_error(disk, source))?;
        // The image is sparse: what it takes is about what it holds.
        if free < size.saturating_add(MIN_SEED_MIB * MIB) {
            let directory = disk.parent().unwrap_or(disk).display();
            return Err(SandboxError::Unavailable {
                what: format!(
                    "{directory} has {} MiB free and the seed takes {} MiB",
                    free / MIB,
                    size.div_ceil(MIB).saturating_add(MIN_SEED_MIB)
                ),
                remedy: format!(
                    "free space on the file system of {directory}, then start the session again"
                ),
            });
        }
        format_disk(disk, mib, Some(repository))
    }

    /// Returns the supervisor command of a prepared instance.
    ///
    /// The caller appends `--stop-grace-ms <milliseconds>`, optionally
    /// `--hook-socket <path>`, then `--cwd <directory> -- <program>`, and gives
    /// the supervisor the program's environment.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Unavailable`] when the host can no longer run a
    /// sandbox, and [`SandboxError::Io`] for an unprepared instance.
    pub fn launch(&self, instance: &InstanceId) -> Result<LaunchCommand, SandboxError> {
        self.check_host()?;
        let directory = self.instance_directory(instance);
        let _prepared: Instance = read_json(&directory.join(INSTANCE_RECORD))?;
        Ok(LaunchCommand {
            program: self.supervisor.clone(),
            args: vec![
                "run".into(),
                "--state".into(),
                self.state_directory.clone().into(),
                "--instance".into(),
                instance.as_str().into(),
            ],
        })
    }

    fn instance_directory(&self, instance: &InstanceId) -> PathBuf {
        self.state_directory.join(INSTANCES).join(instance.as_str())
    }

    /// Ends a running instance, giving its program `grace` to exit.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Io`] when the instance cannot be addressed.
    pub fn stop(
        &self,
        instance: &InstanceId,
        grace: Duration,
    ) -> Result<StopOutcome, SandboxError> {
        let directory = self.instance_directory(instance);
        let ended = instance::end(&directory, Some(grace))
            .map_err(|source| io_error(&directory, source))?;
        Ok(match ended {
            instance::End::Gone => StopOutcome::Stopped,
            instance::End::Uncertain(reason) => StopOutcome::Uncertain { reason },
        })
    }

    /// The instances of which a process runs, or may: one that cannot be
    /// looked at counts. Nothing is signalled or changed.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Io`] when the instances cannot be listed.
    pub fn running(&self) -> Result<Vec<InstanceId>, SandboxError> {
        let instances = self.state_directory.join(INSTANCES);
        let entries = match fs::read_dir(&instances) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(io_error(&instances, source)),
        };
        let mut running = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| io_error(&instances, source))?;
            let Some(instance) = entry
                .file_name()
                .to_str()
                .and_then(|name| InstanceId::new(name).ok())
            else {
                continue;
            };
            if instance::runs(&entry.path()).unwrap_or(true) {
                running.push(instance);
            }
        }
        running.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(running)
    }

    /// Imports the newest export of `instance` against the repository
    /// `seed` of its seed, and moves the accepted packs into `packs`. `None`
    /// when there is no export; the flag says that nothing on the disk is
    /// newer than the one imported.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError`] for an instance without a checkout, a host
    /// whose git the jail cannot run, and an import that cannot run.
    pub fn import(
        &self,
        instance: &InstanceId,
        seed: &Path,
        packs: &Path,
    ) -> Result<Option<(Answer, bool)>, SandboxError> {
        let directory = self.instance_directory(instance);
        let record: Instance = read_json(&directory.join(INSTANCE_RECORD))?;
        let checkout = record.plan.checkout.ok_or_else(|| {
            io_error(&directory, io::Error::other("the instance has no checkout"))
        })?;
        let failed = |source| io_error(&directory, source);
        let Some((spool, complete)) =
            export::claim(&directory.join(export::SPOOL)).map_err(failed)?
        else {
            return Ok(None);
        };
        let known: Vec<String> = checkout
            .extra_ref
            .map(|extra| extra.commit)
            .into_iter()
            .collect();
        let answer = import::import(&import::Request {
            program: &self.supervisor,
            spool: &spool,
            output: &directory.join("import"),
            seed,
            packs,
            base: &checkout.commit,
            known: &known,
            git: &GitProgram::find(std::env::var_os("PATH").as_deref())?,
            limits: import::LIMITS,
        })?;
        Ok(Some((answer, complete)))
    }

    /// Asks the running machine of `instance` to export what it has now, and
    /// waits until that is stored. `false` when no machine of it takes the
    /// request or the export does not arrive.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Io`] when the instance cannot be addressed.
    pub fn request_export(&self, instance: &InstanceId) -> Result<bool, SandboxError> {
        let directory = self.instance_directory(instance);
        let failed = |source| io_error(&directory, source);
        let held = match File::open(&directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            held => held.map_err(failed)?,
        };
        let path = format!("/proc/self/fd/{}/{REQUESTS}", held.as_raw_fd());
        let Ok(mut supervisor) = UnixStream::connect(path) else {
            return Ok(false);
        };
        supervisor
            .set_read_timeout(Some(import::EXPORT_DEADLINE + REQUEST_MARGIN))
            .map_err(failed)?;
        let mut answer = [0];
        Ok(supervisor.read_exact(&mut answer).is_ok() && answer == [export::PUBLISHED])
    }

    /// Ends what a lost worker left of an instance, and removes its run
    /// directory once nothing of it is left. The session disk stays.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Io`] when the instance cannot be addressed.
    pub fn reap(&self, instance: &InstanceId) -> Result<ReapOutcome, SandboxError> {
        let directory = self.instance_directory(instance);
        let ended =
            instance::end(&directory, None).map_err(|source| io_error(&directory, source))?;
        Ok(match ended {
            // An instance that was never prepared has nothing to remove.
            instance::End::Gone if !directory.exists() => ReapOutcome::Gone,
            instance::End::Gone => match instance::hold(&directory)
                .map_err(|source| io_error(&directory, source))?
            {
                Some(_held) => {
                    remove_run_files(&directory).map_err(|source| io_error(&directory, source))?;
                    ReapOutcome::Gone
                }
                None => ReapOutcome::Uncertain {
                    reason: "the instance was started again".to_owned(),
                },
            },
            instance::End::Uncertain(reason) => ReapOutcome::Uncertain { reason },
        })
    }
}

impl Provider for Firecracker {
    fn probe(&self) -> Readiness {
        Self::probe(self)
    }

    fn prepare(&self, plan: &Plan) -> Result<(), SandboxError> {
        Self::prepare(self, plan)
    }

    fn launch(&self, instance: &InstanceId) -> Result<LaunchCommand, SandboxError> {
        Self::launch(self, instance)
    }

    fn stop(&self, instance: &InstanceId, grace: Duration) -> Result<StopOutcome, SandboxError> {
        Self::stop(self, instance, grace)
    }

    fn reap(&self, instance: &InstanceId) -> Result<ReapOutcome, SandboxError> {
        Self::reap(self, instance)
    }
}

/// Removes what runs of an instance left in its directory, by name, so a
/// session disk kept there stays, with the record it is run again from. An
/// emptied directory goes with them.
fn remove_run_files(directory: &Path) -> io::Result<()> {
    let gone = |result: io::Result<()>| match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    };
    let record = directory.join(INSTANCE_RECORD);
    // A record that cannot be read stays: its disk cannot be judged.
    let runs_again = record.exists()
        && read_json::<Instance>(&record).map_or(true, |instance| {
            let disk = instance.plan.session_disk;
            disk.starts_with(directory) && disk.is_file()
        });
    for name in RUN_DIRECTORIES {
        gone(fs::remove_dir_all(directory.join(name)))?;
    }
    for name in RUN_FILES {
        if runs_again && (name == INSTANCE_RECORD || name == GUEST_FILES_RECORD) {
            continue;
        }
        gone(fs::remove_file(directory.join(name)))?;
    }
    match fs::remove_dir(directory) {
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        other => gone(other),
    }
}

/// Reads and validates the instance's optional `guest-files.json` (mode 0600,
/// regular, single link, no symlink).
///
/// # Errors
///
/// Returns an `io::Error` if the file is unsafe, malformed, oversized, or
/// contains invalid guest files.
pub fn read_guest_files(directory: &Path) -> io::Result<Vec<crate::control::GuestFile>> {
    use std::os::unix::fs::MetadataExt as _;

    let path = directory.join(GUEST_FILES_RECORD);
    let no_follow = rustix::fs::OFlags::NOFOLLOW.bits().cast_signed();
    let mut file = match fs::File::options()
        .read(true)
        .custom_flags(no_follow)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "guest-files.json is not a regular file",
        ));
    }
    if metadata.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "guest-files.json must have exactly one link",
        ));
    }
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "guest-files.json is not owned by the current user",
        ));
    }
    if metadata.mode() & 0o777 != FILE_MODE {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "guest-files.json must have mode 0600",
        ));
    }
    let limit = u64::try_from(crate::control::MAX_HOST_MESSAGE_BYTES).unwrap_or(u64::MAX);
    if metadata.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "guest-files.json exceeds the host control message limit",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let files: Vec<crate::control::GuestFile> = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    crate::control::validate_guest_files(&files)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(files)
}

/// Atomically writes `files` to `<directory>/guest-files.json` with mode 0600.
///
/// # Errors
///
/// Returns an `io::Error` if validation fails or writing fails.
pub fn write_guest_files(directory: &Path, files: &[crate::control::GuestFile]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    crate::control::validate_guest_files(files)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let body = serde_json::to_vec(files)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let limit = crate::control::MAX_HOST_MESSAGE_BYTES;
    if body.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("guest-files.json exceeds {limit} bytes"),
        ));
    }
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(FILE_MODE))?;
    temp.write_all(&body)?;
    temp.as_file().sync_all()?;
    let target = directory.join(GUEST_FILES_RECORD);
    temp.persist(&target).map_err(|error| error.error)?;
    Ok(())
}

/// Why a jail could not be run to a successful end.
enum RunError {
    /// It could not be built.
    Jail(JailError),
    /// It did not start, or ended with a failure.
    Run(io::Error),
}

/// Runs `jail` to its end and returns what it wrote, requiring success.
fn run_jail(bubblewrap: &Bubblewrap, jail: &Jail) -> Result<String, RunError> {
    let mut command = jail.command(bubblewrap).map_err(RunError::Jail)?;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let keeper = JailKeeper::new().map_err(RunError::Run)?;
    let output = keeper
        .spawn(command)
        .and_then(RunningJail::wait_with_output)
        .map_err(RunError::Run)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(RunError::Run(io::Error::other(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))))
    }
}

/// What the owner is told when a jail cannot be built.
pub(crate) fn jail_error(error: &JailError) -> SandboxError {
    let remedy = match error {
        JailError::Writable(path) => format!(
            "This bubblewrap binds files by path, so only you may write their directories: \
             run chmod go-w {}",
            path.display()
        ),
        JailError::Foreign(_) => "This bubblewrap binds files by path, which is refused below \
             another user's directory: install bubblewrap 0.11 or newer, which binds \
             opened files"
            .to_owned(),
        _ => "run `pohunek sandbox setup`".to_owned(),
    };
    SandboxError::Unavailable {
        what: error.to_string(),
        remedy,
    }
}

/// Requires one of the places a distribution installs `program` to hold it.
fn installed(locations: &[&str], program: &str, remedy: &str) -> Result<PathBuf, SandboxError> {
    locations
        .iter()
        .map(PathBuf::from)
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| SandboxError::Unavailable {
            what: format!("{program} is not installed"),
            remedy: remedy.to_owned(),
        })
}

/// Bytes this user can still write where `path` is or would be created.
fn free_bytes(path: &Path) -> io::Result<u64> {
    let existing = path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let stat = rustix::fs::statvfs(existing)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Creates a blank ext4 disk of `mib` MiB unless the path already holds one.
fn create_session_disk(path: &Path, mib: u32) -> Result<(), SandboxError> {
    if path.exists() {
        return Ok(());
    }
    format_disk(path, mib, None)
}

/// Bytes of the files and directories of `root`, links not followed.
fn tree_bytes(root: &Path) -> io::Result<u64> {
    let mut total = 0_u64;
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            // A file takes at least one block.
            total = total.saturating_add(metadata.len().max(BLOCK_BYTES));
            if metadata.is_dir() {
                directories.push(entry.path());
            }
        }
    }
    Ok(total)
}

/// The files, directories and links below `root`.
fn tree_entries(root: &Path) -> io::Result<u64> {
    let mut total = 0_u64;
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            total = total.saturating_add(1);
            if entry.file_type()?.is_dir() {
                directories.push(entry.path());
            }
        }
    }
    Ok(total)
}

/// Creates the ext4 disk of `mib` MiB at `path`, holding the files of `content`
/// when given.
fn format_disk(path: &Path, mib: u32, content: Option<&Path>) -> Result<(), SandboxError> {
    let formatter = installed(&MKE2FS_LOCATIONS, "mke2fs", "Install e2fsprogs")?;
    // Formatted under another name, so a disk at `path` is always complete.
    let staged = path.with_extension("new");
    let failed = |source| io_error(&staged, source);
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(FILE_MODE)
        .open(&staged)
        .map_err(failed)?;
    file.set_len(u64::from(mib) * 1024 * 1024).map_err(failed)?;
    let mut command = Command::new(formatter);
    command.args(["-q", "-F", "-t", "ext4"]);
    if let Some(content) = content {
        // By size alone a tree of small files runs out of inodes.
        let entries = tree_entries(content).map_err(|source| io_error(content, source))?;
        let inodes = entries.saturating_add(SPARE_INODES);
        command.arg("-N").arg(inodes.to_string());
        command.arg("-d").arg(content);
    }
    let output = command
        .arg(&staged)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(failed)?;
    if !output.status.success() {
        // Its last words say which it was, as a full disk.
        let said = String::from_utf8_lossy(&output.stderr);
        let shown = path.parent().unwrap_or(path).display();
        return Err(SandboxError::Unavailable {
            what: format!(
                "mke2fs cannot write {}: {} ({})",
                path.display(),
                said.trim(),
                output.status
            ),
            remedy: format!("see that {shown} has free space, then try again"),
        });
    }
    fs::rename(&staged, path).map_err(failed)
}

fn create_private_directory(path: &Path) -> Result<(), SandboxError> {
    match DirBuilder::new().mode(DIRECTORY_MODE).create(path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(io_error(path, error)),
        _ => Ok(()),
    }
}

/// The plan without its login, which a resume may replace.
fn without_login(plan: &Plan) -> Plan {
    Plan {
        login: None,
        ..plan.clone()
    }
}

fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    write_file(path, content).map_err(io::Error::other)
}

fn write_file(path: &Path, content: &[u8]) -> Result<(), SandboxError> {
    let staged = path.with_extension("new");
    let write = || -> io::Result<()> {
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(FILE_MODE)
            .open(&staged)?;
        file.write_all(content)?;
        file.sync_all()?;
        fs::rename(&staged, path)
    };
    write().map_err(|source| io_error(path, source))
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), SandboxError> {
    let content = serde_json::to_vec(value).map_err(|error| io_error(path, error.into()))?;
    write_file(path, &content)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, SandboxError> {
    let content = fs::read(path).map_err(|source| io_error(path, source))?;
    serde_json::from_slice(&content).map_err(|error| io_error(path, error.into()))
}
