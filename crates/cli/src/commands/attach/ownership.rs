//! The role an attach asks for, and the role it holds.
//!
//! Three inputs decide the role of an attach, in this order: the operator's
//! command-line flag, the `attach_ownership` key in `attach.conf`, and the
//! daemon's `[attach] ownership` policy, which the daemon reports through
//! `host.inspect` as [`protocol::HostCapabilities::attach_default_ownership`].
//!
//! Only the first attach of a session may take the role. Every automatic
//! reconnect asks for `auto` instead, so a waking laptop never takes the
//! session back from a terminal that took it on purpose (#2911).

// Rust guideline compliant 2026-12-14

use crate::client::{Client, PinnedHost};
use crate::error::CliError;
use crate::paths::Paths;
use protocol::{AttachOwnership, HostInspectParams};

use super::config::AttachConfig;

/// Role the attached stream holds, as the menu dialog reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachRole {
    /// The stream owns the session's input and geometry.
    Owner,
    /// Another client owns them; this stream only watches the output.
    Viewer,
    /// The daemon reported no role, which a daemon that predates the field does.
    Unknown,
}

impl AttachRole {
    /// The role the daemon reported for the attached stream.
    pub(super) const fn from_owner(is_owner: Option<bool>) -> Self {
        match is_owner {
            Some(true) => Self::Owner,
            Some(false) => Self::Viewer,
            None => Self::Unknown,
        }
    }

    /// The label the dialog header shows, or `None` when no role is known.
    pub(super) const fn label(self) -> Option<&'static str> {
        match self {
            Self::Owner => Some("owner"),
            Self::Viewer => Some("viewer"),
            Self::Unknown => None,
        }
    }
}

/// What the daemon behind an attach reports about session roles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct AttachHostPolicy {
    /// The role the first attach of a session asks for when the operator names
    /// none, as `[attach] ownership` in the daemon's `service.toml` decides it.
    pub(super) default_ownership: Option<AttachOwnership>,
}

/// Reads the role policy of the daemon behind `host`.
///
/// A daemon that cannot be reached, or one that predates the field, reports
/// [`AttachHostPolicy::default`]: the attach then asks for no role, which the
/// daemon resolves as the historical `auto`.
pub(super) async fn load_host_policy(host: &PinnedHost, paths: &Paths) -> AttachHostPolicy {
    let Ok(mut client) = Client::connect_pinned(host, paths).await else {
        return AttachHostPolicy::default();
    };
    // `host.inspect` without the runtime inventory: the attach reads the
    // reported role only, and the inventory probes a live host.
    let Ok(capabilities) = client
        .host_inspect_with(HostInspectParams {
            skip_runtime_probes: Some(true),
        })
        .await
    else {
        return AttachHostPolicy::default();
    };
    AttachHostPolicy {
        default_ownership: capabilities.attach_default_ownership,
    }
}

/// The role the operator asked for on the command line.
///
/// The flags are mutually exclusive, so at most one role is named.
pub(super) const fn requested_ownership(take: bool, viewer: bool) -> Option<AttachOwnership> {
    if take {
        Some(AttachOwnership::Take)
    } else if viewer {
        Some(AttachOwnership::Viewer)
    } else {
        None
    }
}

/// The role the first attach of a session asks for.
///
/// A role the operator named, on the command line or in `attach.conf`, wins over
/// the host policy. Asking for no role leaves the decision to the daemon, which
/// resolves it as the historical `auto`.
/// The role the attach loop's first stream asks for, resolved once.
///
/// The flags win over the `attach_ownership` key in `attach.conf`, which wins
/// over the daemon's `[attach] ownership` policy reported by `host.inspect`.
/// Only the first stream asks for it, so an automatic reconnect cannot take a
/// role back (#2911).
pub(super) async fn resolve_attach_ownership(
    host: &PinnedHost,
    paths: &Paths,
    take: bool,
    viewer: bool,
    attach_config: &AttachConfig,
) -> Result<Option<AttachOwnership>, CliError> {
    Ok(first_attach_ownership(
        requested_ownership(take, viewer).or(attach_config.attach_ownership),
        load_host_policy(host, paths).await,
    ))
}

pub(super) fn first_attach_ownership(
    requested: Option<AttachOwnership>,
    policy: AttachHostPolicy,
) -> Option<AttachOwnership> {
    requested.or(policy.default_ownership)
}

/// The role an automatic reconnect asks for.
///
/// A reconnect repeats an explicit [`AttachOwnership::Viewer`], which claims
/// nothing, and asks for no role otherwise: an omitted role is the daemon's
/// [`AttachOwnership::Auto`], so a waking laptop never takes the session back
/// from the client that claimed it (#2911).
pub(super) const fn reconnect_ownership(first: Option<AttachOwnership>) -> Option<AttachOwnership> {
    match first {
        Some(AttachOwnership::Viewer) => Some(AttachOwnership::Viewer),
        _ => None,
    }
}

/// The role one stream of the attach loop asks for.
///
/// The first stream follows the role the attach resolved, and every later
/// stream is a reconnect, so it asks for [`reconnect_ownership`].
pub(super) const fn stream_ownership(
    first_attach: bool,
    requested: Option<AttachOwnership>,
) -> Option<AttachOwnership> {
    if first_attach {
        requested
    } else {
        reconnect_ownership(requested)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        first_attach_ownership, reconnect_ownership, requested_ownership, stream_ownership,
        AttachHostPolicy, AttachRole,
    };
    use protocol::AttachOwnership;

    /// The operator's flag wins over `attach.conf`, which wins over the host
    /// policy; with neither set, the attach asks for no role and the daemon
    /// resolves its historical `auto`. (#2911)
    #[test]
    fn the_first_attach_prefers_the_operator_then_the_file_then_the_policy() {
        let policy = AttachHostPolicy {
            default_ownership: Some(AttachOwnership::Take),
        };
        assert_eq!(
            first_attach_ownership(Some(AttachOwnership::Viewer), policy),
            Some(AttachOwnership::Viewer),
            "the flag wins over the policy"
        );
        assert_eq!(
            first_attach_ownership(None, policy),
            Some(AttachOwnership::Take),
            "without a flag or key the host policy decides"
        );
        assert_eq!(
            first_attach_ownership(None, AttachHostPolicy::default()),
            None,
            "a daemon without the field leaves the historical default"
        );
    }

    /// A reconnect repeats only a deliberate `viewer`; a `take` and a policy
    /// default both ask for no role, which the daemon resolves as `auto`, so a
    /// waking laptop never takes the role back from a terminal that claimed it.
    /// (#2911)
    #[test]
    fn a_reconnect_never_repeats_a_take() {
        assert_eq!(reconnect_ownership(Some(AttachOwnership::Take)), None);
        assert_eq!(reconnect_ownership(Some(AttachOwnership::Auto)), None);
        assert_eq!(reconnect_ownership(None), None);
        assert_eq!(
            reconnect_ownership(Some(AttachOwnership::Viewer)),
            Some(AttachOwnership::Viewer),
            "a viewer attach stays a viewer across a reconnect"
        );
    }

    /// The first stream asks for the resolved role and every later stream asks
    /// the reconnect role, which is how one attach loop stops taking the role
    /// back after an outage. (#2911)
    #[test]
    fn only_the_first_stream_follows_the_resolved_role() {
        let resolved = Some(AttachOwnership::Take);
        assert_eq!(stream_ownership(true, resolved), resolved);
        assert_eq!(
            stream_ownership(false, resolved),
            None,
            "a reconnect drops the take it started with and asks for no role"
        );
        assert_eq!(
            stream_ownership(false, Some(AttachOwnership::Viewer)),
            Some(AttachOwnership::Viewer)
        );
    }

    #[test]
    fn the_flags_name_at_most_one_role() {
        assert_eq!(
            requested_ownership(true, false),
            Some(AttachOwnership::Take)
        );
        assert_eq!(
            requested_ownership(false, true),
            Some(AttachOwnership::Viewer)
        );
        assert_eq!(requested_ownership(false, false), None);
    }

    #[test]
    fn the_dialog_labels_the_known_roles_only() {
        assert_eq!(AttachRole::from_owner(Some(true)).label(), Some("owner"));
        assert_eq!(AttachRole::from_owner(Some(false)).label(), Some("viewer"));
        assert_eq!(AttachRole::from_owner(None).label(), None);
    }
}
