//! The `plugin_index` doctor check over a revoked selected version through
//! the plugin index (issue #2862).
//!
//! When the index admits only a lower version for this host, doctor names
//! installing that version and selecting it, because `plugin update` refuses
//! a downgrade; when it admits a version at or above the selected one,
//! doctor keeps the `plugin update` hint. The rig, signing keys and loopback
//! server are the ones of [`super::plugin_index_install`]; this file only
//! adds the scenarios.

// Rust guideline compliant 2026-12-12

#![cfg(unix)]

use super::plugin_index_install::{Rig, PACKAGE_ID};

/// When the index admits only a lower version for this host, doctor names
/// installing that version and selecting it, because `plugin update` refuses
/// a downgrade; the named sequence must succeed on the same state.
#[tokio::test]
async fn a_revoked_version_with_only_a_lower_admitted_installs_and_selects_it() {
    let rig = Rig::start().await;
    rig.publish(&[rig.listing("0.2.0")]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.2.0"]);
    // De-admit 0.2.0; the index now admits only the lower 0.1.0 for this host.
    rig.publish(&[rig.listing("0.1.0")]);
    rig.refresh().await;

    let (code, status, detail) = rig.doctor_index().await;

    assert_eq!(status, "fail", "{detail}");
    assert!(
        detail.contains("the index admits only 0.1.0 for this host"),
        "{detail}"
    );
    assert!(detail.contains("does not downgrade"), "{detail}");
    assert!(
        detail.contains(&format!("pohunek plugin install {PACKAGE_ID}@0.1.0 --yes")),
        "{detail}"
    );
    assert!(
        detail.contains(&format!(
            "pohunek plugin select {PACKAGE_ID} --version 0.1.0"
        )),
        "{detail}"
    );
    assert_ne!(code, 0, "a failed check fails doctor");

    // The named sequence is accepted: install leaves 0.2.0 selected, then
    // select moves the selection to the admitted lower version.
    let (code, document) = rig
        .install(&format!("{PACKAGE_ID}@0.1.0"), &["--yes"])
        .await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.2.0"]);
    let (code, document) = rig
        .install
        .json(&["plugin", "select", PACKAGE_ID, "--version", "0.1.0"])
        .await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.1.0"]);
    let (code, status, detail) = rig.doctor_index().await;
    assert_eq!(status, "ok", "{detail}");
    assert_eq!(code, 0, "{detail}");
}

/// When the index admits a higher version, doctor keeps the `plugin update`
/// hint for the revoked selected version.
#[tokio::test]
async fn a_revoked_version_with_a_higher_admitted_keeps_the_update_hint() {
    let rig = Rig::start().await;
    rig.publish(&[rig.listing("0.1.0")]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    // De-admit 0.1.0; the index now admits only the higher 0.2.0 for this host.
    rig.publish(&[rig.listing("0.2.0")]);
    rig.refresh().await;

    let (code, status, detail) = rig.doctor_index().await;

    assert_eq!(status, "fail", "{detail}");
    assert!(
        detail.contains(&format!("run `pohunek plugin update {PACKAGE_ID}`")),
        "{detail}"
    );
    assert!(!detail.contains("plugin install"), "{detail}");
    assert!(!detail.contains("plugin select"), "{detail}");
    assert_ne!(code, 0, "a failed check fails doctor");
}
