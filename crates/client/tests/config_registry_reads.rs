//! A registry built from `overlays.toml` has no provider snapshot.
//!
//! The daemon builds its registry that way and must observe every provider
//! read: a peer that rebinds its address or recovers from a `Restricted` view
//! is visible on the next lookup. The one-probe-per-invocation snapshot is
//! opt-in (`OverlayConfig::registry_sharing`) and lives in the CLI layer, so a
//! config-built registry reads the provider twice and sees the second state.
//!
//! The same fixture pins the spawn form: a config-built registry keeps the
//! `/bin/sh` supervisor, whose caller-death watchdog the daemon relies on.
//!
//! A shared snapshot that outlives its `max_age` reads the provider again, so a
//! long-lived CLI command (attach re-attach, a wait) never holds a frozen view
//! for the rest of the process.

// Rust guideline compliant 2026-11-30

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use netbird::{NetbirdTransport, PeerStatePolicy, SharedStatus};
use pohunek_client::{ConfiguredTransport, OverlayConfig, OverlayRegistry};
use pohunek_test_support::process_env::ProcessEnv;

/// Overlay address the provider reports on its first run.
const FIRST_ADDRESS: &str = "100.64.0.9";

/// Overlay address the provider reports on every later run.
const SECOND_ADDRESS: &str = "100.64.0.10";

/// Selector the scenario asks for.
const PEER: &str = "peer-box";

/// Port the configured route carries.
const PORT: u16 = 18_722;

/// A shell script that counts its runs, reports a moving peer address and
/// records the command name of its parent.
fn netbird_fixture(count: &Path, parent: &Path) -> String {
    use std::fmt::Write as _;
    let mut script = String::from("#!/bin/sh\n");
    script.push_str("n=0\n");
    let _ = writeln!(
        script,
        "if [ -f '{count}' ]; then read -r n < '{count}'; fi",
        count = count.display()
    );
    script.push_str("n=$((n+1))\n");
    let _ = writeln!(
        script,
        "printf '%s' \"$n\" > '{count}'",
        count = count.display()
    );
    script.push_str("read -r parent_name < \"/proc/$PPID/comm\"\n");
    let _ = writeln!(
        script,
        "printf '%s' \"$parent_name\" > '{parent}'",
        parent = parent.display()
    );
    let _ = writeln!(
        script,
        "if [ \"$n\" -eq 1 ]; then ip={FIRST_ADDRESS}; else ip={SECOND_ADDRESS}; fi"
    );
    script.push_str(
        "printf '{\"daemonStatus\":\"Connected\",\"netbirdIp\":\"100.64.0.7\",\
         \"fqdn\":\"self.netbird.test\",\"peers\":{\"details\":[{\
         \"fqdn\":\"peer-box.netbird.test\",\"netbirdIp\":\"%s\",\
         \"status\":\"Connected\",\"lastStatusUpdate\":\"2026-11-30T03:00:00Z\",\
         \"publicKey\":\"peer-key\"}]}}' \"$ip\"\n",
    );
    script
}

fn run_count(count: &Path) -> u32 {
    fs::read_to_string(count)
        .expect("the fixture counted its runs")
        .trim()
        .parse()
        .expect("the run count is a number")
}

fn parent_name(parent: &Path) -> String {
    fs::read_to_string(parent).expect("the fixture recorded its parent")
}

/// Fixture environment: its guard, the bin directory and the two recordings.
fn fixture(root: &Path) -> (ProcessEnv, PathBuf, PathBuf) {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).expect("create the fixture bin");
    let count = root.join("netbird-count");
    let parent = root.join("netbird-parent");
    pohunek_test_support::fs::write_executable(
        bin.join("netbird"),
        netbird_fixture(&count, &parent),
    )
    .expect("write the fixture provider");
    let mut process_env = ProcessEnv::lock();
    process_env.set("PATH", bin.as_os_str());
    (process_env, count, parent)
}

/// A registry over one frozen snapshot with `max_age` and a movable monotonic
/// clock, so an expired snapshot is proven without waiting on real time.
fn shared_registry(
    max_age: Duration,
    snapshot_clock: pohunek_client::MonotonicClock,
) -> OverlayRegistry {
    let transport = NetbirdTransport::configured(
        Duration::from_secs(5),
        None,
        Some(SharedStatus::with_clock(max_age, snapshot_clock)),
        PeerStatePolicy::with_clock(
            Duration::from_secs(10),
            Arc::new(std::time::SystemTime::now),
        ),
    );
    let entry = ConfiguredTransport::new(Arc::new(transport), PORT).expect("one overlay entry");
    OverlayRegistry::new(vec![entry]).expect("the registry holds one overlay")
}

#[tokio::test(flavor = "current_thread")]
async fn a_config_registry_reads_the_provider_each_time() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let root = pohunek_test_support::tempdir_with_prefix("pohunek-config-registry-")
        .expect("private test root");
    let (process_env, count, parent) = fixture(root.path());

    let config_dir = root.path().join("config");
    fs::create_dir_all(&config_dir).expect("create the config directory");
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700))
        .expect("make the config directory owner-private");
    let config_path = config_dir.join("overlays.toml");
    pohunek_test_support::fs::write_file(&config_path, "providers = [\"netbird\"]\nport = 18722\n")
        .expect("write the overlay configuration");
    fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600))
        .expect("make the overlay configuration owner-private");

    let config = OverlayConfig::load_from(&config_dir).expect("the fixture configuration loads");
    let registry = config.registry().expect("a config-built registry");

    let first = registry
        .resolve_host(PEER)
        .await
        .expect("the first provider read resolves the peer");
    let after_first = run_count(&count);
    let second = registry
        .resolve_host(PEER)
        .await
        .expect("the second provider read resolves the peer");
    assert_eq!(
        run_count(&count),
        2,
        "one provider read per resolution (after first read: {after_first})"
    );

    assert_eq!(first.addr.ip().to_string(), FIRST_ADDRESS);
    assert_eq!(
        second.addr.ip().to_string(),
        SECOND_ADDRESS,
        "a config-built registry must observe the second provider state"
    );
    assert_eq!(run_count(&count), 2, "one provider read per resolution");
    assert_eq!(
        parent_name(&parent),
        "sh",
        "the daemon path keeps the /bin/sh supervisor"
    );
    drop(process_env);
}

#[tokio::test(flavor = "current_thread")]
async fn a_snapshot_older_than_its_max_age_is_read_again() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let root = pohunek_test_support::tempdir_with_prefix("pohunek-shared-refresh-")
        .expect("private test root");
    let (process_env, count, _parent) = fixture(root.path());

    let start = std::time::Instant::now();
    let now = Arc::new(std::sync::Mutex::new(start));
    let clock_now = Arc::clone(&now);
    let snapshot_clock: pohunek_client::MonotonicClock = Arc::new(move || {
        *clock_now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    let registry = shared_registry(Duration::from_secs(10), snapshot_clock);

    let first = registry
        .resolve_host(PEER)
        .await
        .expect("the first read fills the snapshot");
    assert_eq!(first.addr.ip().to_string(), FIRST_ADDRESS);

    *now.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = start + Duration::from_secs(11);
    let second = registry
        .resolve_host(PEER)
        .await
        .expect("the expired snapshot is read again");
    assert_eq!(
        second.addr.ip().to_string(),
        SECOND_ADDRESS,
        "an expired snapshot must not freeze the process"
    );
    assert_eq!(run_count(&count), 2);
    drop(process_env);
}
