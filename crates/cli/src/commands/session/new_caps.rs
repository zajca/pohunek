//! The capability gate of `session new`.
//!
//! A daemon that predates a behavior would start the session in the checkout
//! root or the project checkout, or drop the option silently. The gate asks
//! the daemon for its capability flags before the request is sent, so an
//! unsupported option is refused instead of ignored.

// Rust guideline compliant 2026-12-25

use super::NewArgs;
use crate::client::Client;
use crate::error::CliError;

/// Refuses a `session new` the host's daemon predates the behavior of.
///
/// Only the capability flags are needed, so the daemon is asked to skip its
/// runtime inventory.
pub(super) async fn check(
    client: &mut Client,
    host: &str,
    cwd_requested: bool,
    args: &NewArgs,
) -> Result<(), CliError> {
    if !(cwd_requested
        || args.sandbox
        || args.from_remote
        || args.input_ack_timeout_ms.is_some()
        || args
            .meta
            .iter()
            .any(|(key, _)| key == protocol::ATTENTION_CHILDREN_METADATA_KEY))
    {
        return Ok(());
    }
    let capabilities = client
        .host_inspect_with(protocol::HostInspectParams {
            skip_runtime_probes: Some(true),
        })
        .await?;
    if cwd_requested && !capabilities.session_new_cwd_supported {
        return Err(CliError::SessionNewCwdUnsupported {
            host: host.to_owned(),
            daemon_version: capabilities.daemon_version,
        });
    }
    if args.sandbox && !capabilities.session_new_sandbox_supported {
        return Err(CliError::Protocol(
            protocol::ProtocolError::session_new_sandbox_unsupported(Some(host)),
        ));
    }
    if args.from_remote && !capabilities.session_new_branch_source_supported {
        return Err(CliError::SessionNewBranchSourceUnsupported {
            host: host.to_owned(),
            daemon_version: capabilities.daemon_version,
        });
    }
    if args.input_ack_timeout_ms.is_some() && !capabilities.session_new_input_ack_supported {
        return Err(CliError::SessionNewInputAckUnsupported {
            host: host.to_owned(),
            daemon_version: capabilities.daemon_version,
        });
    }
    if args
        .meta
        .iter()
        .any(|(key, _)| key == protocol::ATTENTION_CHILDREN_METADATA_KEY)
        && !capabilities.session_attention_isolation_supported
    {
        return Err(CliError::SessionAttentionIsolationUnsupported {
            host: host.to_owned(),
            daemon_version: capabilities.daemon_version,
        });
    }
    Ok(())
}
