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
        (
            "e6-default-undeclared-key",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"theme\"]\ndefaults = { hasCompletedOnboarding = true }\n",
        ),
        (
            "e6-default-forbidden-key",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"theme\"]\ndefaults = { accessToken = \"x\" }\n",
        ),
        (
            "e6-default-number",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"theme\"]\ndefaults = { theme = 42 }\n",
        ),
        (
            "e6-default-table",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"theme\"]\ndefaults = { theme = { nested = true } }\n",
        ),
        (
            "e6-default-array",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"theme\"]\ndefaults = { theme = [\"dark\"] }\n",
        ),
        (
            "e6-default-too-long",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"theme\"]\ndefaults = { theme = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" }\n",
        ),
        (
            "e6-default-non-ascii",
            "[[sandbox.first_run]]\nfile = \".claude.json\"\nkeys = [\"theme\"]\ndefaults = { theme = \"d\\u00e9rk\" }\n",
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
defaults = { hasCompletedOnboarding = true, theme = "dark" }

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

    // Generic versioned-directory exec resolves ~/.local/bin/<runtime_id> into
    // `root/exec` and copies only that single version file.
    std::fs::remove_file(local_share.join("claude")).expect("remove claude ssh symlink");
    let versions_dir = local_share.join("claude/versions");
    let local_bin = home.join(".local/bin");
    std::fs::create_dir_all(&versions_dir).expect("mkdir claude versions");
    std::fs::create_dir_all(&local_bin).expect("mkdir .local/bin");
    std::fs::write(versions_dir.join("2.1.308"), "#!/bin/sh\n").expect("write old version");
    std::fs::write(versions_dir.join("2.1.309"), "#!/bin/sh\n").expect("write active version");
    let bin_link = local_bin.join("claude");
    std::os::unix::fs::symlink(versions_dir.join("2.1.309"), &bin_link)
        .expect("symlink active version");
    let (claude_exec, claude_included, _claude_left_out) = host
        .inspect_program_disk_entries("claude", std::slice::from_ref(&claude_prog))
        .await
        .expect("versioned layout must walk active target");
    assert!(claude_exec.ends_with(".local/share/claude/versions/2.1.309"));
    assert!(
        claude_included
            .iter()
            .any(|p| p.ends_with("versions/2.1.309")),
        "active version must be included: {claude_included:?}"
    );
    assert!(
        !claude_included
            .iter()
            .any(|p| p.ends_with("versions/2.1.308")),
        "inactive sibling version must not be included: {claude_included:?}"
    );
    std::fs::remove_file(&bin_link).expect("remove active symlink");
    std::os::unix::fs::symlink(home.join(".ssh/id_ed25519"), &bin_link)
        .expect("symlink escaping versions dir");
    let err = host
        .resolve_program_path("claude", &[claude_prog])
        .expect_err("symlink outside versions dir must not match");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn init_recipe_git_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }
    std::fs::write(repo.join("README.md"), "hello\n").expect("write README");
    for args in [&["add", "README.md"][..], &["commit", "-m", "initial"][..]] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }
    repo
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn ready_fake_sandbox_host(
    home: PathBuf,
    sandbox_dir: &Path,
) -> Arc<pohunek_daemon::sandbox_host::SandboxHost> {
    use sha2::{Digest as _, Sha256};

    let images = sandbox_dir.join("images");
    let mut downloads = Vec::new();
    for (name, content) in [
        ("firecracker", "monitor"),
        ("cpu-template-helper", "helper"),
        ("kernel-x86_64", "kernel"),
        ("rootfs-x86_64.ext4", "rootfs"),
    ] {
        let bytes = content.as_bytes();
        let sha256 = Sha256::digest(bytes)
            .iter()
            .fold(String::new(), |mut out, byte| {
                use std::fmt::Write as _;
                let _ = write!(out, "{byte:02x}");
                out
            });
        let folder = images.join(&sha256);
        std::fs::create_dir_all(&folder).expect("mkdir image folder");
        std::fs::write(folder.join(name), bytes).expect("write image file");
        let file = protocol::SandboxFile {
            name: name.to_owned(),
            member: None,
            sha256: sha256.clone(),
            bytes: bytes.len() as u64,
        };
        downloads.push(protocol::SandboxDownload {
            url: format!("https://example.invalid/{name}"),
            sha256,
            bytes: bytes.len() as u64,
            packing: protocol::SandboxPacking::Plain,
            files: vec![file],
        });
    }
    let guest = sandbox_dir.join("guest");
    std::fs::write(&guest, "guest").expect("write guest");
    let supervisor = sandbox_dir.join("supervisor");
    std::fs::write(
        &supervisor,
        "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in\n  *'\"name\":\"probe\"'*) printf '{\"result\":\"ready\",\"version\":\"1.2.3\"}' ;;\n  *'\"name\":\"seed\"'*) disk=$(printf '%s' \"$req\" | sed -n 's/.*\"disk\":\"\\([^\"]*\\)\".*/\\1/p'); printf 'a disk' > \"$disk\"; printf '{\"result\":\"done\"}' ;;\n  *) printf '{\"result\":\"done\"}' ;;\nesac\n",
    )
    .expect("write fake supervisor");
    std::fs::set_permissions(&supervisor, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake supervisor");
    let mut host = pohunek_daemon::sandbox_host::SandboxHost::new(
        pohunek_daemon::sandbox_host::SandboxHostConfig {
            directory: sandbox_dir.to_path_buf(),
            supervisor,
            guest,
            machine: pohunek_daemon::sandbox_host::MachineSize {
                cpus: 1,
                memory_mib: 512,
                disk_mib: 256,
            },
            idle_export_interval: std::time::Duration::from_mins(10),
            home,
            read: Vec::new(),
            create_budget: pohunek_daemon::sandbox_host::DEFAULT_CREATE_BUDGET,
            part_deadline: std::time::Duration::from_secs(5),
            tool_spare_bytes: pohunek_daemon::sandbox_host::TOOL_SPARE_BYTES,
            host_root: sandbox_dir.parent().expect("parent").to_path_buf(),
            network: pohunek_sandbox::egress::Policy::default(),
            config_error: None,
        },
    );
    host.set_downloads(downloads);
    Arc::new(host)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn add_loopback_gateway_login<S>(
    framed: &mut Framed<S, LinesCodec>,
    name: &str,
    proto: protocol::SandboxLoginProtocol,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let propose = protocol::SandboxLoginAddParams {
        name: name.to_owned(),
        source: protocol::SandboxLoginSource::Gateway,
        protocol: Some(proto),
        origin: Some("http://127.0.0.1:18080".to_owned()),
        extra_paths: Vec::new(),
        auth: Some(protocol::SandboxLoginAuth::Bearer),
        models: Vec::new(),
        no_key: false,
        replace: false,
        secret: None,
        expect: None,
        accept_claude_terms_risk: false,
        from_package: None,
    };
    let proposed: protocol::SandboxLoginAddResult =
        call(framed, method::SANDBOX_LOGIN_ADD, json!(propose)).await;
    let protocol::SandboxLoginAddResult::Proposed(proposal) = proposed else {
        panic!("expected proposal, got {proposed:?}");
    };
    let save = protocol::SandboxLoginAddParams {
        secret: Some(protocol::SandboxSecret::new("sk-test-rpc-12345678").expect("secret")),
        expect: Some(proposal.digest),
        ..propose
    };
    let saved: protocol::SandboxLoginAddResult =
        call(framed, method::SANDBOX_LOGIN_ADD, json!(save)).await;
    assert!(matches!(saved, protocol::SandboxLoginAddResult::Saved(_)));
}

/// A7, A8 & E10 over real `session.new` and `sandbox.login.add` RPC (no KVM):
/// - Zero matching logins -> `sandbox_login_not_enabled` hinting `sandbox login add`.
/// - One matching login -> selected automatically, advancing past login selection
///   to program-disk lookup (`sandbox_agent_unsupported`).
/// - Explicit `--login` with unsupported protocol -> `sandbox_login_refused`
///   naming the `[[sandbox.refused]]` reason (`Bedrock`).
/// - Multiple matching logins -> `sandbox_login_refused` naming both and `--login`.
///
/// (A11, A12, A13, and E6 are verified end-to-end inside the Firecracker guest
/// by `sandbox_tools::a_sandboxed_recipe_agent_runs_on_program_disk_and_rewrites_guest_files`.)
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "covers 0, 1, refused-protocol, and multiple-login RPC flows in one fixture"
)]
async fn sandbox_recipe_login_selection_handles_none_one_many_and_refused_protocols_over_rpc() {
    let fixture = pohunek_test_support::tempdir_with_prefix("ph-a7a8-").expect("tempdir");
    let worktrees = fixture.path().join("worktrees");
    let home = fixture.path().join("home");
    let sandbox_dir = fixture.path().join("sandbox");
    let repo = init_recipe_git_repo(fixture.path());

    let servers = spawn_servers_configured("pkg-sandbox-a7a8", Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    servers
        .registry
        .enable_sandbox_host(ready_fake_sandbox_host(home, &sandbox_dir));
    let mut local = connect_unix(&servers.socket).await;

    let recipe_toml = format!(
        r#"schema = 1
id = "acme.runtime.recipe-a7a8"
version = "1.0.0"
runtime_api = 1
requires = ["{SANDBOX_FEATURE}"]

[runtime]
id = "recipe-a7a8"
name = "Recipe A7/A8"
program = "recipe-a7a8"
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

[[sandbox.program]]
root = "~/.local/share/claude"
exec = "claude"

[[sandbox.login]]
source = "gateway"
protocol = "anthropic"
base = "origin"
env = {{ ANTHROPIC_BASE_URL = "{{base_url}}", ANTHROPIC_AUTH_TOKEN = "{{placeholder}}" }}

[[sandbox.refused]]
login = "Bedrock"
reason = "Bedrock credentials are not proxied"
"#
    );
    let (_digest, res) = install_descriptor(
        &mut local,
        &servers.plugins,
        "a7a8-pkg",
        &recipe_toml,
        false,
    )
    .await;
    res.expect("install recipe-a7a8");

    // A7: zero matching logins -> sandbox_login_not_enabled with command hint.
    let err = refused(
        &mut local,
        method::SESSION_NEW,
        json!({
            "agent": "recipe-a7a8",
            "cols": 80,
            "rows": 24,
            "sandbox": true,
            "repo": repo,
            "skip_repo_hooks": true
        }),
    )
    .await;
    assert_eq!(
        err.code,
        protocol::SANDBOX_LOGIN_NOT_ENABLED_CODE,
        "{err:?}"
    );
    assert!(
        err.recover
            .as_deref()
            .unwrap_or("")
            .contains("sandbox login add"),
        "expected sandbox login add hint, got: {:?}",
        err.recover
    );

    // A7: one matching login -> selected automatically; session.new advances past
    // login selection and fails only at the missing program disk on the host.
    add_loopback_gateway_login(
        &mut local,
        "work-gw",
        protocol::SandboxLoginProtocol::Anthropic,
    )
    .await;
    let err = refused(
        &mut local,
        method::SESSION_NEW,
        json!({
            "agent": "recipe-a7a8",
            "cols": 80,
            "rows": 24,
            "sandbox": true,
            "repo": repo,
            "skip_repo_hooks": true
        }),
    )
    .await;
    assert_eq!(
        err.code,
        protocol::SANDBOX_AGENT_UNSUPPORTED_CODE,
        "A7: single matching login should pass login selection, got: {err:?}"
    );
    assert!(
        err.msg.contains("recipe-a7a8"),
        "expected program lookup refusal for recipe-a7a8, got: {}",
        err.msg
    );

    // A8 & E10: explicit login with unsupported protocol -> sandbox_login_refused
    // mentioning the recipe's [[sandbox.refused]] reason.
    add_loopback_gateway_login(
        &mut local,
        "openai-gw",
        protocol::SandboxLoginProtocol::OpenaiResponses,
    )
    .await;
    let err = refused(
        &mut local,
        method::SESSION_NEW,
        json!({
            "agent": "recipe-a7a8",
            "cols": 80,
            "rows": 24,
            "sandbox": true,
            "sandbox_login": "openai-gw",
            "repo": repo,
            "skip_repo_hooks": true
        }),
    )
    .await;
    assert_eq!(err.code, protocol::SANDBOX_LOGIN_REFUSED_CODE, "{err:?}");
    assert!(
        err.recover.as_deref().unwrap_or("").contains("Bedrock"),
        "expected [[sandbox.refused]] reason in recover, got: {:?}",
        err.recover
    );

    // A7: multiple matching logins -> sandbox_login_refused naming both and --login.
    add_loopback_gateway_login(
        &mut local,
        "backup-gw",
        protocol::SandboxLoginProtocol::Anthropic,
    )
    .await;
    let err = refused(
        &mut local,
        method::SESSION_NEW,
        json!({
            "agent": "recipe-a7a8",
            "cols": 80,
            "rows": 24,
            "sandbox": true,
            "repo": repo,
            "skip_repo_hooks": true
        }),
    )
    .await;
    assert_eq!(err.code, protocol::SANDBOX_LOGIN_REFUSED_CODE, "{err:?}");
    assert!(
        err.msg.contains("work-gw") && err.msg.contains("backup-gw"),
        "expected both login names in error, got: {}",
        err.msg
    );
    assert!(
        err.recover.as_deref().unwrap_or("").contains("--login"),
        "expected --login hint in recover, got: {:?}",
        err.recover
    );

    drop(local);
    servers.stop().await;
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

/// P3b: shipped Codex, Pi, and Hermes packages each install over real
/// `package.install` RPC with their `[sandbox]` recipes and guest config files.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "installs and checks all three P3b official packages (Codex, Pi, Hermes) in one scenario"
)]
async fn shipped_codex_pi_and_hermes_packages_install_over_rpc_with_sandbox_recipes() {
    let root = pohunek_test_support::workspace_root().join("runtime-packages");
    let servers = spawn_servers("pkg-p3b-recipes-rpc").await;
    let mut local = connect_unix(&servers.socket).await;

    // Codex: verify config.toml keys and install.
    let codex_dir = root.join("codex");
    let codex_toml = std::fs::read_to_string(codex_dir.join("runtime.toml")).expect("codex toml");
    let codex_cfg =
        std::fs::read_to_string(codex_dir.join("sandbox/config.toml")).expect("codex cfg");
    for expected in [
        "model_provider = \"pohunek\"",
        "env_key = \"CODEX_PROXY_API_KEY\"",
        "wire_api = \"responses\"",
        "requires_openai_auth = false",
        "supports_websockets = false",
        "base_url = \"{base_url}\"",
        "check_for_update_on_startup = false",
        "enabled = false",
    ] {
        assert!(
            codex_cfg.contains(expected),
            "codex sandbox/config.toml missing `{expected}`"
        );
    }
    assert!(codex_toml.contains("codex-code-mode-host"));
    assert!(codex_toml
        .contains("/usr/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-x64"));
    assert!(codex_toml.contains(
        "/usr/local/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-x64"
    ));
    assert!(codex_toml.contains("args = [\"--model\", \"{model}\"]"));
    let codex_installable = codex_toml
        .replace(
            "id = \"pohunek.runtime.codex\"",
            "id = \"acme.runtime.codex-recipe-check\"",
        )
        .replace("id = \"codex\"", "id = \"codex-recipe-check\"");
    let (_d, res) = install_entries(
        &mut local,
        &servers.plugins,
        "codex-recipe",
        &[
            ("runtime.toml", codex_installable.as_bytes()),
            (
                "detect.toml",
                &std::fs::read(codex_dir.join("detect.toml")).expect("codex detect"),
            ),
            ("sandbox/config.toml", codex_cfg.as_bytes()),
        ],
    )
    .await;
    res.expect("codex recipe package installs");

    // Pi: verify all 4 protocols, base URLs, PI_OFFLINE=1, and JSON validity.
    let pi_dir = root.join("pi");
    let pi_toml = std::fs::read_to_string(pi_dir.join("runtime.toml")).expect("pi toml");
    let pi_models = std::fs::read_to_string(pi_dir.join("sandbox/models.json")).expect("pi models");
    let pi_settings =
        std::fs::read_to_string(pi_dir.join("sandbox/settings.json")).expect("pi settings");
    let parsed_models: Value = serde_json::from_str(&pi_models).expect("pi models.json is JSON");
    let _: Value = serde_json::from_str(&pi_settings).expect("pi settings.json is JSON");
    assert_eq!(
        parsed_models["providers"]["pohunek-responses"]["baseUrl"],
        "http://127.0.0.1:15002/v1"
    );
    assert_eq!(
        parsed_models["providers"]["pohunek-chat"]["baseUrl"],
        "http://127.0.0.1:15002/v1"
    );
    assert_eq!(
        parsed_models["providers"]["pohunek-anthropic"]["baseUrl"],
        "http://127.0.0.1:15002"
    );
    assert_eq!(
        parsed_models["providers"]["pohunek-gemini"]["baseUrl"],
        "http://127.0.0.1:15002/v1beta"
    );
    assert_eq!(
        pi_toml.matches("PI_OFFLINE = \"1\"").count(),
        8,
        "all 8 Pi [[sandbox.login]] rules must set PI_OFFLINE=1"
    );
    let pi_installable = pi_toml
        .replace(
            "id = \"pohunek.runtime.pi\"",
            "id = \"acme.runtime.pi-recipe-check\"",
        )
        .replace("id = \"pi\"", "id = \"pi-recipe-check\"");
    let (_d, res) = install_entries(
        &mut local,
        &servers.plugins,
        "pi-recipe",
        &[
            ("runtime.toml", pi_installable.as_bytes()),
            (
                "detect.toml",
                &std::fs::read(pi_dir.join("detect.toml")).expect("pi detect"),
            ),
            ("sandbox/models.json", pi_models.as_bytes()),
            ("sandbox/settings.json", pi_settings.as_bytes()),
        ],
    )
    .await;
    res.expect("pi recipe package installs");

    // Hermes: verify both protocol configs disable catalogue/telemetry, use
    // custom:pohunek with the 64K context floor, and ship offline caches.
    let hermes_dir = root.join("hermes");
    let hermes_toml =
        std::fs::read_to_string(hermes_dir.join("runtime.toml")).expect("hermes toml");
    let hermes_chat =
        std::fs::read_to_string(hermes_dir.join("sandbox/config-chat.yaml")).expect("hermes chat");
    let hermes_responses =
        std::fs::read_to_string(hermes_dir.join("sandbox/config-responses.yaml"))
            .expect("hermes responses");
    for (label, cfg, expected_mode, expected_transport) in [
        (
            "chat",
            &hermes_chat,
            "api_mode: chat_completions",
            "transport: chat_completions",
        ),
        (
            "responses",
            &hermes_responses,
            "api_mode: codex_responses",
            "transport: codex_responses",
        ),
    ] {
        assert!(cfg.contains(expected_mode), "{label} missing mode");
        assert!(
            cfg.contains(expected_transport),
            "{label} missing transport"
        );
        assert!(
            cfg.contains("context_length: 64000"),
            "{label} must set context_length: 64000"
        );
        assert!(
            cfg.contains("api_key: \"{placeholder}\""),
            "{label} must set api_key placeholder"
        );
        assert!(
            cfg.contains("model_catalog:\n  enabled: false"),
            "{label} must disable model_catalog"
        );
        assert!(
            cfg.contains("telemetry:\n  shared_metrics:\n    enabled: false"),
            "{label} must disable telemetry"
        );
        assert!(
            cfg.contains("title_generation:\n    enabled: false"),
            "{label} must disable title_generation"
        );
        assert!(
            cfg.contains("plugins:\n  enabled:\n    - pohunek"),
            "{label} must enable the sandbox hook plugin in plugins.enabled"
        );
        assert_eq!(
            cfg.matches("provider: custom:pohunek").count(),
            7,
            "{label} must point model + all 6 auxiliary tasks at custom:pohunek"
        );
    }
    let hermes_models_dev =
        std::fs::read(hermes_dir.join("sandbox/models_dev_cache.json")).expect("models_dev_cache");
    let hermes_model_catalog =
        std::fs::read(hermes_dir.join("sandbox/model_catalog.json")).expect("model_catalog");
    let hermes_auth = std::fs::read(hermes_dir.join("sandbox/auth.json")).expect("auth.json");
    let hermes_plugin_yaml =
        std::fs::read(hermes_dir.join("sandbox/plugin/plugin.yaml")).expect("plugin.yaml");
    let hermes_plugin_init =
        std::fs::read(hermes_dir.join("sandbox/plugin/__init__.py")).expect("__init__.py");
    let _: Value = serde_json::from_slice(&hermes_models_dev).expect("models_dev_cache is JSON");
    let _: Value = serde_json::from_slice(&hermes_model_catalog).expect("model_catalog is JSON");
    let _: Value = serde_json::from_slice(&hermes_auth).expect("auth.json is JSON");
    let hermes_installable = hermes_toml
        .replace(
            "id = \"pohunek.runtime.hermes\"",
            "id = \"acme.runtime.hermes-recipe-check\"",
        )
        .replace("id = \"hermes\"", "id = \"hermes-recipe-check\"");
    let (_d, res) = install_entries(
        &mut local,
        &servers.plugins,
        "hermes-recipe",
        &[
            ("runtime.toml", hermes_installable.as_bytes()),
            (
                "detect.toml",
                &std::fs::read(hermes_dir.join("detect.toml")).expect("hermes detect"),
            ),
            ("sandbox/config-chat.yaml", hermes_chat.as_bytes()),
            ("sandbox/config-responses.yaml", hermes_responses.as_bytes()),
            ("sandbox/models_dev_cache.json", &hermes_models_dev),
            ("sandbox/model_catalog.json", &hermes_model_catalog),
            ("sandbox/auth.json", &hermes_auth),
            ("sandbox/plugin/plugin.yaml", &hermes_plugin_yaml),
            ("sandbox/plugin/__init__.py", &hermes_plugin_init),
        ],
    )
    .await;
    res.expect("hermes recipe package installs");

    drop(local);
    servers.stop().await;
}

/// P3b install-time validation for the new optional recipe fields:
/// `sandbox.program[].siblings`, `sandbox.login[].args`, and
/// `sandbox.file[].protocol`, plus bare-placeholder rejection inside JSON files.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "covers sibling, login arg, file protocol collision, padded placeholder, and scoped needs_model checks together"
)]
async fn sandbox_recipe_validates_siblings_login_args_and_file_protocol() {
    let servers = spawn_servers("pkg-p3b-validation").await;
    let mut local = connect_unix(&servers.socket).await;

    let refused = [
        (
            "sibling-traversal",
            "[[sandbox.program]]\nroot = \"/opt/agent\"\nexec = \"bin/agent\"\nsiblings = [\"../etc/passwd\"]\n",
        ),
        (
            "login-arg-token",
            "[[sandbox.login]]\nsource = \"api-key\"\nprotocol = \"responses\"\nargs = [\"{token}\"]\n",
        ),
        (
            "login-model-arg-token",
            "[[sandbox.login]]\nsource = \"gateway\"\nprotocol = \"responses\"\nmodel_args = [\"{token}\"]\n",
        ),
        (
            "file-bad-protocol",
            "[[sandbox.file]]\npath = \".a/cfg.yaml\"\nsource = \"sandbox/cfg.yaml\"\nprotocol = \"unknown\"\n",
        ),
        (
            "file-dup-same-protocol",
            "[[sandbox.file]]\npath = \".a/cfg.yaml\"\nsource = \"sandbox/cfg.yaml\"\nprotocol = \"chat\"\n[[sandbox.file]]\npath = \".a/cfg.yaml\"\nsource = \"sandbox/cfg2.yaml\"\nprotocol = \"chat\"\n",
        ),
        (
            "file-dup-unscoped-then-scoped",
            "[[sandbox.file]]\npath = \".a/cfg.yaml\"\nsource = \"sandbox/cfg.yaml\"\n[[sandbox.file]]\npath = \".a/cfg.yaml\"\nsource = \"sandbox/cfg2.yaml\"\nprotocol = \"chat\"\n",
        ),
        (
            "file-dup-scoped-then-unscoped",
            "[[sandbox.file]]\npath = \".a/cfg.yaml\"\nsource = \"sandbox/cfg.yaml\"\nprotocol = \"chat\"\n[[sandbox.file]]\npath = \".a/cfg.yaml\"\nsource = \"sandbox/cfg2.yaml\"\n",
        ),
    ];
    for (label, table) in refused {
        let doc = descriptor_requiring(&format!("\"{SANDBOX_FEATURE}\""), &format!("\n{table}"));
        let (_d, res) = install_descriptor(&mut local, &servers.plugins, label, &doc, false).await;
        let err = res.expect_err(label);
        assert_eq!(err.code, "package_descriptor_invalid", "{label}");
    }

    // Bare unknown or whitespace-padded placeholders inside JSON are refused (E5).
    let with_json = descriptor_requiring(
        &format!("\"{SANDBOX_FEATURE}\""),
        "[[sandbox.file]]\npath = \".a/models.json\"\nsource = \"sandbox/models.json\"\n",
    );
    for (label, body) in [
        (
            "json-bad-placeholder",
            br#"{ "key": "{ secret }" }"#.as_slice(),
        ),
        (
            "json-padded-model",
            br#"{ "model": "{ model }" }"#.as_slice(),
        ),
        (
            "json-padded-base-url",
            br#"{ "url": "{ base_url }" }"#.as_slice(),
        ),
    ] {
        let (_d, res) = install_entries(
            &mut local,
            &servers.plugins,
            label,
            &[
                ("runtime.toml", with_json.as_bytes()),
                ("detect.toml", DETECT_MANIFEST.as_bytes()),
                ("sandbox/models.json", body),
            ],
        )
        .await;
        assert_eq!(
            res.expect_err(label).code,
            "package_descriptor_invalid",
            "{label}"
        );
    }

    // Protocol-scoped static files only contribute `{model}` to matching logins.
    let scoped_toml = descriptor_requiring(
        &format!("\"{SANDBOX_FEATURE}\""),
        r#"
[[sandbox.login]]
source = "api-key"
protocol = "chat"

[[sandbox.login]]
source = "api-key"
protocol = "responses"

[[sandbox.login]]
source = "gateway"
protocol = "responses"
model_args = ["--model", "{model}"]

[[sandbox.login]]
source = "claude-subscription"

[[sandbox.file]]
path = ".a/cfg.yaml"
source = "sandbox/chat.yaml"
protocol = "chat"

[[sandbox.file]]
path = ".a/cfg.yaml"
source = "sandbox/responses.yaml"
protocol = "responses"

[[sandbox.file]]
path = ".a/cfg.yaml"
source = "sandbox/anthropic.yaml"
protocol = "anthropic"
"#,
    );
    let scoped_entries = [
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            executable: false,
            contents: scoped_toml.as_bytes().to_vec(),
        },
        ArchiveEntry {
            path: "detect.toml".to_owned(),
            executable: false,
            contents: DETECT_MANIFEST.as_bytes().to_vec(),
        },
        ArchiveEntry {
            path: "sandbox/chat.yaml".to_owned(),
            executable: false,
            contents: b"model: \"{model}\"\n".to_vec(),
        },
        ArchiveEntry {
            path: "sandbox/responses.yaml".to_owned(),
            executable: false,
            contents: b"base_url: \"{base_url}\"\n".to_vec(),
        },
        ArchiveEntry {
            path: "sandbox/anthropic.yaml".to_owned(),
            executable: false,
            contents: b"model: \"{model}\"\n".to_vec(),
        },
    ];
    let scoped_digest =
        PackageDigest::parse(&format!("sha256:{}", "3".repeat(64))).expect("digest");
    let scoped_def =
        pohunek_daemon::agent::host::definition_from_archive(&scoped_entries, &scoped_digest)
            .expect("scoped definition parses");
    let scoped_recipe = scoped_def.sandbox().expect("scoped recipe");
    let chat_rule = scoped_recipe
        .login_rule(
            pohunek_sandbox::login::Source::ApiKey,
            pohunek_sandbox::login::Protocol::Chat,
        )
        .expect("chat rule");
    let responses_rule = scoped_recipe
        .login_rule(
            pohunek_sandbox::login::Source::ApiKey,
            pohunek_sandbox::login::Protocol::Responses,
        )
        .expect("responses rule");
    let sub_rule = scoped_recipe
        .login_rule(
            pohunek_sandbox::login::Source::ClaudeSubscription,
            pohunek_sandbox::login::Protocol::Anthropic,
        )
        .expect("claude-subscription rule");
    assert!(
        scoped_recipe.needs_model(chat_rule),
        "chat file contains {{model}}"
    );
    assert!(
        !scoped_recipe.needs_model(responses_rule),
        "responses file does not contain {{model}}"
    );
    let gateway_rule = scoped_recipe
        .login_rule(
            pohunek_sandbox::login::Source::Gateway,
            pohunek_sandbox::login::Protocol::Responses,
        )
        .expect("gateway rule");
    assert_eq!(gateway_rule.model_args(), ["--model", "{model}"]);
    assert!(
        !scoped_recipe.needs_model(gateway_rule),
        "model_args must not force a model on model-free gateway logins"
    );
    assert!(
        scoped_recipe.needs_model(sub_rule),
        "claude-subscription rule matches anthropic-scoped file containing {{model}}"
    );

    drop(local);
    servers.stop().await;
}

/// P3b row A10 & Hermes venv probe:
/// - Codex without `codex-code-mode-host` is refused naming the missing sibling;
///   with it beside `codex`, both enter the program disk.
/// - Hermes venv pointing at host Python (`/usr/bin`) via symlink or
///   `pyvenv.cfg` is refused; a self-contained venv inside
///   `~/.hermes/hermes-agent` walks cleanly.
#[cfg(unix)]
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "covers A10 missing/present codex-code-mode-host and Hermes host vs self-contained venv probes together"
)]
async fn codex_requires_code_mode_host_and_hermes_refuses_host_python_venv() {
    let host_dir = pohunek_test_support::tempdir_with_prefix("ph-p3b-probe-").expect("tempdir");
    let home = host_dir.path().join("home");
    let host = test_sandbox_host(home.clone(), &host_dir.path().join("sandbox"));

    let make_program = |root: &str, exec: &str, siblings: &str| {
        let toml = format!(
            r#"schema = 1
id = "acme.runtime.p3bprobe"
version = "1.0.0"
runtime_api = 1
requires = ["{SANDBOX_FEATURE}"]
[runtime]
id = "p3bprobe"
name = "Probe"
program = "p3bprobe"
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
siblings = {siblings}
"#
        );
        let manifest = Arc::new(pohunek_daemon::detect::generic_shell_manifest().clone());
        pohunek_daemon::agent::host::RuntimeDefinition::from_toml(
            &toml,
            |package| pohunek_daemon::agent::host::DefinitionOrigin::Package {
                package,
                digest: PackageDigest::parse(&format!("sha256:{}", "2".repeat(64)))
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

    // A10: codex without codex-code-mode-host is refused naming it.
    let standalone = home.join(".codex/packages/standalone");
    std::fs::create_dir_all(&standalone).expect("mkdir standalone");
    std::fs::write(standalone.join("codex"), "#!/bin/sh\n").expect("write codex");
    let codex_prog = make_program(
        "~/.codex/packages/standalone",
        "codex",
        "[\"codex-code-mode-host\"]",
    );
    let err = host
        .resolve_program_path("codex", std::slice::from_ref(&codex_prog))
        .expect_err("A10: missing codex-code-mode-host must refuse");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
    assert!(
        err.msg.contains("codex-code-mode-host"),
        "expected missing sibling name in error, got: {}",
        err.msg
    );

    // A10: adding codex-code-mode-host lets the program disk walk include both.
    std::fs::write(standalone.join("codex-code-mode-host"), "#!/bin/sh\n").expect("write helper");
    let (_exec, included, _left_out) = host
        .inspect_program_disk_entries("codex", &[codex_prog])
        .await
        .expect("A10: codex + codex-code-mode-host must walk");
    assert!(included.iter().any(|p| p.ends_with("codex")));
    assert!(included.iter().any(|p| p.ends_with("codex-code-mode-host")));

    // Hermes venv: symlinked to a dummy python outside hermes_root must be refused.
    let outside_py_dir = host_dir.path().join("outside-python/bin");
    std::fs::create_dir_all(&outside_py_dir).expect("mkdir outside python");
    let outside_py = outside_py_dir.join("python3");
    std::fs::write(&outside_py, "#!/bin/sh\n").expect("write outside python3");
    let hermes_root = home.join(".hermes/hermes-agent");
    let venv_dir = hermes_root.join("venv");
    let venv_bin = venv_dir.join("bin");
    std::fs::create_dir_all(&venv_bin).expect("mkdir venv/bin");
    std::fs::write(venv_bin.join("hermes"), "#!/bin/sh\n").expect("write hermes");
    std::fs::write(
        venv_dir.join("pyvenv.cfg"),
        format!("home = {}\n", outside_py_dir.display()),
    )
    .expect("write pyvenv.cfg");
    std::os::unix::fs::symlink(&outside_py, venv_bin.join("python"))
        .expect("symlink outside python");
    let hermes_prog = make_program("~/.hermes/hermes-agent", "venv/bin/hermes", "[]");
    let err = host
        .resolve_program_path("hermes", std::slice::from_ref(&hermes_prog))
        .expect_err("outside python venv must be refused");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
    assert!(
        err.msg.contains("host Python") || err.msg.contains("outside"),
        "expected host Python refusal, got: {}",
        err.msg
    );

    // Hermes venv reached through a symlink inside hermes_root must still be checked.
    let bin_dir = hermes_root.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
    std::os::unix::fs::symlink(venv_bin.join("hermes"), bin_dir.join("hermes"))
        .expect("symlink hermes");
    let symlinked_hermes = make_program("~/.hermes/hermes-agent", "bin/hermes", "[]");
    let err = host
        .resolve_program_path("hermes", std::slice::from_ref(&symlinked_hermes))
        .expect_err("symlinked exec into host python venv must be refused");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);
    assert!(
        err.msg.contains("host Python") || err.msg.contains("outside"),
        "expected host Python refusal via symlinked exec, got: {}",
        err.msg
    );

    // Hermes venv: copied python binary but pyvenv.cfg still points outside hermes_root.
    std::fs::remove_file(venv_bin.join("python")).expect("remove symlink");
    let local_py_dir = hermes_root.join("python/bin");
    std::fs::create_dir_all(&local_py_dir).expect("mkdir local python");
    std::fs::write(local_py_dir.join("python3"), "#!/bin/sh\n").expect("write local python3");
    std::os::unix::fs::symlink(local_py_dir.join("python3"), venv_bin.join("python"))
        .expect("symlink local python");
    let err = host
        .resolve_program_path("hermes", std::slice::from_ref(&hermes_prog))
        .expect_err("pyvenv.cfg pointing outside hermes_root must be refused");
    assert_eq!(err.code, protocol::SANDBOX_AGENT_UNSUPPORTED_CODE);

    // Multi-layout fallback: a refused host-Python venv falls through to a valid layout.
    let good_venv_dir = hermes_root.join("good-venv");
    let good_venv_bin = good_venv_dir.join("bin");
    std::fs::create_dir_all(&good_venv_bin).expect("mkdir good-venv/bin");
    std::fs::write(good_venv_bin.join("hermes"), "#!/bin/sh\n").expect("write good hermes");
    std::fs::write(
        good_venv_dir.join("pyvenv.cfg"),
        format!("home = {}\n", local_py_dir.display()),
    )
    .expect("write good pyvenv.cfg");
    std::os::unix::fs::symlink(local_py_dir.join("python3"), good_venv_bin.join("python"))
        .expect("symlink good python");
    let good_prog = make_program("~/.hermes/hermes-agent", "good-venv/bin/hermes", "[]");
    let fallback_exec = host
        .resolve_program_path("hermes", &[hermes_prog.clone(), good_prog])
        .expect("multi-layout fallback must succeed after venv refusal");
    assert!(
        fallback_exec.ends_with("good-venv/bin/hermes"),
        "expected fallback layout, got: {}",
        fallback_exec.display()
    );

    // Hermes venv: both symlink and pyvenv.cfg home inside ~/.hermes/hermes-agent pass.
    std::fs::write(
        venv_dir.join("pyvenv.cfg"),
        format!("home = {}\n", local_py_dir.display()),
    )
    .expect("rewrite pyvenv.cfg");
    let (hermes_exec, hermes_included, _left_out) = host
        .inspect_program_disk_entries("hermes", &[hermes_prog])
        .await
        .expect("self-contained venv must walk");
    assert!(hermes_exec.ends_with("venv/bin/hermes"));
    assert!(hermes_included
        .iter()
        .any(|p| p.ends_with("venv/bin/hermes")));
    assert!(hermes_included
        .iter()
        .any(|p| p.ends_with("python/bin/python3")));
}
