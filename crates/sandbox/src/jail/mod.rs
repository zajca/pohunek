//! The bubblewrap jail of every host process of a sandbox.
//!
//! A jailed process has its own user, mount, PID, IPC and UTS namespaces, sees
//! only the files it is given, gets none of the caller's environment and ends
//! with the thread that started it. Without [`Network::Host`] it has its own
//! network namespace too, which also hides the host's abstract Unix sockets.
//! It inherits no descriptor of the caller: before a jail starts, every one
//! above the standard streams is marked close-on-exec.
//!
//! A file the caller opened and checked reaches the jail in one of two ways
//! ([`BindMethod`]). Newer bubblewrap binds the descriptor. Older bubblewrap
//! binds the path, which must lie where only the owner can write, and holds the
//! jail until the file seen inside is the opened one.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use nix::fcntl::OFlag;
use nix::unistd::Uid;

mod start;

use start::{inner, Held};
pub use start::{JailCommand, RunningJail};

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

/// Options every jail relies on; a bubblewrap without one cannot jail.
const REQUIRED_OPTIONS: [&str; 6] = [
    "--sync-fd",
    "--disable-userns",
    "--die-with-parent",
    "--new-session",
    "--info-fd",
    "--block-fd",
];

/// The option whose presence selects [`BindMethod::OpenedFile`].
const BIND_OPENED_OPTION: &str = "--ro-bind-fd";

/// Permission bits that let another user change a file or directory.
const OTHERS_WRITE: u32 = 0o022;
/// Permission bit that keeps others from replacing entries they do not own.
const STICKY: u32 = 0o1000;

/// How a jail is given a file the caller opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindMethod {
    /// Bubblewrap binds the descriptor itself.
    OpenedFile,
    /// Bubblewrap binds the path, and the jail is held until the file it shows
    /// is the opened one.
    CheckedPath,
}

/// The bubblewrap program of this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bubblewrap {
    path: PathBuf,
    binding: BindMethod,
}

impl Bubblewrap {
    /// Finds bubblewrap in the system locations.
    ///
    /// # Errors
    ///
    /// Returns [`JailError::Missing`] when no location holds it, and the errors
    /// of [`Bubblewrap::at`].
    pub fn discover() -> Result<Self, JailError> {
        let path = BWRAP_LOCATIONS
            .iter()
            .map(Path::new)
            .find(|path| path.is_file())
            .ok_or(JailError::Missing)?;
        Self::at(path)
    }

    /// Asks the bubblewrap at `path` which options it has.
    ///
    /// # Errors
    ///
    /// Returns [`JailError::Spawn`] when it cannot start and
    /// [`JailError::Unsupported`] when an option every jail needs is absent.
    pub fn at(path: impl Into<PathBuf>) -> Result<Self, JailError> {
        let path = path.into();
        check_path(&path)?;
        let output = Command::new(&path)
            .arg("--help")
            .env_clear()
            .output()
            .map_err(JailError::Spawn)?;
        let help = String::from_utf8_lossy(&output.stdout);
        let has = |option: &str| help.split_whitespace().any(|word| word == option);
        if let Some(option) = REQUIRED_OPTIONS.into_iter().find(|option| !has(option)) {
            return Err(JailError::Unsupported(option));
        }
        let binding = if has(BIND_OPENED_OPTION) {
            BindMethod::OpenedFile
        } else {
            BindMethod::CheckedPath
        };
        Ok(Self { path, binding })
    }

    /// How this bubblewrap is given opened files.
    #[must_use]
    pub fn binding(&self) -> BindMethod {
        self.binding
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
            .and_then(RunningJail::wait_with_output)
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

/// A file or directory held open, with the path it was opened from.
#[derive(Debug)]
pub struct OpenedFile {
    file: File,
    path: PathBuf,
}

impl OpenedFile {
    /// Opens the file or directory at the absolute `path`, which must not be a
    /// symbolic link.
    ///
    /// # Errors
    ///
    /// Returns the error of the open.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let file = File::options()
            .read(true)
            .custom_flags(OFlag::O_NOFOLLOW.bits())
            .open(&path)?;
        Ok(Self { file, path })
    }

    /// The open file.
    #[must_use]
    pub fn file(&self) -> &File {
        &self.file
    }

    /// The path it was opened from.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn raw(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

/// What a mount shows.
#[derive(Debug, Clone)]
pub enum Source {
    /// The file or directory at an absolute host path when the jail starts.
    Path(PathBuf),
    /// A file or directory the caller opened and checked; the jail shows that
    /// one or does not run.
    Opened(Arc<OpenedFile>),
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
    /// A file that stays open in bubblewrap, not in the program, while the
    /// jail runs; it keeps the locks of that file.
    pub keep_open: Option<Arc<File>>,
    /// Its whole environment. The values stand in bubblewrap's argument list,
    /// which every process of the user can read, so never a credential.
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
    /// or walks upwards, [`JailError::Repeated`] for two mounts at one place,
    /// [`JailError::OpenedDevice`] for an opened file given as a device and
    /// [`JailError::Writable`] for an opened file that someone else could
    /// replace where bubblewrap binds paths, and [`JailError::Foreign`] for one
    /// below another user's directory there.
    pub fn command(&self, bwrap: &Bubblewrap) -> Result<JailCommand, JailError> {
        let mut command = Command::new(bwrap.path());
        let mut passed = Vec::new();
        let mut expected = Vec::new();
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
                Source::Opened(opened) => {
                    let (by_descriptor, by_path) = match mount.access {
                        Access::ReadOnly => ("--ro-bind-fd", "--ro-bind"),
                        Access::ReadWrite => ("--bind-fd", "--bind"),
                        Access::Device => {
                            return Err(JailError::OpenedDevice(mount.inside.clone()))
                        }
                    };
                    match bwrap.binding {
                        BindMethod::OpenedFile => {
                            command.arg(by_descriptor).arg(opened.raw().to_string());
                            passed.push(Arc::clone(opened));
                        }
                        BindMethod::CheckedPath => {
                            check_only_owner_writes(opened.path())?;
                            command.arg(by_path).arg(opened.path());
                            expected.push((mount.inside.clone(), Arc::clone(opened)));
                        }
                    }
                }
            }
            command.arg(&mount.inside);
        }
        check_path(&self.program)?;
        if let Some(file) = &self.keep_open {
            command.args(["--sync-fd", &file.as_raw_fd().to_string()]);
        }
        // Always pass --info-fd and --block-fd so spawn() can pin bubblewrap's
        // inner PID 1 monitor before it leaves this process group or skips
        // PR_SET_PDEATHSIG on an early kill.
        let info = io::pipe().map_err(JailError::Spawn)?;
        let release = io::pipe().map_err(JailError::Spawn)?;
        command
            .args(["--info-fd", &info.1.as_raw_fd().to_string()])
            .args(["--block-fd", &release.0.as_raw_fd().to_string()]);
        let held = Held {
            info,
            release,
            expected,
        };
        command
            .args(["--remount-ro", "/", "--chdir", "/", "--"])
            .arg(&self.program)
            .args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        Ok(JailCommand {
            command,
            passed,
            kept: self.keep_open.clone(),
            held,
        })
    }
}

/// Requires that only the owner or root can change what `path` names.
///
/// Every component the caller owns must be no symbolic link and writable by no
/// one else; a component of root must not be writable by others either, unless
/// it is sticky.
fn check_only_owner_writes(path: &Path) -> Result<(), JailError> {
    check_path(path)?;
    let owner = Uid::effective().as_raw();
    let refused = |component: &Path| JailError::Writable(component.to_path_buf());
    for component in path.ancestors() {
        let metadata =
            std::fs::symlink_metadata(component).map_err(|_missing| refused(component))?;
        let link = metadata.file_type().is_symlink();
        let open_to_others = !link && metadata.mode() & OTHERS_WRITE != 0;
        let safe = if metadata.uid() == owner {
            !link && !open_to_others
        } else if metadata.uid() == 0 {
            !open_to_others || (metadata.is_dir() && metadata.mode() & STICKY != 0)
        } else {
            // As a user namespace shows the directories of the real root.
            return Err(JailError::Foreign(component.to_path_buf()));
        };
        if !safe {
            return Err(refused(component));
        }
    }
    Ok(())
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

type SpawnRequest = (JailCommand, Sender<io::Result<RunningJail>>);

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
                let mut tracked: Vec<Arc<OwnedFd>> = Vec::new();
                for (command, answer) in incoming {
                    tracked.retain(|pidfd| inner::is_live(pidfd));
                    let spawned = command.spawn();
                    if let Ok(jail) = &spawned {
                        if let Some(pidfd) = jail.inner_pidfd() {
                            tracked.push(pidfd);
                        }
                    }
                    // A caller that stopped waiting drops the child handle,
                    // and the jail still ends with this thread.
                    let _ = answer.send(spawned);
                }
                // Signal every pinned inner monitor before this thread exits
                // (which triggers PDEATHSIG on outer bubblewrap), so dropping
                // the keeper cannot race bubblewrap's pre-PDEATHSIG window.
                for pidfd in tracked {
                    let _ = inner::kill(Some(&pidfd));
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
    pub fn spawn(&self, command: JailCommand) -> io::Result<RunningJail> {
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
    /// Bubblewrap lacks an option every jail needs.
    #[error("bubblewrap has no {0} option")]
    Unsupported(&'static str),
    /// An opened file was given as a device node.
    #[error("jail path {} cannot show an opened file as a device", .0.display())]
    OpenedDevice(PathBuf),
    /// Someone else could replace a file bubblewrap binds by its path.
    #[error("{} is a link or writable by another user", .0.display())]
    Writable(PathBuf),
    /// Another user than the owner or root owns part of a path bubblewrap binds.
    #[error("{} belongs to another user", .0.display())]
    Foreign(PathBuf),
    /// Two mounts name one place.
    #[error("jail path {} is mounted twice", .0.display())]
    Repeated(PathBuf),
}
