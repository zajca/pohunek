//! Whether an instance runs, and how it is ended.
//!
//! A supervisor holds an exclusive lock on its instance and gives the same open
//! file to every jail it starts, so the lock is free only when all of them are
//! gone. The lock file names the supervisor.

use std::fs::File;
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustix::fs::{flock, FlockOperation};
use rustix::process::getpid;

use super::FILE_MODE;

/// The lock file, in the instance directory.
const LOCK: &str = "lock";

/// What ending an instance established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum End {
    /// No process of it is left.
    Gone,
    /// Some may be left, and why.
    Uncertain(String),
}

fn open(directory: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(FILE_MODE)
        .open(directory.join(LOCK))
}

fn free(file: &File) -> io::Result<bool> {
    match flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Takes the instance for the calling supervisor. The lock lasts as long as any
/// descriptor of the returned file does.
///
/// # Errors
///
/// Returns `AddrInUse` when the instance already runs.
pub(super) fn claim(directory: &Path) -> io::Result<Arc<File>> {
    let mut file = open(directory)?;
    if !free(&file)? {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "the instance already runs",
        ));
    }
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    write!(file, "{}", getpid().as_raw_nonzero())?;
    Ok(Arc::new(file))
}

/// Ends the instance in `directory`: asks its supervisor to stop when a `grace`
/// is given, and kills it otherwise or after the grace.
///
/// # Errors
///
/// Returns the error of the lock file or of signalling.
pub(super) fn end(directory: &Path, grace: Option<Duration>) -> io::Result<End> {
    let mut file = match open(directory) {
        Ok(file) => file,
        // An instance that never existed has nothing left.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(End::Gone),
        Err(error) => return Err(error),
    };
    if free(&file)? {
        return Ok(End::Gone);
    }
    holder::end(&mut file, grace)
}

/// Signalling the supervisor that holds the lock, which takes a process handle.
#[cfg(target_os = "linux")]
mod holder {
    use std::fs::File;
    use std::io::{self, Read as _};
    use std::thread;
    use std::time::{Duration, Instant};

    use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};

    use super::{free, End};

    /// Pause between two looks at the lock.
    const POLL: Duration = Duration::from_millis(5);
    /// How long the processes of a killed supervisor have to be gone.
    const KILL_PATIENCE: Duration = Duration::from_secs(10);

    pub(super) fn end(file: &mut File, grace: Option<Duration>) -> io::Result<End> {
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let Some(supervisor) = text.trim().parse().ok().and_then(Pid::from_raw) else {
            return Ok(End::Uncertain("the lock names no supervisor".to_owned()));
        };
        // A handle names one process for good, unlike its number.
        let handle = match pidfd_open(supervisor, PidfdFlags::empty()) {
            Ok(handle) => handle,
            Err(rustix::io::Errno::SRCH) => return wait(file, KILL_PATIENCE),
            Err(error) => return Err(error.into()),
        };
        // Still held, so the number read above named the holder when it was opened.
        if free(file)? {
            return Ok(End::Gone);
        }
        let signal = |signal| match pidfd_send_signal(&handle, signal) {
            Err(rustix::io::Errno::SRCH) | Ok(()) => Ok(()),
            Err(error) => Err(io::Error::from(error)),
        };
        if let Some(grace) = grace {
            signal(Signal::TERM)?;
            if wait(file, grace)? == End::Gone {
                return Ok(End::Gone);
            }
        }
        signal(Signal::KILL)?;
        wait(file, KILL_PATIENCE)
    }

    /// Waits until the lock is free.
    fn wait(file: &File, patience: Duration) -> io::Result<End> {
        let deadline = Instant::now() + patience;
        while !free(file)? {
            if Instant::now() >= deadline {
                return Ok(End::Uncertain(
                    "a process of the instance still holds its lock".to_owned(),
                ));
            }
            thread::sleep(POLL);
        }
        Ok(End::Gone)
    }
}

#[cfg(not(target_os = "linux"))]
mod holder {
    use std::fs::File;
    use std::io;
    use std::time::Duration;

    use super::End;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature of the Linux variant"
    )]
    pub(super) fn end(_file: &mut File, _grace: Option<Duration>) -> io::Result<End> {
        Ok(End::Uncertain(
            "ending an instance needs a Linux process handle".to_owned(),
        ))
    }
}
