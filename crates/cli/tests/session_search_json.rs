//! `pohunek session search ... --json` prints exactly one JSON document:
//! the plain result envelope without `--session`, and one `{hosts: [...]}`
//! envelope with a row per host for any `--session` search (a single target
//! on a single host included) and for `--all-hosts`.
//!
//! Every scenario drives the built `pohunek` binary against fixture daemons
//! (the local daemon over its private socket, a peer over a fake overlay),
//! so the full CLI path runs: target resolution, the capability gate, the
//! per-host search and the rendering.

// Rust guideline compliant 2026-11-30

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead as _, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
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

/// Overlay address of the one peer.
const PEER_IP: &str = "100.64.0.42";

/// Provider-qualified DNS name of the peer; the typed host name.
const PEER_FQDN: &str = "fixture-remote.netbird.test";

/// Mode of the runtime and state directories the client expects private.
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Session id the local fixture daemon reports.
const LOCAL_SESSION: &str = "s-search-local";

/// Session id the peer fixture daemon reports.
const PEER_SESSION: &str = "s-search-peer";

/// Requests one fixture daemon served, by method, in arrival order.
type Served = Arc<Mutex<Vec<String>>>;

/// One session as `session.list` reports it.
fn session(id: &str) -> Value {
    json!({
        "id": id,
        "name": null,
        "agent": "shell",
        "agent_base": "shell",
        "capabilities": {"fork": false, "resume": true},
        "cwd": "/workspace/pohunek",
        "pid": 42424,
        "state": "running",
        "state_source": "process",
        "cols": 80,
        "rows": 24,
        "created_at": "2026-07-08T00:00:00Z",
        "updated_at": "2026-07-08T00:01:00Z"
    })
}

/// The `host.inspect` capability snapshot with `session.search` served.
fn capabilities() -> Value {
    json!({
        "daemon_version": "fixture",
        "protocol_version": PROTOCOL_VERSION.get(),
        "supported_agents": ["shell"],
        "runtimes": [],
        "git_available": false,
        "worktree_supported": false,
        "terminal_read_supported": false,
        "output_read_supported": true,
        "session_wait_supported": true,
        "session_search_supported": true,
        "session_wait_turn_supported": false,
        "session_new_cwd_supported": false,
        "session_new_branch_source_supported": false,
        "session_new_input_ack_supported": false,
        "session_new_secret_env_supported": false,
        "session_new_request_id_supported": false,
        "session_new_context_pin_supported": false,
        "session_new_fetch_ref_supported": false,
        "session_new_agent_options_supported": false,
        "session_new_skip_repo_hooks_supported": false,
        "session_attention_isolation_supported": false,
        "session_list_tree_filters_supported": false,
        "session_retention_selector_supported": false,
        "session_remove_tree_supported": false,
        "session_adopt_supported": false,
        "session_screen_links_supported": false,
        "package_install_commands_supported": false,
        "package_setup_supported": false,
        "package_create_profile_program_supported": false,
        "package_install_index_supported": false,
        "package_install_index_context_supported": false,
        "package_bind_profile_expected_supported": false,
        "package_create_profile_supported": false,
        "package_create_profile_options_supported": false,
        "package_create_preset_supported": false,
        "package_remove_profile_supported": false,
        "package_index_apply_supported": false,
        "integration_agent_skill_supported": false,
        "runtime_features": []
    })
}

/// The canned `session.search` result of one fixture daemon.
fn search_result(id: &str) -> Value {
    json!({
        "hits": [{
            "session_id": id,
            "offset": "11",
            "line_start": "11",
            "line_end": "28",
            "excerpt": "needle here"
        }],
        "sessions_searched": 1,
        "skipped": [],
        "sessions_with_more": [],
        "total_cap_hit": false,
        "deadline_hit": false
    })
}

fn result_for(request: &Request, id: &str) -> Value {
    match request.method() {
        protocol::method::DAEMON_HEALTH => json!({
            "status": "ok",
            "daemon_version": "fixture",
            "protocol_version": PROTOCOL_VERSION.get()
        }),
        protocol::method::HOST_INSPECT => capabilities(),
        protocol::method::SESSION_LIST => json!([session(id)]),
        protocol::method::SESSION_SEARCH => search_result(id),
        other => panic!("the search command sent an unexpected request: {other}"),
    }
}

fn serve_lines<S: Read + Write + Send + 'static>(stream: S, served: Served, id: String) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            let request: Request = serde_json::from_str(line.trim_end()).expect("a request");
            served
                .lock()
                .expect("served requests")
                .push(request.method().to_owned());
            let response = Response::ok(PROTOCOL_VERSION, request.id(), result_for(&request, &id))
                .expect("a response");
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

fn count(served: &Served, method: &str) -> usize {
    served
        .lock()
        .expect("served requests")
        .iter()
        .filter(|served| *served == method)
        .count()
}

/// The hermetic environment with the private daemon socket directory.
fn test_env() -> (TestEnv, std::path::PathBuf) {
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
    (env, root)
}

/// Binds the local fixture daemon and returns its served-method log.
fn bind_local(root: &std::path::Path, id: &str) -> Served {
    let served: Served = Arc::default();
    let unix = UnixListener::bind(root.join("run/pohunek/daemon.sock")).expect("bind the socket");
    let thread_served = Arc::clone(&served);
    let id = id.to_owned();
    thread::spawn(move || {
        for stream in unix.incoming() {
            serve_lines(
                stream.expect("accept a local connection"),
                Arc::clone(&thread_served),
                id.clone(),
            );
        }
    });
    served
}

/// Runs the built CLI with `arguments` and returns its parsed stdout document.
fn run_cli(env: &TestEnv, arguments: &[&str]) -> Value {
    let output = env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(arguments)
        .output()
        .expect("run pohunek");
    assert!(
        output.status.success(),
        "arguments {arguments:?}: stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("exactly one JSON document on stdout")
}

#[test]
fn a_single_host_search_prints_one_result_envelope() {
    let (env, root) = test_env();
    let local = bind_local(&root, LOCAL_SESSION);

    // Without --session the single target daemon's result prints bare.
    let document = run_cli(&env, &["session", "search", "needle", "--json"]);
    assert_eq!(document["ok"]["hits"][0]["excerpt"], "needle here");
    assert_eq!(document["ok"]["sessions_searched"], 1);
    assert!(
        document["ok"].get("hosts").is_none(),
        "a single-daemon search does not wrap its result in a hosts array: {document}"
    );

    // One explicit target on one host also prints exactly one document, the
    // hosts envelope with one row.
    let document = run_cli(
        &env,
        &[
            "session",
            "search",
            "needle",
            "--session",
            LOCAL_SESSION,
            "--json",
        ],
    );
    let hosts = document["ok"]["hosts"]
        .as_array()
        .expect("one hosts envelope for explicit targets");
    assert_eq!(hosts.len(), 1, "{document}");
    assert_eq!(hosts[0]["host_id"], "local");
    assert_eq!(hosts[0]["ok"], true);
    assert_eq!(hosts[0]["value"]["hits"][0]["excerpt"], "needle here");
    assert_eq!(
        count(&local, protocol::method::SESSION_SEARCH),
        2,
        "each invocation searched the local daemon once"
    );
}

#[test]
fn a_multi_host_search_prints_exactly_one_hosts_document() {
    let (env, root) = test_env();
    let local = bind_local(&root, LOCAL_SESSION);

    let overlay: Served = Arc::default();
    let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind the overlay fixture");
    let port = tcp.local_addr().expect("fixture address").port();
    let thread_served = Arc::clone(&overlay);
    thread::spawn(move || {
        for stream in tcp.incoming() {
            serve_lines(
                stream.expect("accept an overlay connection"),
                Arc::clone(&thread_served),
                PEER_SESSION.to_owned(),
            );
        }
    });

    let (library, capture) = connect_redirect::build(&root);
    let status = pin_overlay::status(
        Some(("fixture-self.netbird.test", SELF_IP)),
        &[pin_overlay::Peer::new(PEER_FQDN, PEER_IP, "remote-key")],
    );
    let path = pin_overlay::install(&root.join("bin"), &capture, &status, &status);

    let target_peer = format!("{PEER_FQDN}/{PEER_SESSION}");
    let arguments = [
        "session",
        "search",
        "needle",
        "--session",
        &format!("local/{LOCAL_SESSION}"),
        "--session",
        &target_peer,
        "--json",
    ];
    let output = env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .env("PATH", &path)
        .env("LD_PRELOAD", &library)
        .env("POHUNEK_TEST_CONNECT_CAPTURE", &capture)
        .env("POHUNEK_REMOTE_PORT", port.to_string())
        .args(arguments)
        .output()
        .expect("run the multi-host search");
    assert!(
        output.status.success(),
        "stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // The whole stdout is one JSON document: parsing it consumes every byte,
    // so a second envelope per host would fail the parse.
    let document: Value =
        serde_json::from_slice(&output.stdout).expect("exactly one JSON document on stdout");
    let hosts = document["ok"]["hosts"]
        .as_array()
        .expect("one hosts envelope for the multi-host search");
    assert_eq!(hosts.len(), 2, "{document}");
    // The groups print in host-name order: the peer's typed name sorts before
    // `local`.
    assert_eq!(hosts[0]["host_id"], PEER_FQDN);
    assert_eq!(hosts[1]["host_id"], "local");
    for host in hosts {
        assert_eq!(host["ok"], true, "{host}");
        assert_eq!(host["value"]["hits"].as_array().map(Vec::len), Some(1));
    }
    assert_eq!(hosts[0]["value"]["hits"][0]["session_id"], PEER_SESSION);
    assert_eq!(hosts[1]["value"]["hits"][0]["session_id"], LOCAL_SESSION);
    assert_eq!(
        count(&local, protocol::method::SESSION_SEARCH),
        1,
        "the local daemon was searched once"
    );
    assert_eq!(
        count(&overlay, protocol::method::SESSION_SEARCH),
        1,
        "the peer daemon was searched once"
    );
}
