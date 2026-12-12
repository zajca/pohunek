//! `pohunek plugin run` and `plugin profile create --program`.
//!
//! The refusals run the `pohunek` binary with a null stdin and no daemon
//! interaction. The success and status scenarios run the binary on a pseudo
//! terminal against a real daemon whose fixture package declares one setup
//! entry: a shell script that reports the names of the variables it inherited
//! (never their values) and the arguments it received, then exits as the owner
//! asked. The test environment sets decoy variables that must not arrive.
//!
//! `plugin run` needs a terminal on stdin and stderr, so the success
//! scenarios cannot collect their output through pipes the way the attach
//! scenarios do (#2874). The terminal harness therefore runs the client
//! under a session-leader wrapper on the PTY: the wrapper holds the slave
//! open and releases it only after the reader thread has drained the
//! buffered output (`poll` reporting no readable master, bounded by
//! `HANG_GUARD`). On macOS the exit of the controlling process revokes the
//! terminal (XNU `proc_exit` on a session leader) and a master read that
//! starts after that last slave close discards unread buffered output,
//! which can lose the final line a scenario asserts on (#2875).

// Rust guideline compliant 2026-11-23

#![cfg(unix)]

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use package::{build_archive, read_archive, ArchiveEntry, Limits};
use pohunek_test_support::bin_exe;
use pohunek_test_support::wait::{guard, poll_until, HANG_GUARD};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde_json::Value;

#[path = "support/plugin_harness.rs"]
mod plugin_harness;

use plugin_harness::{path_str, stderr_text, stdout_text, Built, Harness};

/// Package id of the fixture that declares the setup entry.
const PACKAGE: &str = "acme.runtime.setup";

/// Runtime id the fixture package serves; `plugin run` accepts it as an alias.
const RUNTIME: &str = "setupfix";

/// Name of the setup entry the fixture declares.
const SETUP: &str = "accounts";

/// Fixed argument the descriptor places before the owner's arguments.
const FIXED_ARG: &str = "--fixed";

/// Owner argument that makes the fixture exit with [`EXIT_STATUS_CODE`].
const EXIT_ARG: &str = "exit-seven";

/// Exit status the fixture chooses for [`EXIT_ARG`].
const EXIT_STATUS_CODE: u32 = 7;

/// Owner argument that makes the fixture terminate itself with SIGTERM.
const SIGNAL_ARG: &str = "term";

/// Owner argument that makes the fixture wait for a terminal interrupt so
/// the harness can signal the client while it is running.
const WAIT_ARG: &str = "wait";

/// What the fixture prints once it waits for a signal to the client.
const WAIT_READY: &str = "READY_FOR_SIGNAL";

/// Signal that ends a client killed by the harness scenario.
const CLIENT_SIGNAL: i32 = libc::SIGTERM;

/// Owner argument that makes the fixture trap SIGINT and wait for it.
const INTERRUPT_ARG: &str = "interrupt";

/// What the fixture prints once its SIGINT trap is set.
const INTERRUPT_READY: &str = "READY_FOR_INT";

/// Exit status the fixture's SIGINT trap chooses.
const INTERRUPT_STATUS: u32 = 9;

/// The terminal's interrupt character (Ctrl-C).
const CTRL_C: &[u8] = b"\x03";

/// Exit status of a program ended by SIGTERM, `128 + 15` in the shell convention.
const SIGTERM_STATUS: u32 = 143;

/// Exit status of a usage error.
const USAGE_STATUS: i32 = 2;

/// Exit status of a refusal that is not a usage error.
const FAILURE_STATUS: i32 = 1;

/// Variables the test sets on the CLI that must never reach the setup program.
const DECOY_ENV: [(&str, &str); 2] = [
    ("POHUNEK_DECOY_FOR_TEST", "1"),
    ("ACME_SERVICE_TOKEN", "decoy-value"),
];

/// Variables the setup program may see that pohunek itself sets for it.
const SETUP_ENV: [&str; 3] = [
    "POHUNEK_SETUP_PACKAGE",
    "POHUNEK_SETUP_PACKAGE_ROOT",
    "POHUNEK_SETUP_DIGEST",
];

/// Columns and rows of the pseudo terminal the CLI runs on.
const TERMINAL_COLS: u16 = 120;
const TERMINAL_ROWS: u16 = 40;

/// Kills the terminal child if the scenario fails before it exits. A bare
/// `Child` does not kill on drop, so a panic mid-scenario would leak the
/// client (the kill-on-drop pattern of #2874). The kill fires only while
/// the child is still running: after `try_wait` has reaped it, the stored
/// pid is stale and `kill` would deliver SIGHUP to whoever reused it.
struct TerminalChild(Box<dyn portable_pty::Child + Send + Sync>);

impl Drop for TerminalChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _killed = self.0.kill();
            let _reaped = self.0.wait();
        }
    }
}

/// The fixture setup program. It prints the argument vector, then the names of
/// the variables it inherited, then acts on the first owner argument.
const SETUP_SCRIPT: &str = r#"#!/bin/sh
printf 'ARGS'
for arg in "$@"; do printf ' [%s]' "$arg"; done
printf '\n'
awk 'BEGIN { for (name in ENVIRON) print "ENV " name }' | sort
case " $* " in
*" exit-seven "*) exit 7 ;;
*" term "*) kill -TERM $$ ;;
*" interrupt "*)
    trap 'printf "GOT_INT\n"; exit 9' INT
    printf 'READY_FOR_INT\n'
    sleep 60
    exit 3 ;;
*" wait "*)
    trap 'exit 41' TERM
    printf 'READY_FOR_SIGNAL\n'
    sleep 30
    exit 3 ;;
esac
exit 0
"#;

fn descriptor() -> String {
    format!(
        r#"schema = 1
id = "{PACKAGE}"
version = "1.0.0"
runtime_api = 1
requires = ["package-setup-v1"]

[runtime]
id = "{RUNTIME}"
name = "Setup fixture"
program = "/bin/sh"
args = []
detect_manifest = "detect.toml"
prompt_arg = true

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--session", "{{reference}}"]

[native_reference]
strategy = "assigned"
launch_args = ["--session-id", "{{reference}}"]
assign_fork = true

[native_reference.existence]
check = "none"

[setup.{SETUP}]
program = "bin/accounts.sh"
args = ["{FIXED_ARG}"]
description = "Fixture setup entry"
"#
    )
}

const DETECT_MANIFEST: &str = r#"[[rules]]
id = "idle_prompt"
state = "idle"
priority = 100
region = "whole_recent"
any = [{ contains = "ready" }]
"#;

impl Harness {
    /// Writes the fixture archive and returns it with its digest.
    fn setup_archive(&self) -> Built {
        let entries = [
            ArchiveEntry {
                path: "runtime.toml".to_owned(),
                contents: descriptor().into_bytes(),
                executable: false,
            },
            ArchiveEntry {
                path: "detect.toml".to_owned(),
                contents: DETECT_MANIFEST.as_bytes().to_vec(),
                executable: false,
            },
            ArchiveEntry {
                path: "bin/accounts.sh".to_owned(),
                contents: SETUP_SCRIPT.as_bytes().to_vec(),
                executable: true,
            },
        ];
        let bytes = build_archive(&entries, &Limits::DEFAULT).expect("the archive builds");
        let digest = read_archive(&bytes, &Limits::DEFAULT)
            .expect("the archive reads")
            .digest()
            .clone();
        let path = self.env.root().join("setup-fixture.tar.zst");
        fs::write(&path, bytes).expect("write the archive");
        Built { path, digest }
    }

    /// Installs the fixture enabled and selected through the CLI.
    async fn install_setup_package(&self) {
        let built = self.setup_archive();
        let (code, document) = self
            .json(&[
                "plugin",
                "install",
                path_str(&built.path),
                "--sha256",
                built.digest.as_str(),
                "--yes",
            ])
            .await;
        assert_eq!(code, 0, "{document}");
        assert_eq!(document["ok"]["status"], "installed", "{document}");
    }
}

/// Runs `pohunek` with the given arguments, a null stdin and the hermetic
/// environment plus `extra`.
async fn run_detached(harness: &Harness, arguments: &[&str], extra: &[(&str, &str)]) -> Output {
    let mut command = harness.env.tokio_command(bin_exe("pohunek"));
    command
        .args(arguments)
        .envs(extra.iter().copied())
        .stdin(Stdio::null());
    guard("the pohunek binary to finish", command.output())
        .await
        .expect("run the pohunek binary")
}

/// The session-leader wrapper the harness runs on the PTY.
///
/// `portable-pty` makes the spawned program the session leader with the
/// slave as its controlling terminal. Spawning the client there would make
/// the client's own exit the controlling-process exit, which on macOS (XNU
/// `proc_exit` of a session leader) sends SIGHUP, revokes the terminal and
/// flushes unread output before the reader thread can drain it. A master
/// `FIONREAD` cannot observe the drain either: on XNU it counts the replica
/// input queue, never the output queue.
/// The wrapper therefore runs the client in the foreground, records its
/// outcome in a file (atomically, via a temporary name and `os.replace`,
/// so a harness poll never sees an empty or partial file), and only then
/// waits for the harness release file
/// before reproducing that outcome: a normal exit code is re-exited, a
/// death by signal is re-raised by killing the wrapper itself with that
/// signal. A shell reports a signalled child only as `128 + n`, which is
/// indistinguishable from a normal exit with that code, so the harness
/// must not read the shell code alone. The wrapper is therefore a small
/// Python supervisor: it `waitpid`s the client directly, writes
/// `signal:<n>` for a signal death and the plain code otherwise (see
/// [`parse_recorded_status`]), waits for the release file, and then
/// either exits with the code or resets the signal to its default
/// disposition and kills itself with it. While it waits, unread output
/// stays queued on the master, readable by the reader thread. The
/// supervisor ignores SIGINT/SIGQUIT while the client runs, so terminal
/// interrupts reach the client and the setup program normally; the
/// wrapper itself survives them and still releases the slave last. It
/// also ignores SIGTERM while supervising: the harness signals the whole
/// process group to end the client, and the client resets SIGTERM to its
/// default disposition before `exec`. The release wait is bounded by the harness hang guard
/// (`HANG_GUARD.as_secs()`, passed as an argument) plus a margin, so a
/// harness that never releases fails in the wrapper instead of looping
/// forever, and never fires before the harness's own guard would.
const LEADER_WRAPPER: &str = r"#!/usr/bin/env python3
import os, signal, sys, time
status_file, release_file, release_timeout, client_pid_file = sys.argv[1], sys.argv[2], float(sys.argv[3]), sys.argv[4]
client_argv = sys.argv[5:]
signal.signal(signal.SIGINT, signal.SIG_IGN)
signal.signal(signal.SIGQUIT, signal.SIG_IGN)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
pid = os.fork()
if pid == 0:
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    signal.signal(signal.SIGQUIT, signal.SIG_DFL)
    signal.signal(signal.SIGTERM, signal.SIG_DFL)
    os.execv(client_argv[0], client_argv)
def write_atomically(path, text):
    tmp_path = path + '.tmp'
    with open(tmp_path, 'w') as handle:
        handle.write(text)
    os.replace(tmp_path, path)
write_atomically(client_pid_file, str(pid))
_, status = os.waitpid(pid, 0)
if os.WIFSIGNALED(status):
    outcome = ('signal', os.WTERMSIG(status)); recorded = 'signal:%d' % outcome[1]
else:
    outcome = ('exit', os.WEXITSTATUS(status)); recorded = str(outcome[1])
write_atomically(status_file, recorded)
deadline = time.monotonic() + release_timeout
while not os.path.exists(release_file):
    if time.monotonic() >= deadline:
        sys.stderr.write('release timeout\n'); sys.exit(124)
    time.sleep(0.05)
if outcome[0] == 'signal':
    signal.signal(outcome[1], signal.SIG_DFL)
    signal.signal(signal.SIGTERM, signal.SIG_DFL)
    os.kill(os.getpid(), outcome[1])
    sys.exit(128 + outcome[1])
sys.exit(outcome[1])
";

/// The outcome of the client as recorded by the wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientOutcome {
    /// The client exited with this code.
    Exit(u32),
    /// The client was ended by this signal number.
    Signal(i32),
}

/// The signal number behind the name `portable-pty` reports for a signal
/// death (`strsignal` text, or `Signal <n>` when the name is unknown).
/// This pairs with that naming: `portable-pty`'s `signal()` yields the
/// `strsignal` description on Unix, so the number is recovered by matching
/// the same text.
fn signal_number(name: &str) -> i32 {
    if let Some(number) = name.strip_prefix("Signal ") {
        return number.parse().expect("the reported signal number");
    }
    (1..=31)
        .find(|signal| {
            // SAFETY: `signal` is a valid signal number and `strsignal` returns
            // a static string or null for an unknown signal.
            let text = unsafe { libc::strsignal(*signal) };
            // SAFETY: `text` is non-null here and points to a static string.
            !text.is_null() && name == unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy()
        })
        .expect("the reported signal name is known")
}

/// Parses the outcome recorded by the wrapper: `signal:<n>` for a death by
/// signal, or the plain exit code otherwise.
///
/// # Panics
///
/// Panics when the recorded text is neither form.
fn parse_recorded_status(recorded: &str) -> ClientOutcome {
    let recorded = recorded.trim();
    if let Some(signal) = recorded.strip_prefix("signal:") {
        return ClientOutcome::Signal(
            signal
                .parse()
                .expect("the recorded client signal is a number"),
        );
    }
    ClientOutcome::Exit(
        recorded
            .parse()
            .expect("the recorded client status is a number"),
    )
}

/// Hang-guard margin the wrapper release wait gets beyond the harness guard,
/// in seconds: the wrapper must never fail before the harness guard would;
/// it only bounds a harness that dies without releasing.
const RELEASE_TIMEOUT_MARGIN_SECS: u64 = 5;

/// Whether unread output is still queued on the PTY master.
///
/// The master is readable while output is pending: on XNU the master
/// readiness path watches the replica output queue, and Linux reports the
/// master readable while output is pending, so `poll(POLLIN)` with a zero
/// timeout is the cross-platform drain signal. `FIONREAD` on a master is
/// not: it counts the input queue the master writes into, not the output the
/// replica produced. Returns `None` when the poll itself fails or reports
/// `POLLERR`/`POLLNVAL` in `revents` (with or without `POLLIN`), so the
/// caller can treat the drain as not yet observed rather than complete.
fn output_pending(fd: std::os::unix::io::RawFd) -> Option<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid one-element array and `fd` is the PTY master
    // the harness owns for the whole scenario, so it cannot close here.
    let result = unsafe { libc::poll(std::ptr::addr_of_mut!(pfd), 1, 0) };
    (result >= 0 && pfd.revents & (libc::POLLERR | libc::POLLNVAL) == 0)
        .then_some(result > 0 && pfd.revents & libc::POLLIN != 0)
}

/// Runs `pohunek` on a pseudo terminal, so stdin and stderr are terminals, and
/// returns the client outcome and the transcript with CRLF line endings folded.
fn run_on_terminal(harness: &Harness, arguments: &[&str]) -> (ClientOutcome, String) {
    run_on_terminal_action(harness, arguments, &TerminalAction::None)
}

/// What to do once the transcript holds `marker` while the client runs.
enum TerminalAction {
    /// Let the client finish on its own.
    None,
    /// Write these bytes to the terminal once `marker` appears.
    Type(Vec<u8>),
    /// Kill the client with `CLIENT_SIGNAL` once `marker` appears.
    SignalClient,
}

impl TerminalAction {
    /// The transcript marker that gates the action, if any.
    fn marker(&self) -> Option<&'static str> {
        match self {
            TerminalAction::None => None,
            TerminalAction::Type(_) => Some(INTERRUPT_READY),
            TerminalAction::SignalClient => Some(WAIT_READY),
        }
    }
}

/// Like [`run_on_terminal`]; with `action` set, performs it once the
/// transcript holds `marker`.
#[allow(
    clippy::too_many_lines,
    reason = "the harness owns the whole profile inline so the scenario reads as one sequence"
)]
fn run_on_terminal_action(
    harness: &Harness,
    arguments: &[&str],
    action: &TerminalAction,
) -> (ClientOutcome, String) {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: TERMINAL_ROWS,
            cols: TERMINAL_COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open a pty");
    let std_command = harness.env.command(bin_exe("pohunek"));
    let root = harness.env.root();
    let wrapper = root.join("plugin-run-leader.sh");
    let status_file = root.join("plugin-run-status.txt");
    let release_file = root.join("plugin-run-release.txt");
    let client_pid_file = root.join("plugin-run-client-pid.txt");
    for stale in [&status_file, &release_file, &client_pid_file] {
        let _removed = fs::remove_file(stale);
    }
    fs::write(&wrapper, LEADER_WRAPPER).expect("write the session-leader wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))
        .expect("make the session-leader wrapper executable");
    let mut command = CommandBuilder::new(&wrapper);
    command.arg(&status_file);
    command.arg(&release_file);
    command.arg((HANG_GUARD.as_secs() + RELEASE_TIMEOUT_MARGIN_SECS).to_string());
    command.arg(&client_pid_file);
    command.arg(std_command.get_program());
    command.env_clear();
    for (name, value) in std_command.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    for (name, value) in DECOY_ENV {
        command.env(name, value);
    }
    command.args(arguments);
    command.cwd(harness.env.cwd());
    // The wrapper is the session leader and controlling process; the
    // client runs in its foreground and exits without revoking the
    // terminal. The harness slave stays open until the drain below.
    let mut child = TerminalChild(pair.slave.spawn_command(command).expect("start pohunek"));
    let slave = pair.slave;
    let master_fd = pair.master.as_raw_fd().expect("pty master descriptor");
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let collected = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&collected);
    let transcript = thread::spawn(move || {
        let mut chunk = [0_u8; 4096];
        // The read fails with EIO once the child has closed the terminal.
        while let Ok(read) = reader.read(&mut chunk) {
            if read == 0 {
                break;
            }
            sink.lock()
                .expect("transcript lock")
                .extend_from_slice(&chunk[..read]);
        }
    });
    perform_terminal_action(action, &collected, pair.master.as_ref(), &client_pid_file);
    // The wrapper records the client's exit status before waiting for the
    // release: its presence is the client's exit, observed without the
    // client being the controlling process whose exit would revoke the
    // terminal. No new output can arrive after it, but output already
    // queued on the master is still unread.
    poll_until("the client to record its exit status", || {
        fs::read_to_string(&status_file).ok()
    });
    // Drain before releasing the wrapper: `poll` reports the master
    // readable while output is queued (the XNU master readiness path
    // watches the replica output queue), so "not readable" is the
    // happens-before edge that
    // makes the joined transcript final. Bounded by `HANG_GUARD` through
    // `poll_until`; a readiness signal, never a duration assertion.
    poll_until(
        "the pty reader to drain the output buffered at exit",
        || (output_pending(master_fd) == Some(false)).then_some(()),
    );
    // Release the wrapper: it reproduces the client's outcome, and only
    // now does the controlling process go away, with nothing left unread.
    fs::write(&release_file, "released").expect("release the session leader");
    let status = poll_until("the pohunek child to exit", || {
        child.0.try_wait().expect("poll pohunek")
    });
    // The wrapper reproduces the client's outcome, so the reaped status
    // and the recorded outcome must agree in kind, not only in number:
    // a signal death reaps as that signal, a normal exit as its code.
    // A `128 + n` normal exit must never be read back as a signal death.
    let recorded_text = fs::read_to_string(&status_file).expect("read the recorded client status");
    let recorded = parse_recorded_status(&recorded_text);
    let reaped = match status.signal() {
        Some(name) => ClientOutcome::Signal(signal_number(name)),
        None => ClientOutcome::Exit(status.exit_code()),
    };
    assert_eq!(
        reaped, recorded,
        "the wrapper must reproduce the client's outcome"
    );
    // Drop the harness slave before joining: the reader only ends on
    // EOF/EIO once the last slave descriptor is gone, and the wrapper has
    // already exited, so the harness slave is the last one. The drain
    // above guarantees nothing unread is left to lose at this close.
    drop(slave);
    transcript.join().expect("transcript thread");
    let output = collected.lock().expect("transcript lock").clone();
    let text = String::from_utf8_lossy(&output).replace("\r\n", "\n");
    (recorded, text)
}

/// Performs `action` once the transcript holds its marker: typing into the
/// terminal, or signalling the client's process group.
fn perform_terminal_action(
    action: &TerminalAction,
    collected: &Arc<Mutex<Vec<u8>>>,
    master: &(dyn portable_pty::MasterPty + Send),
    client_pid_file: &std::path::Path,
) {
    let Some(marker) = action.marker() else {
        return;
    };
    poll_until("the setup program to print its marker", || {
        let seen = collected.lock().expect("transcript lock");
        String::from_utf8_lossy(&seen)
            .contains(marker)
            .then_some(())
    });
    match action {
        TerminalAction::Type(bytes) => {
            let mut writer = master.take_writer().expect("pty writer");
            writer.write_all(bytes).expect("type into the terminal");
            writer.flush().expect("flush the terminal");
        }
        TerminalAction::SignalClient => {
            // The wrapper recorded the client's real pid (its own pid is
            // the wrapper's). Signal the whole process group: the client
            // and its setup program share it, so both end even if the
            // client dies without forwarding the signal. A group that no
            // longer exists means the client already ended on its own,
            // which the recorded outcome then reports honestly.
            let client_pid_text = poll_until("the wrapper to record the client pid", || {
                fs::read_to_string(client_pid_file).ok()
            });
            let pid: libc::pid_t = client_pid_text
                .trim()
                .parse()
                .expect("the recorded client pid");
            // SAFETY: `pid` was recorded by the wrapper moments ago. The
            // process group is read from that pid, not assumed:
            // `portable-pty` makes the wrapper a session leader, so the
            // client shares the wrapper's group, whose id is the
            // wrapper's pid, not the client's.
            let group = unsafe { libc::getpgid(pid) };
            assert!(
                group > 0,
                "the client process group: {}",
                std::io::Error::last_os_error()
            );
            // SAFETY: `group` names the live group recorded above;
            // signalling it delivers the signal to the client and its
            // setup program, which trap it and exit promptly.
            let sent = unsafe { libc::kill(-group, CLIENT_SIGNAL) };
            assert!(
                sent == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
                "kill the client process group: {}",
                std::io::Error::last_os_error()
            );
        }
        TerminalAction::None => unreachable!("the marker requires an action"),
    }
}

/// The environment names the setup program reported, one per `ENV ` line.
fn reported_names(transcript: &str) -> Vec<&str> {
    transcript
        .lines()
        .filter_map(|line| line.strip_prefix("ENV "))
        .collect()
}

#[tokio::test]
async fn refused_inside_a_session_before_anything_runs() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let output = run_detached(
        &harness,
        &["plugin", "run", PACKAGE, SETUP],
        &[("POHUNEK_SESSION_ID", "session-under-test")],
    )
    .await;
    assert_eq!(output.status.code(), Some(FAILURE_STATUS));
    assert!(stdout_text(&output).is_empty());
    assert!(stderr_text(&output).contains("inside a pohunek session"));
}

#[tokio::test]
async fn refused_without_a_terminal() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let output = run_detached(&harness, &["plugin", "run", PACKAGE, SETUP], &[]).await;
    assert_eq!(output.status.code(), Some(FAILURE_STATUS));
    assert!(stdout_text(&output).is_empty());
    assert!(stderr_text(&output).contains("needs a terminal on stdin and stderr"));
}

#[tokio::test]
async fn remote_host_is_refused() {
    let harness = Harness::start().await;
    let output = run_detached(
        &harness,
        &["--host", "peer.example", "plugin", "run", PACKAGE, SETUP],
        &[],
    )
    .await;
    assert_eq!(output.status.code(), Some(FAILURE_STATUS));
    assert!(stdout_text(&output).is_empty());
    assert!(stderr_text(&output).contains("this machine only"));
}

#[tokio::test]
async fn owner_arguments_out_of_bounds_are_usage_errors() {
    let harness = Harness::start().await;
    let too_many: Vec<String> = (0..17).map(|index| format!("a{index}")).collect();
    let too_long = "x".repeat(257);
    // A control character in an argument may carry a pasted secret; the
    // message names the position only.
    let secret_like = "pre\u{1b}[31mSECRETVALUE";
    let cases: [(Vec<&str>, &str); 3] = [
        (
            too_many.iter().map(String::as_str).collect(),
            "more than 16 arguments",
        ),
        (
            vec![too_long.as_str()],
            "argument 1 is longer than 256 bytes",
        ),
        (
            vec!["ok", secret_like],
            "argument 2 contains a control character",
        ),
    ];
    for (owner_args, expected) in cases {
        let mut arguments = vec!["plugin", "run", PACKAGE, SETUP];
        arguments.extend(owner_args);
        let output = run_detached(&harness, &arguments, &[]).await;
        assert_eq!(output.status.code(), Some(USAGE_STATUS), "{arguments:?}");
        let stderr = stderr_text(&output);
        assert!(stderr.contains(expected), "{stderr}");
        assert!(!stderr.contains("SECRETVALUE"), "{stderr}");
    }
}

#[tokio::test]
async fn invalid_setup_name_is_a_usage_error() {
    let harness = Harness::start().await;
    let output = run_detached(&harness, &["plugin", "run", PACKAGE, "Not A Name"], &[]).await;
    assert_eq!(output.status.code(), Some(USAGE_STATUS));
    assert!(stderr_text(&output).contains("setup name is not valid"));
}

#[tokio::test]
async fn profile_program_must_be_absolute() {
    let harness = Harness::start().await;
    let output = run_detached(
        &harness,
        &[
            "plugin",
            "profile",
            "create",
            "claude-acct",
            "--base",
            "claude",
            "--program",
            "relative/wrapper.sh",
        ],
        &[],
    )
    .await;
    assert_eq!(output.status.code(), Some(USAGE_STATUS));
    assert!(stderr_text(&output).contains("expected an absolute path"));
}

#[tokio::test]
async fn runs_the_program_with_allowlisted_environment_and_owner_arguments() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let (outcome, transcript) = run_on_terminal(
        &harness,
        &["plugin", "run", PACKAGE, SETUP, "add", "work", "--login"],
    );
    assert_eq!(outcome, ClientOutcome::Exit(0), "{transcript}");
    assert!(
        transcript.contains("ARGS [--fixed] [add] [work] [--login]"),
        "{transcript}"
    );

    let names = reported_names(&transcript);
    for name in SETUP_ENV {
        assert!(names.contains(&name), "{name} missing: {names:?}");
    }
    for name in &names {
        assert!(
            !name.starts_with("POHUNEK_") || SETUP_ENV.contains(name),
            "{name} must not reach the setup program"
        );
    }
    assert!(!names.contains(&DECOY_ENV[0].0), "{names:?}");
    assert!(!names.contains(&DECOY_ENV[1].0), "{names:?}");
    // Nested `pohunek` calls find the same daemon through the runtime directory
    // the CLI resolved, so it must be passed on.
    assert!(names.contains(&"XDG_RUNTIME_DIR"), "{names:?}");
}

#[tokio::test]
async fn runtime_id_alias_resolves_to_the_same_package() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let (outcome, transcript) = run_on_terminal(&harness, &["plugin", "run", RUNTIME, SETUP]);
    assert_eq!(outcome, ClientOutcome::Exit(0), "{transcript}");
    assert!(transcript.contains("ARGS [--fixed]"), "{transcript}");
}

#[test]
fn recorded_status_parsing_distinguishes_signal_death_from_exit_code() {
    assert_eq!(
        parse_recorded_status("signal:15"),
        ClientOutcome::Signal(15)
    );
    assert_eq!(parse_recorded_status("143"), ClientOutcome::Exit(143));
    assert_eq!(
        parse_recorded_status("7\n"),
        ClientOutcome::Exit(EXIT_STATUS_CODE)
    );
}

#[tokio::test]
async fn propagates_the_program_exit_status() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let (outcome, transcript) =
        run_on_terminal(&harness, &["plugin", "run", PACKAGE, SETUP, EXIT_ARG]);
    assert_eq!(
        outcome,
        ClientOutcome::Exit(EXIT_STATUS_CODE),
        "{transcript}"
    );
}

#[tokio::test]
async fn reports_a_signalled_program_as_128_plus_signal() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let (outcome, transcript) =
        run_on_terminal(&harness, &["plugin", "run", PACKAGE, SETUP, SIGNAL_ARG]);
    // The setup program dies by SIGTERM; the client maps that to its own
    // normal exit `128 + 15`, which must not be read back as a signal
    // death of the client.
    assert_eq!(outcome, ClientOutcome::Exit(SIGTERM_STATUS), "{transcript}");
}

#[tokio::test]
async fn an_interrupt_reaches_the_program_and_the_command_ends_with_its_status() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let (outcome, transcript) = run_on_terminal_action(
        &harness,
        &["plugin", "run", PACKAGE, SETUP, INTERRUPT_ARG],
        &TerminalAction::Type(CTRL_C.to_vec()),
    );
    assert_eq!(
        outcome,
        ClientOutcome::Exit(INTERRUPT_STATUS),
        "{transcript}"
    );
    assert!(transcript.contains("GOT_INT"), "{transcript}");
}

#[tokio::test]
async fn a_signalled_client_is_reported_as_signal_death() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let (outcome, transcript) = run_on_terminal_action(
        &harness,
        &["plugin", "run", PACKAGE, SETUP, WAIT_ARG],
        &TerminalAction::SignalClient,
    );
    assert_eq!(
        outcome,
        ClientOutcome::Signal(CLIENT_SIGNAL),
        "{transcript}"
    );
}

#[tokio::test]
async fn undeclared_setup_entry_is_refused_by_the_daemon() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let (outcome, transcript) = run_on_terminal(&harness, &["plugin", "run", PACKAGE, "missing"]);
    assert_ne!(outcome, ClientOutcome::Exit(0), "{transcript}");
    assert!(
        transcript.contains("declares no such setup entry"),
        "{transcript}"
    );
    assert!(!transcript.contains("ARGS"), "{transcript}");
}

#[tokio::test]
async fn inspect_and_install_review_list_the_setup_entries() {
    let harness = Harness::start().await;
    harness.install_setup_package().await;
    let output = run_detached(&harness, &["plugin", "inspect", PACKAGE], &[]).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr_text(&output));
    let text = stdout_text(&output);
    assert!(text.contains("Setup:       accounts"), "{text}");
    assert!(text.contains("\"bin/accounts.sh\""), "{text}");
    assert!(text.contains("[\"--fixed\"]"), "{text}");

    let (code, document) = harness.json(&["plugin", "inspect", PACKAGE]).await;
    assert_eq!(code, 0, "{document}");
    let entries: &Value = &document["ok"]["setup"];
    assert_eq!(entries[0]["name"], SETUP, "{document}");
    assert_eq!(entries[0]["program"], "bin/accounts.sh", "{document}");
}
