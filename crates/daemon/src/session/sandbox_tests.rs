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

#[test]
fn gateway_model_args_are_optional_on_render() {
    let manifest = b"[[rules]]\nid = \"idle_prompt\"\nstate = \"idle\"\npriority = 100\nregion = \"whole_recent\"\nany = [{ contains = \"ready\" }]\n";
    let descriptor = r#"schema = 1
id = "acme.runtime.gw"
version = "1.0.0"
runtime_api = 1
requires = ["sandbox-recipe-v1"]

[runtime]
id = "gw"
name = "GatewayTest"
program = "gw"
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
args = []

[[sandbox.login]]
source = "gateway"
protocol = "responses"
base = "api"
args = ["--fixed"]
model_args = ["--model", "{model}"]
env = { CODEX_PROXY_API_KEY = "{placeholder}" }
"#;
    let entries = [
        package::ArchiveEntry {
            path: "runtime.toml".to_owned(),
            executable: false,
            contents: descriptor.as_bytes().to_vec(),
        },
        package::ArchiveEntry {
            path: "detect.toml".to_owned(),
            executable: false,
            contents: manifest.to_vec(),
        },
    ];
    let digest = package::PackageDigest::parse(&format!("sha256:{}", "7".repeat(64)))
        .expect("synthetic digest");
    let definition =
        crate::agent::host::definition_from_archive(&entries, &digest).expect("definition parses");
    let recipe = definition.sandbox().expect("sandbox recipe");
    let workdir = PathBuf::from("/work");

    let without_model = super::super::sandbox_create::SandboxLoginContext {
        source: pohunek_sandbox::login::Source::Gateway,
        protocol: pohunek_sandbox::login::Protocol::Responses,
        model: None,
    };
    let rendered =
        super::super::sandbox_create::render_recipe_login(recipe, &without_model, &workdir)
            .expect("model-free gateway login succeeds");
    assert_eq!(rendered.args, vec!["--fixed"]);

    let with_model = super::super::sandbox_create::SandboxLoginContext {
        source: pohunek_sandbox::login::Source::Gateway,
        protocol: pohunek_sandbox::login::Protocol::Responses,
        model: Some("gpt-5".to_owned()),
    };
    let rendered = super::super::sandbox_create::render_recipe_login(recipe, &with_model, &workdir)
        .expect("model-bearing gateway login succeeds");
    assert_eq!(rendered.args, vec!["--fixed", "--model", "gpt-5"]);
}
