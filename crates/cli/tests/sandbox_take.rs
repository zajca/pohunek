//! `pohunek sandbox take` and `session diff` of a sandboxed session on a
//! terminal against a scripted daemon: where a person reads what a guest wrote
//! and agrees to files that tools run by themselves.

#![cfg(unix)]

// Rust guideline compliant 2026-12-23

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::thread;

use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::poll_until;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use protocol::{method, Request, Response, PROTOCOL_VERSION};
use serde_json::{json, Value};

/// Mode of the runtime and state directories the client expects private.
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Ends the question about uncommitted files.
const UNCOMMITTED: &str = "take them too? [y/N]";
/// Ends the question about files that run by themselves.
const AUTO_RUN: &str = "`pohunek session diff s-take-1` first. [y/N]";
/// What the shell prints after the client exits.
const EXITED: &str = "client-exit:";
/// The session the fixture daemon holds.
const SESSION: &str = "s-take-1";
/// What a guest's file holds to write the clipboard and hide a line, and a
/// reordering character.
const ACTING: &str = "+\u{1b}]52;c;cGF3bmVk\u{7}\u{1b}[1A\u{1b}[2Kgone\r\u{202e}\ttab\n";
/// The diff of the fixture session.
fn guest_diff() -> String {
    format!("diff --git a/f b/f\n{ACTING}")
}
/// Exit status of a program that `SIGINT` ended, as the shell reports it.
const INTERRUPTED: &str = "client-exit:130:";
/// The note of the fixture's diff, which ends with a command.
const NOTE: &str = "to take what is shown here: `pohunek sandbox take s-take-1 --expect`";

/// The parameters of each `sandbox.take`, in arrival order.
type Takes = Arc<Mutex<Vec<Value>>>;

fn answered(outcome: &str, uncommitted: bool) -> Value {
    let commit = "a".repeat(40);
    let name = |name: &str| json!({"name": name, "bytes": ""});
    json!({
        "outcome": outcome,
        "branch": "sandbox/taker",
        "state": {"commit": commit, "snapshot": "b".repeat(40)},
        "tip": if uncommitted { "b".repeat(40) } else { commit },
        "commits": 1,
        "uncommitted": {"names": [name("loose")], "omitted": 0},
        "auto_run": {"names": [name(".envrc")], "omitted": 0},
        "auto_run_uncommitted": {
            "names": [name(".envrc"), name(".vscode/tasks.json")],
            "omitted": 0
        }
    })
}

/// A `sandbox.take` answer that replaced the snapshot of an earlier take.
fn replaced() -> Value {
    let old = "d".repeat(40);
    let empty = json!({"names": [], "omitted": 0});
    json!({
        "outcome": "replaced",
        "branch": "sandbox/taker",
        "state": {"commit": "a".repeat(40), "branch_at": old},
        "tip": "e".repeat(40),
        "commits": 1,
        "uncommitted": empty,
        "auto_run": empty,
        "auto_run_uncommitted": empty,
        "notes": [format!("Previous snapshot {old} was replaced.")]
    })
}

fn reply(request: &Request, takes: &Takes, replace: bool) -> Option<Value> {
    let session = json!({
        "id": SESSION,
        "agent": "shell",
        "agent_base": "shell",
        "capabilities": {"fork": false, "resume": true},
        "cwd": "/workspace/demo",
        "pid": 42424,
        "state": "stopped",
        "state_source": "process",
        "cols": 80,
        "rows": 24,
        "created_at": "2026-07-08T00:00:00Z",
        "updated_at": "2026-07-08T00:01:00Z"
    });
    Some(match request.method() {
        method::DAEMON_HEALTH => json!({
            "status": "ok",
            "daemon_version": "fixture",
            "protocol_version": PROTOCOL_VERSION.get()
        }),
        method::SESSION_LIST => json!([session]),
        method::SESSION_INSPECT => session,
        method::SESSION_DIFF => json!({
            "diff": guest_diff(),
            "base": "main",
            "truncated": false,
            "note": NOTE,
            "sandbox": {"commit": "a".repeat(40)},
        }),
        method::SANDBOX_TAKE => {
            let params = request.params().clone();
            let preview = params["preview"] == json!(true);
            let uncommitted = params["uncommitted"] == json!(true);
            takes.lock().expect("the takes").push(params);
            if replace {
                replaced()
            } else {
                answered(if preview { "preview" } else { "created" }, uncommitted)
            }
        }
        _ => return None,
    })
}

fn serve_connection(stream: UnixStream, takes: &Takes, replace: bool) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let request: Request = serde_json::from_str(line.trim_end()).expect("parse a request");
        let value = reply(&request, takes, replace)
            .unwrap_or_else(|| panic!("unexpected request {}", request.method()));
        let response =
            Response::ok(PROTOCOL_VERSION, request.id(), value).expect("a valid response");
        // The CLI may have gone away already.
        let _ = writeln!(
            reader.get_mut(),
            "{}",
            serde_json::to_string(&response).expect("serialize the response")
        );
    }
}

fn serve(env: &TestEnv) -> Takes {
    serve_with(env, false)
}

/// A daemon whose takes answer that they replaced an earlier snapshot.
fn serve_replaced(env: &TestEnv) -> Takes {
    serve_with(env, true)
}

fn serve_with(env: &TestEnv, replace: bool) -> Takes {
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
    let takes = Takes::default();
    let listener =
        UnixListener::bind(root.join("run/pohunek/daemon.sock")).expect("bind the fixture daemon");
    let recorded = Arc::clone(&takes);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.expect("accept a fixture connection");
            let takes = Arc::clone(&recorded);
            thread::spawn(move || serve_connection(stream, &takes, replace));
        }
    });
    takes
}

/// Runs `sandbox take` on a terminal, typing each answer once its question
/// shows. Returns the transcript and the requests made.
fn take_on_a_terminal(answers: &[(&str, &[u8])]) -> (String, Vec<Value>) {
    on_a_terminal(&["sandbox", "take", SESSION], answers)
}

/// [`take_on_a_terminal`] for any command line.
fn on_a_terminal(arguments: &[&str], answers: &[(&str, &[u8])]) -> (String, Vec<Value>) {
    let env = TestEnv::new().expect("create the hermetic test environment");
    let takes = serve(&env);
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 50,
            cols: 200,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open a pty");
    let std_command = env.command(pohunek_test_support::bin_exe("pohunek"));
    // The shell outlives an interrupt of its group and stays the leader of the
    // terminal until released, so no output is lost when the client exits.
    let mut command = CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg(format!(
        "trap : INT; \"$0\" \"$@\"; echo \"{EXITED}$?:\"; read release"
    ));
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

    for (question, typed) in answers {
        wait_for(question);
        writer.write_all(typed).expect("type the answer");
        writer.flush().expect("flush the answer");
    }
    wait_for(EXITED);
    let shown = transcript();
    writer.write_all(b"\n").expect("release the shell");
    poll_until("the shell to exit", || {
        child.try_wait().expect("poll the shell")
    });
    reader.join().expect("transcript thread");
    let takes = takes.lock().expect("the takes").clone();
    (shown, takes)
}

/// The requests that write: every one but a preview.
fn writes(takes: &[Value]) -> Vec<&Value> {
    takes
        .iter()
        .filter(|params| params["preview"] != json!(true))
        .collect()
}

#[test]
fn yes_takes_exactly_what_was_shown() {
    let (shown, takes) = take_on_a_terminal(&[(UNCOMMITTED, b"y\n"), (AUTO_RUN, b"y\n")]);
    assert!(shown.contains("client-exit:0:"), "{shown}");
    for name in ["loose", ".envrc", ".vscode/tasks.json"] {
        assert!(shown.contains(name), "{shown}");
    }
    let written = writes(&takes);
    assert_eq!(written.len(), 1, "{takes:?}");
    assert_eq!(written[0]["uncommitted"], json!(true));
    assert_eq!(written[0]["accept_auto_run_files"], json!(true));
    assert_eq!(written[0]["expected"]["commit"], json!("a".repeat(40)));
    assert_eq!(written[0]["expected"]["snapshot"], json!("b".repeat(40)));
}

#[test]
fn no_to_the_uncommitted_files_takes_the_commits_alone() {
    let (shown, takes) = take_on_a_terminal(&[(UNCOMMITTED, b"\n"), (AUTO_RUN, b"yes\n")]);
    assert!(shown.contains("client-exit:0:"), "{shown}");
    assert!(!shown.contains(".vscode/tasks.json"), "{shown}");
    let written = writes(&takes);
    assert_eq!(written.len(), 1, "{takes:?}");
    assert_ne!(written[0]["uncommitted"], json!(true));
    assert_eq!(written[0]["accept_auto_run_files"], json!(true));
}

#[test]
fn no_to_the_files_that_run_writes_nothing() {
    let (shown, takes) = take_on_a_terminal(&[(UNCOMMITTED, b"y\n"), (AUTO_RUN, b"\n")]);
    assert!(shown.contains("Nothing was taken."), "{shown}");
    assert!(shown.contains("client-exit:1:"), "{shown}");
    assert_eq!(writes(&takes), Vec::<&Value>::new());
}

#[test]
fn an_interrupt_at_the_question_writes_nothing() {
    // The terminal turns the byte into the interrupt of its foreground group.
    let (shown, takes) = take_on_a_terminal(&[(UNCOMMITTED, b"\x03")]);
    assert!(shown.contains(INTERRUPTED), "{shown}");
    assert_eq!(writes(&takes), Vec::<&Value>::new());
}

#[test]
fn a_terminal_is_given_nothing_of_the_guests_file_that_it_would_act_on() {
    let (shown, _) = on_a_terminal(&["session", "diff", SESSION], &[]);
    assert!(shown.contains("client-exit:0:"), "{shown}");
    assert!(
        shown.contains("+\\u{1b}]52;c;cGF3bmVk\\u{7}\\u{1b}[1A\\u{1b}[2Kgone\\r\\u{202e}"),
        "{shown:?}"
    );
    for acting in ['\u{1b}', '\u{7}', '\u{202e}'] {
        assert!(!shown.contains(acting), "{shown:?}");
    }

    // Nothing the guest wrote follows the command of the note.
    let (before, after) = shown.split_once(NOTE).expect("the note");
    assert!(before.contains("diff --git a/f b/f"), "{shown:?}");
    assert!(!after.contains("cGF3bmVk"), "{shown:?}");

    // A pipe gets the diff as it is.
    let env = TestEnv::new().expect("create the hermetic test environment");
    serve(&env);
    let output = env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(["session", "diff", SESSION])
        .output()
        .expect("run pohunek");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), guest_diff());
}

#[test]
fn a_take_is_held_to_the_state_the_owner_names() {
    let named = format!("{}::{}", "c".repeat(40), "d".repeat(40));
    let (shown, takes) = on_a_terminal(
        &["sandbox", "take", SESSION, "--expect", &named],
        &[(UNCOMMITTED, b"\n"), (AUTO_RUN, b"y\n")],
    );
    assert!(shown.contains("client-exit:0:"), "{shown}");
    let wanted = json!({"commit": "c".repeat(40), "branch_at": "d".repeat(40)});
    assert_eq!(takes.len(), 2, "{takes:?}");
    // The preview shows the pinned state, and the take stays held to it.
    for params in &takes {
        assert_eq!(params["expected"], wanted, "{takes:?}");
    }
    // What was accepted is said.
    assert!(
        shown.contains("It holds these files that tools run by themselves"),
        "{shown}"
    );

    let (shown, takes) = on_a_terminal(&["sandbox", "take", SESSION, "--expect", "nothing"], &[]);
    assert!(shown.contains("as a refusal prints it"), "{shown}");
    assert_eq!(takes, Vec::<Value>::new());
}

#[test]
fn replaced_outcome_prints_the_old_snapshot_id() {
    let env = TestEnv::new().expect("create the hermetic test environment");
    serve_replaced(&env);
    let output = env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(["sandbox", "take", SESSION, "--accept-auto-run-files"])
        .output()
        .expect("run pohunek");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("Replaced branch sandbox/taker (1 commits)."),
        "{stdout:?}"
    );
    let old = "d".repeat(40);
    assert!(
        stderr.contains(&format!("Previous snapshot {old} was replaced.")),
        "{stderr:?}"
    );
}
