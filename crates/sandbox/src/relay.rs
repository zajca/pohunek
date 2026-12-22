//! `relay`: the one host process that reads what a running guest sends.
//!
//! It runs in a jail without network and sees only its own binary and the
//! session's hook directory. It filters the terminal output, reads the guest's
//! control messages and passes hook reports on. The supervisor learns from it
//! only a fixed-size [`Status`].

use std::fs::File;
use std::io::{self, BufRead as _, BufReader, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::net::{
    recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};

use crate::control::{receive, GuestMessage, MAX_GUEST_MESSAGE_BYTES};
use crate::filter::TerminalFilter;
use crate::jail::{Access, Jail, Mount, Network, OpenedFile, Source};
use crate::SandboxError;

/// Longest hook report and longest answer to one.
pub const MAX_HOOK_BYTES: usize = 64 * 1024;
/// Hook reports taken at once before the rate limit applies.
const HOOK_BURST: u32 = 100;
/// Hook reports per second the limit refills.
const HOOKS_PER_SECOND: u32 = 20;
/// How long a peer may take for one hook report or its answer.
const HOOK_DEADLINE: Duration = Duration::from_secs(5);
/// How long the output the guest announced may stand still before it is
/// given up.
const DRAIN_STALL: Duration = Duration::from_secs(5);
/// Pause between two looks at the drained output.
const DRAIN_POLL: Duration = Duration::from_millis(5);
/// Copy buffer of the terminal.
const TERMINAL_BUFFER_BYTES: usize = 16 * 1024;
/// Descriptors of a hand-over with and without a hook listener.
const BASE_DESCRIPTORS: usize = 3;
const ALL_DESCRIPTORS: usize = 4;

/// The relay inside its jail.
const PROGRAM: &str = "/pohunek-sandbox";
/// The session's hook directory inside the jail.
const HOOK_DIRECTORY: &str = "/hook";

/// The jail of a relay: `supervisor` is this program, which must be linked
/// statically because the jail holds nothing else, and `hook_socket` is where
/// the worker takes hook reports.
///
/// # Errors
///
/// Returns [`SandboxError`] when the program cannot be opened or the hook
/// socket has no directory or name.
pub fn jail(supervisor: &Path, hook_socket: Option<&Path>) -> Result<Jail, SandboxError> {
    let failed = |source| crate::artifact::io_error(supervisor, source);
    let program = OpenedFile::open(supervisor).map_err(failed)?;
    let mut mounts = vec![Mount {
        source: Source::Opened(Arc::new(program)),
        inside: PROGRAM.into(),
        access: Access::ReadOnly,
    }];
    let mut args = vec!["relay".into()];
    if let Some(socket) = hook_socket {
        let (Some(directory), Some(name)) = (socket.parent(), socket.file_name()) else {
            return Err(failed(io::Error::other("the hook socket has no directory")));
        };
        mounts.push(Mount {
            source: Source::Path(directory.to_path_buf()),
            inside: HOOK_DIRECTORY.into(),
            access: Access::ReadOnly,
        });
        args.push("--hook-socket".into());
        args.push(Path::new(HOOK_DIRECTORY).join(name).into());
    }
    Ok(Jail {
        network: Network::Isolated,
        mounts,
        program: PROGRAM.into(),
        args,
        env: Vec::new(),
    })
}

/// What the supervisor learns about the guest's program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// It ended with this status, and all its output was passed on.
    Exited(u8),
    /// The guest could not run it.
    Failed,
    /// The guest ended or broke the protocol without saying how the program
    /// ended.
    Lost,
}

impl Status {
    /// Bytes of an encoded status.
    pub const BYTES: usize = 2;

    fn encode(self) -> [u8; Self::BYTES] {
        match self {
            Self::Exited(status) => [0, status],
            Self::Failed => [1, 0],
            Self::Lost => [2, 0],
        }
    }

    /// Reads one status.
    ///
    /// # Errors
    ///
    /// Returns the error of the stream, such as the relay ending first.
    pub fn read(from: &mut impl Read) -> io::Result<Self> {
        let mut bytes = [0; Self::BYTES];
        from.read_exact(&mut bytes)?;
        match bytes {
            [0, status] => Ok(Self::Exited(status)),
            [1, _] => Ok(Self::Failed),
            [2, _] => Ok(Self::Lost),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown relay status",
            )),
        }
    }
}

/// The connections a relay serves.
#[derive(Debug)]
pub struct Connections<'a> {
    /// The guest's control connection, after the gate.
    pub control: BorrowedFd<'a>,
    /// The guest's terminal connection.
    pub terminal: BorrowedFd<'a>,
    /// Where the relay writes its [`Status`].
    pub status: BorrowedFd<'a>,
    /// Listener of the guest's hook reports, when the session takes them.
    pub hooks: Option<BorrowedFd<'a>>,
}

/// Sends `connections` to a relay over its standard input.
///
/// # Errors
///
/// Returns the error of the socket.
pub fn hand_over(relay: &UnixStream, connections: &Connections<'_>) -> io::Result<()> {
    let mut descriptors = vec![
        connections.control,
        connections.terminal,
        connections.status,
    ];
    descriptors.extend(connections.hooks);
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(ALL_DESCRIPTORS))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    if !ancillary.push(SendAncillaryMessage::ScmRights(&descriptors)) {
        return Err(io::Error::other("no room for the relay's descriptors"));
    }
    sendmsg(
        relay,
        &[IoSlice::new(b"r")],
        &mut ancillary,
        SendFlags::empty(),
    )?;
    Ok(())
}

fn take_over(supervisor: impl AsFd) -> io::Result<Vec<OwnedFd>> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(ALL_DESCRIPTORS))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0];
    recvmsg(
        supervisor,
        &mut [IoSliceMut::new(&mut byte)],
        &mut ancillary,
        RecvFlags::empty(),
    )?;
    let descriptors: Vec<OwnedFd> = ancillary
        .drain()
        .filter_map(|message| match message {
            RecvAncillaryMessage::ScmRights(descriptors) => Some(descriptors),
            _ => None,
        })
        .flatten()
        .collect();
    if (BASE_DESCRIPTORS..=ALL_DESCRIPTORS).contains(&descriptors.len()) {
        Ok(descriptors)
    } else {
        Err(io::Error::other("the supervisor handed over no session"))
    }
}

/// Serves one session: takes its connections from standard input, writes the
/// filtered terminal output to standard output and ends with the guest.
///
/// `hook_socket` is where the worker takes hook reports, as seen by the relay.
///
/// # Errors
///
/// Returns the error of the hand-over or of a standard stream.
pub fn serve(hook_socket: Option<PathBuf>) -> io::Result<()> {
    let mut connections = take_over(io::stdin())?.into_iter();
    let missing = || io::Error::other("a connection is missing");
    let mut control = UnixStream::from(connections.next().ok_or_else(missing)?);
    let terminal = UnixStream::from(connections.next().ok_or_else(missing)?);
    let mut status = File::from(connections.next().ok_or_else(missing)?);
    if let (Some(hooks), Some(socket)) = (connections.next(), hook_socket) {
        let hooks = UnixListener::from(hooks);
        thread::spawn(move || forward_hooks(&hooks, &socket));
    }

    let shown = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&shown);
    // Unlocked, so that this thread can write while the copy lives.
    let output = thread::spawn(move || copy_filtered(terminal, &mut io::stdout(), &counted));

    let outcome = match receive::<GuestMessage>(&mut control, MAX_GUEST_MESSAGE_BYTES) {
        Ok(GuestMessage::Exited {
            status,
            output_bytes,
        }) => {
            drain(&shown, output_bytes);
            Status::Exited(status)
        }
        Ok(GuestMessage::Failed { reason }) => {
            let mut line = Vec::new();
            // Quoted and filtered: the text is the guest's.
            TerminalFilter::default().filter(
                format!("pohunek: the guest failed: {reason:?}\r\n").as_bytes(),
                &mut line,
            );
            io::stdout().write_all(&line)?;
            Status::Failed
        }
        Err(_) => Status::Lost,
    };
    status.write_all(&outcome.encode())?;
    // The terminal connection ends with the machine.
    let _ = output.join();
    Ok(())
}

/// Copies the guest's output through the filter, counting what was consumed.
fn copy_filtered(mut from: UnixStream, to: &mut impl Write, consumed: &AtomicU64) {
    let mut filter = TerminalFilter::default();
    let mut buffer = [0; TERMINAL_BUFFER_BYTES];
    let mut passed = Vec::new();
    loop {
        match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                passed.clear();
                filter.filter(&buffer[..read], &mut passed);
                if to.write_all(&passed).and_then(|()| to.flush()).is_err() {
                    break;
                }
                consumed.fetch_add(read.try_into().unwrap_or(u64::MAX), Ordering::Release);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// Waits until `announced` bytes were passed on, as long as more keep arriving.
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
        thread::sleep(DRAIN_POLL);
    }
}

/// Passes hook reports on, one at a time and at a bounded rate.
fn forward_hooks(hooks: &UnixListener, socket: &Path) {
    if hooks.set_nonblocking(false).is_err() {
        return;
    }
    let mut allowed = HOOK_BURST;
    let mut refilled = Instant::now();
    loop {
        let Ok((guest, _)) = hooks.accept() else {
            return;
        };
        let elapsed = u32::try_from(refilled.elapsed().as_secs()).unwrap_or(u32::MAX);
        if elapsed > 0 {
            allowed = allowed
                .saturating_add(elapsed.saturating_mul(HOOKS_PER_SECOND))
                .min(HOOK_BURST);
            refilled = Instant::now();
        }
        if allowed == 0 {
            continue;
        }
        allowed -= 1;
        // A refused or failed report ends its connection and nothing else.
        let _ = forward_hook(guest, socket);
    }
}

/// Passes one report on: a single line holding a JSON object, and the answer.
fn forward_hook(mut guest: UnixStream, socket: &Path) -> io::Result<()> {
    guest.set_read_timeout(Some(HOOK_DEADLINE))?;
    guest.set_write_timeout(Some(HOOK_DEADLINE))?;
    let report = bounded_line(&guest)?;
    let object =
        serde_json::from_slice::<serde_json::Value>(&report).is_ok_and(|value| value.is_object());
    if !object || !report.starts_with(b"{") {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no hook report"));
    }
    let mut worker = UnixStream::connect(socket)?;
    worker.set_read_timeout(Some(HOOK_DEADLINE))?;
    worker.set_write_timeout(Some(HOOK_DEADLINE))?;
    worker.write_all(&report)?;
    let answer = bounded_line(&worker)?;
    guest.write_all(&answer)
}

/// Reads one line with its newline, of at most [`MAX_HOOK_BYTES`].
fn bounded_line(from: &UnixStream) -> io::Result<Vec<u8>> {
    let limit = u64::try_from(MAX_HOOK_BYTES).unwrap_or(u64::MAX);
    let mut line = Vec::new();
    BufReader::new(from.take(limit)).read_until(b'\n', &mut line)?;
    if line.ends_with(b"\n") {
        Ok(line)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "an unfinished or overlong line",
        ))
    }
}
