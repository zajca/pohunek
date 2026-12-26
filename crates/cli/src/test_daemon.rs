//! Fixture daemon for in-crate lifecycle scenarios.
//!
//! It answers `daemon.health` on every connection and holds the reply to the
//! first other request until the test releases it, so a scenario on a paused
//! clock decides when the daemon answers. A fixture started with a capability
//! snapshot also answers `host.inspect` itself, so the held request is the one
//! after the capability check.

use pohunek_test_support::env::TestEnv;
use protocol::{ProtocolError, Request, Response, PROTOCOL_VERSION};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::paths::Paths;

/// A lifecycle request the fixture received, and whether it travelled on the
/// first connection the client opened (the shared connection).
#[derive(Debug)]
pub(crate) struct Received {
    pub(crate) request: Request,
    pub(crate) on_shared_connection: bool,
}

/// A fixture daemon holding the reply to its first lifecycle request.
pub(crate) struct HeldDaemon {
    pub(crate) paths: Paths,
    received: mpsc::UnboundedReceiver<Received>,
    release: Option<oneshot::Sender<()>>,
    accept: JoinHandle<()>,
    _env: TestEnv,
}

impl HeldDaemon {
    /// Binds the fixture on a private socket; `result` answers the lifecycle
    /// request once released.
    pub(crate) fn start(result: Value) -> Self {
        Self::bind(result, None, None)
    }

    /// Like [`Self::start`], and `host.inspect` is answered with `inspect`
    /// instead of being held.
    pub(crate) fn start_answering_inspect(result: Value, inspect: Value) -> Self {
        Self::bind(result, Some(inspect), None)
    }

    /// Like [`Self::start`], and `method` is answered immediately with `answer`
    /// instead of being held.
    pub(crate) fn start_answering(result: Value, method: &'static str, answer: Value) -> Self {
        Self::bind(result, None, Some((method, answer)))
    }

    fn bind(result: Value, inspect: Option<Value>, canned: Option<(&'static str, Value)>) -> Self {
        let (env, paths, socket) = private_paths();
        // Binding before the command runs is the readiness signal.
        let listener = UnixListener::bind(&socket).expect("bind fixture daemon");
        let (received_tx, received) = mpsc::unbounded_channel();
        let (release, release_rx) = oneshot::channel::<()>();
        let release_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
        let accept = tokio::spawn(async move {
            let mut connection = 0_usize;
            loop {
                let (stream, _) = listener.accept().await.expect("accept control client");
                tokio::spawn(serve_connection(
                    stream,
                    connection == 0,
                    result.clone(),
                    inspect.clone(),
                    canned.clone(),
                    received_tx.clone(),
                    std::sync::Arc::clone(&release_rx),
                ));
                connection += 1;
            }
        });
        Self {
            paths,
            received,
            release: Some(release),
            accept,
            _env: env,
        }
    }

    /// Waits for the first lifecycle request.
    pub(crate) async fn request(&mut self) -> Received {
        self.received
            .recv()
            .await
            .expect("the fixture daemon received a lifecycle request")
    }

    /// Lets the daemon answer the held request.
    pub(crate) fn release(&mut self) {
        // A scenario that ended earlier dropped the receiver already.
        let _ = self
            .release
            .take()
            .expect("the reply is released once")
            .send(());
    }
}

impl Drop for HeldDaemon {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// A private environment with the paths of a daemon whose socket is not bound
/// yet.
fn private_paths() -> (TestEnv, Paths, std::path::PathBuf) {
    let env = TestEnv::new().expect("create the hermetic test environment");
    let socket = env
        .socket_path("daemon.sock")
        .expect("socket path fits the sun_path limit");
    let root = socket.parent().expect("socket parent").to_path_buf();
    let paths = Paths {
        runtime_dir: root.clone(),
        socket: socket.clone(),
        data_dir: root.join("data"),
        log_dir: root.join("logs"),
        cache_dir: root.join("cache"),
        config_home: root.join("config-home"),
        config_dir: root.join("config"),
        origin_source: pohunek_client::OriginSource::Omitted,
    };
    (env, paths, socket)
}

/// A fixture daemon that answers each request at once with what `answer` gives
/// for it; `daemon.health` is answered by the fixture itself.
pub(crate) struct ScriptedDaemon {
    pub(crate) paths: Paths,
    accept: JoinHandle<()>,
    _env: TestEnv,
}

impl ScriptedDaemon {
    pub(crate) fn start(answer: impl Fn(&Request) -> Value + Send + Sync + 'static) -> Self {
        Self::start_refusing(move |request| Ok(answer(request)))
    }

    /// [`Self::start`] for a fixture that also refuses requests.
    pub(crate) fn start_refusing(
        answer: impl Fn(&Request) -> Result<Value, ProtocolError> + Send + Sync + 'static,
    ) -> Self {
        let (env, paths, socket) = private_paths();
        let listener = UnixListener::bind(&socket).expect("bind fixture daemon");
        let answer = std::sync::Arc::new(answer);
        let accept = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("accept control client");
                let answer = std::sync::Arc::clone(&answer);
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    while stream.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let request: Request = serde_json::from_str(&line).expect("decode request");
                        line.clear();
                        let value = if request.method() == protocol::method::DAEMON_HEALTH {
                            Ok(health())
                        } else {
                            answer(&request)
                        };
                        reply(&mut stream, &request, value).await;
                    }
                });
            }
        });
        Self {
            paths,
            accept,
            _env: env,
        }
    }
}

impl Drop for ScriptedDaemon {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

fn health() -> Value {
    json!({
        "status": "ok",
        "daemon_version": "fixture",
        "protocol_version": PROTOCOL_VERSION.get()
    })
}

/// Answers `request` with `value`; the client may have closed the connection.
async fn reply(
    stream: &mut BufReader<UnixStream>,
    request: &Request,
    value: Result<Value, ProtocolError>,
) {
    let version = request.version_range().maximum();
    let id = request.id().to_owned();
    let response = match value {
        Ok(value) => Response::ok(version, id, value),
        Err(error) => Response::err(version, id, error),
    }
    .expect("valid response");
    let mut encoded = serde_json::to_vec(&response).expect("encode response");
    encoded.push(b'\n');
    let _ = stream.get_mut().write_all(&encoded).await;
}

async fn serve_connection(
    stream: UnixStream,
    shared: bool,
    result: Value,
    inspect: Option<Value>,
    canned: Option<(&'static str, Value)>,
    received: mpsc::UnboundedSender<Received>,
    release: std::sync::Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
) {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let request: Request = serde_json::from_str(&line).expect("decode request");
        let value = if request.method() == protocol::method::DAEMON_HEALTH {
            health()
        } else if let (protocol::method::HOST_INSPECT, Some(inspect)) = (request.method(), &inspect)
        {
            inspect.clone()
        } else if let Some((_, answer)) = canned
            .as_ref()
            .filter(|(method, _)| *method == request.method())
        {
            answer.clone()
        } else {
            let held = release.lock().await.take();
            let id = request.id().to_owned();
            let version = request.version_range().maximum();
            let _ = received.send(Received {
                request,
                on_shared_connection: shared,
            });
            if let Some(held) = held {
                // The client may have given up already; a dropped sender
                // ends the wait as well.
                let _ = held.await;
            }
            let response = Response::ok(version, id, result.clone()).expect("valid response");
            let mut encoded = serde_json::to_vec(&response).expect("encode response");
            encoded.push(b'\n');
            // The client may have closed the connection.
            let _ = stream.get_mut().write_all(&encoded).await;
            continue;
        };
        let response = Response::ok(
            request.version_range().maximum(),
            request.id().to_owned(),
            value,
        )
        .expect("valid response");
        let mut encoded = serde_json::to_vec(&response).expect("encode response");
        encoded.push(b'\n');
        stream
            .get_mut()
            .write_all(&encoded)
            .await
            .expect("write response");
    }
}
