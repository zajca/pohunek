//! `pohunek health` (alias `status`) — query a daemon over the control plane.
//!
//! Connects to the daemon for the effective host (local Unix socket or a remote
//! `NetBird` TCP connection), issues `daemon.health`, and prints the daemon and
//! protocol versions as a table or, with `--json`, the raw payload (see
//! `docs/plan-phase-1.md` "CLI Grammar": `--json` on `status`).

use protocol::method;

use crate::client::Client;
use crate::commands::render_json;
use crate::error::CliError;
use crate::paths::Paths;

/// Fetch the daemon's health from the daemon for `host` without printing it.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, the host cannot be
/// resolved, or the daemon returns an error.
pub(crate) async fn fetch(
    host: &str,
    paths: &Paths,
) -> Result<protocol::DaemonHealthResult, CliError> {
    let mut client = Client::connect_read(host, paths).await?;
    client.call::<method::DaemonHealth>(()).await
}

/// Fetch the health of the local daemon with a custom response timeout.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable or returns an error.
pub(crate) async fn fetch_local_with_request_timeout(
    paths: &Paths,
    request_timeout: std::time::Duration,
) -> Result<protocol::DaemonHealthResult, CliError> {
    let mut client =
        Client::connect_with_request_timeout(crate::target::LOCAL_HOST, paths, request_timeout)
            .await?;
    client.call::<method::DaemonHealth>(()).await
}

/// Run `health`/`status` against the daemon for `host`.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, the host cannot be
/// resolved, or the daemon returns an error.
pub(crate) async fn run(host: &str, paths: &Paths, json: bool) -> Result<(), CliError> {
    let result = fetch(host, paths).await?;

    if json {
        print!("{}", render_json(&result)?);
        return Ok(());
    }

    println!("FIELD             VALUE");
    println!("status            {}", result.status);
    println!("daemon_version    {}", result.daemon_version);
    println!("protocol_version  {}", result.protocol_version);

    Ok(())
}
