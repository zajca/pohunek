//! The worker answers the basic terminal queries only while no client is
//! attached — through the real attach path (issue #2535, review finding
//! `attach-wiring-unproven` of #2622).
//!
//! Both scenarios run the same program shape: raw mode, one gate byte, then
//! DA1/DSR 5/CPR, then a dump of what reaches the input as hex. While a
//! client holds the attach stream, the worker must write no reply: the dump
//! ends at the sentinel byte the test writes and stays empty, while the
//! client sees the queries pass through. Without an attach the worker owes
//! exactly 17 reply bytes (DA1 6 + DSR 5 4 + CPR 7), which the program reads
//! by count, bounded by the test's `HANG_GUARD`.
//!
//! The attached scenario fails when the server's `attach_stream_guard()`
//! call is deleted: the worker then answers while the client is attached and
//! the dump carries the reply hex.

// Rust guideline compliant 2026-11-30

use super::*;

/// The dump loop: read one byte at a time until the sentinel `S` (0x53) or
/// EOF, printing the hex of everything read as `DUMP<n>:<hex>:END<n>`.
/// Plain `head` runs in the shell's own process group, so it can read the
/// PTY; `timeout` would move it to a background group and SIGTTIN would stop
/// it before it reads anything.
fn dump_until_sentinel(number: usize) -> String {
    format!(
        "printf 'DUMP{number}:'; dump=''; while :; do \
         b=$(head -c 1 | od -An -v -tx1 | tr -d ' \\n'); \
         [ -z \"$b\" ] && break; [ \"$b\" = \"53\" ] && break; dump=\"$dump$b\"; done; \
         printf '%s:END{number}\\n' \"$dump\"; "
    )
}

/// The attached scenario's program: gate byte through the attach stream
/// (one byte, no framing), the three queries, then the sentinel-terminated
/// dump, then stay alive so the stream can be detached.
const ATTACHED_SCRIPT: &str = "stty raw -echo; printf 'GATE-READY'; head -c 1 >/dev/null; \
     printf 'ASKED:\\033[c\\033[5n\\033[6n'; {DUMP} cat";

/// The detached scenario's program: the `session.input` framing sends the
/// gate byte plus a CR, so the gate reads two bytes; then the three queries
/// and a dump of exactly the 17 reply bytes the worker owes.
const DETACHED_SCRIPT: &str = "stty raw -echo; printf 'GATE-READY'; head -c 2 >/dev/null; \
     printf 'ASKED:\\033[c\\033[5n\\033[6n'; printf 'QDUMP:'; \
     head -c 17 | od -An -v -tx1 | tr -d ' \\n'; printf ':END\\n'; cat";

/// The three replies the worker writes while detached, as hex: DA1
/// `CSI ?62 c`, DSR 5 `CSI 0 n`, and CPR `CSI 1 ; 17 R` — the program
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

/// The hex the detached program dumped between `QDUMP:` and `:END`.
fn qdump_of(output: &str) -> String {
    let from = output.find("QDUMP:").expect("dump start") + "QDUMP:".len();
    let end = output[from..].find(":END").expect("dump end");
    output[from..from + end].trim().to_owned()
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
