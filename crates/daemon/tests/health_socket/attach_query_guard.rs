//! The worker answers the basic terminal queries only while no client is
//! attached — through the real attach path (issue #2535, review finding
//! `attach-wiring-unproven` of #2622).
//!
//! The program waits for one gate byte, then prints DA1/DSR 5/CPR and dumps
//! the bytes that reach its input as hex. While a client holds the attach
//! stream, the worker must write no reply: the dump stays empty and the
//! client sees the queries pass through. Without an attach the same program
//! gets the three replies, which is the contrast proving the scenario can
//! observe a worker reply at all.
//!
//! The attached scenario fails when the server's `attach_stream_guard()`
//! call is deleted: the worker then answers while the client is attached and
//! the dump carries the reply hex.

// Rust guideline compliant 2026-11-30

use super::*;

/// The program: raw mode, wait for the gate byte, ask the three queries,
/// then dump what arrives on stdin within a bounded window (a `select`
/// loop, not `timeout | head` — `timeout` runs `head` in its own process
/// group, which the PTY stops with SIGTTIN before it can read), and stay
/// alive so the attach stream can be detached afterwards.
const QUERY_SCRIPT: &str = "stty raw -echo; printf 'GATE-READY'; head -c 1 >/dev/null; \
     printf 'ASKED:\\033[c\\033[5n\\033[6n'; printf 'QDUMP:'; python3 -c \"import os,select,sys,time
end=time.time()+6
got=b''
while time.time()<end and len(got)<24:
    r,_,_=select.select([0],[],[],0.2)
    if r:
        got+=os.read(0,4096)
sys.stdout.write(got.hex()); sys.stdout.flush()
\"; printf ':END\\n'; cat";

/// The three replies the worker writes while detached, as hex: DA1
/// `CSI ?62 c`, DSR 5 `CSI 0 n`, and CPR `CSI 1 ; 17 R` — the program
/// printed 16 characters (GATE-READY + ASKED:) before asking, so the tracked
/// cursor sits in column 16, which is CPR column 17.
const DETACHED_REPLIES_HEX: &str = "1b5b3f3632631b5b306e1b5b313b313752";

fn query_config() -> SessionRegistryConfig {
    SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", ["-c".to_owned(), QUERY_SCRIPT.to_owned()]),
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

/// The hex the program dumped between `QDUMP:` and `:END`.
fn qdump(bytes: &[u8]) -> String {
    let start = bytes
        .windows(b"QDUMP:".len())
        .position(|window| window == b"QDUMP:")
        .expect("the dump start")
        + b"QDUMP:".len();
    let end = bytes[start..]
        .windows(b":END".len())
        .position(|window| window == b":END")
        .expect("the dump end");
    String::from_utf8_lossy(&bytes[start..start + end])
        .trim()
        .to_owned()
}

#[tokio::test]
async fn a_client_attached_means_the_worker_answers_no_query() {
    let socket = temp_socket("attach-query-guard");
    let (shutdown, handle, _) = spawn_server_with_config(&socket, "0.0.0", query_config()).await;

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
    collected.extend(read_until_marker(&mut raw, b":END\n").await);

    // The client sees the queries pass through untouched…
    assert!(
        collected.windows(3).any(|window| window == b"\x1b[c"),
        "the DA1 query is forwarded to the attached client: {collected:?}"
    );
    // …and no worker reply reaches the program: the dump is empty.
    assert_eq!(
        qdump(&collected),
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
    let (shutdown, handle, _) = spawn_server_with_config(&socket, "0.0.0", query_config()).await;

    let mut control = connect(&socket).await;
    let created = create_session(&mut control, &socket).await;

    // No attach: release the program through `session.input`.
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

    // The gate byte's input framing leaves a CR in front of the replies.
    let dumped = qdump(text.as_bytes());
    let dumped = dumped.strip_prefix("0d").unwrap_or(&dumped);
    assert_eq!(
        dumped, DETACHED_REPLIES_HEX,
        "the worker answers all three queries while detached: {text:?}"
    );

    stop_session(&mut control, &created.id).await;
    let _ = shutdown.send(());
    let _ = handle.await;
}
