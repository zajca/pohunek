//! A sandboxed generation as the worker runs it: what the supervisor is given,
//! when the launch counts as started, which hook reports are admitted and which
//! connections are never sent one.
//!
//! A script stands in for the supervisor; `tests/sandbox_worker.rs` runs the
//! real one in a real machine.

use std::path::{Path, PathBuf};

use pohunek_session_worker::{Server, ServerArgs, WorkerConfig};
use pohunek_worker_protocol::{
    ControlCode, Initialize, RuntimePhase, SandboxLaunch, SecretEnv, CURRENT_VERSION,
    PREVIOUS_VERSION, SANDBOX_VERSION,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::{hook_trace_path, initialize, DaemonStub, NOTIFY_SCHEMA, SESSION_ID, WORKER_ID};
use crate::runtime::{Worker, WorkerError};

/// A value of the session's environment that must not reach any argument list.
const SECRET: &str = "synthetic-sandbox-secret";

/// The stand-in supervisor. It records what it was given, confirms or refuses
/// as `MODE` says, and reports as a guest's hooks do, with a process of another
/// kernel.
const SUPERVISOR: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$RECORD/arguments"
env > "$RECORD/environment"
pwd > "$RECORD/cwd"
exec python3 -I -c '
import datetime, json, os, socket, sys, time
record, mode = os.environ["RECORD"], os.environ["MODE"]
arguments = sys.argv[1:]

def send(path, message):
    s = socket.socket(socket.AF_UNIX)
    s.connect(path)
    s.sendall((json.dumps(message) + "\n").encode())
    return s

confirm = arguments[arguments.index("--confirm") + 1]
def tell(message):
    # macOS names a peer only while its end is open, so wait for the worker to close.
    send(confirm, message).recv(1)
if mode == "silent":
    sys.exit(3)
if mode == "refuses":
    tell({"status": "not_applied", "reason": "the guest sees SVM"})
    time.sleep(30)
tell({"status": "ready"})

def report(name, claim):
    claim = dict(claim, runtime_id=os.environ["POHUNEK_WORKER_INSTANCE_ID"],
                 provider=os.environ["PROVIDER"], pid=1, start_identity=1)
    # From a child, as the relay of the real supervisor reports.
    child = os.fork()
    if child == 0:
        answer = send(os.environ["POHUNEK_WORKER_SOCKET_PATH"], claim).makefile().readline()
        with open(record + "/" + name + ".part", "w") as out:
            out.write(answer)
        os.rename(record + "/" + name + ".part", record + "/" + name)
        os._exit(0)
    os.waitpid(child, 0)

until = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=30)
expires = until.isoformat().replace("+00:00", "Z")
steps = os.environ["STEPS"].split()
report("identity", {"type": "identity_report", "sequence": 1, "expires_at": expires,
                    "reference_kind": "id", "native_reference": "native-synthetic"})
if "prompt" in steps:
    report("prompt", {"type": "prompt_accepted", "sequence": 2, "expires_at": expires})
if "notification" in steps:
    report("notification", {"type": "notification_create", "sequence": 3,
                            "params": json.loads(os.environ["NOTIFICATION"])})
if "release" in steps:
    report("release", {"type": "identity_release", "sequence": 4})
time.sleep(30)
' "$@"
"#;

/// One hook schema with its agent and what that agent's hooks report.
#[derive(Debug, Clone, Copy)]
struct Agent {
    schema: &'static str,
    provider: &'static str,
    steps: &'static [&'static str],
}

/// The agent of the scenarios that look at one schema only.
const CLAUDE: Agent = Agent {
    schema: NOTIFY_SCHEMA,
    provider: "claude",
    steps: &["notification"],
};

/// A notification as a hook of the agent words it.
fn notification(provider: &str) -> Value {
    json!({
        "source": {
            "provider": provider,
            "provider_event": "Stop",
            "host_local_source_id": "synthetic",
        },
        "kind": "turn_completed",
        "severity": "info",
        "title": "Turn completed",
        "body": "synthetic",
    })
}

async fn read_when_present(path: PathBuf) -> String {
    pohunek_test_support::wait::wait_until("the supervisor's record", || async {
        std::fs::read_to_string(&path).ok()
    })
    .await
}

/// A real worker with a controller, not yet initialized.
async fn worker(
    root: &Path,
) -> (
    Worker,
    tokio::task::JoinHandle<Result<(), pohunek_session_worker::WorkerError>>,
    PathBuf,
) {
    let socket = root.join("socket/worker.sock");
    let server = Server::bind(ServerArgs {
        session_id: SESSION_ID.to_owned(),
        worker_id: WORKER_ID.to_owned(),
        generation: "abcd2345".to_owned(),
        socket_path: socket.clone(),
        journal_path: root.join("journal/worker.json"),
        daemon_socket_path: root.join("daemon.sock"),
        hook_trace_path: hook_trace_path(root),
        config: WorkerConfig::new(),
    })
    .await
    .expect("bind a real worker");
    let task = tokio::spawn(server.serve());
    let worker = Worker::connect(&socket, SESSION_ID, "daemon-sandbox")
        .await
        .expect("control handshake");
    (worker, task, socket)
}

/// An initialize of `/bin/sh` in the stand-in sandbox behaving as `mode`.
fn sandboxed(root: &Path, mode: &str, agent: Agent) -> Initialize {
    let program = root.join("supervisor");
    pohunek_test_support::fs::write_executable(&program, SUPERVISOR).expect("write the script");
    let mut launch = initialize(
        root,
        "echo program",
        protocol::PROTOCOL_VERSION.get(),
        agent.schema,
    );
    agent.provider.clone_into(&mut launch.launch.agent);
    agent.provider.clone_into(&mut launch.launch.agent_base);
    launch.environment = SecretEnv::new(
        [
            ("RECORD".to_owned(), root.display().to_string()),
            ("MODE".to_owned(), mode.to_owned()),
            (
                "NOTIFICATION".to_owned(),
                notification(agent.provider).to_string(),
            ),
            ("PROVIDER".to_owned(), agent.provider.to_owned()),
            ("STEPS".to_owned(), agent.steps.join(" ")),
            ("TOKEN".to_owned(), SECRET.to_owned()),
        ]
        .into(),
    )
    .expect("environment");
    launch.sandbox = Some(SandboxLaunch {
        instance: "s-sandboxed".to_owned(),
        supervisor: program,
        arguments: vec!["run".to_owned()],
    });
    launch
}

fn journal(root: &Path) -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(root.join("journal/worker.json")).expect("journal"),
    )
    .expect("journal is JSON")
}

/// An ordinary session's program: a child, then the root itself, reports for
/// the root.
#[cfg(target_os = "linux")]
const ROOT_AND_CHILD: &str = r#"exec python3 -I -c '
import datetime, json, os, socket, time
record = os.environ["RECORD"]
root = os.getpid()
with open("/proc/self/stat") as stat:
    start = int(stat.read().rsplit(")", 1)[1].split()[19])

def report(name, sequence):
    until = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=30)
    claim = {"type": "identity_report", "runtime_id": os.environ["POHUNEK_WORKER_INSTANCE_ID"],
             "provider": os.environ["PROVIDER"], "pid": root, "start_identity": start,
             "sequence": sequence, "expires_at": until.isoformat().replace("+00:00", "Z"),
             "reference_kind": "id", "native_reference": "native-synthetic"}
    s = socket.socket(socket.AF_UNIX)
    s.connect(os.environ["POHUNEK_WORKER_SOCKET_PATH"])
    s.sendall((json.dumps(claim) + "\n").encode())
    answer = s.makefile().readline()
    with open(record + "/" + name + ".part", "w") as out:
        out.write(answer)
    os.rename(record + "/" + name + ".part", record + "/" + name)

child = os.fork()
if child == 0:
    report("child", 1)
    os._exit(0)
os.waitpid(child, 0)
report("root", 2)
time.sleep(30)
'"#;

/// The counterpart of the sandboxed scenario below: without a sandbox, only the
/// root speaks for itself under both root rules.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_session_still_refuses_a_descendant_speaking_for_its_root() {
    for (schema, provider) in [("identity-v1", "hermes"), ("identity-prompt-v1", "pi")] {
        let root = crate::test_support::scoped_dir("ph-ordinary-root-");
        let (worker, task, _control) = worker(&root).await;
        let mut launch = initialize(
            &root,
            ROOT_AND_CHILD,
            protocol::PROTOCOL_VERSION.get(),
            schema,
        );
        provider.clone_into(&mut launch.launch.agent);
        provider.clone_into(&mut launch.launch.agent_base);
        launch.environment = SecretEnv::new(
            [
                ("RECORD".to_owned(), root.display().to_string()),
                ("PROVIDER".to_owned(), provider.to_owned()),
            ]
            .into(),
        )
        .expect("environment");
        worker.initialize(launch).await.expect("initialize");

        for (who, admitted) in [("child", false), ("root", true)] {
            let answer: Value =
                serde_json::from_str(&read_when_present(root.join(who)).await).expect("an answer");
            assert_eq!(answer["ok"], json!(admitted), "{schema} {who}: {answer}");
        }
        drop(worker);
        task.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandboxed_launch_admits_the_reports_of_every_hook_schema() {
    // The guest's hooks reach the worker through the relay, a child of the
    // sandbox's supervisor, whatever the schema asks of an ordinary session.
    for agent in [
        Agent {
            schema: "identity-v1",
            provider: "hermes",
            steps: &["notification", "release"],
        },
        Agent {
            schema: "identity-prompt-v1",
            provider: "pi",
            steps: &["prompt", "release"],
        },
        Agent {
            schema: NOTIFY_SCHEMA,
            provider: "claude",
            steps: &["notification", "release"],
        },
    ] {
        let root = crate::test_support::scoped_dir("ph-sandbox-schema-");
        let notifications = crate::test_support::scoped_dir("ph-sandbox-schema-data-");
        let daemon = DaemonStub::spawn(&root, &notifications);
        let (worker, task, _control) = worker(&root).await;
        worker
            .initialize(sandboxed(&root, "ready", agent))
            .await
            .expect("the supervisor confirmed");

        for step in std::iter::once(&"identity").chain(agent.steps) {
            let answer: Value =
                serde_json::from_str(&read_when_present(root.join(step)).await).expect("an answer");
            // A notification is answered by what the daemon says of it, and the
            // stub holds no session, so only its arrival is checked.
            if *step != "notification" {
                assert_eq!(answer["ok"], json!(true), "{agent:?} {step}: {answer}");
            }
        }
        assert_eq!(
            daemon.request_lines().len(),
            usize::from(agent.steps.contains(&"notification")),
            "{agent:?}: what is forwarded"
        );
        drop(worker);
        task.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandboxed_launch_runs_the_supervisor_and_attests_the_channel() {
    let root = crate::test_support::scoped_dir("ph-sandbox-launch-");
    let notifications = crate::test_support::scoped_dir("ph-sandbox-launch-data-");
    let daemon = DaemonStub::spawn(&root, &notifications);
    let (worker, task, control) = worker(&root).await;
    worker
        .initialize(sandboxed(&root, "ready", CLAUDE))
        .await
        .expect("the supervisor confirmed");

    let answer: Value =
        serde_json::from_str(&read_when_present(root.join("identity")).await).expect("an answer");
    assert_eq!(
        answer["ok"],
        json!(true),
        "the channel is admitted: {answer}"
    );
    read_when_present(root.join("notification")).await;
    assert_eq!(
        daemon.request_lines().len(),
        1,
        "the notification is forwarded"
    );

    let arguments: Vec<String> = read_when_present(root.join("arguments"))
        .await
        .lines()
        .map(str::to_owned)
        .collect();
    let hook = pohunek_platform::paths::worker_hook_socket(&control);
    let confirm = control.with_file_name("sb.sock");
    let expected = [
        "run",
        "--stop-grace-ms",
        "375",
        "--hook-socket",
        hook.to_str().expect("UTF-8 path"),
        "--confirm",
        confirm.to_str().expect("UTF-8 path"),
        "--cwd",
        root.to_str().expect("UTF-8 path"),
        "--",
        "/bin/sh",
        "-c",
        "echo program",
    ];
    assert_eq!(arguments, expected);
    assert!(!confirm.exists(), "the confirmation socket is removed");
    let environment = read_when_present(root.join("environment")).await;
    assert!(
        environment.contains(&format!("TOKEN={SECRET}")),
        "{environment}"
    );
    assert!(
        !environment.contains("POHUNEK_SOCKET_PATH="),
        "no guest learns of the daemon's socket: {environment}"
    );
    assert_eq!(read_when_present(root.join("cwd")).await.trim(), "/");
    let journal = journal(&root);
    assert_eq!(
        journal["active_identity"]["provider"],
        json!("claude"),
        "{journal}"
    );
    assert_eq!(
        journal["sandbox"],
        json!({"instance": "s-sandboxed", "attestation": "channel"})
    );

    // The very report the channel was admitted with stays refused from a
    // process outside the supervisor's tree.
    let instance = worker
        .worker_instance_id()
        .await
        .expect("worker instance")
        .to_string();
    let claim = json!({
        "type": "notification_create",
        "runtime_id": instance,
        "provider": "claude",
        "pid": std::process::id(),
        "start_identity": 1,
        "sequence": 3,
        "params": notification("claude"),
    });
    let mut stream = UnixStream::connect(&hook).await.expect("connect");
    stream
        .write_all(format!("{claim}\n").as_bytes())
        .await
        .expect("send");
    let mut answer = String::new();
    BufReader::new(stream)
        .read_line(&mut answer)
        .await
        .expect("answer");
    let answer: Value = serde_json::from_str(&answer).expect("answer is JSON");
    assert_eq!(answer["ok"], json!(false), "{answer}");
    assert_eq!(daemon.request_lines().len(), 1, "nothing more is forwarded");

    drop(worker);
    task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_the_sandbox_does_not_confirm_is_refused() {
    for (mode, code, reason) in [
        ("refuses", ControlCode::SandboxNotApplied, "SVM"),
        (
            "silent",
            ControlCode::SandboxUnavailable,
            "without confirming",
        ),
    ] {
        let root = crate::test_support::scoped_dir("ph-sandbox-refused-");
        let (worker, task, _control) = worker(&root).await;
        let launch = sandboxed(&root, mode, CLAUDE);
        // The repeated request of the same transaction learns the same.
        for attempt in [1, 2] {
            let refused = worker
                .initialize(launch.clone())
                .await
                .expect_err("the launch is not confirmed");
            assert!(
                matches!(&refused, WorkerError::Rejected { code: got, message, .. }
                    if *got == code && message.contains(reason)),
                "{mode}, attempt {attempt}: {refused}"
            );
        }
        pohunek_test_support::wait::wait_until("the supervisor to be ended", || async {
            let snapshot = worker.inspect().await.expect("inspect");
            matches!(snapshot.phase, RuntimePhase::Exited).then_some(())
        })
        .await;
        drop(worker);
        task.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_worker_connection_is_never_sent_a_sandboxed_launch() {
    let root = crate::test_support::scoped_dir("ph-sandbox-old-");
    let (current, task, socket) = worker(&root).await;
    current.release_controller().await.expect("release");
    drop(current);
    // A connection negotiated below the version that knows the field, as with a
    // worker of the previous release.
    assert!(PREVIOUS_VERSION < SANDBOX_VERSION && SANDBOX_VERSION <= CURRENT_VERSION);
    let previous = Worker::connect_with_range(
        &socket,
        SESSION_ID,
        "daemon-old",
        PREVIOUS_VERSION,
        PREVIOUS_VERSION,
    )
    .await
    .expect("handshake");

    let refused = previous
        .initialize(sandboxed(&root, "ready", CLAUDE))
        .await
        .expect_err("refused");
    assert!(
        matches!(refused, WorkerError::SandboxUnsupported { .. }),
        "{refused}"
    );
    let snapshot = previous.inspect().await.expect("the worker is untouched");
    assert_eq!(snapshot.phase, RuntimePhase::Uninitialized);
    assert!(!root.join("arguments").exists(), "nothing was started");
    drop(previous);
    task.abort();
}
