//! A sandboxed generation: the worker's child is the sandbox supervisor, and
//! the worker attests the channel instead of the reporting process.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};

use pohunek_worker_protocol::{
    ControlCode, ControlError, Initialize, SandboxConfirmation, SandboxLaunch,
    MAX_SANDBOX_CONFIRMATION_BYTES, SANDBOX_CONFIRM_DEADLINE, SANDBOX_STOP_GRACE,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};

use super::{control_error_message, Shared};
use crate::journal::{Attestation, SandboxRecord};
use crate::pty::Command;
use crate::pty::PtyOwner;

/// Working directory of the supervisor; the program's directory is a path in
/// the guest.
const SUPERVISOR_CWD: &str = "/";
/// The part of a stop grace shorter than the guest's shutdown time that the
/// program in the guest gets.
const GUEST_GRACE_PERCENT: u64 = 75;
/// Socket on which the supervisor confirms its launch, beside the control
/// socket, where no jail of the sandbox can reach it. No longer than the
/// control socket's name.
const CONFIRM_SOCKET: &str = "sb.sock";
/// Pause between two looks whether the supervisor still runs.
const CHILD_POLL: Duration = Duration::from_millis(50);
/// Variable that names the daemon's socket, which no guest is told about.
const DAEMON_SOCKET_VARIABLE: &str = "POHUNEK_SOCKET_PATH";

/// Turns the command of the session's program into the supervisor's: the
/// program moves behind `--`, and its environment stays the environment, so no
/// value of it stands in an argument list.
pub(super) fn supervise(
    command: Command,
    launch: &SandboxLaunch,
    stop_grace_ms: u64,
    hook_socket: &Path,
    confirm_socket: &Path,
) -> Command {
    // The guest's time to sync and power off comes off the grace; a grace
    // without room for it is split.
    let shutdown = u64::try_from(SANDBOX_STOP_GRACE.as_millis()).unwrap_or(u64::MAX);
    let guest_grace = stop_grace_ms
        .checked_sub(shutdown)
        .filter(|rest| *rest > 0)
        .unwrap_or_else(|| stop_grace_ms.saturating_mul(GUEST_GRACE_PERCENT) / 100);
    let mut args = launch.arguments.clone();
    args.extend([
        "--stop-grace-ms".to_owned(),
        guest_grace.to_string(),
        "--hook-socket".to_owned(),
        hook_socket.to_string_lossy().into_owned(),
        "--confirm".to_owned(),
        confirm_socket.to_string_lossy().into_owned(),
        "--cwd".to_owned(),
        command.cwd.to_string_lossy().into_owned(),
        "--".to_owned(),
        command.program,
    ]);
    args.extend(command.args);
    let mut env = command.env;
    env.retain(|(name, _)| name != DAEMON_SOCKET_VARIABLE);
    Command {
        program: launch.supervisor.to_string_lossy().into_owned(),
        args,
        env,
        cwd: SUPERVISOR_CWD.into(),
        cols: command.cols,
        rows: command.rows,
    }
}

/// Refuses a sandboxed launch on a connection that was not granted it.
pub(super) fn require_capability(
    initialize: &Initialize,
    granted: bool,
) -> Result<(), ControlError> {
    if initialize.sandbox.is_some() && !granted {
        return Err(control_error_message(
            ControlCode::WorkerFeatureUnavailable,
            "the connection was not granted the sandbox capability",
            false,
        ));
    }
    Ok(())
}

/// Replaces the process a report names with the supervisor.
///
/// A process id from the guest belongs to another kernel. What the worker can
/// check is the channel: the connection's peer descends from the supervisor it
/// started, which the admission of the supervisor's identity then requires.
pub(super) async fn attest_channel(shared: &Shared, report: &mut Value) {
    if !shared.sandboxed.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let child = shared.state.lock().await.journal.child.clone();
    let (Some(child), Some(report)) = (child, report.as_object_mut()) else {
        return;
    };
    let Ok(start_identity) = child.start_identity.parse::<u64>() else {
        return;
    };
    report.insert("pid".to_owned(), child.pid.into());
    report.insert("start_identity".to_owned(), start_identity.into());
}

/// The command to spawn for `initialize`: the program's own, or the sandbox
/// supervisor's around it together with where it confirms. A sandboxed one
/// also gets the worker's answer to a stop of its job.
pub(super) fn prepare(
    shared: &Arc<Shared>,
    initialize: &Initialize,
    command: Command,
) -> Result<(Command, Option<Confirmations>), ControlError> {
    let Some(launch) = &initialize.sandbox else {
        return Ok((command, None));
    };
    stop_with_the_service(shared)?;
    let confirmations = listen(&shared.socket_path)?;
    let command = supervise(
        command,
        launch,
        initialize.stop_policy.grace_ms(),
        &shared.hook_socket_path,
        &confirmations.path,
    );
    Ok((command, Some(confirmations)))
}

/// The journal's record of the sandbox `initialize` asks for.
pub(super) fn record(initialize: &Initialize) -> Option<SandboxRecord> {
    initialize.sandbox.as_ref().map(|launch| SandboxRecord {
        instance: launch.instance.clone(),
        attestation: Attestation::Channel,
    })
}

/// Where one supervisor confirms its launch; removed when dropped.
pub(super) struct Confirmations {
    listener: UnixListener,
    /// The same socket, asked directly: what is queued is returned even before
    /// the runtime has noticed it.
    queued: std::os::unix::net::UnixListener,
    pub(super) path: PathBuf,
}

impl Drop for Confirmations {
    fn drop(&mut self) {
        // A socket that is gone already needs no removal.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Listens for the confirmation beside `control_socket`.
pub(super) fn listen(control_socket: &Path) -> Result<Confirmations, ControlError> {
    let failed = |error: std::io::Error| {
        refusal(
            ControlCode::SandboxUnavailable,
            &format!("the worker cannot listen for the sandbox: {error}"),
        )
    };
    let path = control_socket.with_file_name(CONFIRM_SOCKET);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(failed(error)),
        _ => {}
    }
    let queued = std::os::unix::net::UnixListener::bind(&path).map_err(failed)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(failed)?;
    queued.set_nonblocking(true).map_err(failed)?;
    let listener = queued
        .try_clone()
        .and_then(UnixListener::from_std)
        .map_err(failed)?;
    Ok(Confirmations {
        listener,
        queued,
        path,
    })
}

fn refusal(code: ControlCode, message: &str) -> ControlError {
    control_error_message(code, message, false)
}

/// Waits for the supervisor in `pty` to confirm its launch. A refusal, an end
/// without one or a late one stops it.
pub(super) async fn confirm(
    shared: &Shared,
    confirmations: Confirmations,
    pty: &PtyOwner,
) -> Result<(), ControlError> {
    let supervisor = pty.identity().pid;
    let outcome = tokio::time::timeout(
        SANDBOX_CONFIRM_DEADLINE,
        hear(&confirmations, supervisor, || {
            super::process_start(supervisor).is_ok()
        }),
    )
    .await
    .unwrap_or_else(|_elapsed| {
        Err(refusal(
            ControlCode::SandboxUnavailable,
            "the sandbox did not confirm its launch in time",
        ))
    });
    let _ = shared.sandbox_outcome.set(outcome.clone());
    if outcome.is_err() {
        let (grace, kill_reap) = {
            let state = shared.state.lock().await;
            (state.stop_grace, state.kill_reap_deadline)
        };
        // A supervisor that already ended has nothing left to stop.
        let _ = pty.stop("sandbox-refused", grace, kill_reap).await;
    }
    outcome
}

/// The supervisor's confirmation. Only its own process is heard.
///
/// A supervisor may say why it failed and end at once, so what is queued is
/// read before its end is reported.
async fn hear(
    confirmations: &Confirmations,
    supervisor: u32,
    runs: impl Fn() -> bool,
) -> Result<(), ControlError> {
    while runs() {
        match tokio::time::timeout(CHILD_POLL, confirmations.listener.accept()).await {
            Ok(Ok((stream, _))) => {
                if let Some(outcome) = answer(stream, supervisor).await {
                    return outcome;
                }
            }
            Ok(Err(_)) => return Err(ended()),
            Err(_elapsed) => {}
        }
    }
    while let Ok((stream, _)) = confirmations.queued.accept() {
        let stream = stream
            .set_nonblocking(true)
            .and_then(|()| UnixStream::from_std(stream))
            .map_err(|_unusable| ended())?;
        if let Some(outcome) = answer(stream, supervisor).await {
            return outcome;
        }
    }
    Err(ended())
}

fn ended() -> ControlError {
    refusal(
        ControlCode::SandboxUnavailable,
        "the sandbox supervisor ended without confirming its launch",
    )
}

/// What the connection says, or `None` when it is not the supervisor's.
async fn answer(stream: UnixStream, supervisor: u32) -> Option<Result<(), ControlError>> {
    let own = stream
        .peer_cred()
        .ok()
        .and_then(|credentials| credentials.pid())
        .and_then(|pid| u32::try_from(pid).ok())
        == Some(supervisor);
    if !own {
        return None;
    }
    let limit = u64::try_from(MAX_SANDBOX_CONFIRMATION_BYTES).unwrap_or(u64::MAX);
    let mut line = String::new();
    if BufReader::new(stream.take(limit))
        .read_line(&mut line)
        .await
        .is_err()
    {
        return Some(Err(ended()));
    }
    Some(match serde_json::from_str(&line) {
        Ok(SandboxConfirmation::Ready) => Ok(()),
        Ok(SandboxConfirmation::Unavailable { what, remedy }) => Err(refusal(
            ControlCode::SandboxUnavailable,
            &format!("{what}. {remedy}"),
        )),
        Ok(SandboxConfirmation::NotApplied { reason }) => {
            Err(refusal(ControlCode::SandboxNotApplied, &reason))
        }
        Err(_malformed) => Err(ended()),
    })
}

/// What a repeated initialize of a started worker answers: the outcome of the
/// sandbox it asked for.
pub(super) fn earlier_outcome(shared: &Shared) -> Result<(), ControlError> {
    if !shared.sandboxed.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(());
    }
    shared.sandbox_outcome.get().cloned().unwrap_or_else(|| {
        Err(control_error_message(
            ControlCode::InvalidState,
            "the sandbox has not confirmed its launch yet",
            true,
        ))
    })
}

/// Ends the program of a sandbox when the service manager stops the worker's
/// job, and then the worker: its unit signals the worker alone, so that the
/// machine ends with its disk synced.
///
/// The handlers are in place when this returns, before anything is spawned.
///
/// # Errors
///
/// Returns [`ControlCode::SandboxUnavailable`] when the signals cannot be heard.
fn stop_with_the_service(shared: &Arc<Shared>) -> Result<(), ControlError> {
    let heard = |kind| {
        signal(kind).map_err(|error| {
            refusal(
                ControlCode::SandboxUnavailable,
                &format!("the worker cannot hear its service manager: {error}"),
            )
        })
    };
    let mut terminate = heard(SignalKind::terminate())?;
    let mut hangup = heard(SignalKind::hangup())?;
    let shared = Arc::clone(shared);
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
        }
        // The program is stored under the lock it is spawned in, so none here
        // means there is no machine to end.
        let (pty, grace, kill_reap) = {
            let state = shared.state.lock().await;
            (
                state.pty.clone(),
                state.stop_grace,
                state.kill_reap_deadline,
            )
        };
        if let Some(pty) = pty {
            // No user asked, so the runtime ends as its program does.
            if pty.stop("service-stop", grace, kill_reap).await.is_ok() {
                let _ = tokio::time::timeout(
                    shared.config.terminal_commit_wait_timeout,
                    super::wait_for_terminal_commit(&shared),
                )
                .await;
                let _ = tokio::time::timeout(kill_reap, acknowledged_or_alone(&shared)).await;
            }
        }
        shared.shutdown.cancel();
    });
    Ok(())
}

/// Returns once a daemon acknowledged the outcome, or none is connected to do
/// so.
async fn acknowledged_or_alone(shared: &Shared) {
    let mut epoch = shared.lease_epoch_tx.subscribe();
    while shared.lease.is_active() {
        tokio::select! {
            () = shared.shutdown.cancelled() => return,
            changed = epoch.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

// The peer of a closed connection still has its process id on Linux only, and
// only there does a sandbox run.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[tokio::test]
    async fn the_reason_of_a_supervisor_that_already_ended_is_still_heard() {
        let directory = pohunek_test_support::tempdir().expect("private directory");
        let confirmations = listen(&directory.path().join("c.sock")).expect("listen");
        let say = || {
            let mut stream =
                std::os::unix::net::UnixStream::connect(&confirmations.path).expect("connect");
            let mut line = serde_json::to_vec(&SandboxConfirmation::Unavailable {
                what: "the disk is full".to_owned(),
                remedy: "Free space".to_owned(),
            })
            .expect("encode");
            line.push(b'\n');
            stream.write_all(&line).expect("send");
        };
        let this_process = std::process::id();

        // Queued and closed before anyone listens for it, by a process that is
        // said to have ended.
        say();
        let heard = hear(&confirmations, this_process, || false).await;
        let message = heard.expect_err("a refusal").message;
        assert!(message.contains("the disk is full"), "{message}");

        // Another process than the supervisor is still not heard.
        say();
        let heard = hear(&confirmations, this_process + 1, || false).await;
        let message = heard.expect_err("a refusal").message;
        assert!(message.contains("without confirming"), "{message}");
    }
}
