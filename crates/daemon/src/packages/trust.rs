//! Official-package trust: the host trust anchor, catalog verification and the
//! core and platform compatibility of a catalog entry.

// Rust guideline compliant 2026-10-13

use std::collections::BTreeSet;
use std::sync::Arc;

use package::catalog_state::CatalogState;
use package::{
    verify_catalog, verify_index, Authorization, IndexEntryRefusal, IndexScope, IndexVerifierState,
    KeyId, PackageDigest, RootKey, TrustAnchor, TrustAnchorError, VerifiedCatalog, VerifiedIndex,
};
use protocol::{PackageErrorKind, PackageIdentity, RuntimeId};
use semver::Version;
use tracing::warn;

use crate::catalog_anchor::IndexTrust;
#[cfg(feature = "test-util")]
use crate::test_hooks::TEST_CORE_VERSION_VARIABLE;

/// The root keys and revoked key ids the host trusts independently of any
/// catalog.
///
/// The inputs are kept so a fresh anchor can be built for every verification:
/// the key ids revoked by catalogs recorded earlier join the base revocations
/// each time. Two values are equal when they are the same anchor.
#[derive(Debug, Clone)]
pub struct HostTrustAnchor {
    inputs: Arc<AnchorInputs>,
}

#[derive(Debug)]
struct AnchorInputs {
    roots: Vec<RootKey>,
    revoked: BTreeSet<KeyId>,
    index: IndexTrust,
}

impl HostTrustAnchor {
    /// Builds an anchor from root keys and the key ids revoked so far.
    ///
    /// # Errors
    ///
    /// Returns the [`TrustAnchorError`] of [`TrustAnchor::new`] for no roots,
    /// too many roots or revoked ids, or a repeated root.
    pub fn new(roots: Vec<RootKey>, revoked: Vec<KeyId>) -> Result<Self, TrustAnchorError> {
        TrustAnchor::new(roots.clone(), revoked.clone())?;
        Ok(Self {
            inputs: Arc::new(AnchorInputs {
                roots,
                revoked: revoked.into_iter().collect(),
                index: IndexTrust::Absent,
            }),
        })
    }

    /// The anchor with `index` as its plugin index channel.
    #[must_use]
    pub fn with_index(self, index: IndexTrust) -> Self {
        Self {
            inputs: Arc::new(AnchorInputs {
                roots: self.inputs.roots.clone(),
                revoked: self.inputs.revoked.clone(),
                index,
            }),
        }
    }

    /// What the host trusts to authorize plugin index installs.
    #[must_use]
    pub fn index(&self) -> &IndexTrust {
        &self.inputs.index
    }

    /// The anchor with the base revocations plus `persisted`.
    fn anchor(&self, persisted: &BTreeSet<KeyId>) -> Result<TrustAnchor, TrustAnchorError> {
        let revoked = self
            .inputs
            .revoked
            .union(persisted)
            .cloned()
            .collect::<Vec<_>>();
        TrustAnchor::new(self.inputs.roots.clone(), revoked)
    }
}

impl PartialEq for HostTrustAnchor {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inputs, &other.inputs)
    }
}

impl Eq for HostTrustAnchor {}

/// Verifies a catalog document against the host anchor, the persisted
/// high-water mark and the persisted revoked key ids.
///
/// # Errors
///
/// Returns [`PackageErrorKind::Untrusted`] for a catalog that fails
/// verification and [`PackageErrorKind::RegistryFailed`] when the persisted
/// revocations no longer fit an anchor.
pub(super) fn verify_catalog_document(
    bytes: &[u8],
    anchor: &HostTrustAnchor,
    state: &CatalogState,
    now: u64,
) -> Result<VerifiedCatalog, PackageErrorKind> {
    let anchor = anchor.anchor(state.revoked_key_ids()).map_err(|error| {
        warn!(%error, "the catalog trust anchor cannot absorb the persisted revocations");
        PackageErrorKind::RegistryFailed
    })?;
    verify_catalog(bytes, &anchor, now, state.high_water()).map_err(|error| {
        warn!(%error, "a package catalog was refused");
        PackageErrorKind::Untrusted
    })
}

/// Verifies a plugin index document against the channel's `endorser`, the tier
/// the document belongs to (`scope`), the persisted marks and the key ids
/// revoked by the anchor, by catalogs recorded earlier and by indexes recorded
/// earlier.
///
/// `scope` is the tier of the document being verified. This host reads the
/// official tier only, so every caller names [`IndexScope::Official`]; a
/// document of the verified tier is refused rather than authorized.
///
/// # Errors
///
/// Returns [`PackageErrorKind::IndexRollback`] for an index below the
/// recorded sequence or revocation marks and [`PackageErrorKind::Untrusted`]
/// for any other index that fails verification.
pub(super) fn verify_index_document(
    bytes: &[u8],
    endorser: &RootKey,
    scope: IndexScope,
    anchor: &HostTrustAnchor,
    catalog_state: &CatalogState,
    state: &IndexVerifierState,
    now: u64,
) -> Result<VerifiedIndex, PackageErrorKind> {
    let base_revoked = verification_base_revoked(anchor, catalog_state);
    verify_index(bytes, endorser, scope, &base_revoked, state, now).map_err(|error| {
        warn!(%error, "a plugin index was refused");
        match error {
            package::IndexError::StaleSequence { .. }
            | package::IndexError::StaleRevocation { .. } => PackageErrorKind::IndexRollback,
            _ => PackageErrorKind::Untrusted,
        }
    })
}

/// Checks that the verified index lists the raw archive `digest`.
///
/// The archive is decompressed only after this check passes.
///
/// # Errors
///
/// Returns [`PackageErrorKind::Untrusted`] when no entry carries `digest`.
pub(super) fn require_indexed(
    index: &VerifiedIndex,
    digest: &PackageDigest,
) -> Result<(), PackageErrorKind> {
    if index.lists(digest) {
        Ok(())
    } else {
        warn!("a package archive was refused: the plugin index does not list its digest");
        Err(PackageErrorKind::Untrusted)
    }
}

/// Checks that the verified index authorizes the decoded package and that its
/// entry supports this core version and platform.
///
/// # Errors
///
/// Returns [`PackageErrorKind::RuntimeNotClaimable`] for a runtime id an index
/// never authorizes, [`PackageErrorKind::Incompatible`] when the entry does
/// not support `core` or `platform`, and [`PackageErrorKind::Untrusted`] for
/// every other refusal.
pub(super) fn authorize_indexed(
    index: &VerifiedIndex,
    identity: &PackageIdentity,
    runtime_id: &RuntimeId,
    digest: &PackageDigest,
    core: &Version,
    platform: &str,
) -> Result<(), PackageErrorKind> {
    index
        .authorize(
            &identity.id,
            runtime_id,
            &identity.version,
            digest,
            core,
            platform,
        )
        .map_err(|refusal| {
            warn!(%refusal, "a package was refused by the plugin index");
            match refusal {
                IndexEntryRefusal::RuntimeRefused => PackageErrorKind::RuntimeNotClaimable,
                IndexEntryRefusal::CoreRange
                | IndexEntryRefusal::CoreExcluded
                | IndexEntryRefusal::Platform => PackageErrorKind::Incompatible,
                _ => PackageErrorKind::Untrusted,
            }
        })
}

/// Checks that the verified index authorizes the decoded context package and
/// that its entry supports this core version and platform.
///
/// # Errors
///
/// Returns [`PackageErrorKind::Incompatible`] when the entry does not support
/// `core` or `platform`, and [`PackageErrorKind::Untrusted`] for every other
/// refusal, a runtime entry listing the digest included.
pub(super) fn authorize_indexed_context(
    index: &VerifiedIndex,
    identity: &PackageIdentity,
    digest: &PackageDigest,
    core: &Version,
    platform: &str,
) -> Result<(), PackageErrorKind> {
    index
        .authorize_context(&identity.id, &identity.version, digest, core, platform)
        .map_err(|refusal| {
            warn!(%refusal, "a context package was refused by the plugin index");
            match refusal {
                IndexEntryRefusal::CoreRange
                | IndexEntryRefusal::CoreExcluded
                | IndexEntryRefusal::Platform => PackageErrorKind::Incompatible,
                _ => PackageErrorKind::Untrusted,
            }
        })
}

/// Checks that the verified catalog lists the raw archive `digest` and does
/// not revoke it.
///
/// The archive is decompressed only after this check passes. The package and
/// runtime ids come from the descriptor inside the archive, so
/// [`authorize_official`] completes the decision after decoding.
///
/// # Errors
///
/// Returns [`PackageErrorKind::Untrusted`] when no entry carries `digest` or
/// the catalog revokes it.
pub(super) fn require_listed(
    catalog: &VerifiedCatalog,
    digest: &PackageDigest,
) -> Result<(), PackageErrorKind> {
    let listed = !catalog.is_digest_revoked(digest)
        && catalog
            .entries()
            .iter()
            .any(|entry| entry.digest() == digest);
    if listed {
        Ok(())
    } else {
        Err(PackageErrorKind::Untrusted)
    }
}

/// Checks that the verified catalog authorizes the package as official and
/// that its entry supports this core version and platform.
///
/// # Errors
///
/// Returns [`PackageErrorKind::Untrusted`] when no entry binds the package id,
/// runtime id and digest, and [`PackageErrorKind::Incompatible`] when the
/// entry does not support `core` or `platform`.
pub(super) fn authorize_official(
    catalog: &VerifiedCatalog,
    identity: &PackageIdentity,
    runtime_id: &RuntimeId,
    digest: &PackageDigest,
    core: &Version,
    platform: &str,
) -> Result<(), PackageErrorKind> {
    if catalog.authorize(&identity.id, runtime_id, digest) != Authorization::Official {
        return Err(PackageErrorKind::Untrusted);
    }
    let entry = catalog
        .entries()
        .iter()
        .find(|entry| {
            entry.digest() == digest
                && entry.package_id() == &identity.id
                && entry.runtime_id() == runtime_id
        })
        .ok_or(PackageErrorKind::Untrusted)?;
    if entry.version() != &identity.version {
        return Err(PackageErrorKind::Untrusted);
    }
    if entry.supports_core(core) && entry.supports_platform(platform) {
        Ok(())
    } else {
        Err(PackageErrorKind::Incompatible)
    }
}

/// The platform name of this host in the catalog's target-triple style, such
/// as `x86_64-unknown-linux-gnu`.
///
/// # Errors
///
/// Returns [`PackageErrorKind::Incompatible`] on a platform the catalog does
/// not name.
pub(crate) fn host_platform() -> Result<String, PackageErrorKind> {
    package::host_platform().ok_or(PackageErrorKind::Incompatible)
}

/// The core version this daemon matches catalog and index entry ranges
/// against: the `test-util` override when one is set, else this build's
/// release triple.
///
/// # Errors
///
/// Returns [`PackageErrorKind::RegistryFailed`] when the version is not
/// valid semver, which a build defect (or a malformed test override the
/// startup validation should have refused) would cause.
pub(crate) fn core_version() -> Result<Version, PackageErrorKind> {
    #[cfg(feature = "test-util")]
    if let Ok(override_version) = std::env::var(TEST_CORE_VERSION_VARIABLE) {
        return Version::parse(&override_version).map_err(|error| {
            warn!(%error, "the test core version override is not valid semver");
            PackageErrorKind::RegistryFailed
        });
    }
    Version::parse(env!("CARGO_PKG_VERSION")).map_err(|error| {
        warn!(%error, "the daemon version is not valid semver");
        PackageErrorKind::RegistryFailed
    })
}

/// Maps an `IndexError` to the `plugin.index.apply` error kind.
pub(crate) fn index_apply_kind(error: &package::IndexError) -> PackageErrorKind {
    use package::IndexError as E;
    match error {
        E::Expired => PackageErrorKind::IndexExpired,
        E::StaleSequence { .. } | E::StaleRevocation { .. } => PackageErrorKind::IndexRollback,
        _ => PackageErrorKind::IndexInvalid,
    }
}

/// Shared verification inputs: anchor revoked keys union catalog-state
/// revoked keys. Apply, install and doctor verify through this one source.
pub(crate) fn verification_base_revoked(
    anchor: &HostTrustAnchor,
    catalog_state: &CatalogState,
) -> BTreeSet<KeyId> {
    anchor
        .inputs
        .revoked
        .union(catalog_state.revoked_key_ids())
        .cloned()
        .collect()
}

/// Verifies a staged index for `plugin.index.apply`, mapping failures to the
/// new codes. Callers compare the returned sequence against the persisted
/// marks before storing (`record_index` silently returns current on a
/// below-mark document).
pub(super) fn verify_index_for_apply(
    bytes: &[u8],
    endorser: &RootKey,
    scope: IndexScope,
    anchor: &HostTrustAnchor,
    catalog_state: &CatalogState,
    state: &IndexVerifierState,
    now: u64,
) -> Result<VerifiedIndex, PackageErrorKind> {
    let base_revoked = verification_base_revoked(anchor, catalog_state);
    verify_index(bytes, endorser, scope, &base_revoked, state, now)
        .map_err(|error| index_apply_kind(&error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_anchor_without_roots_is_refused() {
        assert_eq!(
            HostTrustAnchor::new(Vec::new(), Vec::new()).expect_err("no roots"),
            TrustAnchorError::NoRoots
        );
    }
}
