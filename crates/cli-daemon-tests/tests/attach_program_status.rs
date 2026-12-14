//! `pohunek attach` emits the attached session's agent state as OSC 7501
//! program-status records to its own terminal (issue #2625, protocol rev 0.4).
//!
//! The scenarios run the real binaries: a hermetic daemon launches a shell
//! session, and the attach client runs on a real pseudo terminal of its own.
//! The state is driven through the daemon's live detection — the session
//! shell changes its terminal title, the generic shell manifest maps the
//! title to `working` / `blocked` / `idle`, and the client translates the
//! `agent_state` events it subscribes to into records. The expected record
//! bytes are built here from the protocol text, never read back from the
//! code under test. The session-side PTY input is captured, so a scenario
//! can also prove that no record reaches the agent.

#![cfg(unix)]

// Rust guideline compliant 2026-12-01

use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pohunek_test_support::wait::{guard, wait_until};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};

#[path = "support/plugin_harness.rs"]
mod plugin_harness;

#[path = "../../cli/tests/support/process_guard.rs"]
mod process_guard;

use plugin_harness::Harness;
// The in-process daemon's workers are children of the test process, so the
// environment's worker guard leaves them to the registry, which a panicking
// test never drops; the process guard ends every process below the fixture
// root while the test unwinds.
use process_guard::ProcessGuard;

/// The opener of a program-status report.
const REPORT_OPEN: &[u8] = b"\x1b]7501;";
/// The string terminator of a program-status report.
const REPORT_ST: &[u8] = b"\x1b\\";
/// Detach shortcut byte of the attach client.
const DETACH_BYTE: u8 = 0x1d;
/// Output the shell produces once the session is up.
/// It holds no keyword of the shell manifest: the screen rules would otherwise
/// keep reporting a state the terminal title no longer drives.
const READY_COMMAND_SUFFIX: &str = "echo marker-$((6*7))";
/// The marker the shell prints for `READY_COMMAND_SUFFIX`.
const READY_MARKER: &[u8] = b"marker-42";
/// Byte length of the input the recorder scenario feeds through the client.
const RECORDER_INPUT_BYTES: usize = 16;
/// The input bytes the recorder scenario types through the client.
const RECORDER_INPUT: &[u8; RECORDER_INPUT_BYTES] = b"abcdefgh12345678";

/// The title a driver command sets, split so the echoed command text holds no
/// keyword of the shell manifest (`working`, `action required`, `ready`) as a
/// contiguous string: only the terminal title may drive the state.
fn title_command(keyword_head: &str, keyword_tail: &str) -> String {
    format!("t={keyword_head}; t=$t'{keyword_tail}'; printf '\\033]2;%s\\007' \"$t\"")
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Every whole program-status report of `transcript`, in order.
fn reports(transcript: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = transcript;
    while let Some(start) = find(rest, REPORT_OPEN) {
        let Some(len) = find(&rest[start..], REPORT_ST) else {
            break;
        };
        let end = start + len + REPORT_ST.len();
        out.push(rest[start..end].to_vec());
        rest = &rest[end..];
    }
    out
}

/// Readable form of a report list for assertion messages.
fn shown(reports: &[Vec<u8>]) -> Vec<String> {
    reports
        .iter()
        .map(|report| String::from_utf8_lossy(report).escape_debug().to_string())
        .collect()
}

/// One attached client on its own pseudo terminal.
struct Attached {
    seen: Arc<Mutex<Vec<u8>>>,
    transcript: std::thread::JoinHandle<()>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

impl Attached {
    /// Starts `pohunek attach <id>` on a pseudo terminal.
    fn start(harness: &Harness, id: &str) -> Self {
        Self::spawn(harness, id, None)
    }

    /// Starts `pohunek attach <id>` with stdin on a pseudo terminal and stdout
    /// redirected into `stdout_file`, as a shell redirection does.
    fn start_redirected(harness: &Harness, id: &str, stdout_file: &std::path::Path) -> Self {
        Self::spawn(harness, id, Some(stdout_file))
    }

    fn spawn(harness: &Harness, id: &str, stdout_file: Option<&std::path::Path>) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty");
        let std_command = harness
            .env
            .command(pohunek_test_support::bin_exe("pohunek"));
        let mut command = match stdout_file {
            None => {
                let mut command = CommandBuilder::new(std_command.get_program());
                command.args(["attach", id]);
                command
            }
            Some(stdout_file) => {
                let mut command = CommandBuilder::new("/bin/sh");
                command.arg("-c");
                command.arg("exec \"$0\" attach \"$1\" > \"$2\"");
                command.arg(std_command.get_program());
                command.arg(id);
                command.arg(stdout_file);
                command
            }
        };
        command.env_clear();
        for (name, value) in std_command.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command.cwd(harness.env.cwd());
        let child = pair.slave.spawn_command(command).expect("start the attach");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let writer = pair.master.take_writer().expect("pty writer");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let transcript = std::thread::spawn(move || {
            let mut chunk = [0_u8; 4096];
            // The read fails with EIO once the client has closed the terminal.
            while let Ok(read) = reader.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                sink.lock()
                    .expect("transcript lock")
                    .extend_from_slice(&chunk[..read]);
            }
        });
        Self {
            seen,
            transcript,
            writer,
            child,
        }
    }

    fn snapshot(&self) -> Vec<u8> {
        self.seen.lock().expect("transcript lock").clone()
    }

    /// Waits until the transcript contains `needle`.
    async fn read_until(&self, what: &str, needle: &[u8]) {
        wait_until(what, || async {
            find(&self.snapshot(), needle).map(|_| ())
        })
        .await;
    }

    /// Waits until the transcript written after `from` contains `needle`.
    async fn read_after(&self, what: &str, from: usize, needle: &[u8]) {
        wait_until(what, || async {
            let seen = self.snapshot();
            find(&seen[from.min(seen.len())..], needle).map(|_| ())
        })
        .await;
    }

    /// Types raw bytes through the attach stream.
    fn type_bytes(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("type into the attach");
        self.writer.flush().expect("flush the typed bytes");
    }

    /// Types the detach shortcut and returns the ended transcript.
    async fn detach(mut self) -> Vec<u8> {
        self.type_bytes(&[DETACH_BYTE]);
        let status = guard(
            "the client to exit",
            tokio::task::spawn_blocking(move || self.child.wait()),
        )
        .await
        .expect("join the wait")
        .expect("wait for the client");
        assert!(status.success(), "the client exits cleanly: {status:?}");
        drop(self.writer);
        self.transcript.join().expect("transcript thread");
        self.seen.lock().expect("transcript lock").clone()
    }
}

/// The runtime id the session's worker instance reports, when known.
async fn runtime_id(harness: &Harness, id: &str) -> Option<String> {
    let (code, inspected) = harness.json(&["session", "inspect", id]).await;
    assert_eq!(code, 0, "{inspected}");
    inspected["ok"]["runtime"]["worker_instance_id"]
        .as_str()
        .map(str::to_owned)
}

/// The exact bytes of the root record the protocol prescribes for `state`,
/// with the identity pairs the emitter adds. A `clear` report carries no
/// pairs at all: it removes the root record and every child.
fn record(state: &str, runtime_id: Option<&str>) -> Vec<u8> {
    let mut out = REPORT_OPEN.to_vec();
    if state == "clear" {
        out.extend_from_slice(b"state=clear");
    } else {
        out.extend_from_slice(format!("state={state}:app=pohunek").as_bytes());
        if let Some(runtime_id) = runtime_id {
            out.extend_from_slice(format!(":runtime={runtime_id}").as_bytes());
        }
    }
    out.extend_from_slice(REPORT_ST);
    out
}

/// A shell session with its readiness marker already queued.
async fn session(harness: &Harness) -> String {
    let (code, created) = harness
        .json(&["session", "new", "--agent", "shell", "--name", "status"])
        .await;
    assert_eq!(code, 0, "{created}");
    let id = created["ok"]["session"]["id"]
        .as_str()
        .or_else(|| created["ok"]["id"].as_str())
        .expect("created session id")
        .to_owned();
    let (code, sent) = harness
        .json(&["session", "input", &id, READY_COMMAND_SUFFIX])
        .await;
    assert_eq!(code, 0, "{sent}");
    id
}

/// Drives the shell through `working -> blocked -> idle` and asserts the exact
/// record bytes the client terminal receives, then the `clear` of a detach.
#[tokio::test]
async fn the_attached_session_state_reaches_the_client_terminal_as_records() {
    let harness = Harness::start().await;
    let _processes = ProcessGuard::new(harness.env.root());
    let id = session(&harness).await;
    let runtime_id = runtime_id(&harness, &id).await;

    // The session is idle before the attach, so the attach's first record is
    // `idle`: no turn was seen yet.
    let (code, sent) = harness
        .json(&["session", "input", &id, &title_command("rea", "dy")])
        .await;
    assert_eq!(code, 0, "{sent}");
    wait_until("the daemon to publish idle", || async {
        let (code, inspected) = harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        (inspected["ok"]["activity"] == "idle").then_some(())
    })
    .await;
    let attached = Attached::start(&harness, &id);

    // The attach is up and has painted the session screen.
    attached
        .read_until("the repaint to show the screen", READY_MARKER)
        .await;
    attached
        .read_until("the idle record", &record("idle", runtime_id.as_deref()))
        .await;

    // working -> blocked -> idle after work. Each record must be exact, in
    // this order, and built from the protocol text, not from the emitter.
    for (head, tail, state) in [
        ("wor", "king", "working"),
        ("action", " required", "blocked"),
        ("rea", "dy", "done"),
    ] {
        let (code, sent) = harness
            .json(&["session", "input", &id, &title_command(head, tail)])
            .await;
        assert_eq!(code, 0, "{sent}");
        attached
            .read_until(
                &format!("the {state} record"),
                &record(state, runtime_id.as_deref()),
            )
            .await;
    }

    // The whole record stream: `idle` first, the driven states in order, the
    // detach's `clear` last, and never the same record twice in a row (a
    // restated state writes nothing). The daemon may publish a passing
    // `working` while the shell runs a driver command, so the driven states
    // are a subsequence, not the whole list.
    let ended = attached.detach().await;
    let got = reports(&ended);
    let expected = [
        record("idle", runtime_id.as_deref()),
        record("working", runtime_id.as_deref()),
        record("blocked", runtime_id.as_deref()),
        record("done", runtime_id.as_deref()),
        record("clear", None),
    ];
    assert_eq!(got.first(), expected.first(), "{:?}", shown(&got));
    assert_eq!(got.last(), expected.last(), "{:?}", shown(&got));
    assert!(
        got.windows(2).all(|pair| pair[0] != pair[1]),
        "no record repeats its predecessor: {:?}",
        shown(&got)
    );
    let mut rest = got.iter();
    assert!(
        expected
            .iter()
            .all(|wanted| rest.any(|report| report == wanted)),
        "the driven records arrive in order: {:?}",
        shown(&got)
    );

    harness.stop().await;
}

/// A session stopped while attached ends the attach with exactly one `error`
/// record, and the attach writes no `clear` after it: the terminal keeps
/// showing that the session ended.
#[tokio::test]
async fn a_stopped_session_ends_with_one_error_record() {
    let harness = Harness::start().await;
    let _processes = ProcessGuard::new(harness.env.root());
    let id = session(&harness).await;
    let runtime_id = runtime_id(&harness, &id).await;
    let attached = Attached::start(&harness, &id);
    attached
        .read_until("the repaint to show the screen", READY_MARKER)
        .await;
    let (code, sent) = harness
        .json(&["session", "input", &id, &title_command("wor", "king")])
        .await;
    assert_eq!(code, 0, "{sent}");
    attached
        .read_until(
            "the working record",
            &record("working", runtime_id.as_deref()),
        )
        .await;

    let (code, stopped) = harness.json(&["session", "stop", &id]).await;
    assert_eq!(code, 0, "{stopped}");
    let Attached {
        seen,
        transcript,
        writer,
        mut child,
    } = attached;
    let status = guard(
        "the client to exit after the stop",
        tokio::task::spawn_blocking(move || child.wait()),
    )
    .await
    .expect("join the wait")
    .expect("wait for the client");
    assert!(status.success(), "the attach ends with exit 0: {status:?}");
    drop(writer);
    transcript.join().expect("transcript thread");
    let ended = seen.lock().expect("transcript lock").clone();

    let reports = reports(&ended);
    let error = record("error", runtime_id.as_deref());
    assert_eq!(
        reports.iter().filter(|report| **report == error).count(),
        1,
        "exactly one error record: {:?}",
        shown(&reports)
    );
    assert_eq!(
        reports.last(),
        Some(&error),
        "the error record is the last: {:?}",
        shown(&reports)
    );

    harness.stop().await;
}

/// Types through the client while a recorder in the session captures its PTY
/// input: the records the client emits never reach the agent, and the typed
/// bytes arrive exactly as sent.
#[tokio::test]
async fn no_program_status_record_reaches_the_session_input() {
    let harness = Harness::start().await;
    let _processes = ProcessGuard::new(harness.env.root());
    let id = session(&harness).await;
    let runtime_id = runtime_id(&harness, &id).await;
    let mut attached = Attached::start(&harness, &id);
    attached
        .read_until("the repaint to show the screen", READY_MARKER)
        .await;

    // The emission side must be live at all: the working state of the session
    // reaches the client terminal as the exact record.
    let (code, sent) = harness
        .json(&["session", "input", &id, &title_command("wor", "king")])
        .await;
    assert_eq!(code, 0, "{sent}");
    attached
        .read_until(
            "the working record",
            &record("working", runtime_id.as_deref()),
        )
        .await;

    // Start a recorder inside the session: raw mode, sixteen bytes, hex dump.
    // The echoed line proves the shell read the whole command, so the bytes
    // typed next can only be read by the recorder. `dd bs=1` reads exactly the
    // typed bytes; a BSD `head -c` reads a whole block and drops the rest
    // (issue #2694).
    let input_path: PathBuf = harness.env.cwd().join("pty-input.hex");
    let input_marker = input_path.display().to_string();
    let (code, sent) = harness
        .json(&[
            "session",
            "input",
            &id,
            &format!(
                "stty raw -echo; dd bs=1 count={RECORDER_INPUT_BYTES} 2>/dev/null | od -An -v -tx1 | \
                 tr -d ' \\n' > {input_marker}; stty sane # rec-arm"
            ),
        ])
        .await;
    assert_eq!(code, 0, "{sent}");
    attached.read_until("the recorder to arm", b"rec-arm").await;

    // Type the recorder's bytes through the client and wait for the dump.
    attached.type_bytes(RECORDER_INPUT);
    wait_until("the recorder to write the input dump", || async {
        std::fs::read_to_string(&input_marker)
            .ok()
            .filter(|dump| !dump.trim().is_empty())
            .map(|dump| dump.trim().to_owned())
    })
    .await;
    let dump = std::fs::read_to_string(&input_marker).expect("read the input dump");
    let mut expected = String::new();
    for byte in RECORDER_INPUT {
        let _ = write!(expected, "{byte:02x}");
    }
    assert_eq!(
        dump.trim(),
        expected,
        "the agent received exactly the typed bytes"
    );
    assert!(
        !dump.contains("1b5d37353031"),
        "no OSC 7501 opener reaches the session input: {dump}"
    );

    // The records keep flowing while the recorder holds the input side.
    let (code, sent) = harness
        .json(&["session", "input", &id, &title_command("rea", "dy")])
        .await;
    assert_eq!(code, 0, "{sent}");
    attached
        .read_until("the done record", &record("done", runtime_id.as_deref()))
        .await;

    let ended = attached.detach().await;
    assert!(
        find(&ended, &record("clear", None)).is_some(),
        "the detach clears the records: {}",
        String::from_utf8_lossy(&ended)
    );

    harness.stop().await;
}

/// The profile of a fake agent that reports its state by OSC 7501 records, the
/// way a provider program does; its override manifest opts the session into
/// program-status evidence for the `fake` app.
fn record_agent_profile(program: &str) -> String {
    format!("base = \"shell\"\nprogram = \"{program}\"\nmanifest = \"fake\"\n")
}

/// The override manifest of the record-reporting fake agent.
const RECORD_AGENT_MANIFEST: &str = "[program_status]\napp = \"fake\"\nanswer_probe = true\n";

/// The step files the test creates to advance the record-reporting fake agent.
const RECORD_AGENT_STEPS: [&str; 3] = ["step-blocked-kind", "step-blocked-bare", "step-end"];

/// The script of the record-reporting fake agent: it reports one record and
/// holds it until the test creates the next step file, so the daemon publishes
/// every reported state whatever its debounce, and the PTY stays open for the
/// attach until the last step.
fn record_agent_script(step_dir: &std::path::Path) -> String {
    let [kind, bare, end] =
        RECORD_AGENT_STEPS.map(|step| step_dir.join(step).display().to_string());
    format!(
        r#"#!/bin/sh
stty raw -echo 2>/dev/null
emit() {{ printf '\033]7501;%s\033\\' "$1"; }}
step() {{ while [ ! -e "$1" ]; do sleep 0.05; done; }}
emit 'state=working:app=fake'
step '{kind}'
emit 'state=blocked:kind=permission:app=fake'
step '{bare}'
emit 'state=blocked:app=fake'
step '{end}'
"#
    )
}

/// The step files the failed-turn scenario creates to advance its fake agent.
const FAILED_TURN_STEPS: [&str; 2] = ["step-retry", "step-done"];

/// The script of the fake agent that ends a turn on a provider error and then
/// runs a successful turn: the reported error is a session condition, not a
/// state the client keeps once the next turn starts. It outlives its last
/// record, so the session ends only when the test stops it.
fn failed_turn_agent_script(step_dir: &std::path::Path) -> String {
    let [retry, done] = FAILED_TURN_STEPS.map(|step| step_dir.join(step).display().to_string());
    format!(
        r#"#!/bin/sh
stty raw -echo 2>/dev/null
emit() {{ printf '\033]7501;%s\033\\' "$1"; }}
step() {{ while [ ! -e "$1" ]; do sleep 0.05; done; }}
emit 'state=working:app=fake'
emit 'state=error:app=fake'
step '{retry}'
emit 'state=working:app=fake'
step '{done}'
emit 'state=done:app=fake'
sleep 600
"#
    )
}

/// Advances the record-reporting fake agent past `step`.
fn advance(harness: &Harness, step: &str) {
    std::fs::write(harness.env.cwd().join(step), b"").expect("create the step file");
}

/// The exact bytes of the blocked root record when the daemon reports a kind.
fn record_blocked_kind(kind: &str, runtime_id: Option<&str>) -> Vec<u8> {
    let mut out = REPORT_OPEN.to_vec();
    out.extend_from_slice(format!("state=blocked:kind={kind}:app=pohunek").as_bytes());
    if let Some(runtime_id) = runtime_id {
        out.extend_from_slice(format!(":runtime={runtime_id}").as_bytes());
    }
    out.extend_from_slice(REPORT_ST);
    out
}

/// A record-reporting session: its profile, override manifest and program are
/// installed, and the session is created.
async fn record_agent_session(harness: &Harness, script_text: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;

    let script = harness.env.cwd().join("fake-record-agent.sh");
    std::fs::write(&script, script_text).expect("write the fake agent script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("script mode");
    let manifest_dir = harness.env.config_home().join("pohunek/agents/manifests");
    std::fs::create_dir_all(&manifest_dir).expect("create the manifests directory");
    std::fs::set_permissions(
        &manifest_dir,
        std::fs::Permissions::from_mode(plugin_harness::PRIVATE_MODE),
    )
    .expect("manifests directory mode");
    std::fs::write(manifest_dir.join("fake.toml"), RECORD_AGENT_MANIFEST)
        .expect("write the manifest");
    harness.profile(
        "fake-record",
        &record_agent_profile(&script.display().to_string()),
    );
    let (code, created) = harness
        .json(&[
            "session",
            "new",
            "--agent",
            "fake-record",
            "--name",
            "records",
        ])
        .await;
    assert_eq!(code, 0, "{created}");
    created["ok"]["session"]["id"]
        .as_str()
        .or_else(|| created["ok"]["id"].as_str())
        .expect("created session id")
        .to_owned()
}

/// A turn that ended on a provider error is forwarded as `error` once, and the
/// successful turn after it replaces that record: the client must not keep
/// `agent_error` after the event that cleared it, or the root record stays
/// `error` through the retry and its completion.
#[tokio::test]
async fn a_failed_turn_is_forwarded_once_and_the_next_turn_replaces_it() {
    let harness = Harness::start().await;
    let _processes = ProcessGuard::new(harness.env.root());
    let id = record_agent_session(&harness, &failed_turn_agent_script(harness.env.cwd())).await;
    let runtime_id = runtime_id(&harness, &id).await;
    let attached = Attached::start(&harness, &id);

    attached
        .read_until(
            "the working record",
            &record("working", runtime_id.as_deref()),
        )
        .await;
    attached
        .read_until("the failed turn", &record("error", runtime_id.as_deref()))
        .await;
    // Only what the client writes after the failed turn counts: the earlier
    // `working` record must not satisfy the retry's assertion.
    let failed_len = attached.snapshot().len();
    advance(&harness, FAILED_TURN_STEPS[0]);
    attached
        .read_after(
            "the retry's working record",
            failed_len,
            &record("working", runtime_id.as_deref()),
        )
        .await;
    let retried_len = attached.snapshot().len();
    advance(&harness, FAILED_TURN_STEPS[1]);
    attached
        .read_after(
            "the completed turn's done record",
            retried_len,
            &record("done", runtime_id.as_deref()),
        )
        .await;

    let ended = attached.detach().await;
    assert!(
        find(&ended, &record("clear", None)).is_some(),
        "the detach clears the records: {}",
        String::from_utf8_lossy(&ended)
    );
    harness.stop().await;
}

/// The blocked kinds the agent reports map one-to-one onto the records the
/// client terminal receives: a reported kind rides along, an unreported kind
/// stays off.
#[tokio::test]
async fn a_reported_blocked_kind_rides_and_a_missing_one_stays_off() {
    let harness = Harness::start().await;
    let _processes = ProcessGuard::new(harness.env.root());
    let id = record_agent_session(&harness, &record_agent_script(harness.env.cwd())).await;
    let runtime_id = runtime_id(&harness, &id).await;
    let attached = Attached::start(&harness, &id);

    attached
        .read_until(
            "the working record",
            &record("working", runtime_id.as_deref()),
        )
        .await;
    advance(&harness, RECORD_AGENT_STEPS[0]);
    attached
        .read_until(
            "the blocked record with the reported kind",
            &record_blocked_kind("permission", runtime_id.as_deref()),
        )
        .await;
    advance(&harness, RECORD_AGENT_STEPS[1]);
    attached
        .read_until(
            "the blocked record without a kind",
            &record("blocked", runtime_id.as_deref()),
        )
        .await;

    let ended = attached.detach().await;
    assert!(
        find(&ended, &record("clear", None)).is_some(),
        "the detach clears the records: {}",
        String::from_utf8_lossy(&ended)
    );
    advance(&harness, RECORD_AGENT_STEPS[2]);

    harness.stop().await;
}

/// With `attach_program_status = false` in `attach.conf` the client emits no
/// record at all: not for a state the daemon has published, not on detach.
#[tokio::test]
async fn the_off_switch_keeps_every_record_off() {
    let harness = Harness::start().await;
    let _processes = ProcessGuard::new(harness.env.root());
    let config_dir = harness.env.config_home().join("pohunek");
    std::fs::create_dir_all(&config_dir).expect("create the config directory");
    std::fs::write(
        config_dir.join("attach.conf"),
        "attach_program_status = false\n",
    )
    .expect("write attach.conf");
    let id = session(&harness).await;
    let attached = Attached::start(&harness, &id);
    attached
        .read_until("the repaint to show the screen", READY_MARKER)
        .await;

    // The daemon publishes working while the client is attached.
    let (code, sent) = harness
        .json(&["session", "input", &id, &title_command("wor", "king")])
        .await;
    assert_eq!(code, 0, "{sent}");
    wait_until("the daemon to publish working", || async {
        let (code, inspected) = harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        (inspected["ok"]["activity"] == "working").then_some(())
    })
    .await;

    // An enabled client always writes `state=clear` on detach, so a transcript
    // that ends without any opener proves the switch held.
    let ended = attached.detach().await;
    assert!(
        find(&ended, REPORT_OPEN).is_none(),
        "no program-status record reaches the client terminal: {}",
        String::from_utf8_lossy(&ended)
    );

    harness.stop().await;
}

/// Text the split-sequence agent prints once it runs, before any record.
const SPLIT_AGENT_UP: &str = "agent-up";
/// Text the split-sequence agent prints right after it closes its sequence.
const SPLIT_AGENT_DONE: &str = "agent-closed";
/// The CSI sequence the split-sequence agent leaves open (SGR, no final byte).
/// Its parameters make it unique in the transcript: a repaint never writes it.
const SPLIT_CSI_OPEN: &[u8] = b"\x1b[1;2;3;4;5;";
/// The final byte that closes `SPLIT_CSI_OPEN`.
const SPLIT_CSI_FINAL: &[u8] = b"m";
/// The step files of the split-sequence agent.
const SPLIT_AGENT_STEPS: [&str; 3] = ["step-split-open", "step-split-close", "step-split-end"];

/// The script of an agent that reports `working` and, in the same write,
/// opens a CSI sequence it closes only when the test creates the next step
/// file: the session output sits inside a sequence while the state changes.
fn split_agent_script(step_dir: &std::path::Path) -> String {
    let [open, close, end] =
        SPLIT_AGENT_STEPS.map(|step| step_dir.join(step).display().to_string());
    format!(
        r#"#!/bin/sh
stty raw -echo 2>/dev/null
step() {{ while [ ! -e "$1" ]; do sleep 0.05; done; }}
printf '\033]7501;state=idle:app=fake\033\\{SPLIT_AGENT_UP}'
step '{open}'
printf '\033]7501;state=working:app=fake\033\\\033[1;2;3;4;5;'
step '{close}'
printf 'm{SPLIT_AGENT_DONE}'
step '{end}'
"#
    )
}

/// A state change that arrives while the session output is inside an escape
/// sequence waits for the sequence to close: the record never splits it.
#[tokio::test]
async fn a_record_never_splits_an_open_sequence_of_the_agent() {
    let harness = Harness::start().await;
    let _processes = ProcessGuard::new(harness.env.root());
    let id = record_agent_session(&harness, &split_agent_script(harness.env.cwd())).await;
    let runtime_id = runtime_id(&harness, &id).await;
    wait_until("the daemon to publish idle", || async {
        let (code, inspected) = harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        (inspected["ok"]["activity"] == "idle").then_some(())
    })
    .await;
    let attached = Attached::start(&harness, &id);
    attached
        .read_until("the agent to run", SPLIT_AGENT_UP.as_bytes())
        .await;
    attached
        .read_until("the idle record", &record("idle", runtime_id.as_deref()))
        .await;

    // The agent reports working and leaves a CSI sequence open; the daemon
    // publishes working while the client's output sits inside it.
    advance(&harness, SPLIT_AGENT_STEPS[0]);
    attached
        .read_until("the open sequence to reach the client", SPLIT_CSI_OPEN)
        .await;
    wait_until("the daemon to publish working", || async {
        let (code, inspected) = harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        (inspected["ok"]["activity"] == "working").then_some(())
    })
    .await;

    // The agent closes the sequence. The daemon's event can reach the client
    // before or after the agent's bytes; either way the record never lands
    // inside the open sequence, so the sequence reaches the terminal whole.
    advance(&harness, SPLIT_AGENT_STEPS[1]);
    let working = record("working", runtime_id.as_deref());
    attached.read_until("the working record", &working).await;
    let mut closed = SPLIT_CSI_OPEN.to_vec();
    closed.extend_from_slice(SPLIT_CSI_FINAL);
    attached
        .read_until(
            "the agent to close its sequence",
            SPLIT_AGENT_DONE.as_bytes(),
        )
        .await;
    let seen = attached.snapshot();
    assert!(
        find(&seen, &closed).is_some(),
        "the agent's sequence reaches the terminal whole: {}",
        String::from_utf8_lossy(&seen).escape_debug()
    );

    let ended = attached.detach().await;
    assert!(
        find(&ended, &record("clear", None)).is_some(),
        "the detach clears the records: {}",
        String::from_utf8_lossy(&ended)
    );
    advance(&harness, SPLIT_AGENT_STEPS[2]);

    harness.stop().await;
}

/// An attach whose stdout is redirected to a file writes the session output
/// there but no program-status record: not for a published state, not on
/// detach.
#[tokio::test]
async fn a_redirected_stdout_receives_no_record() {
    let harness = Harness::start().await;
    let _processes = ProcessGuard::new(harness.env.root());
    let id = session(&harness).await;
    let stdout_file = harness.env.cwd().join("attach-stdout.bin");
    let attached = Attached::start_redirected(&harness, &id, &stdout_file);
    let read_stdout = || std::fs::read(&stdout_file).unwrap_or_default();
    wait_until(
        "the session output to reach the redirected stdout",
        || async { find(&read_stdout(), READY_MARKER).map(|_| ()) },
    )
    .await;

    // The daemon publishes working while the client is attached.
    let (code, sent) = harness
        .json(&["session", "input", &id, &title_command("wor", "king")])
        .await;
    assert_eq!(code, 0, "{sent}");
    wait_until("the daemon to publish working", || async {
        let (code, inspected) = harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        (inspected["ok"]["activity"] == "working").then_some(())
    })
    .await;

    // A terminal stdout always gets `state=clear` on detach, so a file that
    // holds no opener after the detach proves the stdout check held.
    attached.detach().await;
    let written = read_stdout();
    assert!(
        find(&written, READY_MARKER).is_some(),
        "the session output reaches the redirected stdout: {}",
        String::from_utf8_lossy(&written)
    );
    assert!(
        find(&written, REPORT_OPEN).is_none(),
        "no program-status record reaches a redirected stdout: {}",
        String::from_utf8_lossy(&written).escape_debug()
    );

    harness.stop().await;
}
