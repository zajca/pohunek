//! The route rule: a destination is reached only through a default route.
//!
//! The kernel is asked which route it would use, policy rules included, and
//! which prefix of the table matched. That one question covers the host's own
//! addresses, devices at home with a global address and every split VPN.

use std::io;
use std::net::IpAddr;
use std::os::fd::{AsRawFd as _, OwnedFd};

use nix::sys::socket::{
    recv, send, socket, AddressFamily, MsgFlags, SockFlag, SockProtocol, SockType,
};

use super::Refusal;

/// Netlink message types.
const MESSAGE_ERROR: u16 = 2;
const MESSAGE_DONE: u16 = 3;
const NEW_ROUTE: u16 = 24;
const GET_ROUTE: u16 = 26;
/// Netlink message flags: a request, and a request for the whole table.
const REQUEST: u16 = 1;
const DUMP: u16 = 0x300;
/// Route request flag: report the table's matching prefix.
const FIB_MATCH: u32 = 0x2000;
/// Route attributes.
const DESTINATION: u16 = 1;
const OUTPUT_INTERFACE: u16 = 4;
const GATEWAY: u16 = 5;
const TABLE: u16 = 15;
/// Route type of an ordinary route through an interface.
const UNICAST: u8 = 1;
/// Address families as route messages name them.
const IPV4: u8 = 2;
const IPV6: u8 = 10;
/// Bytes of a netlink header and of a route message.
const HEADER_BYTES: usize = 16;
const ROUTE_BYTES: usize = 12;
/// Room for one datagram of replies.
const REPLY_BYTES: usize = 32 * 1024;

/// The reason for a destination inside a VPN that takes only a part.
const PARTIAL_VPN: &str = "goes into a VPN that covers only part of the internet";

/// The part of a route that the rule reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Route {
    prefix_length: u8,
    kind: u8,
    table: u32,
    destination: Vec<u8>,
    interface: Vec<u8>,
    gateway: Vec<u8>,
}

/// Requires that the kernel would reach `address` through a default route, or
/// through one of two `/1` routes that together are a default route.
///
/// # Errors
///
/// Returns [`Refusal::Route`] for every other route and for a kernel that does
/// not answer.
pub fn check_route(address: IpAddr) -> Result<(), Refusal> {
    let failed = |error: io::Error| Refusal::Route(format!("no route: {error}"));
    let route = lookup(address).map_err(failed)?;
    if route.kind != UNICAST {
        return Err(Refusal::Route(
            "the address belongs to this computer".to_owned(),
        ));
    }
    let half = route.prefix_length == 1 && address.is_ipv4();
    if route.prefix_length == 0 || (half && has_other_half(&route).map_err(failed)?) {
        Ok(())
    } else {
        Err(Refusal::Route(PARTIAL_VPN.to_owned()))
    }
}

/// Whether the other `/1` leaves by the same interface and gateway from the
/// same table. One half alone is a split VPN.
fn has_other_half(route: &Route) -> io::Result<bool> {
    let first = route.destination.first().copied().unwrap_or(0);
    let other = first ^ 0x80;
    // A multipath route names no interface here, and two of them would look
    // alike whatever their paths are.
    if route.interface.is_empty() {
        return Ok(false);
    }
    Ok(dump(IPV4)?.iter().any(|candidate| {
        candidate.prefix_length == 1
            && candidate.kind == UNICAST
            && candidate.destination.first().copied().unwrap_or(0) == other
            && candidate.table == route.table
            && candidate.interface == route.interface
            && candidate.gateway == route.gateway
    }))
}

fn connect() -> io::Result<OwnedFd> {
    Ok(socket(
        AddressFamily::Netlink,
        SockType::Raw,
        SockFlag::SOCK_CLOEXEC,
        SockProtocol::NetlinkRoute,
    )?)
}

/// A netlink request for routes with the given route message and destination.
fn request(flags: u16, family: u8, route_flags: u32, destination: &[u8]) -> Vec<u8> {
    let attribute = if destination.is_empty() {
        0
    } else {
        4 + destination.len()
    };
    let length = HEADER_BYTES + ROUTE_BYTES + attribute;
    let mut message = Vec::with_capacity(length);
    message.extend_from_slice(&u32::try_from(length).unwrap_or(u32::MAX).to_ne_bytes());
    message.extend_from_slice(&GET_ROUTE.to_ne_bytes());
    message.extend_from_slice(&flags.to_ne_bytes());
    // Sequence number and sender; one request per socket needs neither.
    message.extend_from_slice(&[0; 8]);
    let bits = u8::try_from(destination.len() * 8).unwrap_or(u8::MAX);
    // Family, destination and source length, TOS, table, protocol, scope and
    // type.
    message.extend_from_slice(&[family, bits, 0, 0, 0, 0, 0, 0]);
    message.extend_from_slice(&route_flags.to_ne_bytes());
    if attribute > 0 {
        let length = u16::try_from(attribute).unwrap_or(u16::MAX);
        message.extend_from_slice(&length.to_ne_bytes());
        message.extend_from_slice(&DESTINATION.to_ne_bytes());
        message.extend_from_slice(destination);
    }
    message
}

fn lookup(address: IpAddr) -> io::Result<Route> {
    let (family, destination) = match address {
        IpAddr::V4(address) => (IPV4, address.octets().to_vec()),
        IpAddr::V6(address) => (IPV6, address.octets().to_vec()),
    };
    let netlink = connect()?;
    send(
        netlink.as_raw_fd(),
        &request(REQUEST, family, FIB_MATCH, &destination),
        MsgFlags::empty(),
    )?;
    let mut reply = vec![0; REPLY_BYTES];
    let read = recv(netlink.as_raw_fd(), &mut reply, MsgFlags::empty())?;
    parse(&reply[..read])?
        .0
        .into_iter()
        .next()
        .ok_or_else(|| io::Error::other("the kernel named no route"))
}

fn dump(family: u8) -> io::Result<Vec<Route>> {
    let netlink = connect()?;
    send(
        netlink.as_raw_fd(),
        &request(REQUEST | DUMP, family, 0, &[]),
        MsgFlags::empty(),
    )?;
    let mut routes = Vec::new();
    let mut reply = vec![0; REPLY_BYTES];
    loop {
        let read = recv(netlink.as_raw_fd(), &mut reply, MsgFlags::empty())?;
        let (more, done) = parse(&reply[..read])?;
        routes.extend(more);
        if done || read == 0 {
            return Ok(routes);
        }
    }
}

fn number<const BYTES: usize>(bytes: &[u8], at: usize) -> io::Result<[u8; BYTES]> {
    bytes
        .get(at..at + BYTES)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "a short netlink reply"))
}

/// The routes of one datagram, and whether it ended the reply.
fn parse(datagram: &[u8]) -> io::Result<(Vec<Route>, bool)> {
    let mut routes = Vec::new();
    let mut rest = datagram;
    while rest.len() >= HEADER_BYTES {
        let length = usize::try_from(u32::from_ne_bytes(number(rest, 0)?)).unwrap_or(usize::MAX);
        let kind = u16::from_ne_bytes(number(rest, 4)?);
        let body = rest
            .get(HEADER_BYTES..length)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "a cut netlink message"))?;
        match kind {
            MESSAGE_DONE => return Ok((routes, true)),
            MESSAGE_ERROR => {
                let code = i32::from_ne_bytes(number(body, 0)?);
                return Err(io::Error::from_raw_os_error(code.saturating_neg()));
            }
            NEW_ROUTE => routes.push(parse_route(body)?),
            _ => {}
        }
        rest = rest.get(length.next_multiple_of(4)..).unwrap_or_default();
    }
    Ok((routes, false))
}

fn parse_route(body: &[u8]) -> io::Result<Route> {
    let [_, prefix_length, _, _, table, _, _, kind] = number(body, 0)?;
    let mut route = Route {
        prefix_length,
        kind,
        table: u32::from(table),
        ..Route::default()
    };
    let mut rest = body.get(ROUTE_BYTES..).unwrap_or_default();
    while rest.len() >= 4 {
        let length = usize::from(u16::from_ne_bytes(number(rest, 0)?));
        let attribute = u16::from_ne_bytes(number(rest, 2)?);
        let value = rest
            .get(4..length)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "a cut route attribute"))?;
        match attribute {
            DESTINATION => route.destination = value.to_vec(),
            OUTPUT_INTERFACE => route.interface = value.to_vec(),
            GATEWAY => route.gateway = value.to_vec(),
            TABLE => route.table = u32::from_ne_bytes(number(value, 0)?),
            _ => {}
        }
        rest = rest.get(length.next_multiple_of(4)..).unwrap_or_default();
    }
    Ok(route)
}
