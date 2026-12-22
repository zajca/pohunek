//! The serving loop of the egress process.

use std::io::{self, BufRead as _, BufReader, Read, Write as _};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::{Policy, Request, MAX_REQUEST_BYTES};
use crate::deadline::Deadlined;

/// Connections served at once; further ones are closed.
const MAX_CONNECTIONS: usize = 128;
/// How long the guest may take for its request.
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);
/// How long connecting to one address may take.
const CONNECT_DEADLINE: Duration = Duration::from_secs(10);
/// The answers to a request.
const ACCEPTED: &[u8] = b"+";
const REFUSED: &[u8] = b"-";

/// Takes the guest port's listener from standard input, restricts its sockets
/// and serves until the process is ended.
///
/// # Errors
///
/// Returns the error of the hand-over, the filter or the listener.
pub fn serve(policy: &Policy) -> io::Result<()> {
    let listener = crate::handoff::receive(io::stdin(), 1)?
        .pop()
        .ok_or_else(|| io::Error::other("no listener was handed over"))?;
    let listener = UnixListener::from(listener);
    listener.set_nonblocking(false)?;
    // Before the first thread, so every thread has the filter.
    super::restrict_sockets()?;
    let policy = Arc::new(policy.clone());
    let open = Arc::new(AtomicUsize::new(0));
    loop {
        let (guest, _) = listener.accept()?;
        if open.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
            open.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let (policy, open) = (Arc::clone(&policy), Arc::clone(&open));
        thread::spawn(move || {
            // A failed request ends its own connection and nothing else.
            let _ = handle(&policy, guest);
            open.fetch_sub(1, Ordering::AcqRel);
        });
    }
}

fn handle(policy: &Policy, mut guest: UnixStream) -> io::Result<()> {
    let request = read_request(Deadlined::new(&guest, Instant::now() + REQUEST_DEADLINE))?;
    match request {
        Request::Resolve { name } => {
            let answer = if super::resolve(policy, &name).is_ok() {
                ACCEPTED
            } else {
                REFUSED
            };
            guest.write_all(answer)
        }
        Request::Connect { host, port } => {
            let Some(remote) = connect(policy, &host, port) else {
                return guest.write_all(REFUSED);
            };
            guest.set_read_timeout(None)?;
            guest.write_all(ACCEPTED)?;
            relay(&guest, &remote)
        }
    }
}

/// One line of at most [`MAX_REQUEST_BYTES`], read byte for byte so that
/// nothing of what follows it is consumed.
fn read_request(guest: impl Read) -> io::Result<Request> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "no request");
    let limit = u64::try_from(MAX_REQUEST_BYTES).unwrap_or(u64::MAX);
    let mut line = Vec::new();
    BufReader::with_capacity(1, guest.take(limit)).read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") {
        return Err(invalid());
    }
    serde_json::from_slice(&line).map_err(|_malformed| invalid())
}

/// A connection to an address the policy allows, or `None`.
fn connect(policy: &Policy, host: &str, port: u16) -> Option<TcpStream> {
    let addresses: Vec<SocketAddr> = super::decide(policy, host, port).ok()?;
    addresses.iter().find_map(|address| {
        let remote = TcpStream::connect_timeout(address, CONNECT_DEADLINE).ok()?;
        // Asked again before the first byte: the routes may have changed while
        // the connection was made.
        super::check_route(address.ip()).ok()?;
        Some(remote)
    })
}

/// Carries bytes both ways until both sides have ended.
fn relay(guest: &UnixStream, remote: &TcpStream) -> io::Result<()> {
    let (mut from_guest, mut to_remote) = (guest.try_clone()?, remote.try_clone()?);
    let upload = thread::spawn(move || {
        let _ = io::copy(&mut from_guest, &mut to_remote);
        let _ = to_remote.shutdown(Shutdown::Write);
    });
    let (mut from_remote, mut to_guest) = (remote.try_clone()?, guest.try_clone()?);
    let _ = io::copy(&mut from_remote, &mut to_guest);
    let _ = to_guest.shutdown(Shutdown::Write);
    let _ = upload.join();
    Ok(())
}
