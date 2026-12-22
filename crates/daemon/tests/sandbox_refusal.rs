//! A daemon that cannot run a sandbox starts nothing for a request that asks
//! for one, whatever the client checked.

// Rust guideline compliant 2026-12-22

use protocol::method;
use serde_json::json;

use crate::package_methods::{call, connect_unix, refused, spawn_servers_over};

#[tokio::test]
async fn a_sandboxed_create_is_refused_and_leaves_no_session() {
    let servers = spawn_servers_over("sandbox-off", None).await;
    let mut local = connect_unix(&servers.socket).await;

    let capabilities: serde_json::Value = call(&mut local, method::HOST_INSPECT, json!({})).await;
    assert!(capabilities.get("session_new_sandbox_supported").is_none());

    let refusal = refused(
        &mut local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 80, "rows": 24, "sandbox": true}),
    )
    .await;
    assert_eq!(refusal.code, "session_new_sandbox_unsupported");

    let sessions: Vec<serde_json::Value> = call(&mut local, method::SESSION_LIST, json!({})).await;
    assert!(sessions.is_empty(), "{sessions:?}");
}
