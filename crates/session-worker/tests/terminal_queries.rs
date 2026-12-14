//! The worker answers the basic terminal queries of its PTY child while no
//! client is attached, and none while one is (issue #2535). Probe replies
//! and basic-query replies are written in stream order, so a program that
//! asks both in one burst reads the answers in the order it asked.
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
use pohunek_test_support::wait;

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
/// The worker's OSC 7501 probe reply, `ESC ] 7501 ; ? ESC \`, as hex.
const PROBE_HEX: &str = "1b5d373530313b3f1b5c";
/// Byte length of the probe reply.
const PROBE_BYTES: usize = 10;
/// The three queries a program asks its terminal, in one line.
const QUERIES: &str = r"\033[c\033[5n\033[6n";
/// The probe a program-status program sends, followed by DA1 in the same
/// burst — the order pi 1.4.0 sends at startup. The string is a `printf`
/// format: `\\` is the backslash of the probe's ST terminator.
const PROBE_THEN_QUERY: &str = r"\033]7501;?\033\\\033[c";
/// DA1 followed by the probe in one burst — the reverse request order.
const QUERY_THEN_PROBE: &str = r"\033[c\033]7501;?\033\\";
/// The probe, DSR 5 and DA1 in one burst, in that order.
const PROBE_STATUS_THEN_QUERY: &str = r"\033]7501;?\033\\\033[5n\033[c";

fn spawn(script: &str, cwd: &Path, answers_probe: bool) -> PtyOwner {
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
        answers_probe,
        &[],
    )
    .expect("spawn PTY")
}

/// Waits until the retained and live output contains `needle`.
async fn output_until(pty: &PtyOwner, needle: &str) -> String {
    let mut subscriber = pty.subscribe_output(None).expect("subscribe to output");
    let mut collected = Vec::new();
    wait::guard(&format!("output to contain {needle:?}"), async {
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
    .await;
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
/// Reads byte by byte: one `read()` can return every reply the worker wrote in
/// one burst, and an `head -c N` on such a buffered read takes bytes that the
/// following dump still waits for, which never returns on BSD `head`.
fn read_dump(number: usize, count: usize) -> String {
    format!(
        "printf 'DUMP{number}:'; dd bs=1 count={count} 2>/dev/null | od -An -v -tx1 | tr -d ' \\n'; printf ':END{number}\\n'; "
    )
}

/// Shell fragment that dumps input as hex until the sentinel byte `S`
/// (0x53) the test writes, printed as `DUMP<n>:<hex>:END<n>`.
///
/// `dd bs=1 count=1` reads exactly one byte, while `head -c 1` is not
/// portable: the BSD `head` on macOS reads a whole block and drops every byte
/// it was not asked for, so the dump loses the bytes behind the first one and
/// the sentinel never arrives (issues #2639, #2694). Plain `dd` runs in the
/// shell's own process group and can read the PTY; `timeout` would move it to
/// a background group and SIGTTIN would stop it before it reads anything,
/// making the dump vacuously empty.
fn dump_until_sentinel(number: usize) -> String {
    format!(
        "printf 'DUMP{number}:'; dump=''; while :; do \
         b=$(dd bs=1 count=1 2>/dev/null | od -An -v -tx1 | tr -d ' \\n'); \
         [ -z \"$b\" ] && break; [ \"$b\" = \"53\" ] && break; dump=\"$dump$b\"; done; \
         printf '%s:END{number}\\n' \"$dump\"; "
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
    let pty = spawn(&script, cwd.path(), false);

    let output = output_until(&pty, ":END3").await;

    assert_eq!(dump(&output, 1), ATTRIBUTES_HEX, "the DA1 reply");
    assert_eq!(dump(&output, 2), STATUS_HEX, "the DSR 5 reply");
    // The three queries are non-printing control sequences, so the tracked
    // cursor never left the home position, which is CPR 1;1 — the answer a
    // real terminal gives from the same position.
    assert_eq!(dump(&output, 3), "1b5b313b3152", "the CPR reply");
}

#[tokio::test]
async fn da1_with_the_default_parameter_is_answered_too() {
    let cwd = tempdir().expect("temp dir");
    let script = format!(
        "stty raw -echo; printf '\\033[0c'; {}",
        read_dump(1, ATTRIBUTES_BYTES)
    );
    let pty = spawn(&script, cwd.path(), false);

    let output = output_until(&pty, ":END1").await;

    assert_eq!(dump(&output, 1), ATTRIBUTES_HEX, "the DA1(0) reply");
}

#[tokio::test]
async fn a_query_split_across_two_writes_is_answered_once() {
    let cwd = tempdir().expect("temp dir");
    // The second half of the query is printed only after one input byte the
    // test writes once it has seen the first half, so the split is real. The
    // program then reads exactly the six reply bytes, prints them, and reads
    // one further byte, which must be the sentinel the test sends — a
    // duplicate reply would be read instead of it.
    let script = format!(
        "stty raw -echo; printf '\\033['; dd bs=1 count=1 2>/dev/null >/dev/null; printf 'c'; \
         printf 'DUMP1:'; dd bs=1 count={ATTRIBUTES_BYTES} 2>/dev/null | od -An -v -tx1 | tr -d ' \\n'; \
         printf ':GOT'; dd bs=1 count=1 2>/dev/null | od -An -v -tx1 | tr -d ' \\n'; printf ':END1\\n'",
    );
    let pty = spawn(&script, cwd.path(), false);

    output_until(&pty, "\u{1b}[").await;
    write_stream(&pty, b"g").await;
    output_until(&pty, ":GOT").await;
    write_stream(&pty, b"S").await;
    let output = output_until(&pty, ":END1").await;

    let reply = output
        .split("DUMP1:")
        .nth(1)
        .and_then(|rest| rest.split(":GOT").next())
        .expect("the reply dump");
    assert_eq!(
        reply, ATTRIBUTES_HEX,
        "one DA1 reply for the split query: {output:?}"
    );
    let after = output.split(":GOT").nth(1).expect("the GOT marker");
    assert!(
        after.starts_with("53:END1"),
        "the byte after the reply is the sentinel, not a duplicate reply: {output:?}"
    );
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
    let pty = spawn(&script, cwd.path(), false);

    let output = output_until(&pty, ":END1").await;

    assert_eq!(dump(&output, 1), "1b5b323b3652", "the CPR reply of 2;6");
}

#[tokio::test]
async fn a_probe_and_a_da1_in_one_burst_are_answered_in_stream_order() {
    let cwd = tempdir().expect("temp dir");
    // The probe the program-status programs send, immediately followed by
    // DA1 in the same write: the probe reply must reach the program first.
    // pi 1.4.0 never announces its program status when the DA1 reply
    // overtakes the probe reply, so the order is the contract.
    let script = format!(
        "stty raw -echo; printf '{PROBE_THEN_QUERY}'; {}",
        read_dump(1, PROBE_BYTES + ATTRIBUTES_BYTES),
    );
    let pty = spawn(&script, cwd.path(), true);

    let output = output_until(&pty, ":END1").await;

    assert_eq!(
        dump(&output, 1),
        format!("{PROBE_HEX}{ATTRIBUTES_HEX}"),
        "the probe reply is written before the DA1 reply"
    );
}

#[tokio::test]
async fn a_da1_then_a_probe_in_one_burst_are_answered_in_request_order() {
    let cwd = tempdir().expect("temp dir");
    // The reverse request order must come out reversed too: the worker
    // preserves request order, it does not always put the probe first.
    let script = format!(
        "stty raw -echo; printf '{QUERY_THEN_PROBE}'; {}",
        read_dump(1, ATTRIBUTES_BYTES + PROBE_BYTES),
    );
    let pty = spawn(&script, cwd.path(), true);

    let output = output_until(&pty, ":END1").await;

    assert_eq!(
        dump(&output, 1),
        format!("{ATTRIBUTES_HEX}{PROBE_HEX}"),
        "the DA1 reply is written before the probe reply"
    );
}

#[tokio::test]
async fn a_probe_a_status_and_a_da1_in_one_burst_are_answered_in_request_order() {
    let cwd = tempdir().expect("temp dir");
    let script = format!(
        "stty raw -echo; printf '{PROBE_STATUS_THEN_QUERY}'; {}",
        read_dump(1, PROBE_BYTES + STATUS_BYTES + ATTRIBUTES_BYTES),
    );
    let pty = spawn(&script, cwd.path(), true);

    let output = output_until(&pty, ":END1").await;

    assert_eq!(
        dump(&output, 1),
        format!("{PROBE_HEX}{STATUS_HEX}{ATTRIBUTES_HEX}"),
        "probe, DSR 5 and DA1 replies in the order the program asked"
    );
}

#[tokio::test]
async fn no_query_is_answered_while_a_client_is_attached() {
    let cwd = tempdir().expect("temp dir");
    // The queries are printed only after one input byte the test writes once
    // the guard is raised, so the scenario cannot race its own guard. The
    // dump ends at the sentinel byte the test writes after the queries are
    // out; a worker reply would land in it.
    let script = format!(
        "stty raw -echo; printf READY; dd bs=1 count=1 2>/dev/null >/dev/null; printf '{QUERIES}'; {}",
        dump_until_sentinel(1),
    );
    let pty = spawn(&script, cwd.path(), false);
    // The guard is the attached client: no reply may be queued for the
    // queries the program prints while it is held.
    let _attached = AttachStreamGuard::raise(pty.attached_streams(), true);

    output_until(&pty, "READY").await;
    write_stream(&pty, b"g").await;
    output_until(&pty, "DUMP1:").await;
    write_stream(&pty, b"S").await;
    let output = output_until(&pty, ":END1").await;

    assert_eq!(
        dump(&output, 1),
        "",
        "the worker writes no reply while a client is attached: {output:?}"
    );
    assert_eq!(pty.withheld_query_replies(), 0);
}

#[tokio::test]
async fn queries_are_answered_again_once_the_last_client_detaches() {
    let cwd = tempdir().expect("temp dir");
    let script = format!(
        "stty raw -echo; printf READY; dd bs=1 count=1 2>/dev/null >/dev/null; printf '{QUERIES}'; {}",
        read_dump(1, ATTRIBUTES_BYTES),
    );
    let pty = spawn(&script, cwd.path(), false);
    let attached = AttachStreamGuard::raise(pty.attached_streams(), true);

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
