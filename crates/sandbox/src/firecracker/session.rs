//! The session of a machine that passed the gate: the supervisor's own terminal
//! carries the program's, and its signals reach the program.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{SigSet, Signal};
use rustix::termios::{tcgetattr, tcgetwinsize, tcsetattr, OptionalActions, Termios};

use crate::control::{
    receive, send, GuestMessage, HostMessage, Program, Size, MAX_GUEST_MESSAGE_BYTES,
    MAX_HOST_MESSAGE_BYTES,
};

/// Size the program's terminal gets when the supervisor has none.
const DEFAULT_SIZE: Size = Size { rows: 24, cols: 80 };
/// How long a stopped program has to exit before the guest kills it.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long the guest then has to sync and report before the machine is
/// killed.
const STOP_MARGIN: Duration = Duration::from_secs(5);
/// How long a machine whose program ended has to power off.
const POWER_OFF_DEADLINE: Duration = Duration::from_secs(10);
/// How long the output the guest announced may stand still before it is
/// given up.
const DRAIN_STALL: Duration = Duration::from_secs(5);
/// Pause between two looks for the machine's end.
const POLL: Duration = Duration::from_millis(5);
/// Copy buffer of the terminal.
const TERMINAL_BUFFER_BYTES: usize = 16 * 1024;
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
    Guest(io::Result<GuestMessage>),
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

/// Starts `program` in the machine behind `control`, carries its terminal and
/// returns its exit status once the machine is gone.
///
/// `terminal` yields the guest's terminal connection.
///
/// # Errors
///
/// Returns the error of a stream, or of a guest that could not run the program
/// or ended without saying how it did.
pub(super) fn serve(
    mut control: UnixStream,
    terminal: impl FnOnce(&mut Child) -> Result<UnixStream, String>,
    machine: &mut Child,
    program: Program,
) -> io::Result<u8> {
    send(
        &mut control,
        &HostMessage::Start {
            program,
            size: size(),
        },
        MAX_HOST_MESSAGE_BYTES,
    )?;
    // A guest that stops reading must not keep a stop from its deadline.
    control.set_write_timeout(Some(STOP_GRACE))?;
    let guest = terminal(machine).map_err(io::Error::other)?;

    let mut from_owner = File::from(rustix::io::dup(io::stdin())?);
    let mut to_guest = guest.try_clone()?;
    thread::spawn(move || copy(&mut from_owner, &mut to_guest));
    let mut from_guest = guest;
    let shown = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&shown);
    let output = thread::spawn(move || {
        copy(
            &mut from_guest,
            &mut Counted {
                inner: io::stdout().lock(),
                written: counted,
            },
        );
    });

    let (events, incoming) = mpsc::channel();
    watch_signals(events.clone());
    watch_guest(control.try_clone()?, events);

    let (status, announced) = follow(&mut control, &incoming, machine)?;
    // The guest ends the machine once the control connection closes, so the
    // output it announced is awaited first.
    drain(&shown, announced);
    drop(control);
    end(machine)?;
    // The machine is gone, so the terminal connection has ended.
    let _ = output.join();
    Ok(status)
}

/// Counts what was written through it.
struct Counted<W> {
    inner: W,
    written: Arc<AtomicU64>,
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.written
            .fetch_add(written.try_into().unwrap_or(u64::MAX), Ordering::Release);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Waits until `announced` bytes were shown, as long as more keep arriving.
fn drain(shown: &AtomicU64, announced: u64) {
    let (mut seen, mut since) = (0, Instant::now());
    loop {
        let now = shown.load(Ordering::Acquire);
        if now >= announced {
            break;
        }
        if now > seen {
            (seen, since) = (now, Instant::now());
        } else if since.elapsed() >= DRAIN_STALL {
            break;
        }
        thread::sleep(POLL);
    }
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

fn watch_guest(mut control: UnixStream, events: Sender<Event>) {
    thread::spawn(move || {
        let message = receive::<GuestMessage>(&mut control, MAX_GUEST_MESSAGE_BYTES);
        let _ = events.send(Event::Guest(message));
    });
}

/// Passes signals to the guest until it reports how the program ended, and
/// returns that status and the bytes of output it sent.
fn follow(
    control: &mut UnixStream,
    incoming: &Receiver<Event>,
    machine: &mut Child,
) -> io::Result<(u8, u64)> {
    let mut kill_at: Option<Instant> = None;
    loop {
        // Without a stop under way there is no deadline to wake for.
        let event = match kill_at {
            None => incoming
                .recv()
                .map_err(|_closed| RecvTimeoutError::Disconnected),
            Some(at) => incoming.recv_timeout(at.saturating_duration_since(Instant::now())),
        };
        match event {
            Ok(Event::Guest(Ok(GuestMessage::Exited {
                status,
                output_bytes,
            }))) => return Ok((status, output_bytes)),
            Ok(Event::Guest(Ok(GuestMessage::Failed { reason }))) => {
                return Err(io::Error::other(format!("the guest failed: {reason:?}")))
            }
            Ok(Event::Guest(Err(_))) if kill_at.is_some() => return Ok((KILLED_STATUS, 0)),
            Ok(Event::Guest(Err(error))) => {
                return Err(io::Error::other(format!(
                    "the machine ended without the program's status: {error}"
                )))
            }
            Ok(Event::Signal(Signal::SIGWINCH)) => {
                let message = HostMessage::Resize { size: size() };
                send(control, &message, MAX_HOST_MESSAGE_BYTES)?;
            }
            Ok(Event::Signal(_)) if kill_at.is_none() => {
                let message = HostMessage::Stop {
                    grace_ms: u64::try_from(STOP_GRACE.as_millis()).unwrap_or(u64::MAX),
                };
                // A guest that no longer reads is killed at the deadline.
                let _ = send(control, &message, MAX_HOST_MESSAGE_BYTES);
                kill_at = Instant::now().checked_add(STOP_GRACE + STOP_MARGIN);
            }
            Ok(Event::Signal(_)) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("the machine can no longer be followed"))
            }
        }
        if kill_at.is_some_and(|at| Instant::now() >= at) {
            machine.kill()?;
            return Ok((KILLED_STATUS, 0));
        }
    }
}

/// Waits for the machine to power off, and kills it after the deadline.
fn end(machine: &mut Child) -> io::Result<()> {
    let deadline = Instant::now() + POWER_OFF_DEADLINE;
    while machine.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            machine.kill()?;
            machine.wait()?;
            break;
        }
        thread::sleep(POLL);
    }
    Ok(())
}
