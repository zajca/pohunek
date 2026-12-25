//! `session new --sandbox` against a scripted daemon: what is sent, and what a
//! host that is not ready refuses before anything is downloaded or created.

// Rust guideline compliant 2026-12-23

use std::sync::{Arc, Mutex};

use protocol::{
    method, ErrorClass, ProtocolError, SandboxDownload, SandboxPacking, SandboxSetupState,
    SandboxStatus, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use super::ready_for_create;
use crate::client::PinnedHost;
use crate::commands::session::{run_new, run_remove, NewArgs};
use crate::error::CliError;
use crate::target::Target;
use crate::test_daemon::ScriptedDaemon;

fn status(state: SandboxSetupState, downloads: Vec<SandboxDownload>) -> Value {
    serde_json::to_value(SandboxStatus {
        state,
        what: (state == SandboxSetupState::Unavailable).then(|| "no /dev/kvm".to_owned()),
        remedy: (state == SandboxSetupState::Unavailable).then(|| "add the group".to_owned()),
        version: None,
        downloads,
        tools_left_out: Vec::new(),
        limits: None,
        image: None,
        kernel_warning: None,
    })
    .expect("encode a status")
}

/// A download the client refuses to fetch, so that a test sees whether it tried.
fn download() -> SandboxDownload {
    SandboxDownload {
        url: "http://example.invalid/kernel".to_owned(),
        sha256: "0".repeat(64),
        bytes: 3 * 1024 * 1024,
        packing: SandboxPacking::Plain,
        files: Vec::new(),
    }
}

/// The methods a fixture daemon was asked, with their parameters.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// A daemon that runs sandboxes (or not) and answers `sandbox.status` with
/// `status`.
fn daemon(supported: bool, status: Value) -> (ScriptedDaemon, Seen) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let daemon = ScriptedDaemon::start(move |request| {
        record
            .lock()
            .expect("record")
            .push((request.method().to_owned(), request.params().clone()));
        match request.method() {
            method::HOST_INSPECT => json!({
                "daemon_version": "fixture",
                "protocol_version": PROTOCOL_VERSION.get(),
                "supported_agents": ["shell"],
                "runtimes": [],
                "git_available": true,
                "worktree_supported": true,
                "terminal_read_supported": true,
                "output_read_supported": true,
                "session_wait_supported": true,
                "session_new_cwd_supported": true,
                "session_new_sandbox_supported": supported
            }),
            method::SANDBOX_STATUS => status.clone(),
            _ => json!({}),
        }
    });
    (daemon, seen)
}

fn arguments() -> NewArgs {
    NewArgs {
        agent: "shell".to_owned(),
        name: None,
        cwd: None,
        cols: 80,
        rows: 24,
        project: Some("demo".to_owned()),
        repo: None,
        branch: None,
        base_branch: None,
        from_remote: false,
        reset_diverged: false,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        sandbox: true,
        sandbox_login: None,
        input: None,
        input_ack_timeout_ms: None,
        request_timeout_ms: None,
        request_id: None,
        meta: Vec::new(),
    }
}

/// The methods a run asked, without the handshake.
fn methods(seen: &Mutex<Vec<(String, Value)>>) -> Vec<String> {
    seen.lock()
        .expect("record")
        .iter()
        .map(|(method, _)| method.clone())
        .collect()
}

/// `--json` never asks, so these runs behave as a script does.
async fn create(daemon: &ScriptedDaemon) -> CliError {
    run_new("local", &daemon.paths, arguments(), true, false)
        .await
        .expect_err("the scripted daemon answers no session")
}

#[tokio::test]
async fn a_ready_host_is_asked_for_a_sandboxed_session() {
    let (daemon, seen) = daemon(true, status(SandboxSetupState::Ready, Vec::new()));

    create(&daemon).await;

    // The second inspection is the client's own gate on `session.new`.
    assert_eq!(
        methods(&seen),
        [
            method::HOST_INSPECT,
            method::SANDBOX_STATUS,
            method::HOST_INSPECT,
            method::SESSION_NEW
        ]
    );
    let params = seen.lock().expect("record")[3].1.clone();
    assert_eq!(params["sandbox"], true, "{params}");
}

#[tokio::test]
async fn a_host_that_cannot_run_one_creates_and_downloads_nothing() {
    for (state, downloads, remedy) in [
        (SandboxSetupState::Unavailable, Vec::new(), "add the group"),
        // Nobody to ask: the command is named instead.
        (
            SandboxSetupState::NotSetUp,
            vec![download()],
            "run `pohunek sandbox setup`",
        ),
    ] {
        let (daemon, seen) = daemon(true, status(state, downloads));

        let error = create(&daemon).await.to_protocol_error();

        assert_eq!(error.code, "sandbox_unavailable", "{error:?}");
        assert_eq!(error.recover.as_deref(), Some(remedy), "{error:?}");
        assert_eq!(
            methods(&seen),
            [method::HOST_INSPECT, method::SANDBOX_STATUS]
        );
    }
}

#[tokio::test]
async fn a_daemon_without_sandboxes_is_refused_before_any_question() {
    let (daemon, seen) = daemon(false, status(SandboxSetupState::Off, Vec::new()));

    let error = create(&daemon).await.to_protocol_error();

    assert_eq!(error.code, "session_new_sandbox_unsupported", "{error:?}");
    assert_eq!(methods(&seen), [method::HOST_INSPECT]);
}

/// A setup with nothing to download runs without a question, and a yes to the
/// question starts the download.
#[tokio::test]
async fn a_setup_runs_unasked_without_a_download_and_asked_with_one() {
    let (unasked, seen) = daemon(true, status(SandboxSetupState::NotSetUp, Vec::new()));
    let error = ready_for_create("local", &unasked.paths, None)
        .await
        .expect_err("the scripted setup answers no status");
    assert_eq!(
        methods(&seen),
        [method::SANDBOX_STATUS, method::SANDBOX_SETUP],
        "{error}"
    );

    let (asked, seen) = daemon(true, status(SandboxSetupState::NotSetUp, vec![download()]));
    let declined = ready_for_create("local", &asked.paths, Some(|_| false))
        .await
        .expect_err("declined");
    assert_eq!(declined.to_protocol_error().code, "sandbox_unavailable");
    let accepted = ready_for_create(
        "local",
        &asked.paths,
        Some(|question| question.contains("Download 3 MB")),
    )
    .await
    .expect_err("the address is refused");
    assert!(accepted.to_string().contains("not HTTPS"), "{accepted}");
    assert_eq!(
        methods(&seen),
        [method::SANDBOX_STATUS, method::SANDBOX_STATUS]
    );
}

/// A project that requires a sandbox gets the setup of `--sandbox` without the
/// flag: the create is refused once, the host is set up, and it is asked again.
#[tokio::test]
async fn a_required_project_is_set_up_for_without_the_flag() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let daemon = ScriptedDaemon::start_refusing(move |request| {
        record
            .lock()
            .expect("record")
            .push((request.method().to_owned(), request.params().clone()));
        match request.method() {
            method::SANDBOX_STATUS => Ok(status(SandboxSetupState::NotSetUp, Vec::new())),
            method::SANDBOX_SETUP => Ok(status(SandboxSetupState::Ready, Vec::new())),
            method::SESSION_NEW => Err(ProtocolError::new(
                ErrorClass::Daemon,
                "sandbox_unavailable",
                "the sandbox is not set up",
                None,
            )),
            _ => Ok(json!({})),
        }
    });
    let mut arguments = arguments();
    arguments.sandbox = false;

    let error = run_new("local", &daemon.paths, arguments, true, false)
        .await
        .expect_err("the fixture refuses both creates")
        .to_protocol_error();

    assert_eq!(error.code, "sandbox_unavailable", "{error:?}");
    let asked: Vec<String> = methods(&seen)
        .into_iter()
        .filter(|asked| asked != method::HOST_INSPECT)
        .collect();
    assert_eq!(
        asked,
        [
            method::SESSION_NEW,
            method::SANDBOX_STATUS,
            method::SANDBOX_SETUP,
            method::SESSION_NEW
        ]
    );
}

/// Only `--discard-work` asks the daemon to delete work of a sandbox.
#[tokio::test]
async fn only_the_flag_calls_the_removal_that_discards_work() {
    for (discard, expected) in [
        (false, method::SESSION_REMOVE),
        (true, method::SESSION_REMOVE_DISCARDING_WORK),
    ] {
        let (daemon, seen) = daemon(true, status(SandboxSetupState::Ready, Vec::new()));
        let target: Target = "s-1".parse().expect("a target");

        // The scripted answer is no removal result; only the request matters.
        let _ = run_remove(
            &PinnedHost::local(),
            &daemon.paths,
            &target,
            false,
            false,
            discard,
            false,
            true,
        )
        .await;

        assert_eq!(methods(&seen), [expected]);
    }
}

/// What a guest asked for is its own text: a control character in it never
/// reaches the owner's terminal.
#[test]
fn a_refused_connection_is_shown_quoted_on_its_own_row() {
    let sandbox: protocol::SessionSandbox = serde_json::from_value(json!({
        "provider": "firecracker",
        "kind": "vm",
        "network": "public",
        "attestation": "channel",
        "image": "0",
        "base_commit": "0123456789abcdef",
        "branch": "sandbox/one",
        "refused": [
            {"host": "a\u{1b}[31m", "port": 443, "reason": "not a name or an address"},
            {"host": "b.example", "reason": "the name is not listed"},
        ],
    }))
    .expect("a sandbox record");

    let shown = super::summary(&sandbox);

    assert!(!shown.contains('\u{1b}'), "{shown:?}");
    let rows: Vec<&str> = shown.lines().skip(1).collect();
    assert_eq!(
        rows,
        [
            r#"  refused: "a\u{1b}[31m" port 443: not a name or an address"#,
            r#"  refused: "b.example": the name is not listed"#,
        ]
    );
}
