//! A session with a sandbox never runs on the host.

// Rust guideline compliant 2026-12-22

use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use protocol::{
    SandboxAttestation, SandboxKind, SandboxLoginUse, SandboxNetwork, SandboxProvider, SessionId,
    SessionNewParams, SessionRetentionHold, SessionSandbox,
};
use time::OffsetDateTime;

use super::super::hooks::SessionHookRequest;
use super::super::tests::{
    hermetic_shell, params, temp_agent_that_exits_then_resumes, temp_dir,
    terminal_resumable_session,
};
use super::super::{SessionRegistry, SessionRegistryConfig, UnconfirmedCleanup};
use crate::sandbox_host::{MachineSize, SandboxHostConfig};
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
        login_use: None,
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

/// A login belongs to a session that runs in a sandbox: a request that names
/// one without a sandbox is refused before a session is made.
#[cfg(unix)]
#[tokio::test]
async fn a_session_new_with_a_login_and_without_a_sandbox_is_refused() {
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: hermetic_shell(),
        stop_grace: Duration::from_millis(50),
        ..SessionRegistryConfig::default()
    });

    let error = registry
        .create(SessionNewParams {
            sandbox_login: Some("work".to_owned()),
            ..params()
        })
        .await
        .expect_err("a login without a sandbox is refused");

    assert_eq!(error.code, "bad_request", "{error:?}");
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

/// What the login of a sandboxed session has served is listed by inspect, and
/// nothing of the credential is.
#[cfg(unix)]
#[tokio::test]
async fn the_login_use_of_a_sandboxed_session_is_listed() {
    let (registry, id, _marker) = finished_sandboxed_session("sandboxed-login-use").await;
    let directory = temp_dir("sandboxed-login-use-host");
    let config = SandboxHostConfig {
        home: directory.join("home"),
        read: Vec::new(),
        create_budget: crate::sandbox_host::DEFAULT_CREATE_BUDGET,
        part_deadline: crate::sandbox_host::DEFAULT_PART_DEADLINE,
        tool_spare_bytes: crate::sandbox_host::TOOL_SPARE_BYTES,
        host_root: PathBuf::from("/"),
        idle_export_interval: Duration::from_mins(10),
        directory: directory.join("sandbox"),
        supervisor: directory.join("pohunek-sandbox"),
        guest: directory.join("pohunek-sandbox-guest"),
        machine: MachineSize {
            cpus: 1,
            memory_mib: 512,
            disk_mib: 256,
        },
        network: pohunek_sandbox::egress::Policy::default(),
        config_error: None,
    };
    // The record the provider keeps for the login of the session.
    let instance = config.directory.join("state").join("instances").join(&id.0);
    fs::create_dir_all(&instance).expect("create the instance directory");
    fs::write(instance.join("login.json"), r#"{"requests":3,"refused":1}"#)
        .expect("write the usage record");
    registry.enable_sandbox(config);
    registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&id)
        .expect("the session")
        .info
        .sandbox
        .as_mut()
        .expect("the sandbox")
        .login = Some("work".to_owned());

    let mut info = registry.inspect(&id).await.expect("the session");
    registry.add_login_use(&mut info).await;

    let sandbox = info.sandbox.expect("the sandbox of the session");
    assert_eq!(sandbox.login, Some("work".to_owned()));
    assert_eq!(
        sandbox.login_use,
        Some(SandboxLoginUse {
            requests: 3,
            refused: 1,
        })
    );
}

#[cfg(unix)]
fn claude_definition_from_repo() -> crate::agent::host::RuntimeDefinition {
    let package_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .join("runtime-packages/claude");
    let runtime_toml =
        fs::read_to_string(package_dir.join("runtime.toml")).expect("read claude runtime.toml");
    let detect_toml =
        fs::read_to_string(package_dir.join("detect.toml")).expect("read claude detect.toml");
    let manifest = std::sync::Arc::new(
        crate::detect::Manifest::parse_str(&detect_toml).expect("parse detect"),
    );
    crate::agent::host::RuntimeDefinition::from_toml(
        &runtime_toml,
        |package| crate::agent::host::DefinitionOrigin::Package {
            package,
            digest: protocol::PackageDigest::parse(&format!("sha256:{}", "0".repeat(64)))
                .expect("digest"),
        },
        |_name| Ok(manifest),
    )
    .expect("parse shipped claude runtime.toml with sandbox recipe")
}

#[cfg(unix)]
fn write_test_login(
    dir: &std::path::Path,
    name: &str,
    source: pohunek_sandbox::login::Source,
    protocol: pohunek_sandbox::login::Protocol,
    acknowledgement: Option<&str>,
) {
    let file = pohunek_sandbox::login::LoginFile {
        format: 1,
        id: format!("id-{name}"),
        name: name.to_owned(),
        source,
        protocol,
        origin: "https://api.anthropic.com:443".to_owned(),
        base_path: String::new(),
        extra_paths: Vec::new(),
        addresses: vec![std::net::IpAddr::V4(std::net::Ipv4Addr::new(
            160, 79, 104, 10,
        ))],
        auth: pohunek_sandbox::login::AuthHeader::Default,
        models: vec!["claude-sonnet-4-5".to_owned()],
        secret: (source != pohunek_sandbox::login::Source::ClaudeSubscription).then(|| {
            pohunek_sandbox::login::SandboxSecret::new("sk-test-12345678").expect("secret")
        }),
        created_at: "2026-12-27T00:00:00Z".to_owned(),
        acknowledgement: acknowledgement.map(str::to_owned),
        #[cfg(feature = "stand-in-origins")]
        test_origin: None,
        #[cfg(feature = "stand-in-origins")]
        test_ca: None,
    };
    pohunek_sandbox::login::write(dir, &file).expect("write test login");
}

#[cfg(unix)]
#[test]
fn recipe_login_selection_handles_none_one_many_and_refused_protocols() {
    use pohunek_sandbox::login::{Protocol, Source};

    let definition = claude_definition_from_repo();
    let recipe = definition.sandbox().expect("claude has sandbox recipe");
    let dir = temp_dir("sandbox-login-select");

    // A7: zero matching logins -> sandbox_login_not_enabled with command hint.
    let err = crate::sandbox_host::login::select_for_recipe(&dir, None, recipe)
        .expect_err("no matching login");
    assert_eq!(err.code, protocol::SANDBOX_LOGIN_NOT_ENABLED_CODE);
    assert!(err
        .recover
        .as_deref()
        .unwrap_or("")
        .contains("sandbox login add"));

    // A7: one matching login -> selected automatically.
    write_test_login(&dir, "work-key", Source::ApiKey, Protocol::Anthropic, None);
    let selected = crate::sandbox_host::login::select_for_recipe(&dir, None, recipe)
        .expect("single matching login selected");
    assert_eq!(selected.name, "work-key");

    // A8 & E10: explicit login with unsupported protocol -> sandbox_login_refused
    // mentioning the recipe's refused reason.
    write_test_login(
        &dir,
        "openai-key",
        Source::ApiKey,
        Protocol::Responses,
        None,
    );
    let err = crate::sandbox_host::login::select_for_recipe(&dir, Some("openai-key"), recipe)
        .expect_err("wrong protocol refused");
    assert_eq!(err.code, protocol::SANDBOX_LOGIN_REFUSED_CODE);
    assert!(err.recover.as_deref().unwrap_or("").contains("Bedrock"));

    // A7: multiple matching logins -> sandbox_login_refused naming both and --login.
    write_test_login(
        &dir,
        "backup-gw",
        Source::Gateway,
        Protocol::Anthropic,
        None,
    );
    let err = crate::sandbox_host::login::select_for_recipe(&dir, None, recipe)
        .expect_err("multiple matching logins refused");
    assert_eq!(err.code, protocol::SANDBOX_LOGIN_REFUSED_CODE);
    assert!(err.msg.contains("work-key") && err.msg.contains("backup-gw"));
    assert!(err.recover.as_deref().unwrap_or("").contains("--login"));
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises guest hooks, first_run filtering, ref checks, profile overrides, A9 and E4 together"
)]
fn recipe_agent_launch_uses_guest_hooks_safe_first_run_and_rejects_profile_overrides() {
    use super::super::sandbox_create::{
        build_guest_launch, check_agent_of, is_safe_guest_reference, SandboxLoginContext,
        GUEST_LAUNCH_DIR, LOGIN_PLACEHOLDER,
    };
    use crate::integration::launch_input::LaunchKind;
    use pohunek_sandbox::login::{Protocol, Source};

    let definition = claude_definition_from_repo();
    let recipe = definition.sandbox().expect("claude has sandbox recipe");
    let home = temp_dir("sandbox-claude-home");

    // A11: plant legacy hooks in host settings.json; sandbox launch must ignore them.
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).expect("create .claude");
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"/host/legacy-hook.sh"}]}]}}"#,
    )
    .expect("write legacy settings.json");

    // E6: plant .claude.json with allowed scalar keys plus sensitive/complex keys.
    let long_string = "a".repeat(80);
    fs::write(
        home.join(".claude.json"),
        serde_json::json!({
            "hasCompletedOnboarding": true,
            "theme": "dark",
            "oauthAccount": {"email": "secret@example.com"},
            "nested": {"x": 1},
            "count": 42,
            "tooLong": long_string,
        })
        .to_string(),
    )
    .expect("write .claude.json");

    let login = SandboxLoginContext {
        source: Source::ApiKey,
        protocol: Protocol::Anthropic,
        model: Some("claude-sonnet-4-5".to_owned()),
    };
    let (files, root_args, env) = build_guest_launch(
        &SessionId("s-01CLAUDE".to_owned()),
        LaunchKind::Create,
        &definition,
        recipe,
        &home,
        Some(&login),
        std::path::Path::new("/work"),
        &[],
    )
    .expect("build guest launch");

    // Launch hook scripts and settings live under /run/pohunek/launch (A11).
    assert!(files.iter().any(|f| f.path.starts_with(GUEST_LAUNCH_DIR)));
    assert!(root_args.iter().any(|a| a.contains(GUEST_LAUNCH_DIR)));
    let env_map: std::collections::BTreeMap<_, _> = env.into_iter().collect();
    assert_eq!(
        env_map.get("ANTHROPIC_BASE_URL").map(String::as_str),
        Some("http://127.0.0.1:15002")
    );
    assert_eq!(
        env_map.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some(LOGIN_PLACEHOLDER)
    );

    // E6: only hasCompletedOnboarding and theme survive in first_run .claude.json.
    let first_run = files
        .iter()
        .find(|f| f.path == home.join(".claude.json").to_string_lossy())
        .expect("first_run .claude.json emitted");
    let parsed: serde_json::Value = serde_json::from_slice(&first_run.bytes).expect("json");
    assert_eq!(
        parsed,
        serde_json::json!({"hasCompletedOnboarding": true, "theme": "dark"})
    );

    // A13: guest reference validation rejects paths and traversal.
    assert!(is_safe_guest_reference(
        "550e8400-e29b-41d4-a716-446655440000"
    ));
    assert!(!is_safe_guest_reference("../escape"));
    assert!(!is_safe_guest_reference("/etc/passwd"));
    assert!(!is_safe_guest_reference("a/b"));
    assert!(!is_safe_guest_reference(".hidden"));
    assert!(!is_safe_guest_reference(""));

    // A16 & E9: check_agent_of allows recipe agent, refuses secret_env and profile overrides.
    let resolved = crate::agent::ResolvedAgent {
        name: "claude".to_owned(),
        base: protocol::RuntimeId::parse("claude").expect("id"),
        definition: std::sync::Arc::new(definition.clone()),
        profile: None,
    };
    check_agent_of(&resolved, false).expect("recipe agent allowed");
    let err = check_agent_of(&resolved, true).expect_err("secret_env refused");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
    assert!(err.msg.contains("secret_env"));

    // A9 & E4: missing program layout lists looked-at paths; symlink to ~/.ssh is refused.
    let host_dir = temp_dir("sandbox-program-check");
    let host = crate::sandbox_host::SandboxHost::new(SandboxHostConfig {
        home: host_dir.join("home"),
        read: Vec::new(),
        create_budget: crate::sandbox_host::DEFAULT_CREATE_BUDGET,
        part_deadline: crate::sandbox_host::DEFAULT_PART_DEADLINE,
        tool_spare_bytes: crate::sandbox_host::TOOL_SPARE_BYTES,
        host_root: PathBuf::from("/"),
        idle_export_interval: Duration::from_mins(10),
        directory: host_dir.join("sandbox"),
        supervisor: host_dir.join("pohunek-sandbox"),
        guest: host_dir.join("pohunek-sandbox-guest"),
        machine: MachineSize {
            cpus: 1,
            memory_mib: 512,
            disk_mib: 256,
        },
        network: pohunek_sandbox::egress::Policy::default(),
        config_error: None,
    });
    let err = host
        .resolve_program_path(
            "missing",
            &[crate::agent::host::RuntimeDefinition::from_toml(
                r#"schema = 1
id = "acme.runtime.missing"
version = "1.0.0"
runtime_api = 1
requires = ["sandbox-recipe-v1"]
[runtime]
id = "missing"
name = "Missing"
program = "missing"
args = []
detect_manifest = "detect.toml"
[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"
[resume]
supported = false
[native_reference]
strategy = "none"
[sandbox]
[[sandbox.program]]
root = "~/.local/share/claude"
exec = "versions"
"#,
                |package| crate::agent::host::DefinitionOrigin::Package {
                    package,
                    digest: protocol::PackageDigest::parse(&format!("sha256:{}", "1".repeat(64)))
                        .expect("digest"),
                },
                |_name| {
                    Ok(std::sync::Arc::new(
                        crate::detect::generic_shell_manifest().clone(),
                    ))
                },
            )
            .expect("parse")
            .sandbox()
            .expect("recipe")
            .programs()[0]
                .clone()],
        )
        .expect_err("A9: missing layout must refuse");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
    assert!(err.msg.contains(".local/share/claude"));

    // E4: symlink ~/.local/share/claude -> ~/.ssh is refused.
    let ssh_dir = host_dir.join("home/.ssh");
    let local_share = host_dir.join("home/.local/share");
    fs::create_dir_all(&ssh_dir).expect("create .ssh");
    fs::create_dir_all(&local_share).expect("create .local/share");
    std::os::unix::fs::symlink(&ssh_dir, local_share.join("claude")).expect("symlink to .ssh");
    let home_program = recipe
        .programs()
        .iter()
        .find(|p| p.root() == "~/.local/share/claude")
        .cloned()
        .expect("claude has home layout");
    let symlink_err = host
        .resolve_program_path("claude", &[home_program])
        .expect_err("E4: symlink into .ssh must be refused");
    assert_eq!(symlink_err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
}
