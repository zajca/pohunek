//! Starting a jail: which descriptors it inherits, and, where bubblewrap
//! cannot bind an opened file, the check that it sees the files that were
//! opened.

use std::fs::{File, Metadata};
use std::io::{self, PipeReader, PipeWriter, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, RawFd};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use nix::sys::signal::{kill, Signal};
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

/// A jail ready to start. A [`super::JailKeeper`] starts it.
#[derive(Debug)]
pub struct JailCommand {
    pub(super) command: Command,
    /// Files bubblewrap inherits to bind them; it closes them before the
    /// jailed program runs.
    pub(super) passed: Vec<Arc<OpenedFile>>,
    /// The file bubblewrap keeps open for as long as the jail runs.
    pub(super) kept: Option<Arc<File>>,
    /// Set when bubblewrap must wait until the mounts are verified.
    pub(super) held: Option<Held>,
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
    pub(super) fn spawn(mut self) -> io::Result<Child> {
        let alone = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);
        close_others_on_exec()?;
        let mut inherited: Vec<RawFd> = self.passed.iter().map(|file| file.raw()).collect();
        if let Some(held) = &self.held {
            inherited.extend([held.info.1.as_raw_fd(), held.release.0.as_raw_fd()]);
        }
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
        let Some(held) = self.held else {
            return child;
        };
        // Bubblewrap's ends are closed here, so its exit ends the read below.
        let Held {
            info: (info, info_writer),
            release: (release_reader, release),
            expected,
        } = held;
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
) -> io::Result<Child> {
    let held = held_process(info);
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
        Ok(()) => Ok(child),
        Err(error) => {
            // Closing the release pipe lets bubblewrap go on, so both of its
            // processes are killed while it is still open. A process with a
            // pending SIGKILL runs no further instruction of its program.
            if let Ok(process) = held {
                // Gone already is what this asks for.
                let _ = kill(process, Signal::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            drop(release);
            Err(error)
        }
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
