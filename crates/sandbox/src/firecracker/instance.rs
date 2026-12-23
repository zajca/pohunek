//! Whether an instance runs, and how it is ended.
//!
//! A supervisor holds an exclusive lock on its instance and gives the same open
//! file to every jail it starts. A free lock shows that their first processes
//! are gone, and the record of the monitor's processes that the machine is. The
//! lock file names the supervisor by its number and start time.

use std::fs::File;
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustix::fs::{flock, FlockOperation};
use rustix::process::getpid;

use super::processes::{self, Identity};
use super::FILE_MODE;

/// The lock file, in the instance directory.
const LOCK: &str = "lock";
/// How long the processes of a killed supervisor, or of an earlier launch, have
/// to be gone.
const KILL_PATIENCE: Duration = Duration::from_secs(10);
/// Why an instance may still run although nothing holds its lock.
const MONITOR_RUNS: &str = "a process of the instance's machine has not ended";

/// What ending an instance established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum End {
    /// No process holds its lock, and its recorded machine has ended.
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
    // Two machines must never write one session disk.
    if !processes::wait(directory, KILL_PATIENCE)? {
        return Err(io::Error::new(io::ErrorKind::AddrInUse, MONITOR_RUNS));
    }
    let supervisor = u32::try_from(getpid().as_raw_nonzero().get())
        .ok()
        .and_then(Identity::of)
        .ok_or_else(|| io::Error::other("this process has no status in /proc"))?;
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    write!(file, "{} {}", supervisor.pid, supervisor.start)?;
    Ok(Arc::new(file))
}

/// Takes an ended instance, so that none starts while the caller holds the
/// returned file. `None` when it runs.
///
/// # Errors
///
/// Returns the error of the lock file.
pub(super) fn hold(directory: &Path) -> io::Result<Option<File>> {
    let file = open(directory)?;
    Ok(free(&file)?.then_some(file))
}

/// Whether a process of the instance in `directory` runs. Looks only: nothing
/// is locked, created or signalled, so a start under way is not disturbed.
///
/// # Errors
///
/// Returns the error of a record or a process status that cannot be read.
pub(super) fn runs(directory: &Path) -> io::Result<bool> {
    let text = match std::fs::read_to_string(directory.join(LOCK)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let mut words = text.split_whitespace();
    let pid = words.next().and_then(|word| word.parse().ok());
    let start = words.next().and_then(|word| word.parse().ok());
    if let (Some(pid), Some(start)) = (pid, start) {
        if (Identity { pid, start }).runs()? {
            return Ok(true);
        }
    }
    Ok(!processes::wait(directory, Duration::ZERO)?)
}

/// Ends the instance in `directory`: asks its supervisor to stop when a `grace`
/// is given, and kills it otherwise or after the grace.
///
/// # Errors
///
/// Returns the error of the lock file or of signalling.
pub(super) fn end(directory: &Path, grace: Option<Duration>) -> io::Result<End> {
    let ended = end_supervisor(directory, grace)?;
    if ended == End::Gone && !processes::wait(directory, KILL_PATIENCE)? {
        return Ok(End::Uncertain(MONITOR_RUNS.to_owned()));
    }
    Ok(ended)
}

/// Ends the supervisor and the jails that hold the lock.
fn end_supervisor(directory: &Path, grace: Option<Duration>) -> io::Result<End> {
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

    use super::{free, End, Identity, KILL_PATIENCE};

    /// Pause between two looks at the lock.
    const POLL: Duration = Duration::from_millis(5);

    pub(super) fn end(file: &mut File, grace: Option<Duration>) -> io::Result<End> {
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let mut words = text.split_whitespace();
        let number = words.next().and_then(|word| word.parse::<i32>().ok());
        let started = words.next().and_then(|word| word.parse::<u64>().ok());
        let (Some(supervisor), Some(started)) = (number.and_then(Pid::from_raw), started) else {
            return Ok(End::Uncertain("the lock names no supervisor".to_owned()));
        };
        // A handle names one process for good, unlike its number.
        let handle = match pidfd_open(supervisor, PidfdFlags::empty()) {
            Ok(handle) => handle,
            Err(rustix::io::Errno::SRCH) => return wait(file, KILL_PATIENCE),
            Err(error) => return Err(error.into()),
        };
        // The jails hold the lock too, so it may be held although the
        // supervisor is gone and its number is another process's. Only the
        // process that started at the recorded time is signalled.
        let named = u32::try_from(supervisor.as_raw_nonzero().get())
            .ok()
            .and_then(Identity::of);
        if named.map(|named| named.start) != Some(started) {
            return wait(file, KILL_PATIENCE);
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
