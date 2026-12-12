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

use tracing::warn;

use super::trust::{core_version, host_platform, verify_index_for_apply};
use super::{unix_now, PackageService};
use crate::catalog_anchor::{CatalogTrust, IndexTrust};
use package::{IndexScope, INDEX_SCHEMA_VERSION_2};
use protocol::{
    AssistantListing, AssistantListingUnavailable, PackageErrorKind, PackageId,
    ASSISTANT_CONTEXT_PACKAGE_ID,
};

/// The version of the assistant context package the verified stored index
/// lists for this daemon, or why none could be listed.
///
/// Core matching uses the release triple of this daemon's version: a
/// prerelease build (`0.0.0-test` in test hosts) would match no release
/// range, including `>=0.0.0`, so the range question is asked about the
/// triple. Missing trust anchor or index channel, an unreadable stored
/// document and any verification failure other than expiry all report
/// `unverified`: in each case the daemon cannot vouch for a listing. A
/// verified index that lists no assistant entry at all reports
/// `not_listed`; one that lists entries no core range admits reports
/// `not_listed_for_core`.
#[must_use]
pub(crate) fn assistant_listing(packages: &PackageService) -> AssistantListing {
    match listing(packages) {
        Ok(version) => AssistantListing::Version { version },
        Err(cause) => AssistantListing::Unavailable { unavailable: cause },
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one linear read of the stored index: splitting would scatter the single cause mapping"
)]
fn listing(packages: &PackageService) -> Result<String, AssistantListingUnavailable> {
    use AssistantListingUnavailable as Cause;
    let context = match packages.authority.context() {
        Ok(context) => context,
        Err(kind) => {
            warn!(
                event = "assistant.listing_unverified",
                kind = kind.code(),
                "no package context for the assistant listing"
            );
            return Err(Cause::NoStoredIndex);
        }
    };
    let CatalogTrust::Loaded(anchor) = &context.trust else {
        warn!(
            event = "assistant.listing_unverified",
            "no catalog trust anchor for the assistant listing"
        );
        return Err(Cause::Unverified);
    };
    let IndexTrust::Loaded(endorser) = anchor.index() else {
        warn!(
            event = "assistant.listing_unverified",
            "no index endorser for the assistant listing"
        );
        return Err(Cause::Unverified);
    };
    let registry = context.store.registry();
    let stored = match registry.stored_index(INDEX_SCHEMA_VERSION_2) {
        Ok(Some(stored)) => stored,
        Ok(None) => {
            warn!(
                event = "assistant.listing_unverified",
                "no stored index for the assistant listing"
            );
            return Err(Cause::NoStoredIndex);
        }
        Err(error) => {
            warn!(%error, event = "assistant.listing_unverified", "the stored index could not be read for the assistant listing");
            return Err(Cause::Unverified);
        }
    };
    let catalog_state = registry
        .catalog_state()
        .map_err(|error| {
            warn!(%error, event = "assistant.listing_unverified", "the catalog state could not be read for the assistant listing");
            Cause::Unverified
        })?;
    let index_state = registry.index_state().map_err(|error| {
        warn!(%error, event = "assistant.listing_unverified", "the index state could not be read for the assistant listing");
        Cause::Unverified
    })?;
    let parsed = core_version().map_err(|kind| {
        warn!(
            event = "assistant.listing_unverified",
            kind = kind.code(),
            "the core version could not be determined for the assistant listing"
        );
        Cause::Unverified
    })?;
    let core = semver::Version::new(parsed.major, parsed.minor, parsed.patch);
    let platform = host_platform().map_err(|kind| {
        warn!(
            event = "assistant.listing_unverified",
            kind = kind.code(),
            "the host platform could not be determined for the assistant listing"
        );
        Cause::Unverified
    })?;
    let now = unix_now().map_err(|kind| {
        warn!(
            event = "assistant.listing_unverified",
            kind = kind.code(),
            "the current time could not be read for the assistant listing"
        );
        Cause::Unverified
    })?;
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
        PackageErrorKind::IndexExpired => {
            warn!(
                event = "assistant.listing_unverified",
                kind = PackageErrorKind::IndexExpired.code(),
                "the stored index has expired for the assistant listing"
            );
            Cause::Expired
        }
        other => {
            warn!(
                event = "assistant.listing_unverified",
                kind = other.code(),
                "the stored index did not verify for the assistant listing"
            );
            Cause::Unverified
        }
    })?;
    let id = PackageId::parse(ASSISTANT_CONTEXT_PACKAGE_ID).map_err(|error| {
        warn!(%error, event = "assistant.listing_unverified", "the assistant package id could not be parsed for the assistant listing");
        Cause::Unverified
    })?;
    let entry =
        package::select(verified.entries(), &id, None, &core, &platform).map_err(|error| {
            match error {
                package::SelectError::CoreUnsupported | package::SelectError::VersionNotFound => {
                    Cause::NotListedForCore
                }
                package::SelectError::PlatformUnsupported => Cause::NotListedForPlatform,
                package::SelectError::NotFound => Cause::NotListed,
            }
        })?;
    Ok(entry.version.to_string())
}
