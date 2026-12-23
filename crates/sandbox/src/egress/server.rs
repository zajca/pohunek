//! The serving loop of the egress process.

use std::io::{self, BufRead as _, BufReader, Read, Write as _};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::{Policy, Refusal, Refused, Request, MAX_REQUEST_BYTES};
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
/// and serves until the process is ended. What it refuses is reported on
/// standard output.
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
    // A reader that falls behind loses reports and never stalls a connection.
    let _ = rustix::fs::fcntl_setfl(io::stdout(), rustix::fs::OFlags::NONBLOCK);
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
            let resolved = super::resolve(policy, &name);
            // The guest never connects to a name it got no address for. One
            // that has none is answered so inside and needs no report.
            if let Err(refusal @ Refusal::NotListed) = &resolved {
                report(&name, None, refusal);
            }
            guest.write_all(if resolved.is_ok() { ACCEPTED } else { REFUSED })
        }
        Request::Connect { host, port } => {
            let remote = match connect(policy, &host, port) {
                Ok(remote) => remote,
                Err(refusal) => {
                    if let Some(refusal) = refusal {
                        report(&host, Some(port), &refusal);
                    }
                    return guest.write_all(REFUSED);
                }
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

/// Tells the supervisor of a refusal, in one write.
fn report(host: &str, port: Option<u16>, refusal: &Refusal) {
    if let Some(line) = Refused::new(host, port, &refusal.to_string()).line() {
        let _ = rustix::io::write(io::stdout(), &line);
    }
}

/// A connection to an address the policy allows. The error is the policy's
/// refusal, or `None` when an allowed address did not answer.
fn connect(policy: &Policy, host: &str, port: u16) -> Result<TcpStream, Option<Refusal>> {
    let addresses: Vec<SocketAddr> = super::decide(policy, host, port).map_err(Some)?;
    let mut refused = None;
    for address in &addresses {
        let Ok(remote) = TcpStream::connect_timeout(address, CONNECT_DEADLINE) else {
            continue;
        };
        // Asked again before the first byte: the routes may have changed while
        // the connection was made.
        match super::check_route(address.ip()) {
            Ok(()) => return Ok(remote),
            Err(refusal) => refused = Some(refusal),
        }
    }
    Err(refused)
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
