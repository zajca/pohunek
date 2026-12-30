//! Worker supervisor abstraction and the dev/test subprocess supervisor.
//!
//! The daemon launches only worker processes. PTY allocation and child process
//! ownership remain inside `pohunek-sessiond` (or the worker server used by
//! daemon unit tests). Production uses the native supervisor of the target;
//! [`SubprocessWorkerLauncher`] runs the same explicit job definitions as
//! direct children for headless development and integration tests.

use std::collections::HashMap;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

pub use pohunek_platform::supervisor::{
    Error as WorkerLaunchError, Operation as WorkerLaunchFuture,
};
use pohunek_platform::supervisor::{
    JobDefinition, JobExit, ServiceId, ServiceObservation, ServiceState, Supervisor, WorkerKey,
};
use pohunek_platform::{
    filesystem::TrustedDir,
    process::{HostInspector, ProcessInspector},
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStderr, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{event, Level};

// Rust guideline compliant 2026-10-19

/// XDG bases whose application directory the subprocess supervisor prepares.
///
/// A native manager starts workers inside an existing login session; direct
/// children in an isolated test tree need the owner-private roots created.
const PREPARED_XDG_BASES: [&str; 5] = [
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
];

/// Most bytes of one worker's stderr the subprocess supervisor keeps.
///
/// A worker writes to stderr only when it cannot start: one fatal line
/// naming its error chain and the paths involved, well below 1 KiB. 8 KiB
/// keeps several such lines while bounding daemon memory per worker; later
/// bytes are read and counted but dropped, so the worker never blocks on a
/// full pipe.
const MAX_WORKER_STDERR_BYTES: usize = 8 * 1024;

/// First descriptor whose inheritance across `exec` is forbidden.
///
/// 0 through 2 are the worker's stdio (a null stdin and stdout, and the
/// captured stderr pipe); every descriptor at or above this number is marked
/// close-on-exec in the child before `exec`, so the worker inherits nothing
/// else the daemon process happens to hold.
const FIRST_INHERITED_DESCRIPTOR: libc::c_int = 3;

/// How long [`SubprocessWorkerLauncher`]'s exit report waits for the capture
/// of an exited worker's stderr to finish.
///
/// The pipe reaches end-of-file as soon as the worker exits, so the capture
/// is logged before the exit is reported. Only a descendant that inherited
/// stderr keeps it open longer; the report never waits more than this for
/// one, and that capture is logged once the descendant closes it.
const STDERR_CAPTURE_GRACE: Duration = Duration::from_secs(1);

/// Daemon-facing durable worker supervisor.
pub trait WorkerLauncher: Supervisor {}

impl<T: Supervisor + ?Sized> WorkerLauncher for T {}

/// One worker generation run as a direct child.
#[derive(Debug)]
struct SupervisedChild {
    child: Child,
    definition: JobDefinition,
    /// Task capturing and logging the child's stderr until end-of-file.
    stderr: Option<JoinHandle<()>>,
}

/// Dev/test supervisor running each worker generation as a direct child.
///
/// It spawns exactly the definition's executable and arguments with a cleared
/// environment plus the definition's bootstrap variables, in a fresh process
/// group. A pre-exec hook marks every descriptor at or above 3 close-on-exec,
/// so the worker inherits only its three standard descriptors across `exec`;
/// the sweep bound is read from `RLIMIT_NOFILE` in the parent, and a spawn
/// failure is reported when no bounded sweep is possible. Each worker's stderr
/// is captured, bounded to its first 8 KiB, and
/// logged as a `worker.stderr.captured`
/// event once the pipe closes; stdout is discarded. Dropping the launcher
/// kills its workers, but dropping a daemon server or registry does not
/// because the launcher is independently reference counted by the harness.
#[derive(Debug, Clone, Default)]
pub struct SubprocessWorkerLauncher {
    children: Arc<Mutex<HashMap<ServiceId, SupervisedChild>>>,
}

impl SubprocessWorkerLauncher {
    /// Creates an empty subprocess supervisor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sends `SIGKILL` to one session's worker process and waits for it to be
    /// reaped.
    ///
    /// This is an integration-harness crash injection point. It never targets
    /// the worker-owned agent process group or any other session worker. The
    /// job stays registered, as a crashed native job does, until retired.
    ///
    /// # Errors
    ///
    /// Returns a subprocess error when the selected child cannot be killed.
    pub async fn kill_worker(&self, session_id: &str) -> Result<bool, WorkerLaunchError> {
        let mut children = self.children.lock().await;
        let Some(supervised) = children
            .iter_mut()
            .find(|(id, _)| serves_session(id, session_id))
            .map(|(_, supervised)| supervised)
        else {
            return Ok(false);
        };
        if supervised
            .child
            .try_wait()
            .map_err(|source| operation("crash_injection", source))?
            .is_some()
        {
            return Ok(false);
        }
        supervised
            .child
            .start_kill()
            .map_err(|source| operation("crash_injection", source))?;
        supervised
            .child
            .wait()
            .await
            .map_err(|source| operation("crash_injection_wait", source))?;
        Ok(true)
    }

    /// Returns the running worker process ID of one session for integration
    /// assertions.
    pub async fn worker_process_id(&self, session_id: &str) -> Option<u32> {
        let mut children = self.children.lock().await;
        children
            .iter_mut()
            .filter(|(id, _)| serves_session(id, session_id))
            .find_map(|(_, supervised)| match supervised.child.try_wait() {
                Ok(None) => supervised.child.id(),
                Ok(Some(_)) | Err(_) => None,
            })
    }
}

impl Supervisor for SubprocessWorkerLauncher {
    fn start<'a>(
        &'a self,
        id: &'a ServiceId,
        definition: &'a JobDefinition,
    ) -> WorkerLaunchFuture<'a, ()> {
        Box::pin(async move {
            WorkerKey::from_service_id(id)?;
            for key in PREPARED_XDG_BASES {
                if let Some(base) = definition.environment().get(key) {
                    // XDG bases are owner-managed and may legitimately be 0755.
                    // Creating the private application child also creates a
                    // missing base without ever repairing an existing entry.
                    prepare_private_directory(
                        &Path::new(base).join(pohunek_platform::paths::APP_DIR),
                    )?;
                }
            }
            for key in ["XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
                if let Some(base) = definition.environment().get(key) {
                    prepare_private_directory(
                        &Path::new(base)
                            .join(pohunek_platform::paths::APP_DIR)
                            .join(pohunek_platform::paths::WORKERS_SUBDIR),
                    )?;
                }
            }

            let mut children = self.children.lock().await;
            if children.contains_key(id) {
                return Err(WorkerLaunchError::AlreadyRegistered(id.clone()));
            }
            let mut command = Command::new(definition.executable());
            command
                .args(definition.arguments())
                .env_clear()
                .envs(definition.environment())
                .current_dir(definition.working_directory())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let std_command = command.as_std_mut();
            std::os::unix::process::CommandExt::process_group(std_command, 0);
            // The bound is read before the fork; the hook must not read the
            // limits after it.
            install_worker_sweep(std_command, worker_sweep_bound()?);
            let mut child = command
                .spawn()
                .map_err(|source| operation("spawn", source))?;
            let stderr = child
                .stderr
                .take()
                .map(|stderr| tokio::spawn(log_stderr(id.clone(), stderr)));
            children.insert(
                id.clone(),
                SupervisedChild {
                    child,
                    definition: definition.clone(),
                    stderr,
                },
            );
            Ok(())
        })
    }

    fn discover(&self) -> WorkerLaunchFuture<'_, Vec<ServiceObservation>> {
        Box::pin(async move {
            let mut children = self.children.lock().await;
            let mut observations = Vec::with_capacity(children.len());
            for (id, supervised) in children.iter_mut() {
                observations.push(inspect_child(id, supervised)?);
            }
            observations.sort_by(|left, right| left.id.cmp(&right.id));
            Ok(observations)
        })
    }

    fn inspect<'a>(&'a self, id: &'a ServiceId) -> WorkerLaunchFuture<'a, ServiceObservation> {
        Box::pin(async move {
            let mut children = self.children.lock().await;
            let supervised = children
                .get_mut(id)
                .ok_or_else(|| WorkerLaunchError::NotFound(id.clone()))?;
            inspect_child(id, supervised)
        })
    }

    fn retire<'a>(&'a self, id: &'a ServiceId) -> WorkerLaunchFuture<'a, ()> {
        Box::pin(async move {
            let mut supervised = self
                .children
                .lock()
                .await
                .remove(id)
                .ok_or_else(|| WorkerLaunchError::NotFound(id.clone()))?;
            if supervised
                .child
                .try_wait()
                .map_err(|source| operation("retire", source))?
                .is_none()
            {
                supervised
                    .child
                    .start_kill()
                    .map_err(|source| operation("retire", source))?;
            }
            supervised
                .child
                .wait()
                .await
                .map_err(|source| operation("retire_wait", source))?;
            Ok(())
        })
    }

    /// Reports the exited child's status once its stderr capture was logged.
    ///
    /// Waits at most [`STDERR_CAPTURE_GRACE`] for the capture, so the
    /// worker's own diagnostics precede whatever the caller reports next.
    fn exit_status<'a>(&'a self, id: &'a ServiceId) -> WorkerLaunchFuture<'a, Option<JobExit>> {
        Box::pin(async move {
            let (status, capture) = {
                let mut children = self.children.lock().await;
                let supervised = children
                    .get_mut(id)
                    .ok_or_else(|| WorkerLaunchError::NotFound(id.clone()))?;
                let Some(status) = supervised
                    .child
                    .try_wait()
                    .map_err(|source| operation("exit_status", source))?
                else {
                    return Ok(None);
                };
                (status, supervised.stderr.take())
            };
            if let Some(capture) = capture {
                if tokio::time::timeout(STDERR_CAPTURE_GRACE, capture)
                    .await
                    .is_err()
                {
                    tracing::debug!(
                        service_id = %id,
                        "worker stderr is still open after the worker exited; it is logged once closed"
                    );
                }
            }
            Ok(job_exit(status))
        })
    }
}

/// Returns the exclusive bound of the worker's pre-exec descriptor sweep, read
/// in the parent before the fork.
///
/// The sweep runs inside the child, which must not list the descriptor table or
/// read the limits after the fork, so both the soft `RLIMIT_NOFILE` and the
/// highest open descriptor are captured here. Linux marks the whole table
/// when `close_range` succeeds; other paths use this finite exclusive bound.
///
/// # Errors
///
/// Fails the spawn when neither the soft limit nor the platform descriptor
/// maximum provides a finite bound, or the bound exceeds the sweep's `c_int`
/// range. Skipping the sweep would leak daemon descriptors to the worker.
fn worker_sweep_bound() -> Result<libc::c_int, WorkerLaunchError> {
    let limit = match rustix::process::getrlimit(rustix::process::Resource::Nofile).current {
        Some(limit) => libc::c_int::try_from(limit)
            .map_err(|source| operation("descriptor_sweep_bound", source))?,
        None => platform_descriptor_bound()
            .map_err(|source| operation("descriptor_sweep_bound", source))?,
    };
    let highest = highest_worker_descriptor()
        .map_err(|source| operation("descriptor_sweep_bound", source))?;
    let open_end = highest.checked_add(1).ok_or_else(|| {
        operation(
            "descriptor_sweep_bound",
            std::io::Error::from_raw_os_error(libc::EOVERFLOW),
        )
    })?;
    // New opens stay below the soft/platform bound; enumeration covers FDs above a lowered limit.
    Ok(limit.max(open_end))
}

/// Reads the finite platform maximum when the soft descriptor limit is unlimited.
#[expect(
    unsafe_code,
    reason = "getdtablesize queries the process descriptor limit"
)]
fn platform_descriptor_bound() -> std::io::Result<libc::c_int> {
    // Darwin clamps the unlimited rlimit to kern.maxfilesperproc here. Query
    // before fork so the child still only performs async-signal-safe FD calls.
    // SAFETY: getdtablesize takes no pointers and only reads process/kernel limits.
    let bound = unsafe { libc::getdtablesize() };
    if bound > FIRST_INHERITED_DESCRIPTOR {
        Ok(bound)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "no finite platform descriptor limit is available for the worker sweep",
        ))
    }
}

/// Lists the parent's open table before fork; any incomplete listing fails spawn.
#[cfg(not(target_os = "macos"))]
fn highest_worker_descriptor() -> std::io::Result<libc::c_int> {
    #[cfg(target_os = "linux")]
    let directory = "/proc/self/fd";
    #[cfg(not(target_os = "linux"))]
    let directory = "/dev/fd";
    let mut highest = FIRST_INHERITED_DESCRIPTOR - 1;
    for entry in std::fs::read_dir(directory)? {
        let name = entry?.file_name();
        let descriptor = name
            .to_str()
            .and_then(|name| name.parse::<libc::c_int>().ok())
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        highest = highest.max(descriptor);
    }
    Ok(highest)
}

/// Enumerates the parent's complete Darwin descriptor table before fork.
#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "proc_pidinfo queries the current process descriptor table"
)]
fn highest_worker_descriptor() -> std::io::Result<libc::c_int> {
    // Space beyond the size probe absorbs ordinary concurrent opens; a full buffer is retried.
    const LIST_SLACK: usize = 16;
    let overflow = || std::io::Error::from_raw_os_error(libc::EOVERFLOW);
    let bytes_read = |result| match usize::try_from(result) {
        Ok(bytes) if bytes > 0 => Ok(bytes),
        _ => Err(std::io::Error::last_os_error()),
    };
    let pid = libc::c_int::try_from(std::process::id()).map_err(|_source| overflow())?;
    let entry_size = std::mem::size_of::<libc::proc_fdinfo>();
    // SAFETY: a null, zero-length buffer requests only the required size.
    let required =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let mut capacity = bytes_read(required)? / entry_size + LIST_SLACK;
    loop {
        let mut entries = vec![
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0
            };
            capacity
        ];
        let size = capacity.checked_mul(entry_size).ok_or_else(overflow)?;
        let buffer_size = libc::c_int::try_from(size).map_err(|_source| overflow())?;
        // SAFETY: entries owns buffer_size aligned, writable bytes for the duration of this call.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                entries.as_mut_ptr().cast(),
                buffer_size,
            )
        };
        let written = bytes_read(written)?;
        if written < size {
            return Ok(entries[..written / entry_size]
                .iter()
                .map(|entry| entry.proc_fd)
                .max()
                .unwrap_or(FIRST_INHERITED_DESCRIPTOR - 1));
        }
        capacity = capacity.checked_mul(2).ok_or_else(overflow)?;
    }
}

/// Marks every inherited descriptor from [`FIRST_INHERITED_DESCRIPTOR`] up
/// close-on-exec, in the child before `exec`.
///
/// Marking rather than closing is required: std's exec-status pipe is a
/// close-on-exec descriptor above 2 that the child writes an `exec` failure
/// into, and std's child aborts when that write fails. The exec'd worker sees
/// the same descriptors either way. Linux marks the whole table in one
/// `close_range` call with `CLOSE_RANGE_CLOEXEC`; kernels without that support
/// (`ENOSYS`, or `EINVAL` from the pre-5.11 flag handling) and every other Unix
/// target run the bounded fallback below the parent-side bound. Free
/// descriptor holes report `EBADF` there, which is expected and ignored.
///
/// # Errors
///
/// Returns the errno of an unexpected call failure: anything other than
/// missing `close_range` support or a descriptor hole.
#[expect(
    unsafe_code,
    reason = "close_range and fcntl are libc calls with no safe wrapper"
)]
fn mark_worker_descriptors_cloexec(sweep_bound: libc::c_int) -> std::io::Result<()> {
    use std::io::Error as IoError;

    #[cfg(target_os = "linux")]
    {
        // SAFETY: `syscall` with `SYS_close_range` takes integer arguments and
        // only updates the descriptor table.
        let marked = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                FIRST_INHERITED_DESCRIPTOR as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if marked == 0 {
            return Ok(());
        }
        let error = IoError::last_os_error();
        // A kernel either lacks the syscall (`ENOSYS`) or predates the
        // `CLOSE_RANGE_CLOEXEC` flag (`EINVAL`): both fall through to the
        // bounded sweep, which marks the same descriptors one by one.
        if !matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
            return Err(error);
        }
    }
    for descriptor in FIRST_INHERITED_DESCRIPTOR..sweep_bound {
        // SAFETY: `fcntl` with `F_SETFD` is async-signal-safe; only the
        // descriptor table of this fork child is touched.
        let marked = unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) };
        if marked == -1 {
            let error = IoError::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        }
    }
    Ok(())
}

/// Registers the child-side descriptor sweep that runs between fork and `exec`.
///
/// A sweep failure is returned by the forked child to std, which reports it
/// through the exec-status pipe as a failed spawn; no program runs.
#[expect(
    unsafe_code,
    reason = "pre_exec is an unsafe API; the registered closure only calls async-signal-safe libc functions"
)]
fn install_worker_sweep(process: &mut std::process::Command, sweep_bound: libc::c_int) {
    use std::os::unix::process::CommandExt as _;

    // SAFETY: the closure captures one `c_int`, and calls only
    // `mark_worker_descriptors_cloexec`, which takes no locks or allocations and
    // uses only descriptor syscalls and their thread-local errno result.
    // That is the requirement after fork in a multithreaded process.
    unsafe {
        process.pre_exec(move || mark_worker_descriptors_cloexec(sweep_bound));
    }
}

/// Maps a terminated child's status to its portable exit.
fn job_exit(status: ExitStatus) -> Option<JobExit> {
    use std::os::unix::process::ExitStatusExt as _;

    status
        .code()
        .map(JobExit::Code)
        .or_else(|| status.signal().map(JobExit::Signal))
}

/// Captures one worker's stderr and logs it as `worker.stderr.captured`.
async fn log_stderr(id: ServiceId, stderr: ChildStderr) {
    let capture = capture_bounded(stderr, MAX_WORKER_STDERR_BYTES).await;
    if capture.total_bytes == 0 {
        return;
    }
    let text = String::from_utf8_lossy(&capture.kept);
    event!(
        name: "worker.stderr.captured",
        Level::WARN,
        service_id = %id,
        stderr.bytes = capture.total_bytes,
        stderr.truncated = capture.truncated(),
        stderr.text = ?text.trim_end(),
        stderr.read_error = capture.read_error.as_ref().map(tracing::field::display),
        "worker {{service_id}} wrote {{stderr.bytes}} bytes to stderr: {{stderr.text}}",
    );
}

/// Bytes read from one stream, of which at most a bounded prefix is kept.
#[derive(Debug, Default)]
struct Capture {
    /// The first bytes read, at most the capture bound.
    kept: Vec<u8>,
    /// Every byte read until end-of-file or a read error.
    total_bytes: usize,
    /// The read error that ended the capture before end-of-file.
    read_error: Option<std::io::Error>,
}

impl Capture {
    /// Whether bytes beyond the kept prefix were dropped.
    fn truncated(&self) -> bool {
        self.total_bytes > self.kept.len()
    }
}

/// Size of one read from a captured stream.
///
/// One memory page: a worker writes single short lines, so larger reads
/// would only grow the task's stack buffer.
const CAPTURE_READ_BYTES: usize = 4 * 1024;

/// Reads `stream` to end-of-file, keeping at most `limit` bytes.
///
/// Bytes past the bound are still read so the writer never blocks on a full
/// pipe; they are counted and dropped.
async fn capture_bounded(mut stream: impl AsyncRead + Unpin, limit: usize) -> Capture {
    let mut capture = Capture::default();
    let mut buffer = [0_u8; CAPTURE_READ_BYTES];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) => return capture,
            Ok(read) => {
                let room = limit.saturating_sub(capture.kept.len());
                capture.kept.extend_from_slice(&buffer[..read.min(room)]);
                capture.total_bytes = capture.total_bytes.saturating_add(read);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                capture.read_error = Some(error);
                return capture;
            }
        }
    }
}

/// Whether a worker service ID belongs to `session_id`.
fn serves_session(id: &ServiceId, session_id: &str) -> bool {
    WorkerKey::from_service_id(id).is_ok_and(|key| key.session_id() == session_id)
}

fn inspect_child(
    id: &ServiceId,
    supervised: &mut SupervisedChild,
) -> Result<ServiceObservation, WorkerLaunchError> {
    let pid = supervised.child.id();
    let exited = supervised
        .child
        .try_wait()
        .map_err(|source| operation("inspect", source))?
        .is_some();
    let process = if exited {
        None
    } else {
        match pid {
            Some(pid) => HostInspector::new()
                .identity(pid)
                .map_err(|source| operation("inspect_process_identity", source))?,
            None => None,
        }
    };
    Ok(ServiceObservation {
        id: id.clone(),
        state: if exited {
            ServiceState::Stopped
        } else {
            ServiceState::Running
        },
        process,
        definition: Some(supervised.definition.facts()),
    })
}

fn prepare_private_directory(path: &Path) -> Result<(), WorkerLaunchError> {
    TrustedDir::open_or_create_absolute(path, 0o700)
        .map(|_| ())
        .map_err(|source| operation("prepare_private_directory", source))
}

fn operation(
    operation_name: &'static str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> WorkerLaunchError {
    WorkerLaunchError::Operation {
        operation: operation_name,
        source: Box::new(source),
    }
}

#[cfg(test)]
pub use test_support::{InProcessWorkerLauncher, SimWorkerLauncher};

#[cfg(test)]
mod test_support {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use pohunek_platform::filesystem::FsError;
    use pohunek_session_worker::{Server, ServerArgs, ServerHandle, WorkerConfig, WorkerError};
    use tokio::sync::Mutex;
    use tokio::task::JoinHandle;

    use pohunek_platform::supervisor::{
        JobDefinition, ServiceId, ServiceObservation, ServiceState, Supervisor, WorkerKey,
    };

    use super::{operation, WorkerLaunchError, WorkerLaunchFuture};

    static WORKER_SEQUENCE: AtomicU64 = AtomicU64::new(1);

    /// Upper bound for a retired generation's socket lock to become free.
    ///
    /// Covers the fork-to-exec window of a spawn made by any other thread of
    /// the test binary, which is milliseconds even on a loaded runner. A lock
    /// still held after this bound is reported as the contention it is.
    const FORKED_LOCK_RELEASE_BOUND: Duration = Duration::from_secs(5);

    /// Interval between bind attempts while that fork still holds the lock.
    const FORKED_LOCK_RELEASE_POLL: Duration = Duration::from_millis(10);

    /// Unit-test supervisor running the real worker server in-process.
    ///
    /// Each generation is one task serving the session's socket with the
    /// generation named by its service ID; the definition's executable is not
    /// run. It exists only in `cfg(test)` builds, so production and
    /// integration builds cannot select it.
    ///
    /// Retiring a generation drops its server, but every thread of the test
    /// binary shares one descriptor table: a child forked by another test
    /// keeps a copy of the retired socket lock until it execs. A real
    /// supervisor ends the worker process instead, so nothing can inherit the
    /// lock after `retire`. `start` therefore waits out that window, but only
    /// while no generation of the same session is still running.
    #[derive(Debug)]
    pub struct InProcessWorkerLauncher {
        runtime_root: PathBuf,
        state_root: PathBuf,
        daemon_socket: PathBuf,
        tasks: Arc<Mutex<HashMap<ServiceId, InProcessWorker>>>,
    }

    /// One running in-process worker: its serve loop and the handle that ends
    /// the tasks the server spawned.
    #[derive(Debug)]
    struct InProcessWorker {
        serve: JoinHandle<()>,
        server: ServerHandle,
    }

    impl InProcessWorker {
        /// Ends the worker and waits until none of its tasks is left.
        ///
        /// Dropping the serve loop releases the socket lease; terminating the
        /// server then ends its connection handlers and runtime monitors and
        /// waits for their journal writes, so a retired generation writes nothing
        /// more.
        async fn retire(self) {
            self.serve.abort();
            let _ = self.serve.await;
            self.server.terminate().await;
        }
    }

    impl InProcessWorkerLauncher {
        /// Creates a launcher rooted in one owner-private test directory.
        #[must_use]
        pub fn new(runtime_root: PathBuf, state_root: PathBuf) -> Self {
            Self {
                daemon_socket: runtime_root.join("test-daemon.sock"),
                runtime_root,
                state_root,
                tasks: Arc::new(Mutex::new(HashMap::new())),
            }
        }

        /// Holds the terminal journal commit of the running worker of
        /// `session_id`; see [`ServerHandle::hold_terminal_commit`].
        ///
        /// # Panics
        ///
        /// Panics when no worker of the session is running.
        pub async fn hold_terminal_commit(
            &self,
            session_id: &str,
        ) -> pohunek_session_worker::TerminalCommitHold {
            let tasks = self.tasks.lock().await;
            let (_, worker) = tasks
                .iter()
                .find(|(id, worker)| {
                    !worker.serve.is_finished()
                        && WorkerKey::from_service_id(id)
                            .is_ok_and(|key| key.session_id() == session_id)
                })
                .expect("a running worker of the session");
            worker.server.hold_terminal_commit()
        }
    }

    /// Whether any generation of `session_id` still has a running task.
    fn session_running(tasks: &HashMap<ServiceId, InProcessWorker>, session_id: &str) -> bool {
        tasks.iter().any(|(id, worker)| {
            !worker.serve.is_finished()
                && WorkerKey::from_service_id(id).is_ok_and(|key| key.session_id() == session_id)
        })
    }

    fn observe(id: &ServiceId, worker: &InProcessWorker) -> ServiceObservation {
        ServiceObservation {
            id: id.clone(),
            state: if worker.serve.is_finished() {
                ServiceState::Stopped
            } else {
                ServiceState::Running
            },
            process: None,
            definition: None,
        }
    }

    impl Supervisor for InProcessWorkerLauncher {
        fn start<'a>(
            &'a self,
            id: &'a ServiceId,
            _definition: &'a JobDefinition,
        ) -> WorkerLaunchFuture<'a, ()> {
            Box::pin(async move {
                let key = WorkerKey::from_service_id(id)?;
                let mut tasks = self.tasks.lock().await;
                if tasks.contains_key(id) {
                    return Err(WorkerLaunchError::AlreadyRegistered(id.clone()));
                }
                let session_id = key.session_id();
                let socket_path = self
                    .runtime_root
                    .join(session_id)
                    .join(pohunek_platform::paths::WORKER_SOCKET_NAME);
                let sequence = WORKER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
                let worker_id = format!("worker-test-{sequence}");
                let state_dir = self.state_root.join(session_id);
                let args = ServerArgs {
                    session_id: session_id.to_owned(),
                    worker_id: worker_id.clone(),
                    generation: key.generation().to_owned(),
                    socket_path,
                    journal_path: state_dir.join(format!("{worker_id}.json")),
                    daemon_socket_path: self.daemon_socket.clone(),
                    hook_trace_path: state_dir
                        .join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME),
                    config: WorkerConfig::new(),
                };
                let server = bind_test_server(
                    args,
                    session_running(&tasks, session_id),
                    "start_test_worker",
                )
                .await?;
                let handle = server.handle();
                tasks.insert(
                    id.clone(),
                    InProcessWorker {
                        serve: tokio::spawn(async move {
                            let _ = server.serve().await;
                        }),
                        server: handle,
                    },
                );
                Ok(())
            })
        }

        fn discover(&self) -> WorkerLaunchFuture<'_, Vec<ServiceObservation>> {
            Box::pin(async move {
                let mut observations = self
                    .tasks
                    .lock()
                    .await
                    .iter()
                    .map(|(id, worker)| observe(id, worker))
                    .collect::<Vec<_>>();
                observations.sort_by(|left, right| left.id.cmp(&right.id));
                Ok(observations)
            })
        }

        fn inspect<'a>(&'a self, id: &'a ServiceId) -> WorkerLaunchFuture<'a, ServiceObservation> {
            Box::pin(async move {
                let tasks = self.tasks.lock().await;
                let worker = tasks
                    .get(id)
                    .ok_or_else(|| WorkerLaunchError::NotFound(id.clone()))?;
                Ok(observe(id, worker))
            })
        }

        fn retire<'a>(&'a self, id: &'a ServiceId) -> WorkerLaunchFuture<'a, ()> {
            Box::pin(async move {
                let worker = self
                    .tasks
                    .lock()
                    .await
                    .remove(id)
                    .ok_or_else(|| WorkerLaunchError::NotFound(id.clone()))?;
                // Awaiting the retired worker drops the server and its socket
                // lease, so the session's next generation can bind the path.
                worker.retire().await;
                Ok(())
            })
        }
    }

    /// Unit-test supervisor running the real worker server in-process over a
    /// simulated [`pohunek_worker_protocol::sim::SimNetwork`].
    ///
    /// Like [`InProcessWorkerLauncher`], each generation binds a real socket
    /// path, advisory lock, and durable journal on disk so startup discovery
    /// and reconciliation run unchanged. Control and data streams are routed
    /// through `network` via [`ServerHandle::serve_simulated`] instead of
    /// accepting real Unix socket connections.
    #[derive(Debug)]
    pub struct SimWorkerLauncher {
        runtime_root: PathBuf,
        state_root: PathBuf,
        daemon_socket: PathBuf,
        network: pohunek_worker_protocol::sim::SimNetwork,
        tasks: Arc<Mutex<HashMap<ServiceId, SimWorker>>>,
    }

    #[derive(Debug)]
    struct SimWorker {
        socket_path: PathBuf,
        worker: InProcessWorker,
    }

    impl SimWorkerLauncher {
        /// Creates a simulated launcher rooted in one owner-private test directory.
        #[must_use]
        pub fn new(
            runtime_root: PathBuf,
            state_root: PathBuf,
            network: pohunek_worker_protocol::sim::SimNetwork,
        ) -> Self {
            Self {
                daemon_socket: runtime_root.join("test-daemon.sock"),
                runtime_root,
                state_root,
                network,
                tasks: Arc::new(Mutex::new(HashMap::new())),
            }
        }

        /// Returns the simulated network backing this launcher.
        #[must_use]
        pub fn network(&self) -> &pohunek_worker_protocol::sim::SimNetwork {
            &self.network
        }

        /// Returns the running worker's socket path for `session_id`, if any.
        pub async fn socket_path_for(&self, session_id: &str) -> Option<PathBuf> {
            let tasks = self.tasks.lock().await;
            tasks
                .iter()
                .find(|(id, worker)| {
                    !worker.worker.serve.is_finished()
                        && WorkerKey::from_service_id(id)
                            .is_ok_and(|key| key.session_id() == session_id)
                })
                .map(|(_, worker)| worker.socket_path.clone())
        }

        /// Returns the running worker's [`ServerHandle`] for `session_id`, if any.
        pub async fn server_handle_for(&self, session_id: &str) -> Option<ServerHandle> {
            let tasks = self.tasks.lock().await;
            tasks
                .iter()
                .find(|(id, worker)| {
                    !worker.worker.serve.is_finished()
                        && WorkerKey::from_service_id(id)
                            .is_ok_and(|key| key.session_id() == session_id)
                })
                .map(|(_, worker)| worker.worker.server.clone())
        }

        /// Retires all remaining workers cleanly (unregisters endpoints, cuts
        /// open links, and terminates every server task).
        pub async fn retire_all(&self) {
            let drained: Vec<SimWorker> = self.tasks.lock().await.drain().map(|(_, w)| w).collect();
            for sim in drained {
                self.network.unregister_endpoint(&sim.socket_path);
                sim.worker.retire().await;
            }
        }

        /// Synchronously unregisters every endpoint and aborts all remaining
        /// in-process worker tasks (used on fixture/launcher drop so panics
        /// and timeouts never leave detached `serve()` tasks holding leases).
        pub fn abort_all(&self) {
            if let Ok(mut tasks) = self.tasks.try_lock() {
                for (_, sim) in tasks.drain() {
                    self.network.unregister_endpoint(&sim.socket_path);
                    sim.worker.serve.abort();
                }
            }
        }
    }

    impl Drop for SimWorkerLauncher {
        fn drop(&mut self) {
            self.abort_all();
        }
    }

    async fn bind_test_server(
        args: ServerArgs,
        session_already_running: bool,
        op_name: &'static str,
    ) -> Result<Server, WorkerLaunchError> {
        let deadline = tokio::time::Instant::now() + FORKED_LOCK_RELEASE_BOUND;
        loop {
            match Server::bind(args.clone()).await {
                Ok(server) => return Ok(server),
                // With no generation of this session left running, only a fork
                // elsewhere in this process still holds the lock.
                Err(WorkerError::TrustedFilesystem(FsError::LockContended { .. }))
                    if !session_already_running && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(FORKED_LOCK_RELEASE_POLL).await;
                }
                Err(error) => return Err(operation(op_name, error)),
            }
        }
    }

    fn sim_session_running(tasks: &HashMap<ServiceId, SimWorker>, session_id: &str) -> bool {
        tasks.iter().any(|(id, worker)| {
            !worker.worker.serve.is_finished()
                && WorkerKey::from_service_id(id).is_ok_and(|key| key.session_id() == session_id)
        })
    }

    impl Supervisor for SimWorkerLauncher {
        fn start<'a>(
            &'a self,
            id: &'a ServiceId,
            _definition: &'a JobDefinition,
        ) -> WorkerLaunchFuture<'a, ()> {
            Box::pin(async move {
                let key = WorkerKey::from_service_id(id)?;
                let mut tasks = self.tasks.lock().await;
                if tasks.contains_key(id) {
                    return Err(WorkerLaunchError::AlreadyRegistered(id.clone()));
                }
                let session_id = key.session_id();
                let socket_path = self
                    .runtime_root
                    .join(session_id)
                    .join(pohunek_platform::paths::WORKER_SOCKET_NAME);
                let sequence = WORKER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
                let worker_id = format!("worker-sim-{sequence}");
                let state_dir = self.state_root.join(session_id);
                let args = ServerArgs {
                    session_id: session_id.to_owned(),
                    worker_id: worker_id.clone(),
                    generation: key.generation().to_owned(),
                    socket_path: socket_path.clone(),
                    journal_path: state_dir.join(format!("{worker_id}.json")),
                    daemon_socket_path: self.daemon_socket.clone(),
                    hook_trace_path: state_dir
                        .join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME),
                    config: WorkerConfig::new(),
                };
                let server = bind_test_server(
                    args,
                    sim_session_running(&tasks, session_id),
                    "start_sim_worker",
                )
                .await?;
                let handle = server.handle();
                let endpoint_handle = handle.clone();
                self.network.register_endpoint(
                    socket_path.clone(),
                    Arc::new(move |stream| {
                        let _ = endpoint_handle.serve_simulated(stream);
                    }),
                );
                tasks.insert(
                    id.clone(),
                    SimWorker {
                        socket_path,
                        worker: InProcessWorker {
                            serve: tokio::spawn(async move {
                                let _ = server.serve().await;
                            }),
                            server: handle,
                        },
                    },
                );
                Ok(())
            })
        }

        fn discover(&self) -> WorkerLaunchFuture<'_, Vec<ServiceObservation>> {
            Box::pin(async move {
                let mut observations = self
                    .tasks
                    .lock()
                    .await
                    .iter()
                    .map(|(id, worker)| observe(id, &worker.worker))
                    .collect::<Vec<_>>();
                observations.sort_by(|left, right| left.id.cmp(&right.id));
                Ok(observations)
            })
        }

        fn inspect<'a>(&'a self, id: &'a ServiceId) -> WorkerLaunchFuture<'a, ServiceObservation> {
            Box::pin(async move {
                let tasks = self.tasks.lock().await;
                let worker = tasks
                    .get(id)
                    .ok_or_else(|| WorkerLaunchError::NotFound(id.clone()))?;
                Ok(observe(id, &worker.worker))
            })
        }

        fn retire<'a>(&'a self, id: &'a ServiceId) -> WorkerLaunchFuture<'a, ()> {
            Box::pin(async move {
                let sim = self
                    .tasks
                    .lock()
                    .await
                    .remove(id)
                    .ok_or_else(|| WorkerLaunchError::NotFound(id.clone()))?;
                self.network.unregister_endpoint(&sim.socket_path);
                sim.worker.retire().await;
                Ok(())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Duration;

    use pohunek_platform::supervisor::{
        Error, JobDefinition, JobExit, JobSpec, RestartPolicy, ServiceId, ServiceState, Supervisor,
    };

    use super::{capture_bounded, SubprocessWorkerLauncher, MAX_WORKER_STDERR_BYTES};

    /// Bounds the regression test while allowing a loaded CI runner to reap the
    /// deliberately short-lived child.
    const CHILD_EXIT_ATTEMPTS: usize = 100;
    const CHILD_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

    fn definition(root: &std::path::Path, executable: &str, arguments: &[&str]) -> JobDefinition {
        let environment = [
            ("XDG_RUNTIME_DIR", "runtime"),
            ("XDG_STATE_HOME", "state"),
            ("HOME", "home"),
        ]
        .into_iter()
        .map(|(key, dir)| (key.to_owned(), root.join(dir).display().to_string()))
        .collect::<BTreeMap<_, _>>();
        std::fs::create_dir_all(root.join("home")).expect("create home");
        JobDefinition::new(JobSpec {
            executable: PathBuf::from(executable),
            arguments: arguments.iter().map(|arg| (*arg).to_owned()).collect(),
            environment,
            working_directory: root.join("home"),
            logs: None,
            start_timeout: Duration::from_secs(45),
            exit_timeout: Duration::from_secs(30),
            restart: RestartPolicy::Never,
            open_files: 8_192,
        })
        .expect("valid test definition")
    }

    fn service_id() -> ServiceId {
        ServiceId::parse("s-42.abcd2345").expect("valid service id")
    }

    #[tokio::test]
    async fn subprocess_runs_exactly_the_definition_with_a_cleared_environment() {
        let root = pohunek_test_support::tempdir().expect("temporary worker root");
        let output = root.path().join("env.txt");
        let script = format!("env > {}; pwd >> {}", output.display(), output.display());
        let launcher = SubprocessWorkerLauncher::new();
        let id = service_id();
        let definition = definition(root.path(), "/bin/sh", &["-c", &script]);

        launcher
            .start(&id, &definition)
            .await
            .expect("child starts");
        for path in [
            root.path().join("runtime/pohunek"),
            root.path().join("runtime/pohunek/workers"),
            root.path().join("state/pohunek/workers"),
        ] {
            let mode = std::fs::metadata(&path)
                .expect("application directory metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "{} must remain owner-private", path.display());
        }
        wait_stopped(&launcher, &id).await;

        let written = std::fs::read_to_string(&output).expect("child output");
        let mut names = written
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .filter(|name| !matches!(*name, "PWD" | "OLDPWD" | "SHLVL" | "_"))
            .collect::<Vec<_>>();
        names.sort_unstable();
        assert_eq!(names, ["HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"]);
        assert!(written.ends_with(&format!("{}\n", root.path().join("home").display())));
        assert_eq!(
            launcher
                .inspect(&id)
                .await
                .expect("ended job stays registered")
                .definition,
            Some(definition.facts())
        );
    }

    #[tokio::test]
    async fn subprocess_keys_jobs_by_generation_and_retires_exactly_one() {
        let root = pohunek_test_support::tempdir().expect("temporary worker root");
        let launcher = SubprocessWorkerLauncher::new();
        let first = service_id();
        let second = ServiceId::parse("s-42.efgh2345").expect("valid service id");
        let definition = definition(root.path(), "/bin/sleep", &["30"]);

        launcher.start(&first, &definition).await.expect("first");
        assert!(matches!(
            launcher.start(&first, &definition).await,
            Err(Error::AlreadyRegistered(id)) if id == first
        ));
        launcher.start(&second, &definition).await.expect("second");
        launcher.retire(&first).await.expect("retire first");

        assert!(matches!(
            launcher.inspect(&first).await,
            Err(Error::NotFound(id)) if id == first
        ));
        assert_eq!(
            launcher.inspect(&second).await.expect("second").state,
            ServiceState::Running
        );
        assert!(matches!(
            launcher.retire(&first).await,
            Err(Error::NotFound(_))
        ));
        assert!(launcher.kill_worker("s-42").await.expect("kill second"));
        wait_stopped(&launcher, &second).await;
        launcher.retire(&second).await.expect("retire ended job");
    }

    #[tokio::test]
    async fn subprocess_reports_the_exit_status_only_of_an_ended_child() {
        let root = pohunek_test_support::tempdir().expect("temporary worker root");
        let launcher = SubprocessWorkerLauncher::new();
        let exited = service_id();
        let running = ServiceId::parse("s-42.efgh2345").expect("valid service id");

        launcher
            .start(
                &exited,
                &definition(root.path(), "/bin/sh", &["-c", "exit 7"]),
            )
            .await
            .expect("exiting child starts");
        launcher
            .start(&running, &definition(root.path(), "/bin/sleep", &["30"]))
            .await
            .expect("running child starts");
        wait_stopped(&launcher, &exited).await;

        assert_eq!(
            launcher.exit_status(&exited).await.expect("exit status"),
            Some(JobExit::Code(7))
        );
        assert_eq!(
            launcher.exit_status(&running).await.expect("no exit yet"),
            None
        );
        assert!(matches!(
            launcher
                .exit_status(&ServiceId::parse("s-43.abcd2345").expect("valid service id"))
                .await,
            Err(Error::NotFound(_))
        ));
        launcher.retire(&exited).await.expect("retire exited");
        launcher.retire(&running).await.expect("retire running");
    }

    #[tokio::test]
    async fn stderr_capture_keeps_a_bounded_prefix_and_drains_the_rest() {
        let mut written = b"fatal: ".to_vec();
        written.resize(written.len() + 3 * MAX_WORKER_STDERR_BYTES, b'x');

        let capture = capture_bounded(written.as_slice(), MAX_WORKER_STDERR_BYTES).await;

        assert_eq!(capture.kept, written[..MAX_WORKER_STDERR_BYTES]);
        assert_eq!(capture.total_bytes, written.len());
        assert!(capture.truncated());
        assert!(capture.read_error.is_none());

        let short = capture_bounded(b"fatal: short".as_slice(), MAX_WORKER_STDERR_BYTES).await;
        assert_eq!(short.kept, b"fatal: short");
        assert!(!short.truncated());
    }

    #[tokio::test]
    async fn subprocess_rejects_service_ids_that_do_not_name_a_generation() {
        let root = pohunek_test_support::tempdir().expect("temporary worker root");
        let launcher = SubprocessWorkerLauncher::new();
        let id = ServiceId::parse("s-42").expect("valid service id");
        let definition = definition(root.path(), "/usr/bin/true", &[]);

        assert!(matches!(
            launcher.start(&id, &definition).await,
            Err(Error::InvalidServiceId(_))
        ));
    }

    /// How long the concurrently forked child stays between `fork` and `exec`.
    ///
    /// Long enough that the next generation binds while the child still holds
    /// a copy of the retired generation's lock descriptors.
    const PRE_EXEC_HOLD_MICROS: u32 = 700_000;

    /// Upper bound for the forked child to report that it is holding.
    const FORK_REPORT_TIMEOUT: Duration = Duration::from_secs(10);

    /// Forks a child that, before it execs, holds a copy of every descriptor
    /// of this test process, and returns once the child reported the fork.
    fn spawn_child_holding_descriptors() -> std::thread::JoinHandle<()> {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        let (mut parent, child) = std::os::unix::net::UnixStream::pair().expect("report pair");
        let report_fd = child.as_raw_fd();
        let spawner = std::thread::spawn(move || {
            let mut command = std::process::Command::new("/usr/bin/true");
            #[expect(
                unsafe_code,
                reason = "the pre-exec hook models another thread's spawn between fork and exec"
            )]
            // SAFETY: the hook only calls the async-signal-safe `write` and
            // `usleep` on a descriptor inherited from the parent.
            unsafe {
                command.pre_exec(move || {
                    libc::write(report_fd, [1_u8].as_ptr().cast(), 1);
                    libc::usleep(PRE_EXEC_HOLD_MICROS);
                    Ok(())
                })
            };
            command.status().expect("pre-exec child runs");
            drop(child);
        });
        parent
            .set_read_timeout(Some(FORK_REPORT_TIMEOUT))
            .expect("report timeout");
        let mut byte = [0_u8; 1];
        parent
            .read_exact(&mut byte)
            .expect("child reports its fork");
        spawner
    }

    #[tokio::test]
    async fn in_process_generation_binds_after_a_forked_copy_of_the_retired_lock_closes() {
        let root = pohunek_test_support::tempdir().expect("temporary worker root");
        let runtime_root = root.path().join("r");
        let state_root = root.path().join("s");
        for directory in [&runtime_root, &state_root] {
            std::fs::create_dir_all(directory).expect("worker root");
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                .expect("owner-private worker root");
        }
        let launcher = super::InProcessWorkerLauncher::new(runtime_root, state_root);
        let first = ServiceId::parse("s-42.abcd2345").expect("valid service id");
        let second = ServiceId::parse("s-42.efgh2345").expect("valid service id");
        let definition = definition(root.path(), "/usr/bin/true", &[]);

        launcher.start(&first, &definition).await.expect("first");
        let holder = spawn_child_holding_descriptors();
        launcher.retire(&first).await.expect("retire first");

        launcher
            .start(&second, &definition)
            .await
            .expect("the retired generation's lock is released once the fork execs");
        holder.join().expect("holder thread");
        launcher.retire(&second).await.expect("retire second");
    }

    async fn wait_stopped(launcher: &SubprocessWorkerLauncher, id: &ServiceId) {
        for _ in 0..CHILD_EXIT_ATTEMPTS {
            if launcher.inspect(id).await.expect("child state").state == ServiceState::Stopped {
                return;
            }
            tokio::time::sleep(CHILD_EXIT_POLL_INTERVAL).await;
        }
        panic!("short-lived child did not exit before deadline");
    }
}
