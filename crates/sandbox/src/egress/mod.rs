//! `egress`: the host process through which a guest reaches the public
//! internet.
//!
//! It accepts strictly written names and addresses, resolves a name itself,
//! judges the resolved address by its class and by the route the kernel would
//! use, and connects to exactly that address.

mod refused;
pub(crate) mod resolver;
#[cfg(target_os = "linux")]
mod route;
#[cfg(target_os = "linux")]
mod seccomp;
mod serve;
#[cfg(target_os = "linux")]
mod server;

use std::fmt;
#[cfg(target_os = "linux")]
use std::net::SocketAddr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs as _};

use serde::{Deserialize, Serialize};

pub(crate) use refused::{Refused, MAX_REFUSED_LINE_BYTES};

#[cfg(target_os = "linux")]
pub use route::check_route;
#[cfg(target_os = "linux")]
pub use seccomp::restrict_sockets;
pub use serve::{hand_over, jail, Request, MAX_REQUEST_BYTES};
#[cfg(target_os = "linux")]
pub use server::serve;

/// Egress needs the kernel's route lookup and its socket filter.
///
/// # Errors
///
/// Always returns `Unsupported`.
#[cfg(not(target_os = "linux"))]
pub fn serve(_policy: &Policy) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Ports a session reaches unless the plan names others.
pub const WEB_PORTS: [u16; 2] = [80, 443];
/// Longest DNS name.
const MAX_NAME_BYTES: usize = 253;
/// Longest label of a DNS name.
const MAX_LABEL_BYTES: usize = 63;

/// What a session may reach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Destination ports.
    pub ports: Vec<u16>,
    /// When set, only these names.
    pub names: Option<Vec<String>>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            ports: WEB_PORTS.to_vec(),
            names: None,
        }
    }
}

/// Why a destination is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The port is not one of the policy's.
    Port(u16),
    /// Neither a name nor an address written the one way that is accepted.
    Malformed,
    /// The policy lists names and this is none of them.
    NotListed,
    /// The name has no address.
    Unresolved,
    /// The address belongs to a range that is not the public internet.
    Class(&'static str),
    /// The kernel would not send to it through a default route.
    Route(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Port(port) => write!(f, "port {port} is not open"),
            Self::Malformed => f.write_str("not a name or an address"),
            Self::NotListed => f.write_str("the name is not listed"),
            Self::Unresolved => f.write_str("the name does not resolve"),
            Self::Class(class) => write!(f, "{class} addresses are refused"),
            Self::Route(reason) => f.write_str(reason),
        }
    }
}

/// The addresses of `host` that may be connected to on `port`, never empty.
///
/// A name with several addresses keeps those that pass; it is refused when none
/// does.
///
/// # Errors
///
/// Returns the [`Refusal`] of the port, the name or the last address.
#[cfg(target_os = "linux")]
pub fn decide(policy: &Policy, host: &str, port: u16) -> Result<Vec<SocketAddr>, Refusal> {
    if !policy.ports.contains(&port) {
        return Err(Refusal::Port(port));
    }
    let resolved = resolve(policy, host)?;
    let mut refusal = Refusal::Unresolved;
    let mut allowed = Vec::new();
    for address in resolved {
        match check_class(address).and_then(|()| check_route(address)) {
            Ok(()) => allowed.push(SocketAddr::new(address, port)),
            Err(refused) => refusal = refused,
        }
    }
    if allowed.is_empty() {
        Err(refusal)
    } else {
        Ok(allowed)
    }
}

/// The addresses `host` names, before any of them is judged.
///
/// # Errors
///
/// Returns [`Refusal::Malformed`], [`Refusal::NotListed`] or
/// [`Refusal::Unresolved`].
pub fn resolve(policy: &Policy, host: &str) -> Result<Vec<IpAddr>, Refusal> {
    let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if let Some(names) = &policy.names {
        if !names
            .iter()
            .any(|listed| listed.eq_ignore_ascii_case(&name))
        {
            return Err(Refusal::NotListed);
        }
    }
    // Only the canonical written form is an address: a C library also reads
    // `127.1` and `0x7f000001`, which would pass as names.
    if let Ok(address) = host.parse::<IpAddr>() {
        return Ok(vec![address.to_canonical()]);
    }
    if !is_name(&name) {
        return Err(Refusal::Malformed);
    }
    // The final dot keeps the resolver from appending search domains.
    let resolved: Vec<IpAddr> = (format!("{name}."), 0)
        .to_socket_addrs()
        .map_err(|_unresolved| Refusal::Unresolved)?
        // An IPv4 address written as IPv6 is sent over IPv4, so it is judged
        // and connected to as IPv4.
        .map(|address| address.ip().to_canonical())
        .collect();
    if resolved.is_empty() {
        Err(Refusal::Unresolved)
    } else {
        Ok(resolved)
    }
}

/// A name of at least two labels whose last one does not start with a digit,
/// so no form of an address is one.
fn is_name(name: &str) -> bool {
    let label = |label: &str| {
        !label.is_empty()
            && label.len() <= MAX_LABEL_BYTES
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    };
    name.len() <= MAX_NAME_BYTES
        && name.split('.').count() >= 2
        && name.split('.').all(label)
        && name
            .rsplit('.')
            .next()
            .is_some_and(|last| last.starts_with(|first: char| first.is_ascii_alphabetic()))
}

/// Requires an address of the public internet, after unwrapping the IPv6 forms
/// that carry an IPv4 address.
///
/// # Errors
///
/// Returns [`Refusal::Class`] with the range's kind.
pub fn check_class(address: IpAddr) -> Result<(), Refusal> {
    match address {
        IpAddr::V4(address) => check_v4(address),
        IpAddr::V6(address) => check_v6(address),
    }
}

/// Ranges of IPv4 that are not the public internet.
const REFUSED_V4: [(Ipv4Addr, u32, &str); 15] = [
    (Ipv4Addr::UNSPECIFIED, 8, "unspecified"),
    (Ipv4Addr::new(10, 0, 0, 0), 8, "private"),
    (Ipv4Addr::new(100, 64, 0, 0), 10, "carrier-grade NAT"),
    (Ipv4Addr::new(127, 0, 0, 0), 8, "loopback"),
    (Ipv4Addr::new(169, 254, 0, 0), 16, "link-local"),
    (Ipv4Addr::new(172, 16, 0, 0), 12, "private"),
    (Ipv4Addr::new(192, 0, 0, 0), 24, "reserved"),
    (Ipv4Addr::new(192, 0, 2, 0), 24, "documentation"),
    (Ipv4Addr::new(192, 88, 99, 0), 24, "reserved"),
    (Ipv4Addr::new(192, 168, 0, 0), 16, "private"),
    (Ipv4Addr::new(198, 18, 0, 0), 15, "benchmarking"),
    (Ipv4Addr::new(198, 51, 100, 0), 24, "documentation"),
    (Ipv4Addr::new(203, 0, 113, 0), 24, "documentation"),
    (Ipv4Addr::new(224, 0, 0, 0), 4, "multicast"),
    (Ipv4Addr::new(240, 0, 0, 0), 4, "reserved"),
];

fn check_v4(address: Ipv4Addr) -> Result<(), Refusal> {
    REFUSED_V4
        .iter()
        .find(|(base, length, _)| {
            let mask = u32::MAX << (32 - length);
            u32::from(address) & mask == u32::from(*base) & mask
        })
        .map_or(Ok(()), |(_, _, class)| Err(Refusal::Class(class)))
}

/// Whether the first `length` bits of `address` are those of `base`.
fn within(address: Ipv6Addr, base: [u16; 2], length: u32) -> bool {
    let top = u32::try_from(u128::from(address) >> 96).unwrap_or(u32::MAX);
    let base = (u32::from(base[0]) << 16) | u32::from(base[1]);
    let mask = u32::MAX << (32 - length);
    top & mask == base & mask
}

fn check_v6(address: Ipv6Addr) -> Result<(), Refusal> {
    let segments = address.segments();
    if let Some(mapped) = address.to_ipv4_mapped() {
        return check_v4(mapped);
    }
    // NAT64's well-known prefix carries the IPv4 address at its end.
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let [.., a, b] = segments;
        let [a, b] = [a.to_be_bytes(), b.to_be_bytes()];
        return check_v4(Ipv4Addr::new(a[0], a[1], b[0], b[1]));
    }
    // Everything public lies in 2000::/3.
    if segments[0] & 0xe000 != 0x2000 {
        return Err(Refusal::Class("non-global"));
    }
    for (base, length, class) in [
        // Teredo and the other protocol assignments, 6to4 and documentation.
        ([0x2001, 0], 23, "reserved"),
        ([0x2001, 0x0db8], 32, "documentation"),
        ([0x2002, 0], 16, "6to4"),
        ([0x3fff, 0], 20, "documentation"),
    ] {
        if within(address, base, length) {
            return Err(Refusal::Class(class));
        }
    }
    Ok(())
}
