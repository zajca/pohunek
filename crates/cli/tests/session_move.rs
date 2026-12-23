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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
/// How long a slow plan takes: long enough for a signal to arrive first.
const PLAN_DELAY: Duration = Duration::from_secs(2);
/// How long a command that should end by itself may take before the scenario
/// calls it hanging.
const HANG: Duration = Duration::from_secs(30);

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
    /// The registered project the daemon lists.
    project: Value,
    written: Arc<Mutex<Vec<(String, Value)>>>,
    /// The answer to every plan from the given call on, counted from zero.
    later_plan: Option<(usize, Value)>,
    planned: AtomicUsize,
    /// What the agent does at each `session.inspect`; the last one stays.
    activities: Vec<&'static str>,
    /// Sends an `agent_state` event before the others.
    wakes: bool,
    /// The `receive` list of this host.
    receive: Vec<Value>,
    /// The refusal `session.attach` answers.
    attach: Option<ProtocolError>,
    /// `session.attach` hands out a stream that ends at once.
    streams: bool,
    /// What a started move waits on.
    awaits: Option<&'static str>,
    /// Several sessions that answer each for itself.
    herd: Option<Herd>,
    /// What `session.prepared` answers.
    prepared: Vec<Value>,
    /// What a confirmed `session.take_over` answers.
    taken: Option<Result<Value, ProtocolError>>,
    /// Overrides what `session.list` and `session.inspect` report.
    listed: Vec<Value>,
    /// The refusal a plan of `session.take_over` answers.
    refused_plan: Option<ProtocolError>,
    /// The refusal `session.take_back` answers.
    refused_take_back: Option<ProtocolError>,
    /// The plan, counted from zero, whose call is announced here and answered
    /// only after [`PLAN_DELAY`].
    slow_plan: Option<(usize, Sender<()>)>,
}

/// One session of a [`Herd`].
struct Member {
    id: &'static str,
    name: &'static str,
    state: &'static str,
    /// Extra fields of its `SessionInfo`.
    extra: Value,
    /// What stands in its way.
    blockers: Vec<Value>,
    /// The refusal `session.move` answers, from the given plan on.
    refusal: Option<(usize, &'static str)>,
    /// The daemon of this machine is gone once its move was started.
    takes_the_daemon_down: bool,
    /// How many plans after the first still find the agent working; each
    /// reports the end of a turn afterwards. `usize::MAX` never ends.
    busy: usize,
    repository: &'static str,
    planned: AtomicUsize,
    started: AtomicBool,
}

impl Member {
    fn new(id: &'static str, name: &'static str) -> Self {
        Self {
            id,
            name,
            state: "running",
            extra: json!({}),
            blockers: Vec::new(),
            refusal: None,
            takes_the_daemon_down: false,
            busy: 0,
            repository: "github.com/acme/app",
            planned: AtomicUsize::new(0),
            started: AtomicBool::new(false),
        }
    }

    fn info(&self) -> Value {
        let custody = if self.started.load(Ordering::SeqCst) {
            custody("away", "away", None)
        } else {
            Value::Null
        };
        let mut info = session(&custody);
        info["id"] = json!(self.id);
        info["name"] = json!(self.name);
        info["state"] = json!(self.state);
        info["activity"] = json!("idle");
        for (key, value) in self.extra.as_object().expect("extra fields") {
            info[key] = value.clone();
        }
        info
    }
}

#[derive(Default)]
struct Herd {
    members: Vec<Member>,
    subscribers: Mutex<Vec<Sender<String>>>,
    /// Repositories this host lets go to the target; `None` lets every one.
    consented: Option<Mutex<Vec<String>>>,
    down: AtomicBool,
}

impl Herd {
    fn of(members: Vec<Member>) -> Self {
        Self {
            members,
            ..Self::default()
        }
    }

    fn publish(&self, event: &Value) {
        for subscriber in self.subscribers.lock().expect("subscribers").iter() {
            // A command that left has closed its end.
            let _closed = subscriber.send(event.to_string());
        }
    }

    fn member(&self, id: &Value) -> &Member {
        self.members
            .iter()
            .find(|member| id == member.id)
            .unwrap_or_else(|| panic!("a scripted session {id}"))
    }

    /// The answer about a session; `None` when the script answers.
    fn answer(&self, script: &Script, request: &Request) -> Option<Result<Value, ProtocolError>> {
        let params = request.params();
        Some(match request.method() {
            "session.list" => Ok(Value::Array(
                self.members.iter().map(Member::info).collect(),
            )),
            "session.inspect" => Ok(self.member(params).info()),
            "move.allow_target" => {
                if let Some(consented) = &self.consented {
                    let projects = params["projects"].as_array().expect("projects");
                    consented.lock().expect("consented").extend(
                        projects
                            .iter()
                            .map(|project| project.as_str().expect("a name").to_owned()),
                    );
                }
                return None;
            }
            "session.move" => self.moving(script, params),
            _ => return None,
        })
    }

    fn moving(&self, script: &Script, params: &Value) -> Result<Value, ProtocolError> {
        let member = self.member(&params["session_id"]);
        if let Some((from, code)) = member.refusal {
            if member.planned.load(Ordering::SeqCst) >= from {
                return refused(code);
            }
        }
        if params["plan_only"] != json!(true) {
            script
                .written
                .lock()
                .expect("written")
                .push(("session.move".to_owned(), params.clone()));
            member.started.store(true, Ordering::SeqCst);
            if member.takes_the_daemon_down {
                self.down.store(true, Ordering::SeqCst);
                // Every event stream ends with it.
                self.subscribers.lock().expect("subscribers").clear();
                return Ok(json!({"move_id": "01K0MOVE", "blockers": [], "warnings": []}));
            }
            self.publish(&json!({
                "v": PROTOCOL_VERSION.get(),
                "event": "session_updated",
                "session": member.info(),
            }));
            return Ok(json!({"move_id": "01K0MOVE", "blockers": [], "warnings": []}));
        }
        let call = member.planned.fetch_add(1, Ordering::SeqCst);
        let mut blockers = member.blockers.clone();
        let consented = self.consented.as_ref().is_none_or(|list| {
            list.lock()
                .expect("consented")
                .iter()
                .any(|name| name == member.repository)
        });
        if !consented {
            blockers.push(finding("project_not_allowed", "not allowed to move there"));
        }
        if call < member.busy {
            blockers.push(finding("session_not_idle", "the agent is working"));
            if member.busy != usize::MAX {
                self.publish(&json!({
                    "v": PROTOCOL_VERSION.get(),
                    "event": "agent_state",
                    "session_id": member.id,
                    "activity": "idle",
                    "source": "screen_manifest",
                }));
            }
        }
        let mut plan = planned(&blockers, &[]);
        plan["repository"] = json!(member.repository);
        Ok(plan)
    }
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
        "since": "2026-12-23T14:02:11Z",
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

/// A host that removes a session with its descendants.
fn cascading_host() -> Value {
    let mut host = json!({
        "daemon_version": "fixture",
        "protocol_version": PROTOCOL_VERSION.get(),
        "supported_agents": ["codex"],
        "runtimes": [],
        "session_remove_tree_supported": true,
    });
    for flag in [
        "git_available",
        "worktree_supported",
        "terminal_read_supported",
        "output_read_supported",
        "session_wait_supported",
        "session_wait_turn_supported",
        "session_new_cwd_supported",
        "session_new_input_ack_supported",
        "session_new_secret_env_supported",
        "session_new_request_id_supported",
        "session_new_context_pin_supported",
        "session_new_fetch_ref_supported",
        "session_attention_isolation_supported",
        "session_list_tree_filters_supported",
        "session_retention_selector_supported",
        "session_adopt_supported",
        "package_install_commands_supported",
        "package_install_index_supported",
        "package_bind_profile_expected_supported",
        "package_install_index_context_supported",
        "package_create_profile_supported",
        "package_create_profile_options_supported",
        "package_create_preset_supported",
        "package_remove_profile_supported",
        "integration_agent_skill_supported",
        "package_index_apply_supported",
        "session_new_branch_source_supported",
        "session_new_agent_options_supported",
        "session_new_skip_repo_hooks_supported",
    ] {
        host[flag] = json!(false);
    }
    host
}

/// The answers a take-over and the list of moved sessions ask for.
fn take_over_answer(script: &Script, request: &Request) -> Option<Result<Value, ProtocolError>> {
    Some(Ok(match request.method() {
        "session.list" if !script.listed.is_empty() => json!(script.listed),
        "session.inspect" if !script.listed.is_empty() => script.listed[0].clone(),
        "session.prepared" => json!({"sessions": script.prepared}),
        "session.take_over" => {
            if request.params()["confirm"] == json!(true) {
                return Some(script.taken.clone().expect("a scripted take-over"));
            }
            if let Some(refusal) = &script.refused_plan {
                return Some(Err(refusal.clone()));
            }
            let one = script.prepared.first().expect("something prepared");
            json!({"peer": one["peer"], "name": one["name"],
                   "captured_at": one["captured_at"], "age_seconds": one["age_seconds"]})
        }
        "session.remove"
            if !request.params().is_object()
                && script.listed.first().is_some_and(|session| {
                    session["custody"]["reason"] == json!("newer_work_here")
                }) =>
        {
            return Some(Err(ProtocolError::session_remove_newer_work(
                "fix-login",
                &protocol::SessionId(SESSION.to_owned()),
                &protocol::HostRef {
                    host_id: "host_target".to_owned(),
                    overlay: "netbird".to_owned(),
                    peer_id: "peer-b".to_owned(),
                    label: TARGET.to_owned(),
                },
                "38 minutes ago",
            )))
        }
        "session.remove" => {
            script
                .written
                .lock()
                .expect("written")
                .push((request.method().to_owned(), request.params().clone()));
            json!({"removed": true, "stopped": false, "worktrees_removed": 0, "worktrees_failed": 0})
        }
        "host.inspect" => return Some(Ok(cascading_host())),
        "session.remove_tree" => {
            let peer = script.listed.first()?["custody"]["peer"].clone();
            return Some(Err(ProtocolError::session_moved(Some(
                &serde_json::from_value(peer).expect("a host"),
            ))));
        }
        "session.take_back" => {
            if let Some(refusal) = &script.refused_take_back {
                return Some(Err(refusal.clone()));
            }
            script
                .written
                .lock()
                .expect("written")
                .push((request.method().to_owned(), request.params().clone()));
            json!({"session": script.listed[0]})
        }
        _ => return None,
    }))
}

fn answer(script: &Script, request: &Request) -> Result<Value, ProtocolError> {
    if let Some(answered) = script
        .herd
        .as_ref()
        .and_then(|herd| herd.answer(script, request))
    {
        return answered;
    }
    if let Some(answered) = take_over_answer(script, request) {
        return answered;
    }
    Ok(match request.method() {
        "session.list" => json!([session(&script.before)]),
        "host.governance.inspect" => governance(),
        "session.move_cancel" => json!({"move_id": "01K0MOVE"}),
        "session.attach" => {
            script
                .written
                .lock()
                .expect("written")
                .push((request.method().to_owned(), request.params().clone()));
            if script.streams {
                return Ok(json!({"stream_id": "stream-1"}));
            }
            return Err(script.attach.clone().expect("a scripted attach"));
        }
        "project.list" => {
            let listed: Vec<&Value> = Some(&script.project)
                .filter(|project| !project.is_null())
                .into_iter()
                .collect();
            json!(listed)
        }
        "move.peers" => {
            let send: Vec<&Value> = Some(&script.held_entry)
                .filter(|entry| !entry.is_null())
                .into_iter()
                .collect();
            json!({"send": send, "receive": script.receive})
        }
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
            let asked = script.inspected.fetch_add(1, Ordering::SeqCst);
            let mut inspected = if asked == 0 {
                session(&script.before)
            } else {
                session(&script.after)
            };
            // A session whose stream ended no longer runs here.
            if script.streams && asked > 0 {
                inspected["state"] = json!("stopped");
            }
            if let Some(activity) = script.activities.get(asked).or(script.activities.last()) {
                inspected["activity"] = json!(activity);
            }
            inspected
        }
        "session.move" => {
            let ending = request.params()["end_background"] == json!(true);
            if request.params()["plan_only"] != json!(true) {
                script
                    .written
                    .lock()
                    .expect("written")
                    .push((request.method().to_owned(), request.params().clone()));
                let mut started = json!({"move_id": "01K0MOVE", "blockers": [], "warnings": []});
                if let Some(awaits) = script.awaits {
                    started["awaits"] = json!(awaits);
                }
                return Ok(started);
            }
            let call = script.planned.fetch_add(1, Ordering::SeqCst);
            if let Some((_, asked)) = script.slow_plan.as_ref().filter(|(at, _)| *at == call) {
                asked.send(()).expect("the scenario listens");
                std::thread::sleep(PLAN_DELAY);
            }
            match (&script.plan_ending_background, &script.later_plan) {
                (Some(plan), _) if ending => plan.clone(),
                (_, Some((from, plan))) if call >= *from => plan.clone(),
                _ => script.plan.clone().expect("a scripted plan")?,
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
        let first: Value = serde_json::from_str(&line).expect("one line");
        if first.get("attach").is_some() {
            // The raw stream of an attach: it ends right away.
            return;
        }
        let request: Request = serde_json::from_value(first).expect("one request line");
        let subscribes = request.method() == protocol::method::SUBSCRIBE;
        let down = script
            .herd
            .as_ref()
            .is_some_and(|herd| herd.down.load(Ordering::SeqCst));
        if down {
            return;
        }
        // Registered before the answer, so that no later event is missed.
        let events = script.herd.as_ref().filter(|_| subscribes).map(|herd| {
            let (sender, receiver) = channel();
            herd.subscribers.lock().expect("subscribers").push(sender);
            receiver
        });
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
        if let Some(events) = events {
            for event in events {
                if writeln!(writer, "{event}").is_err() {
                    break;
                }
            }
            break;
        }
        if subscribes {
            if script.wakes {
                let event = json!({
                    "v": PROTOCOL_VERSION.get(),
                    "event": "agent_state",
                    "session_id": SESSION,
                    "activity": "idle",
                    "source": "screen_manifest",
                });
                if writeln!(writer, "{event}").is_err() {
                    return;
                }
            }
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

/// This machine, whose `mac-mini` is the machine `target` and whose
/// `desktop` is a third one.
struct Machines {
    here: TestEnv,
    target: TestEnv,
    third: TestEnv,
}

impl Machines {
    fn new(here: Script, target: Script) -> Self {
        Self::of_three(here, target, Script::default())
    }

    fn of_three(here: Script, target: Script, third: Script) -> Self {
        let machines = Self {
            here: TestEnv::new().expect("this machine"),
            target: TestEnv::new().expect("the target"),
            third: TestEnv::new().expect("the third machine"),
        };
        serve(machines.here.runtime_dir(), here);
        serve(machines.target.runtime_dir(), target);
        serve(machines.third.runtime_dir(), third);
        let bin = machines.here.root().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        write_executable(
            bin.join("ssh"),
            format!(
                "#!/bin/sh\ncase \"$*\" in\n*desktop*) export XDG_RUNTIME_DIR='{}';;\n\
                 *) export XDG_RUNTIME_DIR='{}';;\nesac\nexec '{}' bridge\n",
                machines.third.runtime_dir().display(),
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
                "[[host]]\nname = \"{TARGET}\"\ntransport = \"ssh\"\nssh_host = \"{TARGET}\"\n\
                 [[host]]\nname = \"desktop\"\ntransport = \"ssh\"\nssh_host = \"desktop\"\n"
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
    json!({
        "blockers": blockers,
        "warnings": warnings,
        "repository": "github.com/acme/app",
        "retry_max_ms": 300_000,
    })
}

/// The screen of a handover nobody answered.
fn unknown_screen() -> String {
    "Not known yet whether mac-mini took the session: it did not answer.\n\
         \x20 This is not finished. Work here is paused since 2026-12-23 14:02 UTC; nothing is \
         lost.\n\
         \x20 It settles by itself: mac-mini is asked again within 5 min of being reachable. \
         There is no time limit.\n\
         \x20 Worry if mac-mini has been reachable longer than that and it is still paused: \
         pohunek session inspect fix-login\n\
         \x20 Only if mac-mini is gone for good: pohunek session take-back fix-login\n"
        .to_string()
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
        "Moving fix-login (claude) to mac-mini.\n\
             \x20 note: 3 ignored files stay here\n\
             \x20 stopping the agent\n\
             \x20 sending\n\
             \x20 handing over\n\
             Moved. The agent runs on mac-mini: pohunek attach mac-mini/fix-login\n"
            .to_string()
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
            plan: Some(Err(ProtocolError::move_peer_not_allowed("not_listed"))),
            ..Script::default()
        },
        Script::default(),
    );
    let (text, code) = screen(&machines.run());
    assert_eq!(
        text,
        "Not moved, nothing changed: mac-mini is not a move target yet.\n\
         \x20 allow it: pohunek move allow-to mac-mini\n\
         \x20 on mac-mini, accept sessions of the host that runs this one: pohunek move allow-from, \
         with its name in `pohunek host list` there\n\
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
             \x20 handing over\n{}",
            unknown_screen()
        )
    );
    assert_eq!(code, Some(1));
}

#[test]
fn a_command_run_again_reports_a_move_that_already_waits_for_its_answer() {
    let unknown = custody("releasing", "releasing", Some("commit_unanswered"));
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[], &[]))),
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
            "A move of fix-login to mac-mini is running; following it.\n{}",
            unknown_screen()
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
        .stderr(Stdio::piped())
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
    watching
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut text)
        .expect("the result");
    assert_eq!(
        text,
        "Moving fix-login (claude) to mac-mini.\n\
             \x20 stopping the agent\n\
             \n\
             The move goes on without this terminal.\n\
             \x20 see how it ends: pohunek session inspect fix-login\n"
            .to_string()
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
             Moved. The agent runs on mac-mini: pohunek attach mac-mini/fix-login\n"
        )
    );
    assert!(asked.wait().expect("the CLI ends").success());
}

#[test]
fn stopping_from_inside_the_repository_stops_it_and_allows_nothing_new() {
    let written = Arc::new(Mutex::new(Vec::new()));
    let peer = json!({"host_id": target_host_id(), "overlay": "netbird", "peer_id": "key-mac"});
    let checkout = pohunek_test_support::tempdir().expect("a checkout");
    let root = checkout.path().canonicalize().expect("canonical checkout");
    let machines = Machines::new(
        Script {
            held_entry: json!({
                "peer": peer,
                "projects": ["github.com/acme/app"],
                "prepare": ["github.com/acme/app"],
            }),
            project: json!({
                "id": "p-1",
                "label": "app",
                "repo_root": root,
                "git_common_dir": root.join(".git"),
                "origin_url": "git@github.com:acme/app.git",
                "source": "manual",
                "is_bare": false,
                "added_at": "2026-12-23T00:00:00Z",
                "last_used_at": "2026-12-23T00:00:00Z",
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
    let output = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(["move", "allow-to", TARGET, "--no-prepare"])
        .current_dir(&root)
        .env("PATH", &bin)
        .stdin(Stdio::null())
        .output()
        .expect("run the CLI");
    let (text, code) = screen(&output);
    assert_eq!(
        text,
        "No longer sent ahead to mac-mini: github.com/acme/app\n\
         \x20 their sessions can still move there\n"
    );
    assert_eq!(code, Some(0));
    let written = written.lock().expect("written");
    assert_eq!(written[0].1["prepare"], json!([]));
    assert_eq!(written[0].1["projects"], json!(["github.com/acme/app"]));
}

#[test]
fn preparing_is_asked_for_and_says_what_is_sent_and_who_loses_it() {
    let written = Arc::new(Mutex::new(Vec::new()));
    let desk = json!({"host_id": "h-desk", "overlay": "netbird", "peer_id": "key-desk"});
    let machines = Machines::new(
        Script {
            held_entry: json!({
                "peer": desk,
                "projects": ["github.com/acme/app"],
                "prepare": ["github.com/acme/app"],
            }),
            written: Arc::clone(&written),
            ..Script::default()
        },
        Script::default(),
    );
    let bin = machines.here.root().join("bin");
    FakeNetbird::new(machines.here.root(), &bin).install(&NbStatus::new(
        "127.0.0.1",
        vec![
            NbPeer::new(TARGET, "key-mac", "127.0.0.2"),
            NbPeer::new("desk", "key-desk", "127.0.0.3"),
        ],
    ));
    let output = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(["move", "allow-to", TARGET, "--prepare"])
        .args(["--project", "github.com/acme/app"])
        .env("PATH", &bin)
        .stdin(Stdio::null())
        .output()
        .expect("run the CLI");
    let (text, code) = screen(&output);
    assert_eq!(
        text,
        "Sessions may move to mac-mini from: github.com/acme/app\n\
         \x20 once, on mac-mini, run: pohunek move allow-from nb-self\n\
         Sent ahead to mac-mini: github.com/acme/app\n\
         \x20 after each finished turn of their sessions: the conversation and the work its \
         repository does not hold there, uncommitted files included, so a move sends less\n\
         \x20 stop it: pohunek move allow-to mac-mini --no-prepare\n\
         No longer sent ahead to desk: github.com/acme/app\n"
    );
    assert_eq!(code, Some(0));
    let written = written.lock().expect("written");
    assert_eq!(written[0].1["prepare"], json!(["github.com/acme/app"]));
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
         \x20 once, on mac-mini, run: pohunek move allow-from nb-self\n"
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

const WORKING: &str = "the agent is working; wait for the end of its turn, then run this again";

/// A plan that finds the agent in its turn, then a clean one from `from` on.
fn busy_until(from: usize) -> Script {
    Script {
        plan: Some(Ok(planned(&[finding("session_not_idle", WORKING)], &[]))),
        later_plan: Some((from, planned(&[], &[]))),
        ..Script::default()
    }
}

#[test]
fn a_working_agent_is_waited_for_and_then_moved() {
    let machines = Machines::new(
        Script {
            after: custody("away", "away", None),
            events: steps(),
            activities: vec!["working", "working", "idle"],
            wakes: true,
            ..busy_until(2)
        },
        Script {
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let (text, code) = screen(&machines.run());
    assert_eq!(
        text,
        "Moving fix-login (claude) to mac-mini.\n\
             \x20 waiting for the end of the turn (Ctrl-C to stop waiting, at most 30 min)\n\
             \x20 stopping the agent\n\
             \x20 sending\n\
             \x20 handing over\n\
             Moved. The agent runs on mac-mini: pohunek attach mac-mini/fix-login\n"
            .to_string()
    );
    assert_eq!(code, Some(0));
}

#[test]
fn ctrl_c_while_waiting_stops_nothing() {
    let written = Arc::new(Mutex::new(Vec::new()));
    let machines = Machines::new(
        Script {
            activities: vec!["working"],
            held: true,
            written: Arc::clone(&written),
            ..busy_until(usize::MAX)
        },
        Script::default(),
    );
    let mut waiting = machines
        .command()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the CLI");
    let mut output = BufReader::new(waiting.stdout.take().expect("stdout"));
    let mut text = String::new();
    while !text.ends_with("at most 30 min)\n") {
        assert_ne!(output.read_line(&mut text).expect("a line"), 0, "{text}");
    }
    let pid = Pid::from_raw(i32::try_from(waiting.id()).expect("pid"));
    kill(pid, Signal::SIGINT).expect("interrupt the CLI");
    output.read_to_string(&mut text).expect("the rest");
    waiting
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut text)
        .expect("the result");
    assert_eq!(
        text,
        "Moving fix-login (claude) to mac-mini.\n\
         \x20 waiting for the end of the turn (Ctrl-C to stop waiting, at most 30 min)\n\
         Stopped waiting; nothing was stopped. fix-login stays here.\n"
    );
    assert_eq!(waiting.wait().expect("the CLI ends").code(), Some(130));
    assert!(
        written.lock().expect("written").is_empty(),
        "a move started"
    );
}

#[test]
fn a_wait_without_a_terminal_ends_at_its_limit() {
    let machines = Machines::new(
        Script {
            activities: vec!["working"],
            held: true,
            ..busy_until(usize::MAX)
        },
        Script::default(),
    );
    let output = machines
        .command()
        .args(["--wait-limit", "1ms"])
        .output()
        .expect("run the CLI");
    let (text, code) = screen(&output);
    assert_eq!(
        text,
        "Moving fix-login (claude) to mac-mini.\n\
         \x20 waiting for the end of the turn (Ctrl-C to stop waiting, at most 1 ms)\n\
         Not moved, nothing was stopped: the agent of fix-login did not finish in time.\n\
         \x20 run again when it has, or wait longer: pohunek session move mac-mini --wait-limit \
         2h\n"
    );
    assert_eq!(code, Some(1));
}

#[test]
fn work_started_while_waiting_is_not_covered_by_the_command() {
    let left = "shell command `npm run dev` is still running; wait for it, or end it with the \
                move (it is not started again)";
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[finding("session_not_idle", WORKING)], &[]))),
            later_plan: Some((
                1,
                planned(
                    &[
                        finding("session_not_idle", WORKING),
                        finding("background_work", left),
                    ],
                    &[],
                ),
            )),
            activities: vec!["working"],
            ..Script::default()
        },
        Script::default(),
    );
    let (text, code) = screen(&machines.run());
    assert_eq!(
        text,
        format!(
            "Moving fix-login (claude) to mac-mini.\n\
             Not moved, nothing changed: fix-login stays here.\n\
             \x20 - {WORKING}\n\
             \x20 - {left}\n\
             \x20 to end that work with the move: pohunek session move mac-mini --end-background\n"
        )
    );
    assert_eq!(code, Some(1));
}

#[test]
fn json_prints_one_result_and_asks_nothing() {
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[], &[]))),
            after: custody("away", "away", None),
            events: steps(),
            ..Script::default()
        },
        Script {
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let output = machines
        .command()
        .arg("--json")
        .output()
        .expect("run the CLI");
    let result: Value = serde_json::from_slice(&output.stdout).expect("one JSON document");
    assert_eq!(result["ok"]["outcome"], "moved");
    assert_eq!(result["ok"]["session_id"], SESSION);
    assert_eq!(result["ok"]["to"], TARGET);
    assert!(String::from_utf8_lossy(&output.stderr).contains("handing over"));
    assert_eq!(output.status.code(), Some(0));
}

/// Runs `machines`' command in a terminal, answers its one question and
/// returns what the terminal showed.
fn answered(machines: &Machines, answer: &str) -> (String, bool) {
    answered_to(machines, &machines.command(), answer)
}

fn answered_to(
    machines: &Machines,
    prepared: &std::process::Command,
    answer: &str,
) -> (String, bool) {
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
        .expect("the terminal's output");
    let mut input = pty.master.take_writer().expect("the terminal's input");
    let mut seen = Vec::new();
    let mut byte = [0_u8];
    while !seen.ends_with(b"[y/N] ") && !seen.ends_with(b"[Y/n] ") {
        assert_ne!(
            output.read(&mut byte).expect("output"),
            0,
            "no question: {}",
            String::from_utf8_lossy(&seen)
        );
        seen.push(byte[0]);
    }
    writeln!(input, "{answer}").expect("answer");
    // The terminal reports an error, not an end, once the CLI left.
    while let Ok(1) = output.read(&mut byte) {
        seen.push(byte[0]);
    }
    let succeeded = asked.wait().expect("the CLI ends").success();
    (String::from_utf8_lossy(&seen).replace('\r', ""), succeeded)
}

/// This machine, which does not let sessions go to `mac-mini` yet.
fn unpaired(written: &Arc<Mutex<Vec<(String, Value)>>>) -> Machines {
    let unlisted = "mac-mini is not a move target yet";
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[finding("target_not_allowed", unlisted)], &[]))),
            later_plan: Some((1, planned(&[], &[]))),
            after: custody("away", "away", None),
            events: steps(),
            written: Arc::clone(written),
            ..Script::default()
        },
        Script {
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    netbird(&machines);
    machines
}

/// The overlay of this machine, which lists the target.
fn netbird(machines: &Machines) {
    let bin = machines.here.root().join("bin");
    FakeNetbird::new(machines.here.root(), &bin).install(&NbStatus::new(
        "127.0.0.1",
        vec![NbPeer::new(TARGET, "key-mac", "127.0.0.2")],
    ));
}

#[test]
fn the_first_move_to_a_host_asks_once_and_goes_on() {
    let written = Arc::new(Mutex::new(Vec::new()));
    let (text, succeeded) = answered(&unpaired(&written), "y");
    assert_eq!(
        text,
        "Allow sessions of github.com/acme/app to move to mac-mini? [y/N] y\n\
             Moving fix-login (claude) to mac-mini.\n\
             \x20 stopping the agent\n\
             \x20 sending\n\
             \x20 handing over\n\
             Moved. The agent runs on mac-mini: pohunek attach mac-mini/fix-login\n"
            .to_string()
    );
    assert!(succeeded);
    let written = written.lock().expect("written");
    assert_eq!(written[0].0, "move.allow_target");
    assert_eq!(written[0].1["projects"], json!(["github.com/acme/app"]));
}

#[test]
fn a_no_to_the_pairing_writes_nothing() {
    let written = Arc::new(Mutex::new(Vec::new()));
    let (text, succeeded) = answered(&unpaired(&written), "n");
    assert_eq!(
        text,
        "Allow sessions of github.com/acme/app to move to mac-mini? [y/N] n\n\
         Nothing changed: fix-login stays here.\n"
    );
    assert!(!succeeded);
    assert!(written.lock().expect("written").is_empty());
}

#[test]
fn the_consent_of_the_target_is_waited_for_in_a_terminal() {
    let waiting = json!({
        "code": "source_not_allowed",
        "detail": "sessions from this host are not accepted yet",
        "on_target": true,
    });
    let left = "shell command `npm run dev` is still running";
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(
                &[waiting, finding("background_work", left)],
                &[],
            ))),
            later_plan: Some((2, planned(&[], &[]))),
            plan_ending_background: None,
            after: custody("away", "away", None),
            events: steps(),
            ..Script::default()
        },
        Script {
            before: custody("owner", "running", None),
            // The person there ran the command: this host is listed now.
            receive: vec![json!({
                "host_id": target_host_id(), "overlay": "netbird", "peer_id": "key-here",
            })],
            ..Script::default()
        },
    );
    let (text, succeeded) = answered(&machines, "y");
    assert_eq!(
        text,
        format!(
            "Work left running would be lost:\n\
             \x20 - {left}\n\
             End it and move? [y/N] y\n\
             Moving fix-login (claude) to mac-mini.\n\
             mac-mini does not accept sessions from this host yet.\n\
             \x20 on mac-mini, accept sessions of the host that runs this one: pohunek move \
             allow-from, with its name in `pohunek host list` there\n\
             \x20 waiting for that (Ctrl-C to stop waiting)\n\
             \x20 stopping the agent\n\
             \x20 sending\n\
             \x20 handing over\n\
             Moved. The agent runs on mac-mini: pohunek attach mac-mini/fix-login\n"
        )
    );
    assert!(succeeded);
}

fn refusal_of(code: &str) -> ProtocolError {
    ProtocolError::new(ErrorClass::Runtime, code, "the daemon's own words", None)
}

/// What `pohunek attach` shows of a session of this machine.
fn attach(machines: &Machines) -> (String, Option<i32>) {
    let output = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(["attach", SESSION])
        .env("PATH", machines.here.root().join("bin"))
        .stdin(Stdio::null())
        .output()
        .expect("run the CLI");
    screen(&output)
}

#[test]
fn an_attach_to_a_moved_session_goes_on_to_its_host() {
    let reached = Arc::new(Mutex::new(Vec::new()));
    let machines = Machines::new(
        Script {
            attach: Some(refusal_of("session_moved")),
            before: custody("away", "away", None),
            after: custody("away", "away", None),
            ..Script::default()
        },
        Script {
            attach: Some(refusal_of("target_reached")),
            before: custody("owner", "running", None),
            written: Arc::clone(&reached),
            ..Script::default()
        },
    );
    let (text, _code) = attach(&machines);
    assert!(
        text.starts_with("[pohunek] the session moved to mac-mini; attaching there\n"),
        "{text}"
    );
    assert!(text.contains("target_reached"), "{text}");
    assert_eq!(reached.lock().expect("reached")[0].0, "session.attach");
}

#[test]
fn a_terminal_waits_out_a_running_move_and_follows_it() {
    let machines = Machines::new(
        Script {
            attach: Some(refusal_of("session_moving")),
            before: custody("fenced", "stopping", None),
            after: custody("away", "away", None),
            events: vec![custody("away", "away", None)],
            ..Script::default()
        },
        Script {
            attach: Some(refusal_of("target_reached")),
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let (text, _code) = attach(&machines);
    assert!(
        text.starts_with(
            "[pohunek] the session is moving to mac-mini; attaching there when it arrives\n"
        ),
        "{text}"
    );
    assert!(text.contains("target_reached"), "{text}");
}

#[test]
fn a_host_that_cannot_take_the_terminal_gets_one_line_with_the_command() {
    let machines = Machines::new(
        Script {
            attach: Some(refusal_of("session_moved")),
            before: custody("away", "away", None),
            after: custody("away", "away", None),
            ..Script::default()
        },
        Script {
            before: custody("owner", "start_failed", None),
            ..Script::default()
        },
    );
    let (text, code) = attach(&machines);
    assert_eq!(
        text,
        "[pohunek] the session moved to mac-mini, which cannot be attached from here now\n\
             \x20 run when it can: pohunek attach mac-mini/fix-login\n"
            .to_string()
    );
    assert_eq!(code, Some(0));
}

#[test]
fn an_attached_terminal_follows_the_session_that_moves_away() {
    let machines = Machines::new(
        Script {
            streams: true,
            after: custody("away", "away", None),
            ..Script::default()
        },
        Script {
            attach: Some(refusal_of("target_reached")),
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let prepared = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"));
    let mut command = CommandBuilder::new(prepared.get_program());
    command.args(["attach", SESSION]);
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
    let mut attached = pty.slave.spawn_command(command).expect("run the CLI");
    drop(pty.slave);
    let mut output = pty
        .master
        .try_clone_reader()
        .expect("the terminal's output");
    let mut seen = Vec::new();
    let mut bytes = [0_u8; 1024];
    while let Ok(read @ 1..) = output.read(&mut bytes) {
        seen.extend_from_slice(&bytes[..read]);
    }
    let _status = attached.wait().expect("the CLI ends");
    let text = String::from_utf8_lossy(&seen).replace('\r', "");
    let lines: Vec<&str> = text
        .lines()
        .filter_map(|line| line.find("[pohunek]").map(|at| &line[at..]))
        .collect();
    assert_eq!(
        lines,
        ["[pohunek] the session moved to mac-mini; attaching there"],
        "{text:?}"
    );
    assert!(text.contains("target_reached"), "{text:?}");
}

#[test]
fn an_attach_follows_a_session_that_moved_twice() {
    let mut onward = custody("away", "away", None);
    onward["epoch"] = json!(2);
    onward["peer"]["label"] = json!("desktop");
    let mut there = custody("owner", "running", None);
    there["epoch"] = json!(2);
    let machines = Machines::of_three(
        Script {
            attach: Some(refusal_of("session_moved")),
            before: custody("away", "away", None),
            after: custody("away", "away", None),
            ..Script::default()
        },
        Script {
            attach: Some(refusal_of("session_moved")),
            before: onward.clone(),
            after: onward,
            ..Script::default()
        },
        Script {
            attach: Some(refusal_of("third_reached")),
            before: there.clone(),
            after: there,
            ..Script::default()
        },
    );
    let (text, _code) = attach(&machines);
    assert!(
        text.starts_with(
            "[pohunek] the session moved to mac-mini; attaching there\n\
             [pohunek] the session moved to desktop; attaching there\n"
        ),
        "{text}"
    );
    assert!(text.contains("third_reached"), "{text}");
}

/// A plan with the fields of `extra` over it.
fn planned_with(blockers: &[Value], extra: &Value) -> Value {
    let mut plan = planned(blockers, &[]);
    for (key, value) in extra.as_object().expect("fields") {
        plan[key] = value.clone();
    }
    plan
}

/// `pohunek session move mac-mini` as the agent of the session runs it.
fn inside(machines: &Machines) -> (String, Option<i32>) {
    let output = machines
        .command()
        .env("POHUNEK_SESSION_ID", SESSION)
        .env("POHUNEK_DAEMON_ID", "daemon-here")
        .output()
        .expect("run the CLI");
    screen(&output)
}

fn asking(plan: Value, awaits: &'static str) -> Machines {
    Machines::new(
        Script {
            plan: Some(Ok(plan)),
            awaits: Some(awaits),
            ..Script::default()
        },
        Script::default(),
    )
}

#[test]
fn an_agent_that_needs_approval_is_told_and_returns_at_once() {
    let machines = asking(planned_with(&[], &json!({"own_session": true})), "approval");
    let (text, code) = inside(&machines);
    assert_eq!(
        text,
        "Asked: fix-login moves to mac-mini once the owner approves.\n\
             \x20 the owner runs: pohunek session move mac-mini fix-login\n\
             \x20 Nothing is stopped; go on working.\n"
            .to_string()
    );
    assert_eq!(code, Some(0));
}

#[test]
fn an_allowed_agent_is_told_that_the_move_follows_its_turn() {
    let machines = asking(planned_with(&[], &json!({"own_session": true})), "turn_end");
    let (text, code) = inside(&machines);
    assert_eq!(
        text,
        "fix-login moves to mac-mini when this turn ends.\n\
         \x20 Nothing more to do: finish the answer.\n\
         \x20 to stay: pohunek session move mac-mini fix-login --cancel\n"
    );
    assert_eq!(code, Some(0));
}

#[test]
fn an_agent_gets_its_refusal_at_once_and_is_asked_nothing() {
    let left = "shell command `npm run dev` is still running; wait for it, or end it with the \
                move (it is not started again)";
    let machines = asking(
        planned_with(
            &[finding("background_work", left)],
            &json!({"own_session": true}),
        ),
        "turn_end",
    );
    let (text, code) = inside(&machines);
    assert_eq!(
        text,
        format!(
            "Not moved, nothing changed: fix-login stays here.\n\
             \x20 - {left}\n\
             \x20 to end that work with the move: pohunek session move mac-mini --end-background\n"
        )
    );
    assert_eq!(code, Some(1));
}

#[test]
fn the_owners_command_approves_a_request_and_follows_it() {
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned_with(&[], &json!({"awaits": "approval"})))),
            awaits: Some("turn_end"),
            before: custody("owner", "requested", None),
            after: custody("away", "away", None),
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
        "Approved: fix-login moves to mac-mini when its turn ends (Ctrl-C leaves it to the \
             daemon).\n\
             Moved. The agent runs on mac-mini: pohunek attach mac-mini/fix-login\n"
            .to_string()
    );
    assert_eq!(code, Some(0));
}

#[test]
fn a_waiting_move_is_withdrawn() {
    let machines = Machines::new(Script::default(), Script::default());
    let output = machines
        .command()
        .arg("--cancel")
        .output()
        .expect("run the CLI");
    let (text, code) = screen(&output);
    assert_eq!(text, "Withdrawn: fix-login stays here.\n");
    assert_eq!(code, Some(0));
}

/// The command with `--all` in place of a session.
fn all(machines: &Machines) -> std::process::Command {
    let mut command = machines.command();
    command.arg("--all");
    command
}

/// The parameters of every write a scripted daemon received.
type Written = Arc<Mutex<Vec<(String, Value)>>>;

fn herd(herd: Herd) -> (Machines, Written) {
    let written = Written::default();
    let source = Script {
        herd: Some(herd),
        written: Arc::clone(&written),
        ..Script::default()
    };
    // Every session that arrives there runs.
    let target = Script {
        before: custody("owner", "running", None),
        after: custody("owner", "running", None),
        ..Script::default()
    };
    (Machines::new(source, target), written)
}

/// The sessions whose move was started, in order.
fn started(written: &Mutex<Vec<(String, Value)>>) -> Vec<String> {
    written
        .lock()
        .expect("written")
        .iter()
        .filter(|(method, _)| method == "session.move")
        .map(|(_, params)| params["session_id"].as_str().expect("id").to_owned())
        .collect()
}

fn moved_lines(name: &str, id: &str) -> String {
    format!(
        "Moving {name} (claude) to mac-mini.\n\
         Moved. The agent runs on mac-mini: pohunek attach mac-mini/{id}\n"
    )
}

#[test]
fn all_moves_what_can_move_and_names_what_cannot() {
    let mut blocked = Member::new("s-2", "docs");
    blocked.blockers = vec![finding("folder_trust_missing", "nobody can answer")];
    let mut stopped = Member::new("s-3", "old");
    stopped.state = "stopped";
    let mut away = Member::new("s-4", "gone");
    away.extra = json!({"custody": custody("away", "away", None)});
    let mut observed = Member::new("s-5", "other");
    observed.extra = json!({"external": true});
    let (machines, written) = herd(Herd::of(vec![
        Member::new("s-1", "fix-login"),
        blocked,
        stopped,
        away,
        observed,
    ]));
    let output = all(&machines).output().expect("run the CLI");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "Not moved, nothing changed: docs stays here.\n  - nobody can answer\n  in a terminal, \
         run: pohunek session move mac-mini s-2\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "{}1 of 2 sessions moved, 1 not (see above).\n\
             Stopped sessions left here: 1.\n\x20 see them: pohunek session list\n",
            moved_lines("fix-login", "s-1")
        )
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(started(&written), ["s-1"]);
    let params = written.lock().expect("written")[0].1.clone();
    assert_eq!(params["unattended"], json!(true));
}

#[test]
fn a_working_agent_does_not_hold_the_idle_ones_back() {
    let mut busy = Member::new("s-1", "long-turn");
    busy.busy = 3;
    let (machines, written) = herd(Herd::of(vec![busy, Member::new("s-2", "quick")]));
    let (text, code) = screen(&all(&machines).output().expect("run the CLI"));
    assert_eq!(
        text,
        format!(
            "  waiting for the end of the turn of long-turn (Ctrl-C to stop waiting)\n\
             {}{}2 of 2 sessions moved.\n",
            moved_lines("quick", "s-2"),
            moved_lines("long-turn", "s-1")
        )
    );
    assert_eq!(code, Some(0));
    assert_eq!(started(&written), ["s-2", "s-1"]);
}

#[test]
fn ctrl_c_during_all_starts_nothing_more() {
    let mut busy = Member::new("s-2", "long-turn");
    busy.busy = usize::MAX;
    let (machines, written) = herd(Herd::of(vec![Member::new("s-1", "quick"), busy]));
    let mut child = all(&machines)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the CLI");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
    let mut seen = String::new();
    while !seen.contains("waiting for the end of the turn") {
        let read = reader.read_line(&mut seen).expect("read the CLI");
        assert_ne!(read, 0, "the CLI ended early: {seen}");
    }
    kill(
        Pid::from_raw(i32::try_from(child.id()).expect("pid")),
        Signal::SIGINT,
    )
    .expect("interrupt the CLI");
    let status = child.wait().expect("the CLI ends");
    let mut errors = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut errors)
        .expect("read the CLI");
    assert_eq!(errors, "long-turn stays here: its move was not started.\n");
    assert_eq!(status.code(), Some(130));
    assert_eq!(started(&written), ["s-1"]);
}

#[test]
fn what_concerns_the_target_is_said_once() {
    let members = ["s-1", "s-2"].map(|id| {
        let mut member = Member::new(id, id);
        member.refusal = Some((0, "move_peer_unreachable"));
        member
    });
    let (machines, written) = herd(Herd::of(members.into()));
    let (text, code) = screen(&all(&machines).output().expect("run the CLI"));
    assert_eq!(
        text.matches("mac-mini does not answer").count(),
        1,
        "{text}"
    );
    assert_eq!(code, Some(1));
    assert!(started(&written).is_empty());
}

#[test]
fn an_agent_cannot_move_every_session() {
    let (machines, written) = herd(Herd::of(vec![Member::new("s-1", "fix-login")]));
    let output = all(&machines)
        .env("POHUNEK_SESSION_ID", "s-1")
        .output()
        .expect("run the CLI");
    let (text, code) = screen(&output);
    assert!(
        text.starts_with("Not moved: `--all` is the owner's command."),
        "{text}"
    );
    assert_eq!(code, Some(1));
    assert!(started(&written).is_empty());
}

#[test]
fn all_prints_one_json_document() {
    let mut blocked = Member::new("s-2", "docs");
    blocked.blockers = vec![finding("background_work", "a shell is still running")];
    let (machines, _written) = herd(Herd::of(vec![Member::new("s-1", "fix-login"), blocked]));
    let output = all(&machines).arg("--json").output().expect("run the CLI");
    let document: Value = serde_json::from_slice(&output.stdout).expect("one document");
    let document = &document["ok"];
    assert_eq!(document["to"], "mac-mini");
    assert_eq!(document["stopped_left"], 0);
    let sessions = document["sessions"].as_array().expect("sessions");
    let outcomes: Vec<(&str, &str)> = sessions
        .iter()
        .map(|session| {
            (
                session["session_id"].as_str().expect("id"),
                session["outcome"].as_str().expect("outcome"),
            )
        })
        .collect();
    assert_eq!(outcomes, [("s-2", "refused"), ("s-1", "moved")]);
    let message = sessions[0]["message"].as_str().expect("message");
    assert!(
        message.ends_with("pohunek session move mac-mini s-2 --end-background"),
        "{message}"
    );
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn all_asks_once_for_every_repository_before_anything_stops() {
    let mut other = Member::new("s-2", "site");
    other.repository = "github.com/acme/site";
    let mut here = Herd::of(vec![Member::new("s-1", "fix-login"), other]);
    here.consented = Some(Mutex::new(Vec::new()));
    let (machines, written) = herd(here);
    netbird(&machines);
    let (text, success) = answered_to(&machines, &all(&machines), "y");
    assert_eq!(
        text.matches("[y/N]").count(),
        1,
        "one question for both repositories: {text}"
    );
    assert!(
        text.contains("Allow sessions of github.com/acme/app, github.com/acme/site to move to"),
        "{text}"
    );
    assert!(success, "{text}");
    assert_eq!(started(&written), ["s-1", "s-2"]);
}

#[test]
fn a_session_that_cannot_be_started_does_not_stop_the_others() {
    let mut gone = Member::new("s-1", "vanishes");
    gone.refusal = Some((1, "session_not_found"));
    let (machines, written) = herd(Herd::of(vec![gone, Member::new("s-2", "quick")]));
    let output = all(&machines).output().expect("run the CLI");
    let errors = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(errors.starts_with("Not moved: s-1: "), "{errors}");
    assert_eq!(errors.lines().count(), 1, "{errors}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "{}1 of 2 sessions moved, 1 not (see above).\n",
            moved_lines("quick", "s-2")
        )
    );
    assert_eq!(started(&written), ["s-2"]);
}

#[test]
fn a_target_lost_between_two_moves_is_said_once() {
    let mut second = Member::new("s-2", "second");
    second.refusal = Some((1, "move_peer_unreachable"));
    let mut third = Member::new("s-3", "third");
    third.refusal = Some((1, "move_peer_unreachable"));
    let (machines, written) = herd(Herd::of(vec![Member::new("s-1", "first"), second, third]));
    let (text, code) = screen(&all(&machines).output().expect("run the CLI"));
    assert_eq!(
        text.matches("mac-mini does not answer").count(),
        1,
        "{text}"
    );
    for name in ["second", "third"] {
        assert!(
            text.contains(&format!("Not moved: {name} stays here.\n")),
            "{text}"
        );
    }
    assert!(text.contains("1 of 3 sessions moved, 2 not"), "{text}");
    assert_eq!(code, Some(1));
    assert_eq!(started(&written), ["s-1"]);
}

#[test]
fn a_started_move_is_not_reported_as_one_that_did_not_happen() {
    let mut first = Member::new("s-1", "first");
    first.takes_the_daemon_down = true;
    let (machines, written) = herd(Herd::of(vec![first, Member::new("s-2", "second")]));
    let output = all(&machines).arg("--json").output().expect("run the CLI");
    let document: Value = serde_json::from_slice(&output.stdout).expect("one document");
    let sessions = document["ok"]["sessions"].as_array().expect("sessions");
    let message = |index: usize| sessions[index]["message"].as_str().expect("message");
    assert_eq!(sessions.len(), 2, "{document}");
    assert_eq!(sessions[0]["outcome"], "lost");
    assert!(
        message(0).contains("the started move goes on there"),
        "{}",
        message(0)
    );
    assert!(
        message(1).starts_with("Not moved: second stays here; this daemon cannot be asked"),
        "{}",
        message(1)
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(started(&written), ["s-1"]);
}

/// A session of `mac-mini` that this machine could start.
fn held(id: &str, name: &str) -> Value {
    json!({
        "session_id": id, "name": name, "captured_at": "2026-12-23T13:24:00Z",
        "age_seconds": 2280,
        "peer": {"host_id": "host_target", "overlay": "netbird",
                 "peer_id": "peer-b", "label": TARGET},
    })
}

/// This machine holding `fix-login`, and `mac-mini` answering as `there` does.
fn holding(here: Script, there: Script) -> Machines {
    let machines = Machines::new(
        Script {
            prepared: vec![held(SESSION, "fix-login")],
            taken: Some(Ok(json!({
                "peer": held(SESSION, "fix-login")["peer"],
                "captured_at": "2026-12-23T13:24:00Z",
                "age_seconds": 2280,
            }))),
            ..here
        },
        there,
    );
    netbird(&machines);
    machines
}

fn take_over(machines: &Machines, arguments: &[&str]) -> std::process::Command {
    let mut command = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"));
    command
        .args(["session", "take-over"])
        .args(arguments)
        .env("PATH", machines.here.root().join("bin"))
        .current_dir(machines.here.root())
        .stdin(Stdio::null());
    command
}

/// A session as `session list` reports it after another host took a part in it.
fn moved(state: &str, reason: Option<&str>, newer: bool, running: &str) -> Value {
    let mut info = session(&custody(state, "away", reason));
    info["custody"]["newer_work_on_peer"] = json!(newer);
    info["custody"]["situation"] = json!(match (state, reason) {
        _ if newer => "newer_work_on_peer",
        ("superseded", Some("newer_work_here")) => "newer_work_here",
        ("conflict", _) => "two_hosts",
        _ => "moved_away",
    });
    info["state"] = json!(running);
    info
}

/// The lines below the table of `session list` for `listed`.
fn notes(listed: Vec<Value>, arguments: &[&str]) -> String {
    let there = Script {
        listed: listed.clone(),
        ..Script::default()
    };
    let machines = Machines::new(
        Script {
            listed,
            ..Script::default()
        },
        there,
    );
    let output = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(["session", "list"])
        .args(arguments)
        .env("PATH", machines.here.root().join("bin"))
        .stdin(Stdio::null())
        .output()
        .expect("run the CLI");
    let (text, code) = screen(&output);
    assert_eq!(code, Some(0), "{text}");
    text.lines()
        .skip_while(|line| line.starts_with("ID ") || line.starts_with("s-01"))
        .fold(String::new(), |all, line| all + line + "\n")
}

const QUESTION: &str = "Start fix-login here as it was 38 minutes ago on mac-mini? Anything done \
                        there later is not included, but it is kept there.";

#[test]
fn a_take_over_asks_one_short_question_and_says_how_to_open_the_session() {
    let machines = holding(Script::default(), Script::default());

    let (text, succeeded) = answered_to(&machines, &take_over(&machines, &[]), "y");

    assert!(succeeded, "{text}");
    assert_eq!(
        text,
        format!(
            "Checking that mac-mini does not answer; this can take a minute.\n\
             {QUESTION} [y/N] y\n\
             Starting fix-login here, after one more check of mac-mini.\n\
             fix-login runs here now.\n  open it: pohunek attach fix-login\n\
             \x20 When mac-mini answers again, the copy there is stopped and kept.\n"
        )
    );
}

#[test]
fn a_take_over_without_a_terminal_prints_the_command_that_agrees() {
    let machines = holding(Script::default(), Script::default());

    let (text, code) = screen(&take_over(&machines, &[]).output().expect("run the CLI"));

    assert_eq!(code, Some(1));
    assert_eq!(
        text,
        format!("{QUESTION}\n  to agree: pohunek session take-over fix-login --yes\n")
    );
}

/// `mac-mini` answering, so the plan of a take-over is refused.
fn answering_again() -> (Script, Script) {
    let refusal = ProtocolError::new(
        ErrorClass::Runtime,
        "session_take_over_refused",
        "the session cannot be taken over (reason=source_answers)",
        None,
    );
    let here = Script {
        refused_plan: Some(refusal),
        before: custody("owner", "running", None),
        ..Script::default()
    };
    let there = Script {
        plan: Some(Ok(planned(&[], &[]))),
        after: custody("away", "away", None),
        events: steps(),
        ..Script::default()
    };
    (here, there)
}

#[test]
fn a_source_that_answers_is_offered_a_move_that_brings_everything() {
    let (here, there) = answering_again();
    let machines = holding(here, there);

    let (text, succeeded) = answered_to(&machines, &take_over(&machines, &[]), "");

    assert!(succeeded, "{text}");
    assert!(
        text.starts_with(
            "Checking that mac-mini does not answer; this can take a minute.\n\
             mac-mini is on again. Move fix-login here with everything it holds? [Y/n] "
        ),
        "{text}"
    );
    assert!(
        text.ends_with(
            &"Moved. It runs here now.\n  open it: pohunek attach fix-login\n".to_string()
        ),
        "{text}"
    );
}

#[test]
fn a_source_that_answers_gets_a_command_that_works_as_printed() {
    let (here, there) = answering_again();
    let machines = holding(here, there);
    let command = "pohunek --host mac-mini session move nb-self fix-login";

    let (declined, succeeded) = answered_to(&machines, &take_over(&machines, &[]), "n");
    let (unattended, code) = screen(&take_over(&machines, &[]).output().expect("run the CLI"));

    assert!(!succeeded);
    assert!(
        declined.ends_with(&format!("to move it: {command}\n")),
        "{declined}"
    );
    assert_eq!(code, Some(1));
    assert_eq!(
        unattended,
        format!(
            "Not started here: mac-mini is on, so fix-login can be moved with everything it \
             holds.\n  run: {command}\n"
        )
    );
}

#[test]
fn a_list_gives_a_moved_session_one_line_and_an_open_choice_its_commands() {
    assert_eq!(
        notes(vec![moved("away", None, false, "stopped")], &[]),
        "fix-login runs on mac-mini: pohunek attach mac-mini/fix-login\n"
    );
    assert_eq!(
        notes(vec![moved("conflict", None, false, "running")], &[]),
        "fix-login runs on two hosts, here and on mac-mini.\n\
         \x20 keep this one: pohunek session take-back fix-login   (the copy on mac-mini is \
         stopped and kept)\n\
         \x20 keep the one on mac-mini: on mac-mini, run: pohunek session take-back fix-login   \
         (the copy here is stopped and kept)\n"
    );
    let old = notes(
        vec![moved(
            "superseded",
            Some("newer_work_here"),
            false,
            "stopped",
        )],
        &[],
    );
    assert!(
        old.contains("The newer work is here, stopped and kept."),
        "{old}"
    );
    // A deletion names the id: a name can move on to another session.
    assert!(
        old.contains(&format!("drop this one: pohunek session rm {SESSION} ")),
        "{old}"
    );
    let new = notes(vec![moved("owner", None, true, "running")], &[]);
    assert!(new.contains("The newer work is on mac-mini"), "{new}");
    assert!(
        new.contains(&format!("pohunek --host mac-mini session rm {SESSION}")),
        "{new}"
    );
}

#[test]
fn a_list_of_many_moved_sessions_explains_three_and_counts_the_rest() {
    let many: Vec<Value> = ["one", "two", "three", "four", "five"]
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let mut info = moved("away", None, false, "stopped");
            info["id"] = json!(format!("s-01K0MOVE000000000000000{index}ZZ"));
            info["name"] = json!(name);
            info
        })
        .collect();

    let shown = notes(many.clone(), &[]);
    let every = notes(many, &["--moved"]);

    assert_eq!(shown.lines().count(), 4, "{shown}");
    assert!(
        shown.ends_with("and 2 more moved sessions: pohunek session list --moved\n"),
        "{shown}"
    );
    assert_eq!(every.lines().count(), 5, "{every}");
}

#[test]
fn a_contested_take_over_gives_agents_commands_that_run_as_they_are() {
    let conflict = ProtocolError::new(
        ErrorClass::Runtime,
        "session_take_over_conflict",
        "the session is stored here",
        None,
    );
    let machines = Machines::new(
        Script {
            prepared: vec![held(SESSION, "fix-login")],
            taken: Some(Err(conflict)),
            listed: vec![moved("conflict", None, false, "running")],
            ..Script::default()
        },
        Script {
            listed: vec![moved("away", None, false, "stopped")],
            ..Script::default()
        },
    );
    netbird(&machines);

    let output = take_over(&machines, &["--yes", "--json", "fix-login"])
        .output()
        .expect("run the CLI");

    let (text, code) = screen(&output);
    assert_eq!(code, Some(1), "{text}");
    let printed: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    assert_eq!(printed["ok"]["outcome"], "conflict", "{text}");
    assert_eq!(
        printed["ok"]["commands"],
        json!([
            {
                "command": "pohunek session take-back fix-login",
                "effect": "keep_this_copy",
                "description": "keep this one; the copy on mac-mini is stopped and kept",
            },
            {
                "command": "pohunek session take-back fix-login",
                "host": "mac-mini",
                "effect": "keep_other_copy",
                "description": "keep the one on mac-mini; the copy here is stopped and kept",
            },
        ]),
        "{text}"
    );
}

/// A machine whose `fix-login` moved away and holds newer work, and what the
/// daemon was asked to remove.
fn newer_work_here() -> (Machines, Written) {
    let written = Written::default();
    let machines = Machines::new(
        Script {
            listed: vec![moved(
                "superseded",
                Some("newer_work_here"),
                false,
                "stopped",
            )],
            written: Arc::clone(&written),
            ..Script::default()
        },
        Script::default(),
    );
    (machines, written)
}

fn removal(machines: &Machines, arguments: &[&str]) -> std::process::Command {
    let mut command = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"));
    command
        .args(["session", "rm"])
        .args(arguments)
        .env("PATH", machines.here.root().join("bin"))
        .current_dir(machines.here.root())
        .stdin(Stdio::null());
    command
}

const LOST: &str = "fix-login holds newer work than mac-mini has, and only this copy has it: \
                    mac-mini was started from its state of 38 minutes ago.";

#[test]
fn removing_newer_work_asks_once_and_a_bare_enter_keeps_it() {
    let (machines, written) = newer_work_here();

    let (kept, succeeded) = answered_to(&machines, &removal(&machines, &["fix-login"]), "");

    assert!(!succeeded, "{kept}");
    assert_eq!(
        kept,
        format!("{LOST} Remove it and lose that work? [y/N] \nNothing changed.\n")
    );
    assert!(started(&written).is_empty());
    assert!(written.lock().expect("written").is_empty());

    let (removed, succeeded) = answered_to(&machines, &removal(&machines, &["fix-login"]), "y");

    assert!(succeeded, "{removed}");
    assert_eq!(written.lock().expect("written").len(), 1, "{removed}");
}

#[test]
fn removing_newer_work_without_a_terminal_needs_the_flag() {
    let (machines, written) = newer_work_here();
    // The command that deletes names the session by its id.
    let command = format!("pohunek session rm {SESSION} --yes");

    let (refused, code) = screen(
        &removal(&machines, &["fix-login"])
            .output()
            .expect("run the CLI"),
    );
    let output = removal(&machines, &["fix-login", "--json"])
        .output()
        .expect("run the CLI");

    assert_eq!(code, Some(1));
    assert_eq!(
        refused,
        format!("Not removed. {LOST}\n  to remove it anyway: {command}\n")
    );
    let printed: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    assert_eq!(printed["ok"]["outcome"], "confirm_needed");
    assert_eq!(printed["ok"]["commands"][0]["command"], command);
    assert_eq!(printed["ok"]["commands"][0]["effect"], "delete_newer_work");
    assert!(written.lock().expect("written").is_empty());

    let (removed, code) = screen(
        &removal(&machines, &["fix-login", "--yes"])
            .output()
            .expect("run the CLI"),
    );

    assert_eq!(code, Some(0), "{removed}");
    assert_eq!(written.lock().expect("written").len(), 1);
}

#[test]
fn removing_newer_work_on_another_host_asks_the_same() {
    let written = Written::default();
    let machines = Machines::new(
        Script::default(),
        Script {
            listed: vec![moved(
                "superseded",
                Some("newer_work_here"),
                false,
                "stopped",
            )],
            written: Arc::clone(&written),
            ..Script::default()
        },
    );

    let (refused, code) = screen(
        &removal(&machines, &["mac-mini/fix-login"])
            .output()
            .expect("run the CLI"),
    );

    assert_eq!(code, Some(1), "{refused}");
    assert!(
        refused.contains(&format!(
            "pohunek --host mac-mini session rm {SESSION} --yes"
        )),
        "{refused}"
    );
    assert!(written.lock().expect("written").is_empty());
}

#[test]
fn a_name_two_sessions_have_is_refused_with_both_and_none_is_removed() {
    let written = Written::default();
    let mut other = session(&Value::Null);
    other["id"] = json!("s-01K0MOVE0000000000000000BB");
    let machines = Machines::new(
        Script {
            listed: vec![session(&Value::Null), other],
            written: Arc::clone(&written),
            ..Script::default()
        },
        Script::default(),
    );

    let (refused, code) = screen(
        &removal(&machines, &["fix-login"])
            .output()
            .expect("run the CLI"),
    );

    assert_eq!(code, Some(1), "{refused}");
    assert!(
        refused.contains(SESSION) && refused.contains("s-01K0MOVE0000000000000000BB"),
        "{refused}"
    );
    assert!(written.lock().expect("written").is_empty());
}

#[test]
fn a_list_names_a_moved_session_without_asking_its_host() {
    let machines = Machines::new(
        Script {
            listed: vec![moved("away", None, false, "stopped")],
            ..Script::default()
        },
        Script::default(),
    );
    let asked = machines.here.root().join("asked");
    write_executable(
        machines.here.root().join("bin").join("ssh"),
        format!("#!/bin/sh\n: > '{}'\nexit 1\n", asked.display()),
    )
    .expect("an ssh that records that it was run");

    for arguments in [
        &["session", "list"][..],
        &["session", "inspect", SESSION][..],
    ] {
        let output = machines
            .here
            .command(pohunek_test_support::bin_exe("pohunek"))
            .args(arguments)
            .env("PATH", machines.here.root().join("bin"))
            .stdin(Stdio::null())
            .output()
            .expect("run the CLI");
        let (text, code) = screen(&output);
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("pohunek attach mac-mini/fix-login"), "{text}");
    }

    assert!(!asked.exists(), "the other host was asked");
}

/// A machine whose `fix-login` moved away, listed `copies` times under that
/// name, and what its daemon was asked to change.
fn moved_away(copies: usize, attach: Option<ProtocolError>) -> (Machines, Written) {
    let written = Written::default();
    let mut listed = vec![moved("away", None, false, "stopped")];
    if copies > 1 {
        let mut other = listed[0].clone();
        other["id"] = json!("s-01K0MOVE0000000000000000BB");
        listed.push(other);
    }
    let machines = Machines::new(
        Script {
            listed,
            attach,
            written: Arc::clone(&written),
            ..Script::default()
        },
        Script::default(),
    );
    (machines, written)
}

fn ran(machines: &Machines, arguments: &[&str]) -> (String, Option<i32>) {
    let output = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(arguments)
        .env("PATH", machines.here.root().join("bin"))
        .stdin(Stdio::null())
        .output()
        .expect("run the CLI");
    screen(&output)
}

fn unknown_session() -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        "session_not_found",
        "no such session",
        None,
    )
}

#[test]
fn a_take_back_names_the_session_in_its_hint_and_its_end() {
    let (machines, written) = moved_away(1, None);

    let (refused, code) = ran(&machines, &["session", "take-back", "fix-login"]);

    assert_eq!(code, Some(1), "{refused}");
    assert!(
        refused.ends_with("run: pohunek session take-back fix-login --yes\n"),
        "{refused}"
    );
    assert!(written.lock().expect("written").is_empty());

    let (taken, code) = ran(&machines, &["session", "take-back", "fix-login", "--yes"]);

    assert_eq!(code, Some(0), "{taken}");
    assert!(
        taken.contains("pohunek session resume fix-login"),
        "{taken}"
    );
}

#[test]
fn an_attach_by_name_reaches_the_session_of_that_name() {
    let (machines, written) = moved_away(1, Some(unknown_session()));

    let (text, _code) = ran(&machines, &["attach", "fix-login"]);

    let asked: Vec<Value> = written
        .lock()
        .expect("written")
        .iter()
        .map(|(_, params)| params["session_id"].clone())
        .collect();
    assert_eq!(asked, [json!("fix-login"), json!(SESSION)], "{text}");
}

#[test]
fn a_name_two_sessions_have_is_refused_by_attach_and_take_back() {
    for arguments in [
        &["attach", "fix-login"][..],
        &["session", "take-back", "fix-login", "--yes"][..],
    ] {
        let (machines, written) = moved_away(2, Some(unknown_session()));

        let (refused, code) = ran(&machines, arguments);

        assert_eq!(code, Some(1), "{refused}");
        assert!(
            refused.contains(SESSION) && refused.contains("s-01K0MOVE0000000000000000BB"),
            "{refused}"
        );
        let asked = written.lock().expect("written");
        assert!(
            asked
                .iter()
                .all(|(_, params)| params["session_id"] == "fix-login"),
            "{asked:?}"
        );
    }
}

#[test]
fn json_of_a_move_gives_every_next_step_as_a_command_with_its_effect() {
    let machines = Machines::new(
        Script {
            plan: Some(Err(ProtocolError::move_peer_not_allowed("not_listed"))),
            ..Script::default()
        },
        Script::default(),
    );
    netbird(&machines);
    let mut command = machines.command();
    command.args(["--json", SESSION]);

    let output = command.output().expect("run the CLI");

    let printed: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    let steps: Vec<(String, String)> = printed["ok"]["commands"]
        .as_array()
        .expect("commands")
        .iter()
        .map(|step| {
            (
                step["effect"].as_str().expect("effect").to_owned(),
                step["command"].as_str().expect("command").to_owned(),
            )
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("allow_target", "pohunek move allow-to mac-mini".to_owned()),
            ("allow_source", "pohunek move allow-from nb-self".to_owned()),
            ("move", format!("pohunek session move mac-mini {SESSION}")),
        ]
        .map(|(effect, command)| (effect.to_owned(), command)),
        "{printed}"
    );
}

/// Runs `command` to its end, and fails when it does not come.
fn ends(command: &mut std::process::Command) -> (String, Option<i32>) {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the CLI");
    let pid = Pid::from_raw(i32::try_from(child.id()).expect("a pid"));
    let (ended, end) = channel();
    std::thread::spawn(move || ended.send(child.wait_with_output().expect("the CLI's output")));
    let Ok(output) = end.recv_timeout(HANG) else {
        kill(pid, Signal::SIGKILL).expect("stop the hanging CLI");
        panic!("the command did not end");
    };
    screen(&output)
}

/// A moved session whose other host its records name `peer`.
fn moved_to(state: &str, reason: Option<&str>, newer: bool, peer: &str) -> Value {
    let mut info = moved(state, reason, newer, "stopped");
    info["custody"]["peer"]["label"] = json!(peer);
    info
}

#[test]
fn an_inspect_of_another_host_names_that_host_in_every_command() {
    let listed = vec![moved_to(
        "superseded",
        Some("newer_work_here"),
        false,
        "desktop",
    )];
    let machines = Machines::new(
        Script::default(),
        Script {
            listed,
            ..Script::default()
        },
    );

    let (text, code) = ran(
        &machines,
        &["--host", TARGET, "session", "inspect", SESSION],
    );

    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains(
            "fix-login runs on desktop from an older state. The newer work is on mac-mini, \
             stopped and kept.\n\
             \x20 keep this one: on mac-mini, run: pohunek session take-back fix-login   (the \
             copy on desktop is stopped and kept)\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "\x20 drop this one: pohunek --host mac-mini session rm {SESSION}   "
        )),
        "{text}"
    );
}

#[test]
fn a_take_back_for_another_host_is_a_command_to_run_there() {
    let listed = vec![moved("away", None, false, "stopped")];
    let machines = Machines::new(
        Script::default(),
        Script {
            listed,
            refused_take_back: Some(refusal_of("session_take_back_local_only")),
            ..Script::default()
        },
    );
    let arguments = ["--host", TARGET, "session", "take-back", "fix-login"];

    let (unasked, code) = ran(&machines, &arguments);

    assert_eq!(code, Some(1), "{unasked}");
    assert!(
        unasked.ends_with(
            "To accept that, on mac-mini, run: pohunek session take-back fix-login --yes\n"
        ),
        "{unasked}"
    );

    let (refused, code) = ran(&machines, &[&arguments[..], &["--yes"]].concat());

    assert_eq!(code, Some(1), "{refused}");
    assert_eq!(
        refused,
        "Not taken back, nothing changed: only mac-mini itself does this.\n\
         \x20 on mac-mini, run: pohunek session take-back fix-login --yes\n"
    );
}

#[test]
fn a_move_that_waits_already_is_withdrawn_with_its_host_and_session() {
    let mut waiting = custody("owner", "waiting", None);
    waiting["peer"]["label"] = json!("desktop");
    let machines = Machines::new(
        Script {
            plan: Some(refused("move_request_open")),
            before: waiting.clone(),
            after: waiting,
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = screen(&machines.run());

    assert_eq!(code, Some(1), "{text}");
    assert_eq!(
        text,
        "Not moved: a move of the session to desktop waits already.\n\
         \x20 withdraw it first: pohunek session move desktop fix-login --cancel\n"
    );
}

/// The commands of a `--json` result: effect, command and host.
fn printed_commands(output: &Output) -> Vec<(String, String, Value)> {
    let printed: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    printed["ok"]["commands"]
        .as_array()
        .expect("commands")
        .iter()
        .map(|step| {
            (
                step["effect"].as_str().expect("effect").to_owned(),
                step["command"].as_str().expect("command").to_owned(),
                step["host"].clone(),
            )
        })
        .collect()
}

#[test]
fn the_first_pairing_without_a_terminal_gives_the_exact_commands() {
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(
                &[
                    finding("target_not_allowed", "not a move target yet"),
                    finding("source_not_allowed", "not accepted there yet"),
                ],
                &[],
            ))),
            ..Script::default()
        },
        Script::default(),
    );
    netbird(&machines);
    let mut command = machines.command();
    command.args(["--json", SESSION]);

    let output = command.output().expect("run the CLI");

    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(!text.contains('<'), "{text}");
    assert_eq!(
        printed_commands(&output),
        [
            (
                "allow_target",
                "pohunek move allow-to mac-mini --project github.com/acme/app".to_owned(),
                Value::Null
            ),
            (
                "allow_source",
                "pohunek move allow-from nb-self".to_owned(),
                json!(TARGET)
            ),
            (
                "move",
                format!("pohunek session move mac-mini {SESSION}"),
                Value::Null
            ),
        ]
        .map(|(effect, command, host)| (effect.to_owned(), command, host)),
        "{text}"
    );
}

#[test]
fn the_target_is_told_to_accept_the_host_that_runs_the_session() {
    let machines = Machines::of_three(
        Script::default(),
        Script::default(),
        Script {
            plan: Some(Ok(planned(
                &[finding("source_not_allowed", "not accepted there yet")],
                &[],
            ))),
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let bin = machines.here.root().join("bin");
    FakeNetbird::new(machines.here.root(), &bin).install(&NbStatus::new(
        "127.0.0.1",
        vec![
            NbPeer::new(TARGET, "key-mac", "127.0.0.2"),
            NbPeer::new("desktop", "key-desk", "127.0.0.3"),
        ],
    ));

    let (text, code) = ran(
        &machines,
        &["--host", "desktop", "session", "move", TARGET, SESSION],
    );

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("on mac-mini, run: pohunek move allow-from desktop\n"),
        "{text}"
    );
}

#[test]
fn a_target_that_cannot_tell_who_calls_is_named_with_the_reason() {
    for (reason, sentence) in [
        (
            "address_not_one_peer",
            "mac-mini cannot tell which host is calling (address_not_one_peer).",
        ),
        ("ambiguous", "several move targets are named mac-mini."),
    ] {
        let machines = Machines::new(
            Script {
                plan: Some(Err(ProtocolError::move_peer_not_allowed(reason))),
                before: custody("owner", "running", None),
                ..Script::default()
            },
            Script::default(),
        );

        let (text, code) = screen(&machines.run());

        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains(sentence), "{text}");
        assert!(!text.contains("is not a move target yet"), "{text}");
    }
}

#[test]
fn pairing_a_host_again_says_what_the_old_entry_allowed() {
    let machines = Machines::new(
        Script {
            held_entry: json!({
                "peer": {"host_id": "host_before", "overlay": "netbird", "peer_id": "key-mac"},
                "projects": ["github.com/acme/old"],
                "session_may_move": "allow",
                "on_lid_close": false,
            }),
            ..Script::default()
        },
        Script::default(),
    );
    netbird(&machines);

    let (text, code) = ran(
        &machines,
        &[
            "move",
            "allow-to",
            TARGET,
            "--project",
            "github.com/acme/app",
        ],
    );

    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.starts_with(
            "The earlier entry of mac-mini is replaced: it was recorded under another identity.\n\
             \x20 not allowed there any more: github.com/acme/old; add each again with --project\n"
        ),
        "{text}"
    );
}

#[test]
fn a_ctrl_c_while_the_target_is_asked_starts_nothing() {
    let written = Written::default();
    let (asked, waiting) = channel();
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[], &[]))),
            slow_plan: Some((1, asked)),
            after: custody("away", "away", None),
            events: steps(),
            written: Arc::clone(&written),
            ..Script::default()
        },
        Script {
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let child = machines
        .command()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the CLI");
    waiting
        .recv_timeout(HANG)
        .expect("the plan before the start");

    kill(
        Pid::from_raw(i32::try_from(child.id()).expect("a pid")),
        Signal::SIGINT,
    )
    .expect("interrupt the CLI");
    let (text, code) = screen(&child.wait_with_output().expect("the CLI ends"));

    assert_eq!(code, Some(130), "{text}");
    assert!(
        text.ends_with("Stopped waiting; nothing was stopped. fix-login stays here.\n"),
        "{text}"
    );
    assert!(written.lock().expect("written").is_empty(), "{text}");
}

#[test]
fn a_watched_move_ends_at_every_state_that_is_not_the_running_move() {
    for (custody, sentence) in [
        (
            custody("conflict", "away", None),
            "The move is over: two hosts claim the session now.",
        ),
        (
            custody("owner", "taken_back", None),
            "The move is over: the session was taken back here.",
        ),
        (
            custody("superseded", "away", None),
            "The move is over: another host took the session over.",
        ),
        (
            Value::Null,
            "Not moved: the move ended. The session stays here.",
        ),
    ] {
        let machines = Machines::new(
            Script {
                plan: Some(Ok(planned(&[], &[]))),
                after: custody.clone(),
                events: vec![custody],
                held: true,
                ..Script::default()
            },
            Script::default(),
        );

        let (text, code) = ends(&mut machines.command());

        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains(sentence), "{text}");
    }
}

#[test]
fn an_attach_goes_on_when_the_session_on_its_host_was_moved_again_and_kept() {
    let machines = Machines::new(
        Script {
            attach: Some(refusal_of("session_moved")),
            before: custody("away", "away", None),
            after: custody("away", "away", None),
            ..Script::default()
        },
        Script {
            attach: Some(refusal_of("target_reached")),
            before: custody("owner", "rolled_back", None),
            after: custody("owner", "rolled_back", None),
            held: true,
            ..Script::default()
        },
    );
    let mut command = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"));
    command
        .args(["attach", SESSION])
        .env("PATH", machines.here.root().join("bin"))
        .stdin(Stdio::null());

    let (text, _code) = ends(&mut command);

    assert!(text.contains("target_reached"), "{text}");
}

#[test]
fn a_request_that_waits_for_the_owner_is_listed_with_its_two_commands() {
    let mut asked = session(&custody("owner", "requested", None));
    asked["custody"]["situation"] = json!("awaiting_approval");

    assert_eq!(
        notes(vec![asked], &[]),
        "fix-login asked to move to mac-mini; it waits for your approval.\n\
         \x20 approve: pohunek session move mac-mini fix-login\n\
         \x20 keep it here: pohunek session move mac-mini fix-login --cancel\n"
    );
}

/// A request of the session that waits for the owner while its agent works.
fn requested_while_working(written: &Written) -> Machines {
    let ends_work = json!({"code": "background_work_ends",
        "detail": "the move ends shell command `npm run dev`; it is not started again"});
    Machines::new(
        Script {
            plan: Some(Ok(planned_with(
                &[],
                &json!({"awaits": "approval", "warnings": [ends_work]}),
            ))),
            awaits: Some("turn_end"),
            before: custody("owner", "requested", None),
            after: custody("owner", "waiting", None),
            activities: vec!["working"],
            held: true,
            written: Arc::clone(written),
            ..Script::default()
        },
        Script::default(),
    )
}

#[test]
fn an_approval_that_must_not_wait_approves_nothing_while_the_agent_works() {
    let written = Written::default();
    let machines = requested_while_working(&written);

    let (text, code) = ends(machines.command().arg("--no-wait"));

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.starts_with("Not moved, nothing changed: the agent of fix-login is working.\n"),
        "{text}"
    );
    assert!(written.lock().expect("written").is_empty(), "{text}");
}

#[test]
fn an_approval_waits_no_longer_than_asked_and_says_what_the_move_ends() {
    let written = Written::default();
    let machines = requested_while_working(&written);

    let (text, code) = ends(machines.command().args(["--wait-limit", "200ms"]));

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains(
            "  note: the move ends shell command `npm run dev`; it is not started again\n"
        ),
        "{text}"
    );
    assert!(
        text.ends_with(
            "Approved, not moved yet: the agent of fix-login did not finish in time. It moves to \
             mac-mini when its turn ends.\n\
             \x20 to stay: pohunek session move mac-mini fix-login --cancel\n"
        ),
        "{text}"
    );
    assert_eq!(written.lock().expect("written").len(), 1, "{text}");
}

#[test]
fn a_repeated_command_quotes_a_name_with_spaces() {
    let mut named = moved("owner", None, false, "running");
    named["custody"] = Value::Null;
    named["name"] = json!("fix login");
    let machines = Machines::new(
        Script {
            listed: vec![named],
            plan: Some(Ok(planned(
                &[finding("background_work", "a shell command runs")],
                &[],
            ))),
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = ran(&machines, &["session", "move", TARGET, "fix login"]);

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.ends_with("pohunek session move mac-mini 'fix login' --end-background\n"),
        "{text}"
    );
}

#[test]
fn a_wait_for_an_agent_of_another_host_names_the_host_in_its_hint() {
    let machines = Machines::of_three(
        Script::default(),
        Script::default(),
        Script {
            plan: Some(Ok(planned(&[finding("session_not_idle", WORKING)], &[]))),
            before: custody("owner", "running", None),
            after: custody("owner", "running", None),
            activities: vec!["blocked"],
            held: true,
            ..Script::default()
        },
    );

    let mut command = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"));
    command
        .args(["--host", "desktop", "session", "move", TARGET, SESSION])
        .args(["--wait-limit", "200ms"])
        .env("PATH", machines.here.root().join("bin"))
        .stdin(Stdio::null());
    let (text, code) = ends(&mut command);

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("give it with `pohunek attach desktop/fix-login`"),
        "{text}"
    );
}

#[test]
fn a_take_back_of_an_expired_conversation_quotes_the_directory() {
    let mut info = moved("away", Some("conversation_expired"), false, "stopped");
    info["cwd"] = json!("/work space/app");
    let machines = Machines::new(
        Script {
            listed: vec![info],
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = ran(&machines, &["session", "take-back", "fix-login", "--yes"]);

    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.ends_with("pohunek session new --agent claude --cwd '/work space/app'\n"),
        "{text}"
    );
}

#[test]
fn a_take_over_that_cannot_be_chosen_says_why_to_a_program() {
    let machines = holding(Script::default(), Script::default());

    let output = take_over(&machines, &["--json", "other"])
        .output()
        .expect("run the CLI");

    let printed: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    assert_eq!(printed["ok"]["reason"], "not_prepared", "{printed}");
}

#[test]
fn a_cascade_refused_for_a_moved_copy_names_the_host_that_was_asked() {
    let machines = Machines::new(
        Script::default(),
        Script {
            listed: vec![moved_to("away", None, false, "desktop")],
            ..Script::default()
        },
    );

    let (text, code) = ran(
        &machines,
        &[
            "--host",
            TARGET,
            "session",
            "rm",
            "fix-login",
            "--with-children",
        ],
    );

    assert_ne!(code, Some(0), "{text}");
    assert!(
        text.contains(&format!("pohunek --host mac-mini session rm {SESSION}`")),
        "{text}"
    );
    assert!(!text.contains("--host desktop"), "{text}");
}

#[test]
fn a_refusal_the_command_line_has_no_steps_for_shows_its_reason() {
    let machines = Machines::new(
        Script {
            plan: Some(Err(ProtocolError::move_peer_not_allowed(
                "not_the_move_source",
            ))),
            before: custody("owner", "running", None),
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = screen(&machines.run());

    assert_eq!(code, Some(1), "{text}");
    assert_eq!(
        text,
        "Not moved, nothing changed: mac-mini refused this host (not_the_move_source).\n\
         \x20 then: pohunek session move mac-mini\n"
    );
}

#[test]
fn not_waiting_for_an_approved_move_says_that_it_still_stands() {
    let written = Written::default();
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned_with(&[], &json!({"awaits": "turn_end"})))),
            before: custody("owner", "waiting", None),
            activities: vec!["working"],
            written: Arc::clone(&written),
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = ends(machines.command().arg("--no-wait"));

    assert_eq!(code, Some(1), "{text}");
    assert_eq!(
        text,
        "Not moved yet: the agent of fix-login is working. The move is approved and goes when its \
         turn ends.\n\
         \x20 to stay: pohunek session move mac-mini fix-login --cancel\n"
    );
}

#[test]
fn a_session_of_its_own_is_told_that_the_owner_answers_the_folder_question() {
    let machines = asking(
        planned_with(
            &[finding("folder_trust_missing", "nobody can answer")],
            &json!({"own_session": true}),
        ),
        "turn_end",
    );

    let (text, code) = inside(&machines);

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.ends_with(
            "  the owner runs it in a terminal outside this session: pohunek session move mac-mini\n"
        ),
        "{text}"
    );
}

#[test]
fn a_reason_found_on_another_host_says_which_host_its_commands_are_for() {
    let child = "a session it created still runs; stop it first: pohunek session stop s-child";
    let machines = Machines::of_three(
        Script::default(),
        Script::default(),
        Script {
            plan: Some(Ok(planned(&[finding("live_child", child)], &[]))),
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );

    let (text, code) = ran(
        &machines,
        &["--host", "desktop", "session", "move", TARGET, SESSION],
    );

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains(&format!("  - on desktop: {child}\n")),
        "{text}"
    );
}
