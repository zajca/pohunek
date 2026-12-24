//! The jailed login HTTP proxy role.
//!
//! The proxy accepts one HTTP/1.1 request per guest connection, checks its
//! method and raw target against the login route allowlist, strips every
//! header that is not allowlisted, injects the real credential, forwards the
//! request to the fixed upstream origin and streams the response back while
//! withholding any bytes of the credential. A route refusal becomes 403, a
//! Hermes probe becomes 404 without touching the upstream, and any upstream or
//! framing failure becomes 502.

// Rust guideline compliant 2026-12-22

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use super::http::{self, ResponseHead};
use super::leak::{self, Scanner};
use super::upstream::{Config, Connection, Upstream};
use super::{filter_request_headers, RouteDecision, SandboxSecret};
use crate::deadline::Deadlined;

/// Connections served at once; further ones are closed.
const MAX_CONNECTIONS: usize = 128;
/// How long the guest may take to send its request.
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);
/// How long the upstream may take to send its response head.
const RESPONSE_HEAD_DEADLINE: Duration = Duration::from_secs(30);
/// How long an idle upstream body read or guest write may take.
const STREAM_TIMEOUT: Duration = Duration::from_secs(300);
/// Shortest interval between two subscription renewal attempts.
pub const RENEWAL_COOLDOWN: Duration = Duration::from_secs(30);
/// Largest chunk of data forwarded at once.
const COPY_CHUNK: usize = 8 * 1024;

/// Proxy switches derived from the role arguments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Options {
    /// Whether response bytes are scanned for the real credential.
    ///
    /// The role passes `false` for `--no-key`, which leaves the scanner with
    /// an empty token and therefore disabled.
    pub leak_check: bool,
    /// Whether this is a gateway login without a key.
    ///
    /// In that mode no credential header is added upstream and the answer
    /// check is off, because an empty token matches everything.
    pub no_key: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            leak_check: true,
            no_key: false,
        }
    }
}

/// Callback that fetches a fresh credential after a provider 401.
pub trait Renewal: Send + Sync {
    /// Returns a fresh subscription credential, or `None` when renewal failed.
    fn renew(&self) -> Option<SandboxSecret>;
}

/// Counters of the proxy role.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    /// Requests parsed from the guest.
    pub requests: u64,
    /// Requests refused locally or cut for a credential leak.
    pub refused: u64,
}

struct Shared {
    upstream: RwLock<Upstream>,
    renewal: Mutex<Option<Arc<dyn Renewal>>>,
    last_renewal: Mutex<Option<Instant>>,
    active: Mutex<HashMap<u64, UnixStream>>,
    next_id: AtomicU64,
    open: AtomicUsize,
    requests: AtomicU64,
    refused: AtomicU64,
    leak_check: bool,
    no_key: bool,
}

impl Shared {
    fn count_request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }

    fn count_refusal(&self) {
        self.refused.fetch_add(1, Ordering::Relaxed);
    }

    fn upstream(&self) -> Upstream {
        self.upstream
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Handle used by the supervisor to drop or replace the token at runtime.
#[derive(Clone)]
pub struct Control {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control").finish_non_exhaustive()
    }
}

impl Control {
    /// Drops the credential and cuts every active guest connection.
    ///
    /// Subsequent requests are refused with 403 until a new token is set.
    pub fn drop_token(&self) {
        self.shared
            .upstream
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .set_credential(None);
        let active = self
            .shared
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for stream in active.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Replaces the credential of a live session.
    pub fn set_token(&self, secret: SandboxSecret) {
        self.shared
            .upstream
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .set_credential(Some(secret));
    }
}

/// The login proxy role of one session.
#[derive(Clone)]
pub struct Server {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").finish_non_exhaustive()
    }
}

impl Server {
    /// Builds a proxy server for one login configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the login origin or TLS configuration is invalid.
    pub fn new(config: &Config) -> Result<Self, String> {
        Self::with_options(config, Options::default())
    }

    /// Builds a proxy server with explicit switches.
    ///
    /// # Errors
    ///
    /// Returns an error when the login origin or TLS configuration is invalid.
    pub fn with_options(config: &Config, options: Options) -> Result<Self, String> {
        let upstream = Upstream::new(config)?;
        Ok(Self {
            shared: Arc::new(Shared {
                upstream: RwLock::new(upstream),
                renewal: Mutex::new(None),
                last_renewal: Mutex::new(None),
                active: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(0),
                open: AtomicUsize::new(0),
                requests: AtomicU64::new(0),
                refused: AtomicU64::new(0),
                leak_check: options.leak_check && !options.no_key,
                no_key: options.no_key,
            }),
        })
    }

    /// Installs the subscription renewal callback.
    #[must_use]
    pub fn with_renewal(self, renewal: Arc<dyn Renewal>) -> Self {
        *self
            .shared
            .renewal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(renewal);
        self
    }

    /// Returns the live token control handle.
    #[must_use]
    pub fn control(&self) -> Control {
        Control {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Returns a snapshot of the request counters.
    #[must_use]
    pub fn stats(&self) -> Stats {
        Stats {
            requests: self.shared.requests.load(Ordering::Relaxed),
            refused: self.shared.refused.load(Ordering::Relaxed),
        }
    }

    /// Serves one guest connection.
    ///
    /// # Errors
    ///
    /// Returns the underlying socket error of the connection.
    pub fn handle(&self, guest: UnixStream) -> io::Result<()> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        self.shared
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, guest.try_clone()?);
        let result = exchange(&self.shared, guest);
        self.shared
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        result
    }

    /// Accepts guest connections until the listener fails.
    ///
    /// # Errors
    ///
    /// Returns the listener error when accepting fails.
    pub fn serve_listener(&self, listener: &UnixListener) -> io::Result<()> {
        loop {
            let (guest, _) = listener.accept()?;
            if self.shared.open.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                self.shared.open.fetch_sub(1, Ordering::AcqRel);
                let _ = guest.shutdown(Shutdown::Both);
                continue;
            }
            let server = self.clone();
            thread::spawn(move || {
                let _ = server.handle(guest);
                server.shared.open.fetch_sub(1, Ordering::AcqRel);
            });
        }
    }
}

/// Takes the guest listener from standard input, restricts the process and
/// serves until it is ended.
///
/// # Errors
///
/// Returns the error of the hand-over, the jail or the listener.
pub fn serve(config: &Config) -> io::Result<()> {
    let listener = crate::handoff::receive(io::stdin(), 1)?
        .pop()
        .ok_or_else(|| io::Error::other("no listener was handed over"))?;
    let listener = UnixListener::from(listener);
    listener.set_nonblocking(false)?;
    let server = Server::new(config).map_err(io::Error::other)?;
    // Before the first thread, so every thread has the filter.
    super::jail::restrict()?;
    server.serve_listener(&listener)
}

fn exchange(shared: &Arc<Shared>, mut guest: UnixStream) -> io::Result<()> {
    guest.set_write_timeout(Some(STREAM_TIMEOUT))?;
    let request = {
        let mut deadlined = Deadlined::new(&guest, Instant::now() + REQUEST_DEADLINE);
        match http::read_request(&mut deadlined) {
            Ok(request) => request,
            Err(error) => {
                shared.count_refusal();
                return respond_text(&mut guest, 400, "Bad Request", error.to_string().as_bytes());
            }
        }
    };
    shared.count_request();
    let upstream = shared.upstream();
    match upstream.routes().classify(&request.method, &request.target) {
        RouteDecision::ProbeNotFound => {
            shared.count_refusal();
            return respond_text(&mut guest, 404, "Not Found", b"not found\n");
        }
        RouteDecision::Forbidden => {
            shared.count_refusal();
            return respond_text(&mut guest, 403, "Forbidden", b"forbidden\n");
        }
        RouteDecision::Allowed(_) => {}
    }
    if !shared.no_key && upstream.credential().is_none() {
        shared.count_refusal();
        return respond_text(&mut guest, 403, "Forbidden", b"forbidden\n");
    }
    let headers: Vec<(String, String)> = filter_request_headers(
        request
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    )
    .into_iter()
    .filter(|(name, _)| !name.eq_ignore_ascii_case("accept-encoding"))
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect();
    let content_length = request
        .header("content-length")
        .map(|_| u64::try_from(request.body.len()).unwrap_or(u64::MAX));
    let mut retried = false;
    let mut upstream = upstream;
    let (connection, response, leftover) = loop {
        let head = if shared.no_key {
            upstream.request_head_without_credential(
                &request.method,
                &request.target,
                &headers,
                content_length,
            )
        } else {
            upstream.request_head(&request.method, &request.target, &headers, content_length)
        };
        let outcome = send_and_read(&upstream, &head, &request.body);
        let (connection, response, leftover) = match outcome {
            Ok(parts) => parts,
            Err(error) => {
                shared.count_refusal();
                return respond_text(
                    &mut guest,
                    502,
                    "Bad Gateway",
                    format!("{error}\n").as_bytes(),
                );
            }
        };
        if response.status == 401 && !retried && upstream.renews_on_401() {
            retried = true;
            if let Some(secret) = renew(shared) {
                let mut stored = shared
                    .upstream
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                stored.set_credential(Some(secret));
                upstream = stored.clone();
                drop(stored);
                drop(connection);
                continue;
            }
        }
        break (connection, response, leftover);
    };
    forward_response(
        shared, &mut guest, &upstream, &response, &leftover, connection,
    )?;
    guest.shutdown(Shutdown::Write)
}

fn renew(shared: &Arc<Shared>) -> Option<SandboxSecret> {
    let renewal = shared
        .renewal
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    let mut last = shared
        .last_renewal
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if last.is_some_and(|at| at.elapsed() < RENEWAL_COOLDOWN) {
        return None;
    }
    *last = Some(Instant::now());
    drop(last);
    renewal.renew()
}

fn send_and_read(
    upstream: &Upstream,
    head: &[u8],
    body: &[u8],
) -> Result<(Connection, ResponseHead, Vec<u8>), String> {
    let mut connection = upstream.connect()?;
    connection
        .set_timeouts(Some(RESPONSE_HEAD_DEADLINE), Some(RESPONSE_HEAD_DEADLINE))
        .map_err(|error| format!("upstream timeout setup failed: {error}"))?;
    connection
        .write_all(head)
        .map_err(|error| format!("upstream write failed: {error}"))?;
    if !body.is_empty() {
        connection
            .write_all(body)
            .map_err(|error| format!("upstream body write failed: {error}"))?;
    }
    let (response, leftover) = http::read_response_head(&mut connection)
        .map_err(|error| format!("upstream response failed: {error}"))?;
    Ok((connection, response, leftover))
}

/// Counts one cut connection and closes the guest side at once.
///
/// The upstream connection is dropped by the caller, which closes its socket
/// immediately after a leak.
fn leak_refusal(shared: &Arc<Shared>, guest: &mut UnixStream) {
    shared.count_refusal();
    let _ = guest.shutdown(Shutdown::Both);
}

fn forward_response(
    shared: &Arc<Shared>,
    guest: &mut UnixStream,
    upstream: &Upstream,
    response: &ResponseHead,
    leftover: &[u8],
    mut connection: Connection,
) -> io::Result<()> {
    let framing = match response_framing(response) {
        Ok(framing) => framing,
        Err(reason) => {
            shared.count_refusal();
            return respond_bad_gateway(guest, reason);
        }
    };
    let token = if shared.leak_check {
        upstream
            .credential()
            .map(|secret| secret.expose_secret().to_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let head = response_head(response, framing, &token);
    guest.write_all(&head)?;
    guest.flush()?;

    connection.set_timeouts(Some(STREAM_TIMEOUT), Some(STREAM_TIMEOUT))?;
    let mut scanner = Scanner::new(&token);
    let mut buffer = vec![0u8; COPY_CHUNK];
    let leaked = match framing {
        Framing::Length(length) => stream_length(
            shared,
            guest,
            &mut connection,
            leftover,
            &mut scanner,
            &mut buffer,
            length,
        )?,
        Framing::Chunked => stream_chunked(
            shared,
            guest,
            &mut connection,
            leftover,
            &mut scanner,
            &mut buffer,
        )?,
        Framing::Close => stream_close(
            shared,
            guest,
            &mut connection,
            leftover,
            &mut scanner,
            &mut buffer,
        )?,
    };
    if leaked {
        return Ok(());
    }
    connection.close();
    Ok(())
}

fn response_head(response: &ResponseHead, framing: Framing, token: &str) -> Vec<u8> {
    let mut head = Vec::new();
    head.extend_from_slice(b"HTTP/1.1 ");
    head.extend_from_slice(response.status.to_string().as_bytes());
    head.push(b' ');
    head.extend_from_slice(sanitize_reason(&response.reason, response.status).as_bytes());
    head.extend_from_slice(b"\r\n");
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("transfer-encoding")
        {
            continue;
        }
        if !leak::response_header_allowed(name) {
            continue;
        }
        if !token.is_empty() && leak::contains(token.as_bytes(), value.as_bytes()) {
            continue;
        }
        head.extend_from_slice(name.as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    match framing {
        Framing::Length(length) => {
            head.extend_from_slice(b"Content-Length: ");
            head.extend_from_slice(length.to_string().as_bytes());
            head.extend_from_slice(b"\r\n");
        }
        Framing::Chunked | Framing::Close => {
            head.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
        }
    }
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    head
}

fn stream_length(
    shared: &Arc<Shared>,
    guest: &mut UnixStream,
    connection: &mut Connection,
    leftover: &[u8],
    scanner: &mut Scanner,
    buffer: &mut [u8],
    length: u64,
) -> io::Result<bool> {
    let mut source = PrefixReader::new(leftover, connection);
    let mut remaining = length;
    while remaining > 0 {
        let want = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = source.read(&mut buffer[..want])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream body ended early",
            ));
        }
        remaining -= read as u64;
        if let Ok(safe) = scanner.push(&buffer[..read]) {
            if !safe.is_empty() {
                guest.write_all(&safe)?;
                guest.flush()?;
            }
        } else {
            leak_refusal(shared, guest);
            return Ok(true);
        }
    }
    let tail = scanner.finish();
    if !tail.is_empty() {
        guest.write_all(&tail)?;
    }
    Ok(false)
}

fn stream_chunked(
    shared: &Arc<Shared>,
    guest: &mut UnixStream,
    connection: &mut Connection,
    leftover: &[u8],
    scanner: &mut Scanner,
    buffer: &mut [u8],
) -> io::Result<bool> {
    let mut decoded = ChunkedReader::new(PrefixReader::new(leftover, connection));
    loop {
        let read = decoded.read(buffer)?;
        if read == 0 {
            break;
        }
        let Ok(safe) = scanner.push(&buffer[..read]) else {
            leak_refusal(shared, guest);
            return Ok(true);
        };
        if !safe.is_empty() {
            write_chunk(guest, &safe)?;
        }
    }
    let tail = scanner.finish();
    if !tail.is_empty() {
        write_chunk(guest, &tail)?;
    }
    guest.write_all(b"0\r\n\r\n")?;
    guest.flush()?;
    Ok(false)
}

fn stream_close(
    shared: &Arc<Shared>,
    guest: &mut UnixStream,
    connection: &mut Connection,
    leftover: &[u8],
    scanner: &mut Scanner,
    buffer: &mut [u8],
) -> io::Result<bool> {
    let mut source = PrefixReader::new(leftover, connection);
    loop {
        let read = source.read(buffer)?;
        if read == 0 {
            break;
        }
        let Ok(safe) = scanner.push(&buffer[..read]) else {
            leak_refusal(shared, guest);
            return Ok(true);
        };
        if !safe.is_empty() {
            write_chunk(guest, &safe)?;
        }
    }
    Ok(false)
}

fn write_chunk(guest: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    let size = format!("{:X}\r\n", bytes.len());
    guest.write_all(size.as_bytes())?;
    guest.write_all(bytes)?;
    guest.write_all(b"\r\n")?;
    guest.flush()
}

/// How the upstream response body is framed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Framing {
    Length(u64),
    Chunked,
    Close,
}

fn response_framing(response: &ResponseHead) -> Result<Framing, &'static str> {
    if (100..=199).contains(&response.status) {
        return Err("informational or upgrade response");
    }
    if (300..=399).contains(&response.status) {
        return Err("redirect response is not followed");
    }
    for encoding in response.header_values("content-encoding") {
        let value = encoding.trim();
        if !value.is_empty() && !value.eq_ignore_ascii_case("identity") {
            return Err("compressed response is not accepted");
        }
    }
    let transfer_encoding: Vec<&str> = response
        .header_values("transfer-encoding")
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let content_length: Vec<&str> = response
        .header_values("content-length")
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect();
    if !transfer_encoding.is_empty() && !content_length.is_empty() {
        return Err("both transfer-encoding and content-length");
    }
    if response.status == 204 || response.status == 304 {
        return Ok(Framing::Length(0));
    }
    if !transfer_encoding.is_empty() {
        if transfer_encoding.len() == 1 && transfer_encoding[0].eq_ignore_ascii_case("chunked") {
            return Ok(Framing::Chunked);
        }
        return Err("unsupported transfer-encoding");
    }
    if !content_length.is_empty() {
        if content_length.len() != 1 || content_length[0].is_empty() {
            return Err("invalid content-length");
        }
        let length = content_length[0]
            .parse::<u64>()
            .map_err(|_overflow| "invalid content-length")?;
        return Ok(Framing::Length(length));
    }
    Ok(Framing::Close)
}

fn sanitize_reason(reason: &str, status: u16) -> String {
    if !reason.is_empty() && reason.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        return reason.to_owned();
    }
    reason_phrase(status).to_owned()
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "OK",
    }
}

fn respond_text(guest: &mut UnixStream, status: u16, reason: &str, body: &[u8]) -> io::Result<()> {
    let mut head = Vec::new();
    head.extend_from_slice(b"HTTP/1.1 ");
    head.extend_from_slice(status.to_string().as_bytes());
    head.push(b' ');
    head.extend_from_slice(reason.as_bytes());
    head.extend_from_slice(b"\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: ");
    head.extend_from_slice(body.len().to_string().as_bytes());
    head.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    guest.write_all(&head)?;
    guest.write_all(body)?;
    guest.flush()?;
    guest.shutdown(Shutdown::Write)
}

fn respond_bad_gateway(guest: &mut UnixStream, reason: &str) -> io::Result<()> {
    let body = format!("{reason}\n");
    respond_text(guest, 502, "Bad Gateway", body.as_bytes())
}

struct PrefixReader<'a> {
    prefix: std::io::Cursor<Vec<u8>>,
    connection: &'a mut Connection,
}

impl<'a> PrefixReader<'a> {
    fn new(leftover: &[u8], connection: &'a mut Connection) -> Self {
        Self {
            prefix: std::io::Cursor::new(leftover.to_vec()),
            connection,
        }
    }
}

impl Read for PrefixReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.prefix.read(buf)?;
        if read > 0 {
            return Ok(read);
        }
        self.connection.read(buf)
    }
}

/// Decodes a chunked upstream body without buffering the whole body.
struct ChunkedReader<R: Read> {
    inner: R,
    remaining: u64,
    done: bool,
}

impl<R: Read> ChunkedReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            remaining: 0,
            done: false,
        }
    }
}

impl<R: Read> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let line = read_crlf_line(&mut self.inner)?;
            let size = parse_chunk_size(&line)?;
            if size == 0 {
                loop {
                    let trailer = read_crlf_line(&mut self.inner)?;
                    if trailer.is_empty() {
                        break;
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let want = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let read = self.inner.read(&mut buf[..want])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "chunked body ended early",
            ));
        }
        self.remaining -= read as u64;
        if self.remaining == 0 {
            let mut crlf = [0u8; 2];
            self.inner.read_exact(&mut crlf)?;
            if &crlf != b"\r\n" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "chunk is not terminated by CRLF",
                ));
            }
        }
        Ok(read)
    }
}

fn read_crlf_line(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut pending_cr = false;
    loop {
        let mut byte = [0u8; 1];
        reader.read_exact(&mut byte)?;
        if pending_cr {
            if byte[0] != b'\n' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "bare carriage return in chunked line",
                ));
            }
            return Ok(line);
        }
        match byte[0] {
            b'\n' => return Ok(line),
            b'\r' => pending_cr = true,
            other => {
                if line.len() >= 8 * 1024 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "chunked line is too long",
                    ));
                }
                line.push(other);
            }
        }
    }
}

fn parse_chunk_size(line: &[u8]) -> io::Result<u64> {
    let text = std::str::from_utf8(line)
        .map_err(|_utf8| io::Error::new(io::ErrorKind::InvalidData, "chunk size is not ASCII"))?;
    let digits = text.split(';').next().unwrap_or("").trim();
    if digits.is_empty() || digits.len() > 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid chunk size",
        ));
    }
    u64::from_str_radix(digits, 16)
        .map_err(|_parse| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))
}
