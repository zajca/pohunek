//! Per-invocation explicit host configuration.
//!
//! `hosts.toml` names the transport of a host the owner configured explicitly:
//! the overlay (today's behaviour) or SSH. The file is read once per invocation
//! and per config directory, like `overlays.toml`, so one `--host` lookup, a
//! session-name lookup and an `--all-hosts` fan-out share one parse instead of
//! one each.
//!
//! A local command never reads the file: `local`, an empty name and this
//! machine's own overlay name reach the local daemon without it, so a broken
//! configuration cannot break a local operation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use pohunek_client::{HostConfig, SshHost};

use crate::error::CliError;

fn cache() -> &'static Mutex<BTreeMap<PathBuf, HostConfig>> {
    static CACHE: OnceLock<Mutex<BTreeMap<PathBuf, HostConfig>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// The explicit host configuration of `config_dir`, loaded once per process.
///
/// # Errors
///
/// Returns the typed errors of [`HostConfig::load_from`].
pub(crate) fn config_at(config_dir: &Path) -> Result<HostConfig, CliError> {
    let mut cached = cache().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(config) = cached.get(config_dir) {
        return Ok(config.clone());
    }
    let config = HostConfig::load_from(config_dir).map_err(crate::client::map_client_error)?;
    cached.insert(config_dir.to_path_buf(), config.clone());
    Ok(config)
}

/// The SSH route of `host`, when the owner configured one.
///
/// This machine's own names never consult the file, and a machine whose config
/// directory cannot be resolved has no configured host.
///
/// # Errors
///
/// Returns the typed errors of [`config_at`] for a host that has to be looked
/// up.
pub(crate) fn ssh_route(host: &str) -> Result<Option<SshHost>, CliError> {
    if crate::target::is_local_host(host) {
        return Ok(None);
    }
    let Ok(config_dir) = crate::paths::Paths::config_dir_only() else {
        return Ok(None);
    };
    Ok(config_at(&config_dir)?.ssh(host).cloned())
}

/// Whether `host` is configured as an explicit SSH host.
///
/// A configuration that cannot be read answers `false`: the connection that
/// follows reports the configuration error itself.
pub(crate) fn is_ssh_host(host: &str) -> bool {
    ssh_route(host).is_ok_and(|route| route.is_some())
}
