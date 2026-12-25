//! A fixed upstream origin that accepts only allowed addresses and one
//! allowlisted credential.
//!
//! For API keys and Claude subscriptions the address class and route are
//! checked before connecting and again before the first byte. A gateway login
//! resolves its origin name on every connection and connects only to an
//! address the owner confirmed in the login file. The credential is injected
//! here and is never logged or rendered by [`Debug`].

// Rust guideline compliant 2026-12-22

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs as _};
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "stand-in-origins")]
use rustls::pki_types::CertificateDer;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{
    AuthHeader, Grant, LoginError, LoginFile, Protocol, RouteMatcher, SandboxSecret, Source,
};

/// How long opening one TCP connection may take.
pub const CONNECT_DEADLINE: Duration = Duration::from_secs(10);
/// Port a login origin speaks HTTPS on.
pub const HTTPS_PORT: u16 = 443;
/// The origin scheme a login has to use.
const HTTPS_SCHEME: &str = "https://";

/// The configuration of one login proxy role.
#[derive(Clone, Debug)]
pub struct Config {
    /// Credential source of the login.
    pub source: Source,
    /// Wire protocol of the login.
    pub protocol: Protocol,
    /// Resolved grant: origin, base path, route allowlist, credential.
    pub grant: Grant,
    /// Test-only stand-in origin, available with `stand-in-origins`.
    #[cfg(feature = "stand-in-origins")]
    pub test_origin: Option<String>,
    /// Test-only stand-in CA, available with `stand-in-origins`.
    #[cfg(feature = "stand-in-origins")]
    pub test_ca: Option<String>,
}

impl Config {
    /// Builds the proxy configuration from a validated login file.
    ///
    /// # Errors
    ///
    /// Returns the login error when the file is invalid or has no secret.
    pub fn from_login(file: &LoginFile) -> Result<Self, LoginError> {
        Ok(Self {
            source: file.source,
            protocol: file.protocol,
            grant: file.grant()?,
            #[cfg(feature = "stand-in-origins")]
            test_origin: file.test_origin.clone(),
            #[cfg(feature = "stand-in-origins")]
            test_ca: file.test_ca.clone(),
        })
    }

    /// Builds the proxy configuration from a verified file and a credential
    /// obtained outside the file, as for a Claude subscription handover.
    ///
    /// # Errors
    ///
    /// Returns the login error when the file is invalid.
    pub fn from_login_with_credential(
        file: &LoginFile,
        credential: SandboxSecret,
    ) -> Result<Self, LoginError> {
        file.validate()?;
        Ok(Self {
            source: file.source,
            protocol: file.protocol,
            grant: Grant {
                origin: file.origin.clone(),
                base_path: file.base_path.clone(),
                routes: file.route_matcher()?,
                credential,
                addresses: file.addresses.clone(),
            },
            #[cfg(feature = "stand-in-origins")]
            test_origin: file.test_origin.clone(),
            #[cfg(feature = "stand-in-origins")]
            test_ca: file.test_ca.clone(),
        })
    }
}

/// Wire form of [`Config`] for the supervisor-to-role hand-over.
///
/// The compiled route allowlist carries `&'static str` templates, so it is not
/// serialized directly: the source, protocol and credential header selection
/// rebuild it exactly.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConfigWire {
    source: Source,
    protocol: Protocol,
    origin: String,
    base_path: String,
    addresses: Vec<IpAddr>,
    credential: SandboxSecret,
    bearer: bool,
    #[cfg(feature = "stand-in-origins")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_origin: Option<String>,
    #[cfg(feature = "stand-in-origins")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_ca: Option<String>,
}

impl Serialize for Config {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let default_header = AuthHeader::Default.header_name(self.source, self.protocol);
        ConfigWire {
            source: self.source,
            protocol: self.protocol,
            origin: self.grant.origin.clone(),
            base_path: self.grant.base_path.clone(),
            addresses: self.grant.addresses.clone(),
            credential: self.grant.credential.clone(),
            bearer: self.grant.routes.credential_header() != default_header,
            #[cfg(feature = "stand-in-origins")]
            test_origin: self.test_origin.clone(),
            #[cfg(feature = "stand-in-origins")]
            test_ca: self.test_ca.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Config {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ConfigWire::deserialize(deserializer)?;
        let auth = if wire.bearer {
            AuthHeader::Bearer
        } else {
            AuthHeader::Default
        };
        let routes =
            RouteMatcher::compile(wire.source, wire.protocol, auth).map_err(D::Error::custom)?;
        Ok(Self {
            source: wire.source,
            protocol: wire.protocol,
            grant: Grant {
                origin: wire.origin,
                base_path: wire.base_path,
                routes,
                credential: wire.credential,
                addresses: wire.addresses,
            },
            #[cfg(feature = "stand-in-origins")]
            test_origin: wire.test_origin,
            #[cfg(feature = "stand-in-origins")]
            test_ca: wire.test_ca,
        })
    }
}

/// One TLS connection to an allowed address of a login's origin.
pub struct Connection {
    stream: StreamOwned<ClientConnection, TcpStream>,
}

impl Connection {
    /// Sets the read and write timeouts of the underlying socket.
    ///
    /// # Errors
    ///
    /// Returns the socket error of the timeout option.
    pub fn set_timeouts(&self, read: Option<Duration>, write: Option<Duration>) -> io::Result<()> {
        self.stream.sock.set_read_timeout(read)?;
        self.stream.sock.set_write_timeout(write)
    }

    /// Shuts the connection down at once.
    pub fn shutdown(&self) {
        let _ = self.stream.sock.shutdown(std::net::Shutdown::Both);
    }

    /// Sends a TLS close notification and shuts the connection down.
    pub fn close(&mut self) {
        self.stream.conn.send_close_notify();
        let _ = self.stream.flush();
        let _ = self.stream.sock.shutdown(std::net::Shutdown::Both);
    }
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection").finish_non_exhaustive()
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// An upstream target built from one [`Config`].
///
/// The origin is fixed at construction: it is always `https://`, no redirect
/// is followed and the credential is held in a redacted type.
#[derive(Clone)]
pub struct Upstream {
    source: Source,
    protocol: Protocol,
    credential_header: &'static str,
    host: String,
    port: u16,
    base_path: String,
    routes: RouteMatcher,
    /// The addresses the owner confirmed when it created the login.
    addresses: Vec<IpAddr>,
    credential: Option<SandboxSecret>,
    tls: Arc<ClientConfig>,
    /// Whether this upstream reaches a test-only stand-in origin.
    #[cfg(feature = "stand-in-origins")]
    stand_in: bool,
}

impl fmt::Debug for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upstream")
            .field("source", &self.source)
            .field("protocol", &self.protocol)
            .field("credential_header", &self.credential_header)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("addresses", &self.addresses)
            .field("credential", &REDACTED)
            .finish_non_exhaustive()
    }
}

/// Placeholder rendered instead of a credential in `Debug` output.
const REDACTED: &str = "<redacted>";

/// Marker string compiled only into builds that allow stand-in origins.
///
/// The release build check looks for this marker to prove the shipped program
/// carries no test-only origin override.
#[cfg(feature = "stand-in-origins")]
pub const STAND_IN_ORIGINS_MARKER: &str = "pohunek-stand-in-origins";

impl Upstream {
    /// Builds an upstream target from one proxy configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the effective origin is not a bare `https://`
    /// origin or the stand-in CA is not a PEM certificate.
    pub fn new(config: &Config) -> Result<Self, String> {
        let (origin, tls) = Self::effective_origin(config)?;
        let (host, port) = parse_origin(&origin)?;
        Ok(Self {
            source: config.source,
            protocol: config.protocol,
            credential_header: config.grant.routes.credential_header(),
            host,
            port,
            base_path: config.grant.base_path.clone(),
            routes: config.grant.routes.clone(),
            addresses: config.grant.addresses.clone(),
            credential: Some(config.grant.credential.clone()),
            tls: Arc::new(tls),
            #[cfg(feature = "stand-in-origins")]
            stand_in: config.test_origin.is_some() && config.test_ca.is_some(),
        })
    }

    #[cfg(feature = "stand-in-origins")]
    fn effective_origin(config: &Config) -> Result<(String, ClientConfig), String> {
        match (&config.test_origin, &config.test_ca) {
            (Some(origin), Some(ca)) => Ok((origin.clone(), tls_config(stand_in_roots(ca)?))),
            _ => Ok((config.grant.origin.clone(), tls_config(production_roots()))),
        }
    }

    #[cfg(not(feature = "stand-in-origins"))]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature of the variant that knows no stand-in origin"
    )]
    fn effective_origin(config: &Config) -> Result<(String, ClientConfig), String> {
        Ok((config.grant.origin.clone(), tls_config(production_roots())))
    }

    /// The upstream origin host.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The upstream origin port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The credential source.
    #[must_use]
    pub fn source(&self) -> Source {
        self.source
    }

    /// The credential header name to inject upstream.
    #[must_use]
    pub fn credential_header(&self) -> &'static str {
        self.credential_header
    }

    /// The compiled route allowlist of this login.
    #[must_use]
    pub fn routes(&self) -> &RouteMatcher {
        &self.routes
    }

    /// The credential value, redacted in every `Debug` rendering.
    #[must_use]
    pub fn credential(&self) -> Option<&SandboxSecret> {
        self.credential.as_ref()
    }

    /// The addresses the owner confirmed for this login.
    #[must_use]
    pub fn addresses(&self) -> &[IpAddr] {
        &self.addresses
    }

    /// Replaces the credential after a renewal, or clears it on token drop.
    pub fn set_credential(&mut self, credential: Option<SandboxSecret>) {
        self.credential = credential;
    }

    /// Whether this login is a Claude subscription that may renew on 401.
    #[must_use]
    pub fn renews_on_401(&self) -> bool {
        self.source == Source::ClaudeSubscription
    }

    /// Maps a guest request target to the upstream path.
    ///
    /// A login with a base path replaces the protocol's guest prefix (`/v1` or
    /// `/v1beta`) with that base path; an empty base path keeps the guest
    /// target unchanged.
    #[must_use]
    pub fn upstream_target(&self, target: &str) -> String {
        if self.base_path.is_empty() {
            return target.to_owned();
        }
        let prefix = self.protocol.guest_prefix();
        let rest = target.strip_prefix(prefix).unwrap_or(target);
        let base = self.base_path.trim_end_matches('/');
        if rest.starts_with('/') {
            format!("{base}{rest}")
        } else {
            format!("{base}/{rest}")
        }
    }

    /// The candidate addresses one connection may try.
    fn candidates(&self) -> Result<Vec<IpAddr>, String> {
        if self.source == Source::Gateway {
            let resolved: Vec<IpAddr> = (self.host.as_str(), self.port)
                .to_socket_addrs()
                .map_err(|error| format!("gateway origin resolution failed: {error}"))?
                .map(|address| address.ip().to_canonical())
                .filter(|address| self.addresses.contains(address))
                .collect();
            if resolved.is_empty() {
                return Err("no confirmed address for the gateway origin".to_owned());
            }
            return Ok(resolved);
        }
        // API keys and subscriptions are fixed to the addresses the owner
        // confirmed for the login; no DNS answer can widen that set.
        let mut allowed = Vec::new();
        let mut refusal = None;
        for address in &self.addresses {
            match self.check_permitted(*address) {
                Ok(()) => allowed.push(*address),
                Err(error) => refusal = Some(error),
            }
        }
        if allowed.is_empty() {
            return Err(refusal.unwrap_or_else(|| "no allowed address".to_owned()));
        }
        Ok(allowed)
    }

    /// Verifies one address is permitted for this login right now.
    fn check_permitted(&self, address: IpAddr) -> Result<(), String> {
        if self.source == Source::Gateway {
            if !self.addresses.contains(&address) {
                return Err("gateway address is not confirmed".to_owned());
            }
            return Ok(());
        }
        #[cfg(feature = "stand-in-origins")]
        if self.stand_in && self.addresses.contains(&address) {
            // A test-only stand-in origin lives on loopback behind a throwaway
            // CA; it is reachable only when the owner confirmed its address.
            return Ok(());
        }
        crate::egress::check_class(address)
            .map_err(|refusal| format!("upstream address refused: {refusal}"))?;
        crate::egress::check_route(address)
            .map_err(|refusal| format!("upstream route refused: {refusal}"))?;
        Ok(())
    }

    /// Opens a TLS connection to one allowed address of the origin.
    ///
    /// # Errors
    ///
    /// Returns an error when no allowed address is reachable, the address class
    /// or route is refused, the gateway address is unconfirmed or TLS fails.
    pub fn connect(&self) -> Result<Connection, String> {
        let candidates = self.candidates()?;
        let server_name = ServerName::try_from(self.host.clone())
            .map_err(|error| format!("invalid upstream hostname: {error}"))?;
        let mut last_error = String::from("no upstream address answered");
        for address in candidates {
            let socket = SocketAddr::new(address, self.port);
            let Ok(stream) = TcpStream::connect_timeout(&socket, CONNECT_DEADLINE) else {
                continue;
            };
            // Asked again right before the handshake, so the routes may not
            // have changed while the connection was being made.
            if let Err(error) = self.check_permitted(address) {
                last_error = error;
                continue;
            }
            let connection = ClientConnection::new(Arc::clone(&self.tls), server_name.clone())
                .map_err(|error| format!("TLS setup failed: {error}"))?;
            let mut tls = StreamOwned::new(connection, stream);
            // The TLS handshake happens on the first write; force it here so
            // an unreachable address fails before the request is sent.
            if let Err(error) = tls.conn.complete_io(&mut tls.sock) {
                last_error = format!("TLS handshake failed: {error}");
                continue;
            }
            return Ok(Connection { stream: tls });
        }
        Err(last_error)
    }

    /// Builds the request head sent to the upstream origin.
    ///
    /// The real credential header replaces any guest-supplied one. `Host`,
    /// `Accept-Encoding: identity` and exact `Content-Length` framing are set
    /// here; the forwarded guest headers are appended after them.
    #[must_use]
    pub fn request_head(
        &self,
        method: &str,
        target: &str,
        forwarded_headers: &[(String, String)],
        content_length: Option<u64>,
    ) -> Vec<u8> {
        self.request_head_inner(method, target, forwarded_headers, content_length, true)
    }

    /// Builds the request head without any credential header.
    ///
    /// Used by the `--no-key` gateway mode, where the role adds no credential
    /// and the answer scan stays off.
    #[must_use]
    pub fn request_head_without_credential(
        &self,
        method: &str,
        target: &str,
        forwarded_headers: &[(String, String)],
        content_length: Option<u64>,
    ) -> Vec<u8> {
        self.request_head_inner(method, target, forwarded_headers, content_length, false)
    }

    fn request_head_inner(
        &self,
        method: &str,
        target: &str,
        forwarded_headers: &[(String, String)],
        content_length: Option<u64>,
        inject_credential: bool,
    ) -> Vec<u8> {
        let mut head = Vec::new();
        head.extend_from_slice(method.as_bytes());
        head.push(b' ');
        head.extend_from_slice(self.upstream_target(target).as_bytes());
        head.extend_from_slice(b" HTTP/1.1\r\nHost: ");
        head.extend_from_slice(self.host.as_bytes());
        if self.port != HTTPS_PORT {
            head.extend_from_slice(b":");
            head.extend_from_slice(self.port.to_string().as_bytes());
        }
        head.extend_from_slice(b"\r\n");
        if let Some(credential) = self.credential.as_ref().filter(|_| inject_credential) {
            head.extend_from_slice(self.credential_header.as_bytes());
            head.extend_from_slice(b": ");
            if self.credential_header == "authorization" {
                head.extend_from_slice(b"Bearer ");
            }
            head.extend_from_slice(credential.expose_secret().as_bytes());
            head.extend_from_slice(b"\r\n");
        }
        head.extend_from_slice(b"Accept-Encoding: identity\r\n");
        if let Some(length) = content_length {
            head.extend_from_slice(b"Content-Length: ");
            head.extend_from_slice(length.to_string().as_bytes());
            head.extend_from_slice(b"\r\n");
        }
        for (name, value) in forwarded_headers {
            head.extend_from_slice(name.as_bytes());
            head.extend_from_slice(b": ");
            head.extend_from_slice(value.as_bytes());
            head.extend_from_slice(b"\r\n");
        }
        head.extend_from_slice(b"\r\n");
        head
    }
}

fn production_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

/// The stand-in CA handed to a test login.
///
/// Only compiled with `stand-in-origins`.
#[cfg(feature = "stand-in-origins")]
fn stand_in_roots(ca: &str) -> Result<RootCertStore, String> {
    use rustls::pki_types::pem::PemObject as _;

    let certificate = CertificateDer::from_pem_slice(ca.as_bytes()).map_err(|error| {
        format!("{STAND_IN_ORIGINS_MARKER}: invalid stand-in CA certificate: {error}")
    })?;
    let mut roots = RootCertStore::empty();
    roots.add(certificate).map_err(|error| {
        format!("{STAND_IN_ORIGINS_MARKER}: invalid stand-in CA certificate: {error}")
    })?;
    Ok(roots)
}

fn tls_config(roots: RootCertStore) -> ClientConfig {
    ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// Parses a bare `https://host[:port]` origin, refusing any path, query or
/// scheme other than HTTPS.
fn parse_origin(origin: &str) -> Result<(String, u16), String> {
    let rest = origin
        .strip_prefix(HTTPS_SCHEME)
        .ok_or_else(|| "login origin must be an https origin".to_owned())?;
    if rest.is_empty() || rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return Err("login origin must be a bare https origin".to_owned());
    }
    if let Some(bracketed) = rest.strip_prefix('[') {
        let Some((host, tail)) = bracketed.split_once(']') else {
            return Err("login origin has an unterminated IPv6 literal".to_owned());
        };
        let port = match tail {
            "" => HTTPS_PORT,
            _ => parse_port(tail.strip_prefix(':').unwrap_or_default())?,
        };
        return Ok((format!("[{host}]"), port));
    }
    match rest.rsplit_once(':') {
        Some((host, port)) => Ok((host.to_owned(), parse_port(port)?)),
        None => Ok((rest.to_owned(), HTTPS_PORT)),
    }
}

fn parse_port(port: &str) -> Result<u16, String> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("login origin port is invalid".to_owned());
    }
    port.parse::<u16>()
        .map_err(|_overflow| "login origin port is invalid".to_owned())
}
