//! Raw-JSON helpers for the `stream_id` each `attach_ownership` client entry
//! carries in a `session.inspect` response. (#2792)

use super::*;

/// `ownership: take` claims the session from a connected owner over the
/// socket: the taker owns input and geometry, the displaced client stays
/// connected as a viewer and its bytes never reach the PTY. (#2533 O9)
#[tokio::test]
async fn attach_take_claims_ownership_from_a_connected_owner() {
    let socket = temp_socket("attach-take-claims");
    let config = SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", std::iter::empty::<&str>()),
        ..SessionRegistryConfig::default()
    };
    let (shutdown, handle, _) = spawn_server_with_config(&socket, "0.0.0", config).await;
    let mut control = connect(&socket).await;
    let created = create_session(&mut control, &socket).await;

    let first_params = SessionAttachParams {
        session_id: created.id.clone(),
        initial_dimensions: None,
        origin_session_id: None,
        origin_daemon_id: None,
        origin_worker_id: None,
        ownership: None,
        client_label: Some("cli-first".to_owned()),
        stream_format: None,
        resume: None,
    };
    let first: SessionAttachResult = serde_json::from_value(ok_payload(
        attach_session_full(&mut control, first_params).await,
    ))
    .expect("first attach result");
    assert_eq!(first.is_owner, Some(true), "the first auto attach owns");
    let mut owner_stream = open_attach_stream(&socket, &first.stream_id).await;
    let take_params = SessionAttachParams {
        session_id: created.id.clone(),
        initial_dimensions: None,
        origin_session_id: None,
        origin_daemon_id: None,
        origin_worker_id: None,
        ownership: Some(protocol::AttachOwnership::Take),
        client_label: Some("cli-taker".to_owned()),
        stream_format: None,
        resume: None,
    };
    let taken: SessionAttachResult = serde_json::from_value(ok_payload(
        attach_session_full(&mut control, take_params).await,
    ))
    .expect("take result");
    assert_eq!(taken.is_owner, Some(true), "take claims the role at once");
    let mut take_stream = open_attach_stream(&socket, &taken.stream_id).await;

    // The displaced owner stays connected as a viewer: its input is dropped
    // while the taker's reaches the PTY.
    owner_stream
        .write_all(b"printf 'OWNER-INPUT-%s\\n' LOST\n")
        .await
        .expect("send displaced owner input");
    take_stream
        .write_all(b"printf 'TAKER-INPUT-%s\\n' WON\n")
        .await
        .expect("send taker input");
    let bytes = read_until_marker(&mut take_stream, b"TAKER-INPUT-WON").await;
    assert!(
        !bytes
            .windows(b"OWNER-INPUT-LOST".len())
            .any(|window| window == b"OWNER-INPUT-LOST"),
        "the displaced owner's input never reached the PTY: {}",
        String::from_utf8_lossy(&bytes)
    );

    let inspected = inspect_session(&mut control, &created.id).await;
    let ownership = inspected.attach_ownership.expect("ownership view");
    assert_eq!(
        ownership.clients.len(),
        2,
        "both clients stay connected after the take"
    );
    assert_eq!(
        ownership
            .owner
            .as_ref()
            .and_then(|owner| owner.client_label.as_deref()),
        Some("cli-taker"),
        "the taker owns the session"
    );
    assert!(
        ownership
            .clients
            .iter()
            .any(|client| client.client_label.as_deref() == Some("cli-first")),
        "the displaced owner stays listed as a connected client"
    );

    assert_clients_name_their_stream_ids(&mut control, &created.id, &taken, &first).await;

    let _ = shutdown.send(());
    let _ = handle.await;
}

/// The `attach_ownership` object of a `session.inspect` response, read as raw
/// JSON so the assertions check the wire shape rather than the typed struct.
pub(super) async fn inspect_attach_ownership_raw(
    framed: &mut Framed<UnixStream, LinesCodec>,
    id: &SessionId,
) -> Value {
    let req = Request::make(
        "session-inspect-raw",
        method::SESSION_INSPECT,
        serde_json::to_value(id).expect("serialize id"),
    );
    let payload = ok_payload(exchange(framed, &req).await);
    payload
        .get("attach_ownership")
        .cloned()
        .expect("attach_ownership on the inspect response")
}

/// The `clients` entry whose `stream_id` is `stream_id`.
pub(super) fn client_entry_by_stream_id<'a>(ownership: &'a Value, stream_id: &str) -> &'a Value {
    ownership["clients"]
        .as_array()
        .expect("clients array")
        .iter()
        .find(|entry| entry["stream_id"].as_str() == Some(stream_id))
        .unwrap_or_else(|| panic!("no clients entry with stream_id {stream_id}: {ownership}"))
}

/// Assert the raw `attach_ownership` of a session where `taken` owns and
/// `first` is a viewer: each client finds its own entry by the stream id its
/// attach returned, and a pending `take` (role held, token not redeemed) is
/// neither listed nor named on the owner entry.
pub(super) async fn assert_clients_name_their_stream_ids(
    control: &mut Framed<UnixStream, LinesCodec>,
    session_id: &SessionId,
    taken: &SessionAttachResult,
    first: &SessionAttachResult,
) {
    let raw = inspect_attach_ownership_raw(control, session_id).await;
    assert_eq!(
        client_entry_by_stream_id(&raw, &taken.stream_id)["owner"],
        Value::Bool(true),
        "the taker reads owner=true on its own entry"
    );
    assert_eq!(
        client_entry_by_stream_id(&raw, &first.stream_id)["owner"],
        Value::Bool(false),
        "the displaced owner reads owner=false on its own entry"
    );
    for entry in raw["clients"].as_array().expect("clients array") {
        let id = entry["stream_id"].as_str().expect("entry stream_id");
        assert!(
            id == taken.stream_id || id == first.stream_id,
            "an entry names a stream nobody minted: {id}"
        );
    }

    let pending_params = SessionAttachParams {
        session_id: session_id.clone(),
        initial_dimensions: None,
        origin_session_id: None,
        origin_daemon_id: None,
        origin_worker_id: None,
        ownership: Some(protocol::AttachOwnership::Take),
        client_label: Some("cli-pending".to_owned()),
        stream_format: None,
        resume: None,
    };
    let pending: SessionAttachResult = serde_json::from_value(ok_payload(
        attach_session_full(control, pending_params).await,
    ))
    .expect("pending take result");
    let raw = inspect_attach_ownership_raw(control, session_id).await;
    assert!(
        raw["owner"].get("stream_id").is_none(),
        "the owner entry never names a stream id: {raw}"
    );
    assert!(
        raw["clients"]
            .as_array()
            .expect("clients array")
            .iter()
            .all(|entry| entry["stream_id"].as_str() != Some(pending.stream_id.as_str())),
        "an unredeemed token is not listed: {raw}"
    );
}
