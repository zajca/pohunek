//! `pohunek attach` reports itself through OSC 7577 to a terminal that
//! implements the Program Resume Protocol (issue #2541, spec rev 0.5).
//!
//! The client runs on a real pseudo terminal, because the report goes to the
//! terminal and a pipe is not one. The expected mac of every report is
//! recomputed here from the specification's formula (plain SHA-256 of the
//! body, one `:`, the token) with the token of the spec's examples, so the
//! expectations do not come from the code under test. What this environment
//! cannot do is confirm that a real terminal accepts the report and resumes
//! it: no installed terminal implements the protocol yet, so the
//! terminal-side behaviour stays unverified (see the issue).

#![cfg(unix)]

// Rust guideline compliant 2026-11-29

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use pohunek_test_support::wait::{guard, wait_until};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use sha2::{Digest, Sha256};

#[path = "support/plugin_harness.rs"]
mod plugin_harness;

use plugin_harness::Harness;

/// The token of the specification's examples; 22 characters of the token
/// alphabet, so the attach accepts it as shaped.
const TOKEN: &str = "dummy-token-replace-me";
/// A token of the wrong shape: too short for the rule, so the attach
/// accepts no report from it.
const UNSHAPED_TOKEN: &str = "short";
/// The environment variable a protocol terminal sets.
const TOKEN_VARIABLE: &str = "OSC7577_TOKEN";
/// The opener of a report, through the command number.
const REPORT_OPEN: &[u8] = b"\x1b]7577;";
/// The string terminator of a report.
const REPORT_ST: &[u8] = b"\x1b\\";
/// Detach shortcut byte of the attach client.
const DETACH_BYTE: u8 = 0x1d;
/// Output the shell produces once the session is up.
const READY_COMMAND_SUFFIX: &str = "echo ready-$((6*7))";
/// The marker the shell prints for `READY_COMMAND_SUFFIX`.
const READY_MARKER: &[u8] = b"ready-42";

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn session(harness: &Harness) -> String {
    let (code, created) = harness
        .json(&["session", "new", "--agent", "shell", "--name", "resume"])
        .await;
    assert_eq!(code, 0, "{created}");
    created["ok"]["session"]["id"]
        .as_str()
        .or_else(|| created["ok"]["id"].as_str())
        .expect("created session id")
        .to_owned()
}

/// One attached client on its own pseudo terminal.
struct Attached {
    seen: Arc<Mutex<Vec<u8>>>,
    transcript: std::thread::JoinHandle<()>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

impl Attached {
    /// Starts `pohunek attach <id>` on a pseudo terminal with `token_env`
    /// (`Some` to act as a protocol terminal, `None` for a plain one).
    fn start(harness: &Harness, id: &str, token_env: Option<(&str, &str)>) -> Self {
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
        let mut command = CommandBuilder::new(std_command.get_program());
        command.env_clear();
        for (name, value) in std_command.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        if let Some((name, value)) = token_env {
            command.env(name, value);
        }
        command.args(["attach", id]);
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

    /// Types the detach shortcut and returns the ended transcript.
    async fn detach(mut self) -> Vec<u8> {
        self.writer
            .write_all(&[DETACH_BYTE])
            .expect("type the detach");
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
        let ended = self.seen.lock().expect("transcript lock").clone();
        ended
    }
}

/// The one report in `transcript` that starts at or after `from`.
fn report(transcript: &[u8], from: usize) -> (String, usize) {
    let start =
        find(&transcript[from..], REPORT_OPEN).expect("the report is in the transcript") + from;
    let open_end = start + REPORT_OPEN.len();
    let mac_key =
        find(&transcript[open_end..], b":mac=").expect("the report ends with a mac") + open_end;
    let st =
        find(&transcript[mac_key + 5..], REPORT_ST).expect("the report ends with ST") + mac_key + 5;
    let body =
        String::from_utf8(transcript[open_end..mac_key].to_vec()).expect("the report body is text");
    (body, st)
}

/// Asserts the mac of `body` is the one the specification prescribes.
fn assert_mac(transcript: &[u8], from: usize, body: &str, expected_end: usize) {
    let mac_start = find(&transcript[from..], b":mac=").expect("the mac key") + from + 5;
    let recorded = &transcript[mac_start..expected_end];
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update(b":");
    hasher.update(TOKEN.as_bytes());
    let expected: Vec<u8> = hasher
        .finalize()
        .iter()
        .flat_map(|byte| format!("{byte:02x}").into_bytes())
        .collect();
    assert_eq!(recorded, expected, "the mac of {body}");
}

#[tokio::test]
async fn the_attach_reports_itself_and_clears_on_a_purposeful_detach() {
    let harness = Harness::start().await;
    let id = session(&harness).await;
    let (code, sent) = harness
        .json(&["session", "input", &id, READY_COMMAND_SUFFIX])
        .await;
    assert_eq!(code, 0, "{sent}");
    let attached = Attached::start(&harness, &id, Some((TOKEN_VARIABLE, TOKEN)));

    attached
        .read_until("the report to arrive", REPORT_OPEN)
        .await;
    // The report is sent before the repaint is streamed, so the screen
    // marker can still be in flight when the report has arrived.
    attached
        .read_until("the repaint to show the screen", READY_MARKER)
        .await;
    let snapshot = attached.snapshot();
    let (body, report_end) = report(&snapshot, 0);

    // The body is exactly pid, time and argv, in the protocol's shape, and
    // the report precedes every session byte.
    assert!(body.starts_with("pid="), "{body:?}");
    let pid: u32 = body[4..]
        .split(':')
        .next()
        .expect("the pid pair")
        .parse()
        .expect("the pid is a number");
    assert!(pid > 0, "{body:?}");
    let time_at = body.find(":time=").expect("the time pair") + 6;
    let time: u64 = body[time_at..]
        .split(':')
        .next()
        .expect("the time pair")
        .parse()
        .expect("the time is a number");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock")
        .as_secs();
    assert!(
        time.abs_diff(now) < 120,
        "the report time {time} is the current clock ({now})"
    );
    let argv_at = body.find(":argv=").expect("the argv pair") + 6;
    let argv = body[argv_at..].to_owned();
    let decoded: Vec<String> = argv
        .split(',')
        .map(|argument| {
            String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(argument)
                    .expect("each argv element is base64"),
            )
            .expect("each argv element is text")
        })
        .collect();
    assert_eq!(
        decoded,
        vec![
            pohunek_test_support::bin_exe("pohunek")
                .to_string_lossy()
                .into_owned(),
            "attach".to_owned(),
            id.clone(),
        ],
        "{body:?}"
    );
    assert_mac(&snapshot, 0, &body, report_end);
    assert!(
        report_end < find(&snapshot, READY_MARKER).expect("the marker"),
        "the report is sent before the first session byte"
    );

    let ended = attached.detach().await;
    let (clear_body, clear_end) = report(&ended, report_end);
    assert!(clear_body.contains(":clear=1"), "{clear_body:?}");
    assert!(
        clear_body.contains(&format!("pid={pid}:")),
        "{clear_body:?}"
    );
    assert_mac(&ended, report_end, &clear_body, clear_end);

    harness.stop().await;
}

#[tokio::test]
async fn an_attach_without_a_token_reports_nothing() {
    let harness = Harness::start().await;
    let id = session(&harness).await;
    let (code, sent) = harness
        .json(&["session", "input", &id, READY_COMMAND_SUFFIX])
        .await;
    assert_eq!(code, 0, "{sent}");
    let attached = Attached::start(&harness, &id, None);

    // The session is painted: the attach is up and has decided not to report.
    attached
        .read_until("the repaint to show the screen", READY_MARKER)
        .await;
    let ended = attached.detach().await;

    assert_eq!(
        find(&ended, REPORT_OPEN),
        None,
        "no report without a token: {ended:?}"
    );

    harness.stop().await;
}

#[tokio::test]
async fn an_attach_with_an_unshaped_token_reports_nothing() {
    let harness = Harness::start().await;
    let id = session(&harness).await;
    let (code, sent) = harness
        .json(&["session", "input", &id, READY_COMMAND_SUFFIX])
        .await;
    assert_eq!(code, 0, "{sent}");
    let attached = Attached::start(&harness, &id, Some((TOKEN_VARIABLE, UNSHAPED_TOKEN)));

    attached
        .read_until("the repaint to show the screen", READY_MARKER)
        .await;
    let ended = attached.detach().await;

    assert_eq!(
        find(&ended, REPORT_OPEN),
        None,
        "no report from an unshaped token: {ended:?}"
    );

    harness.stop().await;
}
