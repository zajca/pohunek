//! The bubblewrap jail of every host process of a sandbox.
//!
//! A jailed process has its own user, mount, PID, IPC and UTS namespaces, sees
//! only the files it is given, gets none of the caller's environment and ends
//! with the thread that started it. Without [`Network::Host`] it has its own
//! network namespace too, which also hides the host's abstract Unix sockets.
//! It inherits no descriptor of the caller: before a jail starts, every one
//! above the standard streams is marked close-on-exec.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, RawFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, FdFlag};

/// Where distributions install bubblewrap. A fixed list, because the `PATH` of
/// a session must not choose the program that jails it.
const BWRAP_LOCATIONS: [&str; 3] = [
    "/usr/bin/bwrap",
    "/bin/bwrap",
    "/run/current-system/sw/bin/bwrap",
];

/// Namespaces and rights every jail has.
const BASE_ARGUMENTS: [&str; 12] = [
    "--unshare-user",
    "--unshare-pid",
    "--unshare-ipc",
    "--unshare-uts",
    // Absent on hosts without cgroup namespaces; nothing here rests on it.
    "--unshare-cgroup-try",
    // The jailed process cannot make a namespace of its own.
    "--disable-userns",
    "--die-with-parent",
    // No controlling terminal to inject input into.
    "--new-session",
    "--cap-drop",
    "ALL",
    "--clearenv",
    "--unshare-net",
];

/// Argument of [`BASE_ARGUMENTS`] that a jail with the host's network leaves out.
const UNSHARE_NETWORK: &str = "--unshare-net";

/// First release that binds an opened file (`--bind-fd`, `--ro-bind-fd`).
const FIRST_WITH_OPENED_SOURCES: Version = (0, 10, 0);

/// The descriptors of this process, one entry per open one.
const DESCRIPTOR_DIRECTORY: &str = "/proc/self/fd";

/// First descriptor above the standard streams.
const FIRST_OTHER_DESCRIPTOR: RawFd = 3;

/// Held while descriptor flags are prepared for one spawn.
static SPAWNING: Mutex<()> = Mutex::new(());

/// A release of bubblewrap: major, minor and patch.
type Version = (u32, u32, u32);

/// The bubblewrap program of this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bubblewrap {
    path: PathBuf,
    version: Version,
}

impl Bubblewrap {
    /// Finds bubblewrap in the system locations and asks for its version.
    ///
    /// # Errors
    ///
    /// Returns [`JailError::Missing`] when no location holds it,
    /// [`JailError::Spawn`] when it cannot start and [`JailError::Refused`]
    /// when it does not name a version.
    pub fn discover() -> Result<Self, JailError> {
        let path = BWRAP_LOCATIONS
            .iter()
            .map(Path::new)
            .find(|path| path.is_file())
            .ok_or(JailError::Missing)?;
        let output = Command::new(path)
            .arg("--version")
            .env_clear()
            .output()
            .map_err(JailError::Spawn)?;
        let text = String::from_utf8_lossy(&output.stdout);
        let version = parse_version(&text)
            .ok_or_else(|| JailError::Refused(format!("unknown version: {}", text.trim())))?;
        Ok(Self {
            path: path.to_path_buf(),
            version,
        })
    }

    /// Whether this release binds an opened file, so that what was checked is
    /// what the jail sees.
    #[must_use]
    pub fn binds_opened_files(&self) -> bool {
        self.version >= FIRST_WITH_OPENED_SOURCES
    }

    /// The program's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Runs `jail` to its end and requires success.
    ///
    /// A host can have the program and still forbid unprivileged user
    /// namespaces, which only a run shows.
    ///
    /// # Errors
    ///
    /// Returns [`JailError::Refused`] with what bubblewrap wrote when the run
    /// fails, and [`JailError::Spawn`] when it cannot start.
    pub fn check(&self, jail: &Jail) -> Result<(), JailError> {
        let mut command = jail.command(self)?;
        command.stderr(Stdio::piped());
        let Output { status, stderr, .. } = command
            .spawn()
            .and_then(Child::wait_with_output)
            .map_err(JailError::Spawn)?;
        if status.success() {
            Ok(())
        } else {
            Err(JailError::Refused(format!(
                "{status}: {}",
                String::from_utf8_lossy(&stderr).trim()
            )))
        }
    }
}

/// The network of a jail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// A namespace of its own with no route anywhere.
    Isolated,
    /// The host's. Such a process must restrict the sockets it can open.
    Host,
}

/// How a jail may use a host file or directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Read.
    ReadOnly,
    /// Read and write.
    ReadWrite,
    /// Use as a device node.
    Device,
}

/// What a mount shows.
#[derive(Debug, Clone)]
pub enum Source {
    /// The file or directory at an absolute host path when the jail starts.
    Path(PathBuf),
    /// A file or directory the caller opened and checked; a later change of
    /// its path does not change what the jail sees. Needs bubblewrap 0.10.
    Opened(Arc<File>),
}

/// One host file or directory visible in a jail.
#[derive(Debug, Clone)]
pub struct Mount {
    /// What is shown.
    pub source: Source,
    /// Absolute path inside the jail.
    pub inside: PathBuf,
    /// How it may be used.
    pub access: Access,
}

/// One jailed process: what it runs and everything it can see.
#[derive(Debug, Clone)]
pub struct Jail {
    /// Its network.
    pub network: Network,
    /// Its whole file system; the rest of the root is empty and read-only.
    pub mounts: Vec<Mount>,
    /// Program to run, as a path inside the jail.
    pub program: PathBuf,
    /// The program's arguments.
    pub args: Vec<OsString>,
    /// Its whole environment.
    pub env: Vec<(OsString, OsString)>,
}

impl Jail {
    /// Builds the command that starts this jail, with null standard streams
    /// and a process group of its own, so a signal to the caller's group does
    /// not reach the jailed process.
    ///
    /// # Errors
    ///
    /// Returns [`JailError::Path`] for a mount or program path that is relative
    /// or walks upwards, [`JailError::Repeated`] for two mounts at one place
    /// and [`JailError::OpenedSource`] for an opened file that this bubblewrap
    /// cannot bind, or one given as a device.
    pub fn command(&self, bwrap: &Bubblewrap) -> Result<JailCommand, JailError> {
        let mut command = Command::new(bwrap.path());
        let mut passed = Vec::new();
        command.env_clear();
        for argument in BASE_ARGUMENTS {
            if argument != UNSHARE_NETWORK || self.network == Network::Isolated {
                command.arg(argument);
            }
        }
        for (name, value) in &self.env {
            command.args([OsStr::new("--setenv"), name, value]);
        }
        for (index, mount) in self.mounts.iter().enumerate() {
            check_path(&mount.inside)?;
            if self.mounts[..index]
                .iter()
                .any(|earlier| earlier.inside == mount.inside)
            {
                return Err(JailError::Repeated(mount.inside.clone()));
            }
            match &mount.source {
                Source::Path(host) => {
                    check_path(host)?;
                    let flag = match mount.access {
                        Access::ReadOnly => "--ro-bind",
                        Access::ReadWrite => "--bind",
                        Access::Device => "--dev-bind",
                    };
                    command.arg(flag).arg(host);
                }
                Source::Opened(file) => {
                    let flag = match mount.access {
                        Access::ReadOnly => "--ro-bind-fd",
                        Access::ReadWrite => "--bind-fd",
                        Access::Device => {
                            return Err(JailError::OpenedSource(mount.inside.clone()))
                        }
                    };
                    if !bwrap.binds_opened_files() {
                        return Err(JailError::OpenedSource(mount.inside.clone()));
                    }
                    command.arg(flag).arg(file.as_raw_fd().to_string());
                    passed.push(Arc::clone(file));
                }
            }
            command.arg(&mount.inside);
        }
        check_path(&self.program)?;
        command
            .args(["--remount-ro", "/", "--chdir", "/", "--"])
            .arg(&self.program)
            .args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        Ok(JailCommand { command, passed })
    }
}

/// A jail ready to start. A [`JailKeeper`] starts it.
#[derive(Debug)]
pub struct JailCommand {
    command: Command,
    /// Files bubblewrap inherits to bind them; it closes them before the
    /// jailed program runs.
    passed: Vec<Arc<File>>,
}

impl JailCommand {
    /// Sets the standard input of the jailed process.
    pub fn stdin(&mut self, stream: Stdio) -> &mut Self {
        self.command.stdin(stream);
        self
    }

    /// Sets the standard output of the jailed process.
    pub fn stdout(&mut self, stream: Stdio) -> &mut Self {
        self.command.stdout(stream);
        self
    }

    /// Sets the standard error of the jailed process.
    pub fn stderr(&mut self, stream: Stdio) -> &mut Self {
        self.command.stderr(stream);
        self
    }

    /// Starts the jail from the calling thread, letting through no descriptor
    /// but the standard streams and the files of its opened mounts.
    fn spawn(mut self) -> io::Result<Child> {
        let _alone = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);
        close_others_on_exec()?;
        for file in &self.passed {
            set_flags(file.as_raw_fd(), FdFlag::empty())?;
        }
        let child = self.command.spawn();
        for file in &self.passed {
            set_flags(file.as_raw_fd(), FdFlag::FD_CLOEXEC)?;
        }
        child
    }
}

/// Marks every descriptor above the standard streams close-on-exec.
fn close_others_on_exec() -> io::Result<()> {
    let mut open = Vec::new();
    for entry in std::fs::read_dir(DESCRIPTOR_DIRECTORY)? {
        if let Some(descriptor) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) {
            open.push(descriptor);
        }
    }
    for descriptor in open {
        if descriptor >= FIRST_OTHER_DESCRIPTOR {
            match set_flags(descriptor, FdFlag::FD_CLOEXEC) {
                // Closed since it was listed, like the listing's own.
                Err(error) if error.raw_os_error() == Some(Errno::EBADF as i32) => {}
                other => other?,
            }
        }
    }
    Ok(())
}

fn set_flags(descriptor: RawFd, flags: FdFlag) -> io::Result<()> {
    fcntl(descriptor, FcntlArg::F_SETFD(flags))
        .map(drop)
        .map_err(io::Error::from)
}

/// Reads the release from the output of `bwrap --version`.
fn parse_version(output: &str) -> Option<Version> {
    let mut parts = output.split_whitespace().nth(1)?.split('.');
    let mut number = || parts.next()?.parse().ok();
    Some((number()?, number()?, number()?))
}

fn check_path(path: &Path) -> Result<(), JailError> {
    let direct = path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
    if direct {
        Ok(())
    } else {
        Err(JailError::Path(path.to_path_buf()))
    }
}

type SpawnRequest = (JailCommand, Sender<io::Result<Child>>);

/// Starts jails from one thread that lives as long as this value.
///
/// Linux ends a jail when the *thread* that started it exits, so a jail started
/// from a short-lived thread would end with it. Dropping the keeper ends every
/// jail it started; so does the end of the process.
#[derive(Debug)]
pub struct JailKeeper {
    requests: Option<Sender<SpawnRequest>>,
    thread: Option<JoinHandle<()>>,
}

impl JailKeeper {
    /// Starts the keeper thread.
    ///
    /// # Errors
    ///
    /// Returns the error of the thread creation.
    pub fn new() -> io::Result<Self> {
        let (requests, incoming) = mpsc::channel::<SpawnRequest>();
        let thread = thread::Builder::new()
            .name("jail-keeper".to_owned())
            .spawn(move || {
                for (command, answer) in incoming {
                    // A caller that stopped waiting drops the child handle,
                    // and the jail still ends with this thread.
                    let _ = answer.send(command.spawn());
                }
            })?;
        Ok(Self {
            requests: Some(requests),
            thread: Some(thread),
        })
    }

    /// Starts `command` on the keeper thread.
    ///
    /// # Errors
    ///
    /// Returns the spawn error, or an error when the keeper thread is gone.
    pub fn spawn(&self, command: JailCommand) -> io::Result<Child> {
        let gone = || io::Error::other("the jail keeper thread is gone");
        let (answer, child) = mpsc::channel();
        self.requests
            .as_ref()
            .ok_or_else(gone)?
            .send((command, answer))
            .map_err(|_unsent| gone())?;
        child.recv().map_err(|_closed| gone())?
    }
}

impl Drop for JailKeeper {
    fn drop(&mut self) {
        drop(self.requests.take());
        if let Some(thread) = self.thread.take() {
            // A panicked keeper has already exited, which ends its jails.
            let _ = thread.join();
        }
    }
}

/// Why a jail could not be built or started.
#[derive(Debug, thiserror::Error)]
pub enum JailError {
    /// Bubblewrap is not installed.
    #[error("bubblewrap is not installed")]
    Missing,
    /// Bubblewrap ran and could not make the jail.
    #[error("bubblewrap could not make a jail: {0}")]
    Refused(String),
    /// Bubblewrap could not be started.
    #[error("bubblewrap could not be started: {0}")]
    Spawn(#[source] io::Error),
    /// A path is relative or walks upwards.
    #[error("jail path {} is not a direct absolute path", .0.display())]
    Path(PathBuf),
    /// An opened file that cannot be bound.
    #[error("jail path {} needs an opened file, which takes bubblewrap 0.10 or newer and no device", .0.display())]
    OpenedSource(PathBuf),
    /// Two mounts name one place.
    #[error("jail path {} is mounted twice", .0.display())]
    Repeated(PathBuf),
}
