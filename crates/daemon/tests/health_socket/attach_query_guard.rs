//! The worker answers the basic terminal queries only while no owner stream
//! is attached - through the real attach path (issue #2535, review finding
//! `attach-wiring-unproven` of #2622).
//!
//! Both scenarios run the same program shape: raw mode, one gate byte, then
//! DA1/DSR 5/CPR, then a dump of what reaches the input as hex. While an
//! owner holds an attach stream, the worker must write no reply: the dump
//! ends at the sentinel byte the test writes and stays empty, while the
//! client sees the queries pass through. Without an attach the worker owes
//! exactly 17 reply bytes (DA1 6 + DSR 5 4 + CPR 7), which the program reads
//! by count, bounded by the test's `HANG_GUARD`.
//!
//! The attached scenario fails when the server's `attach_stream_guard()`
//! call is deleted: the worker then answers while the client is attached and
//! the dump carries the reply hex.
//!
//! The role scenarios drive the same program over two query cycles and pin
//! that the worker's view of the role follows the live one: the role the
//! worker got at open is the mint-time decision, so a `take` or a grace lapse
//! between mint and redeem, and a `take` during the stream, must reach the
//! worker as an ownership frame (review round 4, `worker-role-stale-at-open`
//! and `role-flip-unproven`).

// Rust guideline compliant 2026-11-30

use super::attach_stream_id::{client_entry_by_stream_id, inspect_attach_ownership_raw};
use super::*;

/// Reads one byte exactly, then prints it the way the scenarios read PTY
/// bytes.
///
/// `dd bs=1 count=1` is exact, while `head -c 1` is not portable: the BSD
/// `head` on macOS reads a whole block and writes only the byte it was asked
/// for, so every other byte it consumed is lost and the following reads
/// desynchronise. That is the shape the macOS lane failed with.
///
/// The stand-in that has that shape is `dd bs=4096 count=1 2>/dev/null |
/// head -c 1 | od -An -v -tx1 | tr -d ' \n'`: one block read, one byte
/// reported. Substituted for this function's body it turns
/// `test(a_midstream_role_flip_reaches_the_worker)` red on Linux in about
/// 0.15 s, at `is_complete_cpr_replies` with the dump `1b`, because the read
/// ate the CPR reply behind the first byte (measured 2/2 runs, 2026-12-03,
/// issue #2639). It also drops the carriage return that closes a gate line:
/// in a raw PTY with `g\r` pending it reports `67` and the next read returns
/// the byte written after it, where `dd bs=1 count=1` reports `67` and then
/// `0d`. The macOS lane's own test report is the primary measurement of the
/// failure; on Linux this stand-in reproduces the byte loss (the gate gets
/// through, the loss shows in the dump), not the macOS 120 s hang at a marker
/// or the gate.
///
/// A `head -c 4096 | od | cut -c1-2` stand-in is not that shape: it waits for
/// 4096 bytes a PTY never delivers, so it blocks and never over-reads.
fn read_one_byte() -> &'static str {
    "dd bs=1 count=1 2>/dev/null | od -An -v -tx1 | tr -d ' \\n'"
}

/// The dump loop: read one byte at a time until the sentinel `S` (0x53) or
/// EOF, printing the hex of everything read as `DUMP<n>:<hex>:END<n>`.
///
/// Plain `dd` runs in the shell's own process group, so it can read the PTY;
/// `timeout` would move it to a background group and SIGTTIN would stop it
/// before it reads anything.
fn dump_until_sentinel(number: usize) -> String {
    format!(
        "printf 'DUMP{number}:'; dump=''; while :; do \
         b=$({read_one_byte}); \
         [ -z \"$b\" ] && break; [ \"$b\" = \"53\" ] && break; dump=\"$dump$b\"; done; \
         printf '%s:END{number}\\n' \"$dump\"; ",
        read_one_byte = read_one_byte()
    )
}

/// The attached scenario's program: gate byte through the attach stream
/// (one byte, no framing), the three queries, then the sentinel-terminated
/// dump, then stay alive so the stream can be detached.
const ATTACHED_SCRIPT: &str =
    "stty raw -echo; printf 'GATE-READY'; dd bs=1 count=1 2>/dev/null >/dev/null; \
     printf 'ASKED:\\033[c\\033[5n\\033[6n'; {DUMP} cat";

/// The detached scenario's program: the `session.input` framing sends the
/// gate byte plus a CR, so the gate reads two bytes; then the three queries
/// and a dump of exactly the 17 reply bytes the worker owes.
const DETACHED_SCRIPT: &str =
    "stty raw -echo; printf 'GATE-READY'; dd bs=1 count=2 2>/dev/null >/dev/null; \
     printf 'ASKED:\\033[c\\033[5n\\033[6n'; printf 'QDUMP:'; \
     dd bs=1 count=17 2>/dev/null | od -An -v -tx1 | tr -d ' \\n'; printf ':END\\n'; cat";

/// Reads until the gate byte (`g`, 0x67) arrives, discarding what precedes it,
/// then discards everything up to and including the carriage return that
/// closes the gate line.
///
/// A reply the worker wrote after the previous cycle's dump can still be
/// queued here, and the reply writer appends per fragment, so it can land
/// between the gate byte and its carriage return: a gate read of a fixed byte
/// count would either consume that reply as the gate or swallow one byte of
/// it, and a reply cut that way leaves the next dump holding two replies. The
/// gate therefore ends only on the CR that closes its line, and the assertion
/// below accepts every complete reply the attempt got.
fn role_gate() -> String {
    format!(
        "while :; do b=$({read_one_byte}); \
         [ \"$b\" = \"67\" ] && break; done; \
         while :; do b=$({read_one_byte}); \
         [ \"$b\" = \"0d\" ] && break; done; ",
        read_one_byte = read_one_byte()
    )
}

/// True when the hex dump is one or more complete CPR replies and nothing
/// else: each reply is `ESC [ <rows> ; <columns> R`, and no byte sits between
/// them.
///
/// A late reply from the previous attempt is exactly what the gate can no
/// longer filter out for certain, so the assertion accepts it as part of this
/// attempt's dump rather than requiring the attempt to have received exactly
/// one.
fn is_complete_cpr_replies(hex: &str) -> bool {
    cpr_reply_count(hex).is_some()
}

/// Number of complete CPR replies in a hex dump, or `None` when any byte is not
/// part of one.
fn cpr_reply_count(hex: &str) -> Option<usize> {
    let mut rest = hex;
    let mut replies = 0;
    while !rest.is_empty() {
        let after_esc = rest.strip_prefix("1b5b")?;
        let (params, tail) = after_esc.split_once("52")?;
        cpr_params(params)?;
        replies += 1;
        rest = tail;
    }
    (replies > 0).then_some(replies)
}

/// The `<rows>;<columns>` text of a CPR's parameter bytes, or `None` when the
/// bytes are not two digit runs separated by one semicolon.
fn cpr_params(params: &str) -> Option<String> {
    let mut text = String::new();
    for pair in params.as_bytes().chunks(2) {
        let pair = std::str::from_utf8(pair).ok()?;
        text.push(char::from(u8::from_str_radix(pair, 16).ok()?));
    }
    let (rows, columns) = text.split_once(';')?;
    let digits = |run: &str| !run.is_empty() && run.chars().all(|c| c.is_ascii_digit());
    (digits(rows) && digits(columns)).then_some(text)
}

#[test]
fn the_cpr_check_accepts_a_late_reply_and_rejects_a_cut_one() {
    assert!(is_complete_cpr_replies("1b5b313b363652"));
    assert!(is_complete_cpr_replies("1b5b313b3636521b5b333b363652"));
    // The dump the cancelled run saw: a tail of an earlier reply in front.
    assert!(!is_complete_cpr_replies("3b3430520d1b5b333b363652670d"));
    // A reply whose R the gate's swallow removed, and an empty dump.
    assert!(!is_complete_cpr_replies("1b5b313b3636"));
    assert!(!is_complete_cpr_replies(""));
}

/// One query cycle of the role scenarios.
///
/// The gate is always `session.input`, which reaches the PTY whatever the
/// attach role is, and the sentinel that ends the dump is `session.input`
/// too; the CR that follows it is swallowed so the next cycle starts on an
/// empty input buffer. The worker's reply, when there is one, is written
/// before the sentinel because the program asked before it started dumping.
fn role_cycle(number: usize) -> String {
    format!(
        "printf 'READY{number}'; {gate}\
         printf 'ASKED{number}:\\033[6n'; \
         printf 'LDUMP{number}:'; dump=''; while :; do \
         b=$({read_one_byte}); \
         [ -z \"$b\" ] && break; [ \"$b\" = \"53\" ] && break; dump=\"$dump$b\"; done; \
         printf '%s:LEND{number}\\n' \"$dump\"; dd bs=1 count=1 2>/dev/null >/dev/null; ",
        gate = role_gate(),
        read_one_byte = read_one_byte()
    )
}

/// The same cycle, repeated with an increasing number, so a scenario can ask
/// again when the reply it expects has not been written yet.
///
/// The number starts at two: cycle one is always the fixed one above.
/// Retrying only changes how long the scenario waits for a stream close to
/// reach the worker; it cannot make a wrong rule right, because a wrong rule
/// leaves every attempt's dump empty.
fn role_cycle_attempts() -> String {
    format!(
        "n=2; while :; do \
         printf 'READY%s' \"$n\"; {gate}\
         printf 'ASKED%s:\\033[6n' \"$n\"; \
         printf 'LDUMP%s:' \"$n\"; dump=''; while :; do \
         b=$({read_one_byte}); \
         [ -z \"$b\" ] && break; [ \"$b\" = \"53\" ] && break; dump=\"$dump$b\"; done; \
         printf '%s:LEND%s\\n' \"$dump\" \"$n\"; dd bs=1 count=1 2>/dev/null >/dev/null; n=$((n+1)); done",
        gate = role_gate(),
        read_one_byte = read_one_byte()
    )
}

/// The three replies the worker writes while detached, as hex: DA1
/// `CSI ?62 c`, DSR 5 `CSI 0 n`, and CPR `CSI 1 ; 17 R` - the program
/// printed 16 characters (GATE-READY + ASKED:) before asking, so the tracked
/// cursor sits in column 16, which is CPR column 17.
const DETACHED_REPLIES_HEX: &str = "1b5b3f3632631b5b306e1b5b313b313752";

/// The sentinel byte that ends the attached dump, `S`.
const SENTINEL: &[u8] = b"S";

fn attached_config() -> SessionRegistryConfig {
    SessionRegistryConfig {
        shell_command: ShellCommand::new(
            "/bin/sh",
            [
                "-c".to_owned(),
                ATTACHED_SCRIPT.replace("{DUMP}", &dump_until_sentinel(1)),
            ],
        ),
        ..SessionRegistryConfig::default()
    }
}

fn detached_config() -> SessionRegistryConfig {
    SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", ["-c".to_owned(), DETACHED_SCRIPT.to_owned()]),
        ..SessionRegistryConfig::default()
    }
}

/// The role scenarios' program: one fixed query cycle, then the same cycle
/// repeated with an increasing number, each gated and ended through
/// `session.input`, so the same program serves an owner and a viewer stream.
fn role_config(grace: std::time::Duration) -> SessionRegistryConfig {
    SessionRegistryConfig {
        shell_command: ShellCommand::new(
            "/bin/sh",
            [
                "-c".to_owned(),
                format!("stty raw -echo; {}{}", role_cycle(1), role_cycle_attempts()),
            ],
        ),
        // The reservation window is the state the scenario pins: a long one
        // keeps a demoted viewer a viewer while the query is answered. It is
        // policy under test, not an incidental bound.
        // timing-allowed: #2533 the reservation window is the behaviour being proven
        attach_owner_grace: grace,
        ..SessionRegistryConfig::default()
    }
}

/// The clock-lapse scenario's program: a gate through the owner's terminal,
/// then a fixed wait long enough for the owner's grace to lapse before the
/// query. The query is emitted by the program itself, so no control request can
/// read ownership and lapse it first. The bounded read captures every reply that
/// arrives: `min 0 time 20` returns once the input queue is drained, so a single
/// reply ends after two seconds and two replies are both captured.
const LAPSE_DUMP_BYTES: usize = 14;

fn lapse_config(grace: std::time::Duration) -> SessionRegistryConfig {
    let dump = format!(
        "stty raw -echo min 0 time 20; printf 'ASKED:'; printf '\\033[6n'; \
         printf 'DUMP:'; dd bs=1 count={LAPSE_DUMP_BYTES} 2>/dev/null | \
         od -An -v -tx1 | tr -d ' \\n'; printf ':END\\n'"
    );
    SessionRegistryConfig {
        shell_command: ShellCommand::new(
            "/bin/sh",
            [
                "-c".to_owned(),
                format!(
                    "stty raw -echo; printf 'GATE-READY'; \
                     dd bs=1 count=1 2>/dev/null >/dev/null; printf 'GATED'; \
                     sleep 2; {dump}; cat"
                ),
            ],
        ),
        // The reservation window is the state the scenario pins, not an
        // incidental bound.
        // timing-allowed: #2635 the reservation window is the behaviour being proven
        attach_owner_grace: grace,
        ..SessionRegistryConfig::default()
    }
}

/// The PTY text the session has printed so far, decoded from `session.output`.
async fn terminal_text(framed: &mut Framed<UnixStream, LinesCodec>, id: &SessionId) -> String {
    use base64::Engine as _;

    let params = protocol::SessionOutputParams::new(id.clone(), None, None, 262_144, None)
        .expect("valid output params");
    let request = Request::make(
        "attach-query-output",
        method::SESSION_OUTPUT,
        serde_json::to_value(params).expect("output params"),
    );
    let output: protocol::SessionOutputResult =
        serde_json::from_value(ok_payload(exchange(framed, &request).await))
            .expect("output result");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(output.data_base64())
        .expect("output data is base64");
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Reads retained output until `marker` appears or the wait guard fires.
async fn output_until(
    framed: &mut Framed<UnixStream, LinesCodec>,
    id: &SessionId,
    marker: &str,
    what: &str,
) {
    wait::guard(what, async {
        loop {
            if terminal_text(framed, id).await.contains(marker) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
}

/// The hex the program dumped between `DUMP<n>:` and `:END<n>` (or `QDUMP:`
/// and `:END`).
fn dump_of(output: &str, number: usize) -> String {
    let start = format!("DUMP{number}:");
    let from = output.find(&start).expect("dump start") + start.len();
    let end = output[from..]
        .find(&format!(":END{number}"))
        .expect("dump end");
    output[from..from + end].trim().to_owned()
}

/// The hex one role cycle dumped between `D<n>:` and `:E<n>`.
fn role_dump_of(output: &str, number: usize) -> String {
    let start = format!("LDUMP{number}:");
    let from = output.find(&start).expect("cycle dump start") + start.len();
    let end = output[from..]
        .find(&format!(":LEND{number}"))
        .expect("cycle dump end");
    output[from..from + end].trim().to_owned()
}

/// The hex the detached program dumped between `QDUMP:` and `:END`.
fn qdump_of(output: &str) -> String {
    let from = output.find("QDUMP:").expect("dump start") + "QDUMP:".len();
    let end = output[from..].find(":END").expect("dump end");
    output[from..from + end].trim().to_owned()
}

fn attach_params(id: &SessionId, ownership: protocol::AttachOwnership) -> SessionAttachParams {
    SessionAttachParams {
        session_id: id.clone(),
        initial_dimensions: None,
        origin_session_id: None,
        origin_daemon_id: None,
        origin_worker_id: None,
        ownership: Some(ownership),
        client_label: None,
        stream_format: None,
        resume: None,
    }
}

async fn inspect_ownership(
    framed: &mut Framed<UnixStream, LinesCodec>,
    id: &SessionId,
) -> Option<protocol::SessionAttachOwnership> {
    inspect_session(framed, id).await.attach_ownership
}

/// Runs one role cycle: gate, query, sentinel, and returns the dump hex.
///
/// `terminal_reply` is what the test's own terminal answers, written to the
/// attach stream the way a real terminal writes into its tty; `None` means
/// the test does not answer and only the worker can. `attached_sentinel` ends
/// the dump through the attach stream instead of `session.input`, so the reply
/// and the sentinel stay ordered on the terminal's own input path.
async fn run_role_cycle(
    control: &mut Framed<UnixStream, LinesCodec>,
    id: &SessionId,
    number: usize,
    stream: Option<(&mut UnixStream, Option<&[u8]>)>,
    attached_sentinel: bool,
) -> String {
    output_until(
        control,
        id,
        &format!("READY{number}"),
        "the program to reach its gate",
    )
    .await;
    let accepted = input_session(control, id, "g").await;
    assert!(accepted.accepted, "the gate byte is accepted");
    let finished = format!(":LEND{number}");
    let mut sent_sentinel = false;
    if let Some((raw, reply)) = stream {
        // The query is forwarded to the attached client; a terminal answers
        // it by writing the reply into the same tty.
        let mut seen = read_until_marker(raw, format!("ASKED{number}:").as_bytes()).await;
        if let Some(reply) = reply {
            raw.write_all(reply)
                .await
                .expect("write the terminal reply");
            seen.extend(reply);
        }
        if attached_sentinel {
            raw.write_all(SENTINEL)
                .await
                .expect("send the sentinel through the attach stream");
            sent_sentinel = true;
        }
    }
    if !sent_sentinel {
        let released = input_session(control, id, "S").await;
        assert!(released.accepted, "the sentinel is accepted");
    }
    output_until(control, id, &finished, "the program to finish its dump").await;
    let text = terminal_text(control, id).await;
    role_dump_of(&text, number)
}

#[tokio::test]
async fn a_client_attached_means_the_worker_answers_no_query() {
    let socket = temp_socket("attach-query-guard");
    let (shutdown, handle, _) = spawn_server_with_config(&socket, "0.0.0", attached_config()).await;

    let mut control = connect(&socket).await;
    let created = create_session(&mut control, &socket).await;

    // Attach through the real attach path; the server raises the attach
    // count for this stream.
    let attach = attach_session(&mut control, &created.id).await;
    let mut raw = open_attach_stream(&socket, &attach.stream_id).await;
    let mut collected = read_until_marker(&mut raw, b"GATE-READY").await;

    // Release the program through the attach stream: it asks its three
    // queries while the client is attached.
    raw.write_all(b"g").await.expect("send the gate byte");
    collected.extend(read_until_marker(&mut raw, b"DUMP1:").await);

    // The client sees the queries pass through untouched…
    assert!(
        collected.windows(3).any(|window| window == b"\x1b[c"),
        "the DA1 query is forwarded to the attached client: {collected:?}"
    );
    // …and ends the program's dump with the sentinel: no worker reply may
    // reach the program while the client is attached.
    raw.write_all(SENTINEL).await.expect("send the sentinel");
    collected.extend(read_until_marker(&mut raw, b":END1\n").await);
    assert_eq!(
        dump_of(&String::from_utf8_lossy(&collected), 1),
        "",
        "the worker writes no reply while a client is attached: {}",
        String::from_utf8_lossy(&collected)
    );

    let detached = detach_stream(&mut control, &attach.stream_id).await;
    assert!(detached.detached, "detach should close the stream");
    assert_raw_stream_closes(&mut raw).await;

    stop_session(&mut control, &created.id).await;
    let _ = shutdown.send(());
    let _ = handle.await;
}

#[tokio::test]
async fn the_same_program_is_answered_while_detached() {
    let socket = temp_socket("detached-query-answer");
    let (shutdown, handle, _) = spawn_server_with_config(&socket, "0.0.0", detached_config()).await;

    let mut control = connect(&socket).await;
    let created = create_session(&mut control, &socket).await;

    // No attach: release the program through `session.input` (its framing
    // sends the gate byte plus a CR). The program then reads exactly the 17
    // reply bytes; the wait below is bounded by HANG_GUARD.
    output_until(
        &mut control,
        &created.id,
        "GATE-READY",
        "the program to reach its gate",
    )
    .await;
    let answered = input_session(&mut control, &created.id, "g").await;
    assert!(answered.accepted, "the gate byte is accepted");
    output_until(
        &mut control,
        &created.id,
        ":END",
        "the dump after the queries",
    )
    .await;
    let text = terminal_text(&mut control, &created.id).await;

    assert_eq!(
        qdump_of(&text),
        DETACHED_REPLIES_HEX,
        "the worker answers all three queries while detached: {text:?}"
    );

    stop_session(&mut control, &created.id).await;
    let _ = shutdown.send(());
    let _ = handle.await;
}

/// The owner leaves and the connected `auto` client stays idle past the grace.
/// The lapse must happen on the clock, so the promotion reaches the worker
/// before the next query can be answered and only the viewer's terminal replies.
///
/// The first query after the deadline is the assertion, with no ownership read
/// between the owner's close and that query: a lapse triggered by the viewer's
/// own input would arrive after the worker already answered the query, so the
/// program would capture both CPR replies. The program reads every reply that
/// arrives within its bounded window, so a worker reply that follows the
/// viewer's is captured too. Fails on the read-triggered lapse with two complete
/// replies, or with the worker's reply instead of the viewer's.
#[tokio::test]
async fn a_clock_lapse_leaves_one_answerer_for_the_first_query() {
    // timing-allowed: #2635 the reservation window is the behaviour being proven
    const GRACE: std::time::Duration = std::time::Duration::from_millis(250);
    let socket = temp_socket("attach-query-owner-grace");
    let config = lapse_config(GRACE);
    let (shutdown, handle, _) = spawn_server_with_config(&socket, "0.0.0", config).await;

    let mut control = connect(&socket).await;
    let mut subscriber = subscribe_events(&socket).await;
    let created = create_session(&mut control, &socket).await;
    output_until(
        &mut control,
        &created.id,
        "GATE-READY",
        "the program to reach its gate",
    )
    .await;

    let owner = attach_params(&created.id, protocol::AttachOwnership::Auto);
    let owner_result: SessionAttachResult =
        serde_json::from_value(ok_payload(attach_session_full(&mut control, owner).await))
            .expect("owner attach result");
    assert_eq!(owner_result.is_owner, Some(true));
    let mut owner_stream = open_attach_stream(&socket, &owner_result.stream_id).await;
    read_until_marker(&mut owner_stream, b"GATE-READY").await;

    let viewer = attach_params(&created.id, protocol::AttachOwnership::Auto);
    let viewer_result: SessionAttachResult =
        serde_json::from_value(ok_payload(attach_session_full(&mut control, viewer).await))
            .expect("viewer attach result");
    assert_eq!(viewer_result.is_owner, Some(false));
    let mut viewer_stream = open_attach_stream(&socket, &viewer_result.stream_id).await;
    read_until_marker(&mut viewer_stream, b"GATE-READY").await;

    // Release the program through the owner's own terminal. Its fixed wait then
    // starts, and the owner leaves without any later control request that would
    // read (and so lapse) ownership before the program asks its query.
    owner_stream
        .write_all(b"g")
        .await
        .expect("send the gate byte to the owner");
    read_until_marker(&mut owner_stream, b"GATED").await;

    // Close the owner's connection and wait until the daemon has deregistered
    // the stream, so the grace reservation is armed while the program waits.
    drop(owner_stream);
    wait_for_attach_event(
        &mut subscriber,
        event::ATTACH_CLOSED,
        &owner_result.stream_id,
    )
    .await;

    // No ownership read happens before the query: only the clock can lapse the
    // owner and publish the viewer's promotion.
    read_until_marker(&mut viewer_stream, b"ASKED:").await;
    viewer_stream
        .write_all(b"\x1b[7;9R")
        .await
        .expect("write the viewer's terminal reply");

    output_until(
        &mut control,
        &created.id,
        ":END",
        "the program to finish its bounded dump",
    )
    .await;
    let text = terminal_text(&mut control, &created.id).await;
    let from = text.find("DUMP:").expect("dump start") + "DUMP:".len();
    let end = text[from..].find(":END").expect("dump end");
    let dump = text[from..from + end].trim();
    assert_eq!(
        cpr_reply_count(dump),
        Some(1),
        "exactly the viewer's terminal answers the first query after the clock lapse: {dump:?}"
    );
    assert_eq!(
        dump, "1b5b373b3952",
        "the single reply is the viewer's distinctive CPR, not the worker's: {dump:?}"
    );

    // The promoted viewer recognises itself by its stream id and reads
    // owner=true, without any resize probe.
    let raw = inspect_attach_ownership_raw(&mut control, &created.id).await;
    assert_eq!(
        client_entry_by_stream_id(&raw, &viewer_result.stream_id)["owner"],
        Value::Bool(true),
        "the promoted viewer reads owner=true on its own entry: {raw}"
    );

    stop_session(&mut control, &created.id).await;
    let _ = shutdown.send(());
    let _ = handle.await;
}

/// A `take` during the stream demotes the owner midstream; the worker must
/// follow the demotion through the ownership frame, so the demoted viewer's
/// queries are answered by the worker while an owner's are left to its own
/// terminal. The promotion half (a lapse promoting the viewer again) is not
/// run here: the window is 60 s and no lapse happens, it is pinned by
/// `session::tests::attach_grace_lapse_promotes_the_oldest_connected_viewer`.
///
/// The reply the scenario waits for needs the taker's stream to be gone from
/// the worker, and that is a close that travels: the daemon drops its
/// `DataStream` after `finish_attach` (`api/mod.rs`), the worker drops its
/// guard after the stream's EOF and the writer drains (`server.rs`). Nothing
/// orders that against the query, so the scenario asks again, with a new
/// cycle each time, until the reply appears; the retry is bounded by the
/// `wait` hang guard, not by a sleep or a clock.
///
/// Fails when the `ownership.changed()` arm is removed from the bridge: the
/// demoted stream keeps the worker's owner count and every attempt's dump
/// stays empty, until the hang guard fails the scenario.
#[tokio::test]
async fn a_midstream_role_flip_reaches_the_worker() {
    let socket = temp_socket("attach-query-role-flip");
    let config = role_config(std::time::Duration::from_secs(60));
    let (shutdown, handle, _) = spawn_server_with_config(&socket, "0.0.0", config).await;

    let mut control = connect(&socket).await;
    let created = create_session(&mut control, &socket).await;

    let owner = attach_params(&created.id, protocol::AttachOwnership::Auto);
    let owner_result: SessionAttachResult =
        serde_json::from_value(ok_payload(attach_session_full(&mut control, owner).await))
            .expect("owner attach result");
    assert_eq!(owner_result.is_owner, Some(true));
    let mut owner_stream = open_attach_stream(&socket, &owner_result.stream_id).await;
    read_until_marker(&mut owner_stream, b"READY1").await;

    // Cycle 1: the owner's own query is not answered by the worker.
    let while_owning = run_role_cycle(
        &mut control,
        &created.id,
        1,
        Some((&mut owner_stream, None)),
        false,
    )
    .await;
    assert_eq!(
        while_owning, "",
        "the worker stays silent while the stream owns the session"
    );

    // The take demotes the owner midstream; the worker learns it from the
    // ownership frame and starts answering.
    let taker = attach_params(&created.id, protocol::AttachOwnership::Take);
    let taker_result: SessionAttachResult =
        serde_json::from_value(ok_payload(attach_session_full(&mut control, taker).await))
            .expect("take attach result");
    let mut taker_stream = open_attach_stream(&socket, &taker_result.stream_id).await;
    read_until_marker(&mut taker_stream, b"READY1").await;
    let ownership = inspect_ownership(&mut control, &created.id)
        .await
        .expect("ownership view");
    assert!(
        ownership.owner.as_ref().is_some_and(|owner| owner.owner),
        "the taker holds the role: {ownership:?}"
    );

    // The taker leaves; the demoted viewer stays a viewer for the window, so
    // the worker is the only one that can answer its query. The reply needs
    // the taker's close to reach the worker first, so the scenario asks in a
    // new cycle until it does.
    drop(taker_stream);
    let mut attempt = 2;
    let demoted = wait::guard("the worker to answer once the stream is a viewer", async {
        loop {
            let dump = run_role_cycle(
                &mut control,
                &created.id,
                attempt,
                Some((&mut owner_stream, None)),
                false,
            )
            .await;
            if !dump.is_empty() {
                return dump;
            }
            attempt += 1;
        }
    })
    .await;
    assert!(
        is_complete_cpr_replies(&demoted),
        "the worker answers this attempt with complete CPR replies: {demoted:?}"
    );

    stop_session(&mut control, &created.id).await;
    let _ = shutdown.send(());
    let _ = handle.await;
}
