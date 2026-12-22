//! A session with a sandbox never runs on the host.

// Rust guideline compliant 2026-12-22

use std::fs;
use std::io::Write as _;
use std::time::Duration;

use protocol::{SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider, SessionSandbox};

use super::super::tests::{
    hermetic_shell, temp_agent_that_exits_then_resumes, temp_dir, terminal_resumable_session,
};
use super::super::{SessionRegistry, SessionRegistryConfig};

#[cfg(unix)]
#[tokio::test]
async fn a_session_with_a_sandbox_is_not_resumed_on_the_host() {
    let marker = temp_dir("sandboxed-resume-marker").join("argv.txt");
    let claude_home = temp_dir("sandboxed-resume-claude");
    let (agents_dir, mut exit_gate) = temp_agent_that_exits_then_resumes(
        "sandboxed-resume",
        &marker,
        "native-fixture",
        &claude_home,
    );
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: hermetic_shell(),
        stop_grace: Duration::from_millis(50),
        agents_dir: Some(agents_dir),
        socket_path: Some("/run/pohunek/d.sock".into()),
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
        taken: None,
    }));
    let before = fs::read_to_string(&marker).expect("argv marker");

    let error = registry
        .resume(&done.id)
        .await
        .expect_err("a sandboxed session has nowhere to resume");

    assert_eq!(error.code, "sandbox_unavailable");
    assert_eq!(
        fs::read_to_string(&marker).expect("argv marker after the refusal"),
        before,
        "no process ran on the host"
    );
}
