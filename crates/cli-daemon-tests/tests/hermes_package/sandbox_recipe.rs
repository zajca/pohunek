//! Locked-runtime verification of the shipped Hermes `[sandbox]` recipe
//! configs and offline metadata seed files.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use package::{read_archive, Limits};
use pohunek_daemon::agent::host::{definition_from_archive, SandboxFile, SandboxRecipe};

use super::hermes_provider::HermesProvider;
use super::{built_archive, require_real_hermes};

/// Guest files shipped by the Hermes `[sandbox]` recipe.
pub(super) const SANDBOX_FILES: &[&str] = &[
    "sandbox/auth.json",
    "sandbox/config-chat.yaml",
    "sandbox/config-responses.yaml",
    "sandbox/model_catalog.json",
    "sandbox/models_dev_cache.json",
    "sandbox/plugin/__init__.py",
    "sandbox/plugin/plugin.yaml",
];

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
assert cfg["plugins"]["enabled"] == ["pohunek"], cfg.get("plugins")
for rel in ("models_dev_cache.json", "cache/model_catalog.json", "auth.json"):
    with open(os.path.join(home, rel), encoding="utf-8") as fh:
        json.load(fh)
import hermes_cli.config as hc
loaded = hc.load_config()
assert loaded["model"]["provider"] == "custom:pohunek", loaded.get("model")
from hermes_cli.plugins import PluginManager
manager = PluginManager()
manager.discover_and_load(force=True)
matches = [
    entry for entry in manager._plugins.values()
    if getattr(getattr(entry, "manifest", None), "name", None) == "pohunek"
]
assert len(matches) == 1, list(manager._plugins)
plugin = matches[0]
assert plugin.enabled is True and plugin.error is None, (plugin.enabled, plugin.error)
assert set(plugin.tools_registered) == set(), plugin.tools_registered
expected_hooks = {
    "on_session_start", "pre_llm_call", "pre_approval_request",
    "post_approval_response", "post_llm_call", "on_session_end",
    "on_session_finalize",
}
assert set(plugin.hooks_registered) == expected_hooks, plugin.hooks_registered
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

    let provider = HermesProvider::start("");
    let plugins = std::process::Command::new(hermes_bin)
        .args(["plugins", "list", "--json"])
        .env_clear()
        .env("PATH", &path)
        .env("HOME", root.path())
        .env("HERMES_HOME", &hermes_home)
        .env("HERMES_SKIP_NODE_BOOTSTRAP", "1")
        .envs(provider.proxy_env())
        .output()
        .expect("run hermes plugins list --json");
    provider.assert_healthy();
    let p_stdout = String::from_utf8_lossy(&plugins.stdout);
    let p_stderr = String::from_utf8_lossy(&plugins.stderr);
    assert!(
        plugins.status.success(),
        "hermes plugins list failed ({}):\nstdout:\n{p_stdout}\nstderr:\n{p_stderr}",
        plugins.status
    );
    let list: serde_json::Value =
        serde_json::from_str(&p_stdout).expect("hermes plugins list --json output");
    let enabled_pohunek = list.as_array().is_some_and(|entries| {
        entries.iter().any(|entry| {
            entry["name"] == "pohunek" && entry["status"] == "enabled" && entry["source"] == "user"
        })
    });
    assert!(
        enabled_pohunek,
        "expected sandbox pohunek user plugin to report status=enabled: {p_stdout}"
    );
}

const HOOK_PLUGIN_CHECK_SCRIPT: &str = r#"
import importlib.util, json, os, socket, sys, threading
plugin_path, sock_path = sys.argv[1], sys.argv[2]
received = []
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
srv.listen(4)
def accept_loop():
    for _ in range(5):
        conn, _ = srv.accept()
        data = conn.recv(4096)
        received.append(json.loads(data.decode("utf-8").strip()))
        conn.sendall(b'{"ok":true}\n')
        conn.close()
thread = threading.Thread(target=accept_loop, daemon=True)
thread.start()
spec = importlib.util.spec_from_file_location("pohunek_hermes_sandbox_test", plugin_path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
hooks = {}
class Ctx:
    def register_hook(self, name, cb):
        hooks[name] = cb
mod.register(Ctx())
expected_hooks = {
    "on_session_start", "pre_llm_call", "pre_approval_request",
    "post_approval_response", "post_llm_call", "on_session_end",
    "on_session_finalize",
}
assert set(hooks) == expected_hooks, sorted(hooks)
hooks["on_session_start"](session_id="sess-123", model="test", platform="cli")
hooks["pre_llm_call"]({"session_id": "sess-123"})
hooks["on_session_finalize"](session_id="sess-123")
reloaded = {}
class ReloadCtx:
    def register_hook(self, name, cb):
        reloaded[name] = cb
mod.register(ReloadCtx())
reloaded["on_session_start"](session_id="sess-456", model="test", platform="cli")
real_start_identity = mod._start_identity
mod._start_identity = lambda _pid: None
nostart_hooks = {}
class NoStartCtx:
    def register_hook(self, name, cb):
        nostart_hooks[name] = cb
mod.register(NoStartCtx())
nostart_hooks["on_session_start"](session_id="sess-macos")
mod._start_identity = real_start_identity
thread.join(timeout=5)
srv.close()
assert len(received) == 5, received
assert received[0]["type"] == "identity_report"
assert received[0]["provider"] == "hermes"
assert received[0]["runtime_id"] == "inst-42"
assert received[0]["reference_kind"] == "id"
assert received[0]["native_reference"] == "sess-123"
assert received[1]["type"] == "identity_report"
assert received[2]["type"] == "identity_release"
assert received[3]["type"] == "identity_report"
assert received[3]["native_reference"] == "sess-456"
assert received[4]["type"] == "identity_report"
assert received[4]["native_reference"] == "sess-macos"
assert "start_identity" not in received[4], received[4]
seqs = [msg["sequence"] for msg in received]
assert all(isinstance(seq, int) and seq > 1000 for seq in seqs), seqs
assert seqs == sorted(seqs) and len(set(seqs)) == 5, seqs
for msg in received[:4]:
    if sys.platform.startswith("linux"):
        assert isinstance(msg.get("start_identity"), int), msg
    else:
        assert "start_identity" not in msg or isinstance(msg["start_identity"], int), msg
real_environ = mod.os.environ
for bad_socket in ("relative.sock", "/work/bad\x00.sock"):
    fake_env = dict(real_environ)
    fake_env["POHUNEK_WORKER_SOCKET_PATH"] = bad_socket
    mod.os.environ = fake_env
    bad_hooks = {}
    class BadCtx:
        def register_hook(self, name, cb):
            bad_hooks[name] = cb
    mod.register(BadCtx())
    bad_hooks["on_session_start"](session_id="sess-bad")
    bad_hooks["pre_llm_call"]({"session_id": "sess-bad"})
    bad_hooks["on_session_finalize"](session_id="sess-bad")
mod.os.environ = real_environ
assert len(received) == 5, received
print("HERMES_SANDBOX_HOOK_PLUGIN_OK")
"#;

/// Verifies the built Hermes archive enables the hook-only sandbox reporter
/// plugin via `plugins.enabled: [pohunek]` in both protocol configs and that
/// the plugin delivers `identity_report` and `identity_release` frames over a
/// Unix socket without exposing host tools.
#[test]
fn hermes_sandbox_hook_plugin_reports_identity_and_release_over_unix_socket() {
    let (bytes, digest) = built_archive();
    let archive = read_archive(&bytes, &Limits::DEFAULT).expect("archive reads");
    let definition =
        definition_from_archive(archive.entries(), &digest).expect("hermes descriptor parses");
    let recipe = definition.sandbox().expect("hermes sandbox recipe");

    for source in ["sandbox/config-chat.yaml", "sandbox/config-responses.yaml"] {
        let raw = recipe.file_bytes(source).expect("config bytes");
        let text = std::str::from_utf8(raw).expect("UTF-8 config");
        assert!(
            text.contains("plugins:\n  enabled:\n    - pohunek"),
            "{source} must enable pohunek in plugins.enabled"
        );
    }
    let manifest = std::str::from_utf8(
        recipe
            .file_bytes("sandbox/plugin/plugin.yaml")
            .expect("plugin.yaml"),
    )
    .expect("UTF-8 plugin.yaml");
    assert!(
        manifest.contains("name: pohunek") && manifest.contains("provides_tools: []"),
        "sandbox plugin must be hook-only: {manifest}"
    );

    let root = pohunek_test_support::tempdir_with_prefix("ph-hm-sb-").expect("tempdir");
    let plugin_path = root.path().join("__init__.py");
    fs::write(
        &plugin_path,
        recipe
            .file_bytes("sandbox/plugin/__init__.py")
            .expect("plugin __init__.py"),
    )
    .expect("write plugin");
    let sock_path = root.path().join("h.sock");
    let output = std::process::Command::new("python3")
        .args(["-B", "-c", HOOK_PLUGIN_CHECK_SCRIPT])
        .arg(&plugin_path)
        .arg(&sock_path)
        .env("POHUNEK_ENV", "1")
        .env("POHUNEK_WORKER_INSTANCE_ID", "inst-42")
        .env("POHUNEK_WORKER_SOCKET_PATH", &sock_path)
        .output()
        .expect("run python3 sandbox plugin check");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("HERMES_SANDBOX_HOOK_PLUGIN_OK"),
        "sandbox hook plugin check failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
}

/// Renders both protocol configs (`chat` and `responses`) and all offline seed
/// files from the built Hermes package archive into isolated `HERMES_HOME`
/// directories, validates them with the pinned Hermes `0.20.0` Python runtime,
/// and confirms `hermes plugins list --json` reports the hook-only `pohunek`
/// user plugin as `"enabled"` via `plugins.enabled`.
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
