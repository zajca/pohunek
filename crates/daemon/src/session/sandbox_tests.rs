//! A session with a sandbox never runs on the host.

// Rust guideline compliant 2026-12-22

use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use protocol::{
    SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider, SessionId,
    SessionRetentionHold, SessionSandbox,
};
use time::OffsetDateTime;

use super::super::hooks::SessionHookRequest;
use super::super::tests::{
    hermetic_shell, temp_agent_that_exits_then_resumes, temp_dir, terminal_resumable_session,
};
use super::super::{SessionRegistry, SessionRegistryConfig, UnconfirmedCleanup};
use crate::worktree::HookEvent;

/// A finished session of a registry without a sandbox host, whose record says
/// it has one; with the file the program of the session wrote its runs to.
#[cfg(unix)]
async fn finished_sandboxed_session(tag: &str) -> (SessionRegistry, SessionId, PathBuf) {
    let marker = temp_dir(&format!("{tag}-marker")).join("argv.txt");
    let claude_home = temp_dir(&format!("{tag}-claude"));
    let (agents_dir, mut exit_gate) =
        temp_agent_that_exits_then_resumes(tag, &marker, "native-fixture", &claude_home);
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: hermetic_shell(),
        stop_grace: Duration::from_millis(50),
        agents_dir: Some(agents_dir),
        socket_path: Some("/run/pohunek/d.sock".into()),
        config_dir: Some(temp_dir(&format!("{tag}-config"))),
        ..SessionRegistryConfig::default()
    });
    let done = terminal_resumable_session(&registry, &mut exit_gate, &claude_home).await;
    exit_gate.flush().expect("flush the gate");
    registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&done.id)
        .expect("the finished session")
        .info
        .sandbox = Some(Box::new(SessionSandbox {
        provider: SandboxProvider::Firecracker,
        kind: SandboxKind::Vm,
        network: SandboxNetwork::Public,
        attestation: SandboxAttestation::Channel,
        login: None,
        image: "0".repeat(64),
        base_commit: "0".repeat(40),
        branch: "sandbox/test".to_owned(),
        result: None,
        fully_exported: false,
        only_memory_left: false,
        taken: None,
        refused: Vec::new(),
    }));
    (registry, done.id, marker)
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_with_a_sandbox_is_not_resumed_on_the_host() {
    let (registry, id, marker) = finished_sandboxed_session("sandboxed-resume").await;
    let before = fs::read_to_string(&marker).expect("argv marker");

    let error = registry
        .resume(&id)
        .await
        .expect_err("a sandboxed session has nowhere to resume");

    assert_eq!(error.code, "sandbox_unavailable");
    assert_eq!(
        fs::read_to_string(&marker).expect("argv marker after the refusal"),
        before,
        "no process ran on the host"
    );
}

/// Work in a sandbox is deleted only on request, never by a sweep, and a
/// sandbox that cannot be released keeps its session listed.
#[cfg(unix)]
#[tokio::test]
async fn a_session_whose_sandbox_holds_work_is_kept() {
    let (registry, id, _marker) = finished_sandboxed_session("sandboxed-remove").await;

    let refused = registry.remove(&id).await.expect_err("work would be lost");
    assert_eq!(refused.code, "sandbox_work_not_taken", "{refused:?}");

    let swept = registry
        .sweep_retention_at(
            &protocol::SessionRetentionParams::default(),
            None,
            OffsetDateTime::now_utc() + time::Duration::days(40),
        )
        .await
        .expect("sweep");
    assert_eq!(swept.removed, 0, "{swept:?}");
    assert_eq!(
        swept.sessions.first().and_then(|candidate| candidate.hold),
        Some(SessionRetentionHold::SandboxWork),
        "{swept:?}"
    );

    let unreleased = registry
        .remove_discarding_work(&id, UnconfirmedCleanup::Refuse)
        .await
        .expect_err("no sandbox host can release it");
    assert_eq!(unreleased.code, "sandbox_unavailable", "{unreleased:?}");
    assert!(
        registry.list().await.iter().any(|session| session.id == id),
        "the session stays"
    );
}

/// A directory the program of a sandbox names is one of its guest: the host
/// neither looks it up nor moves the session there.
#[cfg(unix)]
#[tokio::test]
async fn a_directory_a_sandboxed_program_names_does_not_move_the_session() {
    let (registry, id, _marker) = finished_sandboxed_session("sandboxed-cwd").await;
    let before = registry.inspect(&id).await.expect("the session").cwd;
    // An ended session never moves; only a running one would.
    registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&id)
        .expect("the session")
        .info
        .state = protocol::SessionState::Running;
    let elsewhere = temp_dir("sandboxed-cwd-elsewhere");

    registry
        .record_cwd_hint(&id, elsewhere.display().to_string())
        .await;

    let after = registry.inspect(&id).await.expect("the session").cwd;
    assert_eq!(after, before);
}

/// The owner's hooks of a sandboxed session run in the home, not where its
/// directory in the guest would be on the host.
#[cfg(unix)]
#[tokio::test]
async fn a_hook_of_a_sandboxed_session_runs_in_the_home() {
    use std::os::unix::fs::PermissionsExt as _;

    let (registry, id, _marker) = finished_sandboxed_session("sandboxed-hook").await;
    let info = registry.inspect(&id).await.expect("the session");
    let out = temp_dir("sandboxed-hook-out").join("cwd");
    let hooks = registry.config_dir().expect("configured").join("hooks");
    fs::create_dir_all(&hooks).expect("create the hooks directory");
    let script = hooks.join("session-stop");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\npwd -P > '{0}.part' && mv '{0}.part' '{0}'\n",
            out.display()
        ),
    )
    .expect("write the hook");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("make it run");

    registry.spawn_session_hook(SessionHookRequest::of(HookEvent::SessionStop, &info));

    pohunek_test_support::wait::wait_until("the hook ran", || async {
        out.is_file().then_some(())
    })
    .await;
    let home = std::env::var_os("HOME").expect("a home");
    let home = fs::canonicalize(home).expect("resolve the home");
    let ran_in = fs::read_to_string(&out).expect("read the hook's directory");
    assert_eq!(ran_in.trim_end(), home.display().to_string());
}
