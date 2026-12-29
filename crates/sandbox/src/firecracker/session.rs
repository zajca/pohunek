//! The session of a machine that passed the gate: the supervisor's own terminal
//! carries the program's, and its signals reach the program.
//!
//! The supervisor writes to the guest and never reads from it; a jailed relay
//! does, and says how the program ended in a fixed-size status.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver as Events, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{SigSet, Signal};
use rustix::termios::{tcgetattr, tcgetwinsize, tcsetattr, OptionalActions, Termios};

use super::export::Receiver;
use super::refusals;
use crate::control::{send, GuestUser, HostMessage, Program, Size, MAX_HOST_MESSAGE_BYTES};
use crate::egress;
use crate::import::EXPORT_DEADLINE;
use crate::jail::{JailCommand, JailKeeper, RunningJail};
use crate::relay::{hand_over, Connections, Status};
use crate::tools::ToolFolders;
use crate::Checkout;

/// Size the program's terminal gets when the supervisor has none.
const DEFAULT_SIZE: Size = Size { rows: 24, cols: 80 };
/// How long a write to a guest that stopped reading may block.
const WRITE_DEADLINE: Duration = Duration::from_secs(10);
/// How long the guest then has to sync and report before the machine is
/// killed.
const STOP_MARGIN: Duration = Duration::from_secs(5);
/// How long a machine whose program ended has to power off.
const POWER_OFF_DEADLINE: Duration = Duration::from_secs(10);
/// Pause between two looks for the machine's end.
const POLL: Duration = Duration::from_millis(5);
/// Copy buffer of the terminal.
const TERMINAL_BUFFER_BYTES: usize = 16 * 1024;
/// How long the relay has to pass on the last output after the machine ended.
const RELAY_DEADLINE: Duration = Duration::from_secs(10);
/// Exit status of a program whose machine had to be killed: 128 plus SIGKILL.
const KILLED_STATUS: u8 = 137;

/// Signals the supervisor acts on.
fn handled_signals() -> SigSet {
    let mut signals = SigSet::empty();
    for signal in [
        Signal::SIGWINCH,
        Signal::SIGTERM,
        Signal::SIGINT,
        Signal::SIGHUP,
    ] {
        signals.add(signal);
    }
    signals
}

/// Holds back the handled signals in this thread and every thread it starts,
/// until [`serve`] takes them one by one.
///
/// # Errors
///
/// Returns the error of the signal mask.
pub(super) fn block_signals() -> io::Result<()> {
    handled_signals().thread_block().map_err(io::Error::from)
}

enum Event {
    Signal(Signal),
    /// Someone asks for an export and waits to be told it is published.
    Export(UnixStream),
    Guest(io::Result<Status>),
}

/// Restores the terminal's modes when dropped.
pub(super) struct RawTerminal(Termios);

impl RawTerminal {
    /// Puts the standard input's terminal into raw mode, because the real
    /// terminal is inside the machine. `None` when it is no terminal.
    pub(super) fn enter() -> io::Result<Option<Self>> {
        let Ok(saved) = tcgetattr(io::stdin()) else {
            return Ok(None);
        };
        let mut raw = saved.clone();
        raw.make_raw();
        tcsetattr(io::stdin(), OptionalActions::Now, &raw)?;
        Ok(Some(Self(saved)))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        // A terminal that is gone has no modes left to restore.
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}

fn size() -> Size {
    tcgetwinsize(io::stdin())
        .ok()
        .filter(|size| size.ws_row > 0 && size.ws_col > 0)
        .map_or(DEFAULT_SIZE, |size| Size {
            rows: size.ws_row,
            cols: size.ws_col,
        })
}

fn copy(from: &mut impl Read, to: &mut impl Write) {
    let mut buffer = [0; TERMINAL_BUFFER_BYTES];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if to
                    .write_all(&buffer[..read])
                    .and_then(|()| to.flush())
                    .is_err()
                {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// What exporting needs.
pub(super) struct Export {
    /// Stores what the guest sends.
    pub(super) receiver: Receiver,
    /// Where an export of the running machine is asked for.
    pub(super) requests: UnixListener,
    /// Hands the receiver whoever waits for the next export.
    pub(super) waiting: Sender<(u32, UnixStream)>,
}

/// The jailed login proxy, ready to start, with what renews its credential.
#[cfg(feature = "roles")]
pub(super) struct PreparedLogin {
    /// The jailed login process, ready to start.
    pub(super) command: JailCommand,
    /// The guest port's listener the login proxy serves.
    pub(super) listener: UnixListener,
    /// The host's login service the guest reaches.
    pub(super) login: crate::plan::LoginUse,
    /// The role configuration the proxy is started with.
    pub(super) init: crate::login::serve::RoleInit,
    /// The credential the login file held when the session started.
    pub(super) secret: Option<crate::login::SandboxSecret>,
    /// Where the counters of the proxy are kept.
    pub(super) usage: PathBuf,
}

/// What a session needs beside the machine.
pub(super) struct Guest<'a> {
    /// The control connection that passed the gate.
    pub(super) control: UnixStream,
    /// The guest's export, when it makes one.
    pub(super) export: Option<Export>,
    /// Listener of the guest's hook reports, when the session takes them.
    pub(super) hooks: Option<UnixListener>,
    /// The jailed egress and the guest port it serves, when the session has a
    /// network.
    pub(super) egress: Option<(JailCommand, UnixListener, PathBuf)>,
    /// The jailed login proxy, when the session has a login.
    #[cfg(feature = "roles")]
    pub(super) login: Option<PreparedLogin>,
    /// The jailed relay, ready to start.
    pub(super) relay: JailCommand,
    /// Starts the relay's jail.
    pub(super) keeper: &'a JailKeeper,
}

/// Starts `program` in the guest, carries its terminal and returns its exit
/// status once the machine is gone. `terminal` yields the terminal connection
/// the guest opens once it was told what to run.
///
/// # Errors
///
/// Returns the error of a stream or of the relay, or of a guest that could not
/// run the program or ended without saying how it did.
pub(super) fn serve(
    guest: Guest<'_>,
    terminal: impl FnOnce(&mut RunningJail) -> Result<UnixStream, String>,
    machine: &mut RunningJail,
    program: Program,
    work: (Option<Checkout>, Option<GuestUser>, Vec<ToolFolders>),
    files: Vec<crate::control::GuestFile>,
    stop_grace: Duration,
) -> io::Result<u8> {
    let (checkout, user, tools) = work;
    let Guest {
        mut control,
        export,
        hooks,
        egress,
        #[cfg(feature = "roles")]
        login,
        mut relay,
        keeper,
    } = guest;
    // A guest that stops reading must not keep a stop from its deadline.
    control.set_write_timeout(Some(WRITE_DEADLINE))?;

    // Started after the gate, and before the guest is told to use it.
    let network = egress.is_some();
    let egress = egress
        .map(|(command, listener, refusals)| start_egress(keeper, command, &listener, refusals))
        .transpose()?;
    #[cfg(feature = "roles")]
    let has_login = login.is_some();
    #[cfg(not(feature = "roles"))]
    let has_login = false;
    #[cfg(feature = "roles")]
    let login = login
        .map(|prepared| start_login(keeper, prepared))
        .transpose()?;
    send(
        &mut control,
        &HostMessage::Start {
            program,
            size: size(),
            network,
            login: has_login,
            checkout,
            user,
            tools,
            files,
        },
        MAX_HOST_MESSAGE_BYTES,
    )?;
    let mut terminal = terminal(machine).map_err(io::Error::other)?;

    let (handover, relay_stdin) = UnixStream::pair()?;
    let (mut status, relay_status) = UnixStream::pair()?;
    relay
        .stdin(Stdio::from(OwnedFd::from(relay_stdin)))
        .stdout(Stdio::from(rustix::io::dup(io::stdout())?));
    let mut relay = keeper.spawn(relay)?;
    hand_over(
        &handover,
        &Connections {
            control: control.as_fd(),
            terminal: terminal.as_fd(),
            status: relay_status.as_fd(),
            hooks: hooks.as_ref().map(|hooks| hooks.as_fd()),
        },
    )?;
    // Only the relay holds its side, so its end is seen as the status's end.
    drop((relay_status, handover, hooks));

    let mut from_owner = File::from(rustix::io::dup(io::stdin())?);
    thread::spawn(move || copy(&mut from_owner, &mut terminal));

    let (events, incoming) = mpsc::channel();
    watch_signals(events.clone());
    let export = export.map(|export| {
        watch_requests(export.requests, events.clone());
        (export.receiver, export.waiting)
    });
    thread::spawn(move || {
        let _ = events.send(Event::Guest(Status::read(&mut status)));
    });

    // A stop leaves the guest the time of its export after the program's.
    let exporting = export.as_ref().map_or(Duration::ZERO, |_| EXPORT_DEADLINE);
    let waiting = export.as_ref().map(|(_, waiting)| waiting);
    let exit = follow(
        &mut control,
        &incoming,
        machine,
        stop_grace,
        exporting,
        waiting,
    );
    // Ends the guest's control connection for every holder, after which the
    // guest ends the machine.
    let _ = control.shutdown(std::net::Shutdown::Both);
    end(machine, POWER_OFF_DEADLINE)?;
    if let Some((receiver, _)) = export {
        receiver.finish();
    }
    // The machine is gone, so the relay reaches the end of the output.
    end(&mut relay, RELAY_DEADLINE)?;
    if let Some((mut egress, refusals)) = egress {
        egress.kill()?;
        egress.wait()?;
        refusals.finish();
    }
    #[cfg(feature = "roles")]
    if let Some((mut login_child, watcher, usage)) = login {
        watcher.stop();
        login_child.kill()?;
        login_child.wait()?;
        usage.finish();
    }
    exit
}

/// Starts the egress jail and hands it the guest port's listener.
fn start_egress(
    keeper: &JailKeeper,
    mut command: JailCommand,
    listener: &UnixListener,
    record: PathBuf,
) -> io::Result<(RunningJail, refusals::Keeper)> {
    let (handover, stdin) = UnixStream::pair()?;
    command
        .stdin(Stdio::from(OwnedFd::from(stdin)))
        .stdout(Stdio::piped());
    let mut egress = keeper.spawn(command)?;
    let reports = egress
        .take_stdout()
        .ok_or_else(|| io::Error::other("egress has no standard output"))?;
    let refusals = refusals::keep(reports, record);
    egress::hand_over(&handover, listener)?;
    Ok((egress, refusals))
}

/// Starts the jailed login proxy and hands it its guest port and control
/// channel.
#[cfg(feature = "roles")]
fn start_login(
    keeper: &JailKeeper,
    prepared: PreparedLogin,
) -> io::Result<(
    RunningJail,
    super::login::LoginWatcher,
    super::login::UsageKeeper,
)> {
    let PreparedLogin {
        mut command,
        listener,
        login,
        init,
        secret,
        usage,
    } = prepared;
    let (handover, stdin) = UnixStream::pair()?;
    command
        .stdin(Stdio::from(OwnedFd::from(stdin)))
        .stdout(Stdio::piped());
    let mut child = keeper.spawn(command)?;
    let reports = child
        .take_stdout()
        .ok_or_else(|| io::Error::other("the login proxy has no standard output"))?;
    let usage = super::login::keep_usage(reports, usage);
    let (mut parent_control, child_control) = UnixStream::pair()?;
    super::login::hand_over(&handover, &listener, &child_control)?;
    drop(child_control);
    super::login::write_init(&mut parent_control, &init)?;
    let watcher = match super::login::spawn_watcher(login, secret, parent_control) {
        Ok(watcher) => watcher,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    Ok((child, watcher, usage))
}

fn watch_requests(requests: UnixListener, events: Sender<Event>) {
    thread::spawn(move || {
        for client in requests.incoming() {
            let Ok(client) = client else {
                break;
            };
            if events.send(Event::Export(client)).is_err() {
                break;
            }
        }
    });
}

fn watch_signals(events: Sender<Event>) {
    thread::spawn(move || {
        let signals = handled_signals();
        while let Ok(signal) = signals.wait() {
            if events.send(Event::Signal(signal)).is_err() {
                break;
            }
        }
    });
}

/// Passes signals to the guest until the relay says how the program ended, and
/// returns its exit status.
fn follow(
    control: &mut UnixStream,
    incoming: &Events<Event>,
    machine: &mut RunningJail,
    stop_grace: Duration,
    exporting: Duration,
    waiting: Option<&Sender<(u32, UnixStream)>>,
) -> io::Result<u8> {
    let mut kill_at: Option<Instant> = None;
    let mut requests: u32 = 0;
    loop {
        // Without a stop under way there is no deadline to wake for.
        let event = match kill_at {
            None => incoming
                .recv()
                .map_err(|_closed| RecvTimeoutError::Disconnected),
            Some(at) => incoming.recv_timeout(at.saturating_duration_since(Instant::now())),
        };
        match event {
            Ok(Event::Guest(Ok(Status::Exited(status)))) => return Ok(status),
            Ok(Event::Guest(Ok(Status::Failed))) => {
                return Err(io::Error::other("the guest could not run the program"))
            }
            Ok(Event::Guest(Ok(Status::Lost) | Err(_))) if kill_at.is_some() => {
                return Ok(KILLED_STATUS)
            }
            Ok(Event::Guest(Ok(Status::Lost))) => {
                return Err(io::Error::other(
                    "the machine ended without the program's status",
                ))
            }
            Ok(Event::Guest(Err(error))) => {
                return Err(io::Error::other(format!("the relay ended: {error}")))
            }
            Ok(Event::Export(client)) => {
                // A client that is dropped learns that no export comes.
                if let Some(waiting) = waiting.filter(|_| kill_at.is_none()) {
                    requests = requests.saturating_add(1);
                    // The receiver has the client before the guest can answer.
                    if waiting.send((requests, client)).is_ok() {
                        let message = HostMessage::Export { request: requests };
                        // A guest that no longer reads leaves the client to
                        // its own deadline.
                        let _ = send(control, &message, MAX_HOST_MESSAGE_BYTES);
                    }
                }
            }
            Ok(Event::Signal(Signal::SIGWINCH)) => {
                let message = HostMessage::Resize { size: size() };
                send(control, &message, MAX_HOST_MESSAGE_BYTES)?;
            }
            Ok(Event::Signal(_)) if kill_at.is_none() => {
                let message = HostMessage::Stop {
                    grace_ms: u64::try_from(stop_grace.as_millis()).unwrap_or(u64::MAX),
                };
                // A guest that no longer reads is killed at the deadline.
                let _ = send(control, &message, MAX_HOST_MESSAGE_BYTES);
                kill_at = Instant::now().checked_add(stop_grace + exporting + STOP_MARGIN);
            }
            Ok(Event::Signal(_)) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("the machine can no longer be followed"))
            }
        }
        if kill_at.is_some_and(|at| Instant::now() >= at) {
            machine.kill()?;
            return Ok(KILLED_STATUS);
        }
    }
}

/// Waits for `process` to end, and kills it after `patience`.
fn end(process: &mut RunningJail, patience: Duration) -> io::Result<()> {
    let deadline = Instant::now() + patience;
    while process.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            process.kill()?;
            process.wait()?;
            break;
        }
        thread::sleep(POLL);
    }
    Ok(())
}
