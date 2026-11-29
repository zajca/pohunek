//! The worker answers the basic terminal queries of its PTY child while no
//! client is attached, and none while one is (issue #2535).
//!
//! Each scenario runs a real shell on a real PTY. The shell switches the
//! terminal to raw mode, prints the queries (`CSI c`, `CSI 5 n`, `CSI 6 n`)
//! and dumps the bytes that arrive on its standard input as hex, so the
//! scenario sees exactly what the worker wrote to the program.

// Rust guideline compliant 2026-11-29

use std::path::Path;
use std::time::Duration;

use pohunek_session_worker::{
    AttachStreamGuard, Command, InputFragment, OutputEvent, PtyOwner, WorkerConfig,
};
use pohunek_test_support::tempdir;

/// Upper bound for any single wait on child output.
const OUTPUT_WAIT: Duration = Duration::from_secs(10);

/// The worker's DA1 reply, `CSI ?62 c`, as hex.
const ATTRIBUTES_HEX: &str = "1b5b3f363263";
/// Byte length of the DA1 reply.
const ATTRIBUTES_BYTES: usize = 6;
/// The worker's DSR 5 reply, `CSI 0 n`, as hex.
const STATUS_HEX: &str = "1b5b306e";
/// Byte length of the status reply.
const STATUS_BYTES: usize = 4;
/// Byte length of a cursor reply, `CSI <row> ; <col> R`.
const CURSOR_BYTES: usize = 6;
/// The three queries a program asks its terminal, in one line.
const QUERIES: &str = r"\033[c\033[5n\033[6n";

fn spawn(script: &str, cwd: &Path) -> PtyOwner {
    let config = WorkerConfig::new();
    PtyOwner::spawn(
        Command {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            env: vec![("PATH".to_owned(), "/usr/bin:/bin".to_owned())],
            cwd: cwd.to_path_buf(),
            cols: 80,
            rows: 24,
        },
        config.history_bytes,
        config.subscriber_bytes,
        config.input_dedup_entries,
        Some(Duration::from_secs(20)),
        false,
        &[],
    )
    .expect("spawn PTY")
}

/// Waits until the retained and live output contains `needle`.
async fn output_until(pty: &PtyOwner, needle: &str) -> String {
    let mut subscriber = pty.subscribe_output(None).expect("subscribe to output");
    let mut collected = Vec::new();
    tokio::time::timeout(OUTPUT_WAIT, async {
        while !String::from_utf8_lossy(&collected).contains(needle) {
            match subscriber.recv().await {
                Some(OutputEvent::Replay(chunk) | OutputEvent::Output(chunk)) => {
                    collected.extend(chunk.bytes.iter().copied());
                }
                Some(_) => {}
                None => break,
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for {needle:?}; collected: {:?}",
            String::from_utf8_lossy(&collected)
        )
    });
    String::from_utf8_lossy(&collected).into_owned()
}

/// The hex the shell dumped between `DUMP<n>:` and `:END<n>`.
fn dump(output: &str, number: usize) -> String {
    let start = format!("DUMP{number}:");
    let from = output.find(&start).expect("dump start") + start.len();
    let end = output[from..]
        .find(&format!(":END{number}"))
        .expect("dump end");
    output[from..from + end].to_owned()
}

/// Shell fragment that reads `count` bytes and prints them as `DUMP<n>:<hex>:END<n>`.
fn read_dump(number: usize, count: usize) -> String {
    format!(
        "printf 'DUMP{number}:'; head -c {count} | od -An -v -tx1 | tr -d ' \\n'; printf ':END{number}\\n'; "
    )
}

async fn write_stream(pty: &PtyOwner, bytes: &[u8]) {
    pty.input()
        .execute_stream(vec![InputFragment {
            bytes: bytes.to_vec(),
            delay_after: Duration::ZERO,
        }])
        .await
        .expect("write attach-style input");
}

#[tokio::test]
async fn the_three_basic_queries_are_answered_once_each_while_detached() {
    let cwd = tempdir().expect("temp dir");
    let script = format!(
        "stty raw -echo; printf '{QUERIES}'; {} {} {}",
        read_dump(1, ATTRIBUTES_BYTES),
        read_dump(2, STATUS_BYTES),
        read_dump(3, CURSOR_BYTES),
    );
    let pty = spawn(&script, cwd.path());

    let output = output_until(&pty, ":END3").await;

    assert_eq!(dump(&output, 1), ATTRIBUTES_HEX, "the DA1 reply");
    assert_eq!(dump(&output, 2), STATUS_HEX, "the DSR 5 reply");
    // The three queries are non-printing control sequences, so the tracked
    // cursor never left the home position, which is CPR 1;1 — the answer a
    // real terminal gives from the same position.
    assert_eq!(dump(&output, 3), "1b5b313b3152", "the CPR reply");
}

#[tokio::test]
async fn a_cursor_query_is_answered_from_the_tracked_cursor() {
    let cwd = tempdir().expect("temp dir");
    // The program moves the cursor to 2;5, prints one character (now at
    // 2;6, one based) and asks for the position.
    let script = format!(
        "stty raw -echo; printf '\\033[2;5Hx\\033[6n'; {}",
        read_dump(1, CURSOR_BYTES),
    );
    let pty = spawn(&script, cwd.path());

    let output = output_until(&pty, ":END1").await;

    assert_eq!(dump(&output, 1), "1b5b323b3652", "the CPR reply of 2;6");
}

#[tokio::test]
async fn no_query_is_answered_while_a_client_is_attached() {
    let cwd = tempdir().expect("temp dir");
    // Cooked mode: the line the shell reads is whatever reached its input
    // before the newline of the sentinel, so a stray reply would corrupt it.
    let script = format!(
        "stty -echo; printf '{QUERIES}'; printf READY; IFS= read -r line; \
         printf 'LINE:%s:ENDLINE' \"$line\""
    );
    let pty = spawn(&script, cwd.path());
    // The guard is the attached client: no reply may be queued for the
    // queries the program prints while it is held.
    let _attached = AttachStreamGuard::raise(pty.attached_streams());

    output_until(&pty, "READY").await;
    write_stream(&pty, b"SENTINEL\n").await;
    let output = output_until(&pty, ":ENDLINE").await;

    assert!(
        output.contains("LINE:SENTINEL:ENDLINE"),
        "the worker answers nothing while a client is attached: {output:?}"
    );
    assert_eq!(pty.withheld_query_replies(), 0);
}

#[tokio::test]
async fn queries_are_answered_again_once_the_last_client_detaches() {
    let cwd = tempdir().expect("temp dir");
    let script = format!(
        "stty raw -echo; printf READY; head -c 1 >/dev/null; printf '{QUERIES}'; {}",
        read_dump(1, ATTRIBUTES_BYTES),
    );
    let pty = spawn(&script, cwd.path());
    let attached = AttachStreamGuard::raise(pty.attached_streams());

    output_until(&pty, "READY").await;
    drop(attached);
    write_stream(&pty, b"g").await;
    let output = output_until(&pty, ":END1").await;

    assert_eq!(
        dump(&output, 1),
        ATTRIBUTES_HEX,
        "the query the program asked after the detach is answered"
    );
}
