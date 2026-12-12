//! The assistant listing a launch answers from: the version this daemon's
//! own verified stored schema 2 plugin index lists for the assistant
//! package on this daemon's core version and platform.
//!
//! The listing is read, never fetched: a launch opens no network connection.
//! Freshness is the signed document's `expires_at`, not an age heuristic;
//! an expired document reports the `expired` cause. Every failure to
//! produce a listing degrades to an `unavailable` cause instead of failing
//! the launch: the installed bundle still serves.

// Rust guideline compliant 2026-12-12

use super::trust::{host_platform, verify_index_for_apply};
use super::{unix_now, PackageService};
use crate::catalog_anchor::{CatalogTrust, IndexTrust};
use package::{IndexScope, INDEX_SCHEMA_VERSION_2};
use protocol::{
    AssistantListing, AssistantListingUnavailable, PackageId, ASSISTANT_CONTEXT_PACKAGE_ID,
};

/// The version of the assistant context package the verified stored index
/// lists for this daemon, or why none could be listed.
///
/// Core matching uses the release triple of this daemon's version: a
/// prerelease build (`0.0.0-test` in test hosts) would match no release
/// range, including `>=0.0.0`, so the range question is asked about the
/// triple. Missing trust anchor or index channel, an unreadable stored
/// document and any verification failure other than expiry all report
/// `unverified`: in each case the daemon cannot vouch for a listing.
#[must_use]
pub(crate) fn assistant_listing(packages: &PackageService) -> AssistantListing {
    match listing(packages) {
        Ok(version) => AssistantListing::Version { version },
        Err(cause) => AssistantListing::Unavailable { unavailable: cause },
    }
}

fn listing(packages: &PackageService) -> Result<String, AssistantListingUnavailable> {
    use AssistantListingUnavailable as Cause;
    let Ok(context) = packages.authority.context() else {
        return Err(Cause::NoStoredIndex);
    };
    let CatalogTrust::Loaded(anchor) = &context.trust else {
        return Err(Cause::Unverified);
    };
    let IndexTrust::Loaded(endorser) = anchor.index() else {
        return Err(Cause::Unverified);
    };
    let registry = context.store.registry();
    let stored = match registry.stored_index(INDEX_SCHEMA_VERSION_2) {
        Ok(Some(stored)) => stored,
        Ok(None) => return Err(Cause::NoStoredIndex),
        Err(_) => return Err(Cause::Unverified),
    };
    let catalog_state = registry
        .catalog_state()
        .map_err(|_error| Cause::Unverified)?;
    let index_state = registry.index_state().map_err(|_error| Cause::Unverified)?;
    let parsed =
        semver::Version::parse(env!("CARGO_PKG_VERSION")).map_err(|_error| Cause::Unverified)?;
    let core = semver::Version::new(parsed.major, parsed.minor, parsed.patch);
    let platform = host_platform().map_err(|_error| Cause::Unverified)?;
    let now = unix_now().map_err(|_error| Cause::Unverified)?;
    let verified = verify_index_for_apply(
        &stored.bytes,
        endorser.as_ref(),
        IndexScope::Official,
        anchor,
        &catalog_state,
        &index_state,
        now,
    )
    .map_err(|kind| match kind {
        protocol::PackageErrorKind::IndexExpired => Cause::Expired,
        _ => Cause::Unverified,
    })?;
    let id = PackageId::parse(ASSISTANT_CONTEXT_PACKAGE_ID).map_err(|_error| Cause::Unverified)?;
    let entry =
        package::select(verified.entries(), &id, None, &core, &platform).map_err(|error| {
            match error {
                package::SelectError::CoreUnsupported => Cause::NotListedForCore,
                package::SelectError::PlatformUnsupported => Cause::NotListedForPlatform,
                package::SelectError::NotFound | package::SelectError::VersionNotFound => {
                    Cause::NotListedForCore
                }
            }
        })?;
    Ok(entry.version.to_string())
}
