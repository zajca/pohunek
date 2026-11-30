//! `session list --all-hosts`: one provider read, one entry per host.
//!
//! The overlay reports two peers. One answers `session.list`, the other accepts
//! the connection and never answers (a black-holed peer). Discovery marks the
//! silent peer unreachable; the fan-out must still report it, with its own
//! error, next to the answering host and `local`.
//!
//! The fake `netbird` counts its runs and records the command name of its
//! parent, so the same scenario proves one provider read per invocation and a
//! direct spawn (no `/bin/sh` wrapper).

// Rust guideline compliant 2026-11-30

#![cfg(target_os = "linux")]

use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead as _, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use pohunek_test_support::env::TestEnv;
use protocol::{Request, Response, PROTOCOL_VERSION};
use serde_json::{json, Value};

#[path = "support/connect_redirect.rs"]
mod connect_redirect;
#[path = "support/pin_overlay.rs"]
mod pin_overlay;

/// Overlay address of this machine.
const SELF_IP: &str = "100.64.0.7";

/// Overlay address of the peer whose daemon answers.
const ANSWERING_IP: &str = "100.64.0.42";

/// Overlay address of the peer that never answers.
const SILENT_IP: &str = "100.64.0.43";

/// Provider-qualified name of the answering peer.
const ANSWERING_FQDN: &str = "answering.netbird.test";

/// Provider-qualified name of the silent peer.
const SILENT_FQDN: &str = "silent.netbird.test";

/// The session the answering daemon lists.
const SESSION_ID: &str = "s-4f2a1c9e-answering";

/// Mode of the runtime and state directories the client expects private.
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Mode of the overlay configuration file.
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Methods one fixture daemon served.
type Served = Arc<Mutex<Vec<String>>>;

/// One session summary the answering daemon lists.
fn session() -> Value {
    json!({
        "id": SESSION_ID,
        "name": "answering",
        "agent": "codex",
        "agent_base": "codex",
        "capabilities": {"fork": false, "resume": true},
        "cwd": "/workspace/pohunek",
        "pid": 42424,
        "state": "running",
        "state_source": "process",
        "cols": 80,
        "rows": 24,
        "created_at": "2026-11-30T00:00:00Z",
        "updated_at": "2026-11-30T00:01:00Z"
    })
}

fn answer(request: &Request) -> Value {
    match request.method() {
        protocol::method::DAEMON_HEALTH => json!({
            "status": "ok",
            "daemon_version": "fixture",
            "protocol_version": PROTOCOL_VERSION.get()
        }),
        protocol::method::SESSION_LIST => json!([session()]),
        other => panic!("the fixture served an unexpected request: {other}"),
    }
}

fn serve_lines<S: Read + Write + Send + 'static>(stream: S, served: Served) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            let request: Request = serde_json::from_str(line.trim_end()).expect("a request");
            served
                .lock()
                .expect("served requests")
                .push(request.method().to_owned());
            let response =
                Response::ok(PROTOCOL_VERSION, request.id(), answer(&request)).expect("a response");
            writeln!(
                reader.get_mut(),
                "{}",
                serde_json::to_string(&response).expect("serialize the response")
            )
            .expect("write the response");
            line.clear();
        }
    });
}

/// The read connect budget of every scenario: the shipped default, so a
/// scenario does not depend on a tighter budget the shipped configuration does
/// not use.
// timing-allowed: #2626 the silent peer is held by the fixture, so no host speed meets this budget.
const READ_CONNECT_BUDGET_MS: u32 = 1500;

/// The per-request read deadline of every scenario: long enough that an
/// answering peer is never cut, because the silent peer is held by the fixture
/// rather than raced.
// timing-allowed: #2626 the silent peer is held by the fixture, so no host speed meets this deadline.
const READ_REQUEST_BUDGET_MS: u32 = 5000;

/// Writes the owner-private `overlays.toml` of the scenario.
///
/// The budgets are the shipped defaults: the silent peer is held by the fixture
/// for as long as the scenario runs, so nothing here races a busy machine and no
/// local answer has to beat a short budget.
fn write_overlays(config_home: &Path) {
    write_overlays_with(config_home, READ_CONNECT_BUDGET_MS, READ_REQUEST_BUDGET_MS);
}

/// Writes `overlays.toml` with explicit read budgets, in milliseconds.
fn write_overlays_with(config_home: &Path, connect_ms: u32, deadline_ms: u32) {
    let dir = config_home.join("pohunek");
    fs::create_dir_all(&dir).expect("create the config directory");
    fs::set_permissions(&dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
        .expect("make the config directory owner-private");
    let path = dir.join("overlays.toml");
    let body = format!(
        "providers = [\"netbird\"]\n\
         port = 18722\n\
         read_connect_timeout_ms = {connect_ms}\n\
         read_deadline_ms = {deadline_ms}\n\
         connecting_stale_secs = 10\n"
    );
    pohunek_test_support::fs::write_file(&path, body).expect("write the overlay configuration");
    fs::set_permissions(&path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))
        .expect("make the overlay configuration owner-private");
}

/// Writes the per-peer port map of the connect interposer.
fn write_port_map(path: &Path, entries: &[(&str, u16)]) {
    let body = entries.iter().fold(String::new(), |mut body, (ip, port)| {
        let _ = writeln!(body, "{ip} {port}");
        body
    });
    pohunek_test_support::fs::write_file(path, body).expect("write the port map");
}

/// One scenario fixture: environment, interceptors and fixture daemons.
struct Fixture {
    env: TestEnv,
    library: PathBuf,
    capture: PathBuf,
    port_map: PathBuf,
    count: PathBuf,
    parent: PathBuf,
    bin: PathBuf,
    local_served: Served,
    overlay_served: Served,
}

impl Fixture {
    fn new() -> Self {
        let env = TestEnv::new().expect("create the hermetic test environment");
        let root = env.root().to_path_buf();
        for directory in ["run/pohunek", "state/pohunek", "config", "home"] {
            fs::create_dir_all(root.join(directory)).expect("create the test directory");
        }
        for directory in ["run/pohunek", "state/pohunek"] {
            fs::set_permissions(
                root.join(directory),
                fs::Permissions::from_mode(PRIVATE_DIR_MODE),
            )
            .expect("make the directory owner-private");
        }
        write_overlays(env.config_home());

        let local_served = Served::default();
        let unix = UnixListener::bind(env.runtime_dir().join("pohunek/daemon.sock"))
            .expect("bind the local socket");
        let served_for_thread = Arc::clone(&local_served);
        thread::spawn(move || {
            for stream in unix.incoming() {
                serve_lines(
                    stream.expect("accept a local connection"),
                    Arc::clone(&served_for_thread),
                );
            }
        });

        let overlay_served = Served::default();
        let answering_listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind the answering fixture");
        let answering = answering_listener
            .local_addr()
            .expect("answering address")
            .port();
        let served_for_thread = Arc::clone(&overlay_served);
        thread::spawn(move || {
            for stream in answering_listener.incoming() {
                serve_lines(
                    stream.expect("accept an overlay connection"),
                    Arc::clone(&served_for_thread),
                );
            }
        });
        let black_hole = pin_overlay::serve_black_hole();

        let (library, capture) = connect_redirect::build(&root);
        let port_map = root.join("connect-port-map");
        write_port_map(
            &port_map,
            &[
                (SELF_IP, answering),
                (ANSWERING_IP, answering),
                (SILENT_IP, black_hole),
            ],
        );
        Self {
            env,
            library,
            capture,
            port_map,
            count: root.join("netbird-count"),
            parent: root.join("netbird-parent"),
            bin: root.join("bin"),
            local_served,
            overlay_served,
        }
    }

    /// Install a fake `netbird` reporting both peers as `state`.
    fn install_status(&self, status: &str) -> std::ffi::OsString {
        let peers = [
            pin_overlay::peer_entry(
                &pin_overlay::Peer::new(ANSWERING_FQDN, ANSWERING_IP, "key-answering"),
                "Connected",
                Some("2026-11-30T03:00:00Z"),
            ),
            pin_overlay::peer_entry(
                &pin_overlay::Peer::new(SILENT_FQDN, SILENT_IP, "key-silent"),
                status,
                Some("2026-11-30T03:00:00Z"),
            ),
        ];
        let document =
            pin_overlay::status_from_entries(Some(("self.netbird.test", SELF_IP)), &peers);
        pin_overlay::install_counting(&self.bin, &document, &self.count, &self.parent)
    }

    /// Install a fake `netbird` that hangs far beyond any read budget.
    fn install_wedged_provider(&self) -> std::ffi::OsString {
        pin_overlay::install_wedged(&self.bin, &self.count)
    }

    fn command(&self, path: &std::ffi::OsStr) -> std::process::Command {
        let mut command = self.env.command(pohunek_test_support::bin_exe("pohunek"));
        command
            .env("PATH", path)
            .env("LD_PRELOAD", &self.library)
            .env("POHUNEK_TEST_CONNECT_CAPTURE", &self.capture)
            .env("POHUNEK_TEST_CONNECT_REDIRECT_MAP", &self.port_map);
        command
    }
}

fn document(output: &std::process::Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("versioned JSON envelope")
}

#[test]
fn one_answering_and_one_silent_peer_are_both_listed() {
    let fixture = Fixture::new();
    let path = fixture.install_status("Connected");
    let output = fixture
        .command(&path)
        .args(["session", "list", "--all-hosts", "--json"])
        .output()
        .expect("run the all-hosts listing");
    assert!(
        output.status.success(),
        "stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let document = document(&output);
    let hosts = document["ok"]["hosts"]
        .as_array()
        .expect("per-host entries")
        .clone();
    assert_eq!(hosts.len(), 3, "{document}");
    for entry in &hosts {
        assert!(
            entry["elapsed_ms"].is_u64(),
            "every entry carries its elapsed time: {entry}"
        );
        assert!(
            entry["transport_target"].is_string(),
            "every entry names its transport target: {entry}"
        );
    }

    let local = hosts
        .iter()
        .find(|entry| entry["host_id"] == "local")
        .expect("the local host is always listed");
    assert_eq!(local["ok"], true);
    assert_eq!(local["sessions"][0]["id"], SESSION_ID);

    let answering = hosts
        .iter()
        .filter(|entry| entry["ok"] == true && entry["host_id"] != "local")
        .collect::<Vec<_>>();
    assert_eq!(answering.len(), 1, "{document}");
    assert_eq!(answering[0]["sessions"][0]["id"], SESSION_ID);

    let silent = hosts
        .iter()
        .filter(|entry| entry["ok"] == false)
        .collect::<Vec<_>>();
    assert_eq!(silent.len(), 1, "{document}");
    let silent = silent[0];
    assert_eq!(silent["error_code"], "request_timeout", "{silent}");
    assert!(
        silent["last_error"]
            .as_str()
            .is_some_and(|message| message.contains("timed out")),
        "the silent peer reports its own error: {silent}"
    );
    assert!(silent.get("sessions").is_none(), "{silent}");

    // One provider read served discovery and both per-host resolutions, and
    // the CLI spawned it directly.
    assert_eq!(
        pin_overlay::run_count(&fixture.count),
        1,
        "one provider read serves the whole invocation"
    );
    let parents = pin_overlay::parent_names(&fixture.parent);
    assert_eq!(parents.len(), 1, "{parents:?}");
    assert_eq!(parents[0], "pohunek", "netbird runs as a direct child");

    // The local daemon and the answering peer were queried; the silent peer's
    // connection is recorded as dialed too (its request never answered).
    assert!(fixture
        .local_served
        .lock()
        .expect("served requests")
        .iter()
        .any(|method| method == protocol::method::SESSION_LIST));
    assert!(fixture
        .overlay_served
        .lock()
        .expect("served requests")
        .iter()
        .any(|method| method == protocol::method::SESSION_LIST));
    let dialed = pin_overlay::dialed_ips(&fixture.capture);
    assert!(dialed.iter().any(|ip| ip == SILENT_IP), "{dialed:?}");
}

#[test]
fn a_disconnected_peer_fails_fast_with_its_state() {
    let fixture = Fixture::new();
    let path = fixture.install_status("Disconnected");
    let output = fixture
        .command(&path)
        .args(["session", "list", "--host", SILENT_FQDN, "--json"])
        .output()
        .expect("run the single-host listing");
    assert!(!output.status.success(), "the command reports the refusal");

    let document = document(&output);
    assert_eq!(document["err"]["code"], "host_unreachable", "{document}");
    let message = document["err"]["msg"].as_str().expect("the error message");
    assert!(
        message.contains("Disconnected"),
        "the refusal names the observed state: {message}"
    );
    assert!(
        pin_overlay::dialed_ips(&fixture.capture).is_empty(),
        "a disconnected peer is never dialed"
    );
    assert_eq!(pin_overlay::run_count(&fixture.count), 1);
}

#[test]
fn a_wedged_provider_reports_its_typed_error() {
    let fixture = Fixture::new();
    let path = fixture.install_wedged_provider();
    // The resolution budget is far shorter than the provider's own sleep, so
    // only a timeout can end this read; the assertion does not depend on how
    // fast the machine is.
    write_overlays_with(fixture.env.config_home(), 300, 3000);
    let output = fixture
        .command(&path)
        .args(["session", "list", "--host", SILENT_FQDN, "--json"])
        .output()
        .expect("run the single-host listing");
    assert!(
        !output.status.success(),
        "the read reports the provider error"
    );

    let document = document(&output);
    assert_eq!(
        document["err"]["code"], "netbird_state_unavailable",
        "a wedged provider is a provider error, not a daemon response timeout: {document}"
    );
    // The lookup is bounded before the provider can print anything, so it may be
    // killed before it records a run: at most one run, never a second lookup.
    assert!(
        pin_overlay::run_count(&fixture.count) <= 1,
        "one provider lookup per read"
    );
    assert!(
        pin_overlay::dialed_ips(&fixture.capture).is_empty(),
        "an unresolved peer is never dialed"
    );
}
