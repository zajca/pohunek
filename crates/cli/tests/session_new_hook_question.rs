//! The question about repository hook scripts against a fixture daemon: the
//! commands besides `session new` that meet it.
//!
//! `pohunek assistant` on a terminal asks and repeats its start, `session
//! resume` asks and says that a cancelled question resumed nothing, and
//! `project hooks` says that a daemon without the method holds no permission.

#![cfg(unix)]

// Rust guideline compliant 2026-06-26

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::poll_until;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use protocol::{
    ErrorClass, ErrorDetails, HookReview, ProtocolError, Request, Response, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

/// Mode of the runtime and state directories the client expects private.
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Ends the question line.
const QUESTION: &str = "Ctrl-C = ";

/// What the shell prints after the client exits.
const EXITED: &str = "client-exit:";

/// Requests the fixture daemon served: method and params, in arrival order.
type Served = Arc<Mutex<Vec<(String, Value)>>>;

fn private_environment() -> TestEnv {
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
    env
}

/// The refusal of a start whose script is unanswered.
fn answer_needed() -> ProtocolError {
    let review: HookReview = serde_json::from_value(json!({
        "project_id": "p-fixture",
        "answerable": true,
        "scripts": [{
            "event": "session-start",
            "path": ".pohunek/hooks/session-start",
            "state": "new",
            "sha256": "a".repeat(64),
            // "echo ready\n"
            "content_base64": "ZWNobyByZWFkeQo="
        }]
    }))
    .expect("a review");
    ProtocolError::new(
        ErrorClass::Configuration,
        "hook_answer_needed",
        "repository scripts wait for an answer",
        None,
    )
    .with_details(ErrorDetails {
        hook_review: Some(review),
        ..ErrorDetails::default()
    })
}

fn capabilities() -> Value {
    json!({
        "daemon_version": "fixture",
        "protocol_version": PROTOCOL_VERSION.get(),
        "supported_agents": ["codex"],
        "runtimes": [{"agent": "codex", "available": true}],
        "git_available": true,
        "worktree_supported": true,
        "terminal_read_supported": true,
        "output_read_supported": true,
        "session_wait_supported": true,
        "session_new_cwd_supported": true,
        "session_new_input_ack_supported": true,
        "session_new_request_id_supported": true
    })
}

fn session() -> Value {
    json!({
        "id": "s-hook-question-1",
        "agent": "codex",
        "agent_base": "codex",
        "capabilities": {"fork": false, "resume": true},
        "cwd": "/workspace/demo",
        "pid": 42424,
        "state": "running",
        "state_source": "process",
        "cols": 80,
        "rows": 24,
        "created_at": "2026-07-08T00:00:00Z",
        "updated_at": "2026-07-08T00:01:00Z",
        "applied_input": true
    })
}

fn project() -> Value {
    json!({
        "id": "p-fixture",
        "label": "demo",
        "repo_root": "/workspace/demo",
        "git_common_dir": "/workspace/demo/.git",
        "source": "manual",
        "is_bare": false,
        "added_at": "2026-07-08T00:00:00Z",
        "last_used_at": "2026-07-08T00:00:00Z"
    })
}

/// A daemon whose first `session.new` and `session.resume` ask; it knows no `project.hook_scripts`.
fn reply(request: &Request, served: &Served, bundle: &Path) -> Result<Value, ProtocolError> {
    Ok(match request.method() {
        protocol::method::DAEMON_HEALTH => json!({
            "status": "ok",
            "daemon_version": "fixture",
            "protocol_version": PROTOCOL_VERSION.get()
        }),
        protocol::method::HOST_INSPECT => capabilities(),
        protocol::method::ASSISTANT_MATERIALIZE => json!({
            "bundle_path": bundle,
            "snapshot_path": bundle.join("snapshot.json"),
            "version": "1.0.0",
            "content_hash": format!("sha256:{}", "f".repeat(64)),
            "concepts": [],
            "prompt_contract": "## Safety\n- Never run destructive commands.\n\n## Navigation\n- Read the index first.\n"
        }),
        protocol::method::PROJECT_ANSWER_HOOKS => project(),
        protocol::method::SESSION_INSPECT => session(),
        protocol::method::SESSION_LIST => json!([session()]),
        protocol::method::SESSION_RESUME => {
            let resumes = served
                .lock()
                .expect("served requests")
                .iter()
                .filter(|(method, _)| method == protocol::method::SESSION_RESUME)
                .count();
            if resumes == 1 {
                return Err(answer_needed());
            }
            json!({ "session": session() })
        }
        protocol::method::SESSION_NEW => {
            let starts = served
                .lock()
                .expect("served requests")
                .iter()
                .filter(|(method, _)| method == protocol::method::SESSION_NEW)
                .count();
            if starts == 1 {
                return Err(answer_needed());
            }
            session()
        }
        other => {
            return Err(ProtocolError::new(
                ErrorClass::Daemon,
                "method_not_found",
                format!("unknown method {other}"),
                None,
            ))
        }
    })
}

fn serve_connection(stream: UnixStream, served: &Served, bundle: &Path) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let request: Request = serde_json::from_str(line.trim_end()).expect("parse a request");
        served
            .lock()
            .expect("served requests")
            .push((request.method().to_owned(), request.params().clone()));
        let response = match reply(&request, served, bundle) {
            Ok(value) => Response::ok(PROTOCOL_VERSION, request.id(), value),
            Err(error) => Response::err(PROTOCOL_VERSION, request.id(), error),
        }
        .expect("valid fixture response");
        // The CLI may have gone away already.
        let _ = writeln!(
            reader.get_mut(),
            "{}",
            serde_json::to_string(&response).expect("serialize the response")
        );
    }
}

fn serve(env: &TestEnv) -> Served {
    let served = Served::default();
    // The assistant reads the index of the bundle before it starts.
    let bundle = env.root().join("bundle");
    fs::create_dir_all(&bundle).expect("create the bundle");
    fs::write(bundle.join("index.md"), "# Index\n").expect("write the index");
    fs::write(bundle.join("snapshot.json"), "{}\n").expect("write the snapshot");
    let listener = UnixListener::bind(env.root().join("run/pohunek/daemon.sock"))
        .expect("bind the fixture daemon");
    let recorded = Arc::clone(&served);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.expect("accept a fixture connection");
            let served = Arc::clone(&recorded);
            let bundle = bundle.clone();
            thread::spawn(move || serve_connection(stream, &served, &bundle));
        }
    });
    served
}

/// Runs `pohunek` with `arguments` on a pseudo terminal, types `keys` at the
/// question and returns everything it printed.
fn answer_on_terminal(env: &TestEnv, arguments: &[&str], keys: &[u8]) -> String {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 50,
            cols: 200,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open a pty");
    let std_command = env.command(pohunek_test_support::bin_exe("pohunek"));
    // The shell stays the leader of the terminal until released, so no output
    // is lost when the client exits.
    let mut command = CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg(format!("\"$0\" \"$@\"; echo \"{EXITED}$?:\"; read release"));
    command.arg(std_command.get_program());
    command.args(arguments);
    command.env_clear();
    for (name, value) in std_command.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    command.cwd(env.cwd());
    let mut child = pair.slave.spawn_command(command).expect("start pohunek");
    drop(pair.slave);
    let mut source = pair.master.try_clone_reader().expect("pty reader");
    let mut writer = pair.master.take_writer().expect("pty writer");
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&output);
    let reader = thread::spawn(move || {
        let mut chunk = [0_u8; 4096];
        while let Ok(read) = source.read(&mut chunk) {
            if read == 0 {
                break;
            }
            sink.lock()
                .expect("transcript lock")
                .extend_from_slice(&chunk[..read]);
        }
    });
    let transcript =
        || String::from_utf8_lossy(&output.lock().expect("transcript lock")).replace("\r\n", "\n");
    let wait_for = |text: &str| {
        poll_until(&format!("the terminal to show {text:?}"), || {
            let seen = transcript();
            assert!(
                seen.contains(text) || !seen.contains(EXITED),
                "the client ended before showing {text:?}:\n{seen}"
            );
            seen.contains(text).then_some(())
        });
    };

    wait_for(QUESTION);
    writer.write_all(keys).expect("type the answer");
    writer.flush().expect("flush the answer");
    wait_for(EXITED);
    let shown = transcript();
    writer.write_all(b"\n").expect("release the shell");
    poll_until("the shell to exit", || {
        child.try_wait().expect("poll the shell")
    });
    reader.join().expect("transcript thread");
    shown
}

#[test]
fn the_assistant_asks_on_a_terminal_and_repeats_its_start() {
    let env = private_environment();
    let served = serve(&env);

    let shown = answer_on_terminal(
        &env,
        &[
            "assistant",
            "--agent",
            "codex",
            "--project",
            "demo",
            "--no-snapshot",
            "help me",
        ],
        b"y",
    );

    assert!(shown.contains("client-exit:0:"), "{shown}");
    assert!(shown.contains("echo ready"), "{shown}");
    let served = served.lock().expect("served requests").clone();
    let starts: Vec<&Value> = served
        .iter()
        .filter(|(method, _)| method == protocol::method::SESSION_NEW)
        .map(|(_, params)| params)
        .collect();
    assert_eq!(starts.len(), 2, "{shown}");
    assert_eq!(starts[0]["ask_repo_hooks"], json!(true));
    assert_eq!(starts[0], starts[1], "the same request is repeated");
    let answered = served
        .iter()
        .find(|(method, _)| method == protocol::method::PROJECT_ANSWER_HOOKS)
        .map(|(_, params)| params)
        .expect("the answer is recorded");
    assert_eq!(answered["allow"], json!(true));
}

#[test]
fn a_resume_asks_on_a_terminal_and_a_cancel_is_no_daemon_error() {
    let env = private_environment();
    let served = serve(&env);
    let arguments = ["session", "resume", "s-hook-question-1"];

    // Ctrl-C, as a terminal in raw mode reads it.
    let shown = answer_on_terminal(&env, &arguments, b"\x03");
    assert!(!shown.contains("client-exit:0:"), "{shown}");
    assert!(
        shown.contains("Cancelled. The session was not resumed."),
        "{shown}"
    );
    assert!(!shown.contains("daemon error"), "{shown}");

    let resumes = served
        .lock()
        .expect("served requests")
        .iter()
        .filter(|(method, _)| method == protocol::method::SESSION_RESUME)
        .count();
    assert_eq!(resumes, 1, "{shown}");
}

#[test]
fn project_hooks_says_that_an_older_daemon_runs_every_script() {
    let env = private_environment();
    serve(&env);

    let output = env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(["project", "hooks", "demo"])
        .output()
        .expect("run pohunek project hooks");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("the daemon runs every repository hook script"),
        "{stderr}"
    );
    assert!(stderr.contains("upgrade the daemon"), "{stderr}");
}
