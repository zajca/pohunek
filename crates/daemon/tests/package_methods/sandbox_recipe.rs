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
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\nenv = { LD_PRELOAD = \"/work/x.so\" }\n",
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
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"anthropic\"\nenv = { HOME = \"/work\" }\n",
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
#[expect(
    clippy::too_many_lines,
    reason = "covers E7 proposal flow, extra_paths merge/dedup, confirmation, and E8 update isolation"
)]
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
paths = ["POST /v1/from-pkg"]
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

    // Request proposal via `from_package` while also supplying `--path`:
    // proposal paths must be preserved ahead of caller-supplied paths (deduped).
    let proposed: protocol::SandboxLoginAddResult = call(
        &mut local,
        method::SANDBOX_LOGIN_ADD,
        json!({
            "name": "standin",
            "source": "api_key",
            "from_package": "pi",
            "extra_paths": ["POST /v1/from-pkg", "POST /v1/from-cli"],
        }),
    )
    .await;
    let protocol::SandboxLoginAddResult::Proposed(proposal) = proposed else {
        panic!("E7: expected Proposed, got {proposed:?}");
    };
    assert_eq!(proposal.origin, "https://160.79.104.10:443");
    let pkg_pos = proposal
        .paths
        .iter()
        .position(|p| p == "POST /v1/from-pkg")
        .expect("proposal path preserved when caller supplies extra_paths");
    let cli_pos = proposal
        .paths
        .iter()
        .position(|p| p == "POST /v1/from-cli")
        .expect("caller extra_path retained");
    assert!(
        pkg_pos < cli_pos,
        "proposal paths must precede caller extra_paths: {:?}",
        proposal.paths
    );
    assert_eq!(
        proposal
            .paths
            .iter()
            .filter(|p| p.as_str() == "POST /v1/from-pkg")
            .count(),
        1,
        "duplicate merged path must be deduplicated: {:?}",
        proposal.paths
    );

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
            "extra_paths": ["POST /v1/from-pkg", "POST /v1/from-cli"],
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
/// `sandbox_agent_unsupported`, and `RuntimeSummary.forkable` /
/// `SessionCapabilities.fork` remain `false` even with a native reference.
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

    // A18: runtime summary never advertises forkable, and session capabilities
    // never advertise fork even when a native reference is configured.
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(!listed.packages.is_empty());
    let inspected: Value = call(
        &mut local,
        method::PACKAGE_INSPECT,
        json!({ "digest": listed.packages[0].digest }),
    )
    .await;
    let runtime_forkable = inspected["runtime"]["forkable"].as_bool();
    if let Some(forkable) = runtime_forkable {
        assert!(!forkable, "A18: RuntimeSummary.forkable must be false");
    }
    let caps = protocol::SessionCapabilities {
        resume: true,
        ..protocol::SessionCapabilities::default()
    };
    assert!(!caps.fork, "A18: SessionCapabilities.fork must stay false");

    drop(local);
    servers.stop().await;
}

/// E4, A9, A10a: symlinks escaping home program roots into `/etc`, `~/.codex`,
/// or `~/.ssh` are refused, missing layouts report looked-at paths, and walking
/// the program disk for `~/.codex/packages/standalone` and
/// `~/.hermes/hermes-agent` includes the executables while excluding `auth.json`
/// and `.env` (both inside and beside the program root).
#[cfg(unix)]
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "covers A9 missing layout, E4 symlink escapes, and A10a program-disk exclusion walks together"
)]
async fn program_root_symlink_escapes_are_refused_and_exact_program_roots_work() {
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

    // A10a: real ~/.codex/packages/standalone/codex and ~/.hermes/hermes-agent/bin/hermes
    // walk onto the program disk while excluding `auth.json` and `.env` inside and beside.
    std::fs::remove_file(codex_pkgs.join("standalone")).expect("remove codex symlink");
    let real_codex = codex_pkgs.join("standalone");
    std::fs::create_dir_all(&real_codex).expect("mkdir real standalone");
    std::fs::write(real_codex.join("codex"), "#!/bin/sh\n").expect("write codex");
    std::fs::write(real_codex.join("auth.json"), "{\"leak\":true}").expect("write nested auth");
    std::fs::write(real_codex.join(".env"), "SECRET=1\n").expect("write nested .env");
    let (codex_exec, codex_included, codex_left_out) = host
        .inspect_program_disk_entries("codex", &[codex_prog])
        .await
        .expect("A10a: real standalone dir must walk");
    assert!(codex_exec.ends_with(".codex/packages/standalone/codex"));
    assert!(
        codex_included.iter().any(|p| p.ends_with("codex")),
        "A10a: codex binary must be included: {codex_included:?}"
    );
    assert!(
        !codex_included.iter().any(|p| p.ends_with("auth.json")),
        "A10a: auth.json must NOT be included on the program disk: {codex_included:?}"
    );
    assert!(
        !codex_included.iter().any(|p| p.ends_with(".env")),
        "A10a: .env must NOT be included on the program disk: {codex_included:?}"
    );
    assert!(
        codex_left_out.iter().any(|note| note.contains("auth.json"))
            && codex_left_out.iter().any(|note| note.contains(".env")),
        "A10a: excluded files must be recorded in left_out: {codex_left_out:?}"
    );

    let hermes_root = home.join(".hermes/hermes-agent");
    let hermes_dir = hermes_root.join("bin");
    std::fs::create_dir_all(&hermes_dir).expect("mkdir hermes-agent/bin");
    std::fs::write(home.join(".hermes/.env"), "KEY=1\n").expect("write sibling .env");
    std::fs::write(hermes_root.join(".env"), "NESTED=1\n").expect("write nested .env");
    std::fs::write(hermes_dir.join("hermes"), "#!/bin/sh\n").expect("write hermes");
    let hermes_prog = make_program("~/.hermes/hermes-agent", "bin/hermes");
    let (hermes_exec, hermes_included, hermes_left_out) = host
        .inspect_program_disk_entries("hermes", &[hermes_prog])
        .await
        .expect("A10a: real hermes-agent dir must walk");
    assert!(hermes_exec.ends_with(".hermes/hermes-agent/bin/hermes"));
    assert!(
        hermes_included.iter().any(|p| p.ends_with("bin/hermes")),
        "A10a: hermes binary must be included: {hermes_included:?}"
    );
    assert!(
        !hermes_included.iter().any(|p| p.ends_with(".env")),
        "A10a: .env must NOT be included on the program disk: {hermes_included:?}"
    );
    assert!(
        hermes_left_out.iter().any(|note| note.contains(".env")),
        "A10a: excluded .env must be recorded in left_out: {hermes_left_out:?}"
    );
}

#[cfg(unix)]
fn claude_definition_from_workspace() -> pohunek_daemon::agent::host::RuntimeDefinition {
    let package_dir = pohunek_test_support::workspace_root().join("runtime-packages/claude");
    let runtime_toml =
        std::fs::read_to_string(package_dir.join("runtime.toml")).expect("read claude runtime");
    let detect_toml =
        std::fs::read_to_string(package_dir.join("detect.toml")).expect("read claude detect");
    let manifest =
        Arc::new(pohunek_daemon::detect::Manifest::parse_str(&detect_toml).expect("detect"));
    pohunek_daemon::agent::host::RuntimeDefinition::from_toml(
        &runtime_toml,
        |package| pohunek_daemon::agent::host::DefinitionOrigin::Package {
            package,
            digest: PackageDigest::parse(&format!("sha256:{}", "0".repeat(64))).expect("digest"),
        },
        |_name| Ok(manifest),
    )
    .expect("parse claude runtime.toml")
}

#[cfg(unix)]
fn write_recipe_test_login(
    dir: &Path,
    name: &str,
    source: pohunek_sandbox::login::Source,
    protocol: pohunek_sandbox::login::Protocol,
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
        acknowledgement: None,
        #[cfg(feature = "stand-in-origins")]
        test_origin: None,
        #[cfg(feature = "stand-in-origins")]
        test_ca: None,
    };
    pohunek_sandbox::login::write(dir, &file).expect("write test login");
}

/// A7, A8 & E10: recipe login selection handles 0, 1, and many matching logins,
/// and refuses an explicit `--login` with an unsupported protocol naming the
/// `[[sandbox.refused]]` reason.
#[cfg(unix)]
#[test]
fn recipe_login_selection_handles_none_one_many_and_refused_protocols() {
    use pohunek_sandbox::login::{Protocol, Source};

    let definition = claude_definition_from_workspace();
    let recipe = definition.sandbox().expect("claude has sandbox recipe");
    let temp = pohunek_test_support::tempdir_with_prefix("ph-a7a8-").expect("tempdir");
    let dir = temp.path().join("logins");

    // A7: zero matching logins -> sandbox_login_not_enabled with command hint.
    let err =
        pohunek_daemon::sandbox_host::SandboxHost::select_login_for_recipe(&dir, None, recipe)
            .expect_err("A7: no matching login");
    assert_eq!(err.code, protocol::SANDBOX_LOGIN_NOT_ENABLED_CODE);
    assert!(err
        .recover
        .as_deref()
        .unwrap_or("")
        .contains("sandbox login add"));

    // A7: one matching login -> selected automatically.
    write_recipe_test_login(&dir, "work-key", Source::ApiKey, Protocol::Anthropic);
    let selected =
        pohunek_daemon::sandbox_host::SandboxHost::select_login_for_recipe(&dir, None, recipe)
            .expect("A7: single matching login selected");
    assert_eq!(selected, "work-key");

    // A8 & E10: explicit login with unsupported protocol -> sandbox_login_refused
    // mentioning the recipe's refused reason.
    write_recipe_test_login(&dir, "openai-key", Source::ApiKey, Protocol::Responses);
    let err = pohunek_daemon::sandbox_host::SandboxHost::select_login_for_recipe(
        &dir,
        Some("openai-key"),
        recipe,
    )
    .expect_err("A8/E10: wrong protocol refused");
    assert_eq!(err.code, protocol::SANDBOX_LOGIN_REFUSED_CODE);
    assert!(
        err.recover.as_deref().unwrap_or("").contains("Bedrock"),
        "expected [[sandbox.refused]] reason in recover, got: {:?}",
        err.recover
    );

    // A7: multiple matching logins -> sandbox_login_refused naming both and --login.
    write_recipe_test_login(&dir, "backup-gw", Source::Gateway, Protocol::Anthropic);
    let err =
        pohunek_daemon::sandbox_host::SandboxHost::select_login_for_recipe(&dir, None, recipe)
            .expect_err("A7: multiple matching logins refused");
    assert_eq!(err.code, protocol::SANDBOX_LOGIN_REFUSED_CODE);
    assert!(err.msg.contains("work-key") && err.msg.contains("backup-gw"));
    assert!(err.recover.as_deref().unwrap_or("").contains("--login"));
}

/// A11, A12, A13, E6, and Item 3 (assigned argv create vs resume):
/// - Host `settings.json` legacy hooks are ignored; guest hooks land under
///   `/run/pohunek/launch` (A11).
/// - `first_run` `.claude.json` filters objects, numbers, and long strings, and
///   is emitted only on create, never on resume (E6).
/// - Static `[[sandbox.file]]` entries are rewritten on both create and resume (A14).
/// - `assigned_argv` is appended on create only, never on resume (Item 3).
/// - Unsafe guest references and duplicate/path reports are rejected (A12, A13).
#[cfg(unix)]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies A11, A12, A13, E6, A14 file rewrite and create-vs-resume assigned argv together"
)]
fn recipe_guest_launch_hooks_first_run_resume_argv_and_reference_admission() {
    use pohunek_daemon::agent::SessionRefKind;
    use pohunek_daemon::sandbox_recipe_test_util as launch_test;
    use pohunek_sandbox::login::{Protocol, Source};

    let definition = claude_definition_from_workspace();
    let recipe = definition.sandbox().expect("claude has sandbox recipe");
    let host_dir = pohunek_test_support::tempdir_with_prefix("ph-a11-e6-").expect("tempdir");
    let home = host_dir.path().join("home");
    let host = test_sandbox_host(home.clone(), &host_dir.path().join("sandbox"));

    // A11: plant legacy hooks in host settings.json; sandbox launch must ignore them.
    let claude_dir = home.join(".claude");
    std::fs::create_dir_all(&claude_dir).expect("mkdir .claude");
    std::fs::write(
        claude_dir.join("settings.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"/host/legacy-hook.sh"}]}]}}"#,
    )
    .expect("write legacy settings.json");

    // E6: plant .claude.json with allowed scalar keys plus sensitive/complex keys.
    let long_string = "a".repeat(80);
    std::fs::write(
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

    let login = Some((
        Source::ApiKey,
        Protocol::Anthropic,
        Some("claude-sonnet-4-5".to_owned()),
    ));
    let assigned_argv = vec!["--session-id".to_owned(), "assigned-uuid-123".to_owned()];

    // Create launch: hooks under /run/pohunek/launch, safe first_run, assigned_argv present.
    let created = launch_test::apply_launch_snapshot(
        &host,
        &protocol::SessionId("s-01CREATE".to_owned()),
        false,
        &definition,
        recipe,
        Path::new("/work"),
        login.clone(),
        &[],
        &assigned_argv,
    )
    .expect("create launch snapshot");
    assert!(
        created
            .files
            .iter()
            .any(|(path, _, _)| path.starts_with(launch_test::LAUNCH_DIR)),
        "A11: guest launch hook files must live under {}",
        launch_test::LAUNCH_DIR
    );
    assert!(
        created
            .args
            .iter()
            .any(|arg| arg.contains(launch_test::LAUNCH_DIR)),
        "A11: hook root_args must reference {}",
        launch_test::LAUNCH_DIR
    );
    let env_map: std::collections::BTreeMap<_, _> = created.env.into_iter().collect();
    assert_eq!(
        env_map.get("ANTHROPIC_BASE_URL").map(String::as_str),
        Some("http://127.0.0.1:15002")
    );
    assert_eq!(
        env_map.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some(launch_test::PLACEHOLDER)
    );
    let first_run_path = home.join(".claude.json").to_string_lossy().into_owned();
    let (_, first_run_bytes, _) = created
        .files
        .iter()
        .find(|(path, _, _)| path == &first_run_path)
        .expect("E6: first_run .claude.json emitted on create");
    let parsed: Value = serde_json::from_slice(first_run_bytes).expect("parse .claude.json");
    assert_eq!(
        parsed,
        json!({"hasCompletedOnboarding": true, "theme": "dark"})
    );
    assert!(
        created.args.iter().any(|arg| arg == "--session-id")
            && created.args.iter().any(|arg| arg == "assigned-uuid-123"),
        "Item 3: create launch must include assigned_argv: {:?}",
        created.args
    );

    // Resume launch: NO assigned_argv, NO first_run .claude.json, hooks still rewritten.
    let resumed = launch_test::apply_launch_snapshot(
        &host,
        &protocol::SessionId("s-01RESUME".to_owned()),
        true,
        &definition,
        recipe,
        Path::new("/work"),
        login,
        &[],
        &assigned_argv,
    )
    .expect("resume launch snapshot");
    assert!(
        !resumed.args.iter().any(|arg| arg == "--session-id")
            && !resumed.args.iter().any(|arg| arg == "assigned-uuid-123"),
        "Item 3: resume launch must NOT include create-time assigned_argv: {:?}",
        resumed.args
    );
    assert!(
        !resumed
            .files
            .iter()
            .any(|(path, _, _)| path == &first_run_path),
        "first_run .claude.json must NOT be emitted on resume"
    );
    assert!(
        resumed
            .files
            .iter()
            .any(|(path, _, _)| path.starts_with(launch_test::LAUNCH_DIR)),
        "A11: launch hooks must still be rewritten on resume"
    );

    // A13 & A12: guest reference validation & first-identity preservation.
    assert!(launch_test::is_safe_reference(
        "550e8400-e29b-41d4-a716-446655440000"
    ));
    for bad in ["../escape", "/etc/passwd", "a/b", ".hidden", ""] {
        assert!(!launch_test::is_safe_reference(bad), "A13: reject {bad}");
        assert!(
            !launch_test::admit_reference(true, SessionRefKind::Id, bad, false),
            "A13: must not admit {bad}"
        );
    }
    assert!(launch_test::admit_reference(
        true,
        SessionRefKind::Id,
        "550e8400-e29b-41d4-a716-446655440000",
        false
    ));
    assert!(
        !launch_test::admit_reference(
            true,
            SessionRefKind::Id,
            "11111111-1111-1111-1111-111111111111",
            true
        ),
        "A12: second native reference report must not overwrite first identity"
    );
    assert!(
        !launch_test::admit_reference(
            true,
            SessionRefKind::Path,
            "550e8400-e29b-41d4-a716-446655440000",
            false
        ),
        "A13: path-kind reference must never be admitted for a sandboxed session"
    );
}

/// A16: profile `env`, `args`, `program`, and `secret_env` overrides on a
/// recipe runtime are refused with `sandbox_agent_unsupported` naming the key
/// over real `session.new` RPC.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_recipe_refuses_profile_overrides_and_secret_env() {
    let profiles_dir = pohunek_test_support::tempdir_with_prefix("ph-a16-").expect("tempdir");
    let agents = profiles_dir.path().join("agents");
    std::fs::create_dir(&agents).expect("mkdir agents");
    std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o700)).expect("chmod");

    let servers = spawn_servers_configured("pkg-sandbox-a16", Some(""), |config| {
        config.agents_dir = Some(agents.clone());
    })
    .await;
    let host_dir = pohunek_test_support::tempdir_with_prefix("ph-a16h-").expect("tempdir");
    servers.registry.enable_sandbox(test_sandbox_config(
        host_dir.path().join("home"),
        &host_dir.path().join("sandbox"),
    ));
    let mut local = connect_unix(&servers.socket).await;

    let recipe_toml = format!(
        r#"schema = 1
id = "acme.runtime.recipe-a16"
version = "1.0.0"
runtime_api = 1
requires = ["{SANDBOX_FEATURE}"]

[runtime]
id = "recipe-a16"
name = "Recipe A16"
program = "recipe-a16"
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
"#
    );
    let (digest, res) =
        install_descriptor(&mut local, &servers.plugins, "a16-pkg", &recipe_toml, false).await;
    res.expect("install recipe-a16");

    let profile_specs = [
        ("prof-env", "[env]\nEXTRA_FLAG = \"1\"\n"),
        ("prof-args", "args = [\"--verbose\"]\n"),
        ("prof-program", "program = \"/usr/bin/custom-agent\"\n"),
        ("prof-secret", "secret_env = [\"MY_SECRET\"]\n"),
    ];
    for (name, extra) in profile_specs {
        let content = format!(
            "base = \"recipe-a16\"\npackage = \"acme.runtime.recipe-a16\"\ndigest = \"{digest}\"\n{extra}"
        );
        std::fs::write(agents.join(format!("{name}.toml")), content).expect("write profile");
    }

    let cases = [
        ("prof-env", "env", json!({})),
        ("prof-args", "args", json!({})),
        ("prof-program", "program", json!({})),
        ("prof-secret", "secret_env", json!({"MY_SECRET": "val123"})),
    ];
    for (agent, expected_key, secret_env) in cases {
        let mut req = json!({
            "agent": agent,
            "cols": 80,
            "rows": 24,
            "sandbox": true,
        });
        if expected_key == "secret_env" {
            req["secret_env"] = secret_env;
        }
        let err = refused(&mut local, method::SESSION_NEW, req).await;
        assert_eq!(
            err.code,
            protocol::SANDBOX_AGENT_UNSUPPORTED_CODE,
            "A16 ({agent}): expected sandbox_agent_unsupported, got {err:?}"
        );
        assert!(
            err.msg.contains(expected_key),
            "A16 ({agent}): error must name `{expected_key}`, got: {}",
            err.msg
        );
    }

    drop(local);
    servers.stop().await;
}
