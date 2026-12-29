//! Starting a jail: which descriptors it inherits, and, where bubblewrap
//! cannot bind an opened file, the check that it sees the files that were
//! opened.

use std::fs::{File, Metadata};
use std::io::{self, PipeReader, PipeWriter, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{
    Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio,
};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use nix::unistd::Pid;

use super::OpenedFile;

/// The descriptors of this process, one entry per open one.
const DESCRIPTOR_DIRECTORY: &str = "/proc/self/fd";
/// First descriptor above the standard streams.
const FIRST_OTHER_DESCRIPTOR: RawFd = 3;
/// How long bubblewrap may take to set up the mounts of a held jail. Setting
/// them up takes milliseconds; this only ends a launch on a stuck host.
const HELD_DEADLINE: Duration = Duration::from_secs(10);
/// Pause between two looks at a held jail.
const HELD_POLL: Duration = Duration::from_millis(1);
/// Longest description bubblewrap writes about the process it holds.
const INFO_BYTES: usize = 4096;

/// Held while descriptor flags are prepared for one spawn.
static SPAWNING: Mutex<()> = Mutex::new(());

/// A running bubblewrap jail and the descriptor that pins its inner PID 1.
///
/// Bubblewrap forks an inner PID 1 monitor before arming `PR_SET_PDEATHSIG`
/// and after calling `setsid()`. Killing only the outer process during that
/// startup window orphans the inner monitor (which can block forever on
/// bubblewrap's internal `eventfd`). [`Self::kill`] signals the pinned inner
/// monitor first so the kernel tears down the entire PID namespace, then kills
/// the outer process.
#[derive(Debug)]
pub struct RunningJail {
    child: Child,
    inner: Option<OwnedFd>,
}

impl RunningJail {
    /// Returns the host process identifier of the outer bubblewrap process.
    #[must_use]
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Forces the jail to exit, tearing down its inner PID namespace first.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if signaling the inner monitor (other than
    /// `ESRCH`) or the outer bubblewrap process fails.
    pub fn kill(&mut self) -> io::Result<()> {
        // Signal the pinned inner PID 1 first so the kernel zaps the jail's
        // whole PID namespace even if outer bwrap is still in startup before
        // inner bwrap armed PR_SET_PDEATHSIG.
        let inner_killed = inner::kill(self.inner.as_ref());
        let outer_killed = self.child.kill();
        inner_killed.and(outer_killed)
    }

    /// Attempts to collect the exit status of the outer bubblewrap process
    /// without blocking.
    ///
    /// # Errors
    ///
    /// Returns the I/O error from [`Child::try_wait`].
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Waits for the outer bubblewrap process to exit and returns its status.
    ///
    /// # Errors
    ///
    /// Returns the I/O error from [`Child::wait`].
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }

    /// Waits for the outer bubblewrap process to exit and returns its output.
    ///
    /// # Errors
    ///
    /// Returns the I/O error from [`Child::wait_with_output`].
    pub fn wait_with_output(self) -> io::Result<Output> {
        self.child.wait_with_output()
    }

    /// Takes the handle for the jail's standard input, if piped.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Takes the handle for the jail's standard output, if piped.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Takes the handle for the jail's standard error, if piped.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }
}

/// A jail ready to start. A [`super::JailKeeper`] starts it.
#[derive(Debug)]
pub struct JailCommand {
    pub(super) command: Command,
    /// Files bubblewrap inherits to bind them; it closes them before the
    /// jailed program runs.
    pub(super) passed: Vec<Arc<OpenedFile>>,
    /// The file bubblewrap keeps open for as long as the jail runs.
    pub(super) kept: Option<Arc<File>>,
    /// Pipes that pause bubblewrap until its inner monitor is pinned and any
    /// checked path mounts are verified.
    pub(super) held: Held,
}

/// The pipes of a held jail and what it must show before it is released.
#[derive(Debug)]
pub(super) struct Held {
    /// Bubblewrap names the process it holds here.
    pub(super) info: (PipeReader, PipeWriter),
    /// Bubblewrap waits for a byte here before it runs the program.
    pub(super) release: (PipeReader, PipeWriter),
    /// Each opened file and where the jail shows it.
    pub(super) expected: Vec<(PathBuf, Arc<OpenedFile>)>,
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
    /// but the standard streams and those bubblewrap consumes.
    ///
    /// A held jail runs its program only after every opened file was found at
    /// its place in the jail; otherwise it is killed and this fails.
    pub(super) fn spawn(mut self) -> io::Result<RunningJail> {
        let alone = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);
        close_others_on_exec()?;
        let mut inherited: Vec<RawFd> = self.passed.iter().map(|file| file.raw()).collect();
        inherited.extend([
            self.held.info.1.as_raw_fd(),
            self.held.release.0.as_raw_fd(),
        ]);
        if let Some(file) = &self.kept {
            inherited.push(file.as_raw_fd());
        }
        for descriptor in &inherited {
            set_flags(*descriptor, FdFlag::empty())?;
        }
        let child = self.command.spawn();
        for file in &self.passed {
            set_flags(file.raw(), FdFlag::FD_CLOEXEC)?;
        }
        if let Some(file) = &self.kept {
            set_flags(file.as_raw_fd(), FdFlag::FD_CLOEXEC)?;
        }
        // Bubblewrap's ends are closed here, so its exit ends the read below.
        let Held {
            info: (info, info_writer),
            release: (release_reader, release),
            expected,
        } = self.held;
        drop((info_writer, release_reader));
        drop(alone);
        verify_and_release(child?, info, release, &expected)
    }
}

fn verify_and_release(
    mut child: Child,
    info: PipeReader,
    mut release: PipeWriter,
    expected: &[(PathBuf, Arc<OpenedFile>)],
) -> io::Result<RunningJail> {
    let held = held_process(info);
    if expected.is_empty() {
        // A bubblewrap that failed before cloning (or a stand-in in tests)
        // exits without writing --info-fd; return the child so the caller
        // reads its exit status and stderr.
        let Ok(process) = held else {
            drop(release);
            return Ok(RunningJail { child, inner: None });
        };
        let inner = inner::pin(child.id(), process);
        if let Err(error) = release.write_all(b"g") {
            if error.kind() != io::ErrorKind::BrokenPipe {
                let _ = inner::kill(inner.as_ref());
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
        drop(release);
        return Ok(RunningJail { child, inner });
    }
    let inner = held
        .as_ref()
        .ok()
        .and_then(|process| inner::pin(child.id(), *process));
    let verified = held
        .as_ref()
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))
        .and_then(|process| {
            wait_until_held(&mut child, *process)?;
            expected
                .iter()
                .try_for_each(|(inside, file)| same_file(*process, inside, file))
        })
        .and_then(|()| release.write_all(b"g"));
    match verified {
        Ok(()) => {
            drop(release);
            Ok(RunningJail { child, inner })
        }
        Err(error) => {
            // Closing the release pipe lets bubblewrap go on, so both of its
            // processes are killed while it is still open. A process with a
            // pending SIGKILL runs no further instruction of its program.
            let _ = inner::kill(inner.as_ref());
            let _ = child.kill();
            let _ = child.wait();
            drop(release);
            Err(error)
        }
    }
}

/// Pinning and killing bubblewrap's inner PID 1 monitor via a Linux pidfd.
#[cfg(target_os = "linux")]
mod inner {
    use std::io;
    use std::os::fd::OwnedFd;

    use nix::unistd::Pid;
    use rustix::io::Errno;
    use rustix::process::{pidfd_open, pidfd_send_signal, Pid as RustixPid, PidfdFlags, Signal};

    /// Pins `inner_pid` with a pidfd after confirming `outer_pid` is its parent
    /// so a later signal cannot target a reused PID.
    pub(super) fn pin(outer_pid: u32, inner_pid: Pid) -> Option<OwnedFd> {
        let pid = RustixPid::from_raw(inner_pid.as_raw())?;
        let pidfd = pidfd_open(pid, PidfdFlags::empty()).ok()?;
        (parent_of(inner_pid) == Some(outer_pid)).then_some(pidfd)
    }

    fn parent_of(process: Pid) -> Option<u32> {
        let status = std::fs::read_to_string(format!("/proc/{process}/status")).ok()?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:"))?
            .trim()
            .parse()
            .ok()
    }

    /// Sends `SIGKILL` to the pinned inner monitor, ignoring `ESRCH`.
    pub(super) fn kill(pidfd: Option<&OwnedFd>) -> io::Result<()> {
        pidfd.map_or(Ok(()), |pidfd| {
            match pidfd_send_signal(pidfd, Signal::KILL) {
                Ok(()) | Err(Errno::SRCH) => Ok(()),
                Err(error) => Err(io::Error::from(error)),
            }
        })
    }
}

#[cfg(not(target_os = "linux"))]
mod inner {
    use std::io;
    use std::os::fd::OwnedFd;

    use nix::unistd::Pid;

    pub(super) fn pin(_outer_pid: u32, _inner_pid: Pid) -> Option<OwnedFd> {
        None
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature of the Linux variant"
    )]
    pub(super) fn kill(_pidfd: Option<&OwnedFd>) -> io::Result<()> {
        Ok(())
    }
}

/// Reads which process bubblewrap holds.
fn held_process(mut info: PipeReader) -> io::Result<Pid> {
    let mut text = Vec::new();
    let mut part = [0_u8; 256];
    while !text.contains(&b'}') && text.len() < INFO_BYTES {
        let read = info.read(&mut part)?;
        if read == 0 {
            return Err(io::Error::other(
                "bubblewrap ended before it named the process it holds",
            ));
        }
        text.extend_from_slice(&part[..read]);
    }
    let text = String::from_utf8_lossy(&text);
    text.split_once("\"child-pid\":")
        .map(|(_, rest)| {
            rest.trim_start()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|digits| digits.parse().ok())
        .map(Pid::from_raw)
        .ok_or_else(|| io::Error::other("bubblewrap did not name the process it holds"))
}

/// Waits until the held process has set up its mounts.
///
/// Bubblewrap names the process before it mounts anything, and drops every
/// capability after the last mount and right before it waits.
fn wait_until_held(child: &mut Child, process: Pid) -> io::Result<()> {
    let status = format!("/proc/{process}/status");
    let deadline = Instant::now() + HELD_DEADLINE;
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "bubblewrap ended while it set up the jail: {status}"
            )));
        }
        let capabilities = std::fs::read_to_string(&status)?;
        let dropped = capabilities
            .lines()
            .find_map(|line| line.strip_prefix("CapEff:"))
            .is_some_and(|value| value.trim().bytes().all(|digit| digit == b'0'));
        if dropped {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "bubblewrap did not finish setting up the jail",
            ));
        }
        thread::sleep(HELD_POLL);
    }
}

/// Requires that the jail shows `file` at `inside`.
fn same_file(process: Pid, inside: &Path, file: &OpenedFile) -> io::Result<()> {
    let relative = inside.strip_prefix("/").unwrap_or(inside);
    let seen: Metadata =
        std::fs::metadata(Path::new(&format!("/proc/{process}/root")).join(relative))?;
    let opened = file.file().metadata()?;
    if (seen.dev(), seen.ino()) == (opened.dev(), opened.ino()) {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "the jail shows another file at {} than the one opened from {}",
            inside.display(),
            file.path().display()
        )))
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
