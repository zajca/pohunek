//! Per-invocation overlay configuration, registry and provider snapshot.
//!
//! The CLI is one process per invocation, and one invocation resolves many
//! hosts: a `--host` lookup, the session-name lookup before an action, and the
//! `--all-hosts` fan-out. Building the overlay configuration and its registry
//! once per config directory gives every resolution the same provider snapshot,
//! so one invocation runs `netbird status` once instead of once per host.
//!
//! The cache is keyed by the config directory. Scenarios run several
//! invocations in one test process, each with its own config directory, so they
//! never share a snapshot. A configuration that fails to load is not cached:
//! the next caller reports the same typed error again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use pohunek_client::{OverlayConfig, OverlayRegistry, SharedStatus};

use crate::error::CliError;

/// Configured overlays and the registry built from them.
///
/// The registry shares one provider snapshot across every resolution of this
/// invocation, refreshed when it is older than `connecting_stale_secs`. The
/// snapshot lives here, in the CLI layer: a registry built from
/// [`OverlayConfig`] alone (the daemon, the SDK) has none and observes every
/// provider read.
#[derive(Debug, Clone)]
struct CachedOverlay {
    config: OverlayConfig,
    registry: OverlayRegistry,
}

fn cache() -> &'static Mutex<BTreeMap<PathBuf, CachedOverlay>> {
    static CACHE: OnceLock<Mutex<BTreeMap<PathBuf, CachedOverlay>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// The overlay configuration of `config_dir`, loaded once per process.
pub(crate) fn config_at(config_dir: &Path) -> Result<OverlayConfig, CliError> {
    Ok(overlay_at(config_dir)?.config)
}

/// The overlay registry of `config_dir`, built once per process.
pub(crate) fn registry_at(config_dir: &Path) -> Result<OverlayRegistry, CliError> {
    Ok(overlay_at(config_dir)?.registry)
}

fn overlay_at(config_dir: &Path) -> Result<CachedOverlay, CliError> {
    let mut cached = cache().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(entry) = cached.get(config_dir) {
        return Ok(entry.clone());
    }
    let config = OverlayConfig::load_from(config_dir)?;
    let shared = SharedStatus::new(config.connecting_stale());
    let registry = config.registry_sharing(&shared)?;
    let entry = CachedOverlay { config, registry };
    cached.insert(config_dir.to_path_buf(), entry.clone());
    Ok(entry)
}
