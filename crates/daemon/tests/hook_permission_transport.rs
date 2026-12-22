//! The transports that may change the repository hook permission.

// Rust guideline compliant 2026-06-26

use protocol::method;
use serde_json::json;

use crate::package_methods::{
    call, connect_tcp, connect_unix, refused, spawn_servers_over, DaemonLog,
};

/// Error code of a method the remote transport does not serve.
const LOCAL_ONLY: &str = "local_only_method";

/// The repository hook permission is given and cleared on the local control
/// socket only; a remote connection is refused before anything changes.
#[tokio::test]
async fn the_hook_permission_is_changed_on_the_local_socket_only() {
    const ALLOWED: &str = concat!(
        r#"{"added_at":"2026-01-01T00:00:00Z","allowed_hooks":[{"event":"post-create","#,
        r#""sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}],"#,
        r#""git_common_dir":"/repo/.git","is_bare":false,"kind":"project","#,
        r#""last_used_at":"2026-01-01T00:00:00Z","repo_root":"/repo","#,
        r#""schema_version":25,"source":"manual"}"#,
        "\n",
    );
    let log = DaemonLog::start();
    let servers = spawn_servers_over("pkg-hooks", Some(ALLOWED)).await;
    let mut local = connect_unix(&servers.socket).await;
    let mut remote = connect_tcp(servers.addr).await;

    for (name, params) in [
        (
            method::PROJECT_ALLOW_HOOKS,
            json!({ "reference": "p", "hooks": [] }),
        ),
        (method::PROJECT_REVOKE_HOOKS, json!({ "reference": "p" })),
        (
            method::PROJECT_ANSWER_HOOKS,
            json!({ "reference": "p", "hooks": [], "allow": true }),
        ),
    ] {
        assert_eq!(
            refusal(&mut remote, name, params.clone()).await,
            LOCAL_ONLY,
            "{name}"
        );
        // The local socket reaches the handler, which knows no such project.
        assert_eq!(
            refusal(&mut local, name, params).await,
            "project_not_found",
            "{name}"
        );
    }
    assert_eq!(
        refusal(
            &mut remote,
            method::PROJECT_REVOKE_HOOKS,
            json!({ "reference": "repo" })
        )
        .await,
        LOCAL_ONLY
    );
    let shown: protocol::ProjectShowResult = call(
        &mut local,
        method::PROJECT_SHOW,
        json!({ "reference": "repo" }),
    )
    .await;
    assert_eq!(
        shown.project.allowed_hooks.len(),
        1,
        "the record is unchanged"
    );
    let audited: String = std::fs::read_dir(log.path())
        .expect("read the log directory")
        .map(|entry| {
            std::fs::read_to_string(entry.expect("a log file").path()).expect("read a log file")
        })
        .collect();
    assert!(
        audited.lines().any(|line| {
            line.contains("audit.session_change")
                && line.contains("project.revoke_hooks")
                && line.contains(LOCAL_ONLY)
        }),
        "no audit line of the refusal"
    );

    drop(remote);
    drop(local);
    servers.stop().await;
}

/// The wire error code of a refused call.
async fn refusal<S>(
    framed: &mut tokio_util::codec::Framed<S, tokio_util::codec::LinesCodec>,
    method: &str,
    params: serde_json::Value,
) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    refused(framed, method, params).await.code
}
