//! End-to-end privacy sentinel test (Durable Session Workers RFC, Definition
//! of Done item 4: `docs/design/durable-session-workers-rfc.md` "Required
//! work before merge").
//!
//! Drives one real `pohunek-sessiond`-backed session with a distinct,
//! searchable sentinel in every channel the RFC's privacy model draws a line
//! around — prompt, argv, environment, terminal output, and a reported native
//! id ("hook value") — then scans every durable artifact the daemon and
//! worker produce: the logical store (`metadata.jsonl`), every worker
//! journal, the append-only event log, the worker's own structured log, and
//! the daemon's own structured log. Only the sentinels the design explicitly
//! permits (RFC §10.2 "launch stores the existing structural snapshot... it
//! never stores profile environment variables or initial input"; RFC §10.1
//! "immutable launch native reference, when captured") may appear, and only
//! in the artifact the design permits them in; everything else must be
//! absent everywhere (RFC §22 "structured logs never include environment
//! values, prompt/input bytes, terminal bytes, data tokens, controller
//! tokens, or native reference values").

// Rust guideline compliant 2026-09-22

#[path = "support/official_runtimes.rs"]
mod official_runtimes;
#[path = "support/root_reporter.rs"]
mod root_reporter;
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use protocol::{
    method, AttachHeader, ProcessStartIdentity, ReportSequence, Request as ProtocolRequest,
    Response, SessionAttachParams, SessionAttachResult, SessionInfo, SessionNewParams,
    SessionReportNativeIdParams, SessionReportNativeIdResult, SessionState, SessionStopResult,
};
use sha2::Digest as _;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio_util::codec::{Framed, LinesCodec};

use pohunek_daemon::api::{ControlServer, DaemonState, HealthInfo};
use pohunek_daemon::events::{spawn_drain, EventLog};
use pohunek_daemon::governance::HostGovernanceService;
use pohunek_daemon::procwatch::{HostInspector, ProcessInspector};
use pohunek_daemon::runtime::{SubprocessWorkerEnvironment, SubprocessWorkerLauncher};
use pohunek_daemon::session::{SessionRegistry, SessionRegistryConfig};
use pohunek_platform::paths::WORKER_SOCKET_NAME;
use pohunek_test_support::worker_binary;

// Sessions use the production stop grace, `SessionRegistryConfig::default()`:
// a shorter grace reaches the forced-stop path on a loaded host, and no test
// here is about the grace.

struct Request;

impl Request {
    fn make(id: &str, method: &str, params: serde_json::Value) -> ProtocolRequest {
        ProtocolRequest::new(id, method, params).expect("valid integration-test request")
    }
}

/// A private directory for one test, removed with its contents when the
/// returned guard drops, so parallel `#[tokio::test]` runs never collide.
fn temp_dir(tag: &str) -> tempfile::TempDir {
    pohunek_test_support::tempdir_with_prefix(&format!("ph-{tag}-"))
        .expect("create the test directory")
}

async fn governance_service(socket: &Path) -> Arc<HostGovernanceService> {
    let state_root = socket
        .parent()
        .expect("test socket has an isolated parent")
        .join("state");
    Arc::new(
        HostGovernanceService::open(state_root)
            .await
            .expect("open real isolated host-governance service"),
    )
}

/// Connect a line-framed client to the daemon's control socket.
async fn connect(socket: &Path) -> Framed<UnixStream, LinesCodec> {
    for _ in 0..50 {
        if let Ok(stream) = UnixStream::connect(socket).await {
            return Framed::new(stream, LinesCodec::new());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("could not connect to test socket {}", socket.display());
}

/// Send one request line and read the matching response line.
async fn exchange(
    framed: &mut Framed<UnixStream, LinesCodec>,
    request: &ProtocolRequest,
) -> Response {
    let line = serde_json::to_string(request).expect("serialize request");
    framed.send(line).await.expect("send");
    let reply = framed
        .next()
        .await
        .expect("a response line")
        .expect("response framing ok");
    serde_json::from_str(&reply).expect("parse response")
}

fn ok_payload(response: Response) -> serde_json::Value {
    response
        .into_result()
        .unwrap_or_else(|err| panic!("expected ok, got error: {err}"))
}

fn process_start_identity(pid: u32) -> ProcessStartIdentity {
    let identity = HostInspector::new()
        .identity(pid)
        .expect("inspect child process identity")
        .expect("child process is live");
    ProcessStartIdentity::new(identity.start_identity.get())
}

/// Open a raw attach stream: a fresh connection carrying only the attach
/// header, after which the socket is a pure byte pipe to the PTY.
async fn open_attach_stream(socket: &Path, stream_id: &str) -> UnixStream {
    let mut raw = UnixStream::connect(socket)
        .await
        .expect("connect raw attach stream");
    let header = serde_json::to_string(&AttachHeader {
        attach: stream_id.to_owned(),
    })
    .expect("serialize attach header");
    raw.write_all(header.as_bytes())
        .await
        .expect("send attach header");
    raw.write_all(b"\n").await.expect("terminate attach header");
    raw
}

/// Read from `stream` into one cumulative buffer until every marker in
/// `markers` has appeared as a contiguous byte sequence, proving the
/// sentinels really flowed through the PTY before we assert they never land
/// anywhere durable. A single read syscall can (and here, does) deliver both
/// the child's immediate output and its echo of the injected prompt in one
/// chunk, so checking markers one read-loop at a time — instead of
/// accumulating across all of them — would silently drop whichever marker
/// arrived alongside the first.
async fn read_until_markers(stream: &mut UnixStream, markers: &[&[u8]]) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut collected = Vec::new();
        let mut buf = [0_u8; 1024];
        loop {
            if markers.iter().all(|marker| {
                collected
                    .windows(marker.len())
                    .any(|window| window == *marker)
            }) {
                return collected;
            }
            let n = stream.read(&mut buf).await.expect("read raw stream");
            assert_ne!(n, 0, "raw stream closed before every marker arrived");
            collected.extend_from_slice(&buf[..n]);
        }
    })
    .await
    .expect("every marker arrives before timeout")
}

/// Concatenates every regular file under `dir` (recursively), sorted by path
/// for determinism. A missing directory yields an empty scan, not an error,
/// since some artifacts (e.g. the worker's own log dir) only exist once the
/// worker has actually started.
fn collect_dir_bytes(dir: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            out.extend(collect_dir_bytes(&path));
        } else if let Ok(bytes) = std::fs::read(&path) {
            out.extend(bytes);
            out.push(b'\n');
        }
    }
    out
}

/// Sends one identity-hook request to a live worker's private socket.
///
/// The worker binds a private report to the process it names, and this test
/// process is unrelated to the managed runtime, so the report is expected to be
/// rejected. Returns the worker's `ok` answer.
async fn send_worker_identity_hook(
    runtime_root: &Path,
    session_id: &str,
    request: serde_json::Value,
) -> bool {
    let control = runtime_root.join(session_id).join(WORKER_SOCKET_NAME);
    let socket = pohunek_platform::paths::worker_hook_socket(&control);
    let stream = tokio::net::UnixStream::connect(&socket)
        .await
        .expect("connect worker hook socket");
    let (reader, mut writer) = stream.into_split();
    let mut encoded = serde_json::to_vec(&request).expect("encode hook request");
    encoded.push(b'\n');
    writer
        .write_all(&encoded)
        .await
        .expect("write hook request");
    let mut answer = String::new();
    tokio::io::BufReader::new(reader)
        .read_line(&mut answer)
        .await
        .expect("read hook response");
    serde_json::from_str::<serde_json::Value>(&answer)
        .expect("decode hook response")
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Polls `collect_dir_bytes(dir)` until it contains `marker`, so the scan
/// below never races the worker's own (separate-process, separately-flushed)
/// journal and log writers.
async fn wait_for_dir_containing(dir: &Path, marker: &[u8]) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let bytes = collect_dir_bytes(dir);
            if bytes.windows(marker.len()).any(|window| window == marker) {
                return bytes;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{} never contained marker {}",
            dir.display(),
            String::from_utf8_lossy(marker)
        )
    })
}

/// Spawn the control server with a worker-backed [`SessionRegistry`] talking
/// to the real `pohunek-sessiond` binary, mirroring
/// `health_socket.rs::spawn_server_with_config`. Notifications are left
/// unwired since this scan only exercises session lifecycle methods. Returns
/// the worker's own XDG home (short-named, per the socket-path-length
/// comment below) so the caller can scan the worker's journal and structured
/// log directly.
async fn spawn_worker_backed_server(
    socket: &Path,
    version: &str,
    config: SessionRegistryConfig,
) -> (
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
    tempfile::TempDir,
) {
    spawn_worker_backed_server_with(socket, version, config, None).await
}

/// [`spawn_worker_backed_server`] whose registry is the production one over a
/// plugin root next to `socket`, holding the official Codex, Claude and
/// Hermes packages that `catalog` authorizes.
async fn spawn_worker_backed_server_with(
    socket: &Path,
    version: &str,
    mut config: SessionRegistryConfig,
    official: Option<&official_runtimes::OfficialCatalog>,
) -> (
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
    tempfile::TempDir,
) {
    let socket_dir = socket.parent().expect("test socket has a parent");
    if let Some(catalog) = official {
        config = catalog.configure(config, socket_dir.join("plugins"));
    }
    let event_log_dir = config.event_log_dir.clone();
    // Short prefix: the worker's own control socket nests several directories
    // below this home (`<runtime_home>/pohunek/workers/<session>/control.sock`),
    // and `AF_UNIX` paths are capped at ~108 bytes.
    let worker_home_dir =
        pohunek_test_support::tempdir_with_prefix("pw-h-").expect("create the worker home");
    let worker_home = worker_home_dir.path().to_path_buf();
    let worker_environment = SubprocessWorkerEnvironment {
        runtime_home: worker_home.join("runtime"),
        state_home: worker_home.join("state"),
        data_home: worker_home.join("data"),
        config_home: worker_home.join("config"),
        cache_home: worker_home.join("cache"),
        home: worker_home.clone(),
        daemon_socket: socket.to_path_buf(),
    };
    config.socket_path = Some(socket.to_path_buf());
    config.worker_runtime_root = Some(worker_environment.runtime_home.join("pohunek/workers"));
    config.worker_state_root = Some(worker_environment.state_home.join("pohunek/workers"));
    config.supervision = Some(
        worker_environment
            .supervision(worker_binary())
            .with_environment_source(support::hermetic_environment_source()),
    );
    let launcher = Arc::new(SubprocessWorkerLauncher::new());
    let registry = match official {
        Some(catalog) => {
            let registry = SessionRegistry::new_production_with_inspector(
                config,
                launcher,
                Arc::new(HostInspector::new()),
            )
            .expect("the production registry opens the plugin root");
            catalog.install(&registry, socket_dir).await;
            registry
        }
        None => SessionRegistry::new_with_launcher_and_inspector(
            config,
            launcher,
            Arc::new(HostInspector::new()),
        ),
    };
    if let Some(event_log_dir) = event_log_dir {
        let log = Arc::new(
            EventLog::open(
                &event_log_dir,
                pohunek_service_config::DEFAULT_EVENT_RETENTION,
            )
            .expect("event log opens"),
        );
        let _drain = spawn_drain(
            log,
            registry.subscribe(),
            tokio_util::sync::CancellationToken::default(),
        );
    }
    let state = DaemonState::new(
        HealthInfo::new(version),
        registry,
        governance_service(socket).await,
        support::overlay_registry(),
        pohunek_daemon::api::OverlaySource::Default,
    );
    let server = ControlServer::bind_with_state(socket, state)
        .await
        .expect("server binds");
    let (tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        server
            .serve(
                pohunek_daemon::api::ConnectionTasks::new(
                    "control_connections",
                    &tokio_util::sync::CancellationToken::new(),
                ),
                async move {
                    let _ = rx.await;
                },
            )
            .await;
    });
    (tx, handle, worker_home_dir)
}

#[tokio::test]
async fn host_governance_inspect_never_exposes_private_governance_coordinates() {
    let socket_dir = temp_dir("governance-privacy-sentinel");
    let socket = socket_dir.path().join("daemon.sock");
    let (shutdown, handle, _worker_home) =
        spawn_worker_backed_server(&socket, "0.0.0", support::hermetic_registry_config()).await;
    let mut client = connect(&socket).await;
    let request = Request::make(
        "governance-privacy-sentinel",
        method::HOST_GOVERNANCE_INSPECT,
        serde_json::Value::Null,
    );
    let payload = ok_payload(exchange(&mut client, &request).await);
    assert_safe_governance_payload(&payload);

    let _ = shutdown.send(());
    let _ = handle.await;
}

#[tokio::test]
async fn daemon_doctor_governance_checks_remain_structurally_redacted() {
    let socket_dir = temp_dir("daemon-doctor-privacy-sentinel");
    let socket = socket_dir.path().join("daemon.sock");
    let (shutdown, handle, _worker_home) =
        spawn_worker_backed_server(&socket, "0.0.0", support::hermetic_registry_config()).await;
    let mut client = connect(&socket).await;
    let request = Request::make(
        "daemon-doctor-privacy-sentinel",
        method::DAEMON_DOCTOR,
        serde_json::Value::Null,
    );
    let payload = ok_payload(exchange(&mut client, &request).await);
    let report: protocol::DaemonDoctorResult =
        serde_json::from_value(payload).expect("typed daemon doctor report");
    let governance = report
        .report
        .checks
        .into_iter()
        .filter(|check| check.name.starts_with("host_"))
        .collect::<Vec<_>>();
    assert_eq!(
        governance
            .iter()
            .map(|check| check.name.as_str())
            .collect::<Vec<_>>(),
        [
            "host_governance_durability",
            "host_identity_stable",
            "host_state_private_storage",
            "host_governance_consistency",
            "host_approval_key",
            "host_governance_quarantine",
        ]
    );
    for check in governance {
        for forbidden in [
            "/",
            "key",
            "signature",
            "proposal",
            "nonce",
            "seed",
            "session",
            "terminal",
        ] {
            assert!(
                !check.detail.to_ascii_lowercase().contains(forbidden),
                "{} detail leaks forbidden {forbidden}",
                check.name
            );
        }
    }

    let _ = shutdown.send(());
    let _ = handle.await;
}

/// Assert the complete safe wire schema recursively, so any added field at the
/// result, enrollment, or owner level fails even when a public identifier's
/// base64url payload happens to contain a forbidden word as a substring.
fn assert_safe_governance_payload(payload: &serde_json::Value) {
    let root = object(payload, "host governance result");
    assert_exact_fields(
        root,
        [
            "approval_key_reference",
            "enrollment",
            "host_id",
            "owner",
            "owner_revision",
            "quarantine",
        ],
        "host governance result",
    );
    assert_public_identifier(root, "host_id", "host_");
    assert_public_identifier(root, "approval_key_reference", "approval_key_");
    let enrollment = root.get("enrollment").expect("enrollment field");
    let owner = root.get("owner").expect("owner field");
    let owner_revision = root.get("owner_revision").expect("owner revision field");
    let quarantine = root.get("quarantine").expect("quarantine field");
    if enrollment.is_null() {
        assert!(owner.is_null(), "never-enrolled host must have no owner");
        assert!(
            owner_revision.is_null(),
            "never-enrolled host must have no owner revision"
        );
        assert!(
            quarantine.is_null(),
            "never-enrolled host must not be quarantined"
        );
        return;
    }

    let enrollment_status = assert_safe_enrollment(enrollment);
    assert_safe_owner(owner);
    assert_required_canonical_revision(owner_revision, "owner_revision");
    assert_quarantine_matches_enrollment(quarantine, enrollment_status);
}

fn assert_safe_enrollment(value: &serde_json::Value) -> &str {
    let enrollment = object(value, "enrollment");
    assert_exact_fields(
        enrollment,
        ["relay_id", "revision", "status"],
        "governance enrollment",
    );
    assert_public_identifier(enrollment, "relay_id", "relay_");
    let status = assert_enrollment_status(enrollment.get("status").expect("enrollment status"));
    assert_required_canonical_revision(
        enrollment.get("revision").expect("enrollment revision"),
        "enrollment revision",
    );
    status
}

fn assert_safe_owner(value: &serde_json::Value) {
    let owner = object(value, "owner");
    assert_exact_fields(owner, ["id", "kind"], "governance owner");
    let kind = owner
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .expect("owner kind is a string");
    let expected_prefix = match kind {
        "principal" => "principal_",
        "team" => "team_",
        other => panic!("owner kind must be principal or team, got {other}"),
    };
    assert_public_identifier(owner, "id", expected_prefix);
}

fn assert_exact_fields<'a>(
    object: &serde_json::Map<String, serde_json::Value>,
    expected: impl IntoIterator<Item = &'a str>,
    context: &str,
) {
    assert_eq!(
        object.keys().cloned().collect::<BTreeSet<_>>(),
        expected.into_iter().map(str::to_owned).collect(),
        "{context} must remain the fixed safe governance projection"
    );
}

fn assert_public_identifier(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    prefix: &str,
) {
    let value = object
        .get(field)
        .and_then(serde_json::Value::as_str)
        .expect("public governance identifier is a string");
    assert!(
        value.starts_with(prefix),
        "{field} must retain its safe public {prefix} identifier form"
    );
}

fn assert_quarantine_matches_enrollment(value: &serde_json::Value, enrollment_status: &str) {
    if enrollment_status != "quarantined" {
        assert!(
            value.is_null(),
            "only quarantined enrollments may expose a quarantine reason"
        );
        return;
    }
    let reason = value
        .as_str()
        .expect("quarantined enrollment must expose a safe public reason");
    assert!(
        matches!(
            reason,
            "host_identity_clone" | "projection_conflict" | "enrollment_conflict"
        ),
        "quarantine must be a known safe public reason"
    );
}

fn assert_enrollment_status(value: &serde_json::Value) -> &str {
    let status = value
        .as_str()
        .expect("enrollment status must be a safe public string");
    assert!(
        matches!(
            status,
            "disabled"
                | "pending_local_commit"
                | "active"
                | "rotating"
                | "quarantined"
                | "locally_unenrolled"
        ),
        "enrollment status must be a known safe public status"
    );
    status
}

fn assert_required_canonical_revision(value: &serde_json::Value, field: &str) {
    let value = value
        .as_str()
        .unwrap_or_else(|| panic!("{field} must be a canonical revision string"));
    assert!(
        value
            .parse::<u64>()
            .is_ok_and(|revision| revision > 0 && revision.to_string() == *value),
        "{field} must be a canonical positive decimal revision"
    );
}

fn object<'a>(
    value: &'a serde_json::Value,
    context: &str,
) -> &'a serde_json::Map<String, serde_json::Value> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("{context} must be an object"))
}

fn enrolled_quarantined_governance_payload() -> serde_json::Value {
    serde_json::json!({
        "approval_key_reference": "approval_key_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "enrollment": {
            "relay_id": "relay_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "revision": "2",
            "status": "quarantined",
        },
        "host_id": "host_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "owner": {
            "id": "team_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "kind": "team",
        },
        "owner_revision": "3",
        "quarantine": "projection_conflict",
    })
}

fn assert_governance_payload_is_rejected(payload: &serde_json::Value) {
    assert!(
        catch_unwind(AssertUnwindSafe(|| assert_safe_governance_payload(payload))).is_err(),
        "unsafe governance payload must be rejected: {payload}"
    );
}

#[test]
fn governance_privacy_schema_accepts_enrolled_quarantined_canonical_revisions() {
    for revision in ["1", "2", "18446744073709551615"] {
        let mut payload = enrolled_quarantined_governance_payload();
        payload["owner_revision"] = serde_json::Value::String(revision.to_owned());
        payload["enrollment"]["revision"] = serde_json::Value::String(revision.to_owned());
        assert_safe_governance_payload(&payload);
    }
}

#[test]
fn governance_privacy_schema_rejects_noncanonical_revision_wires() {
    for invalid in [
        "0",
        "00",
        "01",
        "+1",
        "-1",
        " 1",
        "1 ",
        "",
        "one",
        "18446744073709551616",
    ] {
        for field in ["owner_revision", "enrollment.revision"] {
            let mut payload = enrolled_quarantined_governance_payload();
            match field {
                "owner_revision" => {
                    payload["owner_revision"] = serde_json::Value::String(invalid.to_owned());
                }
                "enrollment.revision" => {
                    payload["enrollment"]["revision"] =
                        serde_json::Value::String(invalid.to_owned());
                }
                _ => unreachable!("the test only enumerates known revision fields"),
            }
            assert_governance_payload_is_rejected(&payload);
        }
    }

    for field in ["owner_revision", "enrollment.revision"] {
        let mut payload = enrolled_quarantined_governance_payload();
        match field {
            "owner_revision" => payload["owner_revision"] = serde_json::json!(1),
            "enrollment.revision" => payload["enrollment"]["revision"] = serde_json::json!(1),
            _ => unreachable!("the test only enumerates known revision fields"),
        }
        assert_governance_payload_is_rejected(&payload);
    }
}

#[test]
fn governance_privacy_schema_rejects_null_revisions_for_enrolled_team_hosts() {
    for field in ["owner_revision", "enrollment.revision"] {
        let mut payload = enrolled_quarantined_governance_payload();
        match field {
            "owner_revision" => payload["owner_revision"] = serde_json::Value::Null,
            "enrollment.revision" => payload["enrollment"]["revision"] = serde_json::Value::Null,
            _ => unreachable!("the test only enumerates known revision fields"),
        }
        assert_governance_payload_is_rejected(&payload);
    }
}

#[test]
fn governance_privacy_schema_rejects_partial_governance_state() {
    for field in ["enrollment", "owner", "owner_revision", "quarantine"] {
        let mut payload = enrolled_quarantined_governance_payload();
        payload[field] = serde_json::Value::Null;
        assert_governance_payload_is_rejected(&payload);
    }

    let mut never_enrolled = enrolled_quarantined_governance_payload();
    never_enrolled["enrollment"] = serde_json::Value::Null;
    never_enrolled["owner"] = serde_json::Value::Null;
    never_enrolled["owner_revision"] = serde_json::Value::Null;
    never_enrolled["quarantine"] = serde_json::Value::Null;
    assert_safe_governance_payload(&never_enrolled);
}

#[test]
fn governance_privacy_schema_rejects_private_fields_at_every_allowed_depth() {
    for field in ["seed", "nonce", "proposal"] {
        for level in ["root", "enrollment", "owner"] {
            let mut payload = enrolled_quarantined_governance_payload();
            let target = match level {
                "root" => object(&payload, "synthetic governance root"),
                "enrollment" => object(&payload["enrollment"], "synthetic enrollment"),
                "owner" => object(&payload["owner"], "synthetic owner"),
                _ => unreachable!("the test only enumerates known governance levels"),
            };
            let mut target = target.clone();
            target.insert(field.to_owned(), serde_json::json!("private"));
            match level {
                "root" => payload = serde_json::Value::Object(target),
                "enrollment" => payload["enrollment"] = serde_json::Value::Object(target),
                "owner" => payload["owner"] = serde_json::Value::Object(target),
                _ => unreachable!("the test only enumerates known governance levels"),
            }
            assert_governance_payload_is_rejected(&payload);
        }
    }
}

/// Milestone: Durable Session Workers RFC, Definition of Done item 4.
///
/// Creates one worker-backed session whose launch carries a distinct sentinel
/// in the prompt, argv, environment, terminal output, and a reported native
/// id, then scans the logical store, every worker journal, the event log, the
/// worker's own structured log, and the daemon's own structured log. Asserts
/// the allow/deny matrix from RFC §10.1 (worker journal), §10.2 (logical
/// store), and §22 (structured logs):
///
/// - prompt/input bytes, raw terminal output, and environment VALUES must
///   never appear in any artifact;
/// - argv is a structural launch detail the logical store legitimately
///   freezes (§10.2 "launch stores the existing structural snapshot...
///   program, arguments..."), but it must never reach the worker journal
///   (§10.1 lists no such content) or any structured log;
/// - the reported native id is the native-recovery reference the store keeps
///   (§10.2), and the event log legitimately mirrors it too (it only ever
///   echoes the wire-facing `SessionInfo` clients already see via
///   `session.inspect`/`session.list`), but §22 forbids it from ever reaching
///   a structured log, and — since this test reports it over the public
///   daemon RPC rather than the worker's own private hook socket — it never
///   reaches the worker journal captured by that path either.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end privacy scan intentionally drives the full session \
              lifecycle across five distinct on-disk artifacts"
)]
async fn worker_backed_session_never_persists_secrets_or_terminal_bytes() {
    const PROMPT: &str = "SENTINEL_PROMPT_9f3a";
    const ARGV: &str = "SENTINEL_ARGV_9f3a";
    const ENV_VALUE: &str = "SENTINEL_ENV_9f3a";
    const OUTPUT: &str = "SENTINEL_OUTPUT_9f3a";
    const HOOK: &str = "SENTINEL_HOOK_9f3a";
    // Carried by a report the worker must reject on peer identity, so it may
    // not reach any artifact, including the rejection event itself.
    const REJECTED_HOOK: &str = "SENTINEL_REJECTED_HOOK_4c71";

    let root_dir = temp_dir("privacy-sentinel");
    let root = root_dir.path().to_path_buf();
    let data_dir = root.join("data");
    let session_cwd = root.join("work");
    std::fs::create_dir(&session_cwd).expect("create the session working directory");
    let store_path = data_dir.join("metadata.jsonl");
    let events_dir = data_dir.join("events");
    let agents_dir = root.join("agents");
    let daemon_log_dir = root.join("daemon-logs");
    std::fs::create_dir_all(&data_dir).expect("create data dir");
    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700))
        .expect("make data directory private");
    std::fs::create_dir_all(&agents_dir).expect("create agents dir");

    // Stub sentinel agent: a reporting Python image, so its own process is the
    // PTY root that reports the native id. It answers the official package's
    // version probe, enables bracketed paste and renders a Claude prompt box so
    // the initial prompt is written once the agent is ready, then execs `sh`
    // (printing a terminal-output sentinel unrelated to any input) and `cat`,
    // which echoes the injected prompt as a real agent's terminal echo would.
    // The managed child's environment carries only the profile's `env` plus the
    // reserved `POHUNEK_*` handshake keys (RFC §22) — no `PATH` — so `cat` is
    // invoked by absolute path.
    //
    // The prompt box is the `❯` line between two `─` rules, the shape the
    // Claude manifest's `live_prompt_box` matches.
    let rule = "\u{2500}".repeat(20);
    let reporter_dir = root.join("reporter");
    std::fs::create_dir(&reporter_dir).expect("create the reporting agent directory");
    let mut root_agent = root_reporter::RootReporter::install_with_banner(
        &reporter_dir,
        "sentinel-agent",
        "claude",
        &reporter_dir,
        &format!("\x1b[?2004h{rule}\r\n\u{276f} \r\n{rule}\r\n"),
    );
    let script = reporter_dir.join("sentinel-agent");
    // A host agent profile (Part C): `base = "claude"`, pinned to the installed
    // official package, makes the session resumable (required for
    // `session.report_native_id` below) while `program`/`args` override the
    // launch entirely with our stub. `env` is a non-`POHUNEK_`-prefixed key so
    // the loader does not strip it.
    std::fs::write(
        agents_dir.join("sentinelclaude.toml"),
        format!(
            "base = \"claude\"\n{}program = \"{}\"\nargs = [\"--sentinel-argv\", \"{ARGV}\"]\n\n[env]\nAPI_TOKEN = \"{ENV_VALUE}\"\n",
            official_runtimes::profile_pin("claude"),
            script.display()
        ),
    )
    .expect("write sentinel agent profile");

    // Capture the daemon's JSON log of every thread of the process, so the scan
    // covers the structured log the daemon writes from the test's own thread,
    // the blocking pool and the event-journal writer (RFC §22/§23).
    let log_guard =
        pohunek_daemon::logging::capture(&daemon_log_dir).expect("daemon logging initializes");

    let socket_dir = temp_dir("privacy-sentinel-sock");
    let socket = socket_dir.path().join("daemon.sock");
    let config = SessionRegistryConfig {
        shell_command: support::hermetic_shell(),
        store_path: Some(store_path.clone()),
        event_log_dir: Some(events_dir.clone()),
        agents_dir: Some(agents_dir.clone()),
        // A profile-backed session freezes a keyed revision, so the host needs
        // its revision key directory.
        host_state_dir: Some(root.join("host-state")),
        ..SessionRegistryConfig::default()
    };
    let catalog = official_runtimes::OfficialCatalog::new();
    let (shutdown, handle, worker_home) =
        spawn_worker_backed_server_with(&socket, "0.0.0", config, Some(&catalog)).await;
    let worker_state_root = worker_home.path().join("state/pohunek/workers");
    let worker_log_dir = worker_home.path().join("state/pohunek/logs");

    let mut control = connect(&socket).await;

    let create_req = Request::make(
        "privacy-sentinel-create",
        method::SESSION_NEW,
        serde_json::to_value(SessionNewParams {
            client_request_id: Some("privacy-request-1".to_owned()),
            name: None,
            agent: "sentinelclaude".to_owned(),
            cwd: Some(session_cwd.clone()),
            cols: 80,
            rows: 24,
            project: None,
            repo: None,
            branch: None,
            base_branch: None,
            input: Some(PROMPT.to_owned()),
            extended_input_ready_wait: None,
            branch_source: None,
            on_diverged: None,
            input_ack_timeout_ms: None,
            metadata: BTreeMap::new(),
            secret_env: protocol::SessionSecretEnv::default(),
            context_package_digest: None,
            fetch_ref: None,
            agent_options: std::collections::BTreeMap::new(),
            skip_repo_hooks: false,
            sandbox: false,
        })
        .expect("serialize session.new params"),
    );
    let created: SessionInfo =
        serde_json::from_value(ok_payload(exchange(&mut control, &create_req).await))
            .expect("sentinel session info");
    assert_eq!(created.state, SessionState::Running);

    // Wait for the worker to have durably written its journal at least once
    // before driving the rest of the scenario.
    let _ = wait_for_dir_containing(&worker_state_root, created.id.0.as_bytes()).await;

    // Report a native id — the "hook value" channel — from the agent's own
    // process over the public `session.report_native_id` RPC. The daemon admits
    // a report only from the PTY root, so the report is sent by the stub, and
    // the stub then execs the output-printing shell and `cat`.
    let worker_instance_id = created
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.worker_instance_id.as_deref())
        .expect("created managed session exposes its runtime id");
    let report_req = Request::make(
        "privacy-sentinel-report-native-id",
        method::SESSION_REPORT_NATIVE_ID,
        serde_json::to_value(
            SessionReportNativeIdParams::new(
                created.id.clone(),
                worker_instance_id,
                "claude",
                created.pid,
                process_start_identity(created.pid),
                ReportSequence::new(1),
                (OffsetDateTime::now_utc() + time::Duration::seconds(30))
                    .format(&Rfc3339)
                    .expect("format native identity expiry"),
                HOOK,
                None,
            )
            .expect("valid native identity claim"),
        )
        .expect("serialize report-native-id params"),
    );
    let reported: SessionReportNativeIdResult = serde_json::from_value(ok_payload(
        root_agent
            .send("report", root_reporter::Via::Root, &socket, &report_req)
            .await,
    ))
    .expect("report-native-id result");
    assert!(reported.recorded, "the sentinel native id must be recorded");
    root_agent.exec(&[
        "/bin/sh",
        "-c",
        &format!("printf '%s\\n' '{OUTPUT}'; exec /bin/cat"),
    ]);

    // Attach and read the child's real terminal output: proof the output and
    // prompt sentinels actually flowed through the PTY, before asserting they
    // never land anywhere durable below.
    let attach_req = Request::make(
        "privacy-sentinel-attach",
        method::SESSION_ATTACH,
        serde_json::to_value(SessionAttachParams {
            session_id: created.id.clone(),
            initial_dimensions: None,
            origin_session_id: None,
            origin_daemon_id: None,
            origin_worker_id: None,
            ownership: None,
            client_label: None,
            stream_format: None,
            resume: None,
        })
        .expect("serialize attach params"),
    );
    let attach: SessionAttachResult =
        serde_json::from_value(ok_payload(exchange(&mut control, &attach_req).await))
            .expect("attach result");
    let mut raw = open_attach_stream(&socket, &attach.stream_id).await;
    let terminal_seen = read_until_markers(&mut raw, &[OUTPUT.as_bytes(), PROMPT.as_bytes()]).await;
    assert!(
        terminal_seen
            .windows(OUTPUT.len())
            .any(|w| w == OUTPUT.as_bytes()),
        "the stub agent's terminal output sentinel must reach the attach stream"
    );
    assert!(
        terminal_seen
            .windows(PROMPT.len())
            .any(|w| w == PROMPT.as_bytes()),
        "the injected prompt sentinel must reach the attach stream via the agent's echo"
    );
    drop(raw);

    // A rejected private identity report must not leak either. This test
    // process is neither the reported runtime process nor a descendant of it,
    // so the worker rejects the claim on its kernel peer identity and logs a
    // reason code; the native reference it carried must reach no artifact.
    let rejected = send_worker_identity_hook(
        &worker_home.path().join("runtime/pohunek/workers"),
        &created.id.0,
        serde_json::json!({
            "type": "identity_report",
            "runtime_id": worker_instance_id,
            "provider": "claude",
            "pid": created.pid,
            "start_identity": process_start_identity(created.pid).get(),
            "sequence": 2,
            "expires_at": (OffsetDateTime::now_utc() + time::Duration::seconds(30))
                .format(&Rfc3339)
                .expect("format rejected identity expiry"),
            "reference_kind": "id",
            "native_reference": REJECTED_HOOK,
        }),
    )
    .await;
    assert!(
        !rejected,
        "the worker must reject an identity report from outside the reported process"
    );

    let stop_req = Request::make(
        "privacy-sentinel-stop",
        method::SESSION_STOP,
        serde_json::to_value(&created.id).expect("serialize id"),
    );
    let _: SessionStopResult =
        serde_json::from_value(ok_payload(exchange(&mut control, &stop_req).await))
            .expect("stop result");

    // Collect the worker's own durable artifacts before tearing the server
    // down; the session id is always present (a safe identifier), so it also
    // doubles as a readiness marker against the worker's own async writers.
    let journal_bytes = wait_for_dir_containing(&worker_state_root, created.id.0.as_bytes()).await;
    // The session id reaches the worker log at bootstrap, long before the
    // rejection, so the log waits on the rejection's reason code instead.
    let worker_log_bytes = wait_for_dir_containing(&worker_log_dir, b"peer_outside_subject").await;
    let event_log_bytes = wait_for_dir_containing(&events_dir, created.id.0.as_bytes()).await;

    let _ = shutdown.send(());
    let _ = handle.await;
    // The capture writes each event synchronously, so the daemon log is read
    // directly rather than polled.
    drop(log_guard);

    let store_bytes = std::fs::read(&store_path).expect("read logical store");
    let daemon_log_bytes = collect_dir_bytes(&daemon_log_dir);
    assert!(
        String::from_utf8_lossy(&daemon_log_bytes).contains(&socket.display().to_string()),
        "the capture did not record this test's server start, so the scan would pass vacuously"
    );

    let artifacts: [(&str, &[u8]); 5] = [
        ("logical store", &store_bytes),
        ("worker journal", &journal_bytes),
        ("event log", &event_log_bytes),
        ("worker structured log", &worker_log_bytes),
        ("daemon structured log", &daemon_log_bytes),
    ];

    // Prompt/input bytes, raw terminal output, and environment values must
    // never appear in ANY artifact (RFC §10.1, §10.2, §22).
    let forbidden_everywhere = [
        (PROMPT, "the initial prompt/input bytes"),
        (OUTPUT, "raw terminal output bytes"),
        (ENV_VALUE, "the profile environment value"),
        (
            REJECTED_HOOK,
            "the native reference from a rejected identity report",
        ),
    ];
    assert_artifacts_free_of(&artifacts, &forbidden_everywhere);

    // Argv is a structural launch detail: the logical store's launch snapshot
    // legitimately freezes program/args (RFC §10.2), but no other artifact may
    // carry it — the worker journal's documented contents (RFC §10.1) name no
    // such field, the event log only ever mirrors the wire-facing
    // `SessionInfo` (which has no program/args field), and it must never
    // reach a structured log.
    assert_allowed_only_in(&artifacts, ARGV, "the launch argv", &["logical store"]);

    // The reported native id is the native-recovery reference `SessionInfo`
    // exposes to clients (RFC §10.2 "native_recovery"), so it legitimately
    // appears both in the logical store AND the event log, which mirrors that
    // same client-facing snapshot verbatim (matching the pre-existing
    // `event_log_records_lifecycle_and_never_terminal_bytes` precedent, which
    // only forbids raw terminal bytes from the event log — not native ids).
    // But RFC §22 is explicit that a *structured log* never includes native
    // reference values, and this test's public-RPC report path never reaches
    // the worker's own private-hook-socket-fed journal either.
    assert_allowed_only_in(
        &artifacts,
        HOOK,
        "the reported native id",
        &["logical store", "event log"],
    );

    // The rejection must be the peer-binding one, so the sentinel assertion
    // above is not passing merely because some earlier rule fired first.
    let worker_log_text = String::from_utf8_lossy(&worker_log_bytes);
    assert!(
        worker_log_text.contains("peer_outside_subject"),
        "the worker must record why it rejected the report: {worker_log_text}"
    );

    // The keyed create persists its key and fingerprint with the record, and
    // the prompt it fingerprinted appears nowhere (checked above).
    assert!(
        String::from_utf8_lossy(&store_bytes).contains("\"create_request\""),
        "the logical store records the request key"
    );

    // A safe identifier (the session id) legitimately appears everywhere.
    let store_text = String::from_utf8_lossy(&store_bytes);
    assert!(
        store_text.contains(&created.id.0),
        "the logical store must record its own session id"
    );
}

/// Panics when an artifact carries one of the `forbidden` values.
fn assert_artifacts_free_of(artifacts: &[(&str, &[u8])], forbidden: &[(&str, &str)]) {
    for (artifact_name, bytes) in artifacts {
        let text = String::from_utf8_lossy(bytes);
        for (sentinel, what) in forbidden {
            assert!(
                !text.contains(sentinel),
                "{artifact_name} must never contain {what} ({sentinel}): {text}"
            );
        }
    }
}

/// Asserts `sentinel` appears in every artifact named in `allowed_in` and in
/// none of the others — the allow/deny half of the privacy matrix for a
/// sentinel that is legitimately persisted somewhere.
fn assert_allowed_only_in(
    artifacts: &[(&str, &[u8])],
    sentinel: &str,
    what: &str,
    allowed_in: &[&str],
) {
    for (artifact_name, bytes) in artifacts {
        let text = String::from_utf8_lossy(bytes);
        let allowed = allowed_in.contains(artifact_name);
        assert_eq!(
            text.contains(sentinel),
            allowed,
            "{artifact_name} {} contain {what} ({sentinel}): {text}",
            if allowed { "must" } else { "must never" }
        );
    }
}

/// Log markers of the capture tests. The capture records every thread of the
/// process, so a marker must not carry the `SENTINEL_` prefix the scans of
/// concurrently running sentinel tests forbid.
const OFF_THREAD_SECRET: &str = "CAPTURE_MARKER_OFFTHREAD_5b2e";

/// Emits `marker` as a structured daemon event on the calling thread.
fn log_marker(marker: &str) {
    tracing::info!(marker, "capture marker");
}

#[tokio::test]
async fn a_secret_logged_off_the_test_thread_fails_the_daemon_log_scan() {
    let root = temp_dir("capture-off-thread");
    let log_dir = root.path().join("daemon-logs");
    let capture = pohunek_daemon::logging::capture(&log_dir).expect("daemon logging initializes");

    log_marker("CAPTURE_MARKER_ONTHREAD_5b2e");
    tokio::task::spawn_blocking(|| log_marker(OFF_THREAD_SECRET))
        .await
        .expect("blocking closure");
    std::thread::spawn(|| log_marker("CAPTURE_MARKER_PLAINTHREAD_5b2e"))
        .join()
        .expect("plain thread");
    drop(capture);

    let bytes = collect_dir_bytes(&log_dir);
    let text = String::from_utf8_lossy(&bytes);
    for marker in [
        "CAPTURE_MARKER_ONTHREAD_5b2e",
        OFF_THREAD_SECRET,
        "CAPTURE_MARKER_PLAINTHREAD_5b2e",
    ] {
        assert!(text.contains(marker), "the capture missed {marker}: {text}");
    }
    let scan = catch_unwind(AssertUnwindSafe(|| {
        assert_artifacts_free_of(
            &[("daemon structured log", &bytes)],
            &[(OFF_THREAD_SECRET, "a secret logged from the blocking pool")],
        );
    }));
    assert!(
        scan.is_err(),
        "the scan accepted a secret logged off the test thread"
    );
}

#[test]
fn a_secret_logged_through_the_log_crate_fails_the_daemon_log_scan() {
    const LOG_CRATE_SECRET: &str = "CAPTURE_MARKER_LOGCRATE_6a39";
    let root = temp_dir("capture-log-crate");
    let log_dir = root.path().join("daemon-logs");
    let capture = pohunek_daemon::logging::capture(&log_dir).expect("daemon logging initializes");
    log::warn!("{LOG_CRATE_SECRET}");
    std::thread::spawn(|| log::warn!("{LOG_CRATE_SECRET}"))
        .join()
        .expect("plain thread");
    drop(capture);

    let bytes = collect_dir_bytes(&log_dir);
    assert!(
        String::from_utf8_lossy(&bytes).contains(LOG_CRATE_SECRET),
        "the capture dropped a log-crate record"
    );
    let scan = catch_unwind(AssertUnwindSafe(|| {
        assert_artifacts_free_of(
            &[("daemon structured log", &bytes)],
            &[(LOG_CRATE_SECRET, "a secret logged through the log crate")],
        );
    }));
    assert!(
        scan.is_err(),
        "the scan accepted a secret logged through the log crate"
    );
}

#[test]
fn events_outside_a_capture_never_reach_the_next_one() {
    let root = temp_dir("capture-sequence");
    let (first, second) = (root.path().join("first"), root.path().join("second"));

    let capture = pohunek_daemon::logging::capture(&first).expect("first capture");
    log_marker("CAPTURE_MARKER_FIRST_7d10");
    drop(capture);
    // No capture is active: the event is discarded, not kept for the next one.
    std::thread::spawn(|| log_marker("CAPTURE_MARKER_BETWEEN_7d10"))
        .join()
        .expect("late thread");
    let capture = pohunek_daemon::logging::capture(&second).expect("second capture");
    log_marker("CAPTURE_MARKER_SECOND_7d10");
    drop(capture);

    let (first, second) = (collect_dir_bytes(&first), collect_dir_bytes(&second));
    let (first, second) = (
        String::from_utf8_lossy(&first),
        String::from_utf8_lossy(&second),
    );
    assert!(
        first.contains("CAPTURE_MARKER_FIRST_7d10")
            && !first.contains("CAPTURE_MARKER_SECOND_7d10")
    );
    assert!(
        second.contains("CAPTURE_MARKER_SECOND_7d10")
            && !second.contains("CAPTURE_MARKER_FIRST_7d10")
    );
    assert!(
        !first.contains("CAPTURE_MARKER_BETWEEN_7d10")
            && !second.contains("CAPTURE_MARKER_BETWEEN_7d10")
    );
}

#[test]
fn concurrent_captures_run_one_after_the_other() {
    let root = temp_dir("capture-concurrent");
    let dirs = [root.path().join("a"), root.path().join("b")];
    let threads: Vec<_> = dirs
        .iter()
        .cloned()
        .zip(["CAPTURE_MARKER_CONC_A_91c4", "CAPTURE_MARKER_CONC_B_91c4"])
        .map(|(dir, marker)| {
            std::thread::spawn(move || {
                let capture = pohunek_daemon::logging::capture(&dir).expect("capture");
                log_marker(marker);
                drop(capture);
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("capturing thread");
    }
    let text = |dir: &Path| String::from_utf8_lossy(&collect_dir_bytes(dir)).into_owned();
    let (a, b) = (text(&dirs[0]), text(&dirs[1]));
    assert!(a.contains("CAPTURE_MARKER_CONC_A_91c4") && !a.contains("CAPTURE_MARKER_CONC_B_91c4"));
    assert!(b.contains("CAPTURE_MARKER_CONC_B_91c4") && !b.contains("CAPTURE_MARKER_CONC_A_91c4"));
}

#[test]
fn a_panic_while_capturing_does_not_block_the_next_capture() {
    let root = temp_dir("capture-panic");
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _capture =
            pohunek_daemon::logging::capture(&root.path().join("first")).expect("first capture");
        panic!("a test failed while capturing");
    }));
    assert!(panicked.is_err());
    let capture = pohunek_daemon::logging::capture(&root.path().join("second"))
        .expect("capture after a panic");
    log_marker("CAPTURE_MARKER_AFTER_PANIC_3e08");
    drop(capture);
    let bytes = collect_dir_bytes(&root.path().join("second"));
    assert!(String::from_utf8_lossy(&bytes).contains("CAPTURE_MARKER_AFTER_PANIC_3e08"));
}

#[test]
fn the_daemon_initializer_still_refuses_a_second_subscriber() {
    let root = temp_dir("capture-init");
    let capture = pohunek_daemon::logging::capture(&root.path().join("capture"))
        .expect("capture installs the process-wide subscriber");
    let error = pohunek_daemon::logging::init(&root.path().join("init"))
        .expect_err("init must fail when a subscriber is already installed");
    assert!(
        matches!(
            error,
            pohunek_daemon::error::DaemonError::LoggingSubscriber(_)
        ),
        "{error:?}"
    );
    drop(capture);
}

/// Secret variable a `session.new` fills into the `metered` profile's slot.
const SECRET_SLOT: &str = "METER_TOKEN";

/// A secret value no artifact or response may carry.
const SECRET_VALUE: &str = "SENTINEL_SECRET_ENV_5d41402a";

/// Another value for the same slot: a repeated idempotency key replays the
/// session although this value differs, and no artifact may carry it either.
const OTHER_SECRET_VALUE: &str = "SENTINEL_SECRET_ENV_other_7b3f";

/// Idempotency key of the accepted create.
const REQUEST_KEY: &str = "secret-env-request-1";

/// Owner-only fixture for the secret-env scenarios: a worker-backed daemon over
/// a profile whose slot a request fills, and the files the agent writes into.
struct SecretEnvHost {
    root: tempfile::TempDir,
    socket_dir: tempfile::TempDir,
    store_path: PathBuf,
    events_dir: PathBuf,
    daemon_log_dir: PathBuf,
    seen_path: PathBuf,
}

impl SecretEnvHost {
    /// Lays out the directories and the `metered` profile: a shell that writes
    /// the value of its slot into `seen_path`, then waits on its input.
    fn new(tag: &str) -> Self {
        let root = temp_dir(tag);
        let data_dir = root.path().join("data");
        std::fs::create_dir_all(&data_dir).expect("create data dir");
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700))
            .expect("make data directory private");
        let agents_dir = root.path().join("agents");
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        std::fs::create_dir(root.path().join("work")).expect("create the working directory");
        let seen_path = root.path().join("seen.txt");
        // The slot name lives in the script, not in the profile's argv, which the
        // store legitimately freezes.
        let script = root.path().join("metered-agent");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 if [ -x /usr/bin/sha256sum ]; then h=$(printf '%s' \"${SECRET_SLOT}\" | /usr/bin/sha256sum)\n\
                 else h=$(printf '%s' \"${SECRET_SLOT}\" | /usr/bin/shasum -a 256); fi\n\
                 printf '%s\\n' \"${{h%% *}}\" > '{}'\nexec /bin/cat\n",
                seen_path.display()
            ),
        )
        .expect("write the metered agent");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
            .expect("make the agent executable");
        std::fs::write(
            agents_dir.join("metered.toml"),
            format!(
                "base = \"shell\"\nprogram = \"{}\"\nsecret_env = [\"{SECRET_SLOT}\"]\n",
                script.display()
            ),
        )
        .expect("write the metered profile");
        std::fs::write(
            agents_dir.join("plain.toml"),
            "base = \"shell\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", \"exec /bin/cat\"]\n",
        )
        .expect("write the slot-less profile");
        Self {
            store_path: data_dir.join("metadata.jsonl"),
            events_dir: data_dir.join("events"),
            daemon_log_dir: root.path().join("daemon-logs"),
            socket_dir: temp_dir(&format!("{tag}-sock")),
            seen_path,
            root,
        }
    }

    fn config(&self) -> SessionRegistryConfig {
        SessionRegistryConfig {
            shell_command: support::hermetic_shell(),
            store_path: Some(self.store_path.clone()),
            event_log_dir: Some(self.events_dir.clone()),
            agents_dir: Some(self.root.path().join("agents")),
            host_state_dir: Some(self.root.path().join("host-state")),
            ..SessionRegistryConfig::default()
        }
    }

    fn socket(&self) -> PathBuf {
        self.socket_dir.path().join("daemon.sock")
    }

    fn new_params(&self, agent: &str, secret_env: serde_json::Value) -> serde_json::Value {
        let mut params = serde_json::to_value(SessionNewParams {
            name: None,
            agent: agent.to_owned(),
            cwd: Some(self.root.path().join("work")),
            cols: 80,
            rows: 24,
            project: None,
            repo: None,
            branch: None,
            base_branch: None,
            input: None,
            extended_input_ready_wait: None,
            branch_source: None,
            on_diverged: None,
            input_ack_timeout_ms: None,
            metadata: BTreeMap::new(),
            secret_env: protocol::SessionSecretEnv::default(),
            client_request_id: None,
            context_package_digest: None,
            fetch_ref: None,
            agent_options: std::collections::BTreeMap::new(),
            skip_repo_hooks: false,
            sandbox: false,
        })
        .expect("serialize session.new params");
        params["secret_env"] = secret_env;
        params
    }
}

/// Every error response of a request line must be free of the secret.
fn assert_error_free_of_secret(response: Response, code: &str) {
    let error = response.into_result().expect_err("the request is refused");
    assert_eq!(error.code, code, "{error:?}");
    let rendered = format!("{error:?} {} {:?}", error.msg, error.recover);
    assert!(
        !rendered.contains(SECRET_VALUE) && !rendered.contains("SENTINEL_"),
        "the refusal leaked a secret: {rendered}"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end scan drives creation, observation and every refusal path"
)]
async fn session_secret_env_reaches_only_the_agent_process() {
    let host = SecretEnvHost::new("secret-env-sentinel");
    let log_guard =
        pohunek_daemon::logging::capture(&host.daemon_log_dir).expect("daemon logging initializes");
    let socket = host.socket();
    let (shutdown, handle, worker_home) =
        spawn_worker_backed_server(&socket, "0.0.0", host.config()).await;
    let worker_state_root = worker_home.path().join("state/pohunek/workers");
    let worker_log_dir = worker_home.path().join("state/pohunek/logs");
    let mut control = connect(&socket).await;

    // The capability flag is the client's gate.
    let inspect = Request::make(
        "secret-env-host-inspect",
        method::HOST_INSPECT,
        serde_json::json!({"skip_runtime_probes": true}),
    );
    let capabilities = ok_payload(exchange(&mut control, &inspect).await);
    assert_eq!(capabilities["session_new_secret_env_supported"], true);

    // Refusals first: a refused request launches nothing and quotes nothing.
    let refusals = [
        (
            "metered",
            serde_json::json!({SECRET_SLOT: SECRET_VALUE, "UNDECLARED": SECRET_VALUE}),
            "secret_env_not_declared",
        ),
        ("metered", serde_json::json!({}), "secret_env_missing"),
        (
            "plain",
            serde_json::json!({SECRET_SLOT: SECRET_VALUE}),
            "secret_env_not_declared",
        ),
        (
            "shell",
            serde_json::json!({SECRET_SLOT: SECRET_VALUE}),
            "secret_env_not_declared",
        ),
        (
            "metered",
            serde_json::json!({SECRET_SLOT: 1234, "OTHER": SECRET_VALUE}),
            "secret_env_invalid",
        ),
        (
            "metered",
            serde_json::json!({SECRET_SLOT: ""}),
            "secret_env_invalid",
        ),
        (
            "metered",
            serde_json::json!({SECRET_SLOT: format!("{SECRET_VALUE}\u{0}")}),
            "secret_env_invalid",
        ),
        (
            "metered",
            serde_json::json!({SECRET_SLOT: "x".repeat(protocol::MAX_SESSION_SECRET_ENV_VALUE_BYTES + 1)}),
            "secret_env_invalid",
        ),
        (
            "metered",
            serde_json::Value::Object(
                (0..=protocol::MAX_SESSION_SECRET_ENV_ENTRIES)
                    .map(|index| (format!("SLOT_{index}"), serde_json::json!(SECRET_VALUE)))
                    .collect(),
            ),
            "secret_env_invalid",
        ),
        (
            "metered",
            serde_json::json!([SECRET_VALUE]),
            "secret_env_invalid",
        ),
    ];
    for (index, (agent, secret_env, code)) in refusals.into_iter().enumerate() {
        let request = Request::make(
            &format!("secret-env-refusal-{index}"),
            method::SESSION_NEW,
            host.new_params(agent, secret_env),
        );
        assert_error_free_of_secret(exchange(&mut control, &request).await, code);
    }
    let listed = Request::make(
        "secret-env-list-empty",
        method::SESSION_LIST,
        serde_json::Value::Null,
    );
    assert_eq!(
        ok_payload(exchange(&mut control, &listed).await),
        serde_json::json!([]),
        "no refused request created a session"
    );

    // A subscriber sees every lifecycle event of the session.
    let mut events = connect(&socket).await;
    events
        .send(
            serde_json::to_string(&Request::make(
                "secret-env-subscribe",
                method::SUBSCRIBE,
                serde_json::Value::Null,
            ))
            .expect("serialize subscribe"),
        )
        .await
        .expect("send subscribe");
    let ack = events
        .next()
        .await
        .expect("subscribe ack")
        .expect("ack framing");
    let streamed = Arc::new(std::sync::Mutex::new(ack));
    let collector = {
        let streamed = Arc::clone(&streamed);
        tokio::spawn(async move {
            while let Some(Ok(line)) = events.next().await {
                streamed.lock().expect("streamed events").push_str(&line);
            }
        })
    };

    // The accepted request: the agent process holds the value.
    let mut create_params =
        host.new_params("metered", serde_json::json!({SECRET_SLOT: SECRET_VALUE}));
    create_params["client_request_id"] = serde_json::json!(REQUEST_KEY);
    let create = Request::make("secret-env-create", method::SESSION_NEW, create_params);
    let created_payload = ok_payload(exchange(&mut control, &create).await);
    let created: SessionInfo =
        serde_json::from_value(created_payload.clone()).expect("session info");
    let seen = pohunek_test_support::wait::wait_until("the agent to record its slot", || async {
        std::fs::read_to_string(&host.seen_path)
            .ok()
            .filter(|text| !text.is_empty())
    })
    .await;
    let expected = sha2::Sha256::digest(SECRET_VALUE.as_bytes()).iter().fold(
        String::new(),
        |mut hex, byte| {
            use std::fmt::Write as _;
            write!(hex, "{byte:02x}").expect("write to a string");
            hex
        },
    );
    assert_eq!(
        seen.trim(),
        expected,
        "the agent process holds the exact value (its sha256 matches)"
    );

    // The key replays the session whatever the secret value of the repeat: the
    // fingerprint covers the slot names and no value.
    let mut repeat_params = host.new_params(
        "metered",
        serde_json::json!({SECRET_SLOT: OTHER_SECRET_VALUE}),
    );
    repeat_params["client_request_id"] = serde_json::json!(REQUEST_KEY);
    let repeated = ok_payload(
        exchange(
            &mut control,
            &Request::make("secret-env-repeat", method::SESSION_NEW, repeat_params),
        )
        .await,
    );
    assert_eq!(repeated["replayed"], true, "{repeated}");
    assert_eq!(repeated["id"], created_payload["id"], "{repeated}");

    // Observation paths.
    let list = Request::make(
        "secret-env-list",
        method::SESSION_LIST,
        serde_json::Value::Null,
    );
    let inspect_session = Request::make(
        "secret-env-inspect",
        method::SESSION_INSPECT,
        serde_json::to_value(&created.id).expect("serialize id"),
    );
    let observed = [
        ("session.new result", created_payload.to_string()),
        (
            "session.list",
            ok_payload(exchange(&mut control, &list).await).to_string(),
        ),
        (
            "session.inspect",
            ok_payload(exchange(&mut control, &inspect_session).await).to_string(),
        ),
    ];
    for (what, text) in &observed {
        assert!(
            !text.contains(SECRET_VALUE) && !text.contains(SECRET_SLOT),
            "{what} carries the secret: {text}"
        );
    }

    let stop = Request::make(
        "secret-env-stop",
        method::SESSION_STOP,
        serde_json::to_value(&created.id).expect("serialize id"),
    );
    let _: SessionStopResult =
        serde_json::from_value(ok_payload(exchange(&mut control, &stop).await))
            .expect("stop result");

    let journal_bytes = wait_for_dir_containing(&worker_state_root, created.id.0.as_bytes()).await;
    let event_log_bytes = wait_for_dir_containing(&host.events_dir, created.id.0.as_bytes()).await;
    let worker_log_bytes = collect_dir_bytes(&worker_log_dir);
    pohunek_test_support::wait::wait_until("the subscriber to see the session stop", || async {
        let events = streamed.lock().expect("streamed events");
        (events.contains(&created.id.0) && events.contains("session_stopped")).then_some(())
    })
    .await;
    collector.abort();
    let streamed_events = streamed.lock().expect("streamed events").clone();
    let _ = shutdown.send(());
    let _ = handle.await;
    drop(log_guard);
    // Everything the test host wrote, wherever it landed: the data and host
    // state, the agents directory, the daemon logs and the worker's whole home
    // (state, runtime and the session's private directories).
    let root_bytes = collect_dir_bytes(host.root.path());
    let worker_home_bytes = collect_dir_bytes(worker_home.path());
    let store_bytes = std::fs::read(&host.store_path).expect("read logical store");
    let daemon_log_bytes = collect_dir_bytes(&host.daemon_log_dir);
    assert!(
        String::from_utf8_lossy(&daemon_log_bytes).contains(&host.socket().display().to_string()),
        "the capture did not record this test's server start, so the scan would pass vacuously"
    );

    let artifacts: [(&str, &[u8]); 8] = [
        ("logical store", &store_bytes),
        ("worker journal", &journal_bytes),
        ("event log", &event_log_bytes),
        ("worker structured log", &worker_log_bytes),
        ("daemon structured log", &daemon_log_bytes),
        ("subscribe stream", streamed_events.as_bytes()),
        ("test host root", &root_bytes),
        ("worker home", &worker_home_bytes),
    ];
    assert_artifacts_free_of(
        &artifacts,
        &[
            (SECRET_VALUE, "the secret value"),
            (
                OTHER_SECRET_VALUE,
                "the secret value of the repeated request",
            ),
            ("SENTINEL_", "a sentinel"),
        ],
    );
    // The agent writes the digest of its slot into the test host's files, so
    // only the daemon's own artifacts are scanned for it.
    assert_artifacts_free_of(
        &artifacts[..6],
        &[(expected.as_str(), "the SHA-256 of the secret value")],
    );
    // The key and the request fingerprint are persisted with the session
    // record, and only there.
    let store_text = String::from_utf8_lossy(&store_bytes);
    assert!(
        store_text.contains(REQUEST_KEY) && store_text.contains("\"fingerprint\":\"v1:"),
        "the store records the key and the fingerprint: {store_text}"
    );
    for (artifact_name, bytes) in &artifacts[1..6] {
        assert!(
            !String::from_utf8_lossy(bytes).contains(REQUEST_KEY),
            "{artifact_name} carries the idempotency key"
        );
    }
    // The slot name is configuration, not a secret, but the structured stores
    // never need it either.
    for (artifact_name, bytes) in [
        ("logical store", store_bytes.as_slice()),
        ("event log", event_log_bytes.as_slice()),
    ] {
        assert!(
            !String::from_utf8_lossy(bytes).contains(SECRET_SLOT),
            "{artifact_name} names the secret slot"
        );
    }
}
