//! Locked-runtime verification of the shipped Hermes `[sandbox]` recipe
//! configs and offline metadata seed files.

use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use package::{read_archive, Limits};
use pohunek_daemon::agent::host::{definition_from_archive, SandboxFile, SandboxRecipe};

use super::hermes_provider::{LOOPBACK_NO_PROXY, PROXY_VARIABLES};
use super::{built_archive, require_real_hermes};

const CHECK_SCRIPT: &str = r#"
import json, os, sys, yaml
home = os.environ["HERMES_HOME"]
expected_mode, expected_transport = sys.argv[1], sys.argv[2]
with open(os.path.join(home, "config.yaml"), encoding="utf-8") as fh:
    cfg = yaml.safe_load(fh)
assert cfg["model"]["provider"] == "custom:pohunek", cfg["model"]
assert cfg["model"]["api_mode"] == expected_mode, cfg["model"]
assert cfg["model"]["context_length"] >= 64000, cfg["model"]
prov = cfg["providers"]["pohunek"]
assert prov["transport"] == expected_transport, prov
assert prov["api_key"] == "pohunek-proxy-placeholder", prov
assert prov["models"]["pohunek-test-model"]["context_length"] >= 64000, prov
for task, entry in cfg["auxiliary"].items():
    if task == "title_generation":
        assert entry["enabled"] is False, entry
    else:
        assert entry["provider"] == "custom:pohunek", (task, entry)
for rel in ("models_dev_cache.json", "cache/model_catalog.json", "auth.json"):
    with open(os.path.join(home, rel), encoding="utf-8") as fh:
        json.load(fh)
import hermes_cli.config as hc
loaded = hc.load_config()
assert loaded["model"]["provider"] == "custom:pohunek", loaded.get("model")
print("HERMES_SANDBOX_CONFIG_OK")
"#;

fn python_bin(hermes_bin: &Path) -> PathBuf {
    let sibling = hermes_bin.parent().expect("hermes bin dir").join("python");
    if sibling.is_file() {
        return sibling;
    }
    if let Some(explicit) = std::env::var_os("POHUNEK_PYTHON_BIN") {
        return PathBuf::from(explicit);
    }
    panic!(
        "expected sibling python at {} or POHUNEK_PYTHON_BIN",
        sibling.display()
    );
}

fn closed_proxy_url() -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind loopback port");
    let port = listener.local_addr().expect("loopback address").port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

fn check_protocol_config(
    hermes_bin: &Path,
    python: &Path,
    recipe: &SandboxRecipe,
    label: &str,
    config_source: &str,
    expected_mode: &str,
    expected_transport: &str,
) {
    let protocol = recipe
        .files()
        .iter()
        .find(|entry| entry.source() == config_source)
        .and_then(SandboxFile::protocol)
        .expect("protocol-scoped config file");
    let root = pohunek_test_support::tempdir().expect("tempdir");
    let hermes_home = root.path().join(".hermes");
    fs::create_dir_all(&hermes_home).expect("mkdir .hermes");
    for entry in recipe.files() {
        if entry.protocol().is_some_and(|p| p != protocol) {
            continue;
        }
        let raw = recipe
            .file_bytes(entry.source())
            .expect("sandbox file bytes");
        let text = std::str::from_utf8(raw).expect("UTF-8 sandbox file");
        let rendered = text
            .replace("{base_url}", "http://127.0.0.1:15002/v1")
            .replace("{placeholder}", "pohunek-proxy-placeholder")
            .replace("{model}", "pohunek-test-model");
        let dest = root.path().join(entry.path());
        fs::create_dir_all(dest.parent().expect("parent")).expect("mkdir parent");
        fs::write(&dest, rendered).expect("write guest file");
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))
            .expect("chmod 0600 guest file");
    }

    let path = std::env::var_os("PATH").expect("PATH");
    let output = std::process::Command::new(python)
        .args(["-c", CHECK_SCRIPT, expected_mode, expected_transport])
        .env_clear()
        .env("PATH", &path)
        .env("HOME", root.path())
        .env("HERMES_HOME", &hermes_home)
        .env("OPENAI_API_KEY", "pohunek-proxy-placeholder")
        .env("OPENAI_BASE_URL", "http://127.0.0.1:15002/v1")
        .output()
        .expect("validate Hermes sandbox config with pinned Python");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("HERMES_SANDBOX_CONFIG_OK"),
        "Hermes {label} config check failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );

    let proxy = closed_proxy_url();
    let mut plugins_cmd = std::process::Command::new(hermes_bin);
    plugins_cmd
        .args(["plugins", "list", "--json"])
        .env_clear()
        .env("PATH", &path)
        .env("HOME", root.path())
        .env("HERMES_HOME", &hermes_home)
        .env("HERMES_SKIP_NODE_BOOTSTRAP", "1");
    for variable in PROXY_VARIABLES {
        plugins_cmd.env(variable, &proxy);
    }
    for variable in ["NO_PROXY", "no_proxy"] {
        plugins_cmd.env(variable, LOOPBACK_NO_PROXY);
    }
    let plugins = plugins_cmd
        .output()
        .expect("run hermes plugins list --json");
    let p_stdout = String::from_utf8_lossy(&plugins.stdout);
    let p_stderr = String::from_utf8_lossy(&plugins.stderr);
    assert!(
        plugins.status.success(),
        "hermes plugins list failed ({}):\nstdout:\n{p_stdout}\nstderr:\n{p_stderr}",
        plugins.status
    );
    assert!(
        !p_stdout.contains("\"pohunek\""),
        "no dead pohunek plugin should be left materialized in guest home: {p_stdout}"
    );
}

/// Renders both protocol configs (`chat` and `responses`) and all offline seed
/// files from the built Hermes package archive into isolated `HERMES_HOME`
/// directories, validates them with the pinned Hermes `0.20.0` Python runtime,
/// and confirms `hermes plugins list --json` reports no dead plugin left
/// `"not enabled"`.
#[test]
#[ignore = "needs the provisioned Hermes binary; run with POHUNEK_HERMES_E2E=1 and --ignored"]
fn a_real_hermes_loads_the_rendered_sandbox_configs() {
    let hermes_bin = require_real_hermes();
    let python = python_bin(&hermes_bin);
    let (bytes, digest) = built_archive();
    let archive = read_archive(&bytes, &Limits::DEFAULT).expect("archive reads");
    let definition =
        definition_from_archive(archive.entries(), &digest).expect("hermes descriptor parses");
    let recipe = definition.sandbox().expect("hermes sandbox recipe");

    for (label, source, expected_mode, expected_transport) in [
        (
            "chat",
            "sandbox/config-chat.yaml",
            "chat_completions",
            "chat_completions",
        ),
        (
            "responses",
            "sandbox/config-responses.yaml",
            "codex_responses",
            "codex_responses",
        ),
    ] {
        check_protocol_config(
            &hermes_bin,
            &python,
            recipe,
            label,
            source,
            expected_mode,
            expected_transport,
        );
    }
}
