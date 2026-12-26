//! Behavioural scenarios of the jailed login HTTP proxy role.
//!
//! Every scenario runs the real TLS client of the role against a local
//! stand-in origin authenticated by a throwaway test CA. The guest side is a
//! socket pair: the test sends one raw HTTP request and reads the raw answer
//! the role produced.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::{UnixStream as StdUnixStream, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pohunek_sandbox::login::http::read_request;
use pohunek_sandbox::login::serve::{Control, Options, Renewal, Server, Stats};
use pohunek_sandbox::login::upstream::{Config as UpstreamConfigMarker, Upstream};
use pohunek_sandbox::login::{
    filter_request_headers, request_header_allowed, AuthHeader, LoginError, LoginFile, Protocol,
    RouteDecision, RouteMatcher, SandboxSecret, Source,
};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

const REAL_SECRET: &str = "sk-real-0123456789abcdef";
const NEW_SECRET: &str = "sk-new-0123456789abcdef";

const TEST_CA: &str = "-----BEGIN CERTIFICATE-----\nMIIBmTCCAT+gAwIBAgIUfixIM9HREEMlyIyioTKFSOiQKbowCgYIKoZIzj0EAwIw\nGjEYMBYGA1UEAwwPUG9odW5layBUZXN0IENBMB4XDTI2MTIyNDE2MTQwOVoXDTM2\nMTIyMTE2MTQwOVowGjEYMBYGA1UEAwwPUG9odW5layBUZXN0IENBMFkwEwYHKoZI\nzj0CAQYIKoZIzj0DAQcDQgAEKjT4JIgL2eKoUsOf6Nmqe/ut2SlLpCejZPgcFPxM\n7CKYoT+L/zWuFq48+LYZbufwALS1m53O4fzfW+CqzwK4PqNjMGEwHQYDVR0OBBYE\nFNO0QdHSP+LahPb3NECMVT63+5obMB8GA1UdIwQYMBaAFNO0QdHSP+LahPb3NECM\nVT63+5obMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMAoGCCqGSM49\nBAMCA0gAMEUCIGv2MK03Gj/h4VP089QMvIDlM61qj7uEVrtwEKC1O+S2AiEA5HOc\n/RjJpQpyK4RYBxGNutuSt5CbYNaS38N9OyWl1xI=\n-----END CERTIFICATE-----\n";
const TEST_LEAF_CERT: &str = "-----BEGIN CERTIFICATE-----\nMIIBgTCCASegAwIBAgIUHbuUsosxSx4bbVH4ulzfZRhlyUowCgYIKoZIzj0EAwIw\nGjEYMBYGA1UEAwwPUG9odW5layBUZXN0IENBMB4XDTI2MTIyNDE2MTQwOVoXDTM2\nMTIyMTE2MTQwOVowFDESMBAGA1UEAwwJbG9jYWxob3N0MFkwEwYHKoZIzj0CAQYI\nKoZIzj0DAQcDQgAEf+e72AH3g5FA1BoqjNJNnbG3Gu9xKt72uKG8siZFMVpNZ4ml\nojCKiFAq+RKCbGL03xRf7q3j1CVCFAVNOMuTMKNRME8wDAYDVR0TAQH/BAIwADAO\nBgNVHQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0RBBMwEYIJ\nbG9jYWxob3N0hwR/AAABMAoGCCqGSM49BAMCA0gAMEUCIAStxbefvJyO+bSLmTDx\nhk+XMTo4ZJNTFY9JeLA4zpmCAiEA0S290ABE3Tv2em7OF1LdQZEVSU2cVSSYCpF+\nOrm2lcw=\n-----END CERTIFICATE-----\n";
const TEST_LEAF_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg+e65ySvgR+tzNGq2\nzmq24Ll2OwgS9Vz6biKbTgcEsqqhRANCAAR/57vYAfeDkUDUGiqM0k2dsbca73Eq\n3va4obyyJkUxWk1niaWiMIqIUCr5EoJsYvTfFF/urePUJUIUBU04y5Mw\n-----END PRIVATE KEY-----\n";

type ReplyFn = Box<dyn Fn(usize, &RecordedRequest) -> Reply + Send + Sync>;

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RecordedRequest {
    fn header_values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.header_values(name).into_iter().next()
    }
}

#[derive(Clone)]
enum Reply {
    Bytes(Vec<u8>),
    Streaming {
        first: Vec<u8>,
        gate: Arc<Gate>,
        rest: Vec<u8>,
    },
}

struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            open: Mutex::new(false),
            changed: Condvar::new(),
        })
    }

    fn release(&self) {
        *self.open.lock().expect("gate state") = true;
        self.changed.notify_all();
    }

    fn wait(&self) {
        let mut open = self.open.lock().expect("gate state");
        while !*open {
            open = self.changed.wait(open).expect("gate wait");
        }
    }
}

struct MockServer {
    _listener: TcpListener,
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    _reply_index: Arc<AtomicUsize>,
}

impl MockServer {
    fn start(reply: ReplyFn) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock server");
        let addr = listener.local_addr().expect("mock server address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let reply_index = Arc::new(AtomicUsize::new(0));
        let thread_listener = listener.try_clone().expect("clone listener");
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let thread_reply_index = Arc::clone(&reply_index);
        let reply = Arc::new(reply);
        let thread = thread::spawn(move || {
            let config = Arc::new(server_tls_config());
            loop {
                match thread_listener.accept() {
                    Ok(_) if thread_stop.load(Ordering::Relaxed) => break,
                    Ok((stream, _)) => {
                        serve_mock_connection(
                            stream,
                            &config,
                            &thread_requests,
                            &reply,
                            &thread_reply_index,
                        );
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            _listener: listener,
            addr,
            requests,
            stop,
            thread: Some(thread),
            _reply_index: reply_index,
        }
    }

    fn origin(&self) -> String {
        format!("https://localhost:{}", self.addr.port())
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("requests lock").clone()
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // The listener is blocking; one connection to it wakes the accept loop
        // so it observes the stop flag and leaves.
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn server_tls_config() -> ServerConfig {
    let certs =
        vec![CertificateDer::from_pem_slice(TEST_LEAF_CERT.as_bytes())
            .expect("test leaf certificate")];
    let key = PrivateKeyDer::from_pem_slice(TEST_LEAF_KEY.as_bytes()).expect("test leaf key");
    ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server TLS config")
}

fn serve_mock_connection(
    stream: TcpStream,
    config: &Arc<ServerConfig>,
    requests: &Arc<Mutex<Vec<RecordedRequest>>>,
    reply: &ReplyFn,
    reply_index: &AtomicUsize,
) {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .expect("write timeout");
    let Ok(connection) = ServerConnection::new(Arc::clone(config)) else {
        return;
    };
    let mut tls = StreamOwned::new(connection, stream);
    let Ok(request) = read_request(&mut tls) else {
        return;
    };
    let recorded = RecordedRequest {
        method: request.method,
        target: request.target,
        headers: request.headers,
        body: request.body,
    };
    let index = reply_index.fetch_add(1, Ordering::SeqCst);
    requests
        .lock()
        .expect("requests lock")
        .push(recorded.clone());
    match reply(index, &recorded) {
        Reply::Bytes(bytes) => {
            let _ = tls.write_all(&bytes);
            let _ = tls.flush();
        }
        Reply::Streaming { first, gate, rest } => {
            let _ = tls.write_all(&first);
            let _ = tls.flush();
            gate.wait();
            let _ = tls.write_all(&rest);
            let _ = tls.flush();
        }
    }
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

fn secret(value: &str) -> SandboxSecret {
    SandboxSecret::new(value).expect("valid test secret")
}

fn login_file(source: Source, protocol: Protocol, origin: &str, secret_value: &str) -> LoginFile {
    LoginFile {
        format: 1,
        id: "id-login".to_owned(),
        name: "login".to_owned(),
        source,
        protocol,
        origin: origin.to_owned(),
        base_path: "/v1".to_owned(),
        extra_paths: Vec::new(),
        addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        auth: AuthHeader::Default,
        models: vec!["model-test".to_owned()],
        secret: Some(secret(secret_value)),
        created_at: "2026-12-24T13:05:00Z".to_owned(),
        acknowledgement: None,
        test_origin: Some(origin.to_owned()),
        test_ca: Some(TEST_CA.to_owned()),
    }
}

fn gateway_server(server: &MockServer) -> Server {
    let file = login_file(
        Source::Gateway,
        Protocol::Responses,
        &server.origin(),
        REAL_SECRET,
    );
    let config = UpstreamConfigMarker::from_login(&file).expect("upstream config");
    Server::new(&config).expect("proxy server")
}

fn gateway_server_with_options(server: &MockServer, options: Options) -> Server {
    let mut file = login_file(
        Source::Gateway,
        Protocol::Responses,
        &server.origin(),
        REAL_SECRET,
    );
    if options.no_key {
        file.secret = None;
    }
    let config = UpstreamConfigMarker::from_login(&file).expect("upstream config");
    Server::with_options(&config, options).expect("proxy server")
}

struct Exchange {
    guest: UnixStream,
    handle: JoinHandle<std::io::Result<()>>,
}

impl Exchange {
    fn send(server: &Server, request: &[u8]) -> Self {
        let (mut guest, server_side) = StdUnixStream::pair().expect("socket pair");
        guest
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("guest read timeout");
        guest
            .set_write_timeout(Some(Duration::from_secs(10)))
            .expect("guest write timeout");
        let server = server.clone();
        let handle = thread::spawn(move || server.handle(server_side));
        let _ = guest.write_all(request);
        let _ = guest.shutdown(std::net::Shutdown::Write);
        Self { guest, handle }
    }

    fn finish(mut self) -> (Vec<u8>, std::io::Result<()>) {
        let mut answer = Vec::new();
        let read = self.guest.read_to_end(&mut answer);
        let handled = self.handle.join().expect("proxy thread");
        let _ = read;
        (answer, handled)
    }
}

fn send(server: &Server, request: &[u8]) -> Vec<u8> {
    let (answer, _) = Exchange::send(server, request).finish();
    answer
}

fn status_of(response: &[u8]) -> u16 {
    let head = String::from_utf8_lossy(response);
    let line = head.lines().next().unwrap_or("");
    line.split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or(0)
}

fn response_head_body(response: &[u8]) -> (String, Vec<u8>) {
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head end");
    (
        String::from_utf8_lossy(&response[..split]).into_owned(),
        response[split + 4..].to_vec(),
    )
}

fn decode_chunked_body(mut bytes: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::new();
    loop {
        let line_end = bytes
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("chunk size line");
        let line = std::str::from_utf8(&bytes[..line_end]).expect("chunk size ascii");
        let size = usize::from_str_radix(line, 16).expect("chunk size");
        bytes = &bytes[line_end + 2..];
        if size == 0 {
            assert_eq!(bytes, b"\r\n", "final chunk terminator");
            break;
        }
        assert!(bytes.len() >= size + 2, "chunk body complete");
        decoded.extend_from_slice(&bytes[..size]);
        assert_eq!(&bytes[size..size + 2], b"\r\n", "chunk terminator");
        bytes = &bytes[size + 2..];
    }
    decoded
}

fn ok_bytes(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn ok_response(body: &str) -> Reply {
    Reply::Bytes(ok_bytes(body))
}

fn simple_request(method: &str, target: &str, extra_headers: &str, body: &str) -> Vec<u8> {
    let mut request = format!(
        "{method} {target} HTTP/1.1\r\nHost: guest.invalid\r\nConnection: close\r\n{extra_headers}"
    );
    if !body.is_empty() {
        let _ = write!(request, "Content-Length: {}\r\n", body.len());
    }
    request.push_str("\r\n");
    request.push_str(body);
    request.into_bytes()
}

struct RenewalCounter {
    calls: AtomicUsize,
    next: SandboxSecret,
    control: Control,
}

impl Renewal for RenewalCounter {
    fn renew(&self) -> Option<SandboxSecret> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.control.set_token(self.next.clone());
        Some(self.next.clone())
    }
}

struct GatedRenewal {
    calls: AtomicUsize,
    started: Arc<Gate>,
    release: Arc<Gate>,
    next: SandboxSecret,
    control: Control,
}

impl Renewal for GatedRenewal {
    fn renew(&self) -> Option<SandboxSecret> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.release();
        self.release.wait();
        self.control.set_token(self.next.clone());
        Some(self.next.clone())
    }
}

fn subscription_server(server: &MockServer) -> Server {
    let file = login_file(
        Source::ClaudeSubscription,
        Protocol::Anthropic,
        &server.origin(),
        REAL_SECRET,
    );
    let config = UpstreamConfigMarker::from_login(&file).expect("upstream config");
    Server::new(&config).expect("proxy server")
}

#[test]
fn allowed_route_injects_real_token_and_strips_guest_credentials() {
    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let login = login_file(
        Source::Gateway,
        Protocol::Responses,
        &server.origin(),
        REAL_SECRET,
    );
    let config = UpstreamConfigMarker::from_login(&login).expect("upstream config");
    let proxy = Server::new(&config).expect("proxy server");
    let request = simple_request(
        "POST",
        "/v1/responses",
        "Authorization: Bearer sk-guest-fake\r\n\
         x-api-key: sk-guest-x\r\n\
         Cookie: session=abc\r\n\
         OpenAI-Organization: org-1\r\n\
         X-Forwarded-For: 203.0.113.7\r\n\
         Proxy-Authorization: Basic Zm9v\r\n\
         Forwarded: for=203.0.113.7\r\n\
         Accept: application/json\r\n\
         X-Stainless-Lang: js\r\n\
         User-Agent: php-test\r\n\
         Accept-Encoding: gzip\r\n\
         Content-Type: application/json\r\n",
        "{\"input\":\"hello\"}",
    );
    let answer = send(&proxy, &request);
    assert_eq!(status_of(&answer), 200, "{answer:?}");
    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    let forwarded = &recorded[0];
    assert_eq!(forwarded.method, "POST");
    assert_eq!(forwarded.target, "/v1/responses");
    assert_eq!(forwarded.body, b"{\"input\":\"hello\"}");
    assert_eq!(
        forwarded.header_values("authorization"),
        vec![format!("Bearer {REAL_SECRET}").as_str()]
    );
    assert!(forwarded.header("x-api-key").is_none());
    assert!(forwarded.header("x-goog-api-key").is_none());
    assert!(forwarded.header("cookie").is_none());
    assert!(forwarded.header("openai-organization").is_none());
    assert!(forwarded.header("openai-project").is_none());
    assert!(forwarded.header("x-forwarded-for").is_none());
    assert!(forwarded.header("proxy-authorization").is_none());
    assert!(forwarded.header("forwarded").is_none());
    assert_eq!(forwarded.header_values("accept-encoding"), vec!["identity"]);
    assert_eq!(forwarded.header("accept"), Some("application/json"));
    assert_eq!(forwarded.header("x-stainless-lang"), Some("js"));
    assert_eq!(forwarded.header("user-agent"), Some("php-test"));
    assert_eq!(forwarded.header("content-type"), Some("application/json"));
    assert_eq!(
        forwarded.header("host"),
        Some(format!("localhost:{}", server.addr.port()).as_str())
    );
    assert_eq!(forwarded.header("content-length"), Some("17"));
    let answer_text = String::from_utf8_lossy(&answer);
    assert!(answer_text.contains("{\"ok\":true}"));
    assert!(!answer_text.contains(REAL_SECRET));
}

#[test]
fn unlisted_routes_are_forbidden_and_hermes_probes_never_reach_upstream() {
    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let login = login_file(
        Source::Gateway,
        Protocol::Responses,
        &server.origin(),
        REAL_SECRET,
    );
    let config = UpstreamConfigMarker::from_login(&login).expect("upstream config");
    let proxy = Server::new(&config).expect("proxy server");
    for request in [
        simple_request("GET", "/v1/responses", "", ""),
        simple_request("POST", "/v1/responses/extra", "", "{}"),
        simple_request("GET", "/v1/chat/completions", "", ""),
        simple_request("POST", "/v1/%72esponses", "", "{}"),
    ] {
        let answer = send(&proxy, &request);
        assert_eq!(status_of(&answer), 403, "{answer:?}");
    }
    let absolute = send(
        &proxy,
        &simple_request("POST", "http://api.example.test/v1/responses", "", "{}"),
    );
    assert_eq!(status_of(&absolute), 400, "{absolute:?}");
    for probe in [
        "/api/v1/models",
        "/api/tags",
        "/v1/props",
        "/props",
        "/version",
    ] {
        let answer = send(&proxy, &simple_request("GET", probe, "", ""));
        assert_eq!(status_of(&answer), 404, "{probe}: {answer:?}");
    }
    assert_eq!(server.request_count(), 0);
    let stats = proxy.stats();
    assert!(stats.refused >= 10, "{stats:?}");
}

#[test]
fn forbidden_route_is_403_without_upstream_contact() {
    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let proxy = gateway_server(&server);
    for request in [
        simple_request("GET", "/v1/responses", "", ""),
        simple_request("POST", "/v1/responses/extra", "", "{}"),
        simple_request("GET", "/v1/chat/completions", "", ""),
        simple_request("POST", "/v1/%72esponses", "", "{}"),
        simple_request("POST", "/v1/./responses", "", "{}"),
        simple_request("POST", "/v1/responses?beta=true", "", "{}"),
    ] {
        let answer = send(&proxy, &request);
        assert_eq!(status_of(&answer), 403, "{answer:?}");
    }
    assert_eq!(server.request_count(), 0);
    assert_eq!(
        proxy.stats(),
        Stats {
            requests: 6,
            refused: 6,
        }
    );
}

#[test]
fn invalid_requests_are_refused_before_upstream() {
    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let proxy = gateway_server(&server);
    let mut big_header = b"GET /v1/models HTTP/1.1\r\nHost: guest\r\n".to_vec();
    big_header.extend(std::iter::repeat_n(b'a', 70 * 1024));
    big_header.extend_from_slice(b"\r\n\r\n");
    let requests: Vec<Vec<u8>> = vec![
        simple_request("GET", "http://evil.example/v1/models", "", ""),
        b"CONNECT api.example.test:443 HTTP/1.1\r\nHost: api.example.test\r\n\r\n".to_vec(),
        b"GET /v1/models HTTP/1.1\r\nHost: guest\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
            .to_vec(),
        b"GET /v1/models HTTP/1.1\r\nHost: guest\r\nUpgrade: websocket\r\n\r\n".to_vec(),
        b"POST /v1/responses HTTP/1.1\r\nHost: guest\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}"
            .to_vec(),
        b"POST /v1/responses HTTP/1.1\r\nHost: guest\r\nTransfer-Encoding: chunked\r\nContent-Length: 2\r\n\r\n{}"
            .to_vec(),
        b"POST /v1/responses HTTP/1.1\r\nHost: guest\r\nX-Test: one\r\n two\r\nContent-Length: 2\r\n\r\n{}"
            .to_vec(),
        big_header,
        b"POST /v1/responses HTTP/1.1\r\nHost: guest\r\nContent-Length: 67108865\r\n\r\n".to_vec(),
        b"GET /v1/models HTTP/1.0\r\nHost: guest\r\n\r\n".to_vec(),
        simple_request("GET", "/v1/models#frag", "", ""),
    ];
    for request in requests {
        let answer = send(&proxy, &request);
        assert_eq!(status_of(&answer), 400, "{request:?}");
    }
    assert_eq!(server.request_count(), 0);
}

#[test]
fn response_headers_are_filtered_and_token_header_is_stripped() {
    let body = "{\"ok\":true}";
    let response = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         X-Request-Id: leak-{REAL_SECRET}-end\r\n\
         Set-Cookie: session=secret\r\n\
         X-RateLimit-Remaining: 7\r\n\
         Server: upstream-secret\r\n\
         \r\n{body}",
        body.len()
    );
    let server = MockServer::start(Box::new(move |_, _| {
        Reply::Bytes(response.clone().into_bytes())
    }));
    let proxy = gateway_server(&server);
    let answer = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&answer), 200, "{answer:?}");
    let (head, received_body) = response_head_body(&answer);
    let lower_head = head.to_ascii_lowercase();
    assert!(lower_head.contains("content-type: application/json"));
    assert!(lower_head.contains("x-ratelimit-remaining: 7"));
    assert!(!lower_head.contains("x-request-id"));
    assert!(!lower_head.contains("set-cookie"));
    assert!(!lower_head.contains("server:"));
    assert!(!lower_head.contains("sk-real"));
    assert_eq!(received_body, body.as_bytes());
}

#[test]
fn gateway_only_connects_to_confirmed_address() {
    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let mut login = login_file(
        Source::Gateway,
        Protocol::Responses,
        &server.origin(),
        REAL_SECRET,
    );
    login.addresses = vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))];
    let config = UpstreamConfigMarker::from_login(&login).expect("upstream config");
    let proxy = Server::new(&config).expect("proxy server");
    let answer = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&answer), 502, "{answer:?}");
    assert_eq!(server.request_count(), 0);
}

#[test]
fn upstream_redirect_and_compressed_response_become_502() {
    let mut responses: VecDeque<Vec<u8>> = VecDeque::new();
    responses.push_back(
        b"HTTP/1.1 302 Found\r\nLocation: https://evil.example/\r\nContent-Length: 0\r\n\r\n"
            .to_vec(),
    );
    responses.push_back(
        b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n\x1f\x8b".to_vec(),
    );
    let responses = Arc::new(Mutex::new(responses));
    let fallback = ok_bytes("{\"ok\":true}");
    let server = MockServer::start(Box::new(move |_, _| {
        let bytes = responses
            .lock()
            .expect("responses lock")
            .pop_front()
            .unwrap_or_else(|| fallback.clone());
        Reply::Bytes(bytes)
    }));
    let proxy = gateway_server(&server);
    let redirect = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&redirect), 502, "{redirect:?}");
    let compressed = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&compressed), 502, "{compressed:?}");
    assert_eq!(server.request_count(), 2);
}

#[test]
fn leak_in_body_cuts_connection_and_control_without_check_leaks() {
    let body = format!("prefix{REAL_SECRET}suffix");
    let reply_body = body.clone();
    let server = MockServer::start(Box::new(move |_, _| ok_response(&reply_body)));
    let proxy = gateway_server(&server);
    let answer = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert!(!String::from_utf8_lossy(&answer).contains(REAL_SECRET));
    assert!(proxy.stats().refused >= 1);

    let server_control = MockServer::start(Box::new(move |_, _| ok_response(&body)));
    let proxy_control = gateway_server_with_options(
        &server_control,
        Options {
            leak_check: false,
            no_key: false,
        },
    );
    let control = send(&proxy_control, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&control), 200, "{control:?}");
    assert!(String::from_utf8_lossy(&control).contains(REAL_SECRET));
}

#[test]
fn leak_scanner_withholds_partial_token_and_keeps_sse_prompt() {
    let gate = Gate::new();
    let prefix = REAL_SECRET[..5].to_owned();
    let rest = REAL_SECRET[5..].to_owned();
    let first_data = format!("data: {prefix}");
    let first_chunk = format!("{:x}\r\n{first_data}\r\n", first_data.len());
    let first = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{first_chunk}"
    )
    .into_bytes();
    let second_chunk = format!("{:x}\r\n{rest}\r\n0\r\n\r\n", rest.len());
    let rest_bytes = second_chunk.into_bytes();
    let gate_clone = Arc::clone(&gate);
    let server = MockServer::start(Box::new(move |_, _| Reply::Streaming {
        first: first.clone(),
        gate: Arc::clone(&gate_clone),
        rest: rest_bytes.clone(),
    }));
    let proxy = gateway_server(&server);
    let exchange = Exchange::send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    let mut guest = exchange.guest;
    let mut received = Vec::new();
    let mut chunk = [0u8; 1024];
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&received).contains("data: ") {
        assert!(
            std::time::Instant::now() < deadline,
            "no prompt first chunk"
        );
        let read = guest.read(&mut chunk).expect("read first chunk");
        assert!(
            read > 0,
            "stream ended early: got {:?}",
            String::from_utf8_lossy(&received)
        );
        received.extend_from_slice(&chunk[..read]);
    }
    assert!(String::from_utf8_lossy(&received).contains("data: "));
    assert!(!String::from_utf8_lossy(&received).contains(&prefix));
    gate.release();
    let mut tail = Vec::new();
    guest.read_to_end(&mut tail).expect("read to end");
    received.extend_from_slice(&tail);
    let handled = exchange.handle.join().expect("proxy thread");
    assert!(handled.is_ok(), "{handled:?}");
    assert!(!String::from_utf8_lossy(&received).contains(REAL_SECRET));
    assert!(!String::from_utf8_lossy(&received).contains(&rest));
    assert!(proxy.stats().refused >= 1);
}

#[test]
fn token_drop_turns_requests_into_403_and_set_token_restores() {
    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let proxy = gateway_server(&server);
    let control = proxy.control();
    control.drop_token();
    let denied = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&denied), 403, "{denied:?}");
    assert_eq!(server.request_count(), 0);
    control.set_token(secret(NEW_SECRET));
    let allowed = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&allowed), 200, "{allowed:?}");
    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].header("authorization"),
        Some(format!("Bearer {NEW_SECRET}").as_str())
    );
}

#[test]
fn sign_out_cuts_active_connection() {
    let gate = Gate::new();
    let first = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\nb\r\ndata: hello\r\n".to_vec();
    let rest = b"6\r\ndata: \r\n0\r\n\r\n".to_vec();
    let gate_clone = Arc::clone(&gate);
    let server = MockServer::start(Box::new(move |_, _| Reply::Streaming {
        first: first.clone(),
        gate: Arc::clone(&gate_clone),
        rest: rest.clone(),
    }));
    let proxy = gateway_server(&server);
    let control = proxy.control();
    let exchange = Exchange::send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    let mut guest = exchange.guest;
    let mut received = Vec::new();
    let mut chunk = [0u8; 1024];
    while !String::from_utf8_lossy(&received).contains("data: hello") {
        let read = guest.read(&mut chunk).expect("read first chunk");
        assert!(
            read > 0,
            "stream ended early: got {:?}",
            String::from_utf8_lossy(&received)
        );
        received.extend_from_slice(&chunk[..read]);
    }
    control.drop_token();
    gate.release();
    let mut tail = Vec::new();
    let _ = guest.read_to_end(&mut tail);
    received.extend_from_slice(&tail);
    let _ = exchange.handle.join();
    // A stream that was not cut would end with the final zero-length chunk.
    assert!(
        !received.ends_with(b"0\r\n\r\n"),
        "stream completed: {:?}",
        String::from_utf8_lossy(&received)
    );
}

#[test]
fn claude_subscription_renews_once_on_401_and_retries_held_request() {
    let server = MockServer::start(Box::new(|index, recorded| {
        if index == 0 {
            return Reply::Bytes(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec(),
            );
        }
        assert_eq!(
            recorded.header("authorization"),
            Some(format!("Bearer {NEW_SECRET}").as_str())
        );
        ok_response("{\"ok\":true}")
    }));
    let proxy = subscription_server(&server);
    let renewal = Arc::new(RenewalCounter {
        calls: AtomicUsize::new(0),
        next: secret(NEW_SECRET),
        control: proxy.control(),
    });
    let proxy = proxy.with_renewal(Arc::clone(&renewal) as Arc<dyn Renewal>);
    let request = simple_request(
        "POST",
        "/v1/messages?beta=true",
        "Content-Type: application/json\r\n",
        "{}",
    );
    let answer = send(&proxy, &request);
    assert_eq!(status_of(&answer), 200, "{answer:?}");
    assert_eq!(renewal.calls.load(Ordering::SeqCst), 1);
    let recorded = server.requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[0].header("authorization"),
        Some(format!("Bearer {REAL_SECRET}").as_str())
    );
    assert_eq!(
        recorded[1].header("authorization"),
        Some(format!("Bearer {NEW_SECRET}").as_str())
    );
}

#[test]
fn renewal_is_coalesced_for_30s_and_not_used_for_api_keys() {
    let server = MockServer::start(Box::new(|_, _| {
        Reply::Bytes(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec())
    }));
    let proxy = subscription_server(&server);
    let renewal = Arc::new(RenewalCounter {
        calls: AtomicUsize::new(0),
        next: secret(NEW_SECRET),
        control: proxy.control(),
    });
    let proxy = proxy.with_renewal(Arc::clone(&renewal) as Arc<dyn Renewal>);
    let request = simple_request(
        "POST",
        "/v1/messages?beta=true",
        "Content-Type: application/json\r\n",
        "{}",
    );
    let first = send(&proxy, &request);
    assert_eq!(status_of(&first), 401, "{first:?}");
    assert_eq!(renewal.calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.request_count(), 2);
    let second = send(&proxy, &request);
    assert_eq!(status_of(&second), 401, "{second:?}");
    assert_eq!(renewal.calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.request_count(), 3);

    let key_server = MockServer::start(Box::new(|_, _| {
        Reply::Bytes(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec())
    }));
    let file = login_file(
        Source::ApiKey,
        Protocol::Responses,
        &key_server.origin(),
        REAL_SECRET,
    );
    let config = UpstreamConfigMarker::from_login(&file).expect("upstream config");
    let key_proxy = Server::new(&config).expect("proxy server");
    let key_renewal = Arc::new(RenewalCounter {
        calls: AtomicUsize::new(0),
        next: secret(NEW_SECRET),
        control: key_proxy.control(),
    });
    let key_proxy = key_proxy.with_renewal(Arc::clone(&key_renewal) as Arc<dyn Renewal>);
    let key_answer = send(&key_proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&key_answer), 401, "{key_answer:?}");
    assert_eq!(key_renewal.calls.load(Ordering::SeqCst), 0);
    assert_eq!(key_server.request_count(), 1);
}

#[test]
fn renewed_token_identical_to_current_is_not_retried() {
    let server = MockServer::start(Box::new(|_, _| {
        Reply::Bytes(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec())
    }));
    let proxy = subscription_server(&server);
    let renewal = Arc::new(RenewalCounter {
        calls: AtomicUsize::new(0),
        next: secret(REAL_SECRET),
        control: proxy.control(),
    });
    let proxy = proxy.with_renewal(Arc::clone(&renewal) as Arc<dyn Renewal>);
    let request = simple_request(
        "POST",
        "/v1/messages?beta=true",
        "Content-Type: application/json\r\n",
        "{}",
    );
    let answer = send(&proxy, &request);
    assert_eq!(status_of(&answer), 401, "{answer:?}");
    assert_eq!(renewal.calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.request_count(), 1);
}

#[test]
fn malformed_and_refused_requests_never_ask_for_renewal() {
    let server = MockServer::start(Box::new(|_, _| {
        Reply::Bytes(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec())
    }));
    let proxy = subscription_server(&server);
    let renewal = Arc::new(RenewalCounter {
        calls: AtomicUsize::new(0),
        next: secret(NEW_SECRET),
        control: proxy.control(),
    });
    let proxy = proxy.with_renewal(Arc::clone(&renewal) as Arc<dyn Renewal>);
    let malformed = send(&proxy, b"not http at all\r\n\r\n");
    assert_eq!(status_of(&malformed), 400, "{malformed:?}");
    let refused = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&refused), 403, "{refused:?}");
    assert_eq!(renewal.calls.load(Ordering::SeqCst), 0);
    assert_eq!(server.request_count(), 0);
}

#[test]
fn gateway_without_key_sends_no_credential_and_skips_scan() {
    let body = format!("echo-{REAL_SECRET}");
    let reply_body = body;
    let server = MockServer::start(Box::new(move |_, _| ok_response(&reply_body)));
    let proxy = gateway_server_with_options(
        &server,
        Options {
            leak_check: true,
            no_key: true,
        },
    );
    let answer = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&answer), 200, "{answer:?}");
    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].header("authorization").is_none());
    assert!(recorded[0].header("x-api-key").is_none());
    assert!(String::from_utf8_lossy(&answer).contains(REAL_SECRET));
}

#[test]
fn no_key_gateway_serves_and_drop_token_revokes_it() {
    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let mut file = login_file(
        Source::Gateway,
        Protocol::Responses,
        &server.origin(),
        REAL_SECRET,
    );
    file.secret = None;
    let config = UpstreamConfigMarker::from_login(&file).expect("no-key gateway config");
    assert!(config.grant.credential.is_none());
    let proxy = Server::with_options(
        &config,
        Options {
            leak_check: false,
            no_key: true,
        },
    )
    .expect("proxy server");
    let allowed = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&allowed), 200, "{allowed:?}");
    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].header("authorization").is_none());
    assert!(recorded[0].header("x-api-key").is_none());

    proxy.control().drop_token();
    let denied = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&denied), 403, "{denied:?}");
    assert_eq!(server.request_count(), 1);
}

#[test]
fn extra_paths_are_compiled_and_forwarded_exactly() {
    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let mut file = login_file(
        Source::Gateway,
        Protocol::Responses,
        &server.origin(),
        REAL_SECRET,
    );
    file.extra_paths = vec![
        "GET /v1/extra".to_owned(),
        "POST /v1/extra?mode=1".to_owned(),
    ];
    let matcher = file.route_matcher().expect("route matcher");
    match matcher.classify("GET", "/v1/extra") {
        RouteDecision::Allowed(route) => {
            assert_eq!(route.method, "GET");
            assert_eq!(route.template, "/v1/extra");
        }
        other => panic!("extra path should be allowed, got {other:?}"),
    }
    match matcher.classify("POST", "/v1/extra?mode=1") {
        RouteDecision::Allowed(route) => {
            assert_eq!(route.method, "POST");
            assert_eq!(route.template, "/v1/extra?mode=1");
        }
        other => panic!("exact extra target should be allowed, got {other:?}"),
    }
    assert_eq!(
        matcher.classify("POST", "/v1/extra"),
        RouteDecision::Forbidden
    );
    assert_eq!(
        matcher.classify("GET", "/v1/extra?mode=1"),
        RouteDecision::Forbidden
    );
    assert_eq!(
        matcher.classify("GET", "/v1/extra/child"),
        RouteDecision::Forbidden
    );
    let error = RouteMatcher::compile_with_extra_paths(
        Source::Gateway,
        Protocol::Responses,
        AuthHeader::Default,
        &["GET extra".to_owned()],
    )
    .expect_err("malformed extra path must be refused");
    assert!(matches!(error, LoginError::InvalidField("extra_paths")));

    let config = UpstreamConfigMarker::from_login(&file).expect("upstream config");
    let proxy = Server::new(&config).expect("proxy server");
    let answer = send(&proxy, &simple_request("GET", "/v1/extra", "", ""));
    assert_eq!(status_of(&answer), 200, "{answer:?}");
    let denied = send(&proxy, &simple_request("GET", "/v1/extra/child", "", ""));
    assert_eq!(status_of(&denied), 403, "{denied:?}");
    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].method, "GET");
    assert_eq!(recorded[0].target, "/v1/extra");
}

#[test]
fn claude_subscription_headers_are_forwarded() {
    for allowed in [
        "x-app",
        "X-App",
        "x-claude-code-session-id",
        "X-Claude-Code-Tool",
        "x-claude-1p-request-class",
        "X-Claude-1p-Request-Class",
    ] {
        assert!(request_header_allowed(allowed), "{allowed}");
    }
    for denied in ["x-claude-other", "x-claude-code", "x-claudecode-x"] {
        assert!(!request_header_allowed(denied), "{denied}");
    }
    let filtered = filter_request_headers([
        ("X-App", "cli"),
        ("x-claude-code-session-id", "session-1"),
        ("X-Claude-1p-Request-Class", "class-1"),
        ("x-claude-other", "drop"),
    ]);
    assert_eq!(
        filtered,
        vec![
            ("X-App", "cli"),
            ("x-claude-code-session-id", "session-1"),
            ("X-Claude-1p-Request-Class", "class-1"),
        ]
    );

    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let proxy = gateway_server(&server);
    let request = simple_request(
        "GET",
        "/v1/models",
        "X-App: cli\r\n\
         x-claude-code-session-id: session-1\r\n\
         X-Claude-Code-Tool: tool-1\r\n\
         X-Claude-1p-Request-Class: class-1\r\n\
         X-Claude-Other: drop-me\r\n",
        "",
    );
    let answer = send(&proxy, &request);
    assert_eq!(status_of(&answer), 200, "{answer:?}");
    let recorded = server.requests();
    assert_eq!(recorded[0].header("x-app"), Some("cli"));
    assert_eq!(
        recorded[0].header("x-claude-code-session-id"),
        Some("session-1")
    );
    assert_eq!(recorded[0].header("x-claude-code-tool"), Some("tool-1"));
    assert_eq!(
        recorded[0].header("x-claude-1p-request-class"),
        Some("class-1")
    );
    assert!(recorded[0].header("x-claude-other").is_none());
}

#[test]
fn parallel_401_renewals_are_coalesced() {
    let new_auth = format!("Bearer {NEW_SECRET}");
    let new_auth_reply = new_auth.clone();
    let server = MockServer::start(Box::new(move |_, recorded| {
        if recorded.header("authorization") == Some(new_auth_reply.as_str()) {
            ok_response("{\"ok\":true}")
        } else {
            Reply::Bytes(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec())
        }
    }));
    let file = login_file(
        Source::ClaudeSubscription,
        Protocol::Anthropic,
        &server.origin(),
        REAL_SECRET,
    );
    let config = UpstreamConfigMarker::from_login(&file).expect("upstream config");
    let started = Gate::new();
    let release = Gate::new();
    let proxy = Server::new(&config).expect("proxy server");
    let renewal = Arc::new(GatedRenewal {
        calls: AtomicUsize::new(0),
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        next: secret(NEW_SECRET),
        control: proxy.control(),
    });
    let proxy = proxy.with_renewal(Arc::clone(&renewal) as Arc<dyn Renewal>);
    let request = simple_request(
        "POST",
        "/v1/messages?beta=true",
        "Content-Type: application/json\r\n",
        "{}",
    );
    let first = {
        let proxy = proxy.clone();
        let request = request.clone();
        thread::spawn(move || send(&proxy, &request))
    };
    let second = thread::spawn(move || send(&proxy, &request));
    started.wait();
    pohunek_test_support::wait::poll_until("both 401 requests to reach the origin", || {
        (server.request_count() >= 2).then_some(())
    });
    release.release();
    let first = first.join().expect("first request thread");
    let second = second.join().expect("second request thread");
    assert_eq!(status_of(&first), 200, "{first:?}");
    assert_eq!(status_of(&second), 200, "{second:?}");
    assert_eq!(renewal.calls.load(Ordering::SeqCst), 1);
    let old_auth = format!("Bearer {REAL_SECRET}");
    let recorded = server.requests();
    assert_eq!(recorded.len(), 4);
    assert_eq!(
        recorded
            .iter()
            .filter(|request| request.header("authorization") == Some(old_auth.as_str()))
            .count(),
        2
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|request| request.header("authorization") == Some(new_auth.as_str()))
            .count(),
        2
    );
}

#[test]
fn close_framed_response_completes_chunked_body() {
    let body = "close-framed-body-".repeat(500);
    let reply_body = body.clone();
    let server = MockServer::start(Box::new(move |_, _| {
        Reply::Bytes(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n{reply_body}").into_bytes(),
        )
    }));
    let proxy = gateway_server(&server);
    let answer = send(&proxy, &simple_request("GET", "/v1/models", "", ""));
    assert_eq!(status_of(&answer), 200, "{answer:?}");
    let (head, chunked_body) = response_head_body(&answer);
    let lower_head = head.to_ascii_lowercase();
    assert!(lower_head.contains("transfer-encoding: chunked"), "{head}");
    assert!(answer.ends_with(b"0\r\n\r\n"), "missing final chunk");
    assert_eq!(decode_chunked_body(&chunked_body), body.as_bytes());
}

#[test]
fn upstream_protocol_header_and_base_path_mapping() {
    let server = MockServer::start(Box::new(|_, _| ok_response("{\"ok\":true}")));
    let mut file = login_file(
        Source::Gateway,
        Protocol::Anthropic,
        &server.origin(),
        REAL_SECRET,
    );
    file.base_path = "/proxy/v1".to_owned();
    let config = UpstreamConfigMarker::from_login(&file).expect("upstream config");
    let proxy = Server::new(&config).expect("proxy server");
    let answer = send(
        &proxy,
        &simple_request(
            "POST",
            "/v1/messages",
            "Content-Type: application/json\r\n",
            "{}",
        ),
    );
    assert_eq!(status_of(&answer), 200, "{answer:?}");
    let recorded = server.requests();
    assert_eq!(recorded[0].target, "/proxy/v1/messages");
    assert_eq!(recorded[0].header("x-api-key"), Some(REAL_SECRET));
    assert!(recorded[0].header("authorization").is_none());
}

struct PlainUpstream {
    _listener: TcpListener,
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PlainUpstream {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind plain upstream");
        let addr = listener.local_addr().expect("plain upstream address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_listener = listener.try_clone().expect("clone listener");
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || loop {
            match thread_listener.accept() {
                Ok(_) if thread_stop.load(Ordering::Relaxed) => break,
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .expect("plain upstream read timeout");
                    stream
                        .set_write_timeout(Some(Duration::from_secs(10)))
                        .expect("plain upstream write timeout");
                    let Ok(request) = read_request(&mut stream) else {
                        continue;
                    };
                    thread_requests
                        .lock()
                        .expect("requests lock")
                        .push(RecordedRequest {
                            method: request.method,
                            target: request.target,
                            headers: request.headers,
                            body: request.body,
                        });
                    let _ = stream.write_all(&ok_bytes("{\"ok\":true}"));
                    let _ = stream.flush();
                }
                Err(_) => break,
            }
        });
        Self {
            _listener: listener,
            addr,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("requests lock").clone()
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }
}

impl Drop for PlainUpstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // The listener is blocking; one connection to it wakes the accept loop
        // so it observes the stop flag and leaves.
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Builds the on-disk JSON the daemon writes for a gateway login.
fn daemon_gateway_login_json(
    upstream: &PlainUpstream,
    base_path: &str,
    extra_paths: &[&str],
    secret_value: Option<&str>,
) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert("format".to_owned(), serde_json::json!(1));
    object.insert(
        "id".to_owned(),
        serde_json::json!("01900000-0000-7000-8000-000000000001"),
    );
    object.insert("name".to_owned(), serde_json::json!("gateway"));
    object.insert("source".to_owned(), serde_json::json!("gateway"));
    object.insert("protocol".to_owned(), serde_json::json!("responses"));
    object.insert(
        "origin".to_owned(),
        serde_json::json!(format!("http://127.0.0.1:{}", upstream.addr.port())),
    );
    object.insert("base_path".to_owned(), serde_json::json!(base_path));
    object.insert("extra_paths".to_owned(), serde_json::json!(extra_paths));
    object.insert("addresses".to_owned(), serde_json::json!(["127.0.0.1"]));
    object.insert("auth".to_owned(), serde_json::json!("default"));
    object.insert("models".to_owned(), serde_json::json!([]));
    if let Some(value) = secret_value {
        object.insert("secret".to_owned(), serde_json::json!(value));
    }
    object.insert(
        "created_at".to_owned(),
        serde_json::json!("2026-12-26T00:00:00Z"),
    );
    serde_json::Value::Object(object)
}

/// Builds the proxy configuration through the real grant of a stored login.
fn config_from_login_file(file: &LoginFile) -> UpstreamConfigMarker {
    UpstreamConfigMarker {
        source: file.source,
        protocol: file.protocol,
        grant: file.grant().expect("grant"),
        test_origin: file.test_origin.clone(),
        test_ca: file.test_ca.clone(),
    }
}

#[test]
fn daemon_login_file_plain_http_gateway_with_base_path_reaches_upstream() {
    let upstream = PlainUpstream::start();
    let json = daemon_gateway_login_json(&upstream, "/team-a", &[], Some(REAL_SECRET));
    let file: LoginFile = serde_json::from_value(json).expect("stored login file");
    let config = config_from_login_file(&file);
    assert_eq!(config.grant.base_path, "/team-a");
    let proxy = Server::with_options(
        &config,
        Options {
            leak_check: true,
            no_key: false,
        },
    )
    .expect("proxy server");
    let answer = send(
        &proxy,
        &simple_request(
            "POST",
            "/v1/responses",
            "Content-Type: application/json\r\n",
            "{\"input\":\"hello\"}",
        ),
    );
    assert_eq!(status_of(&answer), 200, "{answer:?}");
    let (head, body) = response_head_body(&answer);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(body, b"{\"ok\":true}");
    let recorded = upstream.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(recorded[0].target, "/team-a/responses");
    assert_eq!(recorded[0].body, b"{\"input\":\"hello\"}");
    assert_eq!(
        recorded[0].header_values("authorization"),
        vec![format!("Bearer {REAL_SECRET}").as_str()]
    );
}

#[test]
fn daemon_login_file_no_key_gateway_serves_and_drop_token_revokes() {
    let upstream = PlainUpstream::start();
    let json = daemon_gateway_login_json(&upstream, "/v1", &[], None);
    let file: LoginFile = serde_json::from_value(json).expect("stored login file");
    assert!(file.secret.is_none());
    let config = config_from_login_file(&file);
    assert!(config.grant.credential.is_none());
    let proxy = Server::with_options(
        &config,
        Options {
            leak_check: false,
            no_key: true,
        },
    )
    .expect("proxy server");
    let allowed = send(
        &proxy,
        &simple_request("POST", "/v1/responses", "", "{\"input\":\"hello\"}"),
    );
    assert_eq!(status_of(&allowed), 200, "{allowed:?}");
    let recorded = upstream.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(recorded[0].target, "/v1/responses");
    assert!(recorded[0].header("authorization").is_none());
    assert!(recorded[0].header("x-api-key").is_none());
    assert!(recorded[0].header("x-goog-api-key").is_none());

    proxy.control().drop_token();
    let denied = send(
        &proxy,
        &simple_request("POST", "/v1/responses", "", "{\"input\":\"hello\"}"),
    );
    assert_eq!(status_of(&denied), 403, "{denied:?}");
    assert_eq!(upstream.request_count(), 1);
}

#[test]
fn daemon_login_file_extra_paths_through_real_proxy() {
    let upstream = PlainUpstream::start();
    let json = daemon_gateway_login_json(&upstream, "", &["GET /custom/health"], Some(REAL_SECRET));
    let file: LoginFile = serde_json::from_value(json).expect("stored login file");
    assert_eq!(file.extra_paths, vec!["GET /custom/health"]);
    let config = config_from_login_file(&file);
    let proxy = Server::with_options(
        &config,
        Options {
            leak_check: true,
            no_key: false,
        },
    )
    .expect("proxy server");
    let allowed = send(&proxy, &simple_request("GET", "/custom/health", "", ""));
    assert_eq!(status_of(&allowed), 200, "{allowed:?}");
    let recorded = upstream.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].method, "GET");
    assert_eq!(recorded[0].target, "/custom/health");
    assert_eq!(
        recorded[0].header_values("authorization"),
        vec![format!("Bearer {REAL_SECRET}").as_str()]
    );

    let denied = send(&proxy, &simple_request("POST", "/custom/health", "", "{}"));
    assert_eq!(status_of(&denied), 403, "{denied:?}");
    assert_eq!(upstream.request_count(), 1);
}

#[test]
fn upstream_marks_stand_in_origins_in_test_builds() {
    let config = UpstreamConfigMarker::from_login(&login_file(
        Source::Gateway,
        Protocol::Responses,
        "https://api.example.test",
        REAL_SECRET,
    ))
    .expect("upstream config");
    let upstream = Upstream::new(&config).expect("upstream");
    assert_eq!(upstream.host(), "api.example.test");
    assert_eq!(upstream.port(), 443);
    assert_eq!(
        pohunek_sandbox::login::upstream::STAND_IN_ORIGINS_MARKER,
        "pohunek-stand-in-origins"
    );
    let format_debug = format!("{upstream:?}");
    assert!(!format_debug.contains(REAL_SECRET));
}
