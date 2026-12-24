//! The transports that may answer for repository hook scripts.

// Rust guideline compliant 2026-06-26

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use protocol::method;
use serde_json::json;

use pohunek_daemon::catalog_anchor::CatalogTrust;
use pohunek_test_support::wait::wait_until;

use crate::package_methods::{
    call, checkout, connect_tcp, connect_unix, host_trusting, install_trusting_runtime, refused,
    spawn_servers_configured, spawn_servers_over, spawn_servers_trusting_repositories,
    start_named_session, DaemonLog, RUNTIME,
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
        r#""schema_version":27,"source":"manual"}"#,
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

/// A resume that cannot ask records its line with the session, so a later
/// inspect shows it too.
#[tokio::test]
async fn a_resume_records_the_line_about_scripts_that_are_off() {
    let servers = spawn_servers_trusting_repositories(
        "hooks-resume",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&[]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");
    let directory = checkout(root, "resumed", "https://github.com/acme/widgets.git");
    let session = start_named_session(&mut local, RUNTIME, &directory, None).await;
    let hooks = directory.join(".pohunek/hooks");
    std::fs::create_dir_all(&hooks).expect("create the hook directory");
    std::fs::write(hooks.join("session-start"), "true\n").expect("write the hook");

    let asking = json!({ "session_id": session, "ask_repo_hooks": true });
    // A resume of a live session is refused whatever the scripts' answer is.
    assert_eq!(
        refusal(&mut local, method::SESSION_RESUME, asking.clone()).await,
        "session_runtime_not_recoverable"
    );
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(session)).await;
    assert_eq!(
        refusal(&mut local, method::SESSION_RESUME, asking).await,
        protocol::HOOK_ANSWER_NEEDED_CODE
    );
    let _: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(session)).await;
    let inspected: protocol::SessionInfo =
        call(&mut local, method::SESSION_INSPECT, json!(session)).await;
    assert!(
        inspected.warnings.iter().any(|warning| warning
            .message
            .contains("Repository scripts are off until you allow them: session-start.")),
        "{:?}",
        inspected.warnings
    );
    let _: serde_json::Value = call(&mut local, method::SESSION_REMOVE, json!(session)).await;

    drop(local);
    servers.stop().await;
}

/// A resume that can ask, sent while a stop of the session is under way, waits
/// for the stop and then asks.
#[tokio::test]
async fn a_resume_sent_during_a_stop_asks_after_it() {
    // Longer than any hang guard, so the stop ends only when the test lets it.
    const HELD: Duration = Duration::from_secs(600);
    let servers = spawn_servers_configured("hooks-stop", Some(""), |config| {
        config.trusted_repositories = host_trusting(&[]);
        config.stop_grace = HELD;
        config.kill_reap_deadline = HELD;
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");
    // `agent-argv` is the program that runtime launches.
    let [program, started, stopping, release] =
        ["agent-argv", "started", "stopping", "release"].map(|name| root.join(name));
    nix::unistd::mkfifo(&release, nix::sys::stat::Mode::S_IRWXU).expect("create the FIFO");
    // On the stop signal the program says so and waits to be released.
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\ntrap ': > \"{}\"; read -r _ < \"{}\"; exit 0' TERM\n\
             : > \"{}\"\nsleep 900 &\nwait\n",
            stopping.display(),
            release.display(),
            started.display(),
        ),
    )
    .expect("write the program");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
        .expect("make the program executable");
    let directory = checkout(root, "stopped", "https://github.com/acme/widgets.git");
    let session = start_named_session(&mut local, RUNTIME, &directory, None).await;
    let hooks = directory.join(".pohunek/hooks");
    std::fs::create_dir_all(&hooks).expect("create the hook directory");
    std::fs::write(hooks.join("session-start"), "true\n").expect("write the hook");
    wait_until("the program traps the stop signal", || async {
        started.exists().then_some(())
    })
    .await;

    let mut other = connect_unix(&servers.socket).await;
    let mut stop = Box::pin(call::<_, protocol::SessionStopResult>(
        &mut local,
        method::SESSION_STOP,
        json!(session),
    ));
    tokio::select! {
        _ = &mut stop => panic!("the stop answered while the program holds it"),
        () = wait_until("the stop signals the program", || async {
            stopping.exists().then_some(())
        }) => {}
    }
    assert_eq!(servers.registry.lifecycle_claims(&session), 1, "the stop");
    let asking = json!({ "session_id": session, "ask_repo_hooks": true });
    let mut resume = Box::pin(refusal(&mut other, method::SESSION_RESUME, asking));
    tokio::select! {
        code = &mut resume => panic!("the resume answered during the stop: {code}"),
        () = wait_until("the resume waits behind the stop", || async {
            (servers.registry.lifecycle_claims(&session) == 2).then_some(())
        }) => {}
    }

    let released = tokio::task::spawn_blocking(move || std::fs::write(release, "\n"));
    let (stopped, code) = tokio::join!(stop, resume);
    released
        .await
        .expect("the release runs")
        .expect("release the program");
    assert!(stopped.stopped, "the stop ended the session");
    assert_eq!(code, protocol::HOOK_ANSWER_NEEDED_CODE);
    let _: serde_json::Value = call(&mut local, method::SESSION_REMOVE, json!(session)).await;

    drop((local, other));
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
