//! Manifest parse failures are described by kind, never by manifest text.
//!
//! The doctor scenario reads `daemon.doctor` through the control socket of a
//! daemon whose profile overrides name manifests that do not parse. The launch
//! scenario sends `session.new` for those profiles and reads the `invalid_profile`
//! refusal. The package scenarios hand descriptor archives whose `detect.toml`
//! does not parse to `descriptor_from_archive`, the function `package.install`
//! validates with, and read the refusal.

// Rust guideline compliant 2026-12-13

#![cfg(target_os = "linux")]

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::{SinkExt, StreamExt};
use package::{build_archive, read_archive, ArchiveEntry, Limits};
use pohunek_daemon::agent::host::descriptor_from_archive;
use pohunek_daemon::api::{ConnectionTasks, ControlServer, DaemonState, HealthInfo, OverlaySource};
use pohunek_daemon::governance::HostGovernanceService;
use pohunek_daemon::procwatch::HostInspector;
use pohunek_daemon::runtime::SubprocessWorkerLauncher;
use pohunek_daemon::session::{SessionRegistry, SessionRegistryConfig};
use pohunek_test_support::wait::wait_until;
use protocol::{method, Request, Response};
use serde_json::Value;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio_util::codec::{Framed, LinesCodec};
use tokio_util::sync::CancellationToken;

/// A rule id that must never leave the daemon: the manifest text of a failed
/// parse is redacted, so neither the doctor nor a refusal may echo it.
const ID_CANARY: &str = "ID_CANARY_7F3A";
/// Longest doctor detail a failed override check may carry, in bytes.
const MAX_DETAIL_BYTES: usize = 1024;

/// A manifest whose rule names a state the grammar does not know.
const INVALID_STATE_MANIFEST: &str = "[[rules]]\nid = \"ID_CANARY_7F3A\"\nstate = \"waiting\"\npriority = 1\nregion = \"whole_recent\"\ncontains = \"x\"\n";
/// A manifest that is not TOML: a second key on the rule's line.
const TOML_BROKEN_MANIFEST: &str = "[[rules]]\nid = \"ID_CANARY_7F3A\" state = \"idle\"\n";

/// A value and a key that must never leave the daemon: the parser's own
/// message quotes a wrong-typed value and an unknown key.
const VALUE_CANARY: &str = "VALUE_CANARY_91C2";
const KEY_CANARY: &str = "KEY_CANARY_5B8D";
/// A manifest whose `priority` is a string.
const WRONG_TYPE_MANIFEST: &str = "[[rules]]\nid = \"r\"\nstate = \"idle\"\npriority = \"VALUE_CANARY_91C2\"\nregion = \"whole_recent\"\ncontains = \"x\"\n";
/// A manifest whose rule carries an unknown key.
const UNKNOWN_KEY_MANIFEST: &str = "[[rules]]\nid = \"r\"\nstate = \"idle\"\npriority = 1\nregion = \"whole_recent\"\ncontains = \"x\"\nKEY_CANARY_5B8D = 1\n";

/// A runtime descriptor that loads a `detect.toml` next to it.
const DESCRIPTOR: &str = r#"schema = 1
id = "acme.runtime.fake"
version = "1.0.0"
runtime_api = 1

[runtime]
id = "fake"
name = "Fake"
program = "/bin/sh"
args = ["--model", "fast"]
detect_manifest = "detect.toml"
prompt_arg = true

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--session", "{reference}"]

[fork]
supported = true
args = ["--fork", "{reference}"]

[native_reference]
strategy = "assigned"
launch_args = ["--session-id", "{reference}"]

[native_reference.existence]
check = "none"
"#;

/// The refusal `descriptor_from_archive` gives for a package whose
/// `detect.toml` is `detect`.
fn refusal(detect: &str) -> String {
    let entries = vec![
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            contents: DESCRIPTOR.as_bytes().to_vec(),
            executable: false,
        },
        ArchiveEntry {
            path: "detect.toml".to_owned(),
            contents: detect.as_bytes().to_vec(),
            executable: false,
        },
    ];
    let bytes = build_archive(&entries, &Limits::DEFAULT).expect("the archive builds");
    let digest = read_archive(&bytes, &Limits::DEFAULT)
        .expect("the archive reads")
        .digest()
        .clone();
    descriptor_from_archive(&entries, &digest)
        .expect_err("a package with an unparsable manifest is refused")
        .to_string()
}

#[test]
fn a_package_with_an_invalid_state_is_refused_by_kind_without_the_rule_id() {
    let refused = refusal(INVALID_STATE_MANIFEST);
    assert!(refused.contains("a rule has an invalid state"), "{refused}");
    assert!(!refused.contains(ID_CANARY), "{refused}");
}

#[test]
fn a_package_with_a_toml_error_is_refused_with_its_line_and_no_manifest_text() {
    let refused = refusal(TOML_BROKEN_MANIFEST);
    assert!(refused.contains("TOML error at line 2"), "{refused}");
    assert!(!refused.contains(ID_CANARY), "{refused}");
    assert!(!refused.contains("[[rules]]"), "{refused}");
}

#[test]
fn a_refusal_quotes_neither_a_wrong_typed_value_nor_an_unknown_key() {
    for (manifest, canary) in [
        (WRONG_TYPE_MANIFEST, VALUE_CANARY),
        (UNKNOWN_KEY_MANIFEST, KEY_CANARY),
    ] {
        let refused = refusal(manifest);
        assert!(refused.contains("TOML error at line"), "{refused}");
        assert!(!refused.contains(canary), "{refused}");
    }
}

/// Connects a line-framed client to the control socket at `socket`.
async fn connect(socket: &Path) -> Framed<UnixStream, LinesCodec> {
    let stream = wait_until("the control socket to accept", || async move {
        UnixStream::connect(socket).await.ok()
    })
    .await;
    Framed::new(stream, LinesCodec::new())
}

/// Sends one request and returns its whole response, so an error reply stays
/// readable.
async fn request(
    framed: &mut Framed<UnixStream, LinesCodec>,
    method: &str,
    params: Value,
) -> Response {
    let request = Request::new("manifest-diagnostics", method, params).expect("valid request");
    framed
        .send(serde_json::to_string(&request).expect("serialize request"))
        .await
        .expect("send request");
    let line = framed
        .next()
        .await
        .expect("a response line")
        .expect("response framing");
    serde_json::from_str(&line).expect("parse response")
}

/// Sends one request and returns the `result` of its successful response.
async fn call(framed: &mut Framed<UnixStream, LinesCodec>, method: &str, params: Value) -> Value {
    request(framed, method, params)
        .await
        .into_result()
        .unwrap_or_else(|error| panic!("expected ok, got error: {error}"))
}

/// Serves the control socket of `registry` below `dir`. Returns the socket
/// path, the shutdown trigger and the server task.
async fn serve_control(
    registry: SessionRegistry,
    dir: &Path,
) -> (PathBuf, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let socket = dir.join("daemon.sock");
    let governance = Arc::new(
        HostGovernanceService::open(dir.join("state"))
            .await
            .expect("open the host-governance service"),
    );
    let state = DaemonState::new(
        HealthInfo::new("0.0.0"),
        registry,
        governance,
        support::overlay_registry(),
        OverlaySource::Default,
    );
    let unix = ControlServer::bind_with_state(&socket, state)
        .await
        .expect("the control server binds");
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        unix.serve(
            ConnectionTasks::new("control_connections", &CancellationToken::new()),
            async move {
                let _ = rx.await;
            },
        )
        .await;
    });
    (socket, tx, handle)
}

/// Writes two profiles whose override manifests do not parse, one for each
/// failure kind, below `root`.
fn write_broken_override_fixture(root: &Path) -> PathBuf {
    let agents = root.join("agents");
    let manifests = agents.join("manifests");
    std::fs::create_dir_all(&manifests).expect("create the manifest directory");
    std::fs::write(
        agents.join("invalid-state-override.toml"),
        "base = \"shell\"\nmanifest = \"invalid-state\"\n",
    )
    .expect("write the profile with the invalid state");
    std::fs::write(
        agents.join("toml-broken-override.toml"),
        "base = \"shell\"\nmanifest = \"toml-broken\"\n",
    )
    .expect("write the profile with the TOML error");
    for (name, manifest) in [
        ("wrong-type", WRONG_TYPE_MANIFEST),
        ("unknown-key", UNKNOWN_KEY_MANIFEST),
    ] {
        std::fs::write(
            agents.join(format!("{name}-override.toml")),
            format!("base = \"shell\"\nmanifest = \"{name}\"\n"),
        )
        .expect("write the profile");
        std::fs::write(manifests.join(format!("{name}.toml")), manifest)
            .expect("write the manifest");
    }
    std::fs::write(manifests.join("invalid-state.toml"), INVALID_STATE_MANIFEST)
        .expect("write the invalid state manifest");
    std::fs::write(manifests.join("toml-broken.toml"), TOML_BROKEN_MANIFEST)
        .expect("write the TOML error manifest");
    agents
}

#[tokio::test]
async fn doctor_names_each_manifest_failure_kind_without_the_manifest_text() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let root = pohunek_test_support::tempdir_with_prefix("ph-manifest-doctor-")
        .expect("create the fixture root");
    let agents = write_broken_override_fixture(root.path());
    let config = SessionRegistryConfig {
        agents_dir: Some(agents),
        shell_command: support::hermetic_shell(),
        ..SessionRegistryConfig::default()
    };
    let registry = SessionRegistry::new_with_launcher_and_inspector(
        config,
        Arc::new(SubprocessWorkerLauncher::new()),
        Arc::new(HostInspector::new()),
    );
    let (socket, shutdown, handle) = serve_control(registry, root.path()).await;
    let mut client = connect(&socket).await;
    let payload = call(&mut client, method::DAEMON_DOCTOR, Value::Null).await;

    let checks = payload["report"]["checks"]
        .as_array()
        .expect("doctor checks array");
    let find = |name: &str| {
        checks
            .iter()
            .find(|check| check["name"] == name)
            .unwrap_or_else(|| panic!("doctor reports {name}: {payload}"))
    };
    for (name, cause) in [
        (
            "agent_manifest_override_invalid-state",
            "a rule has an invalid state",
        ),
        (
            "agent_manifest_override_toml-broken",
            "TOML error at line 2",
        ),
        ("agent_manifest_override_wrong-type", "TOML error at line"),
        ("agent_manifest_override_unknown-key", "TOML error at line"),
    ] {
        let check = find(name);
        assert_eq!(check["status"], "fail", "{payload}");
        let detail = check["detail"].as_str().expect("override check detail");
        assert!(detail.contains(cause), "{name}: {detail}");
        assert!(detail.len() < MAX_DETAIL_BYTES, "{name}: {detail}");
        assert!(!detail.contains("[[rules]]"), "{name}: {detail}");
    }
    let rendered = payload.to_string();
    for canary in [ID_CANARY, VALUE_CANARY, KEY_CANARY] {
        assert!(!rendered.contains(canary), "{rendered}");
    }

    let _ = shutdown.send(());
    let _ = handle.await;
}

/// The `invalid_profile` refusal of `session.new` of `agent` with its working
/// directory `cwd`.
async fn launch_refusal(
    client: &mut Framed<UnixStream, LinesCodec>,
    agent: &str,
    cwd: &Path,
) -> protocol::ProtocolError {
    let params = serde_json::json!({
        "agent": agent,
        "cwd": cwd,
        "cols": 80,
        "rows": 24,
    });
    let error = request(client, method::SESSION_NEW, params)
        .await
        .into_result()
        .expect_err("a broken override manifest refuses the launch");
    assert_eq!(error.code, "invalid_profile", "{agent}: {error:?}");
    error
}

/// A launch whose profile names an override manifest that does not parse is
/// refused with the position of the failure, and the refusal quotes neither
/// the source line nor a value from it.
#[tokio::test]
async fn a_launch_with_a_broken_override_manifest_names_the_line_and_no_manifest_text() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let root = pohunek_test_support::tempdir_with_prefix("ph-manifest-launch-")
        .expect("create the fixture root");
    let agents = write_broken_override_fixture(root.path());
    let cwd = root.path().join("session-cwd");
    std::fs::create_dir(&cwd).expect("create the session directory");
    let config = SessionRegistryConfig {
        agents_dir: Some(agents),
        shell_command: support::hermetic_shell(),
        host_state_dir: Some(root.path().join("host-state")),
        ..SessionRegistryConfig::default()
    };
    let registry = SessionRegistry::new_with_launcher_and_inspector(
        config,
        Arc::new(SubprocessWorkerLauncher::new()),
        Arc::new(HostInspector::new()),
    );
    let (socket, shutdown, handle) = serve_control(registry, root.path()).await;
    let mut client = connect(&socket).await;

    for (agent, cause, canary) in [
        ("toml-broken-override", "TOML error at line 2", ID_CANARY),
        ("wrong-type-override", "TOML error at line", VALUE_CANARY),
    ] {
        let error = launch_refusal(&mut client, agent, &cwd).await;
        let message = error.msg;
        assert!(message.contains(cause), "{agent}: {message}");
        assert!(!message.contains(canary), "{agent}: {message}");
        assert!(!message.contains("[[rules]]"), "{agent}: {message}");
    }
    let sessions: Vec<Value> =
        serde_json::from_value(call(&mut client, method::SESSION_LIST, Value::Null).await)
            .expect("session list");
    assert!(
        sessions.is_empty(),
        "a refused launch creates no session: {sessions:?}"
    );

    let _ = shutdown.send(());
    let _ = handle.await;
}
