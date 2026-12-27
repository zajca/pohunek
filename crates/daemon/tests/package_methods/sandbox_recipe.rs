//! Install-time validation scenarios for `[sandbox]` recipes (feature
//! `sandbox-recipe-v1`, issue #2949 rows E1..E6, E10).

use super::*;

const SANDBOX_FEATURE: &str = "sandbox-recipe-v1";

async fn install_entries<S>(
    framed: &mut Framed<S, LinesCodec>,
    plugins: &Path,
    label: &str,
    entries: &[(&str, &[u8])],
) -> (PackageDigest, Result<Value, protocol::ProtocolError>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let archive_entries: Vec<ArchiveEntry> = entries
        .iter()
        .map(|(path, bytes)| ArchiveEntry {
            path: (*path).to_owned(),
            executable: false,
            contents: bytes.to_vec(),
        })
        .collect();
    let (bytes, digest) = archive_of(&archive_entries);
    let archive_path = plugins.with_file_name(format!("{label}.tar.zst"));
    std::fs::write(&archive_path, &bytes).expect("write archive");
    let result = exchange(
        framed,
        method::PACKAGE_INSTALL,
        json!({
            "archive_path": archive_path,
            "trust": { "kind": "explicit_digest", "digest": digest },
            "enable": true,
            "select": true,
            "dry_run": false,
            "accept_commands": true
        }),
    )
    .await
    .into_result();
    (digest, result)
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "lists every install-time refusal case of rows E1..E6 in one scenario"
)]
async fn sandbox_recipe_requires_feature_and_rejects_disallowed_fields() {
    let servers = spawn_servers("pkg-sandbox-recipe").await;
    let mut local = connect_unix(&servers.socket).await;

    // E1: `[sandbox]` without `sandbox-recipe-v1` in `requires` is refused.
    let without_feature = descriptor_requiring("", "\n[sandbox]\nargs = []\n");
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "e1-missing-feature",
        &without_feature,
        false,
    )
    .await;
    let error = result.expect_err("E1: missing sandbox-recipe-v1 must be refused");
    assert_eq!(error.code, "runtime_feature_unsupported");

    // E2, E3, E4 (static), E5, E6: invalid recipe declarations are refused.
    let refused_cases = [
        (
            "e2-login-origin",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\norigin = \"https://evil.example\"\n",
        ),
        (
            "e2-login-path",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\npaths = [\"POST /x\"]\n",
        ),
        (
            "e2-login-header",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\nheader = \"x-custom\"\n",
        ),
        (
            "e2-login-query",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\nquery = \"a=1\"\n",
        ),
        (
            "e2-subscription-protocol",
            "[[sandbox.login]]\nsource = \"claude-subscription\"\nprotocol = \"anthropic\"\n",
        ),
        (
            "e2-acknowledgement-in-recipe",
            "[[sandbox.login]]\nsource = \"claude-subscription\"\nacknowledgement = \"claude-terms-v1\"\n",
        ),
        (
            "e3-host-command",
            "[sandbox]\ncommand = \"echo hi\"\n",
        ),
        (
            "e3-network-key",
            "[sandbox]\nnetwork = \"public\"\n",
        ),
        (
            "e3-port-key",
            "[sandbox]\nport = 8080\n",
        ),
        (
            "e4-root-ssh",
            "[[sandbox.program]]\nroot = \"~/.ssh\"\nexec = \"bin/agent\"\n",
        ),
        (
            "e4-root-claude-home",
            "[[sandbox.program]]\nroot = \"~/.claude\"\nexec = \"bin/claude\"\n",
        ),
        (
            "e4-root-home",
            "[[sandbox.program]]\nroot = \"~\"\nexec = \"bin/agent\"\n",
        ),
        (
            "e4-root-slash",
            "[[sandbox.program]]\nroot = \"/\"\nexec = \"bin/agent\"\n",
        ),
        (
            "e4-root-etc",
            "[[sandbox.program]]\nroot = \"/etc\"\nexec = \"bin/agent\"\n",
        ),
        (
            "e4-root-opt-bare",
            "[[sandbox.program]]\nroot = \"/opt\"\nexec = \"bin/agent\"\n",
        ),
        (
            "e4-root-traversal",
            "[[sandbox.program]]\nroot = \"/opt/../etc\"\nexec = \"bin/agent\"\n",
        ),
        (
            "e5-token-placeholder",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\nenv = { ANTHROPIC_API_KEY = \"{token}\" }\n",
        ),
        (
            "e5-file-escape-parent",
            "[[sandbox.file]]\npath = \"../x\"\nsource = \"sandbox/config.toml\"\n",
        ),
        (
            "e5-file-escape-abs",
            "[[sandbox.file]]\npath = \"/etc/x\"\nsource = \"sandbox/config.toml\"\n",
        ),
        (
            "e5-ld-preload",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\nenv = { LD_PRELOAD = \"/tmp/x.so\" }\n",
        ),
        (
            "e5-pohunek-env",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\nenv = { POHUNEK_TOKEN = \"x\" }\n",
        ),
        (
            "e5-path-env",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\nenv = { PATH = \"/bin\" }\n",
        ),
        (
            "e5-home-env",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\nenv = { HOME = \"/tmp\" }\n",
        ),
        (
            "e6-oauth-account",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"oauthAccount\"]\n",
        ),
        (
            "e6-api-key",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"primaryApiKey\"]\n",
        ),
        (
            "e6-secret",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"clientSecret\"]\n",
        ),
        (
            "e6-token",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"accessToken\"]\n",
        ),
        (
            "e6-email",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"userEmail\"]\n",
        ),
    ];

    for (label, table) in refused_cases {
        let doc = descriptor_requiring(&format!("\"{SANDBOX_FEATURE}\""), &format!("\n{table}"));
        let (_digest, result) =
            install_descriptor(&mut local, &servers.plugins, label, &doc, false).await;
        let error = result.expect_err(label);
        assert_eq!(error.code, "package_descriptor_invalid", "{label}");
    }

    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "refused sandbox recipes record nothing"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn sandbox_recipe_file_source_checked_and_valid_recipe_installs() {
    let servers = spawn_servers("pkg-sandbox-recipe-files").await;
    let mut local = connect_unix(&servers.socket).await;

    let with_file = descriptor_requiring(
        &format!("\"{SANDBOX_FEATURE}\""),
        r#"
[sandbox]
args = []

[[sandbox.program]]
root = "/opt/example-agent"
exec = "bin/example"

[[sandbox.program]]
root = "~/.local/share/claude"
exec = "versions/2.1.309"

[[sandbox.login]]
source = "claude-subscription"
base = "origin"
env = { ANTHROPIC_BASE_URL = "{base_url}", CLAUDE_CODE_OAUTH_TOKEN = "{placeholder}" }

[[sandbox.login]]
source = "api-key"
protocol = "anthropic"
base = "origin"
env = { ANTHROPIC_BASE_URL = "{base_url}", ANTHROPIC_API_KEY = "{placeholder}" }

[[sandbox.file]]
path = ".example/config.toml"
source = "sandbox/config.toml"

[[sandbox.first_run]]
file = ".claude.json"
keys = ["hasCompletedOnboarding", "theme"]

[[sandbox.proposal]]
name = "mistral"
origin = "https://api.mistral.ai"
protocol = "chat"
paths = []

[[sandbox.refused]]
login = "Browser sign-in"
reason = "Not available in this release."
"#,
    );

    // Missing `sandbox/config.toml` is refused.
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "missing-file",
        &with_file,
        false,
    )
    .await;
    let error = result.expect_err("missing sandbox.file.source must be refused");
    assert_eq!(error.code, "package_descriptor_invalid");

    // E5: `{token}` inside a `[[sandbox.file]]` payload is refused at install.
    let (_digest, result) = install_entries(
        &mut local,
        &servers.plugins,
        "e5-token-in-file",
        &[
            ("runtime.toml", with_file.as_bytes()),
            ("detect.toml", DETECT_MANIFEST.as_bytes()),
            ("sandbox/config.toml", b"api_key = \"{token}\"\n"),
        ],
    )
    .await;
    let error = result.expect_err("E5: {token} in sandbox.file must be refused");
    assert_eq!(error.code, "package_descriptor_invalid");

    // E5: non-UTF-8 bytes inside a `[[sandbox.file]]` payload are refused at install.
    let (_digest, result) = install_entries(
        &mut local,
        &servers.plugins,
        "e5-non-utf8-file",
        &[
            ("runtime.toml", with_file.as_bytes()),
            ("detect.toml", DETECT_MANIFEST.as_bytes()),
            ("sandbox/config.toml", &[0xff, 0xfe, 0x00]),
        ],
    )
    .await;
    let error = result.expect_err("E5: non-UTF-8 sandbox.file must be refused");
    assert_eq!(error.code, "package_descriptor_invalid");

    // Valid archive with `sandbox/config.toml` installs cleanly.
    let (_digest, result) = install_entries(
        &mut local,
        &servers.plugins,
        "valid-recipe",
        &[
            ("runtime.toml", with_file.as_bytes()),
            ("detect.toml", DETECT_MANIFEST.as_bytes()),
            ("sandbox/config.toml", b"base_url = \"{base_url}\"\n"),
        ],
    )
    .await;
    result.expect("valid sandbox recipe package installs");

    drop(local);
    servers.stop().await;
}

#[cfg(unix)]
fn test_sandbox_config(
    home: PathBuf,
    sandbox_dir: &Path,
) -> pohunek_daemon::sandbox_host::SandboxHostConfig {
    pohunek_daemon::sandbox_host::SandboxHostConfig {
        home,
        read: Vec::new(),
        create_budget: pohunek_daemon::sandbox_host::DEFAULT_CREATE_BUDGET,
        part_deadline: pohunek_daemon::sandbox_host::DEFAULT_PART_DEADLINE,
        tool_spare_bytes: pohunek_daemon::sandbox_host::TOOL_SPARE_BYTES,
        host_root: PathBuf::from("/"),
        idle_export_interval: std::time::Duration::from_mins(10),
        directory: sandbox_dir.to_path_buf(),
        supervisor: sandbox_dir.join("pohunek-sandbox"),
        guest: sandbox_dir.join("pohunek-sandbox-guest"),
        machine: pohunek_daemon::sandbox_host::MachineSize {
            cpus: 1,
            memory_mib: 512,
            disk_mib: 256,
        },
        network: pohunek_sandbox::egress::Policy::default(),
        config_error: None,
    }
}

#[cfg(unix)]
fn test_sandbox_host(
    home: PathBuf,
    sandbox_dir: &Path,
) -> pohunek_daemon::sandbox_host::SandboxHost {
    pohunek_daemon::sandbox_host::SandboxHost::new(test_sandbox_config(home, sandbox_dir))
}

#[tokio::test]
async fn shipped_claude_package_installs_over_rpc_with_sandbox_recipe() {
    let package_dir = pohunek_test_support::workspace_root().join("runtime-packages/claude");
    let runtime_toml = std::fs::read_to_string(package_dir.join("runtime.toml"))
        .expect("read claude runtime.toml");
    // Item 10: every Claude [[sandbox.login]] rule disables nonessential traffic.
    assert_eq!(
        runtime_toml
            .matches("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC = \"1\"")
            .count(),
        3,
        "all three Claude [[sandbox.login]] env tables must disable nonessential traffic"
    );

    // Rewrite only the reserved package/runtime identity so explicit-digest
    // package.install accepts it without catalog authorization.
    let installable_toml = runtime_toml
        .replace(
            "id = \"pohunek.runtime.claude\"",
            "id = \"acme.runtime.claude-recipe-check\"",
        )
        .replace("id = \"claude\"", "id = \"claude-recipe-check\"");
    let servers = spawn_servers("pkg-claude-recipe-rpc").await;
    let mut local = connect_unix(&servers.socket).await;
    let archive_entries = vec![
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            executable: false,
            contents: installable_toml.into_bytes(),
        },
        ArchiveEntry {
            path: "detect.toml".to_owned(),
            executable: false,
            contents: std::fs::read(package_dir.join("detect.toml"))
                .expect("read claude detect.toml"),
        },
        ArchiveEntry {
            path: "bin/claude-accounts".to_owned(),
            executable: true,
            contents: std::fs::read(package_dir.join("bin/claude-accounts"))
                .expect("read claude-accounts"),
        },
    ];
    let (bytes, digest) = archive_of(&archive_entries);
    let archive_path = servers.plugins.with_file_name("claude-recipe.tar.zst");
    std::fs::write(&archive_path, &bytes).expect("write archive");
    let installed: Value = call(
        &mut local,
        method::PACKAGE_INSTALL,
        json!({
            "archive_path": archive_path,
            "trust": { "kind": "explicit_digest", "digest": digest },
            "enable": true,
            "select": true,
            "dry_run": false,
            "accept_commands": true
        }),
    )
    .await;
    assert_eq!(installed["status"], "installed");

    drop(local);
    servers.stop().await;
}

/// E7 & E8: `[[sandbox.proposal]]` is never stored at package install, is
/// proposed via `sandbox.login.add` with `from_package`, and updating the
/// package proposal later leaves the stored login unchanged.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_proposal_from_package_is_not_stored_at_install_and_ignores_updates() {
    let servers = spawn_servers("pkg-sandbox-proposals").await;
    let host_dir = pohunek_test_support::tempdir_with_prefix("ph-e7e8-").expect("tempdir");
    servers.registry.enable_sandbox(test_sandbox_config(
        host_dir.path().join("home"),
        &host_dir.path().join("sandbox"),
    ));
    let mut local = connect_unix(&servers.socket).await;

    let descriptor_for = |version: &str, origin: &str| {
        format!(
            r#"schema = 1
id = "acme.runtime.pi"
version = "{version}"
runtime_api = 1
requires = ["{SANDBOX_FEATURE}"]

[runtime]
id = "pi"
name = "Pi"
program = "pi"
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
[[sandbox.proposal]]
name = "standin"
origin = "{origin}"
protocol = "chat"
paths = []
"#
        )
    };

    // E7: install v1 with a proposal using a public IP literal (no DNS needed).
    let v1 = descriptor_for("1.0.0", "https://160.79.104.10");
    let (_d1, res) = install_descriptor(&mut local, &servers.plugins, "prop-v1", &v1, false).await;
    res.expect("v1 with [[sandbox.proposal]] installs");

    let listed: protocol::SandboxLoginListResult =
        call(&mut local, method::SANDBOX_LOGIN_LIST, Value::Null).await;
    assert!(listed.logins.is_empty(), "E7: nothing stored at install");

    // Request proposal via `from_package`.
    let proposed: protocol::SandboxLoginAddResult = call(
        &mut local,
        method::SANDBOX_LOGIN_ADD,
        json!({
            "name": "standin",
            "source": "api_key",
            "from_package": "pi",
        }),
    )
    .await;
    let protocol::SandboxLoginAddResult::Proposed(proposal) = proposed else {
        panic!("E7: expected Proposed, got {proposed:?}");
    };
    assert_eq!(proposal.origin, "https://160.79.104.10:443");

    let listed: protocol::SandboxLoginListResult =
        call(&mut local, method::SANDBOX_LOGIN_LIST, Value::Null).await;
    assert!(
        listed.logins.is_empty(),
        "E7: nothing stored until confirmed"
    );

    // Confirm and save.
    let saved: protocol::SandboxLoginAddResult = call(
        &mut local,
        method::SANDBOX_LOGIN_ADD,
        json!({
            "name": "standin",
            "source": "api_key",
            "from_package": "pi",
            "expect": proposal.digest,
            "secret": "sk-test-proposal-1234",
        }),
    )
    .await;
    assert!(matches!(saved, protocol::SandboxLoginAddResult::Saved(_)));

    // E8: update package to v2 changing proposal origin; stored login stays unchanged.
    let v2 = descriptor_for("2.0.0", "https://160.79.104.20");
    let (_d2, res) = install_descriptor(&mut local, &servers.plugins, "prop-v2", &v2, false).await;
    res.expect("v2 with updated proposal installs");

    let listed: protocol::SandboxLoginListResult =
        call(&mut local, method::SANDBOX_LOGIN_LIST, Value::Null).await;
    assert_eq!(listed.logins.len(), 1);
    assert_eq!(listed.logins[0].origin, "https://160.79.104.10:443");

    drop(local);
    servers.stop().await;
}

/// E9 & A18: a runtime without `[sandbox]` is refused with
/// `sandbox_agent_unsupported`, and `session.fork` is refused.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_recipe_refuses_runtime_without_recipe_and_disables_fork() {
    let servers = spawn_servers("pkg-sandbox-e9-a18").await;
    let host_dir = pohunek_test_support::tempdir_with_prefix("ph-e9a18-").expect("tempdir");
    servers.registry.enable_sandbox(test_sandbox_config(
        host_dir.path().join("home"),
        &host_dir.path().join("sandbox"),
    ));
    let mut local = connect_unix(&servers.socket).await;

    // Install a runtime package with NO `[sandbox]` table.
    let no_recipe = descriptor_requiring("", "");
    let (_d, res) =
        install_descriptor(&mut local, &servers.plugins, "no-recipe", &no_recipe, false).await;
    res.expect("runtime without [sandbox] installs");

    let err = refused(
        &mut local,
        method::SESSION_NEW,
        json!({
            "agent": "pi",
            "cols": 80,
            "rows": 24,
            "sandbox": true,
        }),
    )
    .await;
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);

    // A18: `session.fork` is not offered/supported.
    let fork_err = refused(&mut local, "session.fork", json!({"session_id": "s-1"})).await;
    assert_eq!(fork_err.code, "method_not_found");

    drop(local);
    servers.stop().await;
}

/// E4, A9, A10a: symlinks escaping home program roots into `/etc`, `~/.codex`,
/// or `~/.ssh` are refused, missing layouts report looked-at paths, and exact
/// `PROGRAM_ROOTS` subpaths work without exposing sibling secrets.
#[cfg(unix)]
#[test]
fn program_root_symlink_escapes_are_refused_and_exact_program_roots_work() {
    let host_dir = pohunek_test_support::tempdir_with_prefix("ph-e4-a10a-").expect("tempdir");
    let home = host_dir.path().join("home");
    let host = test_sandbox_host(home.clone(), &host_dir.path().join("sandbox"));

    let make_program = |root: &str, exec: &str| {
        let toml = format!(
            r#"schema = 1
id = "acme.runtime.progcheck"
version = "1.0.0"
runtime_api = 1
requires = ["{SANDBOX_FEATURE}"]
[runtime]
id = "progcheck"
name = "Progcheck"
program = "progcheck"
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
root = "{root}"
exec = "{exec}"
"#
        );
        let manifest = Arc::new(pohunek_daemon::detect::generic_shell_manifest().clone());
        pohunek_daemon::agent::host::RuntimeDefinition::from_toml(
            &toml,
            |package| pohunek_daemon::agent::host::DefinitionOrigin::Package {
                package,
                digest: PackageDigest::parse(&format!("sha256:{}", "1".repeat(64)))
                    .expect("digest"),
            },
            |_name| Ok(manifest),
        )
        .expect("parse")
        .sandbox()
        .expect("recipe")
        .programs()[0]
            .clone()
    };

    // A9: missing layout names the path looked at.
    let claude_prog = make_program("~/.local/share/claude", "versions");
    let err = host
        .resolve_program_path("claude", std::slice::from_ref(&claude_prog))
        .expect_err("A9: missing layout must refuse");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
    assert!(err.msg.contains(".local/share/claude"));

    // E4: symlink ~/.local/share/claude -> /etc must be refused before looking up `exec`.
    let local_share = home.join(".local/share");
    std::fs::create_dir_all(&local_share).expect("mkdir .local/share");
    std::os::unix::fs::symlink("/etc", local_share.join("claude")).expect("symlink -> /etc");
    let claude_etc = make_program("~/.local/share/claude", "passwd");
    let err = host
        .resolve_program_path("claude", &[claude_etc])
        .expect_err("E4: symlink to /etc must be refused");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
    assert!(
        err.msg.contains("outside the allowed locations"),
        "expected symlink-escape refusal, got: {}",
        err.msg
    );

    // E4: symlink ~/.local/share/claude -> ~/.ssh must be refused before looking up `exec`.
    let ssh_dir = home.join(".ssh");
    std::fs::create_dir_all(&ssh_dir).expect("mkdir .ssh");
    std::fs::write(ssh_dir.join("id_ed25519"), "fake").expect("write fake key");
    std::fs::remove_file(local_share.join("claude")).expect("remove old symlink");
    std::os::unix::fs::symlink(&ssh_dir, local_share.join("claude")).expect("symlink -> .ssh");
    let claude_ssh = make_program("~/.local/share/claude", "id_ed25519");
    let err = host
        .resolve_program_path("claude", &[claude_ssh])
        .expect_err("E4: symlink to ~/.ssh must be refused");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
    assert!(
        err.msg.contains("outside the allowed locations")
            || err.msg.contains("which is, holds or lies in"),
        "expected symlink-escape refusal, got: {}",
        err.msg
    );

    // E4 / A10a: symlink ~/.codex/packages/standalone -> ~/.codex must be refused before looking up `exec`.
    let codex_home = home.join(".codex");
    let codex_pkgs = codex_home.join("packages");
    std::fs::create_dir_all(&codex_pkgs).expect("mkdir .codex/packages");
    std::fs::write(codex_home.join("auth.json"), "{}").expect("write auth.json");
    std::os::unix::fs::symlink(&codex_home, codex_pkgs.join("standalone"))
        .expect("symlink -> .codex");
    let codex_escape = make_program("~/.codex/packages/standalone", "auth.json");
    let err = host
        .resolve_program_path("codex", &[codex_escape])
        .expect_err("E4/A10a: symlink to ~/.codex must be refused");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
    assert!(
        err.msg.contains("outside the allowed locations")
            || err.msg.contains("which is, holds or lies in"),
        "expected symlink-escape refusal, got: {}",
        err.msg
    );
    let codex_prog = make_program("~/.codex/packages/standalone", "codex");

    // A10a: real ~/.codex/packages/standalone/codex and ~/.hermes/hermes-agent/bin/hermes work.
    std::fs::remove_file(codex_pkgs.join("standalone")).expect("remove codex symlink");
    let real_codex = codex_pkgs.join("standalone");
    std::fs::create_dir_all(&real_codex).expect("mkdir real standalone");
    std::fs::write(real_codex.join("codex"), "#!/bin/sh\n").expect("write codex");
    let resolved_codex = host
        .resolve_program_path("codex", &[codex_prog])
        .expect("A10a: real standalone dir must resolve");
    assert!(resolved_codex.ends_with(".codex/packages/standalone/codex"));

    let hermes_dir = home.join(".hermes/hermes-agent/bin");
    std::fs::create_dir_all(&hermes_dir).expect("mkdir hermes-agent/bin");
    std::fs::write(home.join(".hermes/.env"), "KEY=1\n").expect("write .env");
    std::fs::write(hermes_dir.join("hermes"), "#!/bin/sh\n").expect("write hermes");
    let hermes_prog = make_program("~/.hermes/hermes-agent", "bin/hermes");
    let resolved_hermes = host
        .resolve_program_path("hermes", &[hermes_prog])
        .expect("A10a: real hermes-agent dir must resolve");
    assert!(resolved_hermes.ends_with(".hermes/hermes-agent/bin/hermes"));
}
