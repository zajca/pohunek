//! The assistant package step of `pohunek service upgrade`: after a committed
//! upgrade it installs the version the signed plugin index lists for the new
//! core, keeps what the owner set, and reports every outcome without failing
//! the upgrade.
//!
//! A real `pohunekd` that holds an index trust anchor serves the installation,
//! the real `pohunek` binary installs the package that is selected before the
//! upgrade, and a loopback server serves the signed schema 2 index and the
//! archive. The step is driven through the seam `upgrade_assistant::reconcile`,
//! which is the CLI action minus the engine (the engine cannot stage an older
//! to newer core change in-process).

// Rust guideline compliant 2026-11-21

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use package::{build_archive, read_archive, ArchiveEntry, IndexChannel, Limits, PackageDigest};
use pohunek_cli::service::report::{AcceptanceGroups, AssistantPackageStatus, UpgradeReport};
use pohunek_cli::service::VERSION;
use pohunek_cli::upgrade_assistant::{self, Options};
use pohunek_platform::paths::{BasePaths, PathEnv, Platform};
use pohunek_test_support::catalog::{
    anchor_for, catalog_of, host_platform, key_id, signed, test_key, ANY_CORE, WINDOW_END,
};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::process_env::ProcessEnv;
use pohunek_test_support::wait::{guard_within, HANG_GUARD};
use serde_json::Value;

use super::plugin_catalog_install::{entry_for, Anchor, Channel, Install};

#[expect(
    dead_code,
    reason = "the module is shared with scenarios that use more of its helpers"
)]
#[path = "support/assistant_index.rs"]
mod assistant_index;

use assistant_index::{Archive, Keys, Server, ASSISTANT_PACKAGE, INDEX_PATH};

/// A version older than every core this build can be.
const OLDER_VERSION: &str = "0.0.1";

/// A version no real core has reached.
const FUTURE_VERSION: &str = "99.0.0";

/// Writes an assistant context package archive of `version` below `dir` and
/// returns its path and bare SHA-256 hex.
fn context_archive(dir: &Path, version: &str) -> (PathBuf, String) {
    let manifest = format!(
        "schema = 1\nid = \"{ASSISTANT_PACKAGE}\"\nversion = \"{version}\"\nruntime_api = 1\nrequires = [\"package-context-v1\"]\n\n[context]\ndir = \"bundle\"\n"
    );
    let entries = [
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            contents: manifest.into_bytes(),
            executable: false,
        },
        ArchiveEntry {
            path: "bundle/index.md".to_owned(),
            contents: b"# Index\n".to_vec(),
            executable: false,
        },
    ];
    let bytes = build_archive(&entries, &Limits::DEFAULT).expect("the package archive builds");
    let digest = read_archive(&bytes, &Limits::DEFAULT)
        .expect("the archive reads")
        .digest()
        .clone();
    let path = dir.join(format!("assistant-{version}.tar.zst"));
    fs::write(&path, bytes).expect("write the context archive");
    (
        path,
        digest.as_str().trim_start_matches("sha256:").to_owned(),
    )
}

/// The version the archive's descriptor declares.
fn archive_version(archive: &Archive) -> String {
    let verified = read_archive(&archive.bytes, &Limits::DEFAULT).expect("the archive reads");
    let descriptor = verified
        .entries()
        .iter()
        .find(|entry| entry.path == "runtime.toml")
        .expect("the archive holds a descriptor");
    let table: toml::Table = std::str::from_utf8(&descriptor.contents)
        .expect("the descriptor is UTF-8")
        .parse()
        .expect("the descriptor is TOML");
    table["version"]
        .as_str()
        .expect("the descriptor names a version")
        .to_owned()
}

/// An upgrade report that moved the core from `from` to `to`.
fn upgrade_report(from: &str, to: &str) -> UpgradeReport {
    UpgradeReport {
        warnings: Vec::new(),
        from_version: from.to_owned(),
        to_version: to.to_owned(),
        unchanged: false,
        resumed: false,
        rolled_back: None,
        removed_versions: Vec::new(),
        kept_versions: Vec::new(),
        gc_error: None,
        preflight: None,
        accepted_runtime_loss: false,
        acceptance: AcceptanceGroups::default(),
        config_schema_migration: None,
        runtimes: None,
        integrations: Vec::new(),
        repair: None,
        refused_entries: Vec::new(),
        assistant: None,
    }
}

/// One installed version of the assistant package as the daemon lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Listed {
    version: String,
    digest: String,
    selected: bool,
    enabled: bool,
}

/// A daemon with an index trust anchor, the signing keys and a loopback
/// server that serves the signed index.
struct Rig {
    install: Install,
    server: Server,
    keys: Keys,
}

impl Rig {
    async fn start() -> Self {
        let root = test_key();
        let anchor = Anchor::File {
            bytes: anchor_for(&root),
            mode: 0o644,
        };
        let channel = IndexChannel::new(key_id(&root))
            .to_bytes()
            .expect("encode the index channel");
        let install = Install::start_with_channel(
            &anchor,
            Some(Channel {
                bytes: &channel,
                mode: 0o644,
            }),
        )
        .await;
        Self {
            install,
            server: Server::start(),
            keys: Keys::with_root(root),
        }
    }

    /// The paths of the installation the daemon serves.
    fn base(&self) -> BasePaths {
        base_paths(&self.install.env)
    }

    fn url(&self) -> String {
        self.server.url(INDEX_PATH)
    }

    /// The assistant package step of the `pohunek setup` plan against this
    /// rig, driven directly so rows whose selection serves are judged by the
    /// plan too, not only by the launch.
    async fn plan_step(&self) -> pohunek_cli::host_setup::AssistantStep {
        pohunek_cli::host_setup::assistant_plan(&self.base(), Some(&self.url())).await
    }

    /// Serves a signed index that lists `version` of the package, and its
    /// archive.
    fn publish(&self, version: &str) -> Archive {
        let archive = assistant_index::assistant_archive(version, version);
        let path = assistant_index::archive_path(version);
        let entry = assistant_index::assistant_entry(&archive, version, self.server.url(&path));
        self.server.set(INDEX_PATH, self.keys.signed(vec![entry]));
        self.server.set(&path, archive.bytes.clone());
        archive
    }

    /// Serves a signed index that lists nothing.
    fn publish_nothing(&self) {
        self.server.set(INDEX_PATH, self.keys.signed(Vec::new()));
    }

    /// Installs `version` of the package through a signed index, as the owner
    /// would, and selects it.
    async fn install_by_digest(&self, version: &str) -> String {
        let dir = self.install.env.root().to_path_buf();
        let (path, digest) = context_archive(&dir, version);
        let bytes = fs::read(&path).expect("read the context archive");
        let archive = Archive {
            bytes,
            digest: PackageDigest::parse(&format!("sha256:{digest}")).expect("digest"),
        };
        self.install_archive(&archive, false).await;
        format!("sha256:{digest}")
    }

    /// Installs `archive` by digest with `--no-enable`, as the owner would:
    /// the package is installed disabled and, while another version is
    /// installed, unselected.
    async fn install_archive_disabled(&self, archive: &Archive) {
        self.install_archive(archive, true).await;
    }

    /// Installs `archive` by digest enabled and unselected, as `plugin
    /// install` does while another version of the package is installed.
    async fn install_archive_enabled(&self, archive: &Archive) {
        self.install_archive(archive, false).await;
    }

    /// Installs `archive` through a signed index for that archive alone;
    /// `--no-enable` when `disabled`.
    async fn install_archive(&self, archive: &Archive, disabled: bool) {
        let path = self
            .install
            .write("assistant-archive.tar.zst", &archive.bytes);
        let index = self.local_index(archive);
        let mut arguments = vec![
            "plugin",
            "install",
            path.to_str().expect("UTF-8 path"),
            "--index",
            index.to_str().expect("UTF-8 path"),
            "--yes",
        ];
        if disabled {
            arguments.push("--no-enable");
        }
        let (code, document) = self.install.json(&arguments).await;
        assert_eq!(code, 0, "{document}");
    }

    /// A signed index that lists only `archive`, at the sequence the server
    /// index already published, so neither document is a rollback of the
    /// other. Without a published server index the document is signed now.
    fn local_index(&self, archive: &Archive) -> PathBuf {
        let version = archive_version(archive);
        let entry = assistant_index::assistant_entry(
            archive,
            &version,
            "https://localhost/assistant.tar.zst".to_owned(),
        );
        let sequence = self
            .server
            .body(INDEX_PATH)
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|document| document["index"]["sequence"].as_u64())
            .unwrap_or_else(now);
        let document = self.keys.document(&self.keys.key, sequence, vec![entry]);
        self.install.write("assistant-local-index.json", &document)
    }

    /// Installs `version` through the redirected official index, so the
    /// daemon records the package official and revocable; it stays
    /// unselected while another version of the package is selected.
    async fn install_listed_via_index(&self, version: &str) {
        let pinned = format!("{ASSISTANT_PACKAGE}@{version}");
        let output = self
            .install
            .run_with_env(
                &["plugin", "install", &pinned, "--yes", "--json"],
                &[("POHUNEK_TEST_OFFICIAL_INDEX_URL_V2", &self.url())],
            )
            .await;
        assert!(
            output.status.success(),
            "plugin install {pinned}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Disables `digest`, as `plugin disable` does.
    async fn disable(&self, digest: &str) {
        let (code, document) = self
            .install
            .json(&["plugin", "disable", ASSISTANT_PACKAGE, "--digest", digest])
            .await;
        assert_eq!(code, 0, "{document}");
    }

    /// Uninstalls `digest`, as `plugin uninstall` does; uninstalling the
    /// selected version clears the selection.
    async fn uninstall(&self, digest: &str) {
        let (code, document) = self
            .install
            .json(&[
                "plugin",
                "uninstall",
                ASSISTANT_PACKAGE,
                "--digest",
                digest,
                "--yes",
            ])
            .await;
        assert_eq!(code, 0, "{document}");
    }

    /// Runs each ` && `-separated part of a hold's `command` as the owner
    /// would, with the official index redirected to the rig's server, and
    /// asserts every part exits 0.
    async fn run_command(&self, command: &str) {
        for part in command.split(" && ") {
            let part = part.strip_prefix("pohunek ").unwrap_or(part);
            let mut arguments: Vec<&str> = part.split_whitespace().collect();
            arguments.push("--json");
            let output = self
                .install
                .run_with_env(
                    &arguments,
                    &[("POHUNEK_TEST_OFFICIAL_INDEX_URL_V2", &self.url())],
                )
                .await;
            assert!(
                output.status.success(),
                "{part}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// The assistant package versions the daemon lists.
    async fn listed(&self) -> Vec<Listed> {
        let mut listed: Vec<Listed> = self
            .install
            .packages()
            .await
            .iter()
            .filter(|info| info["package"]["id"] == ASSISTANT_PACKAGE)
            .map(|info| Listed {
                version: info["package"]["version"]
                    .as_str()
                    .expect("version")
                    .to_owned(),
                digest: info["digest"].as_str().expect("digest").to_owned(),
                selected: info["selected"].as_bool().expect("selected"),
                enabled: info["enabled"].as_bool().expect("enabled"),
            })
            .collect();
        listed.sort_by(|left, right| left.version.cmp(&right.version));
        listed
    }

    /// The selected assistant package, when one is selected.
    async fn selected(&self) -> Option<Listed> {
        self.listed().await.into_iter().find(|entry| entry.selected)
    }

    /// Runs `pohunek assistant --yes`, whose plan is the one `pohunek setup`
    /// makes, against the same daemon and index, with the child wait bounded
    /// by the shard leg ceiling (`HANG_GUARD` outside a shard).
    fn setup(&self) -> (i32, Value, String) {
        self.setup_within(HANG_GUARD)
    }

    /// [`Self::setup`] with the blocking child wait bounded by `ceiling`:
    /// the shard budget time left, so a late `check_setup` leg is bounded by
    /// the shard budget, not a fresh `HANG_GUARD`, even though the wait
    /// blocks the task thread and the async guard cannot fire during it.
    fn setup_within(&self, ceiling: Duration) -> (i32, Value, String) {
        assistant_index::run_assistant_within(
            ceiling,
            &self.install.env,
            &self.url(),
            &["--yes", "help me"],
        )
    }

    /// Makes the daemon hold `digest` revoked: a signed catalog that lists a
    /// fixture runtime package and revokes `digest` is installed.
    async fn revoke(&self, digest: &package::PackageDigest) {
        let built = self.install.archive("1.0.0");
        let mut catalog = catalog_of(
            1,
            WINDOW_END,
            vec![entry_for(&built, "1.0.0", &host_platform(), ANY_CORE)],
        );
        catalog.revoked_digests = vec![digest.clone()];
        let path = self
            .install
            .write("revoking-catalog.json", &signed(&self.keys.root, catalog));
        let (code, document) = self.install.install_catalog(&built, &path).await;
        assert_eq!(code, 0, "{document}");
    }

    /// Removes the installed root of `digest`, so the daemon lists it faulted.
    fn damage_root(&self, digest: &package::PackageDigest) {
        let root = self
            .install
            .env
            .state_home()
            .join("pohunek/plugins/packages")
            .join(digest.as_str().trim_start_matches("sha256:"));
        fs::remove_dir_all(&root).expect("remove the installed package root");
    }

    /// The upgrade step for a core that moved from `from` to `to`.
    async fn reconcile(&self, from: &str, to: &str, opt_out: bool, repair: bool) -> UpgradeReport {
        let url = self.url();
        let options = Options {
            opt_out,
            repair,
            index_url: Some(&url),
        };
        upgrade_assistant::reconcile(upgrade_report(from, to), &self.base(), &options).await
    }

    /// The upgrade step of the usual run: the core moves from the older
    /// version to this build.
    async fn upgrade(&self) -> UpgradeReport {
        self.reconcile(OLDER_VERSION, VERSION, false, false).await
    }
}

/// The paths of the installation of `env`.
fn base_paths(env: &TestEnv) -> BasePaths {
    BasePaths::resolve_for(
        Platform::current().expect("platform"),
        nix::unistd::Uid::effective().as_raw(),
        &PathEnv {
            xdg_runtime_dir: Some(env.runtime_dir().into()),
            xdg_data_home: Some(env.data_home().into()),
            xdg_state_home: Some(env.state_home().into()),
            xdg_cache_home: Some(env.cache_home().into()),
            xdg_config_home: Some(env.config_home().into()),
            home: Some(env.home().into()),
        },
    )
    .expect("resolve the installation paths")
}

/// The report as the `--json` document the upgrade prints.
fn as_json(report: &UpgradeReport) -> Value {
    serde_json::to_value(report).expect("the upgrade report serializes")
}

/// The `assistant.install` object of `document`; panics when it is absent.
fn install_of(document: &Value) -> &Value {
    let install = &document["assistant"]["install"];
    assert!(install.is_object(), "{document}");
    install
}

/// Asserts that the install step failed and its detail contains `needle`.
fn assert_failed(document: &Value, needle: &str) {
    let install = install_of(document);
    assert_eq!(install["result"], "failed", "{document}");
    let detail = install["detail"]
        .as_str()
        .expect("the failure has a detail");
    assert!(detail.contains(needle), "{needle}: {detail}");
}

/// Whether the daemon lists one version of the package, selected.
fn only_selected(listed: &[Listed], version: &str) -> bool {
    listed.len() == 1 && listed[0].selected && listed[0].version == version
}

/// The upgrade installs the version the index lists for the new core when the
/// selected one is older, selects it in one step, keeps the old version
/// installed and reports both digests. A second upgrade finds it current and
/// asks nobody.
#[tokio::test]
async fn the_upgrade_installs_the_listed_package_over_an_older_selection() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    let archive = rig.publish(VERSION);
    assert!(only_selected(&rig.listed().await, OLDER_VERSION));

    let report = rig.upgrade().await;
    let document = as_json(&report);
    let assistant = &document["assistant"];
    assert_eq!(assistant["status"], "current", "{document}");
    assert_eq!(assistant["version"], VERSION, "{document}");
    let install = install_of(&document);
    assert_eq!(install["result"], "installed", "{document}");
    assert_eq!(install["version"], VERSION, "{document}");
    assert_eq!(install["digest"], archive.digest.as_str(), "{document}");
    assert_eq!(install["replaced_version"], OLDER_VERSION, "{document}");
    assert_eq!(install["replaced_digest"], old_digest, "{document}");
    let text = upgrade_assistant::render_report(&report);
    assert!(
        text.contains(&format!(
            "{OLDER_VERSION} -> {VERSION} installed from the plugin index"
        )),
        "{text}"
    );

    let listed = rig.listed().await;
    assert_eq!(
        listed.len(),
        2,
        "the old digest stays installed: {listed:?}"
    );
    let selected = rig.selected().await.expect("a version is selected");
    assert_eq!(selected.version, VERSION);
    assert_eq!(selected.digest, archive.digest.as_str());
    assert!(selected.enabled);

    // A forward install fetched the index exactly once: the resolve and
    // the install stage from the same fetch.
    assert_eq!(
        rig.server
            .requests()
            .iter()
            .filter(|path| path.as_str() == INDEX_PATH)
            .count(),
        1,
        "the index is fetched once: {:?}",
        rig.server.requests()
    );
    let requests = rig.server.requests().len();
    assert!(requests > 0);
    let again = document_of_upgrade(&rig).await;
    assert_eq!(again["assistant"]["status"], "current", "{again}");
    // The serving selection asks the listing once (#2835) and `decide`
    // keeps it: the outcome is `current`, nothing installs.
    assert_eq!(install_of(&again)["result"], "current", "{again}");
    assert_eq!(
        rig.server.requests().len(),
        requests + 1,
        "a serving selection asks the listing once"
    );
}

async fn document_of_upgrade(rig: &Rig) -> Value {
    as_json(&rig.upgrade().await)
}

/// An absent package is installed as `pohunek setup` installs it; an index
/// that lists nothing, or nothing newer than the selection, leaves the old
/// package and says the package is not published.
#[tokio::test]
async fn an_unpublished_package_is_reported_and_the_old_one_stays() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;

    // Nothing installed and nothing listed.
    rig.publish_nothing();
    let report = rig.upgrade().await;
    let document = as_json(&report);
    assert_eq!(document["assistant"]["status"], "absent", "{document}");
    let install = install_of(&document);
    assert_eq!(install["result"], "not_published", "{document}");
    assert_eq!(install["command"], "pohunek setup", "{document}");
    assert!(rig.listed().await.is_empty());
    let text = upgrade_assistant::render_report(&report);
    assert!(
        text.contains("pohunek setup") && text.contains(VERSION),
        "{text}"
    );

    // An older package is selected and the index lists nothing for the core:
    // with no listed version to be older than, the state reads `current`
    // (#2835) and the install step still reports `not_published`.
    rig.install_by_digest(OLDER_VERSION).await;
    let report = rig.upgrade().await;
    let document = as_json(&report);
    assert_eq!(document["assistant"]["status"], "current", "{document}");
    assert_eq!(
        install_of(&document)["result"],
        "not_published",
        "{document}"
    );
    assert!(install_of(&document)["detail"]
        .as_str()
        .expect("detail")
        .contains(OLDER_VERSION));
    assert!(only_selected(&rig.listed().await, OLDER_VERSION));

    // The index lists only the version that is selected already: the
    // installed package is current even though it is older than the core
    // version (forward compatibility).
    rig.publish(OLDER_VERSION);
    let document = document_of_upgrade(&rig).await;
    assert_eq!(document["assistant"]["status"], "current", "{document}");
    assert_eq!(install_of(&document)["result"], "current", "{document}");
    assert!(only_selected(&rig.listed().await, OLDER_VERSION));

    // The first listing for the core installs it, as the setup does.
    let fresh = Rig::start().await;
    let archive = fresh.publish(VERSION);
    let document = document_of_upgrade(&fresh).await;
    let install = install_of(&document);
    assert_eq!(install["result"], "installed", "{document}");
    assert_eq!(install["replaced_version"], Value::Null, "{document}");
    let selected = fresh.selected().await.expect("selected");
    assert_eq!(selected.digest, archive.digest.as_str());
}

/// An index that lists the package only for a core this build is not in, or
/// only for another platform, is "not published" for this host, not a failure.
#[tokio::test]
async fn an_entry_for_another_core_or_platform_is_not_published() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let archive = assistant_index::assistant_archive(VERSION, VERSION);
    let path = assistant_index::archive_path(VERSION);

    // The only entry needs a core far above this build.
    let mut entry = assistant_index::assistant_entry(&archive, VERSION, rig.server.url(&path));
    entry.core = format!(">={FUTURE_VERSION}");
    rig.server.set(INDEX_PATH, rig.keys.signed(vec![entry]));
    let document = document_of_upgrade(&rig).await;
    assert_eq!(
        install_of(&document)["result"],
        "not_published",
        "{document}"
    );
    assert!(rig.listed().await.is_empty());

    // The only entry is for a platform this host is not.
    let mut entry = assistant_index::assistant_entry(&archive, VERSION, rig.server.url(&path));
    entry.platforms = vec!["unlisted-os-unlisted-arch".to_owned()];
    rig.server.set(INDEX_PATH, rig.keys.signed(vec![entry]));
    let document = document_of_upgrade(&rig).await;
    assert_eq!(
        install_of(&document)["result"],
        "not_published",
        "{document}"
    );
    assert!(rig.listed().await.is_empty());
}

/// #2835: a selected package that is the highest (only) version the index
/// lists for this core — and older than the core version itself — is
/// current: no outdated line and no `not_published`.
#[tokio::test]
async fn a_forward_compatible_selection_is_current_not_not_published() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    rig.publish(OLDER_VERSION);
    rig.install_by_digest(OLDER_VERSION).await;
    let report = rig.upgrade().await;
    let document = as_json(&report);
    assert_eq!(document["assistant"]["status"], "current", "{document}");
    if let Some(install) = document["assistant"].get("install") {
        assert!(
            install.is_null() || install["result"] == "current",
            "{document}"
        );
    }
    let text = upgrade_assistant::render_report(&report);
    assert!(
        !text.contains("not published") && !text.contains("older than"),
        "{text}"
    );
    assert!(only_selected(&rig.listed().await, OLDER_VERSION));
}

/// An index or an archive that cannot be fetched, a signature the host does
/// not trust and an archive whose bytes are not the listed digest are refused
/// without a change, and a later good index installs: a refused install does
/// not leave the daemon's index mark above a good document.
#[tokio::test]
async fn a_refused_install_changes_nothing_and_a_later_good_index_installs() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    let before = rig.listed().await;
    let archive = rig.publish(VERSION);
    let archive_path = assistant_index::archive_path(VERSION);

    // The archive is gone.
    rig.server.remove(&archive_path);
    let document = document_of_upgrade(&rig).await;
    assert_failed(&document, "package archive cannot be fetched");
    assert_eq!(
        install_of(&document)["command"],
        "pohunek setup",
        "{document}"
    );
    assert_eq!(document["assistant"]["status"], "outdated", "{document}");
    assert_eq!(rig.listed().await, before);

    // The index is gone: no listing can be read, so the serving
    // selection is reported `current` (not compared), never `failed`
    // (#2835 round 4).
    rig.server.remove(INDEX_PATH);
    let document = document_of_upgrade(&rig).await;
    assert_eq!(document["assistant"]["status"], "current", "{document}");
    let install = install_of(&document);
    assert_eq!(install["result"], "current", "{document}");
    let detail = install["detail"].as_str().expect("detail");
    // The drop to `current` names the cause: the index could not be fetched.
    assert!(
        detail.contains("not compared") && detail.contains("plugin index cannot be fetched"),
        "{detail}"
    );
    assert_eq!(rig.listed().await, before);

    // The archive bytes are not the listed digest.
    let other = assistant_index::assistant_archive(VERSION, "other bytes");
    let entry = assistant_index::assistant_entry(&archive, VERSION, rig.server.url(&archive_path));
    rig.server.set(INDEX_PATH, rig.keys.signed(vec![entry]));
    rig.server.set(&archive_path, other.bytes);
    let document = document_of_upgrade(&rig).await;
    assert_failed(&document, "the index lists");
    assert_eq!(rig.listed().await, before);

    // The index is signed by a key the release does not endorse, with a
    // sequence above the good document's: the daemon must not record it.
    let entry = assistant_index::assistant_entry(&archive, VERSION, rig.server.url(&archive_path));
    let stranger = test_key();
    rig.server.set(
        INDEX_PATH,
        rig.keys.document(&stranger, now() + 1000, vec![entry]),
    );
    rig.server.set(&archive_path, archive.bytes.clone());
    let document = document_of_upgrade(&rig).await;
    assert_failed(&document, "package_untrusted");
    assert_eq!(rig.listed().await, before);
    let selected = rig.selected().await.expect("selected");
    assert_eq!(selected.digest, old_digest);

    // A good index installs afterwards.
    rig.publish(VERSION);
    let document = document_of_upgrade(&rig).await;
    assert_eq!(install_of(&document)["result"], "installed", "{document}");
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        archive.digest.as_str()
    );
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs()
}

/// A package store the daemon cannot write to fails the install without a
/// half-installed package and without a selection change.
#[tokio::test]
async fn a_store_that_cannot_be_written_leaves_the_selection_unchanged() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    if nix::unistd::Uid::effective().is_root() {
        // A directory mode does not stop root, so the row has nothing to prove.
        return;
    }
    let rig = Rig::start().await;
    rig.install_by_digest(OLDER_VERSION).await;
    let before = rig.listed().await;
    rig.publish(VERSION);
    let packages = rig
        .install
        .env
        .state_home()
        .join("pohunek")
        .join("plugins")
        .join("packages");
    fs::set_permissions(&packages, fs::Permissions::from_mode(0o500)).expect("lock the store");
    // The guard restores the store on every exit path, so a panic in the
    // exchange below cannot leave it read-only for the fixture.
    let packages_mode = pohunek_test_support::fs::ModeRestoreOnDrop::new(&packages);
    let document = document_of_upgrade(&rig).await;
    // The locked window ends here for the success path; on an earlier panic
    // the guard still restores the store while unwinding.
    drop(packages_mode);
    assert_failed(&document, "package_registry_failed");
    assert_eq!(rig.listed().await, before);
    let leftovers: Vec<_> = fs::read_dir(&packages)
        .expect("read the package store")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(leftovers.len(), before.len(), "{leftovers:?}");
}

/// An index the release does not endorse that names an installed version
/// changes no selection and reports no `installed`: the owner's older choice
/// stays.
#[tokio::test]
async fn an_unendorsed_index_naming_an_installed_version_changes_no_selection() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    let archive = rig.publish(VERSION);
    let first = document_of_upgrade(&rig).await;
    assert_eq!(install_of(&first)["result"], "installed", "{first}");
    let (code, selected) = rig
        .install
        .json(&[
            "plugin",
            "select",
            ASSISTANT_PACKAGE,
            "--digest",
            &old_digest,
        ])
        .await;
    assert_eq!(code, 0, "{selected}");

    let archive_path = assistant_index::archive_path(VERSION);
    let entry = assistant_index::assistant_entry(&archive, VERSION, rig.server.url(&archive_path));
    let stranger = test_key();
    rig.server.set(
        INDEX_PATH,
        rig.keys.document(&stranger, now() + 1000, vec![entry]),
    );
    let before = rig.listed().await;
    let document = document_of_upgrade(&rig).await;
    assert_ne!(install_of(&document)["result"], "installed", "{document}");
    assert_eq!(rig.listed().await, before);
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the selection did not change"
    );
}

/// The rollback flow: the listed version is installed and enabled, the owner
/// selected an older one, and a later upgrade holds: it changes no selection
/// and names `plugin select` (a daemon install of an installed digest keeps the
/// recorded state, as after `pohunek setup`). A disabled listed version is held
/// the same way.
#[tokio::test]
async fn an_installed_listed_version_is_held_after_a_rollback() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    let archive = rig.publish(VERSION);
    let first = document_of_upgrade(&rig).await;
    assert_eq!(install_of(&first)["result"], "installed", "{first}");

    let (code, selected) = rig
        .install
        .json(&[
            "plugin",
            "select",
            ASSISTANT_PACKAGE,
            "--digest",
            &old_digest,
        ])
        .await;
    assert_eq!(code, 0, "{selected}");
    assert_eq!(
        rig.selected().await.expect("selected").version,
        OLDER_VERSION
    );
    let before = rig.listed().await;

    let report = rig.upgrade().await;
    let document = as_json(&report);
    let install = install_of(&document);
    assert_eq!(install["result"], "held", "{document}");
    assert!(install["digest"].is_null(), "{document}");
    assert!(
        install["detail"]
            .as_str()
            .expect("detail")
            .contains("installed but not selected"),
        "{document}"
    );
    let command = install["command"].as_str().expect("command");
    assert_eq!(
        command,
        format!(
            "pohunek plugin select {ASSISTANT_PACKAGE} --digest {}",
            archive.digest.as_str()
        ),
        "{document}"
    );
    assert_eq!(document["assistant"]["status"], "outdated", "{document}");
    assert_eq!(rig.listed().await, before, "no selection changed");
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the owner's selection stays"
    );
    let text = upgrade_assistant::render_report(&report);
    assert!(text.contains("plugin select"), "{text}");

    let (code, disabled) = rig
        .install
        .json(&[
            "plugin",
            "disable",
            ASSISTANT_PACKAGE,
            "--digest",
            archive.digest.as_str(),
        ])
        .await;
    assert_eq!(code, 0, "{disabled}");
    let held = document_of_upgrade(&rig).await;
    assert_eq!(install_of(&held)["result"], "held", "{held}");
    assert!(
        install_of(&held)["detail"]
            .as_str()
            .expect("detail")
            .contains("installed but disabled"),
        "{held}"
    );
    assert_eq!(
        rig.selected().await.expect("selected").version,
        OLDER_VERSION,
        "a disabled listed version is not selected"
    );
}

/// A package the owner disabled stays as set: nothing is asked of the index
/// and nothing changes. The upgrade holds before the index is read, and the
/// plan `pohunek setup` makes takes the same hold once the index is read
/// (#2558), naming the runnable `plugin enable` command and no placeholder.
#[tokio::test]
async fn a_package_the_owner_disabled_is_left_as_set() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    rig.publish(VERSION);

    let (code, disabled) = rig
        .install
        .json(&[
            "plugin",
            "disable",
            ASSISTANT_PACKAGE,
            "--digest",
            &old_digest,
        ])
        .await;
    assert_eq!(code, 0, "{disabled}");
    let before = rig.listed().await;
    let requests = rig.server.requests().len();
    let report = rig.upgrade().await;
    let document = as_json(&report);
    let install = install_of(&document);
    assert_eq!(install["result"], "held", "{document}");
    assert!(
        install["command"]
            .as_str()
            .expect("command")
            .contains("plugin enable"),
        "{document}"
    );
    assert_eq!(rig.listed().await, before);
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "a held package asks no index"
    );
    let text = upgrade_assistant::render_report(&report);
    assert!(text.contains("plugin enable"), "{text}");

    // Setup takes the same hold: the plan the launch recovery makes (the one
    // `pohunek setup` runs) leaves the disabled selection as it is, names the
    // runnable `plugin enable` command and installs nothing (#2558). The
    // manual fallback is a runnable command without a placeholder (#2511).
    let before = rig.listed().await;
    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    assert_eq!(
        setup["err"]["code"], "assistant_package_missing",
        "{setup} / {stderr}"
    );
    let recover = setup["err"]["recover"]
        .as_str()
        .expect("the plan outcome is the recover text");
    assert!(recover.contains("leaves as it is"), "{recover}");
    assert!(recover.contains("pohunek plugin enable"), "{recover}");
    assert!(
        recover.contains(&format!("--digest {old_digest}")),
        "the command names the installed digest, not a placeholder: {recover}"
    );
    assert!(!recover.contains('<'), "no placeholder remains: {recover}");
    // A hold is no install obstruction: the sentence names the undo step and
    // never frames it as an install.
    assert!(recover.contains("to change it"), "{recover}");
    assert!(
        !recover.contains("install it by hand"),
        "the hold is not framed as an install: {recover}"
    );
    assert_eq!(rig.listed().await, before, "setup changes nothing");
}

/// With no explicit index URL the step asks the official index, which a test
/// build reads from `POHUNEK_TEST_OFFICIAL_INDEX_URL_V2`: the production
/// branch resolves the signed loopback index and installs through the daemon.
#[tokio::test]
async fn the_step_without_an_index_url_resolves_the_official_index() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    rig.install_by_digest(OLDER_VERSION).await;
    let archive = rig.publish(VERSION);
    let mut environment = ProcessEnv::lock();
    environment.set("POHUNEK_TEST_OFFICIAL_INDEX_URL_V2", rig.url());
    let options = Options {
        opt_out: false,
        repair: false,
        index_url: None,
    };

    let report = upgrade_assistant::reconcile(
        upgrade_report(OLDER_VERSION, VERSION),
        &rig.base(),
        &options,
    )
    .await;

    let document = as_json(&report);
    let install = install_of(&document);
    assert_eq!(install["result"], "installed", "{document}");
    assert_eq!(install["digest"], archive.digest.as_str(), "{document}");
    assert!(
        rig.server.requests().iter().any(|path| path == INDEX_PATH),
        "the official index was read: {:?}",
        rig.server.requests()
    );
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        archive.digest.as_str()
    );
}

/// An index that lists nothing for this core, a listed package that is not
/// installed and a listed package that is installed and selected end the same
/// way in the upgrade step and in the plan `pohunek assistant` makes: refused
/// as not published, installed through the daemon, and left alone.
#[tokio::test]
async fn the_upgrade_and_setup_agree_on_an_unlisted_a_missing_and_a_kept_package() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    // Nothing listed for the core.
    let rig = Rig::start().await;
    rig.publish_nothing();
    let document = document_of_upgrade(&rig).await;
    assert_eq!(
        install_of(&document)["result"],
        "not_published",
        "{document}"
    );
    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    assert_eq!(
        setup["err"]["code"], "assistant_package_missing",
        "{setup} / {stderr}"
    );
    assert!(rig.listed().await.is_empty(), "nothing installed");

    // Listed and not installed: the upgrade installs it.
    let upgraded = Rig::start().await;
    let archive = upgraded.publish(VERSION);
    let document = document_of_upgrade(&upgraded).await;
    let install = install_of(&document);
    assert_eq!(install["result"], "installed", "{document}");
    assert_eq!(install["digest"], archive.digest.as_str(), "{document}");

    // Listed and not installed: setup installs it.
    let set_up = Rig::start().await;
    let archive = set_up.publish(VERSION);
    let (code, setup, stderr) = set_up.setup();
    assert_eq!(code, 0, "{setup} / {stderr}");
    let selected = set_up.selected().await.expect("setup selects the package");
    assert_eq!(selected.digest, archive.digest.as_str());
    assert_eq!(selected.version, VERSION);
    assert_eq!(
        rig_selection(&upgraded).await,
        (selected.version, selected.digest),
        "both end with the listed version selected"
    );

    // Listed, installed and selected: both leave it alone. The upgrade
    // asks the listing once and keeps the selection (#2835).
    let before = set_up.listed().await;
    let requests = set_up.server.requests().len();
    let document = document_of_upgrade(&set_up).await;
    assert_eq!(document["assistant"]["status"], "current", "{document}");
    assert_eq!(install_of(&document)["result"], "current", "{document}");
    assert_eq!(
        set_up.server.requests().len(),
        requests + 1,
        "a serving selection asks the listing once"
    );
    let (code, setup, stderr) = set_up.setup();
    assert_eq!(code, 0, "{setup} / {stderr}");
    assert_eq!(set_up.listed().await, before, "setup changes nothing");
}

/// The selected version and digest of `rig`.
async fn rig_selection(rig: &Rig) -> (String, String) {
    let selected = rig.selected().await.expect("a version is selected");
    (selected.version, selected.digest)
}

/// A listed digest the daemon holds revoked is refused by the upgrade step
/// and by the plan `pohunek assistant` makes, with the same text, and nothing
/// is installed or selected.
#[tokio::test]
async fn a_revoked_listed_digest_is_refused_like_setup_refuses_it() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    let archive = rig.publish(VERSION);
    let first = document_of_upgrade(&rig).await;
    assert_eq!(install_of(&first)["result"], "installed", "{first}");
    let (code, selected) = rig
        .install
        .json(&[
            "plugin",
            "select",
            ASSISTANT_PACKAGE,
            "--digest",
            &old_digest,
        ])
        .await;
    assert_eq!(code, 0, "{selected}");
    rig.revoke(&archive.digest).await;
    let before = rig.listed().await;

    let document = document_of_upgrade(&rig).await;
    let install = install_of(&document);
    assert_eq!(install["result"], "failed", "{document}");
    let detail = install["detail"]
        .as_str()
        .expect("the refusal has a detail");
    assert!(
        detail.contains(&format!(
            "version {VERSION} is revoked; wait for a release whose index lists a newer version"
        )),
        "{detail}"
    );
    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    let recover = setup["err"]["recover"].as_str().unwrap_or_default();
    assert!(
        recover.contains(detail),
        "setup words the refusal as the upgrade does: {recover} / {detail}"
    );
    assert_eq!(rig.listed().await, before, "nothing changed");
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the owner's selection stays"
    );
}

/// A selected package whose root is damaged is not kept even when it is not
/// older than the listing: the step installs the listed digest again, which
/// restores the root, instead of reporting `not_published`.
#[tokio::test]
async fn a_selected_package_with_a_damaged_root_is_installed_again() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let archive = rig.publish(OLDER_VERSION);
    let first = document_of_upgrade(&rig).await;
    assert_eq!(install_of(&first)["result"], "installed", "{first}");
    rig.damage_root(&archive.digest);

    let document = document_of_upgrade(&rig).await;
    let install = install_of(&document);
    assert_eq!(install["result"], "installed", "{document}");
    assert_eq!(install["version"], OLDER_VERSION, "{document}");
    let selected = rig.selected().await.expect("selected");
    assert_eq!(selected.digest, archive.digest.as_str());
}

/// A listed digest that is installed with a damaged root is installed again
/// by the upgrade step and by the plan `pohunek assistant` makes, which ends
/// the same way: the daemon restores the root and the owner's selection
/// stays.
#[tokio::test]
async fn a_faulted_listed_digest_is_installed_again_like_setup_installs_it() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    let archive = rig.publish(VERSION);
    let first = document_of_upgrade(&rig).await;
    assert_eq!(install_of(&first)["result"], "installed", "{first}");
    let (code, selected) = rig
        .install
        .json(&[
            "plugin",
            "select",
            ASSISTANT_PACKAGE,
            "--digest",
            &old_digest,
        ])
        .await;
    assert_eq!(code, 0, "{selected}");
    rig.damage_root(&archive.digest);
    let faulted = rig
        .install
        .packages()
        .await
        .into_iter()
        .any(|info| info["digest"] == archive.digest.as_str() && !info["fault"].is_null());
    assert!(faulted, "the daemon lists the damaged digest faulted");

    let document = document_of_upgrade(&rig).await;
    let install = install_of(&document);
    assert_eq!(install["result"], "held", "{document}");
    let command = install["command"]
        .as_str()
        .expect("the hold names a command");
    assert!(
        command.contains("plugin select") && command.contains(archive.digest.as_str()),
        "the repair is reported as the hold naming the select of the repaired digest: {document}"
    );
    let faulted = rig
        .install
        .packages()
        .await
        .into_iter()
        .any(|info| info["digest"] == archive.digest.as_str() && !info["fault"].is_null());
    assert!(!faulted, "the upgrade restored the root");
    // Damage it again so the plan of `pohunek assistant` reads the same
    // state. Setup repairs the root too and then reports the hold the
    // repaired state reads as, not a gap that calls the installed, repaired
    // package missing.
    rig.damage_root(&archive.digest);
    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    let combined = format!("{setup}{stderr}");
    assert!(
        combined.contains("leaves as it is"),
        "setup reports the hold after repairing the root: {combined}"
    );
    assert!(combined.contains("pohunek plugin select"), "{combined}");
    assert!(
        !combined.contains("is not installed"),
        "a repaired, installed package is not called missing: {combined}"
    );
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the owner's selection stays"
    );
}

/// Case-table rows of the shared decision under an owner hold (#2558): the
/// hold stands only for a healthy listed digest. A revoked listed digest is
/// refused and a faulted one installed again even when the owner disabled the
/// selection, because a revoked digest is never something to enable and a
/// faulted install is repaired, not held. Each row drives the upgrade step
/// and the plan `pohunek assistant` makes, and fails if the hold were read
/// before the revoked and faulted gates.
///
/// The state every row judges: the listed digest is installed, and the owner
/// selected the older version back and disabled it, which is the hold.
async fn a_rig_with_a_hold_over_an_installed_listed_digest() -> (Rig, String, Archive) {
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    let archive = rig.publish(VERSION);
    // The first upgrade installs the listed digest through the index, which
    // is what makes it an official package a recorded catalog can revoke.
    let first = document_of_upgrade(&rig).await;
    assert_eq!(install_of(&first)["result"], "installed", "{first}");
    let (code, selected) = rig
        .install
        .json(&[
            "plugin",
            "select",
            ASSISTANT_PACKAGE,
            "--digest",
            &old_digest,
        ])
        .await;
    assert_eq!(code, 0, "{selected}");
    let (code, disabled) = rig
        .install
        .json(&[
            "plugin",
            "disable",
            ASSISTANT_PACKAGE,
            "--digest",
            &old_digest,
        ])
        .await;
    assert_eq!(code, 0, "{disabled}");
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the disabled older version is selected"
    );
    (rig, old_digest, archive)
}

#[tokio::test]
async fn a_revoked_listed_digest_is_refused_even_when_the_owner_holds_it() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let (rig, old_digest, archive) = a_rig_with_a_hold_over_an_installed_listed_digest().await;
    rig.revoke(&archive.digest).await;
    let before = rig.listed().await;

    let report = rig.upgrade().await;
    let document = as_json(&report);
    let install = install_of(&document);
    assert_eq!(install["result"], "failed", "{document}");
    let detail = install["detail"]
        .as_str()
        .expect("the refusal has a detail");
    assert!(
        detail.contains(&format!(
            "version {VERSION} is revoked; wait for a release whose index lists a newer version"
        )),
        "{detail}"
    );
    assert_eq!(rig.listed().await, before, "nothing changed");
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the disabled selection stays"
    );

    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    let recover = setup["err"]["recover"].as_str().unwrap_or_default();
    assert!(
        recover.contains(detail),
        "setup words the refusal as the upgrade does, not as a hold: {recover} / {detail}"
    );
    assert!(!recover.contains("plugin enable"), "{recover}");
    assert_eq!(rig.listed().await, before, "setup changes nothing");
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the disabled selection stays"
    );
}

#[tokio::test]
async fn a_faulted_listed_digest_is_installed_again_even_when_the_owner_holds_it() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let (rig, old_digest, archive) = a_rig_with_a_hold_over_an_installed_listed_digest().await;
    rig.damage_root(&archive.digest);

    let report = rig.upgrade().await;
    let document = as_json(&report);
    let install = install_of(&document);
    assert_eq!(install["result"], "held", "{document}");
    let detail = install["detail"]
        .as_str()
        .expect("the outcome has a detail");
    assert!(
        detail.contains("selected but disabled") && detail.contains("leaves as it is"),
        "the repair is reported as the hold: {detail}"
    );
    let command = install["command"]
        .as_str()
        .expect("the hold names a command");
    assert!(
        command.contains("plugin enable") && command.contains(&format!("--digest {old_digest}")),
        "the hold names the disabled selection's digest: {document}"
    );
    let faulted = rig
        .install
        .packages()
        .await
        .into_iter()
        .any(|info| info["digest"] == archive.digest.as_str() && !info["fault"].is_null());
    assert!(!faulted, "the upgrade restored the root");
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the disabled selection stays"
    );

    // The upgrade restored the root; damage it again so the plan of
    // `pohunek assistant` reads the same state. Setup repairs the root too
    // and then reports the hold — naming `plugin enable` of the disabled
    // selection — instead of a gap that calls the installed, repaired
    // package missing.
    rig.damage_root(&archive.digest);
    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    let combined = format!("{setup}{stderr}");
    assert!(
        combined.contains("leaves as it is"),
        "setup repairs the fault and then reports the hold: {combined}"
    );
    assert!(combined.contains("pohunek plugin enable"), "{combined}");
    assert!(
        combined.contains(&format!("--digest {old_digest}")),
        "the hold names the disabled selection's digest: {combined}"
    );
    assert!(
        !combined.contains("is not installed"),
        "a repaired, installed package is not called missing: {combined}"
    );
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the disabled selection stays"
    );
}

#[tokio::test]
async fn a_listed_digest_under_a_hold_is_held_while_it_is_healthy() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let (rig, old_digest, _archive) = a_rig_with_a_hold_over_an_installed_listed_digest().await;
    let before = rig.listed().await;
    let requests = rig.server.requests().len();

    let report = rig.upgrade().await;
    let document = as_json(&report);
    let install = install_of(&document);
    assert_eq!(install["result"], "held", "{document}");
    assert!(
        install["detail"]
            .as_str()
            .expect("detail")
            .contains("selected but disabled"),
        "{document}"
    );
    let command = install["command"].as_str().expect("command");
    assert!(
        command.contains("plugin enable") && command.contains(&old_digest),
        "{document}"
    );
    assert_eq!(rig.listed().await, before, "nothing changed");
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "a held package asks no index"
    );

    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    assert_eq!(
        setup["err"]["code"], "assistant_package_missing",
        "{setup} / {stderr}"
    );
    let recover = setup["err"]["recover"]
        .as_str()
        .expect("the plan outcome is the recover text");
    assert!(recover.contains("leaves as it is"), "{recover}");
    assert!(recover.contains("plugin enable"), "{recover}");
    assert!(
        recover.contains(&format!("--digest {old_digest}")),
        "the command names the installed digest, not a placeholder: {recover}"
    );
    assert_eq!(rig.listed().await, before, "setup changes nothing");
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_digest,
        "the disabled selection stays"
    );
}

/// An installed package with no selection at all is the hold's no-selection
/// branch, reached through `plugin install --no-enable` of one version while
/// another is selected, then uninstalling the selected one: the upgrade
/// reports `held` naming the `plugin enable` and `plugin select` of the
/// newest installed digest — which need not be the listed one — without
/// asking the index, and the plan `pohunek assistant` makes takes the same
/// hold, so nothing changes. On main the same state installs the listed
/// version instead (`Install { replaces: None }`).
#[tokio::test]
async fn an_installed_package_with_no_selection_is_held() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    rig.publish(VERSION);
    // `plugin install --no-enable` of another version installs it disabled
    // and unselected; uninstalling the selected version clears the
    // selection, which leaves the package installed with none.
    let mid = assistant_index::assistant_archive("0.41.0", "mid");
    rig.install_archive_disabled(&mid).await;
    rig.uninstall(&old_digest).await;
    assert!(rig.selected().await.is_none(), "no version is selected");
    let before = rig.listed().await;
    let requests = rig.server.requests().len();

    let report = rig.upgrade().await;
    let document = as_json(&report);
    let install = install_of(&document);
    assert_eq!(install["result"], "held", "{document}");
    assert!(
        install["detail"]
            .as_str()
            .expect("detail")
            .contains("a version is installed and none is selected"),
        "{document}"
    );
    let command = install["command"].as_str().expect("command");
    assert_eq!(
        command,
        &format!(
            "pohunek plugin enable {ASSISTANT_PACKAGE} --digest {digest} \
             && pohunek plugin select {ASSISTANT_PACKAGE} --digest {digest}",
            digest = mid.digest.as_str()
        ),
        "the hold names the newest installed digest, not the listed one: {document}"
    );
    assert_eq!(rig.listed().await, before, "nothing changed");
    assert_eq!(
        rig.server.requests().len(),
        requests,
        "a held package asks no index"
    );

    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    assert_eq!(
        setup["err"]["code"], "assistant_package_missing",
        "{setup} / {stderr}"
    );
    let recover = setup["err"]["recover"]
        .as_str()
        .expect("the plan outcome is the recover text");
    assert!(
        recover.contains("a version is installed and none is selected"),
        "{recover}"
    );
    assert!(recover.contains("leaves as it is"), "{recover}");
    assert!(recover.contains("pohunek plugin enable"), "{recover}");
    assert!(recover.contains("pohunek plugin select"), "{recover}");
    assert!(
        recover.contains(&format!("--digest {}", mid.digest.as_str())),
        "the command names the installed digest: {recover}"
    );
    assert!(!recover.contains("install it by hand"), "{recover}");
    assert_eq!(rig.listed().await, before, "setup changes nothing");
}

/// A selected version the owner disabled and that the daemon then holds
/// revoked is still held: the owner's disable always wins, so the upgrade
/// and the plan `pohunek assistant` makes report `held` and never install
/// enabled and selected over the disable. The hold names an undo command
/// that works in that state — an install and select of the healthy listed
/// digest, never `plugin enable` of the revoked one, which the daemon
/// refuses — and running that named command succeeds.
#[tokio::test]
async fn a_revoked_disabled_selection_is_held_with_a_working_command() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    // Install the older version through the index, so it is an official
    // package a recorded catalog can revoke.
    let old_archive = rig.publish(OLDER_VERSION);
    let first = document_of_upgrade(&rig).await;
    assert_eq!(install_of(&first)["result"], "installed", "{first}");
    assert_eq!(install_of(&first)["version"], OLDER_VERSION, "{first}");
    rig.disable(old_archive.digest.as_str()).await;
    assert_eq!(
        rig.selected().await.expect("selected").digest,
        old_archive.digest.as_str(),
        "the disabled older version is selected"
    );
    // The index now lists a newer version that is not installed, and the
    // daemon revokes the selected older digest.
    let archive = rig.publish(VERSION);
    rig.revoke(&old_archive.digest).await;
    let before = rig.listed().await;

    let report = rig.upgrade().await;
    let document = as_json(&report);
    let install = install_of(&document);
    assert_eq!(install["result"], "held", "{document}");
    assert!(
        install["detail"]
            .as_str()
            .expect("detail")
            .contains("selected but disabled"),
        "{document}"
    );
    let command = install["command"].as_str().expect("command");
    assert_eq!(
        command,
        &format!(
            "pohunek plugin install {ASSISTANT_PACKAGE}@{VERSION} --yes \
             && pohunek plugin select {ASSISTANT_PACKAGE} --digest {}",
            archive.digest.as_str()
        ),
        "the hold names an install and select of the healthy listed digest: {document}"
    );
    assert!(
        !command.contains("plugin enable"),
        "never an enable of the revoked digest: {command}"
    );
    assert_eq!(rig.listed().await, before, "nothing changed");
    assert!(
        rig.listed().await.iter().all(|entry| !entry.enabled),
        "nothing is enabled: {:?}",
        rig.listed().await
    );

    // The plan `pohunek assistant` makes takes the same hold and names the
    // same working command.
    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    assert_eq!(
        setup["err"]["code"], "assistant_package_missing",
        "{setup} / {stderr}"
    );
    let recover = setup["err"]["recover"]
        .as_str()
        .expect("the plan outcome is the recover text");
    assert!(recover.contains("leaves as it is"), "{recover}");
    assert!(
        recover.contains(command),
        "setup names the same working command: {recover} / {command}"
    );
    assert_eq!(rig.listed().await, before, "setup changes nothing");

    // The named command actually works in this state: run it as the owner
    // would and the healthy listed digest ends up enabled and selected.
    rig.run_command(command).await;
    let selected = rig.selected().await.expect("selected after the undo");
    assert_eq!(selected.digest, archive.digest.as_str(), "{selected:?}");
    assert!(
        selected.enabled,
        "the listed digest is enabled: {selected:?}"
    );
}

/// The faulted twin of the revoked case: a selected version the owner
/// disabled whose root is then damaged is still held — the disable wins
/// over the fault — with the same working install-and-select command, and
/// nothing is enabled.
#[tokio::test]
async fn a_faulted_disabled_selection_is_held_with_a_working_command() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    let old_digest = rig.install_by_digest(OLDER_VERSION).await;
    rig.disable(&old_digest).await;
    let archive = rig.publish(VERSION);
    rig.damage_root(&package::PackageDigest::parse(&old_digest).expect("digest"));
    let before = rig.listed().await;

    let report = rig.upgrade().await;
    let document = as_json(&report);
    let install = install_of(&document);
    assert_eq!(install["result"], "held", "{document}");
    let command = install["command"].as_str().expect("command");
    assert_eq!(
        command,
        &format!(
            "pohunek plugin install {ASSISTANT_PACKAGE}@{VERSION} --yes \
             && pohunek plugin select {ASSISTANT_PACKAGE} --digest {}",
            archive.digest.as_str()
        ),
        "{document}"
    );
    assert!(
        !command.contains("plugin enable"),
        "never an enable of the faulted digest: {command}"
    );
    assert_eq!(rig.listed().await, before, "nothing changed");
    assert!(
        rig.listed().await.iter().all(|entry| !entry.enabled),
        "nothing is enabled: {:?}",
        rig.listed().await
    );

    let (code, setup, stderr) = rig.setup();
    assert_ne!(code, 0, "{setup} / {stderr}");
    let recover = setup["err"]["recover"]
        .as_str()
        .expect("the plan outcome is the recover text");
    assert!(recover.contains("leaves as it is"), "{recover}");
    assert!(recover.contains(command), "{recover} / {command}");
    assert_eq!(rig.listed().await, before, "setup changes nothing");

    // The named command works here too.
    rig.run_command(command).await;
    let selected = rig.selected().await.expect("selected after the undo");
    assert_eq!(selected.digest, archive.digest.as_str(), "{selected:?}");
    assert!(selected.enabled, "{selected:?}");
}

/// `--no-assistant-package` asks no index and installs nothing; with no
/// listing read, the state cannot be outdated against it (#2835) and
/// reads `current` for the serving selection.
#[tokio::test]
async fn the_opt_out_asks_no_index_and_installs_nothing() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    rig.install_by_digest(OLDER_VERSION).await;
    rig.publish(VERSION);
    let before = rig.listed().await;

    let report = rig.reconcile(OLDER_VERSION, VERSION, true, false).await;
    let document = as_json(&report);
    assert_eq!(document["assistant"]["status"], "current", "{document}");
    assert_eq!(install_of(&document)["result"], "skipped", "{document}");
    assert!(
        rig.server.requests().is_empty(),
        "{:?}",
        rig.server.requests()
    );
    assert_eq!(rig.listed().await, before);
    let text = upgrade_assistant::render_report(&report);
    // The opt-out prints no assistant line (the `current` state is silent
    // in text); the report object above carries the state.
    assert!(!text.contains("assistant"), "{text}");
}

/// A run that is not a forward move to this build installs nothing: a
/// rollback or downgrade, an unchanged version, a repair and a core that is
/// not this build's keep the selected package and ask no index.
#[tokio::test]
async fn a_run_that_does_not_move_the_core_forward_installs_nothing() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    rig.install_by_digest(OLDER_VERSION).await;
    rig.publish(VERSION);
    let before = rig.listed().await;

    let mut unchanged = upgrade_report(VERSION, VERSION);
    unchanged.unchanged = true;
    let url = rig.url();
    let options = Options {
        opt_out: false,
        repair: false,
        index_url: Some(&url),
    };
    let runs = [
        // A rollback to the previous release: the target is older.
        upgrade_assistant::reconcile(
            upgrade_report(FUTURE_VERSION, VERSION),
            &rig.base(),
            &options,
        )
        .await,
        // The same version again.
        upgrade_assistant::reconcile(unchanged, &rig.base(), &options).await,
        // `--repair` of the same version.
        rig.reconcile(VERSION, VERSION, false, true).await,
        // A forward move to a core that is not this build's.
        rig.reconcile(OLDER_VERSION, "0.0.2", false, false).await,
    ];
    for report in &runs {
        let document = as_json(report);
        // A run that does not move the core forward asks no index, so the
        // state cannot be outdated against a listing it never read
        // (#2835): the serving selection reads `current`.
        assert_eq!(document["assistant"]["status"], "current", "{document}");
        assert!(document["assistant"].get("install").is_none(), "{document}");
    }
    assert!(
        rig.server.requests().is_empty(),
        "no index asked: {:?}",
        rig.server.requests()
    );
    assert_eq!(rig.listed().await, before);
}

/// A daemon that does not answer after the commit leaves the package
/// unchecked, and nothing is installed.
#[tokio::test]
async fn an_unanswered_daemon_leaves_the_package_unchecked() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let env = TestEnv::new().expect("create the hermetic environment");
    let server = Server::start();
    let url = server.url(INDEX_PATH);
    let options = Options {
        opt_out: false,
        repair: false,
        index_url: Some(&url),
    };
    let report = upgrade_assistant::reconcile(
        upgrade_report(OLDER_VERSION, VERSION),
        &base_paths(&env),
        &options,
    )
    .await;
    let document = as_json(&report);
    assert_eq!(document["assistant"]["status"], "unchecked", "{document}");
    assert!(document["assistant"].get("install").is_none(), "{document}");
    assert!(server.requests().is_empty());
    let text = upgrade_assistant::render_report(&report);
    assert!(text.contains("was not checked"), "{text}");
    assert_eq!(
        report.assistant.expect("the state").status,
        AssistantPackageStatus::Unchecked
    );
}

/// An upgrade that fails before it commits never reaches the step: the exit
/// is non-zero, the report has no assistant object and the index is not
/// asked.
#[tokio::test]
async fn a_failed_upgrade_never_reaches_the_assistant_step() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let rig = Rig::start().await;
    rig.install_by_digest(OLDER_VERSION).await;
    rig.publish(VERSION);
    let missing = rig.install.env.root().join("no-such-release");
    let output = rig
        .install
        .run_with_env(
            &[
                "service",
                "upgrade",
                "--from",
                missing.to_str().expect("UTF-8 path"),
                "--json",
            ],
            &[("POHUNEK_TEST_OFFICIAL_INDEX_URL_V2", &rig.url())],
        )
        .await;
    assert!(!output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("\"assistant\""), "{stdout}");
    assert!(
        rig.server.requests().is_empty(),
        "{:?}",
        rig.server.requests()
    );
    assert!(only_selected(&rig.listed().await, OLDER_VERSION));
}

/// Health of the selected entry in a case-table combination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Health {
    Healthy,
    Revoked,
    Faulted,
}

/// The selection in a case-table combination: none, or an enabled or
/// disabled selected entry with its health.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sel {
    None,
    Enabled(Health),
    Disabled(Health),
}

/// The version order of the fixtures relative to the listed digest: the
/// selection (and the other installed versions) older than the listed
/// digest, or newer than it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    Older,
    Newer,
}

/// The other installed versions besides the selected entry and the listed
/// digest: none, some healthy, or only unhealthy (faulted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Others {
    None,
    SomeHealthy,
    OnlyUnhealthy,
}

/// The state of the listed digest in a case-table combination; `Same` means
/// the listed digest is the selected digest itself, and `Unknown` means the
/// index lists nothing for this core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListState {
    Unknown,
    Absent,
    InstDisabled,
    InstEnabled,
    InstFaultedEnabled,
    InstFaultedDisabled,
    InstRevoked,
    Same,
}

/// One mechanically enumerated combination of the state space.
#[derive(Clone, Copy, Debug)]
struct Combo {
    sel: Sel,
    order: Order,
    others: Others,
    listed: ListState,
}

/// What the setup leg does in a case-table row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SetupAction {
    /// Plan `install`, the apply installs, the run exits 0.
    Install,
    /// Plan `present`, the run exits 0.
    Present,
    /// Plan `hold`, the run exits non-zero with the hold sentence.
    Hold,
    /// Plan `install`, the apply repairs a faulted root and then reports
    /// the hold the repaired state reads as.
    HoldAfterRepair,
    /// Plan `gap` with the revoked refusal.
    GapRevoked,
    /// Plan `gap` because the index lists nothing for this core.
    GapNotListed,
}

/// What the upgrade leg reports in a case-table row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UpgradeAction {
    Installed,
    Held,
    Failed,
    Current,
    NotPublished,
}

/// The undo command a hold names in a case-table row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Undo {
    None,
    EnableSelected,
    EnableSelectListed,
    SelectListed,
    InstallSelectListed,
    /// Enable and select the newest healthy installed version, which is
    /// neither the selected nor the listed digest.
    EnableSelectNewest,
}

/// One decided row of the case table posted on #2558.
#[derive(Clone)]
struct CaseRow {
    name: String,
    combo: Combo,
    setup: SetupAction,
    upgrade: UpgradeAction,
    undo: Undo,
}

/// The decided row of a combination, from the recorded #2558 decisions: the
/// owner's disable always wins, an installed package with no selection is
/// held, a revoked or faulted listed digest is judged ahead of the hold, a
/// serving selection that is not older than the listing is kept, and a hold
/// names a command that works in that state. `None` for a combination with
/// no decided row, which the test fails on.
#[allow(
    clippy::too_many_lines,
    reason = "the decision rules are the contract: one arm per recorded decision"
)]
fn decide_combo(c: Combo) -> Option<CaseRow> {
    use Health::*;
    use ListState::*;
    use Sel::{Disabled, Enabled};
    let name = format!(
        "{:?} / {:?} / {:?} / {:?}",
        c.sel, c.order, c.others, c.listed
    );
    // Whether the listed digest's record is installed healthy.
    let listed_healthy_installed = matches!(c.listed, InstDisabled | InstEnabled);
    // Whether the listed digest's record is healthy once a fault is repaired.
    let listed_healthy_after_repair =
        listed_healthy_installed || matches!(c.listed, InstFaultedEnabled | InstFaultedDisabled);
    // The undo a no-selection hold names: the newest healthy installed
    // version — the listed digest when it is healthy and no other version is
    // newer, else the other version; with no healthy installed version, the
    // listed record's undo.
    let no_selection_undo =
        if c.others == Others::None && matches!(c.listed, Absent | Unknown | InstRevoked) {
            Undo::None
        } else if listed_healthy_after_repair
            && !(c.others == Others::SomeHealthy && c.order == Order::Newer)
        {
            Undo::EnableSelectListed
        } else if c.others == Others::SomeHealthy || listed_healthy_after_repair {
            Undo::EnableSelectNewest
        } else {
            Undo::InstallSelectListed
        };
    // Whether the selected entry serves and is not older than the listing:
    // the `Keep` of `decide`. `Same` selections are never older, and a
    // `Newer` selection sits between the listing and the core, so both keep.
    let keeps = matches!(c.sel, Enabled(Healthy)) && (c.listed == Same || c.order == Order::Newer);
    // A serving selection that is not older than the listing is kept — the
    // `Keep` of `decide`, which is judged ahead of everything. The setup leg
    // plans `present` when the listing is known and gaps when it is not (the
    // plan resolves the index before it decides); the upgrade leg reports
    // it current — a `Same` selection is the listed one, and a `Newer`
    // selection is newer than the listing (#2835: the core version never
    // ages a package) — unless the listing is unknown, where the core
    // comparison decides the ahead-of-index arm.
    if keeps {
        return Some(CaseRow {
            name,
            combo: c,
            setup: if c.listed == Unknown {
                SetupAction::GapNotListed
            } else {
                SetupAction::Present
            },
            upgrade: if c.listed == Same || (c.order == Order::Newer && c.listed != Unknown) {
                UpgradeAction::Current
            } else {
                UpgradeAction::NotPublished
            },
            undo: Undo::None,
        });
    }
    // Whether any installed version is healthy (the no-selection hold's
    // newest-healthy source).
    let any_healthy = c.others == Others::SomeHealthy || listed_healthy_installed;
    // The undo built from the listed digest's installed record, for a
    // revoked or faulted selection or an all-unhealthy no-selection state.
    let listed_record_undo = match c.listed {
        Absent | Unknown => Undo::InstallSelectListed,
        InstDisabled | InstFaultedDisabled => Undo::EnableSelectListed,
        InstEnabled | InstFaultedEnabled => Undo::SelectListed,
        InstRevoked => Undo::None,
        Same => Undo::EnableSelected,
    };
    // The faulted-listed repair outcome: the record keeps its enabled flag,
    // so the re-decided hold undo follows it.
    let faulted_undo = match c.listed {
        InstFaultedDisabled => Undo::EnableSelectListed,
        _ => Undo::SelectListed,
    };
    // The setup leg: the plan resolves the index first, so an unknown listing
    // is a gap whatever the hold; with a listing, `decide` runs.
    let (setup, undo): (SetupAction, Undo) = match c.listed {
        Unknown => (SetupAction::GapNotListed, Undo::None),
        Same => match c.sel {
            Sel::None => return None,
            Enabled(Healthy) => (SetupAction::Present, Undo::None),
            Enabled(Revoked) | Disabled(Revoked) => (SetupAction::GapRevoked, Undo::None),
            Enabled(Faulted) => (SetupAction::Install, Undo::None),
            Disabled(Faulted) => (SetupAction::HoldAfterRepair, Undo::EnableSelected),
            Disabled(Healthy) => (SetupAction::Hold, Undo::EnableSelected),
        },
        // A revoked listed digest is refused ahead of any hold (a kept
        // selection returned above).
        InstRevoked => (SetupAction::GapRevoked, Undo::None),
        InstFaultedEnabled | InstFaultedDisabled => (
            SetupAction::HoldAfterRepair,
            match c.sel {
                Sel::None => no_selection_undo,
                Enabled(_) | Disabled(Revoked | Faulted) => faulted_undo,
                Disabled(Healthy) => Undo::EnableSelected,
            },
        ),
        Absent | InstDisabled | InstEnabled => match c.sel {
            Disabled(Healthy) => (SetupAction::Hold, Undo::EnableSelected),
            Disabled(Revoked | Faulted) => (SetupAction::Hold, listed_record_undo),
            Enabled(_) => match c.listed {
                Absent => (SetupAction::Install, Undo::None),
                InstDisabled => (SetupAction::Hold, Undo::EnableSelectListed),
                InstEnabled => (SetupAction::Hold, Undo::SelectListed),
                _ => return None,
            },
            Sel::None => {
                if c.others == Others::None && c.listed == Absent {
                    // Nothing installed at all: no hold, the listing installs.
                    (SetupAction::Install, Undo::None)
                } else if any_healthy {
                    // A healthy installed version exists: the hold names the
                    // newest one, as `no_selection_undo` decides.
                    (SetupAction::Hold, no_selection_undo)
                } else {
                    // Only unhealthy versions are installed: the hold stands
                    // with the listing known and names the listed record's
                    // undo (absent here means install and select).
                    (SetupAction::Hold, Undo::InstallSelectListed)
                }
            }
        },
    };
    // The upgrade leg: a serving current selection asks nothing; a held state
    // reports the hold, pre-index when nothing installed is revoked or
    // faulted, otherwise after the index; a revoked listing fails; the rest
    // installs or reports not_published.
    let upgrade = match c.listed {
        Unknown => match c.sel {
            Disabled(Healthy) => UpgradeAction::Held,
            Sel::None if c.others == Others::SomeHealthy => UpgradeAction::Held,
            _ => UpgradeAction::NotPublished,
        },
        Same => match c.sel {
            Sel::None => return None,
            Enabled(Healthy) => UpgradeAction::Current,
            Enabled(Revoked) | Disabled(Revoked) => UpgradeAction::Failed,
            Enabled(Faulted) => UpgradeAction::Installed,
            Disabled(Faulted | Healthy) => UpgradeAction::Held,
        },
        InstRevoked => UpgradeAction::Failed,
        InstFaultedEnabled | InstFaultedDisabled => UpgradeAction::Held,
        Absent | InstDisabled | InstEnabled => match c.sel {
            Disabled(_) => UpgradeAction::Held,
            Enabled(_) => match c.listed {
                Absent => UpgradeAction::Installed,
                InstDisabled | InstEnabled => UpgradeAction::Held,
                _ => return None,
            },
            Sel::None => {
                if c.others == Others::None && c.listed == Absent {
                    UpgradeAction::Installed
                } else {
                    UpgradeAction::Held
                }
            }
        },
    };
    // The command a hold names; for an unknown listing only the upgrade
    // holds, with the pre-index command.
    let undo = match c.listed {
        Unknown => match c.sel {
            Disabled(Healthy) => Undo::EnableSelected,
            Sel::None if c.others == Others::SomeHealthy => Undo::EnableSelectNewest,
            _ => Undo::None,
        },
        _ => undo,
    };
    Some(CaseRow {
        name,
        combo: c,
        setup,
        upgrade,
        undo,
    })
}

// The case table of the shared assistant decision, posted as a comment on
// #2558: the state space is enumerated mechanically — the selection (none,
// or enabled/disabled with healthy/revoked/faulted), the version order of
// the fixtures against the listed digest (older / newer), the other
// installed versions (none / some healthy / only unhealthy) and the listed
// digest (unknown / absent / installed disabled / installed enabled /
// installed faulted enabled / installed faulted disabled / installed
// revoked / same as selected) — and the test fails on any combination
// without a decided row. Every row drives the upgrade step and the setup plan
// (`host_setup::assistant_plan`, the plan `pohunek setup` makes) and asserts
// both actions; rows that are not a kept selection also run the full
// `pohunek assistant` launch and assert its exit code, and where a hold names
// a command, the command runs and the assistant must end enabled and
// selected on a healthy digest. With `CASE_TABLE_MD` set, the table is also
// written as Markdown for the #2558 comment.
macro_rules! case_table_shard {
    ($name:ident, $state:expr) => {
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            if !pohunek_test_support::process_env::in_own_process() {
                return;
            }
            let rows = all_case_rows();
            if let Ok(path) = std::env::var("CASE_TABLE_MD") {
                std::fs::write(&path, case_table_markdown(&rows)).expect("write the table");
            }
            let shard: Vec<CaseRow> = rows
                .into_iter()
                .filter(|row| row.combo.listed == $state)
                .collect();
            drive_case_rows(shard).await;
        }
    };
}

// The case table of the shared assistant decision, one test per listed-digest
// state so the per-test slow timeout is never hit by the whole table at once.
case_table_shard!(case_table_unknown, ListState::Unknown);
case_table_shard!(case_table_absent, ListState::Absent);
case_table_shard!(case_table_inst_disabled, ListState::InstDisabled);
case_table_shard!(case_table_inst_enabled, ListState::InstEnabled);
case_table_shard!(
    case_table_inst_faulted_enabled,
    ListState::InstFaultedEnabled
);
case_table_shard!(
    case_table_inst_faulted_disabled,
    ListState::InstFaultedDisabled
);
case_table_shard!(case_table_inst_revoked, ListState::InstRevoked);
case_table_shard!(case_table_same, ListState::Same);

/// Every decided row of the enumerated state space, with the count
/// assertion that fails the test on any combination without a decided row.
fn all_case_rows() -> Vec<CaseRow> {
    let sels = [
        Sel::None,
        Sel::Enabled(Health::Healthy),
        Sel::Enabled(Health::Revoked),
        Sel::Enabled(Health::Faulted),
        Sel::Disabled(Health::Healthy),
        Sel::Disabled(Health::Revoked),
        Sel::Disabled(Health::Faulted),
    ];
    let orders = [Order::Older, Order::Newer];
    let others = [Others::None, Others::SomeHealthy, Others::OnlyUnhealthy];
    let listed = [
        ListState::Unknown,
        ListState::Absent,
        ListState::InstDisabled,
        ListState::InstEnabled,
        ListState::InstFaultedEnabled,
        ListState::InstFaultedDisabled,
        ListState::InstRevoked,
        ListState::Same,
    ];
    let mut rows: Vec<CaseRow> = Vec::new();
    for sel in sels {
        for order in orders {
            for other in others {
                for state in listed {
                    // The listed digest cannot be the selected one without a
                    // selection, and the version order is fixed when it is.
                    if state == ListState::Same && (sel == Sel::None || order == Order::Newer) {
                        continue;
                    }
                    let combo = Combo {
                        sel,
                        order,
                        others: other,
                        listed: state,
                    };
                    let Some(row) = decide_combo(combo) else {
                        panic!("no decided row for {combo:?}");
                    };
                    rows.push(row);
                }
            }
        }
    }
    assert_eq!(
        rows.len(),
        312,
        "every enumerated combination has a decided row"
    );
    rows
}

/// Whole-shard wall budget before a leg must name itself (#2833).
///
/// nextest terminates a test after 180 s (`slow-timeout`, `.config/nextest.toml`:
/// 3 periods of 60 s for `ci` and the inheriting `macos` profile). Measured
/// healthy shards under the `assistant-case-table` group (macOS `tier=main`,
/// job 150310417586 at head `6f600e2b9`): the faulted shards took 104 s and
/// 113 s, the other shards 24-59 s; locally the same shards take 21-76 s.
/// So 170 s is at or above the measured healthy maximum (113 s) with 57 s
/// of headroom, and 10 s below the 180 s termination: a leg that starts at
/// most 170 s into the shard is bounded by the time left of this budget
/// (see `ShardClock`), so its panic names the leg before nextest kills the
/// test, and the marker printed at its start is in the captured output.
/// The earlier 96-168 s range described the ungrouped shards contending
/// for the 3-vCPU runner; with at most two shards beside each other the
/// healthy maximum is the measured 113 s, not 168 s.
const SHARD_BUDGET: Duration = Duration::from_secs(170);

/// Wall clock of one case-table shard, shared by its rows.
///
/// `started` is taken when the shard test starts; a leg's bound is the smaller
/// of `HANG_GUARD` and the budget time left (`SHARD_BUDGET` minus elapsed), so
/// every leg — a whole rig build or a whole check — fails fast with a named
/// cause while the test is still alive to print it. The bound is an incidental
/// hang guard (see `verification.md`, "Timing in tests"), never a duration a
/// test asserts: a healthy leg finishes well inside it, and reaching it means
/// the leg hung. Named constants only, so the timing ratchet does not read an
/// `.elapsed()` against a literal here.
struct ShardClock {
    started: std::time::Instant,
}

impl ShardClock {
    /// A clock whose elapsed time is zero: the shard starts now.
    fn now() -> Self {
        Self {
            started: std::time::Instant::now(),
        }
    }

    /// The `HANG_GUARD`-bounded ceiling of a leg starting now: the guard, or
    /// the shard budget time left when that is smaller.
    ///
    /// A leg that starts at or after `SHARD_BUDGET` gets a zero ceiling, so it
    /// panics naming itself as soon as it is polled past the guard check (or
    /// immediately, when already over budget) instead of running into the
    /// nextest termination.
    fn leg_ceiling(&self) -> Duration {
        HANG_GUARD.min(SHARD_BUDGET.saturating_sub(self.started.elapsed()))
    }

    /// Seconds since the shard started, for the step marker.
    fn elapsed_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }
}

/// Runs one shard leg under the hang guard and names it before it starts.
///
/// The marker goes to stderr when the leg starts, so a leg that hangs past
/// every in-test bound is still named in the captured output nextest prints
/// for a terminated test (`profile.macos` sets
/// `failure-output = "immediate-final"` for the case-table shards, which
/// prints each attempt's output as it finishes, including a terminated
/// first attempt later retried; the `default` profile prints captured
/// output of a failed or terminated test). It carries the row, the step
/// and the shard-elapsed seconds.
async fn step<F>(clock: &ShardClock, what: String, future: F) -> F::Output
where
    F: std::future::Future,
{
    eprintln!("case-table step [{:>3}s]: {what}", clock.elapsed_secs());
    let ceiling = clock.leg_ceiling();
    guard_within(ceiling, &what, Box::pin(future)).await
}

/// Verifies the undo leg of a row: the selected digest, its enabled state and
/// its health after the undo command.
async fn check_undo(row: &CaseRow, built: &Built) {
    let packages = built.rig.install.packages().await;
    let selected = packages
        .iter()
        .find(|info| {
            info["package"]["id"].as_str() == Some(ASSISTANT_PACKAGE)
                && info["selected"].as_bool().expect("selected")
        })
        .expect("a version is selected after the undo");
    assert_eq!(
        selected["digest"].as_str().expect("digest"),
        undo_target(
            row.undo,
            built.sel_digest.as_deref(),
            built.listed_digest.as_deref(),
            built.newest_healthy.as_deref(),
        ),
        "{}: the undo ends on the expected digest: {packages:?}",
        row.name
    );
    assert!(
        selected["enabled"].as_bool().expect("enabled"),
        "{}: the undo ends enabled: {packages:?}",
        row.name
    );
    assert!(
        selected["fault"].is_null() && !selected["revoked"].as_bool().unwrap_or(false),
        "{}: the undo ends on a healthy digest: {packages:?}",
        row.name
    );
}

/// Drives the rows of one shard: the upgrade leg runs first on a rig; it
/// mutates the daemon state when it installs or repairs a faulted root, and
/// only then does the setup leg need its own rig with the initial state.
async fn drive_case_rows(rows: Vec<CaseRow>) {
    let clock = ShardClock::now();
    for row in &rows {
        let mutates = row.upgrade == UpgradeAction::Installed
            || matches!(
                row.combo.listed,
                ListState::InstFaultedEnabled | ListState::InstFaultedDisabled
            )
            || (row.combo.listed == ListState::Same
                && matches!(
                    row.combo.sel,
                    Sel::Enabled(Health::Faulted) | Sel::Disabled(Health::Faulted)
                ));
        let listed_version = listed_version_of(row.combo.order);
        let built = step(
            &clock,
            format!(
                "{}: build_case to finish (hang guard {HANG_GUARD:?})",
                row.name
            ),
            build_case(row.combo),
        )
        .await;
        let undo = undo_command(
            row.undo,
            built.sel_digest.as_deref(),
            built.listed_digest.as_deref(),
            built.newest_healthy.as_deref(),
            listed_version,
        );
        step(
            &clock,
            format!(
                "{}: check_upgrade to finish (hang guard {HANG_GUARD:?})",
                row.name
            ),
            check_upgrade(row, &built, undo.as_deref()),
        )
        .await;

        let built = if mutates {
            step(
                &clock,
                format!(
                    "{}: build_case (setup leg) to finish (hang guard {HANG_GUARD:?})",
                    row.name
                ),
                build_case(row.combo),
            )
            .await
        } else {
            built
        };
        let undo = undo_command(
            row.undo,
            built.sel_digest.as_deref(),
            built.listed_digest.as_deref(),
            built.newest_healthy.as_deref(),
            listed_version,
        );
        let setup_ceiling = clock.leg_ceiling();
        step(
            &clock,
            format!(
                "{}: check_setup to finish (hang guard {HANG_GUARD:?})",
                row.name
            ),
            check_setup(row, &built, undo.as_deref(), setup_ceiling),
        )
        .await;
        if let Some(command) = &undo {
            step(
                &clock,
                format!(
                    "{}: the undo command {command:?} to finish (hang guard {HANG_GUARD:?})",
                    row.name
                ),
                built.rig.run_command(command),
            )
            .await;
            step(
                &clock,
                format!("{}: verify the undo (hang guard {HANG_GUARD:?})", row.name),
                check_undo(row, &built),
            )
            .await;
        }
    }
}

/// The case table as Markdown for the #2558 comment.
fn case_table_markdown(rows: &[CaseRow]) -> String {
    use std::fmt::Write as _;
    let sel_md = |sel: Sel| match sel {
        Sel::None => "none".to_owned(),
        Sel::Enabled(Health::Healthy) => "enabled healthy".to_owned(),
        Sel::Enabled(Health::Revoked) => "enabled revoked".to_owned(),
        Sel::Enabled(Health::Faulted) => "enabled faulted".to_owned(),
        Sel::Disabled(Health::Healthy) => "disabled healthy".to_owned(),
        Sel::Disabled(Health::Revoked) => "disabled revoked".to_owned(),
        Sel::Disabled(Health::Faulted) => "disabled faulted".to_owned(),
    };
    let order_md = |order: Order, listed: ListState| match (order, listed) {
        (_, ListState::Same) => "same as listed".to_owned(),
        (Order::Older, _) => "older than listed".to_owned(),
        (Order::Newer, _) => "newer than listed".to_owned(),
    };
    let others_md = |others: Others| match others {
        Others::None => "none".to_owned(),
        Others::SomeHealthy => "some healthy".to_owned(),
        Others::OnlyUnhealthy => "only unhealthy".to_owned(),
    };
    let listed_md = |listed: ListState| match listed {
        ListState::Unknown => "unknown (the index lists nothing)".to_owned(),
        ListState::Absent => "absent".to_owned(),
        ListState::InstDisabled => "installed disabled".to_owned(),
        ListState::InstEnabled => "installed enabled".to_owned(),
        ListState::InstFaultedEnabled => "installed faulted, enabled".to_owned(),
        ListState::InstFaultedDisabled => "installed faulted, disabled".to_owned(),
        ListState::InstRevoked => "installed revoked".to_owned(),
        ListState::Same => "same as selected".to_owned(),
    };
    let setup_md = |setup: SetupAction| match setup {
        SetupAction::Install => "install".to_owned(),
        SetupAction::Present => "present (kept)".to_owned(),
        SetupAction::Hold => "hold".to_owned(),
        SetupAction::HoldAfterRepair => "hold after repairing the root".to_owned(),
        SetupAction::GapRevoked => "gap (revoked listed, refused)".to_owned(),
        SetupAction::GapNotListed => "gap (not listed for the core)".to_owned(),
    };
    let upgrade_md = |upgrade: UpgradeAction| match upgrade {
        UpgradeAction::Installed => "installed".to_owned(),
        UpgradeAction::Held => "held".to_owned(),
        UpgradeAction::Failed => "failed (revoked listed)".to_owned(),
        UpgradeAction::Current => "current (no index asked)".to_owned(),
        UpgradeAction::NotPublished => "not_published".to_owned(),
    };
    let undo_md = |undo: Undo| match undo {
        Undo::None => "—".to_owned(),
        Undo::EnableSelected => "`plugin enable <selected>`".to_owned(),
        Undo::EnableSelectListed => "`plugin enable <listed> && plugin select <listed>`".to_owned(),
        Undo::SelectListed => "`plugin select <listed>`".to_owned(),
        Undo::InstallSelectListed => {
            "`plugin install <pkg>@<ver> --yes && plugin select <listed>`".to_owned()
        }
        Undo::EnableSelectNewest => {
            "`plugin enable <newest healthy> && plugin select <newest healthy>`".to_owned()
        }
    };
    let mut md = String::from(
        "| selected entry | version order | other installed versions | listed digest | setup action | upgrade action | named command |\n\
         |---|---|---|---|---|---|---|\n",
    );
    for row in rows {
        let _ = writeln!(
            md,
            "| {} | {} | {} | {} | {} | {} | {} |",
            sel_md(row.combo.sel),
            order_md(row.combo.order, row.combo.listed),
            others_md(row.combo.others),
            listed_md(row.combo.listed),
            setup_md(row.setup),
            upgrade_md(row.upgrade),
            undo_md(row.undo),
        );
    }
    md
}

/// The digest the undo of `row` must end selected on.
fn undo_target<'a>(
    undo: Undo,
    sel: Option<&'a str>,
    listed: Option<&'a str>,
    newest: Option<&'a str>,
) -> &'a str {
    match undo {
        Undo::EnableSelected => sel.expect("a selection"),
        Undo::EnableSelectListed | Undo::SelectListed | Undo::InstallSelectListed => {
            listed.expect("a listed digest")
        }
        Undo::EnableSelectNewest => newest.expect("a newest healthy digest"),
        Undo::None => panic!("no undo"),
    }
}

/// The exact undo command a hold names for `row`, installing the listed
/// version the row's order puts in the index.
fn undo_command(
    undo: Undo,
    sel: Option<&str>,
    listed: Option<&str>,
    newest: Option<&str>,
    listed_version: &str,
) -> Option<String> {
    let command = match undo {
        Undo::None => return None,
        Undo::EnableSelected => format!(
            "pohunek plugin enable {ASSISTANT_PACKAGE} --digest {}",
            sel.expect("a selection")
        ),
        Undo::EnableSelectListed => format!(
            "pohunek plugin enable {ASSISTANT_PACKAGE} --digest {listed} && pohunek plugin select {ASSISTANT_PACKAGE} --digest {listed}",
            listed = listed.expect("a listed digest")
        ),
        Undo::SelectListed => format!(
            "pohunek plugin select {ASSISTANT_PACKAGE} --digest {}",
            listed.expect("a listed digest")
        ),
        Undo::InstallSelectListed => format!(
            "pohunek plugin install {ASSISTANT_PACKAGE}@{listed_version} --yes && pohunek plugin select {ASSISTANT_PACKAGE} --digest {}",
            listed.expect("a listed digest")
        ),
        Undo::EnableSelectNewest => format!(
            "pohunek plugin enable {ASSISTANT_PACKAGE} --digest {newest} && pohunek plugin select {ASSISTANT_PACKAGE} --digest {newest}",
            newest = newest.expect("a newest healthy digest")
        ),
    };
    Some(command)
}

/// The rig state of a case-table combination: the selected entry with its
/// flags, the listed digest in its state and the other installed versions.
/// `Order::Older` puts the selection at `OLDER_VERSION` and the others at
/// `MID_VERSION`, both below the listed `VERSION`; `Order::Newer` puts the
/// listing at `OLDER_VERSION` and the selection at `MID_VERSION`, so the
/// selection is newer than the listing yet below the core `VERSION` and the
/// plan still reaches `decide`. The selected entry is the listed digest when
/// `Same`; an entry or listed digest that must be revocable is installed
/// through the index.
struct Built {
    rig: Rig,
    sel_digest: Option<String>,
    listed_digest: Option<String>,
    /// The newest healthy installed digest, which a no-selection hold names.
    newest_healthy: Option<String>,
}

/// A version between the older selected one and the listed one.
const MID_VERSION: &str = "0.0.2";

/// A version between the `Newer` selection and the core, for `Order::Newer`
/// fixtures.
const NEWER_OTHER_VERSION: &str = "0.0.3";

/// The version the index lists for a combination: the core `VERSION` when the
/// selection is older than the listing, `OLDER_VERSION` when it is newer.
fn listed_version_of(order: Order) -> &'static str {
    match order {
        Order::Older => VERSION,
        Order::Newer => OLDER_VERSION,
    }
}

/// Builds the rig state of a combination; see the struct doc above.
#[allow(
    clippy::too_many_lines,
    reason = "the rig builder spells out one step per state dimension"
)]
async fn build_case(c: Combo) -> Built {
    use Health::*;
    use ListState::*;
    use Sel::{Disabled, Enabled};
    let rig = Rig::start().await;
    let listed_version = listed_version_of(c.order);
    let (sel_version, other_version) = match c.order {
        Order::Older => (OLDER_VERSION, MID_VERSION),
        Order::Newer => (MID_VERSION, NEWER_OTHER_VERSION),
    };
    let mut sel_digest = None;
    let mut listed_digest = None;
    // With no selection, seed one before anything else is installed so those
    // installs stay unselected; the seed is uninstalled at the end to clear
    // the selection — unless nothing at all is installed.
    let mut seed: Option<String> = None;
    if c.sel == Sel::None
        && (c.others != Others::None
            || matches!(
                c.listed,
                InstDisabled | InstEnabled | InstFaultedEnabled | InstFaultedDisabled | InstRevoked
            ))
    {
        // A version that collides with neither the listed one nor the other
        // installed ones (for `Newer` both sit at or below `MID_VERSION`).
        let seed_version = match c.order {
            Order::Older => OLDER_VERSION,
            Order::Newer => MID_VERSION,
        };
        seed = Some(rig.install_by_digest(seed_version).await);
    }
    // The selected entry. A revoked selection must be official, and a
    // newer-than-listed selection must be launchable (a `present` run starts
    // the assistant from it), so both are installed through the index on the
    // fresh rig.
    if c.sel != Sel::None && c.listed != Same {
        if matches!(c.sel, Enabled(Revoked) | Disabled(Revoked)) || c.order == Order::Newer {
            let old = rig.publish(sel_version);
            let first = document_of_upgrade(&rig).await;
            assert_eq!(install_of(&first)["result"], "installed", "{first}");
            sel_digest = Some(old.digest.as_str().to_owned());
        } else {
            sel_digest = Some(rig.install_by_digest(sel_version).await);
        }
    }
    // The listed digest is the selected one: install it through the index.
    if c.listed == Same {
        let archive = rig.publish(VERSION);
        let first = document_of_upgrade(&rig).await;
        assert_eq!(install_of(&first)["result"], "installed", "{first}");
        sel_digest = Some(archive.digest.as_str().to_owned());
        listed_digest = sel_digest.clone();
    }
    // The listed digest in its state. `InstRevoked` needs it official, so it
    // is installed through the redirected official index while a selection
    // exists, which keeps it unselected.
    if c.listed != Same {
        match c.listed {
            Unknown => {}
            Absent => {
                let archive = rig.publish(listed_version);
                listed_digest = Some(archive.digest.as_str().to_owned());
            }
            InstDisabled | InstEnabled | InstFaultedEnabled | InstFaultedDisabled => {
                let archive = rig.publish(listed_version);
                listed_digest = Some(archive.digest.as_str().to_owned());
                match c.listed {
                    InstDisabled => rig.install_archive_disabled(&archive).await,
                    InstEnabled => rig.install_archive_enabled(&archive).await,
                    InstFaultedEnabled => {
                        rig.install_archive_enabled(&archive).await;
                        rig.damage_root(&archive.digest);
                    }
                    InstFaultedDisabled => {
                        rig.install_archive_disabled(&archive).await;
                        rig.damage_root(&archive.digest);
                    }
                    _ => {}
                }
            }
            InstRevoked => {
                let archive = rig.publish(listed_version);
                listed_digest = Some(archive.digest.as_str().to_owned());
                rig.install_listed_via_index(listed_version).await;
            }
            Same => unreachable!(),
        }
    }
    // The other installed versions.
    if c.others != Others::None {
        let other = rig.install_by_digest(other_version).await;
        if c.others == Others::OnlyUnhealthy {
            rig.damage_root(&package::PackageDigest::parse(&other).expect("digest"));
        }
    }
    // The selected entry's health and enabled flag.
    if let Some(digest) = &sel_digest {
        match c.sel {
            Enabled(Revoked) | Disabled(Revoked) => {
                rig.revoke(&package::PackageDigest::parse(digest).expect("digest"))
                    .await;
            }
            Enabled(Faulted) | Disabled(Faulted) => {
                rig.damage_root(&package::PackageDigest::parse(digest).expect("digest"));
            }
            _ => {}
        }
        if matches!(c.sel, Disabled(_)) {
            rig.disable(digest).await;
        }
    }
    if c.listed == InstRevoked {
        let listed = listed_digest.clone().expect("a listed digest");
        rig.revoke(&package::PackageDigest::parse(&listed).expect("digest"))
            .await;
    }
    if c.listed == Unknown {
        rig.publish_nothing();
    }
    if let Some(seed) = seed {
        rig.uninstall(&seed).await;
    }
    let newest_healthy = rig
        .install
        .packages()
        .await
        .iter()
        .filter(|info| info["package"]["id"].as_str() == Some(ASSISTANT_PACKAGE))
        .filter(|info| info["fault"].is_null() && !info["revoked"].as_bool().unwrap_or(false))
        .max_by(|left, right| {
            match (
                semver::Version::parse(left["package"]["version"].as_str().expect("version")),
                semver::Version::parse(right["package"]["version"].as_str().expect("version")),
            ) {
                (Ok(left), Ok(right)) => left.cmp_precedence(&right),
                _ => std::cmp::Ordering::Equal,
            }
        })
        .map(|info| info["digest"].as_str().expect("digest").to_owned());
    Built {
        rig,
        sel_digest,
        listed_digest,
        newest_healthy,
    }
}

/// Asserts the upgrade leg of a case-table row.
async fn check_upgrade(row: &CaseRow, built: &Built, undo: Option<&str>) {
    let report = built.rig.upgrade().await;
    let document = as_json(&report);
    let name = &row.name;
    match row.upgrade {
        UpgradeAction::Current => {
            assert_eq!(
                document["assistant"]["status"], "current",
                "{name}: {document}"
            );
            // A current selection either asked no index (`install` absent)
            // or ran the step and reported the listed version current
            // (#2835).
            if let Some(install) = document["assistant"].get("install") {
                assert!(
                    install.is_null()
                        || install["result"] == "current"
                            && install["detail"]
                                .as_str()
                                .is_some_and(|detail| detail.contains("lists for this core")),
                    "{name}: {document}"
                );
            }
        }
        UpgradeAction::NotPublished => {
            let install = install_of(&document);
            assert_eq!(install["result"], "not_published", "{name}: {document}");
        }
        UpgradeAction::Installed => {
            let install = install_of(&document);
            assert_eq!(install["result"], "installed", "{name}: {document}");
            assert_eq!(
                install["digest"],
                built.listed_digest.as_deref().expect("a listed digest"),
                "{name}: {document}"
            );
        }
        UpgradeAction::Held => {
            let install = install_of(&document);
            assert_eq!(install["result"], "held", "{name}: {document}");
            assert_eq!(
                install["command"].as_str().expect("command"),
                undo.expect("held rows name a command"),
                "{name}: {document}"
            );
        }
        UpgradeAction::Failed => {
            // Only a revoked listed digest fails the upgrade; a faulted one
            // is repaired and then reported as the hold the repaired state
            // reads as.
            let install = install_of(&document);
            assert_eq!(install["result"], "failed", "{name}: {document}");
            assert!(
                install["detail"]
                    .as_str()
                    .expect("detail")
                    .contains("is revoked"),
                "{name}: {document}"
            );
        }
    }
}

/// Asserts the setup leg of a case-table row: first the plan `pohunek setup`
/// makes, driven directly, then — unless the row is a kept selection, where
/// the launch runs from the serving selection and the plan is the action —
/// the full `pohunek assistant` run with its exit code.
async fn check_setup(row: &CaseRow, built: &Built, undo: Option<&str>, leg_ceiling: Duration) {
    use pohunek_cli::host_setup::AssistantStep;
    let name = &row.name;
    let step = built.rig.plan_step().await;
    let plan_matches = match row.setup {
        SetupAction::Install | SetupAction::HoldAfterRepair => {
            matches!(step, AssistantStep::Install { .. })
        }
        SetupAction::Present => matches!(step, AssistantStep::Present { .. }),
        SetupAction::Hold => matches!(step, AssistantStep::Hold { .. }),
        SetupAction::GapRevoked | SetupAction::GapNotListed => {
            matches!(step, AssistantStep::Gap { .. })
        }
    };
    assert!(
        plan_matches,
        "{name}: the setup plan is {step:?}, not the row's setup action"
    );
    // A kept selection: the plan above is the setup action; the selection
    // stays as it was.
    let keeps = matches!(row.combo.sel, Sel::Enabled(Health::Healthy))
        && (row.combo.listed == ListState::Same || row.combo.order == Order::Newer);
    if keeps {
        let selected = built.rig.selected().await.expect("a selection");
        assert_eq!(
            selected.digest,
            built.sel_digest.as_deref().expect("a selection"),
            "{name}: the kept selection is unchanged"
        );
        return;
    }
    let (code, setup, stderr) = built.rig.setup_within(leg_ceiling);
    match row.setup {
        SetupAction::Install => {
            assert_eq!(code, 0, "{name}: {setup} / {stderr}");
            // The listed digest ends selected and enabled.
            let selected = built.rig.selected().await.expect("a selection");
            assert_eq!(
                selected.digest,
                built.listed_digest.as_deref().expect("a listed digest"),
                "{name}: the install selects the listed digest"
            );
            assert!(selected.enabled, "{name}: the install enables it");
        }
        SetupAction::Present => {
            assert_eq!(code, 0, "{name}: {setup} / {stderr}");
            // The selection stays as it was.
            let selected = built.rig.selected().await.expect("a selection");
            assert_eq!(
                selected.digest,
                built.sel_digest.as_deref().expect("a selection"),
                "{name}: the present run keeps the selection"
            );
        }
        SetupAction::Hold | SetupAction::HoldAfterRepair => {
            assert_ne!(code, 0, "{name}: {setup} / {stderr}");
            let err = &setup["err"];
            // A hold the plan reads is `assistant_package_missing` with the
            // sentence in `recover`; a hold the apply reads after repairing
            // a faulted root is `setup_incomplete` with it in `msg`.
            let expected_code = match row.setup {
                SetupAction::Hold => "assistant_package_missing",
                _ => "setup_incomplete",
            };
            assert_eq!(err["code"], expected_code, "{name}: {setup} / {stderr}");
            let text = format!(
                "{}{}",
                err["msg"].as_str().unwrap_or_default(),
                err["recover"].as_str().unwrap_or_default()
            );
            assert!(text.contains("leaves as it is"), "{name}: {text}");
            let command = undo.expect("held rows name a command");
            assert!(text.contains(command), "{name}: {text} / {command}");
        }
        SetupAction::GapRevoked => {
            assert_ne!(code, 0, "{name}: {setup} / {stderr}");
            let recover = setup["err"]["recover"].as_str().unwrap_or_default();
            assert!(recover.contains("is revoked"), "{name}: {recover}");
        }
        SetupAction::GapNotListed => {
            assert_ne!(code, 0, "{name}: {setup} / {stderr}");
            assert_eq!(
                setup["err"]["code"], "assistant_package_missing",
                "{name}: {setup} / {stderr}"
            );
            let combined = format!("{setup}{stderr}");
            assert!(
                combined.contains("not available for core"),
                "{name}: {combined}"
            );
        }
    }
}
