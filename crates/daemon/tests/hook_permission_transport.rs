//! The transports that may answer for repository hook scripts.

// Rust guideline compliant 2026-06-26

use protocol::method;
use serde_json::json;

use crate::package_methods::{
    call, connect_tcp, connect_unix, refused, spawn_servers_over, DaemonLog,
};

/// Error code of a method the remote transport does not serve.
const LOCAL_ONLY: &str = "local_only_method";

/// The answer on repository hook scripts is recorded from the local control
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

    let answer = json!({ "reference": "p", "hooks": [], "allow": false });
    assert_eq!(
        refusal(&mut remote, method::PROJECT_ANSWER_HOOKS, answer.clone()).await,
        LOCAL_ONLY
    );
    // The local socket reaches the handler, which knows no such project.
    assert_eq!(
        refusal(&mut local, method::PROJECT_ANSWER_HOOKS, answer).await,
        "project_not_found"
    );
    let allowed = json!([{ "event": "post-create", "sha256": "a".repeat(64) }]);
    assert_eq!(
        refusal(
            &mut remote,
            method::PROJECT_ANSWER_HOOKS,
            json!({ "reference": "repo", "hooks": allowed, "allow": false })
        )
        .await,
        LOCAL_ONLY
    );
    let shown: protocol::HookReview = call(
        &mut local,
        method::PROJECT_HOOK_SCRIPTS,
        json!({ "reference": "repo", "checkout": "/" }),
    )
    .await;
    assert!(shown.answerable, "the owner on the local socket");
    let store = servers.store.as_ref().expect("a metadata store");
    let stored = std::fs::read_to_string(store).expect("read the store");
    assert!(
        stored.contains(&"a".repeat(64)) && !stored.contains("declined_hooks"),
        "the record is unchanged: {stored}"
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
                && line.contains("project.answer_hooks")
                && line.contains(LOCAL_ONLY)
        }),
        "no audit line of the refusal"
    );

    drop(remote);
    drop(local);
    servers.stop().await;
}

/// A start that asks for the question is refused for an answer on the local
/// socket only; over a remote connection the flag has no effect and nothing is
/// recorded.
#[tokio::test]
async fn a_remote_start_is_never_refused_for_an_answer() {
    let repository = pohunek_test_support::tempdir().expect("create the repository");
    let hooks = repository.path().join(".pohunek/hooks");
    std::fs::create_dir_all(&hooks).expect("create the hook directory");
    std::fs::write(hooks.join("session-start"), "#!/bin/sh\ntrue\n").expect("write the hook");
    let initialized = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(repository.path())
        .status()
        .expect("run git init");
    assert!(initialized.success(), "git init");
    let servers = spawn_servers_over("hooks-ask", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let mut remote = connect_tcp(servers.addr).await;
    let asking = json!({
        "agent": "shell",
        "cwd": repository.path(),
        "cols": 80,
        "rows": 24,
        "ask_repo_hooks": true,
    });

    assert_eq!(
        refusal(&mut local, method::SESSION_NEW, asking.clone()).await,
        protocol::HOOK_ANSWER_NEEDED_CODE
    );
    let started: protocol::SessionNewResult = call(&mut remote, method::SESSION_NEW, asking).await;
    assert!(
        started.session.warnings.iter().any(|warning| warning
            .message
            .contains("Repository scripts are off until you allow them: session-start.")),
        "{:?}",
        started.session.warnings
    );
    let _removed: serde_json::Value = call(
        &mut local,
        method::SESSION_REMOVE,
        json!(started.session.id.0),
    )
    .await;
    let store = servers.store.as_ref().expect("a metadata store");
    let stored = std::fs::read_to_string(store).expect("read the store");
    assert!(
        !stored.contains("allowed_hooks") && !stored.contains("declined_hooks"),
        "nothing was recorded: {stored}"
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
