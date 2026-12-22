//! The Firecracker provider: a jailed `microVM` on Linux `x86_64` with no network
//! card and no shared folder.
//!
//! Its state directory holds the record of the setup check and one directory
//! per instance.

mod instance;
mod processes;
mod run;
mod session;
mod vmm;

use std::fs::{self, DirBuilder, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub use run::{run, Session};

use crate::artifact::{io_error, verify, Stamp};
use crate::host::{jail_refusal, kernel_release, Vendor};
use crate::jail::{Access, Bubblewrap, Jail, JailError, JailKeeper};
use crate::{
    Artifact, InstanceId, LaunchCommand, Plan, Provider, Readiness, ReapOutcome, SandboxError,
    StopOutcome, VmLimits, MAX_CPUS, MAX_MEMORY_MIB,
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
/// Where distributions install the ext4 formatter.
const MKE2FS_LOCATIONS: [&str; 4] = [
    "/usr/sbin/mke2fs",
    "/sbin/mke2fs",
    "/usr/bin/mke2fs",
    "/run/current-system/sw/bin/mke2fs",
];
/// Processors and memory of the machine the setup check boots a template for.
const CHECK_CPUS: u8 = 1;
const CHECK_MEMORY_MIB: u32 = 512;
/// What a launch writes into an instance directory, with the instance's
/// description and lock.
const RUN_DIRECTORIES: [&str; 2] = ["s", "resolver"];
const RUN_FILES: [&str; 6] = [
    "config.json",
    "cpu.json",
    "gate.json",
    "monitor.json",
    "lock",
    INSTANCE_RECORD,
];
/// The host's file system root.
const HOST_ROOT: &str = "/";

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
    monitor: Stamp,
    kernel: Stamp,
    initrd: Stamp,
    root_disk: Stamp,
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
                remedy: "Set the sandbox up again".to_owned(),
            },
        }
    }

    /// The host without the setup record: platform, processor, KVM and a jail
    /// that runs the monitor.
    fn check_machine(&self) -> Result<(Vendor, Bubblewrap, String), SandboxError> {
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
        let version = self.monitor_version(&bubblewrap)?;
        self.check_supervisor(&bubblewrap)?;
        Ok((vendor, bubblewrap, version))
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
                RunError::Run(error) => unavailable(format!(
                    "{shown} does not start on its own, as a static program does: {error}"
                )),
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
            remedy: "Run the sandbox setup".to_owned(),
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
        for (artifact, stamp) in [
            (&self.images.kernel, &record.kernel),
            (&self.images.initrd, &record.initrd),
            (&self.images.root_disk, &record.root_disk),
        ] {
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
        write_json(
            &self.state_directory.join(SETUP_RECORD),
            &SetupRecord {
                vendor,
                kernel_release: release,
                monitor,
                kernel,
                initrd,
                root_disk,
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
            network: None,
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
    /// Repeating the call with the same plan changes nothing.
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
        if record.exists() {
            let existing: Instance = read_json(&record)?;
            if existing.plan != instance.plan {
                return Err(io_error(
                    &record,
                    io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "the instance was prepared with another plan",
                    ),
                ));
            }
        }
        create_session_disk(&plan.session_disk, plan.session_disk_mib)?;
        write_json(&record, &instance)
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
            instance::End::Gone => {
                remove_run_files(&directory).map_err(|source| io_error(&directory, source))?;
                ReapOutcome::Gone
            }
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
/// session disk kept there stays. An emptied directory goes with them.
fn remove_run_files(directory: &Path) -> io::Result<()> {
    let gone = |result: io::Result<()>| match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    };
    for name in RUN_DIRECTORIES {
        gone(fs::remove_dir_all(directory.join(name)))?;
    }
    for name in RUN_FILES {
        gone(fs::remove_file(directory.join(name)))?;
    }
    match fs::remove_dir(directory) {
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        other => gone(other),
    }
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
        .and_then(std::process::Child::wait_with_output)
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
fn jail_error(error: &JailError) -> SandboxError {
    let remedy = match error {
        JailError::Writable(path) => format!(
            "This bubblewrap binds files by path, so only you may write their directories: \
             run chmod go-w {}",
            path.display()
        ),
        _ => "Run the sandbox setup".to_owned(),
    };
    SandboxError::Unavailable {
        what: error.to_string(),
        remedy,
    }
}

/// Creates a blank ext4 disk of `mib` MiB unless the path already holds one.
fn create_session_disk(path: &Path, mib: u32) -> Result<(), SandboxError> {
    if path.exists() {
        return Ok(());
    }
    let formatter = MKE2FS_LOCATIONS
        .iter()
        .map(Path::new)
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| SandboxError::Unavailable {
            what: "mke2fs is not installed".to_owned(),
            remedy: "Install e2fsprogs".to_owned(),
        })?;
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
    let status = Command::new(formatter)
        .args(["-q", "-F", "-t", "ext4"])
        .arg(&staged)
        .env_clear()
        .stdin(Stdio::null())
        .status()
        .map_err(failed)?;
    if !status.success() {
        return Err(failed(io::Error::other(format!("mke2fs ended: {status}"))));
    }
    fs::rename(&staged, path).map_err(failed)
}

fn create_private_directory(path: &Path) -> Result<(), SandboxError> {
    match DirBuilder::new().mode(DIRECTORY_MODE).create(path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(io_error(path, error)),
        _ => Ok(()),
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
