//! `pohunek assistant` installs the missing assistant package and prints a
//! runnable hint.
//!
//! A real `pohunekd` with an index trust anchor serves the installation, a
//! loopback server serves the signed schema 2 plugin index and the package
//! archive, and the CLI runs `assistant --print-prompt`, which walks the same
//! `assistant.materialize` path as a launch without needing a capable agent.

// Rust guideline compliant 2026-11-22

#![cfg(unix)]

use package::IndexChannel;
use pohunek_test_support::catalog::{anchor_for, key_id, test_key};
use serde_json::Value;

use super::plugin_catalog_install::{Anchor, Channel, Install};

#[expect(
    dead_code,
    reason = "the module is shared with scenarios that use more of its helpers"
)]
#[path = "support/assistant_index.rs"]
mod assistant_index;
// Linux-only: the fake remote daemon in S4 reaches `127.0.0.1` through
// the `connect_redirect` interposer, which relies on `LD_PRELOAD`.
// Without the gate the darwin target would keep the modules' helpers
// alive with no caller and fail `dead_code` under `-D warnings`.
#[cfg(target_os = "linux")]
#[path = "support/connect_redirect.rs"]
mod connect_redirect;
#[cfg(target_os = "linux")]
#[path = "support/pin_overlay.rs"]
mod pin_overlay;

use assistant_index::{Archive, Keys, Server, ASSISTANT_PACKAGE, INDEX_PATH};

/// A daemon with an index trust anchor, the signing keys and a loopback
/// server that serves the signed index.
struct Rig {
    install: Install,
    server: Server,
    keys: Keys,
}

impl Rig {
    /// Starts the rig, with the daemon matching index entries as core
    /// `core` (a semantic version) when one is given.
    async fn start_with_core(core: Option<&str>) -> Self {
        let root = test_key();
        let anchor = Anchor::File {
            bytes: anchor_for(&root),
            mode: 0o644,
        };
        let channel = IndexChannel::new(key_id(&root))
            .to_bytes()
            .expect("encode the index channel");
        let install = Install::start_with_core(
            &anchor,
            Some(Channel {
                bytes: &channel,
                mode: 0o644,
            }),
            core,
        )
        .await;
        Self {
            install,
            server: Server::start(),
            keys: Keys::with_root(root),
        }
    }

    async fn start() -> Self {
        Self::start_with_core(None).await
    }

    fn url(&self) -> String {
        self.server.url(INDEX_PATH)
    }

    /// Serves a signed index that lists `version` of the assistant package,
    /// and its archive.
    fn publish(&self, version: &str) -> Archive {
        let archive = assistant_index::assistant_archive(version, version);
        let path = assistant_index::archive_path(version);
        let entry = assistant_index::assistant_entry(&archive, version, self.server.url(&path));
        self.server.set(INDEX_PATH, self.keys.signed(vec![entry]));
        self.server.set(&path, archive.bytes.clone());
        archive
    }

    /// Serves a signed index whose only assistant entry carries `core`
    /// as its declared core range.
    fn publish_with_core(&self, version: &str, core: &str) -> Archive {
        let archive = assistant_index::assistant_archive(version, version);
        let path = assistant_index::archive_path(version);
        let mut entry = assistant_index::assistant_entry(&archive, version, self.server.url(&path));
        core.clone_into(&mut entry.core);
        self.server.set(INDEX_PATH, self.keys.signed(vec![entry]));
        self.server.set(&path, archive.bytes.clone());
        archive
    }

    /// Serves a signed index that lists nothing.
    fn publish_nothing(&self) {
        self.server.set(INDEX_PATH, self.keys.signed(Vec::new()));
    }

    /// Runs `assistant` with `arguments`; see [`assistant_index::run_assistant`].
    fn assistant(&self, arguments: &[&str]) -> (i32, Value, String) {
        assistant_index::run_assistant(&self.install.env, &self.url(), arguments)
    }

    /// The daemon's `assistant.materialize` listing against the spawned
    /// daemon: its verified stored index's version for this core, or why
    /// none could be listed.
    async fn materialize_listed(&self) -> Option<protocol::AssistantListing> {
        assistant_index::materialize_listed(&self.install.env).await
    }

    /// The assistant package versions the daemon lists.
    async fn listed(&self) -> Vec<Value> {
        let (_code, document) = self.install.json(&["plugin", "list"]).await;
        document["ok"]["packages"]
            .as_array()
            .expect("packages")
            .iter()
            .filter(|info| info["package"]["id"] == ASSISTANT_PACKAGE)
            .cloned()
            .collect()
    }
}

/// The daemon version the fixture daemon reports.
fn daemon_version(rig: &Rig) -> String {
    let output = rig
        .install
        .env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args(["daemon", "--version"])
        .output()
        .expect("run daemon --version");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[tokio::test]
async fn s1_missing_package_installs_from_the_index_and_launches() {
    let rig = Rig::start().await;
    let archive = rig.publish("0.42.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    assert_eq!(
        document["ok"]["intent"], "help",
        "the launch prints the prompt: {document}"
    );
    let listed = rig.listed().await;
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["selected"], true, "{listed:?}");
    assert_eq!(listed[0]["digest"], archive.digest.as_str(), "{listed:?}");
    assert!(!stderr.contains('<'), "{stderr}");
}

#[tokio::test]
async fn s2_without_yes_and_without_tty_nothing_installs() {
    let rig = Rig::start().await;
    let archive = rig.publish("0.42.0");
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_ne!(
        code, 0,
        "no TTY and no --yes installs nothing: {document} / {stderr}"
    );
    assert!(rig.listed().await.is_empty(), "nothing installed");
    assert_eq!(
        document["err"]["code"], "setup_consent_required",
        "{document} / {stderr}"
    );
    let digest = archive.digest.as_str();
    assert!(
        stderr.contains(&format!("installing {ASSISTANT_PACKAGE}@0.42.0 ({digest})")),
        "the preview names the package, version and digest: {stderr}"
    );
}

#[tokio::test]
async fn s3_index_without_the_package_names_the_daemon_version() {
    let rig = Rig::start().await;
    rig.publish_nothing();
    let version = daemon_version(&rig);
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_ne!(code, 0, "{document} / {stderr}");
    let combined = format!("{document}{stderr}");
    assert_eq!(
        document["err"]["code"], "assistant_package_missing",
        "{combined}"
    );
    assert!(
        combined.contains(&format!("not available for core v{version}")),
        "the message names the daemon version: {combined}"
    );
    assert!(
        combined.contains("pohunek assistant setup"),
        "the message names the runnable command: {combined}"
    );
    assert!(
        document["err"]["recover"]
            .as_str()
            .is_some_and(|recover| recover.contains("pohunek assistant setup")),
        "the JSON error carries the runnable remedy, not the stale daemon one: {combined}"
    );
    assert!(
        !document["err"]["recover"]
            .as_str()
            .is_some_and(|recover| recover.contains('<')),
        "no placeholder remains in the JSON recover: {combined}"
    );
    assert!(
        !combined.contains('<'),
        "no placeholder remains: {combined}"
    );
    assert!(rig.listed().await.is_empty(), "nothing installed");
}

#[tokio::test]
async fn s6_index_for_another_core_names_the_daemon_version() {
    let rig = Rig::start().await;
    // The index lists the package, but no entry supports this daemon's core:
    // the core text is checked, not assumed.
    rig.publish("9.9.9");
    let archive = assistant_index::assistant_archive("9.9.9", "9.9.9");
    let mut entry =
        assistant_index::assistant_entry(&archive, "9.9.9", rig.server.url("/9.9.9.tar.zst"));
    entry.core = "^9.0.0".to_owned();
    rig.server.set(INDEX_PATH, rig.keys.signed(vec![entry]));
    let version = daemon_version(&rig);
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_ne!(code, 0, "{document} / {stderr}");
    let combined = format!("{document}{stderr}");
    assert!(
        combined.contains(&format!("not available for core v{version}")),
        "the core gap names the daemon version: {combined}"
    );
    assert!(
        !combined.contains('<'),
        "no placeholder remains: {combined}"
    );
    assert!(rig.listed().await.is_empty(), "nothing installed");
}

#[tokio::test]
async fn s7_forward_range_entry_installs_on_a_later_core_minor() {
    // Case table R1 (#2835): the only assistant entry declares the forward
    // range `>=0.42.0, <1.0.0` (floor to the next major), so a host on a
    // later 0.x core minor selects and installs it. The archive is the
    // 0.42.0 bundle: descriptor schema and runtime_api 1, requiring
    // `package-context-v1`.
    let rig = Rig::start().await;
    let archive = rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    assert_eq!(
        document["ok"]["intent"], "help",
        "the launch prints the prompt: {document}"
    );
    let listed = rig.listed().await;
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["selected"], true, "{listed:?}");
    assert_eq!(listed[0]["digest"], archive.digest.as_str(), "{listed:?}");
    // #2835: the installed package is the version the index lists for this
    // core, so the launch carries no outdated note even though 0.42.0 is
    // older than the core version.
    assert!(
        document["ok"].get("knowledge_bundle_note").is_none(),
        "no outdated note for a forward-compatible package: {document}"
    );
    assert!(
        !stderr.contains("note: the assistant package"),
        "no note on stderr either: {stderr}"
    );
}

#[tokio::test]
async fn s8_one_minor_capped_entry_is_refused_with_the_not_listed_recovery() {
    // Case table R2 (#2835): the only assistant entry keeps the old
    // one-minor cap `>=0.42.0, <0.43.0`, which excludes this host's core,
    // so the recovery is the not-listed text naming the daemon version
    // and nothing installs. This is the failure the forward range removes.
    let rig = Rig::start().await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <0.43.0");
    let version = daemon_version(&rig);
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_ne!(code, 0, "{document} / {stderr}");
    let combined = format!("{document}{stderr}");
    assert_eq!(
        document["err"]["code"], "assistant_package_missing",
        "{combined}"
    );
    assert!(
        combined.contains(&format!("not available for core v{version}")),
        "the not-listed recovery names the daemon version: {combined}"
    );
    assert!(
        combined.contains("pohunek assistant setup"),
        "the recovery names the runnable command: {combined}"
    );
    assert!(rig.listed().await.is_empty(), "nothing installed");
}

/// Writes a signed index listing `version` as the stored index copy the
/// daemon keeps, as a daemon that fetched the newer listing would leave
/// it: the exact signed bytes at `index/official-v2.json` and the
/// sidecar `stored.json` marking when they were stored. The launch reads
/// only this copy; it never fetches (#2835 round 4).
fn store_index(rig: &Rig, version: &str) {
    let archive = assistant_index::assistant_archive(version, version);
    let path = assistant_index::archive_path(version);
    let entry = assistant_index::assistant_entry(&archive, version, rig.server.url(&path));
    let index_dir = rig.install.env.state_home().join("pohunek/plugins/index");
    std::fs::create_dir_all(&index_dir).expect("create the stored index directory");
    std::fs::write(
        index_dir.join("official-v2.json"),
        rig.keys.signed(vec![entry]),
    )
    .expect("write the stored index");
    let stored_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs();
    std::fs::write(
        index_dir.join("stored.json"),
        format!("{{\"schema\":1,\"official-v2\":{stored_at}}}"),
    )
    .expect("write the stored sidecar");
}

#[tokio::test]
async fn s9_a_bundle_below_the_listed_version_carries_the_note() {
    // #2835: the stored index lists a newer version for this core than
    // the installed bundle, so the launch carries the outdated note
    // naming both versions and the update command. The comparison is
    // against the version the stored index lists, never against the
    // core version, and the launch fetches nothing to learn it.
    let rig = Rig::start().await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    assert!(
        document["ok"].get("knowledge_bundle_note").is_none(),
        "the listed bundle carries no note: {document}"
    );
    // The stored listing moves on: a newer bundle is listed for this
    // core, but the installed one stays 0.42.0.
    store_index(&rig, "0.43.0");
    let requests = rig.server.requests().len();
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    let note = document["ok"]["knowledge_bundle_note"]
        .as_str()
        .expect("a bundle below the listed version carries a note");
    assert!(note.contains("pohunek.context.assistant 0.42.0"), "{note}");
    assert!(
        note.contains("version 0.43.0 the plugin index lists"),
        "{note}"
    );
    assert!(note.contains("pohunek setup"), "{note}");
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "the launch asked the index server for nothing"
    );
    // The JSON run never prints the note on stderr; the human line's
    // absence for a forward-compatible bundle is covered by s7.
    assert!(
        !stderr.contains("note: the assistant package"),
        "no note on stderr in a JSON run: {stderr}"
    );
}

#[tokio::test]
async fn n3_an_expired_stored_index_yields_no_note() {
    // N3 (ruling R3/C3): the daemon's stored schema 2 index has expired,
    // so the listing is unavailable and the launch carries no note.
    let rig = Rig::start().await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    // Replace the stored copy with one already expired by its own
    // expires_at: sequence one day ago with a one-minute lifetime.
    // Verification stops at the rollback guard only below the high-water
    // mark the install recorded, so the persisted verifier state is reset
    // to this document's sequence -- exactly the state of a daemon whose
    // newest stored copy is this one and has since expired.
    let archive = assistant_index::assistant_archive("0.43.0", "0.43.0");
    let path = assistant_index::archive_path("0.43.0");
    let entry = assistant_index::assistant_entry(&archive, "0.43.0", rig.server.url(&path));
    let index_dir = rig.install.env.state_home().join("pohunek/plugins/index");
    let sequence = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs()
        - 24 * 60 * 60;
    std::fs::write(
        index_dir.join("official-v2.json"),
        rig.keys.signed_short_lived(sequence, 60, vec![entry]),
    )
    .expect("write the expired stored index");
    let plugins_dir = rig.install.env.state_home().join("pohunek/plugins");
    std::fs::write(
        plugins_dir.join("index-state.json"),
        format!(
            "{{\"schema\":2,\"index_high_water\":{sequence},\"revocation_high_water\":1,\"revoked_key_ids\":[],\"reserved_runtime_ids\":[]}}"
        ),
    )
    .expect("reset the verifier high-water mark to the expired document");
    std::fs::write(
        index_dir.join("stored.json"),
        format!(
            "{{\"schema\":1,\"official-v2\":{}}}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("the clock is after the epoch")
                .as_secs()
        ),
    )
    .expect("write the stored sidecar");
    let requests = rig.server.requests().len();
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    assert!(
        document["ok"].get("knowledge_bundle_note").is_none(),
        "an expired listing carries no note: {document}"
    );
    // The daemon itself reports the expired cause: a caller never has to
    // guess whether a missing note means current or unknown.
    assert_eq!(
        rig.materialize_listed().await,
        Some(protocol::AssistantListing::Unavailable {
            unavailable: protocol::AssistantListingUnavailable::Expired,
        }),
        "the materialize result names the expired cause"
    );
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "the launch asked the index server for nothing"
    );
}

/// The bundle version one core minor above this build's, with patch 0:
/// `CARGO_PKG_VERSION` minor + 1. Derived at runtime so the newer-core
/// scenarios stay newer at every release bump instead of naming a fixed
/// minor that a bump would turn equal.
fn newer_core_bundle_version() -> String {
    let parsed =
        semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("the build version is semantic");
    format!("{}.{}.0", parsed.major, parsed.minor + 1)
}

#[tokio::test]
async fn n4_a_bundle_for_a_newer_core_carries_the_content_note() {
    // N4 (ruling C4): the installed bundle targets one core minor above
    // this build's (derived from `CARGO_PKG_VERSION`); the launch note
    // names the bundle's core against the daemon's, even when the daemon
    // lists nothing newer.
    let newer = newer_core_bundle_version();
    let rig = Rig::start().await;
    rig.publish_with_core(&newer, ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    // The first launch already carries the content note: the bundle targets
    // a core minor above this daemon's, regardless of listing.
    let first_note = document["ok"]["knowledge_bundle_note"]
        .as_str()
        .expect("a newer-core bundle carries the content note on first launch");
    assert!(first_note.contains(&newer), "{first_note}");
    // The stored listing advances to an older generation the daemon admits;
    // the installed bundle is not older than it, so the core note remains.
    store_index(&rig, "0.43.0");
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    let note = document["ok"]["knowledge_bundle_note"]
        .as_str()
        .expect("a newer-core bundle carries the content note");
    let flat: Vec<&str> = note.split_whitespace().collect();
    assert!(
        note.contains(&format!(
            "pohunek.context.assistant {newer} is built for core"
        )),
        "{note}"
    );
    let newer_core = {
        let parsed = semver::Version::parse(&newer).expect("the derived version is semantic");
        format!("{}.{}", parsed.major, parsed.minor)
    };
    assert!(
        flat.windows(2)
            .any(|w| w[0] == "core" && w[1].trim_end_matches(';') == newer_core),
        "note names the bundle core: {note}"
    );
    let daemon = daemon_version(&rig);
    let version = daemon
        .split_whitespace()
        .find(|part| part.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    let mut parts = version.split('.');
    let daemon_core = format!(
        "{}.{}",
        parts.next().unwrap_or("0"),
        parts.next().unwrap_or("0")
    );
    assert!(
        flat.windows(2)
            .any(|w| w[0] == "core" && w[1].trim_end_matches(';') == daemon_core),
        "note names the daemon core {daemon_core}: {note}"
    );
    // The store_index leg lists 0.43.0 for this core, so the note also
    // names the remedy that installs the listed version.
    assert!(
        note.contains(&format!("pohunek plugin select {ASSISTANT_PACKAGE}@0.43.0")),
        "note names the listed-version remedy: {note}"
    );
}

#[tokio::test]
async fn s10_the_launch_never_fetches_the_index() {
    // #2835 round 4: with no stored index copy at all, the launch still
    // succeeds promptly, carries no note, and opens no connection to the
    // index server. The server counts every request it receives.
    let rig = Rig::start().await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    // Drop the stored copy the install left behind.
    let index_dir = rig.install.env.state_home().join("pohunek/plugins/index");
    for name in ["official-v2.json", "stored.json"] {
        let path = index_dir.join(name);
        if path.exists() {
            std::fs::remove_file(&path).expect("remove the stored index copy");
        }
    }
    let requests = rig.server.requests().len();
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    assert!(
        document["ok"].get("knowledge_bundle_note").is_none(),
        "no stored listing, no note: {document}"
    );
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "the launch opened no connection to the index server"
    );
}

#[tokio::test]
async fn n5_the_launch_ignores_a_cli_side_stored_copy() {
    // N5 (issue #2855, ruling R3): the launch note is answered by the
    // serving daemon alone. The CLI runs with a state home separate from
    // the daemon's that holds a signed copy listing a newer version,
    // while the daemon's own copy is absent: the launch carries no
    // outdated note, because the daemon lists nothing (the CLI copy is
    // never consulted). The socket stays under the daemon's runtime
    // directory, so both processes still share one control socket.
    let rig = Rig::start().await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    // The daemon's stored copy goes away; the CLI's own state home gains
    // a signed copy listing 0.43.0 for this core.
    let daemon_index_dir = rig.install.env.state_home().join("pohunek/plugins/index");
    for name in ["official-v2.json", "stored.json"] {
        let path = daemon_index_dir.join(name);
        if path.exists() {
            std::fs::remove_file(&path).expect("remove the daemon stored index copy");
        }
    }
    let cli_state = pohunek_test_support::tempdir().expect("the CLI state home");
    let cli_index_dir = cli_state.path().join("pohunek/plugins/index");
    std::fs::create_dir_all(&cli_index_dir).expect("create the CLI stored index directory");
    let archive = assistant_index::assistant_archive("0.43.0", "0.43.0");
    let path = assistant_index::archive_path("0.43.0");
    let entry = assistant_index::assistant_entry(&archive, "0.43.0", rig.server.url(&path));
    std::fs::write(
        cli_index_dir.join("official-v2.json"),
        rig.keys.signed(vec![entry]),
    )
    .expect("write the CLI-side stored index");
    let stored_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs();
    std::fs::write(
        cli_index_dir.join("stored.json"),
        format!("{{\"schema\":1,\"official-v2\":{stored_at}}}"),
    )
    .expect("write the CLI-side stored sidecar");
    let requests = rig.server.requests().len();
    // The CLI process runs with its own state home; the daemon keeps the
    // rig's, so the socket (under the runtime directory) still reaches it.
    let (code, document, stderr) = run_assistant_with_cli_state(&rig, cli_state.path());
    assert_eq!(code, 0, "{document} / {stderr}");
    assert!(
        document["ok"].get("knowledge_bundle_note").is_none(),
        "a CLI-side copy listing a newer version never notes: {document}"
    );
    assert_eq!(
        rig.materialize_listed().await,
        Some(protocol::AssistantListing::Unavailable {
            unavailable: protocol::AssistantListingUnavailable::NoStoredIndex,
        }),
        "the daemon lists nothing: its stored copy is absent"
    );
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "the launch asked the index server for nothing"
    );
}

/// Runs `pohunek assistant --print-prompt` in the rig's environment with
/// `XDG_STATE_HOME` overridden to `state_home`, against the rig's index.
fn run_assistant_with_cli_state(rig: &Rig, state_home: &std::path::Path) -> (i32, Value, String) {
    use std::io::Read as _;

    let mut child = rig
        .install
        .env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .args([
            "assistant",
            "--agent",
            "fixture-agent",
            "--print-prompt",
            "--no-snapshot",
            "--no-start-daemon",
            "help me",
            "--json",
        ])
        .env("XDG_STATE_HOME", state_home)
        .env("POHUNEK_TEST_OFFICIAL_INDEX_URL_V2", rig.url())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the pohunek child");
    let mut stdout_pipe = child.stdout.take().expect("the child stdout pipe");
    let mut stderr_pipe = child.stderr.take().expect("the child stderr pipe");
    let stdout_thread = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut bytes);
        bytes
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut bytes);
        bytes
    });
    let status = pohunek_test_support::wait::wait_for_child_within(
        pohunek_test_support::wait::HANG_GUARD,
        "the pohunek child to exit (hang guard)",
        &mut child,
    )
    .expect("wait for the pohunek child");
    let stdout = stdout_thread.join().expect("join the stdout reader");
    let stderr = stderr_thread.join().expect("join the stderr reader");
    let document: Value = serde_json::from_slice(&stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is one JSON document ({error}): {} / {}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        )
    });
    (
        status.code().expect("exit code"),
        document,
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

#[tokio::test]
async fn s3b_installed_but_disabled_package_installs_nothing() {
    let rig = Rig::start().await;
    let archive = rig.publish("0.42.0");
    // The index lists exactly these bytes, so the manual install matches the
    // published digest and the plan sees an installed but disabled package.
    let reference = format!("{ASSISTANT_PACKAGE}@0.42.0");
    let url = rig.url();
    let (code, document) = rig
        .install
        .json(&[
            "plugin",
            "install",
            &reference,
            "--index-url",
            &url,
            "--no-enable",
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "{document}");
    let (code, document) = rig
        .install
        .json(&["plugin", "disable", ASSISTANT_PACKAGE])
        .await;
    assert_eq!(code, 0, "{document}");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_ne!(code, 0, "{document} / {stderr}");
    let combined = format!("{document}{stderr}");
    // The plan's outcome names the installed digest; the daemon's own
    // refusal for a disabled package never does.
    let recover = document["err"]["recover"].as_str().unwrap_or_default();
    assert!(
        recover.contains("pohunek plugin enable")
            && recover.contains(&format!("--digest {}", archive.digest.as_str())),
        "the plan outcome is the recover text: {combined}"
    );
    let listed = rig.listed().await;
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["digest"], archive.digest.as_str(), "{listed:?}");
    assert_eq!(listed[0]["enabled"], false, "stays disabled: {listed:?}");
}

/// A fixture remote daemon behind the overlay redirect: `host.inspect`
/// answers a minimal capability document and `assistant.materialize`
/// refuses with the historical N-1 placeholder remedy, so the remote
/// recovery branch is reached through a real connection.
///
/// Linux-only with its only caller S4: the darwin target must not keep
/// a helper no test there can reach.
#[cfg(target_os = "linux")]
fn serve_remote_missing_package(
    listener: std::net::TcpListener,
    served: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.expect("accept a fixture connection");
            let served = std::sync::Arc::clone(&served);
            std::thread::spawn(move || serve_remote_connection(stream, &served, false));
        }
    });
}

/// Serves the fixture answers on any byte stream, a TCP peer for the remote
/// scenario or a Unix socket for the local one, and records each method.
/// With `list_fails` the daemon supports index installs of a context package
/// and refuses `package.list`.
#[expect(
    clippy::too_many_lines,
    reason = "the capability document of the fixture daemon is one literal"
)]
fn serve_remote_connection<S: std::io::Read + std::io::Write>(
    stream: S,
    served: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    list_fails: bool,
) {
    use std::io::{BufRead as _, BufReader};
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).expect("read a fixture line") == 0 {
            return;
        }
        let request: protocol::Request =
            serde_json::from_str(line.trim_end()).expect("parse a request");
        served
            .lock()
            .expect("served requests")
            .push(request.method().to_owned());
        let response = if request.method() == protocol::method::ASSISTANT_MATERIALIZE {
            // The historical N-1 remedy, with placeholders the recovery
            // must replace before anything reaches the output.
            protocol::Response::err(
                protocol::PROTOCOL_VERSION,
                request.id(),
                protocol::ProtocolError::new(
                    protocol::ErrorClass::Runtime,
                    "assistant_package_missing",
                    "the assistant context package `pohunek.context.assistant` cannot be used: it is not installed".to_owned(),
                    Some(
                        "install it with `pohunek plugin install <archive> --sha256 <digest>`"
                            .to_owned(),
                    ),
                ),
            )
            .expect("valid fixture response")
        } else if list_fails && request.method() == protocol::method::PACKAGE_LIST {
            protocol::Response::err(
                protocol::PROTOCOL_VERSION,
                request.id(),
                protocol::ProtocolError::new(
                    protocol::ErrorClass::Runtime,
                    "package_list_unavailable",
                    "the package store cannot be listed".to_owned(),
                    None,
                ),
            )
            .expect("valid fixture response")
        } else if request.method() == protocol::method::HOST_INSPECT {
            protocol::Response::ok(
                protocol::PROTOCOL_VERSION,
                request.id(),
                serde_json::json!({
                    "daemon_version": "0.42.0",
                    "protocol_version": protocol::PROTOCOL_VERSION.get(),
                    "supported_agents": ["codex"],
                    "runtimes": [{"agent": "codex", "available": true, "supported": true}],
                    "git_available": true,
                    "worktree_supported": true,
                    "terminal_read_supported": true,
                    "output_read_supported": true,
                    "session_wait_supported": false,
                    "session_wait_turn_supported": false,
                    "session_new_cwd_supported": true,
                    "session_new_input_ack_supported": false,
                    "session_new_secret_env_supported": false,
                    "session_new_request_id_supported": false,
                    "session_new_context_pin_supported": false,
                    "session_new_fetch_ref_supported": false,
                    "session_attention_isolation_supported": false,
                    "session_list_tree_filters_supported": false,
                    "session_retention_selector_supported": false,
                    "session_remove_tree_supported": false,
                    "session_adopt_supported": false,
                    "package_install_commands_supported": false,
                    "package_install_index_supported": list_fails,
                    "package_bind_profile_expected_supported": false,
                    "package_install_index_context_supported": list_fails,
                    "package_create_profile_supported": false,
                    "package_create_profile_options_supported": false,
                    "package_create_preset_supported": false,
                    "package_remove_profile_supported": false,
                    "integration_agent_skill_supported": false,
                    "package_index_apply_supported": false,
                    "session_new_branch_source_supported": false,
                    "session_new_agent_options_supported": false,
                    "session_new_skip_repo_hooks_supported": false,
                }),
            )
            .expect("valid fixture response")
        } else if request.method() == protocol::method::DAEMON_HEALTH {
            protocol::Response::ok(
                protocol::PROTOCOL_VERSION,
                request.id(),
                serde_json::json!({
                    "status": "ok",
                    "daemon_version": "0.42.0",
                    "protocol_version": protocol::PROTOCOL_VERSION.get()
                }),
            )
            .expect("valid fixture response")
        } else {
            panic!(
                "the remote assistant sent an unexpected request: {}",
                request.method()
            );
        };
        writeln!(
            reader.get_mut(),
            "{}",
            serde_json::to_string(&response).expect("serialize the response")
        )
        .expect("write the fixture response");
    }
}

/// A remote `assistant_package_missing` error keeps its code and names the
/// runnable command for that host: nothing is installed remotely, because
/// `package install` is local-only.
///
/// Linux-only: the fixture reaches the fake remote daemon through the
/// `connect_redirect` interposer, which relies on `LD_PRELOAD`. macOS has no
/// `LD_PRELOAD`, so the dial would time out with `host_unreachable` there.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn s4_remote_host_installs_nothing_against_the_index() {
    use std::os::unix::fs::PermissionsExt as _;
    let rig = Rig::start().await;
    rig.publish("0.42.0");
    let root = rig.install.env.root().to_path_buf();
    for directory in ["run/pohunek", "state/pohunek", "config", "home"] {
        std::fs::create_dir_all(root.join(directory)).expect("create the test directory");
    }
    for directory in ["run/pohunek", "state/pohunek"] {
        std::fs::set_permissions(root.join(directory), std::fs::Permissions::from_mode(0o700))
            .expect("make the directory owner-private");
    }
    let (library, capture) = connect_redirect::build(&root);
    let before = pin_overlay::status(
        None,
        &[pin_overlay::Peer::new(
            "peer-remote.netbird.test",
            "100.64.0.21",
            "key-remote",
        )],
    );
    let path = pin_overlay::install(&root.join("bin"), &capture, &before, &before);
    let listener =
        std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("bind the fixture");
    let port = listener.local_addr().expect("fixture address").port();
    let served = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    serve_remote_missing_package(listener, std::sync::Arc::clone(&served));
    let url = rig.url();
    let output = rig
        .install
        .env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .env("PATH", &path)
        .env("LD_PRELOAD", &library)
        .env("POHUNEK_TEST_CONNECT_CAPTURE", &capture)
        .env("POHUNEK_REMOTE_PORT", port.to_string())
        .env("POHUNEK_TEST_OFFICIAL_INDEX_URL_V2", &url)
        .args([
            "--host",
            "peer-remote",
            "assistant",
            "--project",
            "demo",
            "--no-snapshot",
            "--no-start-daemon",
            "--yes",
            "--print-prompt",
            "--json",
            "help me",
        ])
        .output()
        .expect("run pohunek assistant");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    let document: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("stdout is one JSON document ({error}): {combined}"));
    // The fixture daemon answers through a real connection, so the remote
    // recovery branch runs: the error keeps its stable code, and the human
    // line plus the JSON remedy name the command to run on that host.
    assert!(!output.status.success(), "{combined}");
    assert_eq!(
        document["err"]["code"], "assistant_package_missing",
        "{combined}"
    );
    assert!(
        combined.contains("pohunek assistant setup"),
        "the remedy names the runnable command: {combined}"
    );
    assert!(
        combined.contains("peer-remote"),
        "the remedy names the host to run it on: {combined}"
    );
    for needle in ["<archive>", "<digest>", "--sha256 <digest>"] {
        assert!(
            !combined.contains(needle),
            "no stale placeholder reaches the output: {combined}"
        );
    }
    let served = served.lock().expect("served requests").clone();
    assert!(
        served
            .iter()
            .any(|served| served == protocol::method::ASSISTANT_MATERIALIZE),
        "materialize reached the fixture daemon: {served:?}"
    );
    assert!(
        !served
            .iter()
            .any(|served| served == protocol::method::PACKAGE_INSTALL),
        "no package mutation reached the fixture daemon: {served:?}"
    );
    assert!(
        rig.server.requests().is_empty(),
        "no install is attempted against the index: {:?}",
        rig.server.requests()
    );
    assert!(rig.listed().await.is_empty(), "nothing installed");
}

/// Binds a scripted daemon on the socket the CLI dials when it runs with the
/// returned `XDG_RUNTIME_DIR`, and returns the directory and the methods the
/// daemon served.
fn serve_scripted_daemon(
    rig: &Rig,
    list_fails: bool,
) -> (
    std::path::PathBuf,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use std::os::unix::fs::PermissionsExt as _;
    let runtime = rig.install.env.root().join("old-daemon-run");
    std::fs::create_dir_all(runtime.join("pohunek")).expect("create the socket directory");
    std::fs::set_permissions(
        runtime.join("pohunek"),
        std::fs::Permissions::from_mode(0o700),
    )
    .expect("make the socket directory owner-private");
    let listener = std::os::unix::net::UnixListener::bind(runtime.join("pohunek/daemon.sock"))
        .expect("bind the scripted daemon socket");
    let served = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let accepting = std::sync::Arc::clone(&served);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.expect("accept a fixture connection");
            let served = std::sync::Arc::clone(&accepting);
            std::thread::spawn(move || serve_remote_connection(stream, &served, list_fails));
        }
    });
    (runtime, served)
}

/// A daemon that cannot list its packages leaves the plan with a gap, as the
/// upgrade step does, instead of an install that would replace a selection
/// the plan could not read.
#[tokio::test]
async fn a_list_error_makes_the_setup_plan_a_gap_not_an_install() {
    let rig = Rig::start().await;
    rig.publish("0.42.0");
    let (runtime, served) = serve_scripted_daemon(&rig, true);
    let url = rig.url();
    let output = rig
        .install
        .env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("POHUNEK_TEST_OFFICIAL_INDEX_URL_V2", &url)
        .args([
            "assistant",
            "--agent",
            "fixture-agent",
            "--print-prompt",
            "--no-snapshot",
            "--no-start-daemon",
            "--yes",
            "--json",
            "help me",
        ])
        .output()
        .expect("run pohunek assistant");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{combined}");
    assert!(
        combined.contains("the package store cannot be listed"),
        "the list error is the gap: {combined}"
    );
    let served = served.lock().expect("served requests").clone();
    assert!(
        served
            .iter()
            .any(|served| served == protocol::method::PACKAGE_LIST),
        "the plan asked the daemon to list: {served:?}"
    );
    assert!(
        !served
            .iter()
            .any(|served| served == protocol::method::PACKAGE_INSTALL),
        "nothing was installed: {served:?}"
    );
    assert!(rig.listed().await.is_empty(), "nothing installed");
}

/// A local launch against a daemon that still answers the N-1 placeholder
/// remedy: the CLI prints the plan's outcome for an empty index, never the
/// daemon's placeholder text. The scripted daemon owns the socket the CLI
/// dials; the real daemon of the rig only supplies the trust anchor and the
/// index.
#[tokio::test]
async fn s5_old_daemon_placeholder_hint_never_reaches_the_local_output() {
    let rig = Rig::start().await;
    rig.publish_nothing();
    let (runtime, served) = serve_scripted_daemon(&rig, false);
    let url = rig.url();
    let output = rig
        .install
        .env
        .command(pohunek_test_support::bin_exe("pohunek"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("POHUNEK_TEST_OFFICIAL_INDEX_URL_V2", &url)
        .args([
            "assistant",
            "--agent",
            "fixture-agent",
            "--print-prompt",
            "--no-snapshot",
            "--no-start-daemon",
            "--yes",
            "--json",
            "help me",
        ])
        .output()
        .expect("run pohunek assistant");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    let document: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("stdout is one JSON document ({error}): {combined}"));
    assert!(!output.status.success(), "{combined}");
    assert_eq!(
        document["err"]["code"], "assistant_package_missing",
        "{combined}"
    );
    assert!(
        combined.contains("pohunek assistant setup"),
        "the plan outcome names the runnable command: {combined}"
    );
    for needle in ["<archive>", "<digest>", "--sha256 <digest>"] {
        assert!(
            !combined.contains(needle),
            "the old placeholder never reaches the output: {combined}"
        );
    }
    let served = served.lock().expect("served requests").clone();
    assert!(
        served
            .iter()
            .any(|served| served == protocol::method::ASSISTANT_MATERIALIZE),
        "materialize reached the old daemon: {served:?}"
    );
    assert!(rig.listed().await.is_empty(), "nothing installed");
}

#[tokio::test]
async fn s5_old_placeholder_hint_never_reaches_the_output() {
    // The unit tests in `assistant::tests` prove the stable-code match and
    // the remedy replacement against a synthetic N-1 error carrying
    // `<archive> --sha256 <digest>`. This scenario proves the same property
    // end to end: every `assistant_package_missing` failure the CLI prints
    // — including the index and daemon errors below — carries the plan's
    // runnable outcome, never a placeholder.
    let rig = Rig::start().await;
    rig.publish_nothing();
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_ne!(code, 0, "{document} / {stderr}");
    assert_eq!(
        document["err"]["code"], "assistant_package_missing",
        "{document} / {stderr}"
    );
    let combined = format!("{document}{stderr}");
    assert!(
        combined.contains("pohunek assistant setup"),
        "the runnable command reaches the output: {combined}"
    );
    for needle in ["<archive>", "<digest>", "<sha256>", "<digest-from"] {
        assert!(
            !combined.contains(needle),
            "no placeholder reaches the output: {combined}"
        );
    }
}

/// Writes a signed index listing several assistant generations as the stored
/// copy the daemon keeps, each entry carrying `core` as its declared core
/// range. The pairs are `(version, core range)`.
fn store_generations(rig: &Rig, generations: &[(&str, &str)]) {
    let entries: Vec<_> = generations
        .iter()
        .map(|(version, core)| {
            let archive = assistant_index::assistant_archive(version, version);
            let mut entry = assistant_index::assistant_entry(
                &archive,
                version,
                rig.server.url(&assistant_index::archive_path(version)),
            );
            (*core).clone_into(&mut entry.core);
            entry
        })
        .collect();
    let index_dir = rig.install.env.state_home().join("pohunek/plugins/index");
    std::fs::create_dir_all(&index_dir).expect("create the stored index directory");
    std::fs::write(index_dir.join("official-v2.json"), rig.keys.signed(entries))
        .expect("write the stored index");
    let stored_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs();
    std::fs::write(
        index_dir.join("stored.json"),
        format!("{{\"schema\":1,\"official-v2\":{stored_at}}}"),
    )
    .expect("write the stored sidecar");
}

#[tokio::test]
async fn n2_the_daemon_listing_picks_the_highest_generation_its_core_admits() {
    // N2 (ruling R3): the daemon's stored index lists the assistant
    // generations of issue #2853, each floored at its own core minor. This
    // daemon's core (0.46.x) admits the 0.46.2 generation, so the listing
    // that drives the launch note names 0.46.2, not the older 0.45.0 or
    // 0.44.1 the same index also lists. The launch notes the installed
    // bundle is older than 0.46.2 and names that version; nothing is
    // fetched from the index server to learn it.
    let rig = Rig::start().await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    store_generations(
        &rig,
        &[
            ("0.44.1", ">=0.44.0, <1.0.0"),
            ("0.45.0", ">=0.45.0, <1.0.0"),
            ("0.46.2", ">=0.46.0, <1.0.0"),
        ],
    );
    let requests = rig.server.requests().len();
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    let note = document["ok"]["knowledge_bundle_note"]
        .as_str()
        .expect("a bundle below the daemon-listed generation carries a note");
    assert!(note.contains("pohunek.context.assistant 0.42.0"), "{note}");
    assert!(
        note.contains("version 0.46.2 the plugin index lists"),
        "{note}"
    );
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "the launch asked the index server for nothing"
    );
}

#[tokio::test]
async fn n2_an_older_host_lists_its_own_generation() {
    // N2's older-host leg (ruling R3): over the same generation index, a
    // core 0.44.3 host admits only the 0.44.1 generation (floored at core
    // 0.44.0); the 0.45.0 and 0.46.2 generations floor above it. The
    // daemon listing therefore names 0.44.1, and a bundle older than that
    // is noted against 0.44.1, never against a generation its core cannot
    // use.
    let rig = Rig::start_with_core(Some("0.44.3")).await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    store_generations(
        &rig,
        &[
            ("0.44.1", ">=0.44.0, <1.0.0"),
            ("0.45.0", ">=0.45.0, <1.0.0"),
            ("0.46.2", ">=0.46.0, <1.0.0"),
        ],
    );
    let requests = rig.server.requests().len();
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    let note = document["ok"]["knowledge_bundle_note"]
        .as_str()
        .expect("a bundle below the daemon-listed generation carries a note");
    assert!(note.contains("pohunek.context.assistant 0.42.0"), "{note}");
    assert!(
        note.contains("version 0.44.1 the plugin index lists"),
        "{note}"
    );
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "the launch asked the index server for nothing"
    );
}

#[tokio::test]
async fn n2_a_newer_host_without_a_build_lists_the_latest_generation() {
    // N2's newer-host-without-a-build leg (ruling R3): over the same
    // generation index, a core 0.48.0 host admits every generation, but
    // no build floors at 0.48, so the highest admitted is still 0.46.2.
    // The daemon listing names 0.46.2: a later core minor with no new
    // package release is current at the newest generation, not outdated
    // against a version that does not exist.
    let rig = Rig::start_with_core(Some("0.48.0")).await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    store_generations(
        &rig,
        &[
            ("0.44.1", ">=0.44.0, <1.0.0"),
            ("0.45.0", ">=0.45.0, <1.0.0"),
            ("0.46.2", ">=0.46.0, <1.0.0"),
        ],
    );
    let requests = rig.server.requests().len();
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    let note = document["ok"]["knowledge_bundle_note"]
        .as_str()
        .expect("a bundle below the daemon-listed generation carries a note");
    assert!(note.contains("pohunek.context.assistant 0.42.0"), "{note}");
    assert!(
        note.contains("version 0.46.2 the plugin index lists"),
        "{note}"
    );
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "the launch asked the index server for nothing"
    );
}

#[tokio::test]
async fn n2_a_core_below_every_generation_floor_lists_nothing_newer() {
    // N2's core-unsupported leg (ruling R3): when every listed generation
    // floors above this daemon's core, the daemon lists no version for its
    // core and the launch carries no outdated note, even though the index
    // lists newer bundles. The stored copy is rewritten to a single future
    // generation and the launch of the installed bundle stays quiet.
    let rig = Rig::start().await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    store_generations(&rig, &[("0.99.0", ">=999.0.0, <1000.0.0")]);
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    assert!(
        document["ok"].get("knowledge_bundle_note").is_none(),
        "no generation the core admits, no note: {document}"
    );
    assert_eq!(
        rig.materialize_listed().await,
        Some(protocol::AssistantListing::Unavailable {
            unavailable: protocol::AssistantListingUnavailable::NotListedForCore,
        }),
        "the materialize result names the not-listed-for-core cause"
    );
}

#[tokio::test]
async fn not_listed_when_the_verified_index_has_no_assistant_entry() {
    // A verified stored index with no assistant entry at all reports
    // `not_listed`, distinct from `not_listed_for_core` (entries exist
    // but none admits this core).
    let rig = Rig::start().await;
    rig.publish_with_core("0.42.0", ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    store_generations(&rig, &[]);
    assert_eq!(
        rig.materialize_listed().await,
        Some(protocol::AssistantListing::Unavailable {
            unavailable: protocol::AssistantListingUnavailable::NotListed,
        }),
        "no assistant entry at all is not_listed"
    );
}

#[tokio::test]
async fn c4_no_remedy_when_the_listed_version_equals_the_bundle() {
    // When the daemon lists the very bundle that is running for its own
    // core, the core-mismatch note carries no remedy: selecting the
    // listed version would change nothing.
    let newer = newer_core_bundle_version();
    let rig = Rig::start().await;
    rig.publish_with_core(&newer, ">=0.42.0, <1.0.0");
    let (code, document, stderr) = rig.assistant(&["--yes", "help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    store_index(&rig, &newer);
    let (code, document, stderr) = rig.assistant(&["help me"]);
    assert_eq!(code, 0, "{document} / {stderr}");
    let note = document["ok"]["knowledge_bundle_note"]
        .as_str()
        .expect("a newer-core bundle carries the content note");
    assert!(
        !note.contains("pohunek plugin select"),
        "no remedy when listed equals the bundle: {note}"
    );
    assert!(
        note.contains("may use behaviour of the newer core"),
        "the note is not inverted: {note}"
    );
}
