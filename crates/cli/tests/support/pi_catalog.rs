//! Installs the official Pi package through a signed runtime catalog.
//!
//! Every user-facing path installs the official runtime from a release by
//! naming the release's `runtime/runtime-catalog.json`, so the real-Pi fixture
//! authorizes the archive the same way. Only `--sha256` and `plugin link` are
//! local trust, and those refuse the official namespace.

use std::fs;
use std::path::Path;

use ed25519_dalek::SigningKey;
use package::{CatalogEntry, PackageDigest};
use pohunek_daemon::catalog_anchor::CatalogTrust;
use pohunek_daemon::session::HostTrustAnchor;
use pohunek_test_support::catalog::{
    attestations_for, catalog_of, host_platform, root_of, signed, ANY_CORE, RUNTIME_API,
    WINDOW_END, WINDOW_START,
};
use protocol::{BindingProvenance, PackageId, PackageVersion, RuntimeId};

use super::plugin_harness::{path_str, Harness};

/// A catalog trust anchor for `key`, whose signed catalog the fixture writes.
pub(crate) fn trust(key: &SigningKey) -> CatalogTrust {
    let root = root_of(key, WINDOW_START, WINDOW_END);
    let anchor = HostTrustAnchor::new(vec![root], Vec::new()).expect("the test trust anchor");
    CatalogTrust::Loaded(anchor)
}

/// Package id and version the descriptor declares, read from the built
/// archive.
fn package_identity() -> (PackageId, PackageVersion) {
    let definition = super::installed_definition();
    match &definition.binding().provenance {
        BindingProvenance::Package { package, .. } => (package.id.clone(), package.version.clone()),
        BindingProvenance::Builtin { .. } => {
            panic!("the package descriptor binds a package identity")
        }
    }
}

/// Installs the package through a signed catalog, the way a host with the
/// release's catalog trust anchor installs the official package.
pub(crate) async fn install(
    harness: &Harness,
    archive: &Path,
    digest: &PackageDigest,
    key: &SigningKey,
) {
    let (package_id, version) = package_identity();
    let platform = host_platform();
    let entry = CatalogEntry {
        package_id,
        runtime_id: RuntimeId::parse("pi").expect("the pi runtime id"),
        version,
        digest: digest.clone(),
        runtime_api: RUNTIME_API,
        platforms: vec![platform.clone()],
        attestations: attestations_for(&[platform]),
        core: ANY_CORE.to_owned(),
    };
    let catalog = harness.env.root().join("runtime-catalog.json");
    fs::write(
        &catalog,
        signed(key, catalog_of(1, WINDOW_END, vec![entry])),
    )
    .expect("write the runtime catalog");
    let (code, installed) = harness
        .json(&[
            "plugin",
            "install",
            path_str(archive),
            "--catalog",
            path_str(&catalog),
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "{installed}");
    assert_eq!(installed["ok"]["status"], "installed", "{installed}");
    assert_eq!(
        installed["ok"]["package"]["origin"], "official",
        "the release catalog authorizes the official package: {installed}"
    );
}
