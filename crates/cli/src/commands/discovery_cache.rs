//! Owner-private persistent cache for standalone host discovery.
//!
//! Cache data is derived and non-authoritative. Invalid, stale, or unsafe data
//! is ignored and a bounded refresh is performed; failed refreshes never replace
//! an existing completed snapshot.

use std::fs;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::Write as _;
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nix::fcntl::{Flock, FlockArg};
use nix::unistd::Uid;

use protocol::{HostRecord, ProtocolVersionRange, CLIENT_PROTOCOL_VERSIONS};
use serde::{Deserialize, Serialize};

use crate::error::CliError;

/// Cache format revision; changing it invalidates incompatible derived data.
const CACHE_SCHEMA: u32 = 4;
/// Cache directory under the pohunek XDG cache root.
const CACHE_SUBDIR: &str = "host-discovery";
/// Completed cache filename.
const CACHE_FILE: &str = "records.json";
/// Cross-process refresh lock filename.
const LOCK_FILE: &str = "refresh.lock";
/// Mode for derived cache files: only the invoking owner may read/write them.
const PRIVATE_FILE_MODE: u32 = 0o600;
/// Mode for the cache directory, preventing traversal by other local users.
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Reject abnormal cache files before decoding untrusted persisted data.
const MAX_CACHE_BYTES: u64 = 1024 * 1024;
/// Sleep briefly between lock attempts while allowing a cold-call burst to coalesce.
const LOCK_RETRY: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Snapshot {
    schema: u32,
    fetched_unix_nanos: u128,
    /// Protocol range the peers were probed and classified for.
    protocol: ProtocolVersionRange,
    routes: Vec<RegistryRoute>,
    records: Vec<HostRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RegistryRoute {
    overlay: String,
    port: u16,
}

/// Return a fresh standalone discovery snapshot, refreshing the cache if needed.
pub(crate) async fn records(cache_root: &Path, refresh: bool) -> Result<Vec<HostRecord>, CliError> {
    Ok(records_in(cache_root, refresh, None).await?.records)
}

/// Like [`records`], and reports the overlays a live discovery left out.
///
/// A snapshot served from the cache is complete, so its report has no failures.
pub(crate) async fn report(
    cache_root: &Path,
    refresh: bool,
) -> Result<pohunek_client::DiscoveryReport, CliError> {
    records_in(cache_root, refresh, None).await
}

/// Return a fresh discovery snapshot through `registry`.
///
/// A caller that resolves hosts in the same invocation passes its registry so
/// discovery and resolution share one provider read.
pub(crate) async fn records_with_registry(
    cache_root: &Path,
    refresh: bool,
    registry: pohunek_client::OverlayRegistry,
) -> Result<Vec<HostRecord>, CliError> {
    Ok(records_in(cache_root, refresh, Some(registry))
        .await?
        .records)
}

async fn records_in(
    cache_root: &Path,
    refresh: bool,
    registry: Option<pohunek_client::OverlayRegistry>,
) -> Result<pohunek_client::DiscoveryReport, CliError> {
    let registry = match registry {
        Some(registry) => registry,
        None => pohunek_client::default_overlay_registry()?,
    };
    let routes = registry_routes(&registry);
    let options = pohunek_client::DiscoveryOptions::new().covering(&registry);
    records_with(cache_root, refresh, routes, options, move |options| {
        let registry = registry.clone();
        async move { Ok(pohunek_client::discover_hosts_report(&registry, options).await?) }
    })
    .await
}

fn registry_routes(registry: &pohunek_client::OverlayRegistry) -> Vec<RegistryRoute> {
    registry
        .entries()
        .iter()
        .map(|entry| RegistryRoute {
            overlay: entry.id().to_string(),
            port: entry.port(),
        })
        .collect()
}

/// A complete discovery: every configured overlay answered.
fn complete(records: Vec<HostRecord>) -> pohunek_client::DiscoveryReport {
    pohunek_client::DiscoveryReport {
        records,
        failures: Vec::new(),
    }
}

/// Cache orchestration with an injected discovery operation.
///
/// Keeping the I/O-producing operation at this internal boundary makes cache
/// correctness deterministic in tests without changing production behavior.
/// A discovery that left an overlay out is returned but never stored: a stored
/// partial snapshot would hide the overlay's peers until the TTL ends, and a
/// refresh must not replace an earlier complete snapshot with it.
async fn records_with<F, Fut>(
    cache_root: &Path,
    refresh: bool,
    routes: Vec<RegistryRoute>,
    options: pohunek_client::DiscoveryOptions,
    discover: F,
) -> Result<pohunek_client::DiscoveryReport, CliError>
where
    F: Fn(pohunek_client::DiscoveryOptions) -> Fut,
    Fut: Future<Output = Result<pohunek_client::DiscoveryReport, CliError>>,
{
    let dir = cache_root.join(CACHE_SUBDIR);
    ensure_private_dir(&dir)?;
    let before = load_fresh(&dir, &routes)?;
    if !refresh {
        if let Some(snapshot) = before.as_ref() {
            return Ok(complete(snapshot.records.clone()));
        }
    }

    let before_fetched = before.map_or(0, |snapshot| snapshot.fetched_unix_nanos);
    let _lock = acquire_lock(&dir, lock_wait(options.deadline())).await?;
    // A competing caller may have completed a refresh while we waited. This
    // re-check coalesces explicit `--refresh` callers too, but a lone refresh
    // always reaches the network.
    if let Some(snapshot) = load_fresh(&dir, &routes)? {
        if snapshot.fetched_unix_nanos > before_fetched {
            return Ok(complete(snapshot.records));
        }
    }

    let report = discover(options).await?;
    if report.failures.is_empty() {
        let snapshot = Snapshot {
            schema: CACHE_SCHEMA,
            fetched_unix_nanos: unix_nanos()?,
            protocol: options.protocol_range(),
            routes,
            records: report.records.clone(),
        };
        store_atomic(&dir, &snapshot)?;
    }
    Ok(report)
}

fn load_fresh(dir: &Path, routes: &[RegistryRoute]) -> Result<Option<Snapshot>, CliError> {
    let path = dir.join(CACHE_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_file()
        || metadata.uid() != Uid::effective().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() > MAX_CACHE_BYTES
    {
        return Ok(None);
    }
    let snapshot: Snapshot = match serde_json::from_slice(&fs::read(path)?) {
        Ok(snapshot) => snapshot,
        Err(_) => return Ok(None),
    };
    let now = unix_nanos()?;
    let fresh = snapshot.schema == CACHE_SCHEMA
        && snapshot.protocol == CLIENT_PROTOCOL_VERSIONS
        && snapshot.routes == routes
        && snapshot.fetched_unix_nanos <= now
        && now.saturating_sub(snapshot.fetched_unix_nanos)
            < pohunek_client::DISCOVERY_CACHE_TTL.as_nanos();
    Ok(fresh.then_some(snapshot))
}

fn ensure_private_dir(dir: &Path) -> Result<(), CliError> {
    let created = match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.file_type().is_dir() => false,
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "host discovery cache directory is not a directory",
            )
            .into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Every missing ancestor is created owner-private too: the daemon
            // refuses a non-private `XDG_CACHE_HOME/pohunek`.
            fs::DirBuilder::new()
                .recursive(true)
                .mode(PRIVATE_DIR_MODE)
                .create(dir)?;
            true
        }
        Err(error) => return Err(error.into()),
    };
    if created {
        fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))?;
    }
    let metadata = fs::symlink_metadata(dir)?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != Uid::effective().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "host discovery cache directory is not owner-private",
        )
        .into());
    }
    Ok(())
}

struct RefreshLock {
    _file: Flock<File>,
}

fn lock_wait(deadline: Duration) -> Duration {
    deadline
        .checked_add(pohunek_client::DISCOVERY_LOCK_WAIT_MARGIN)
        .expect("validated deadline leaves room for the lock wait margin")
}

async fn acquire_lock(dir: &Path, wait: Duration) -> Result<RefreshLock, CliError> {
    let path = dir.join(LOCK_FILE);
    let started = tokio::time::Instant::now();
    loop {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file()
            || metadata.uid() != Uid::effective().as_raw()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "host discovery refresh lock is not owner-private",
            )
            .into());
        }
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(file) => return Ok(RefreshLock { _file: file }),
            Err((_, nix::errno::Errno::EWOULDBLOCK)) => {
                if started.elapsed() >= wait {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out waiting for host discovery cache refresh",
                    )
                    .into());
                }
                tokio::time::sleep(LOCK_RETRY).await;
            }
            Err((_, error)) => return Err(std::io::Error::other(error.to_string()).into()),
        }
    }
}

fn store_atomic(dir: &Path, snapshot: &Snapshot) -> Result<(), CliError> {
    let final_path = dir.join(CACHE_FILE);
    let temp_path = dir.join(format!(
        ".{CACHE_FILE}.{}",
        pohunek_client::next_request_id("cache")
    ));
    let encoded = serde_json::to_vec(snapshot)?;
    let result = (|| -> Result<(), CliError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&temp_path)?;
        file.write_all(&encoded)?;
        file.sync_all()?;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
        fs::rename(&temp_path, &final_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn unix_nanos() -> Result<u128, CliError> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| std::io::Error::other(error.to_string()))?
        .as_nanos())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    const TEST_PORT: u16 = 18722;

    fn routes(port: u16) -> Vec<RegistryRoute> {
        vec![RegistryRoute {
            overlay: "netbird".to_owned(),
            port,
        }]
    }

    /// Returns a private fixture directory and a not-yet-created child path of
    /// it; the guard removes the directory when it drops, also when a test fails.
    fn temp_dir(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let guard = pohunek_test_support::tempdir().expect("create fixture directory");
        let root = guard.path().join(tag);
        (guard, root)
    }

    fn snapshot(port: u16, fetched_unix_nanos: u128, records: Vec<HostRecord>) -> Snapshot {
        Snapshot {
            schema: CACHE_SCHEMA,
            fetched_unix_nanos,
            protocol: CLIENT_PROTOCOL_VERSIONS,
            routes: routes(port),
            records,
        }
    }

    fn record(name: &str) -> HostRecord {
        HostRecord {
            name: Some(name.to_owned()),
            fqdn: Some(format!("{name}.example")),
            address: Some("100.64.0.1".to_owned()),
            port: TEST_PORT,
            overlay: "netbird".to_owned(),
            peer_id: Some("100.64.0.1".to_owned()),
            local: false,
            reason: None,
            class: protocol::HostClass::Unreachable,
        }
    }

    #[test]
    fn fresh_cache_requires_matching_schema_protocol_and_port() {
        let (_guard, root) = temp_dir("fresh");
        let dir = root.join(CACHE_SUBDIR);
        ensure_private_dir(&dir).expect("private directory");
        let snapshot = snapshot(18722, unix_nanos().expect("clock"), Vec::new());
        store_atomic(&dir, &snapshot).expect("store");
        assert!(load_fresh(&dir, &routes(TEST_PORT))
            .expect("load")
            .is_some());
        assert!(load_fresh(&dir, &routes(18723)).expect("load").is_none());
    }

    #[test]
    fn corrupt_and_open_cache_are_ignored() {
        let (_guard, root) = temp_dir("unsafe");
        let dir = root.join(CACHE_SUBDIR);
        ensure_private_dir(&dir).expect("private directory");
        let path = dir.join(CACHE_FILE);
        fs::write(&path, b"not-json").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(load_fresh(&dir, &routes(TEST_PORT))
            .expect("load")
            .is_none());
    }

    #[test]
    fn stale_future_schema_and_protocol_snapshots_are_ignored() {
        let (_guard, root) = temp_dir("invalid");
        let dir = root.join(CACHE_SUBDIR);
        ensure_private_dir(&dir).expect("private directory");
        let now = unix_nanos().expect("clock");
        let cases = [
            snapshot(
                18722,
                now.saturating_sub(pohunek_client::DISCOVERY_CACHE_TTL.as_nanos() + 1),
                Vec::new(),
            ),
            snapshot(
                18722,
                now + pohunek_client::DISCOVERY_CACHE_TTL.as_nanos(),
                Vec::new(),
            ),
        ];
        for item in cases {
            store_atomic(&dir, &item).expect("store");
            assert!(load_fresh(&dir, &routes(TEST_PORT))
                .expect("load")
                .is_none());
        }
        let mut wrong_schema = snapshot(18722, now, Vec::new());
        wrong_schema.schema += 1;
        store_atomic(&dir, &wrong_schema).expect("store");
        assert!(load_fresh(&dir, &routes(TEST_PORT))
            .expect("load")
            .is_none());
        let mut wrong_protocol = snapshot(18722, now, Vec::new());
        let earlier =
            protocol::ProtocolVersion::new(protocol::CLIENT_PROTOCOL_VERSIONS.minimum().get() - 1)
                .expect("nonzero version");
        wrong_protocol.protocol =
            protocol::ProtocolVersionRange::new(earlier, earlier).expect("ordered range");
        store_atomic(&dir, &wrong_protocol).expect("store");
        assert!(load_fresh(&dir, &routes(TEST_PORT))
            .expect("load")
            .is_none());
    }

    #[test]
    fn symlink_cache_is_ignored_without_following_it() {
        let (_guard, root) = temp_dir("symlink");
        let dir = root.join(CACHE_SUBDIR);
        ensure_private_dir(&dir).expect("private directory");
        let target = root.join("target");
        fs::write(&target, b"{}").expect("target");
        std::os::unix::fs::symlink(&target, dir.join(CACHE_FILE)).expect("symlink");
        assert!(load_fresh(&dir, &routes(TEST_PORT))
            .expect("load")
            .is_none());
    }

    #[test]
    fn atomic_store_replaces_a_complete_previous_snapshot() {
        let (_guard, root) = temp_dir("atomic");
        let dir = root.join(CACHE_SUBDIR);
        ensure_private_dir(&dir).expect("private directory");
        let now = unix_nanos().expect("clock");
        store_atomic(&dir, &snapshot(18722, now, vec![record("old")])).expect("first store");
        store_atomic(&dir, &snapshot(18722, now + 1, vec![record("new")])).expect("second store");
        let loaded = load_fresh(&dir, &routes(TEST_PORT))
            .expect("load")
            .expect("fresh");
        assert_eq!(loaded.records[0].name.as_deref(), Some("new"));
    }

    #[test]
    fn lock_wait_is_strictly_longer_than_discovery_deadline() {
        let deadline = pohunek_client::DEFAULT_DISCOVERY_DEADLINE;
        assert!(lock_wait(deadline) > deadline);
        let maximum = pohunek_client::MAX_DISCOVERY_DEADLINE;
        assert!(lock_wait(maximum) > maximum);
    }

    #[tokio::test]
    async fn fresh_hit_refresh_and_failed_refresh_preserve_snapshot() {
        let (_guard, root) = temp_dir("refresh");
        let dir = root.join(CACHE_SUBDIR);
        ensure_private_dir(&dir).expect("private directory");
        let port = TEST_PORT;
        store_atomic(
            &dir,
            &snapshot(port, unix_nanos().expect("clock"), vec![record("cached")]),
        )
        .expect("store");
        let calls = Arc::new(AtomicUsize::new(0));
        let hit_calls = Arc::clone(&calls);
        let hit = records_with(
            &root,
            false,
            routes(port),
            pohunek_client::DiscoveryOptions::new(),
            move |_| {
                let calls = Arc::clone(&hit_calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(complete(vec![record("unexpected")]))
                }
            },
        )
        .await
        .expect("hit");
        assert_eq!(hit.records[0].name.as_deref(), Some("cached"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let refresh_calls = Arc::clone(&calls);
        let refreshed = records_with(
            &root,
            true,
            routes(port),
            pohunek_client::DiscoveryOptions::new(),
            move |_| {
                let calls = Arc::clone(&refresh_calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(complete(vec![record("refreshed")]))
                }
            },
        )
        .await
        .expect("refresh");
        assert_eq!(refreshed.records[0].name.as_deref(), Some("refreshed"));
        let before = fs::read(dir.join(CACHE_FILE)).expect("before failed refresh");
        let failed = records_with(
            &root,
            true,
            routes(port),
            pohunek_client::DiscoveryOptions::new(),
            |_| async { Err(CliError::Spawn("discovery failed".to_owned())) },
        )
        .await;
        let _error = failed.expect_err("refresh must fail");
        assert_eq!(
            fs::read(dir.join(CACHE_FILE)).expect("after failure"),
            before
        );
    }

    #[tokio::test]
    async fn concurrent_cold_refreshes_coalesce() {
        let (_guard, root) = temp_dir("coalesce");
        let calls = Arc::new(AtomicUsize::new(0));
        let left_root = root.clone();
        let left_calls = Arc::clone(&calls);
        let left = async move {
            records_with(
                &left_root,
                false,
                routes(TEST_PORT),
                pohunek_client::DiscoveryOptions::new(),
                move |_| {
                    let calls = Arc::clone(&left_calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        Ok(complete(vec![record("once")]))
                    }
                },
            )
            .await
        };
        let right_root = root.clone();
        let right_calls = Arc::clone(&calls);
        let right = async move {
            records_with(
                &right_root,
                false,
                routes(TEST_PORT),
                pohunek_client::DiscoveryOptions::new(),
                move |_| {
                    let calls = Arc::clone(&right_calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(complete(vec![record("twice")]))
                    }
                },
            )
            .await
        };
        let (left, right) = tokio::join!(left, right);
        let _left = left.expect("left refresh");
        let _right = right.expect("right refresh");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
