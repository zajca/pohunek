//! Real-process regression for the metadata store schema check at daemon startup.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use pohunek_daemon::store::STORE_SCHEMA_VERSION;
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::wait_until;
use pohunek_test_support::{bin_exe, worker_binary};
use tokio::net::UnixStream;

/// Store written by the v0.33.0 daemon (schema 1).
const V0_33_0_STORE: &str = include_str!("../../daemon-store/src/fixtures/v0.33.0/metadata.jsonl");

/// Directory name the daemon uses below `XDG_DATA_HOME`.
const DATA_APP_DIR: &str = "pohunek";

pub(crate) struct Layout {
    runtime: PathBuf,
    state_home: PathBuf,
    data_home: PathBuf,
    pub(crate) store: PathBuf,
}

impl Layout {
    pub(crate) fn new(env: &TestEnv, store_content: &str) -> Self {
        let data_home = env.root().join("data");
        let data_dir = data_home.join(DATA_APP_DIR);
        fs::create_dir_all(&data_dir).expect("create data dir");
        fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700))
            .expect("make data dir private");
        let store = data_dir.join("metadata.jsonl");
        fs::write(&store, store_content).expect("write store");
        fs::set_permissions(&store, fs::Permissions::from_mode(0o600)).expect("make store private");
        Self {
            runtime: env.root().join("r"),
            state_home: env.root().join("s"),
            data_home,
            store,
        }
    }

    pub(crate) fn socket(&self) -> PathBuf {
        self.runtime.join("pohunek/daemon.sock")
    }

    fn backup(&self, schema: u32) -> PathBuf {
        self.store
            .with_file_name(format!("metadata.jsonl.pre-schema-{schema}"))
    }
}

pub(crate) fn daemon_command(env: &TestEnv, layout: &Layout) -> tokio::process::Command {
    let mut command = env.tokio_command(bin_exe("pohunekd"));
    command
        .env("XDG_RUNTIME_DIR", &layout.runtime)
        .env("XDG_STATE_HOME", &layout.state_home)
        .env("XDG_DATA_HOME", &layout.data_home)
        .env("SHELL", "/bin/sh")
        .env("POHUNEK_WORKER_LAUNCHER", "subprocess")
        .env("POHUNEK_WORKER_BIN", worker_binary())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true);
    command
}

pub(crate) async fn wait_until_ready(child: &mut tokio::process::Child, socket: &Path) {
    let connected = wait_until("the daemon control socket accepts connections", || async {
        UnixStream::connect(socket).await.ok()
    });
    tokio::select! {
        _stream = connected => {}
        status = child.wait() => panic!("daemon exited before readiness: {status:?}"),
    }
}

#[tokio::test]
async fn a_store_newer_than_the_daemon_fails_startup_and_is_left_untouched() {
    let env = TestEnv::new().expect("create short test environment");
    let newer = "{\"kind\":\"project\",\"schema_version\":99,\"future\":true}\n";
    let layout = Layout::new(&env, newer);

    let output = daemon_command(&env, &layout)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn daemon")
        .wait_with_output()
        .await
        .expect("collect daemon output");

    assert!(!output.status.success(), "startup must fail closed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("schema version 99")
            && stderr.contains(&format!("schema version {STORE_SCHEMA_VERSION}")),
        "the error names both versions: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(&layout.store).expect("read store"),
        newer
    );
    assert!(!layout.backup(99).exists());
    assert!(!layout.socket().exists(), "no listener before the refusal");
}

/// An unusable `overlays.toml` stops the daemon before it touches the store:
/// the older store is neither migrated nor backed up.
#[tokio::test]
async fn an_invalid_overlay_configuration_fails_startup_before_the_store_migrates() {
    let env = TestEnv::new().expect("create short test environment");
    let layout = Layout::new(&env, V0_33_0_STORE);
    let config_dir = env.config_home().join("pohunek");
    fs::create_dir_all(&config_dir).expect("create config dir");
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700))
        .expect("make config dir private");
    let overlays = config_dir.join("overlays.toml");
    fs::write(&overlays, "providers = []\n").expect("write overlays.toml");
    fs::set_permissions(&overlays, fs::Permissions::from_mode(0o600))
        .expect("make overlays.toml private");

    let output = daemon_command(&env, &layout)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn daemon")
        .wait_with_output()
        .await
        .expect("collect daemon output");

    assert!(!output.status.success(), "startup must fail closed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("overlay_configuration_invalid")
            && stderr.contains(&overlays.display().to_string()),
        "the error names the code and the file: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(&layout.store).expect("read store"),
        V0_33_0_STORE,
        "the store is byte-identical"
    );
    assert!(!layout.backup(1).exists(), "no migration backup is written");
    assert!(!layout.socket().exists(), "no listener before the refusal");
}

#[tokio::test]
async fn an_older_store_is_migrated_with_a_backup_before_the_daemon_serves() {
    let env = TestEnv::new().expect("create short test environment");
    let layout = Layout::new(&env, V0_33_0_STORE);

    let mut daemon = daemon_command(&env, &layout)
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    wait_until_ready(&mut daemon, &layout.socket()).await;

    assert_eq!(
        fs::read_to_string(layout.backup(1)).expect("read backup"),
        V0_33_0_STORE,
        "the backup holds the pre-migration store"
    );
    let migrated = fs::read_to_string(&layout.store).expect("read store");
    assert_eq!(migrated.lines().count(), 4);
    for line in migrated.lines() {
        let record: serde_json::Value = serde_json::from_str(line).expect("store line is json");
        assert_eq!(record["schema_version"], STORE_SCHEMA_VERSION, "{line}");
    }

    daemon.kill().await.expect("stop daemon");
    let _ = daemon.wait().await;
}

/// A schema-1 store written by the pre-service daemon: resume bindings and no
/// logical record.
fn resume_only_store() -> String {
    let mut store = String::new();
    for line in V0_33_0_STORE
        .lines()
        .filter(|line| !line.contains("\"kind\":\"session\""))
    {
        store.push_str(line);
        store.push('\n');
    }
    store
}

#[tokio::test]
async fn a_pending_legacy_manifest_and_record_less_bindings_are_left_untouched() {
    let env = TestEnv::new().expect("create short test environment");
    let layout = Layout::new(&env, &resume_only_store());
    let manifest = layout
        .store
        .parent()
        .expect("data dir")
        .join(pohunek_platform::paths::MIGRATIONS_SUBDIR)
        .join(pohunek_platform::paths::LEGACY_MANIFEST_NAME);
    fs::create_dir_all(manifest.parent().expect("migrations dir")).expect("create migrations dir");
    fs::write(&manifest, b"{\"schema_version\":1}\n").expect("write manifest");

    let mut daemon = daemon_command(&env, &layout)
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    wait_until_ready(&mut daemon, &layout.socket()).await;

    assert_eq!(
        fs::read(&manifest).expect("manifest stays"),
        b"{\"schema_version\":1}\n",
        "the pending manifest is neither imported nor archived"
    );
    let store = fs::read_to_string(&layout.store).expect("read store");
    assert!(
        store.contains("\"s-fixture-resume\""),
        "the record-less binding stays on disk: {store}"
    );
    assert!(
        !store.contains("\"kind\":\"session\""),
        "no logical record is invented from the manifest: {store}"
    );

    daemon.kill().await.expect("stop daemon");
    let _ = daemon.wait().await;
}
