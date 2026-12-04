use std::fmt::Write as _;
use std::path::Path;

use pohunek_test_support::wait::wait_until;

use super::hermes_provider::HermesProvider;
use super::plugin_harness::{path_str, Harness};
use super::PROFILE;

/// The profile's `[env]` lines for the loopback provider's proxy and a
/// bytecode cache below the harness root, so Hermes never writes into the
/// verified stage and the cache is the test's own.
pub(crate) fn launch_env_with_pycache(harness: &Harness, provider: &HermesProvider) -> String {
    let mut env = format!(
        "PYTHONPYCACHEPREFIX = \"{}/python-cache\"\n",
        path_str(harness.env.root())
    );
    for (name, value) in provider.proxy_env() {
        writeln!(env, "{name} = \"{value}\"").expect("write to a string");
    }
    env
}

/// Fills the profile's test-owned bytecode cache (`PYTHONPYCACHEPREFIX`, so the
/// verified stage stays unwritten). Hermes compiles the modules it imports
/// before its prompt renders, which on a slow runner outlasts the host's input
/// startup grace. A launch without input waits for the idle prompt under the
/// hang guard only, so the launch under test finds the cache filled and its
/// grace covers just the flush and render.
pub(crate) async fn warm_hermes_bytecode(harness: &Harness, provider: &HermesProvider, cwd: &Path) {
    let (code, warm) = harness
        .json(&[
            "session",
            "new",
            "--agent",
            PROFILE,
            "--cwd",
            path_str(cwd),
            "--name",
            "hermes-bytecode-warmup",
        ])
        .await;
    assert_eq!(code, 0, "launch the Hermes warm-up session: {warm}");
    let warm_id = warm["ok"]["id"]
        .as_str()
        .expect("warm-up session id")
        .to_owned();
    wait_until(
        "the warm-up Hermes session to show its idle prompt",
        || async {
            provider.assert_healthy();
            let (code, inspected) = harness.json(&["session", "inspect", &warm_id]).await;
            assert_eq!(code, 0, "inspect the warm-up Hermes session: {inspected}");
            (inspected["ok"]["activity"] == "idle").then_some(())
        },
    )
    .await;
    let (code, removed) = harness.json(&["session", "rm", &warm_id]).await;
    assert_eq!(code, 0, "remove the warm-up Hermes session: {removed}");
    let (code, missing) = harness.json(&["session", "inspect", &warm_id]).await;
    assert_eq!(code, 1, "the warm-up Hermes session is gone: {missing}");
}
