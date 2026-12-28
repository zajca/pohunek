//! Locked-runtime verification of the shipped Pi `[sandbox]` recipe files and
//! per-protocol `[[sandbox.login]].args`.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use super::{installed_definition, require_real_pi};

/// Renders `runtime-packages/pi/sandbox/{models,settings}.json` from the built
/// package archive into an isolated `PI_CODING_AGENT_DIR` and invokes the
/// locked `pi` binary offline with each `[[sandbox.login]]` rule's provider
/// argument.
#[test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
fn a_real_pi_loads_the_rendered_sandbox_files_and_login_args() {
    require_real_pi();
    let definition = installed_definition();
    let recipe = definition.sandbox().expect("pi sandbox recipe");

    let root = pohunek_test_support::tempdir().expect("tempdir");
    let agent_dir = root.path().join(".pi/agent");
    fs::create_dir_all(&agent_dir).expect("mkdir agent dir");
    let model_id = "pohunek-test-model";
    for entry in recipe.files() {
        let raw = recipe
            .file_bytes(entry.source())
            .expect("declared sandbox file bytes");
        let text = std::str::from_utf8(raw).expect("UTF-8 sandbox file");
        let rendered = text
            .replace("{placeholder}", "pohunek-proxy-placeholder")
            .replace("{model}", model_id);
        let dest = root.path().join(entry.path());
        fs::create_dir_all(dest.parent().expect("parent")).expect("mkdir parent");
        fs::write(&dest, rendered).expect("write sandbox file");
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))
            .expect("chmod 0600 sandbox file");
    }

    let path = std::env::var_os("PATH").expect("PATH");
    let mut checked = Vec::new();
    for rule in recipe.logins() {
        let args = rule.args();
        let provider_idx = args
            .iter()
            .position(|arg| arg == "--provider")
            .expect("pi login rule specifies --provider");
        let provider = args[provider_idx + 1].as_str();
        if checked.contains(&provider) {
            continue;
        }
        checked.push(provider);

        let mut cmd = std::process::Command::new("pi");
        cmd.args(["--offline", "--list-models", provider])
            .env_clear()
            .env("PATH", &path)
            .env("HOME", root.path())
            .env("PI_CODING_AGENT_DIR", &agent_dir);
        for (name, value) in rule.env() {
            cmd.env(
                name,
                value.replace("{placeholder}", "pohunek-proxy-placeholder"),
            );
        }
        let output = cmd.output().expect("run pi --offline --list-models");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "pi --offline --list-models {provider} failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        assert!(
            stdout.contains(provider) && stdout.contains(model_id),
            "expected provider `{provider}` and model `{model_id}` in pi --list-models output:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
    assert_eq!(
        checked.len(),
        4,
        "must verify all 4 Pi sandbox protocol providers: {checked:?}"
    );
}
