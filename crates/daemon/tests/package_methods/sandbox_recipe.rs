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
            "dry_run": false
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

#[test]
fn shipped_claude_package_descriptor_installs_with_sandbox_recipe() {
    let package_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .join("runtime-packages/claude");
    let archive_entries = vec![
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            executable: false,
            contents: std::fs::read(package_dir.join("runtime.toml"))
                .expect("read claude runtime.toml"),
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
    let (_bytes, digest) = archive_of(&archive_entries);
    let descriptor =
        pohunek_daemon::agent::host::descriptor_from_archive(&archive_entries, &digest)
            .expect("shipped claude package with [sandbox] recipe must validate");
    let runtime = descriptor.runtime().expect("claude serves a runtime");
    let recipe = runtime.sandbox().expect("claude declares [sandbox]");
    assert!(recipe.accepts_login(
        pohunek_sandbox::login::Source::ClaudeSubscription,
        pohunek_sandbox::login::Protocol::Anthropic,
    ));
    assert!(recipe.accepts_login(
        pohunek_sandbox::login::Source::ApiKey,
        pohunek_sandbox::login::Protocol::Anthropic,
    ));
    assert!(recipe.accepts_login(
        pohunek_sandbox::login::Source::Gateway,
        pohunek_sandbox::login::Protocol::Anthropic,
    ));
    assert!(!recipe.accepts_login(
        pohunek_sandbox::login::Source::ApiKey,
        pohunek_sandbox::login::Protocol::Responses,
    ));
}
