//! `pohunek session move` against scripted daemons: what the person reads when
//! a move succeeds, is refused or is interrupted.
//!
//! The daemon of this machine and the one of the target are scripted; the
//! target is reached over SSH through a fake `ssh` that runs the real
//! `pohunek bridge`. The screens, the questions and the exit status are the
//! CLI's.

// Rust guideline compliant 2026-06-26

#![cfg(unix)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::fs::write_executable;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use protocol::{ErrorClass, ProtocolError, Request, Response, PROTOCOL_VERSION};
use serde_json::{json, Value};

use netbird_status::{FakeNetbird, NbPeer, NbStatus};

#[path = "support/netbird_status.rs"]
mod netbird_status;

const SESSION: &str = "s-01K0MOVE0000000000000000AA";
/// The name the person types for the target.
const TARGET: &str = "mac-mini";

/// What a scripted daemon answers.
#[derive(Default)]
struct Script {
    /// The answer to a plan.
    plan: Option<Result<Value, ProtocolError>>,
    /// The answer to a plan that ends the work left running.
    plan_ending_background: Option<Value>,
    /// The custody `session.inspect` reports before and after the move ran.
    before: Value,
    after: Value,
    /// The custody of each `session_updated` of the subscription.
    events: Vec<Value>,
    /// Keeps the subscription open after the events.
    held: bool,
    inspected: AtomicUsize,
    /// The `send` entry the list holds, and every write of the list.
    held_entry: Value,
    written: Arc<Mutex<Vec<(String, Value)>>>,
}

/// The stable id the daemon of the target reports.
fn target_host_id() -> String {
    format!("host_2{}", "A".repeat(42))
}

fn governance() -> Value {
    let status = protocol::HostGovernanceStatus::new(
        protocol::HostId::parse(&target_host_id()).expect("host id"),
        None,
        None,
        None,
        None,
        protocol::ApprovalKeyReference::from_ed25519_verifying_key_bytes([7; 32]),
    )
    .expect("a governance status");
    serde_json::to_value(status).expect("status")
}

fn custody(state: &str, step: &str, reason: Option<&str>) -> Value {
    let mut custody = json!({
        "state": state,
        "epoch": 1,
        "move_step": step,
        "peer": {
            "host_id": "host_target", "overlay": "netbird",
            "peer_id": "peer-b", "label": TARGET,
        },
    });
    if let Some(reason) = reason {
        custody["reason"] = json!(reason);
    }
    custody
}

fn session(custody: &Value) -> Value {
    let mut session = json!({
        "id": SESSION,
        "name": "fix-login",
        "agent": "claude",
        "agent_base": "claude",
        "cwd": "/workspace/app",
        "worktree_path": "/",
        "pid": 4242,
        "cols": 120,
        "rows": 40,
        "state": "running",
        "state_source": "process",
        "warnings": [],
        "attached_clients": 0,
        "created_at": "2026-12-10T09:00:00Z",
        "updated_at": "2026-12-10T11:16:00Z",
    });
    if !custody.is_null() {
        session["custody"] = custody.clone();
    }
    session
}

fn answer(script: &Script, request: &Request) -> Result<Value, ProtocolError> {
    Ok(match request.method() {
        "session.list" => json!([session(&script.before)]),
        "host.governance.inspect" => governance(),
        "move.peers" => json!({"send": [script.held_entry], "receive": []}),
        "move.allow_target" | "move.allow_source" => {
            script
                .written
                .lock()
                .expect("written")
                .push((request.method().to_owned(), request.params().clone()));
            if request.method() == "move.allow_target" {
                json!({"send": [request.params()], "receive": []})
            } else {
                json!({"send": [], "receive": [request.params()["peer"]]})
            }
        }
        "session.inspect" => {
            if script.inspected.fetch_add(1, Ordering::SeqCst) == 0 {
                session(&script.before)
            } else {
                session(&script.after)
            }
        }
        "session.move" => {
            let ending = request.params()["end_background"] == json!(true);
            let plan = match &script.plan_ending_background {
                Some(plan) if ending => plan.clone(),
                _ => script.plan.clone().expect("a scripted plan")?,
            };
            if request.params()["plan_only"] == json!(true) {
                plan
            } else {
                json!({"move_id": "01K0MOVE", "blockers": [], "warnings": []})
            }
        }
        _ => json!({
            "status": "ok",
            "daemon_version": "fixture",
            "protocol_version": PROTOCOL_VERSION.get(),
        }),
    })
}

fn serve_connection(connection: UnixStream, script: &Script) {
    let mut writer = connection.try_clone().expect("clone the connection");
    let mut lines = BufReader::new(connection).lines();
    while let Some(Ok(line)) = lines.next() {
        let request: Request = serde_json::from_str(&line).expect("one request line");
        let subscribes = request.method() == protocol::method::SUBSCRIBE;
        let response = if subscribes {
            Response::ok(PROTOCOL_VERSION, request.id(), json!({"subscribed": true}))
        } else {
            match answer(script, &request) {
                Ok(result) => Response::ok(PROTOCOL_VERSION, request.id(), result),
                Err(error) => Response::err(PROTOCOL_VERSION, request.id(), error),
            }
        };
        let response = serde_json::to_string(&response.expect("response")).expect("line");
        // The CLI may have left already.
        if writeln!(writer, "{response}").is_err() {
            break;
        }
        if subscribes {
            for custody in &script.events {
                let event = json!({
                    "v": PROTOCOL_VERSION.get(),
                    "event": "session_updated",
                    "session": session(custody),
                });
                if writeln!(writer, "{event}").is_err() {
                    return;
                }
            }
            if script.held {
                let _gone = lines.next();
            }
            break;
        }
    }
}

/// Serves `script` on the daemon socket below `runtime` until the test ends.
fn serve(runtime: &Path, script: Script) {
    let directory = runtime.join("pohunek");
    std::fs::create_dir_all(&directory).expect("create the socket directory");
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
        .expect("make the socket directory private");
    let listener = UnixListener::bind(directory.join("daemon.sock")).expect("bind");
    let script = Arc::new(script);
    std::thread::spawn(move || {
        while let Ok((connection, _)) = listener.accept() {
            let script = Arc::clone(&script);
            std::thread::spawn(move || serve_connection(connection, &script));
        }
    });
}

/// This machine, whose `mac-mini` is the machine `target`.
struct Machines {
    here: TestEnv,
    target: TestEnv,
}

impl Machines {
    fn new(here: Script, target: Script) -> Self {
        let machines = Self {
            here: TestEnv::new().expect("this machine"),
            target: TestEnv::new().expect("the target"),
        };
        serve(machines.here.runtime_dir(), here);
        serve(machines.target.runtime_dir(), target);
        let bin = machines.here.root().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        write_executable(
            bin.join("ssh"),
            format!(
                "#!/bin/sh\nexport XDG_RUNTIME_DIR='{}'\nexec '{}' bridge\n",
                machines.target.runtime_dir().display(),
                pohunek_test_support::bin_exe("pohunek").display(),
            ),
        )
        .expect("the fake ssh");
        let config = machines.here.config_home().join("pohunek");
        std::fs::create_dir_all(&config).expect("config");
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700))
            .expect("private config");
        let hosts = config.join("hosts.toml");
        std::fs::write(
            &hosts,
            format!(
                "[[host]]\nname = \"{TARGET}\"\ntransport = \"ssh\"\nssh_host = \"{TARGET}\"\n"
            ),
        )
        .expect("hosts.toml");
        std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o600))
            .expect("private hosts.toml");
        machines
    }

    fn command(&self) -> std::process::Command {
        let mut command = self.here.command(pohunek_test_support::bin_exe("pohunek"));
        command
            .args(["session", "move", TARGET])
            .env("PATH", self.here.root().join("bin"))
            .stdin(Stdio::null());
        command
    }

    fn run(&self) -> Output {
        self.command().output().expect("run the CLI")
    }
}

/// What the person sees, and whether the command reports success.
fn screen(output: &Output) -> (String, Option<i32>) {
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (text, output.status.code())
}

fn finding(code: &str, detail: &str) -> Value {
    json!({"code": code, "detail": detail})
}

fn planned(blockers: &[Value], warnings: &[Value]) -> Value {
    json!({"blockers": blockers, "warnings": warnings})
}

fn refused(code: &str) -> Result<Value, ProtocolError> {
    Err(ProtocolError::new(
        ErrorClass::Daemon,
        code,
        "the daemon's own words",
        None,
    ))
}

/// The custody of a move that goes as it should.
fn steps() -> Vec<Value> {
    vec![
        custody("fenced", "stopping", None),
        custody("fenced", "captured", None),
        custody("releasing", "releasing", None),
        custody("away", "away", None),
    ]
}

#[test]
fn the_common_move_is_one_command_and_asks_nothing() {
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(
                &[],
                &[finding("ignored_files", "3 ignored files stay here")],
            ))),
            after: custody("away", "away", None),
            events: steps(),
            ..Script::default()
        },
        Script {
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let (text, code) = screen(&machines.run());
    assert_eq!(
        text,
        format!(
            "Moving fix-login (claude) to mac-mini.\n\
             \x20 note: 3 ignored files stay here\n\
             \x20 stopping the agent\n\
             \x20 sending\n\
             \x20 handing over\n\
             Moved. The agent runs on mac-mini: pohunek attach mac-mini/{SESSION}\n"
        )
    );
    assert_eq!(code, Some(0));
}

#[test]
fn a_refused_move_names_every_reason_and_what_to_do() {
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(
                &[
                    finding(
                        "session_not_idle",
                        "the agent is working; wait for the end of its turn, then run this again",
                    ),
                    finding(
                        "background_work",
                        "shell command `npm run dev` is still running; wait for it, or end it \
                         with the move (it is not started again)",
                    ),
                ],
                &[],
            ))),
            ..Script::default()
        },
        Script::default(),
    );
    let (text, code) = screen(&machines.run());
    assert_eq!(
        text,
        "Not moved, nothing changed: fix-login stays here.\n\
         \x20 - the agent is working; wait for the end of its turn, then run this again\n\
         \x20 - shell command `npm run dev` is still running; wait for it, or end it with the \
         move (it is not started again)\n\
         \x20 to end that work with the move: pohunek session move mac-mini --end-background\n"
    );
    assert_eq!(code, Some(1));
}

#[test]
fn a_host_that_is_no_target_yet_gets_the_commands_that_make_it_one() {
    let machines = Machines::new(
        Script {
            plan: Some(refused("move_peer_not_allowed")),
            ..Script::default()
        },
        Script::default(),
    );
    let (text, code) = screen(&machines.run());
    assert_eq!(
        text,
        "Not moved, nothing changed: mac-mini is not a move target yet.\n\
         \x20 here: pohunek move allow-to mac-mini\n\
         \x20 on mac-mini: pohunek move allow-from <this host>\n\
         \x20 then: pohunek session move mac-mini\n"
    );
    assert_eq!(code, Some(1));
}

#[test]
fn a_move_the_target_drops_returns_the_session_and_says_why() {
    let back = custody("owner", "rolled_back", Some("move_peer_unreachable"));
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[], &[]))),
            after: back.clone(),
            events: vec![
                custody("fenced", "stopping", None),
                custody("fenced", "captured", None),
                back,
            ],
            ..Script::default()
        },
        Script::default(),
    );
    let (text, code) = screen(&machines.run());
    assert_eq!(
        text,
        "Moving fix-login (claude) to mac-mini.\n\
         \x20 stopping the agent\n\
         \x20 sending\n\
         Not moved: mac-mini stopped answering. The session stays here. Its agent is being \
         started again.\n\
         \x20 run again: pohunek session move mac-mini\n"
    );
    assert_eq!(code, Some(1));
}

#[test]
fn a_handover_nobody_answered_says_that_it_settles_by_itself() {
    let unknown = custody("releasing", "releasing", Some("commit_unanswered"));
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[], &[]))),
            after: unknown.clone(),
            events: vec![
                custody("fenced", "stopping", None),
                custody("fenced", "captured", None),
                custody("releasing", "releasing", None),
                unknown,
            ],
            ..Script::default()
        },
        Script::default(),
    );
    let (text, code) = screen(&machines.run());
    assert_eq!(
        text,
        format!(
            "Moving fix-login (claude) to mac-mini.\n\
             \x20 stopping the agent\n\
             \x20 sending\n\
             \x20 handing over\n\
             Not known yet whether mac-mini took the session: it did not answer.\n\
             \x20 The session is paused here and settles by itself once mac-mini answers. \
             Nothing to do.\n\
             \x20 Only if mac-mini is gone for good: pohunek session take-back {SESSION}\n"
        )
    );
    assert_eq!(code, Some(1));
}

#[test]
fn a_command_run_again_reports_a_move_that_already_waits_for_its_answer() {
    let unknown = custody("releasing", "releasing", Some("commit_unanswered"));
    let machines = Machines::new(
        Script {
            before: unknown.clone(),
            after: unknown,
            // Nothing more happens, so no event comes.
            held: true,
            ..Script::default()
        },
        Script::default(),
    );
    let (text, code) = screen(&machines.run());
    assert_eq!(
        text,
        format!(
            "A move of fix-login to mac-mini is running; following it.\n\
             Not known yet whether mac-mini took the session: it did not answer.\n\
             \x20 The session is paused here and settles by itself once mac-mini answers. \
             Nothing to do.\n\
             \x20 Only if mac-mini is gone for good: pohunek session take-back {SESSION}\n"
        )
    );
    assert_eq!(code, Some(1));
}

#[test]
fn an_interrupted_watch_leaves_the_move_running() {
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[], &[]))),
            events: vec![custody("fenced", "stopping", None)],
            held: true,
            ..Script::default()
        },
        Script::default(),
    );
    let mut watching = machines
        .command()
        .stdout(Stdio::piped())
        .spawn()
        .expect("run the CLI");
    let mut output = BufReader::new(watching.stdout.take().expect("stdout"));
    let mut text = String::new();
    while !text.ends_with("  stopping the agent\n") {
        assert_ne!(output.read_line(&mut text).expect("a line"), 0, "{text}");
    }
    let pid = Pid::from_raw(i32::try_from(watching.id()).expect("pid"));
    kill(pid, Signal::SIGINT).expect("interrupt the CLI");
    output.read_to_string(&mut text).expect("the rest");
    assert_eq!(
        text,
        format!(
            "Moving fix-login (claude) to mac-mini.\n\
             \x20 stopping the agent\n\
             \n\
             The move goes on without this terminal.\n\
             \x20 see how it ends: pohunek session inspect {SESSION}\n"
        )
    );
    assert_eq!(watching.wait().expect("the CLI ends").code(), Some(130));
}

#[test]
fn work_left_running_is_ended_only_after_a_yes() {
    let left = "shell command `npm run dev` is still running; wait for it, or end it with the \
                move (it is not started again)";
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[finding("background_work", left)], &[]))),
            plan_ending_background: Some(planned(&[], &[])),
            after: custody("away", "away", None),
            events: steps(),
            ..Script::default()
        },
        Script {
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let prepared = machines.command();
    let mut command = CommandBuilder::new(prepared.get_program());
    command.args(prepared.get_args());
    command.env_clear();
    for (name, value) in machines.here.command("true").get_envs() {
        command.env(name, value.expect("a value"));
    }
    command.env("PATH", machines.here.root().join("bin"));
    command.cwd(prepared.get_current_dir().expect("a directory"));
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 200,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("a terminal");
    let mut asked = pty.slave.spawn_command(command).expect("run the CLI");
    drop(pty.slave);
    let mut output = pty
        .master
        .try_clone_reader()
        .expect("the terminal\x27s output");
    let mut input = pty.master.take_writer().expect("the terminal\x27s input");
    let mut seen = Vec::new();
    let mut byte = [0_u8];
    while !seen.ends_with(b"[y/N] ") {
        assert_ne!(output.read(&mut byte).expect("output"), 0, "no question");
        seen.push(byte[0]);
    }
    input.write_all(b"y\n").expect("answer");
    // The terminal reports an error, not an end, once the CLI left.
    while let Ok(1) = output.read(&mut byte) {
        seen.push(byte[0]);
    }
    assert_eq!(
        String::from_utf8_lossy(&seen).replace('\r', ""),
        format!(
            "Work left running would be lost:\n\
             \x20 - {left}\n\
             End it and move? [y/N] y\n\
             Moving fix-login (claude) to mac-mini.\n\
             \x20 stopping the agent\n\
             \x20 sending\n\
             \x20 handing over\n\
             Moved. The agent runs on mac-mini: pohunek attach mac-mini/{SESSION}\n"
        )
    );
    assert!(asked.wait().expect("the CLI ends").success());
}

#[test]
fn a_host_is_paired_by_the_name_the_host_list_shows() {
    let written = Arc::new(Mutex::new(Vec::new()));
    let peer = json!({"host_id": target_host_id(), "overlay": "netbird", "peer_id": "key-mac"});
    let machines = Machines::new(
        Script {
            held_entry: json!({
                "peer": peer,
                "projects": ["github.com/acme/api"],
                "session_may_move": "allow",
                "on_lid_close": true,
            }),
            written: Arc::clone(&written),
            ..Script::default()
        },
        Script::default(),
    );
    let bin = machines.here.root().join("bin");
    FakeNetbird::new(machines.here.root(), &bin).install(&NbStatus::new(
        "127.0.0.1",
        vec![NbPeer::new(TARGET, "key-mac", "127.0.0.2")],
    ));
    let run = |arguments: &[&str]| {
        let output = machines
            .here
            .command(pohunek_test_support::bin_exe("pohunek"))
            .args(arguments)
            .env("PATH", &bin)
            .stdin(Stdio::null())
            .output()
            .expect("run the CLI");
        screen(&output)
    };

    let (text, code) = run(&[
        "move",
        "allow-to",
        TARGET,
        "--project",
        "github.com/acme/app",
    ]);
    assert_eq!(
        text,
        "Sessions may move to mac-mini from: github.com/acme/api, github.com/acme/app\n\
         \x20 once, on mac-mini: pohunek move allow-from nb-self\n"
    );
    assert_eq!(code, Some(0));
    let (text, code) = run(&["move", "allow-from", TARGET]);
    assert_eq!(text, "Sessions from mac-mini are accepted here.\n");
    assert_eq!(code, Some(0));

    let written = written.lock().expect("written");
    assert_eq!(written.len(), 2, "{written:?}");
    // What the entry already allowed stays.
    assert_eq!(written[0].1["peer"], peer);
    assert_eq!(written[0].1["session_may_move"], "allow");
    assert_eq!(written[0].1["on_lid_close"], true);
    assert_eq!(written[1].1["peer"], peer);

    let (text, code) = run(&["move", "allow-from", "desktop"]);
    assert_eq!(
        text,
        "Nothing changed: no overlay lists a host named desktop. Moves go over an overlay.\n\
         \x20 see the names: pohunek host list\n"
    );
    assert_eq!(code, Some(1));
}
