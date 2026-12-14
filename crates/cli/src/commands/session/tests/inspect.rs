//! Human `session inspect` rendering: the field/value table and its rows.
//!
//! A submodule of the `session` test module, so the fixtures and rendering
//! helpers of the tests stay reachable through `super`.

// Rust guideline compliant 2026-12-14

use super::*;

#[test]
fn renders_inspect_field_value_table() {
    let output = render_inspect_human(&running_session("s-42"));

    assert!(has_row(&output, "FIELD", "VALUE"));
    assert!(has_row(&output, "id", "s-42"));
    assert!(has_row(&output, "external", "no"));
    assert!(has_row(&output, "read_only", "no"));
    assert!(has_row(&output, "agent", "shell"));
    assert!(has_row(&output, "state", "running"));
    assert!(has_row(&output, "activity", "-"));
    assert!(has_row(&output, "state_source", "process"));
    assert!(has_row(&output, "native_session_id", "<none>"));
    assert!(has_row(&output, "native_binding", "no"));
    assert!(has_row(&output, "exit_code", "<none>"));
    assert!(has_row(&output, "repo", "<none>"));
    assert!(has_row(&output, "branch", "<none>"));
    assert!(has_row(&output, "worktree_path", "<none>"));
    assert!(has_row(&output, "warnings", "-"));
}

#[test]
fn renders_external_read_only_in_inspect_table() {
    let mut session = running_session("ext-42");
    session.external = Some(true);

    let output = render_inspect_human(&session);

    assert!(has_row(&output, "external", "yes"));
    assert!(has_row(&output, "read_only", "yes"));
}

#[test]
fn renders_native_session_id_and_binding_when_captured() {
    let mut session = running_session("s-42");
    session.native_session_id = Some("native-abc".to_owned());

    let output = render_inspect_human(&session);

    assert!(has_row(&output, "native_session_id", "native-abc"));
    assert!(has_row(&output, "native_binding", "yes"));
}

#[test]
fn terminal_session_still_shows_captured_native_binding() {
    for state in [
        SessionState::Stopped,
        SessionState::Done,
        SessionState::Failed,
    ] {
        let mut session = running_session("s-42");
        session.native_session_id = Some("native-abc".to_owned());
        session.state = state;

        let output = render_inspect_human(&session);

        assert!(
            has_row(&output, "native_session_id", "native-abc"),
            "native id stays visible in state {state:?}: {output}"
        );
        assert!(
            has_row(&output, "native_binding", "yes"),
            "the native binding remains visible in state {state:?}: {output}"
        );
    }
}

#[test]
fn renders_active_agent_fields_in_session_inspect_table() {
    let mut session = running_session("s-42");
    session.active_agent = Some("codex".to_owned());
    session.active_agent_base = Some(protocol::RuntimeRef::codex());
    session.active_agent_pid = Some(9001);
    session.active_agent_session_id = Some("codex-native".to_owned());
    session.active_agent_session_path = Some("/work/codex/session.json".to_owned());

    let output = render_inspect_human(&session);

    assert!(has_row(&output, "agent", "shell"));
    assert!(has_row(&output, "active_agent", "codex"));
    assert!(has_row(&output, "active_base", "codex"));
    assert!(has_row(&output, "active_pid", "9001"));
    assert!(has_row(&output, "active_native_session_id", "codex-native"));
    assert!(has_row(
        &output,
        "active_native_session_path",
        "/work/codex/session.json"
    ));
    assert!(has_row(&output, "native_session_id", "<none>"));
}

#[test]
fn list_spells_out_the_recovery_hint_of_a_native_recovery_warning() {
    let mut session = running_session("s-lost");
    session.warnings = vec![SessionWarning {
        kind: SessionWarningKind::NativeRecovery,
        message: "native recovery is unavailable: start a new session".to_owned(),
        detail: Some("native session id: native-1".to_owned()),
    }];
    let clean = running_session("s-clean");

    let output = render_list_human(&[session, clean]);

    assert!(
        output.contains(
            "warning [native_recovery] s-lost: native recovery is unavailable: start a new session"
        ),
        "list must carry the recovery hint: {output}"
    );
    assert!(!output.contains("s-clean:"), "{output}");
}

#[test]
fn renders_worktree_fields_and_warning_detail_in_inspect() {
    let mut session = running_session("s-42");
    session.repo = Some(PathBuf::from("/workspace/project"));
    session.branch = Some("feature/login".to_owned());
    session.worktree_path = Some(PathBuf::from("/data/worktrees/s-42-project-feature-login"));
    session.cwd = session.worktree_path.clone().expect("worktree path");
    session.warnings = vec![SessionWarning {
        kind: SessionWarningKind::BaseBranchFallback,
        message: "Requested base branch \"release\" not found; used \"main\".".to_owned(),
        detail: Some("git rev-parse failed".to_owned()),
    }];

    let output = render_inspect_human(&session);

    assert!(has_row(&output, "repo", "/workspace/project"));
    assert!(has_row(&output, "branch", "feature/login"));
    assert!(has_row(
        &output,
        "worktree_path",
        "/data/worktrees/s-42-project-feature-login"
    ));
    assert!(has_row(&output, "warnings", "1"));
    assert!(
        output.contains("warning [base_branch_fallback]:"),
        "inspect must detail the warning: {output}"
    );
    assert!(
        output.contains("detail: git rev-parse failed"),
        "inspect must show warning detail: {output}"
    );
}

#[test]
fn renders_cwd_source_and_worktree_drift_in_inspect() {
    let mut session = running_session("s-42");
    session.cwd_source = Some(protocol::CwdSource::Osc7);
    session.worktree_path = Some(PathBuf::from("/data/worktrees/s-42-project-feature-login"));
    session.cwd = PathBuf::from("/workspace/project");

    let output = render_inspect_human(&session);

    assert!(has_row(&output, "cwd_source", "osc7"));
    assert!(has_row(&output, "worktree_drift", "yes"));
}

#[test]
fn renders_the_attach_ownership_row_from_the_daemon_view() {
    let mut session = running_session("s-42");
    session.attach_ownership = Some(protocol::SessionAttachOwnership {
        owner: Some(protocol::SessionAttachClient {
            client_label: Some("terminal-a".to_owned()),
            since_ms: 1,
            owner: true,
            connected: true,
            stream_id: None,
        }),
        clients: vec![
            protocol::SessionAttachClient {
                client_label: Some("terminal-a".to_owned()),
                since_ms: 1,
                owner: true,
                connected: true,
                stream_id: Some("a-1".to_owned()),
            },
            protocol::SessionAttachClient {
                client_label: None,
                since_ms: 2,
                owner: false,
                connected: true,
                stream_id: Some("a-2".to_owned()),
            },
        ],
    });

    let output = render_inspect_human(&session);

    assert!(
        output
            .lines()
            .any(|line| line.starts_with("attach_ownership")
                && line.ends_with("terminal-a (2 attached)")),
        "inspect must show the owner and the attached client count: {output}"
    );
}

#[test]
fn renders_no_attach_ownership_row_without_a_view() {
    let output = render_inspect_human(&running_session("s-42"));

    assert!(
        output
            .lines()
            .any(|line| line.starts_with("attach_ownership") && line.ends_with("<none>")),
        "a daemon that reports no view must render an explicit <none>: {output}"
    );
}
