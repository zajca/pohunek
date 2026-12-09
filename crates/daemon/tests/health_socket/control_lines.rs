//! The answer the control socket gives to each kind of request line.
//!
//! Every scenario drives a real `ControlServer` over its Unix socket with raw
//! lines and pins the whole reply line and whether the connection stays open:
//! a valid request, a line that is not a request envelope, an envelope that
//! fails validation, and a line longer than `MAX_CONTROL_LINE_BYTES`.

// Rust guideline compliant 2026-12-09

use protocol::MAX_CONTROL_LINE_BYTES;
use serde_json::json;

use super::*;

/// The daemon version the scenarios' server reports.
const DAEMON_VERSION: &str = "9.9.9-lines";

/// Sends one raw line and returns the reply line parsed as JSON.
async fn reply_to(client: &mut Framed<UnixStream, LinesCodec>, line: &str) -> Value {
    client.send(line.to_owned()).await.expect("send the line");
    let reply = guard_next(client)
        .await
        .unwrap_or_else(|| panic!("{line:?}: the connection ended without a reply"));
    serde_json::from_str(&reply).expect("the reply is JSON")
}

/// The next line of `client`, or `None` once the daemon closed the connection.
async fn guard_next(client: &mut Framed<UnixStream, LinesCodec>) -> Option<String> {
    wait::guard("the next line of the connection", client.next())
        .await
        .map(|line| line.expect("reply framing ok"))
}

/// A serialized `daemon.health` request with `id`.
fn health_line(id: &str) -> String {
    serde_json::to_string(&Request::make(id, method::DAEMON_HEALTH, Value::Null))
        .expect("serialize daemon.health")
}

/// Asserts that `client`'s connection still answers a request.
async fn assert_still_served(client: &mut Framed<UnixStream, LinesCodec>, id: &str) {
    let reply = reply_to(client, &health_line(id)).await;
    assert_eq!(reply["id"], id, "{reply}");
    assert_eq!(reply["ok"]["status"], "ok", "{reply}");
}

/// The `bad_request` reply the daemon gives a line it cannot read as a request.
fn bad_request(message: &str) -> Value {
    json!({
        "v": PROTOCOL_VERSION.get(),
        "id": "invalid-request",
        "err": { "code": "bad_request", "class": "daemon", "msg": message },
    })
}

/// A valid request is answered with its own id at the current version, edge
/// whitespace included, and the connection keeps serving.
#[tokio::test]
async fn a_valid_request_line_is_answered_and_the_connection_stays_open() {
    let socket = temp_socket("lines-valid");
    let (shutdown, handle) = spawn_server(&socket, DAEMON_VERSION).await;
    let mut client = connect(&socket).await;

    for (id, line) in [
        ("plain", health_line("plain")),
        ("spaced", format!(" \t{} \t", health_line("spaced"))),
    ] {
        let reply = reply_to(&mut client, &line).await;
        assert_eq!(
            reply,
            json!({
                "v": PROTOCOL_VERSION.get(),
                "id": id,
                "ok": {
                    "status": "ok",
                    "daemon_version": DAEMON_VERSION,
                    "protocol_version": PROTOCOL_VERSION.get(),
                },
            }),
            "{line:?}"
        );
    }
    assert_still_served(&mut client, "after-valid").await;

    let _ = shutdown.send(());
    let _ = handle.await;
}

/// A line that is not a request envelope is answered with `bad_request` under
/// the synthetic id, quoting the JSON error, and the connection keeps serving.
#[tokio::test]
async fn a_malformed_line_is_a_bad_request_and_the_connection_stays_open() {
    let socket = temp_socket("lines-malformed");
    let (shutdown, handle) = spawn_server(&socket, DAEMON_VERSION).await;
    let mut client = connect(&socket).await;

    let trailing = format!("{} x", health_line("trailing"));
    for (line, message) in [
        ("", "empty request line".to_owned()),
        (" \t ", "empty request line".to_owned()),
        (
            "not json",
            "invalid request JSON: expected ident at line 1 column 2".to_owned(),
        ),
        (
            "  not json",
            "invalid request JSON: expected ident at line 1 column 2".to_owned(),
        ),
        (
            trailing.as_str(),
            format!(
                "invalid request JSON: trailing characters at line 1 column {}",
                trailing.len()
            ),
        ),
        (
            r#"{"attach":""}"#,
            "invalid request JSON: unknown field `attach`, expected one of `v`, `id`, `method`, \
             `params`, `origin_session_id`, `origin_daemon_id` at line 1 column 9"
                .to_owned(),
        ),
    ] {
        let reply = reply_to(&mut client, line).await;
        assert_eq!(reply, bad_request(&message), "{line:?}");
    }
    assert_still_served(&mut client, "after-malformed").await;

    let _ = shutdown.send(());
    let _ = handle.await;
}

/// An envelope that is JSON but fails request validation is a `bad_request`
/// quoting the validation error, and the connection keeps serving.
#[tokio::test]
async fn an_envelope_that_fails_validation_is_a_bad_request_and_the_connection_stays_open() {
    let socket = temp_socket("lines-invalid");
    let (shutdown, handle) = spawn_server(&socket, DAEMON_VERSION).await;
    let mut client = connect(&socket).await;
    let v = PROTOCOL_VERSION.get();

    for (line, message) in [
        (
            format!(
                r#"{{"v":{{"minimum":{v},"maximum":{v}}},"id":"bad id","method":"daemon.health"}}"#
            ),
            "invalid request JSON: request id must contain 1 to 128 unescaped ASCII wire \
             characters",
        ),
        (
            format!(r#"{{"v":{{"minimum":{v},"maximum":{v}}},"id":"ok-id","method":""}}"#),
            "invalid request JSON: control method must be nonempty and contain no control \
             characters",
        ),
        (
            r#"{"v":1}"#.to_owned(),
            "invalid request JSON: invalid type: integer `1`, expected struct WireRange at line 1 \
             column 6",
        ),
    ] {
        let reply = reply_to(&mut client, &line).await;
        assert_eq!(reply, bad_request(message), "{line}");
    }
    assert_still_served(&mut client, "after-invalid").await;

    let _ = shutdown.send(());
    let _ = handle.await;
}

/// A line one byte over `MAX_CONTROL_LINE_BYTES` gets no reply and ends its
/// connection; the daemon keeps serving new connections.
#[tokio::test]
async fn an_over_size_line_closes_the_connection_without_a_reply() {
    let socket = temp_socket("lines-oversize");
    let (shutdown, handle) = spawn_server(&socket, DAEMON_VERSION).await;
    let mut client = connect(&socket).await;
    assert_still_served(&mut client, "before-oversize").await;

    // The daemon may close the connection before the whole line is written, so
    // a failed write is part of the expected outcome; the read side decides.
    let _ = client.send("x".repeat(MAX_CONTROL_LINE_BYTES + 1)).await;
    assert_eq!(
        guard_next(&mut client).await,
        None,
        "an over-size line ends the connection without a reply"
    );

    let mut fresh = connect(&socket).await;
    assert_still_served(&mut fresh, "after-oversize").await;

    let _ = shutdown.send(());
    let _ = handle.await;
}
