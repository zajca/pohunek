//! The guest's login forwarder: a local TCP listener the program reaches, and
//! every accepted connection is carried to the host's login service over vsock.
//!
//! Nothing listens on the login port here: each connection opens the host's
//! login port, and the two streams are copied both ways.

use std::fs;
use std::io::{self, copy as io_copy};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::thread;

use pohunek_sandbox::VsockPort;

/// Where the guest listens for login connections.
const LOGIN_LISTEN: u16 = 15_002;

fn run(program: &str, arguments: &[&str]) -> io::Result<()> {
    let status = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{program} {arguments:?}: {status}"
        )))
    }
}

/// Listens on the guest's loopback for login connections and carries each to
/// the host's login service.
pub(crate) fn start(dial: fn(VsockPort) -> io::Result<fs::File>) -> io::Result<()> {
    run("/usr/sbin/ip", &["link", "set", "lo", "up"])?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, LOGIN_LISTEN))?;
    thread::spawn(move || {
        for connection in listener.incoming() {
            let Ok(connection) = connection else {
                break;
            };
            // A connection that cannot be carried is closed, which the program
            // sees.
            thread::spawn(move || carry(connection, dial));
        }
    });
    Ok(())
}

/// Opens the host's login port and carries one accepted connection to it.
fn carry(local: TcpStream, dial: fn(VsockPort) -> io::Result<fs::File>) -> io::Result<()> {
    let host = dial(VsockPort::Login)?;
    forward(local, host)
}

/// Copies `local` to `host` and back, ending each direction as its source ends.
fn forward(local: TcpStream, mut host: fs::File) -> io::Result<()> {
    let (mut from_local, mut to_host) = (local.try_clone()?, host.try_clone()?);
    let upload = thread::spawn(move || {
        let _ = io_copy(&mut from_local, &mut to_host);
        let _ = shutdown(&to_host);
    });
    let mut to_local = local;
    let _ = io_copy(&mut host, &mut to_local);
    let _ = to_local.shutdown(Shutdown::Write);
    let _ = upload.join();
    Ok(())
}

/// Tells the peer of `stream` that nothing more is written to it.
fn shutdown(stream: &fs::File) -> io::Result<()> {
    nix::sys::socket::shutdown(
        std::os::fd::AsRawFd::as_raw_fd(stream),
        nix::sys::socket::Shutdown::Write,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    #[test]
    fn a_connection_is_copied_both_ways() {
        let host_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("host listener");
        let host_address = host_listener.local_addr().expect("host address");
        let mut host_client = TcpStream::connect(host_address).expect("host client");
        let host_server = host_listener.accept().expect("host accept").0;
        let host_file = fs::File::from(std::os::fd::OwnedFd::from(host_server));

        let local_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("local listener");
        let local_address = local_listener.local_addr().expect("local address");
        let mut local_client = TcpStream::connect(local_address).expect("local client");
        let local_server = local_listener.accept().expect("local accept").0;

        let forwarding = thread::spawn(move || forward(local_server, host_file));

        local_client.write_all(b"to host").expect("write local");
        let mut seen_by_host = [0; 7];
        host_client
            .read_exact(&mut seen_by_host)
            .expect("read host");
        assert_eq!(&seen_by_host, b"to host");

        host_client.write_all(b"to local").expect("write host");
        let mut seen_by_local = [0; 8];
        local_client
            .read_exact(&mut seen_by_local)
            .expect("read local");
        assert_eq!(&seen_by_local, b"to local");

        drop(local_client);
        drop(host_client);
        forwarding
            .join()
            .expect("forward thread")
            .expect("forward succeeded");
    }
}
