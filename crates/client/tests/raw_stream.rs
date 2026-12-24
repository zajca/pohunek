use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use pohunek_client::protocol::AttachHeader;
use pohunek_client::{
    attach_raw_local_with_options, attach_raw_tcp_addr_with_options, attach_raw_with_options,
    ClientOptions, OriginSource, RawStream,
};
use pohunek_test_support::env::TestEnv;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const HOST: &str = "build-box";

/// Options that send no request origin, so a test result never depends on the
/// `POHUNEK_*` variables of the developer's own session.
fn no_origin_options() -> ClientOptions {
    ClientOptions::default().with_origin_source(OriginSource::Omitted)
}

#[derive(Debug)]
struct UnixRawDaemon {
    socket_path: PathBuf,
    captured: oneshot::Receiver<CapturedRawStream>,
    task: JoinHandle<()>,
    _socket_file: SocketFile,
}

#[derive(Debug)]
struct TcpRawDaemon {
    addr: SocketAddr,
    captured: oneshot::Receiver<CapturedRawStream>,
    task: JoinHandle<()>,
}

#[derive(Debug)]
struct CapturedRawStream {
    header_line: String,
    body: Vec<u8>,
}

/// A Unix socket path inside a private test root, which is removed with its
/// socket when the value drops.
///
/// [`TestEnv::socket_path`] checks the path against the 104-byte Darwin
/// `sun_path` limit, which a path below macOS's per-user temporary directory
/// would exceed.
#[derive(Debug)]
struct SocketFile {
    path: PathBuf,
    _env: TestEnv,
}

impl SocketFile {
    fn new() -> Self {
        let env = TestEnv::new().expect("create the hermetic test environment");
        let path = env
            .socket_path("daemon.sock")
            .expect("socket path fits the sun_path limit");
        Self { path, _env: env }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[tokio::test]
async fn raw_stream_attach_raw_local_writes_attach_header_before_unframed_bytes() {
    let daemon = spawn_unix_raw_daemon();
    let body = vec![0x00, b'p', b't', b'y', b'\n', 0xff, b'x'];

    let raw =
        attach_raw_local_with_options(&daemon.socket_path, "stream-local", no_origin_options())
            .await
            .expect("connect local attach stream");
    match raw {
        RawStream::Local(mut stream) => {
            stream.write_all(&body).await.expect("write raw body");
            stream.shutdown().await.expect("close raw stream");
        }
        RawStream::Remote(_) => panic!("local attach stream returned remote stream"),
        _ => panic!("local attach stream returned unknown stream"),
    }

    assert_captured(
        &daemon
            .captured
            .await
            .expect("daemon captured local attach stream"),
        "stream-local",
        &body,
    );
    daemon.task.await.expect("raw unix daemon task completed");
}

#[tokio::test]
async fn raw_stream_attach_raw_routes_local_host_to_unix_socket_and_writes_attach_header() {
    let daemon = spawn_unix_raw_daemon();
    let body = b"local-routing-bytes".to_vec();

    let raw = attach_raw_with_options(
        "local",
        &daemon.socket_path,
        "stream-routed-local",
        no_origin_options(),
    )
    .await
    .expect("connect routed local attach stream");
    match raw {
        RawStream::Local(mut stream) => {
            stream.write_all(&body).await.expect("write raw body");
            stream.shutdown().await.expect("close raw stream");
        }
        RawStream::Remote(_) => panic!("routed local attach stream returned remote stream"),
        _ => panic!("routed local attach stream returned unknown stream"),
    }

    assert_captured(
        &daemon
            .captured
            .await
            .expect("daemon captured routed local attach stream"),
        "stream-routed-local",
        &body,
    );
    daemon.task.await.expect("raw unix daemon task completed");
}

#[tokio::test]
async fn raw_stream_attach_raw_tcp_addr_writes_attach_header_before_unframed_bytes() {
    let daemon = spawn_tcp_raw_daemon().await;
    let body = vec![b'r', b'e', b'm', b'o', b't', b'e', 0x00, 0xfe, b'\n'];

    let raw =
        attach_raw_tcp_addr_with_options(HOST, daemon.addr, "stream-remote", no_origin_options())
            .await
            .expect("connect tcp attach stream");
    match raw {
        RawStream::Remote(mut stream) => {
            stream.write_all(&body).await.expect("write raw body");
            stream.shutdown().await.expect("close raw stream");
        }
        RawStream::Local(_) => panic!("tcp attach stream returned local stream"),
        _ => panic!("tcp attach stream returned unknown stream"),
    }

    assert_captured(
        &daemon
            .captured
            .await
            .expect("daemon captured tcp attach stream"),
        "stream-remote",
        &body,
    );
    daemon.task.await.expect("raw tcp daemon task completed");
}

fn spawn_unix_raw_daemon() -> UnixRawDaemon {
    let socket_file = SocketFile::new();
    let socket_path = socket_file.path().to_path_buf();
    let listener = UnixListener::bind(&socket_path).expect("bind unix raw test daemon");
    let (captured_tx, captured) = oneshot::channel();

    let task = tokio::spawn(async move {
        let (stream, _addr) = listener.accept().await.expect("accept unix raw client");
        capture_raw_stream(stream, captured_tx).await;
    });

    UnixRawDaemon {
        socket_path,
        captured,
        task,
        _socket_file: socket_file,
    }
}

async fn spawn_tcp_raw_daemon() -> TcpRawDaemon {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind tcp raw test daemon");
    let addr = listener.local_addr().expect("read tcp raw daemon address");
    let (captured_tx, captured) = oneshot::channel();

    let task = tokio::spawn(async move {
        let (stream, _addr) = listener.accept().await.expect("accept tcp raw client");
        capture_raw_stream(stream, captured_tx).await;
    });

    TcpRawDaemon {
        addr,
        captured,
        task,
    }
}

async fn capture_raw_stream<S>(stream: S, captured_tx: oneshot::Sender<CapturedRawStream>)
where
    S: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(stream);
    let mut header_line = String::new();
    reader
        .read_line(&mut header_line)
        .await
        .expect("read attach header line");

    let mut body = Vec::new();
    reader
        .read_to_end(&mut body)
        .await
        .expect("read raw attach body");

    captured_tx
        .send(CapturedRawStream {
            header_line: trim_line_end(&header_line).to_owned(),
            body,
        })
        .expect("send captured raw stream to test");
}

fn assert_captured(captured: &CapturedRawStream, expected_stream_id: &str, expected_body: &[u8]) {
    let header: AttachHeader =
        serde_json::from_str(&captured.header_line).expect("parse captured attach header");
    assert_eq!(header.attach, expected_stream_id);
    assert_eq!(captured.body, expected_body);
}

fn trim_line_end(line: &str) -> &str {
    line.trim_end_matches('\n').trim_end_matches('\r')
}

/// A target that accepts a part stream and then neither answers nor reads ends
/// the send after the idle limit.
#[tokio::test]
async fn a_silent_peer_ends_the_send_of_a_move_part() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let accepted = tokio::spawn(async move { listener.accept().await });
    let stream = pohunek_client::attach_raw_tcp_addr("box", address, "move-silent")
        .await
        .expect("attach");
    let _held = accepted.await.expect("join").expect("accept");

    // No real waiting: the limit passes as soon as nothing else can happen.
    tokio::time::pause();
    let mut content: &[u8] = b"part";
    let error = stream
        .send_move_part(&mut content, std::time::Duration::from_secs(30))
        .await
        .expect_err("nobody answers");
    assert!(
        matches!(&error, pohunek_client::ClientError::Io(io) if io.kind() == std::io::ErrorKind::TimedOut),
        "{error:?}"
    );
}
