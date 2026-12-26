//! A fixed upstream origin that accepts only allowed addresses and one
//! allowlisted credential.
//!
//! For API keys and Claude subscriptions the origin name is resolved on every
//! connection and the resolved address class and route are checked before
//! connecting and again before the first byte. A gateway login connects only
//! to an address the owner confirmed in the login file, and refuses
//! link-local, multicast and unspecified addresses. The credential is injected
//! here and is never logged or rendered by [`Debug`].

// Rust guideline compliant 2026-12-22

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs as _};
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
/// Port a gateway origin speaks plain HTTP on.
const HTTP_PORT: u16 = 80;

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

/// The transport of one connection to an upstream origin.
enum Transport {
    /// TLS, which every `https` origin speaks.
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    /// Plain TCP, only for a gateway origin with an `http` scheme.
    Plain(TcpStream),
}

/// One connection to an allowed address of a login's origin.
pub struct Connection {
    transport: Transport,
}

impl Connection {
    fn socket(&self) -> &TcpStream {
        match &self.transport {
            Transport::Tls(stream) => &stream.sock,
            Transport::Plain(stream) => stream,
        }
    }

    /// Sets the read and write timeouts of the underlying socket.
    ///
    /// # Errors
    ///
    /// Returns the socket error of the timeout option.
    pub fn set_timeouts(&self, read: Option<Duration>, write: Option<Duration>) -> io::Result<()> {
        self.socket().set_read_timeout(read)?;
        self.socket().set_write_timeout(write)
    }

    /// Shuts the connection down at once.
    pub fn shutdown(&self) {
        let _ = self.socket().shutdown(std::net::Shutdown::Both);
    }

    /// Sends a TLS close notification and shuts the connection down.
    pub fn close(&mut self) {
        if let Transport::Tls(stream) = &mut self.transport {
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
        let _ = self.socket().shutdown(std::net::Shutdown::Both);
    }
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection").finish_non_exhaustive()
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.transport {
            Transport::Tls(stream) => stream.read(buf),
            Transport::Plain(stream) => stream.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.transport {
            Transport::Tls(stream) => stream.write(buf),
            Transport::Plain(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.transport {
            Transport::Tls(stream) => stream.flush(),
            Transport::Plain(stream) => stream.flush(),
        }
    }
}

/// An upstream target built from one [`Config`].
///
/// The origin is fixed at construction: `https://` for every source, or plain
/// `http://` for a gateway; no redirect is followed and the credential is held
/// in a redacted type.
#[derive(Clone)]
pub struct Upstream {
    source: Source,
    protocol: Protocol,
    credential_header: &'static str,
    /// The origin host without IPv6 brackets, for lookup and TLS SNI.
    host: String,
    /// The origin host as the `Host` header spells it, with IPv6 brackets.
    host_header: String,
    port: u16,
    /// Whether the origin speaks TLS.
    https: bool,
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
    /// Returns an error when the effective origin is not a valid origin for
    /// this source, the origin path and the base path disagree, or the
    /// stand-in CA is not a PEM certificate.
    pub fn new(config: &Config) -> Result<Self, String> {
        let (origin, tls) = Self::effective_origin(config)?;
        let parsed = parse_origin(&origin, config.source)?;
        let base_path = merge_base_path(&parsed.path, &config.grant.base_path)?;
        let host_header = if parsed.host.parse::<Ipv6Addr>().is_ok() {
            format!("[{}]", parsed.host)
        } else {
            parsed.host.clone()
        };
        Ok(Self {
            source: config.source,
            protocol: config.protocol,
            credential_header: config.grant.routes.credential_header(),
            host: parsed.host,
            host_header,
            port: parsed.port,
            https: parsed.https,
            base_path,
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

    /// The default port of the origin's scheme.
    const fn default_port(&self) -> u16 {
        if self.https {
            HTTPS_PORT
        } else {
            HTTP_PORT
        }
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
    ///
    /// A gateway connects only to an address the owner confirmed in the login
    /// file. An API key or subscription resolves the origin name again on
    /// every connection, so a provider's DNS change cannot stop the login;
    /// every resolved address is still checked by [`Self::check_permitted`].
    fn candidates(&self) -> Result<Vec<IpAddr>, String> {
        let resolved: Vec<IpAddr> = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|error| format!("upstream origin resolution failed: {error}"))?
            .map(|address| address.ip().to_canonical())
            .collect();
        if self.source == Source::Gateway {
            let confirmed: Vec<IpAddr> = resolved
                .into_iter()
                .filter(|address| self.addresses.contains(address))
                .collect();
            if confirmed.is_empty() {
                return Err("no confirmed address for the gateway origin".to_owned());
            }
            return Ok(confirmed);
        }
        if resolved.is_empty() {
            return Err("upstream origin resolved to no address".to_owned());
        }
        Ok(resolved)
    }

    /// Verifies one address is permitted for this login right now.
    fn check_permitted(&self, address: IpAddr) -> Result<(), String> {
        let address = address.to_canonical();
        if self.source == Source::Gateway {
            if !self.addresses.contains(&address) {
                return Err("gateway address is not confirmed".to_owned());
            }
            return check_gateway_class(address);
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

    /// The TLS server name of the origin, or `None` for a plain-HTTP gateway.
    fn server_name(&self) -> Result<Option<ServerName<'static>>, String> {
        if !self.https {
            return Ok(None);
        }
        ServerName::try_from(self.host.clone())
            .map(Some)
            .map_err(|error| format!("invalid upstream hostname: {error}"))
    }

    /// Wraps one connected socket in its transport.
    fn open_transport(
        &self,
        stream: TcpStream,
        server_name: Option<&ServerName<'static>>,
    ) -> Result<Transport, String> {
        let Some(server_name) = server_name else {
            return Ok(Transport::Plain(stream));
        };
        // The handshake must not hang on an origin that accepts the connection
        // and then says nothing, so the socket timeouts go in before it.
        stream
            .set_read_timeout(Some(CONNECT_DEADLINE))
            .map_err(|error| format!("upstream timeout setup failed: {error}"))?;
        stream
            .set_write_timeout(Some(CONNECT_DEADLINE))
            .map_err(|error| format!("upstream timeout setup failed: {error}"))?;
        let connection = ClientConnection::new(Arc::clone(&self.tls), server_name.clone())
            .map_err(|error| format!("TLS setup failed: {error}"))?;
        let mut tls = StreamOwned::new(connection, stream);
        // The TLS handshake happens on the first write; force it here so an
        // unreachable address fails before the request is sent.
        tls.conn
            .complete_io(&mut tls.sock)
            .map_err(|error| format!("TLS handshake failed: {error}"))?;
        Ok(Transport::Tls(Box::new(tls)))
    }

    /// Opens a connection to one allowed address of the origin.
    ///
    /// # Errors
    ///
    /// Returns an error when no allowed address is reachable, the address class
    /// or route is refused, the gateway address is unconfirmed or the handshake
    /// fails.
    pub fn connect(&self) -> Result<Connection, String> {
        let candidates = self.candidates()?;
        let server_name = self.server_name()?;
        let mut last_error = String::from("no upstream address answered");
        for address in candidates {
            if let Err(error) = self.check_permitted(address) {
                last_error = error;
                continue;
            }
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
            match self.open_transport(stream, server_name.as_ref()) {
                Ok(transport) => return Ok(Connection { transport }),
                Err(error) => last_error = error,
            }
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
        head.extend_from_slice(self.host_header.as_bytes());
        if self.port != self.default_port() {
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

/// One parsed login origin: the bare authority and any path below it.
struct ParsedOrigin {
    /// The host without IPv6 brackets, for lookup and TLS SNI.
    host: String,
    /// The explicit or scheme-default port.
    port: u16,
    /// The path below the origin, without a trailing slash.
    path: String,
    /// Whether the origin speaks TLS.
    https: bool,
}

/// Parses a login origin into its bare authority and any path below it.
///
/// The scheme is `https` for every source; a gateway login may also use plain
/// `http`. The authority is `host[:port]` or a bracketed IPv6 literal, and an
/// IPv6 host is returned without its brackets.
fn parse_origin(origin: &str, source: Source) -> Result<ParsedOrigin, String> {
    let (rest, https) = if let Some(rest) = origin.strip_prefix("https://") {
        (rest, true)
    } else if let Some(rest) = origin.strip_prefix("http://") {
        if source != Source::Gateway {
            return Err(
                "an API key or Claude subscription login requires an https origin".to_owned(),
            );
        }
        (rest, false)
    } else {
        return Err("login origin must use https or, for a gateway, http".to_owned());
    };
    if rest.contains('?') || rest.contains('#') {
        return Err("login origin must not carry a query or a fragment".to_owned());
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{}", path.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        return Err("login origin has no host".to_owned());
    }
    if authority.contains('@') {
        return Err("login origin must not carry user information".to_owned());
    }
    let default_port = if https { HTTPS_PORT } else { HTTP_PORT };
    let (host, port) = parse_authority(authority, default_port)?;
    Ok(ParsedOrigin {
        host,
        port,
        path: normalize_path(&path),
        https,
    })
}

/// Splits one origin authority into its host and port.
fn parse_authority(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, tail)) = bracketed.split_once(']') else {
            return Err("login origin has an unterminated IPv6 literal".to_owned());
        };
        if host.parse::<Ipv6Addr>().is_err() {
            return Err("login origin has an invalid IPv6 literal".to_owned());
        }
        let port = if tail.is_empty() {
            default_port
        } else {
            let Some(port) = tail.strip_prefix(':') else {
                return Err("login origin has a malformed IPv6 authority".to_owned());
            };
            parse_port(port)?
        };
        return Ok((host.to_owned(), port));
    }
    if authority.contains('[') || authority.contains(']') {
        return Err("login origin has a malformed host".to_owned());
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => {
            if host.contains(':') {
                return Err("login origin has an unbracketed IPv6 literal".to_owned());
            }
            if host.is_empty() {
                return Err("login origin has no host".to_owned());
            }
            Ok((host.to_owned(), parse_port(port)?))
        }
        None => Ok((authority.to_owned(), default_port)),
    }
}

/// Trims trailing slashes from a base path; a bare `/` is no base path.
fn normalize_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        trimmed.to_owned()
    }
}

/// Combines the path an origin carried with the grant's base path.
///
/// A stored login may name the same prefix twice, once inside the origin and
/// once in `base_path`; the two must agree whenever both are present.
fn merge_base_path(origin_path: &str, base_path: &str) -> Result<String, String> {
    let origin_path = normalize_path(origin_path);
    let base_path = normalize_path(base_path);
    if origin_path.is_empty() {
        return Ok(base_path);
    }
    if base_path.is_empty() || base_path == origin_path {
        return Ok(origin_path);
    }
    Err("login origin path and base path disagree".to_owned())
}

/// Refuses the address classes a gateway login may never reach: link-local
/// (a cloud metadata endpoint), multicast and unspecified.
fn check_gateway_class(address: IpAddr) -> Result<(), String> {
    let class = match address {
        IpAddr::V4(address) if address.is_link_local() => Some("link-local"),
        IpAddr::V4(address) if address.is_multicast() => Some("multicast"),
        IpAddr::V4(address) if address.is_unspecified() => Some("unspecified"),
        IpAddr::V6(address) if address.is_unicast_link_local() => Some("link-local"),
        IpAddr::V6(address) if address.is_multicast() => Some("multicast"),
        IpAddr::V6(address) if address.is_unspecified() => Some("unspecified"),
        IpAddr::V4(_) | IpAddr::V6(_) => None,
    };
    class.map_or(Ok(()), |class| {
        Err(format!("gateway address is refused: {class}"))
    })
}

fn parse_port(port: &str) -> Result<u16, String> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("login origin port is invalid".to_owned());
    }
    port.parse::<u16>()
        .map_err(|_overflow| "login origin port is invalid".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "sk-real-0123456789abcdef";

    fn config(source: Source, origin: &str, base_path: &str, addresses: Vec<IpAddr>) -> Config {
        let protocol = if source == Source::ClaudeSubscription {
            Protocol::Anthropic
        } else {
            Protocol::Responses
        };
        Config {
            source,
            protocol,
            grant: Grant {
                origin: origin.to_owned(),
                base_path: base_path.to_owned(),
                routes: RouteMatcher::compile(source, protocol, AuthHeader::Default)
                    .expect("route matcher"),
                credential: SandboxSecret::new(SECRET).expect("secret"),
                addresses,
            },
            #[cfg(feature = "stand-in-origins")]
            test_origin: None,
            #[cfg(feature = "stand-in-origins")]
            test_ca: None,
        }
    }

    #[test]
    fn a_gateway_origin_may_be_plain_http_with_its_path_as_base() {
        let upstream = Upstream::new(&config(
            Source::Gateway,
            "http://10.20.0.5:4000/api/v1",
            "/api/v1",
            Vec::new(),
        ))
        .expect("gateway origin");
        assert_eq!(upstream.host(), "10.20.0.5");
        assert_eq!(upstream.port(), 4000);
        assert_eq!(
            upstream.upstream_target("/v1/responses"),
            "/api/v1/responses"
        );
        let head = upstream.request_head_without_credential("GET", "/v1/responses", &[], None);
        let head = String::from_utf8(head).expect("utf-8 head");
        assert!(
            head.starts_with("GET /api/v1/responses HTTP/1.1\r\n"),
            "{head}"
        );
        assert!(head.contains("Host: 10.20.0.5:4000\r\n"), "{head}");
    }

    #[test]
    fn the_origin_path_serves_when_the_grant_has_no_base_path() {
        let upstream = Upstream::new(&config(
            Source::Gateway,
            "https://gateway.example/api/v1/",
            "/",
            Vec::new(),
        ))
        .expect("https gateway origin");
        assert_eq!(upstream.port(), HTTPS_PORT);
        assert_eq!(
            upstream.upstream_target("/v1/responses"),
            "/api/v1/responses"
        );
        let head = upstream.request_head_without_credential("GET", "/v1/responses", &[], None);
        let head = String::from_utf8(head).expect("utf-8 head");
        assert!(head.contains("Host: gateway.example\r\n"), "{head}");
    }

    #[test]
    fn an_origin_path_and_a_base_path_may_not_disagree() {
        let error = Upstream::new(&config(
            Source::Gateway,
            "https://gateway.example/a",
            "/b",
            Vec::new(),
        ))
        .expect_err("disagreement refused");
        assert!(error.contains("disagree"), "{error}");
    }

    #[test]
    fn only_a_gateway_may_use_plain_http() {
        for source in [Source::ApiKey, Source::ClaudeSubscription] {
            let error = Upstream::new(&config(source, "http://api.example.com", "", Vec::new()))
                .expect_err("plain http refused");
            assert!(error.contains("https"), "{error}");
        }
        Upstream::new(&config(
            Source::Gateway,
            "http://api.example.com",
            "",
            Vec::new(),
        ))
        .expect("a gateway may use http");
    }

    #[test]
    fn an_ipv6_literal_keeps_brackets_only_in_the_host_header() {
        let upstream = Upstream::new(&config(
            Source::Gateway,
            "http://[2001:db8::5]:8080/api",
            "/api",
            Vec::new(),
        ))
        .expect("ipv6 gateway origin");
        assert_eq!(upstream.host(), "2001:db8::5");
        assert_eq!(upstream.port(), 8080);
        let head = upstream.request_head_without_credential("GET", "/v1/responses", &[], None);
        let head = String::from_utf8(head).expect("utf-8 head");
        assert!(head.contains("Host: [2001:db8::5]:8080\r\n"), "{head}");

        let default_port = Upstream::new(&config(
            Source::Gateway,
            "https://[2001:db8::5]",
            "",
            Vec::new(),
        ))
        .expect("default port");
        assert_eq!(default_port.port(), HTTPS_PORT);
        let head = default_port.request_head_without_credential("GET", "/v1/responses", &[], None);
        let head = String::from_utf8(head).expect("utf-8 head");
        assert!(head.contains("Host: [2001:db8::5]\r\n"), "{head}");

        for origin in ["http://[2001:db8::5", "http://::1:8080", "https://[not-ip]"] {
            assert!(
                Upstream::new(&config(Source::Gateway, origin, "", Vec::new())).is_err(),
                "{origin}"
            );
        }
    }

    #[test]
    fn a_gateway_refuses_link_local_multicast_and_unspecified_addresses() {
        let refused = [
            ("169.254.169.254", "link-local"),
            ("224.0.0.1", "multicast"),
            ("0.0.0.0", "unspecified"),
            ("fe80::1", "link-local"),
            ("ff02::1", "multicast"),
            ("::", "unspecified"),
        ];
        for (text, class) in refused {
            let address = text.parse::<IpAddr>().expect("address");
            let host = if address.is_ipv6() {
                format!("[{text}]")
            } else {
                text.to_owned()
            };
            let origin = format!("http://{host}:4000");
            let upstream = Upstream::new(&config(Source::Gateway, &origin, "", vec![address]))
                .expect("gateway origin");
            let error = upstream.check_permitted(address).expect_err("refused");
            assert!(error.contains("refused"), "{text}: {error}");
            assert!(error.contains(class), "{text}: {error}");
            let error = upstream.connect().expect_err("connect refused");
            assert!(error.contains(class), "{text}: {error}");
        }
        let private = "10.20.0.5".parse::<IpAddr>().expect("address");
        let upstream = Upstream::new(&config(
            Source::Gateway,
            "http://10.20.0.5:4000",
            "",
            vec![private],
        ))
        .expect("gateway origin");
        assert_eq!(upstream.check_permitted(private), Ok(()));
    }

    #[test]
    fn a_gateway_connects_only_to_a_confirmed_address() {
        let upstream = Upstream::new(&config(
            Source::Gateway,
            "http://127.0.0.1:4000",
            "",
            vec!["192.0.2.10".parse().expect("address")],
        ))
        .expect("gateway origin");
        let error = upstream.candidates().expect_err("unconfirmed refused");
        assert!(error.contains("confirmed"), "{error}");
        let unconfirmed = "127.0.0.1".parse::<IpAddr>().expect("address");
        let error = upstream
            .check_permitted(unconfirmed)
            .expect_err("unconfirmed refused");
        assert!(error.contains("confirmed"), "{error}");
    }

    #[test]
    fn an_api_key_login_resolves_its_origin_on_every_connection() {
        // The pinned address is a documentation range address; the origin name
        // resolves to loopback. A key login keeps no pinned set, so the
        // resolution is what the address policy checks.
        let pinned = "192.0.2.10".parse::<IpAddr>().expect("address");
        let upstream = Upstream::new(&config(
            Source::ApiKey,
            "https://127.0.0.1",
            "",
            vec![pinned],
        ))
        .expect("api key origin");
        let resolved = upstream.candidates().expect("resolved candidates");
        assert_eq!(
            resolved,
            vec!["127.0.0.1".parse::<IpAddr>().expect("address")]
        );
        let error = upstream
            .check_permitted(resolved[0])
            .expect_err("loopback refused");
        assert!(error.contains("refused"), "{error}");
    }
}
