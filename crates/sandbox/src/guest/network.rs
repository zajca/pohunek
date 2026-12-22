//! The guest's network: there is no card, so every TCP connection and name is
//! carried to the host's egress over vsock.
//!
//! A DNS responder hands out stand-in addresses, a default route on the
//! loopback lets connections to them leave a program's socket, and a packet
//! filter rule sends every one of them to a local listener, which tells the
//! host the name and port.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use nix::sys::socket::{getsockopt, shutdown, sockopt};
use pohunek_sandbox::egress::Request;
use pohunek_sandbox::VsockPort;

/// The guest's own address; the range is reserved for benchmarking.
const GUEST_ADDRESS: &str = "198.18.0.1/15";
/// First stand-in address handed out.
const FIRST_STAND_IN: u32 = u32::from_be_bytes([198, 18, 1, 1]);
/// Where the responder listens.
const RESOLVER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 53);
/// Port of the listener every connection is sent to.
const CAPTURE_PORT: u16 = 15_001;
/// Seconds a stand-in answer may be kept.
const ANSWER_SECONDS: u32 = 60;
/// Bytes of a DNS query over UDP.
const QUERY_BYTES: usize = 512;
/// Queries answered at once; further ones are dropped and asked again by the
/// program's resolver.
const MAX_QUERIES: usize = 32;

/// Names and their stand-in addresses.
#[derive(Debug, Default)]
struct StandIns {
    by_name: HashMap<String, Ipv4Addr>,
    by_address: HashMap<Ipv4Addr, String>,
}

impl StandIns {
    fn address_of(&mut self, name: &str) -> Ipv4Addr {
        if let Some(address) = self.by_name.get(name) {
            return *address;
        }
        let offset = u32::try_from(self.by_name.len()).unwrap_or(u32::MAX);
        let address = Ipv4Addr::from(FIRST_STAND_IN.saturating_add(offset));
        self.by_name.insert(name.to_owned(), address);
        self.by_address.insert(address, name.to_owned());
        address
    }
}

type Names = Arc<Mutex<StandIns>>;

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

/// Sets the guest's network up; it is served until the machine ends.
pub(crate) fn start(dial: fn(VsockPort) -> io::Result<fs::File>) -> io::Result<()> {
    run("/usr/sbin/ip", &["link", "set", "lo", "up"])?;
    run("/usr/sbin/ip", &["addr", "add", GUEST_ADDRESS, "dev", "lo"])?;
    run(
        "/usr/sbin/ip",
        &["route", "add", "default", "dev", "lo", "src", "198.18.0.1"],
    )?;
    let rule = format!(
        "table ip pohunek {{ chain out {{ type nat hook output priority -100; \
         ip daddr 127.0.0.0/8 return; meta l4proto tcp dnat to 127.0.0.1:{CAPTURE_PORT}; }}; }}"
    );
    run("/usr/sbin/nft", &[&rule])?;
    // The image's file may be a link to a resolver that does not run here.
    match fs::remove_file("/etc/resolv.conf") {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    fs::write("/etc/resolv.conf", format!("nameserver {RESOLVER}\n"))?;

    let names = Names::default();
    let queries = Arc::new(UdpSocket::bind((RESOLVER, 53))?);
    let responder = Arc::clone(&names);
    thread::spawn(move || answer_queries(&queries, &responder, dial));
    let captured = TcpListener::bind((Ipv4Addr::LOCALHOST, CAPTURE_PORT))?;
    thread::spawn(move || {
        for connection in captured.incoming() {
            let Ok(connection) = connection else {
                break;
            };
            let names = Arc::clone(&names);
            // A refused or failed connection is closed, which the program
            // sees.
            thread::spawn(move || carry(connection, &names, dial));
        }
    });
    Ok(())
}

/// Sends a request to the host and returns the stream if it was accepted.
fn ask(request: &Request, dial: fn(VsockPort) -> io::Result<fs::File>) -> io::Result<fs::File> {
    let mut host = dial(VsockPort::Net)?;
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    host.write_all(&line)?;
    let mut answer = [0];
    host.read_exact(&mut answer)?;
    if answer == *b"+" {
        Ok(host)
    } else {
        Err(io::Error::from(io::ErrorKind::ConnectionRefused))
    }
}

fn answer_queries(
    queries: &Arc<UdpSocket>,
    names: &Names,
    dial: fn(VsockPort) -> io::Result<fs::File>,
) {
    let mut query = [0; QUERY_BYTES];
    let open = Arc::new(AtomicUsize::new(0));
    while let Ok((read, from)) = queries.recv_from(&mut query) {
        if open.fetch_add(1, Ordering::AcqRel) >= MAX_QUERIES {
            open.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let asked = query[..read].to_vec();
        let (queries, names, open) = (Arc::clone(queries), Arc::clone(names), Arc::clone(&open));
        thread::spawn(move || {
            if let Some(reply) = answer(&asked, &names, dial) {
                // A program that stopped waiting needs no reply.
                let _ = queries.send_to(&reply, from);
            }
            open.fetch_sub(1, Ordering::AcqRel);
        });
    }
}

/// The reply to one query: a stand-in address for an `A` query of a name the
/// host resolves, "no such name" for one it does not, and an empty answer for
/// every other type, so programs never need a real address.
fn answer(
    query: &[u8],
    names: &Names,
    dial: fn(VsockPort) -> io::Result<fs::File>,
) -> Option<Vec<u8>> {
    // One question, after the twelve bytes of the header.
    if query.len() < 17 || query[4..6] != [0, 1] {
        return None;
    }
    let mut at = 12;
    let mut labels = Vec::new();
    loop {
        let length = usize::from(*query.get(at)?);
        if length == 0 {
            break;
        }
        if length > 63 {
            return None;
        }
        labels.push(std::str::from_utf8(query.get(at + 1..at + 1 + length)?).ok()?);
        at += 1 + length;
    }
    let name = labels.join(".").to_ascii_lowercase();
    let question_end = at + 5;
    let kind = u16::from_be_bytes([*query.get(at + 1)?, *query.get(at + 2)?]);
    let mut reply = query.get(..question_end)?.to_vec();
    // A response with recursion available, and no further records.
    reply[2..4].copy_from_slice(&[0x81, 0x80]);
    reply[6..12].fill(0);
    if ask(&Request::Resolve { name: name.clone() }, dial).is_err() {
        // Name error.
        reply[3] = 0x83;
    } else if kind == 1 {
        let address = names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .address_of(&name);
        reply[7] = 1;
        // A pointer to the question's name, type A, class IN.
        reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]);
        reply.extend_from_slice(&ANSWER_SECONDS.to_be_bytes());
        reply.extend_from_slice(&[0, 4]);
        reply.extend_from_slice(&address.octets());
    }
    Some(reply)
}

/// Carries one captured connection to where the program meant it to go.
fn carry(
    connection: TcpStream,
    names: &Names,
    dial: fn(VsockPort) -> io::Result<fs::File>,
) -> io::Result<()> {
    let original = getsockopt(&connection, sockopt::OriginalDst)?;
    let original = SocketAddrV4::new(
        Ipv4Addr::from(u32::from_be(original.sin_addr.s_addr)),
        u16::from_be(original.sin_port),
    );
    let host = names
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .by_address
        .get(original.ip())
        .cloned()
        .unwrap_or_else(|| original.ip().to_string());
    let request = Request::Connect {
        host,
        port: original.port(),
    };
    let mut host = ask(&request, dial)?;

    let (mut from_program, mut to_host) = (connection.try_clone()?, host.try_clone()?);
    let upload = thread::spawn(move || {
        let _ = io::copy(&mut from_program, &mut to_host);
        let _ = shutdown(
            std::os::fd::AsRawFd::as_raw_fd(&to_host),
            nix::sys::socket::Shutdown::Write,
        );
    });
    let mut to_program = connection;
    let _ = io::copy(&mut host, &mut to_program);
    let _ = to_program.shutdown(Shutdown::Write);
    let _ = upload.join();
    Ok(())
}
