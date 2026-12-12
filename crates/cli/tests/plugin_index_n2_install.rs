//! The N2 generation-selection scenarios of `pohunek plugin install`
//! through the plugin index (issue #2853, ruling R3).
//!
//! Over a fixture index whose entries each floor at their own core minor,
//! the CLI acting as an older, current or newer core (through the
//! `POHUNEK_TEST_CORE_VERSION` test hook) selects the highest generation
//! its core admits. The rig, signing keys and loopback server are the ones
//! of [`super::plugin_index_install`]; this file only adds the scenarios.

// Rust guideline compliant 2026-12-12

#![cfg(unix)]

use super::plugin_index_install::{err_code, Rig, PACKAGE_ID};

#[tokio::test]
async fn n2_install_selects_the_highest_generation_the_core_admits() {
    // N2 (issue #2853 PR B, ruling R3): selection over a fixture index whose
    // assistant generations each floor at their own core minor, proven
    // through the supported CLI install boundary: a host acting as core
    // 0.46.1 (pinned through the test hook, so the scenario keeps its
    // meaning at every release bump) admits the 0.46.2 generation (floored
    // at core 0.46.0) but not the 0.47.0 generation (floored at core
    // 0.47.0), so an unpinned install takes 0.46.2, a pin of 0.44.1
    // (admitted: its floor is core 0.44.0) installs that generation, and a
    // pin of 0.47.0 reports the version-not-listed error without
    // installing anything.
    let rig = Rig::start_with_core(Some("0.46.1")).await;
    let mut gen44 = rig.listing("0.44.1");
    gen44.core = ">=0.44.0, <1.0.0";
    let mut gen45 = rig.listing("0.45.0");
    gen45.core = ">=0.45.0, <1.0.0";
    let mut gen46 = rig.listing("0.46.2");
    gen46.core = ">=0.46.0, <1.0.0";
    let mut gen47 = rig.listing("0.47.0");
    gen47.core = ">=0.47.0, <1.0.0";
    rig.publish(&[gen44, gen45, gen46, gen47]);
    rig.clear_stored();

    let (code, document) = rig.install_as_core(PACKAGE_ID, &["--yes"], "0.46.1").await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, vec!["0.46.2".to_owned()]);

    let (code, document) = rig
        .install_as_core(&format!("{PACKAGE_ID}@0.44.1"), &["--yes"], "0.46.1")
        .await;
    assert_eq!(code, 0, "{document}");
    let installed: Vec<String> = rig
        .install
        .packages()
        .await
        .iter()
        .map(|package| {
            package["package"]["version"]
                .as_str()
                .expect("version")
                .to_owned()
        })
        .collect();
    assert!(installed.iter().any(|v| v == "0.44.1"), "{installed:?}");
    assert_eq!(rig.selected_versions().await, vec!["0.46.2".to_owned()]);

    let (code, document) = rig
        .install_as_core(&format!("{PACKAGE_ID}@0.47.0"), &["--yes"], "0.46.1")
        .await;
    assert_eq!(code, 1, "{document}");
    assert_eq!(err_code(&document), "plugin_index_version_not_found");
    assert_eq!(rig.selected_versions().await, vec!["0.46.2".to_owned()]);
}

#[tokio::test]
async fn n2_install_as_an_older_host_selects_its_own_generation() {
    // N2's older-host leg (issue #2853 PR B, ruling R3): over a fixture
    // index whose generations each floor at their own core minor, a CLI
    // acting as core 0.44.3 admits only the 0.44.1 generation, so an
    // unpinned install takes 0.44.1; a pin of 0.46.2, whose generation
    // floors at core 0.46.0 above this host, reports the
    // version-not-listed error without installing anything new.
    let rig = Rig::start_with_core(Some("0.44.3")).await;
    let mut gen44 = rig.listing("0.44.1");
    gen44.core = ">=0.44.0, <1.0.0";
    let mut gen45 = rig.listing("0.45.0");
    gen45.core = ">=0.45.0, <1.0.0";
    let mut gen46 = rig.listing("0.46.2");
    gen46.core = ">=0.46.0, <1.0.0";
    rig.publish(&[gen44, gen45, gen46]);
    rig.clear_stored();

    let (code, document) = rig.install_as_core(PACKAGE_ID, &["--yes"], "0.44.3").await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, vec!["0.44.1".to_owned()]);

    let (code, document) = rig
        .install_as_core(&format!("{PACKAGE_ID}@0.46.2"), &["--yes"], "0.44.3")
        .await;
    assert_eq!(code, 1, "{document}");
    assert_eq!(err_code(&document), "plugin_index_version_not_found");
    assert_eq!(rig.selected_versions().await, vec!["0.44.1".to_owned()]);
}

#[tokio::test]
async fn n2_install_as_a_newer_host_without_a_build_selects_the_latest_generation() {
    // N2's newer-host-without-a-build leg (issue #2853 PR B, ruling R3):
    // over the generation fixture {0.44.1 [>=0.44.0,<1.0.0], 0.45.0
    // [>=0.45.0,<1.0.0], 0.46.2 [>=0.46.0,<1.0.0]}, a CLI acting as core
    // 0.48.0 admits every generation, but no build floors at 0.48, so an
    // unpinned install takes the newest admitted generation, 0.46.2.
    let rig = Rig::start_with_core(Some("0.48.0")).await;
    let mut gen44 = rig.listing("0.44.1");
    gen44.core = ">=0.44.0, <1.0.0";
    let mut gen45 = rig.listing("0.45.0");
    gen45.core = ">=0.45.0, <1.0.0";
    let mut gen46 = rig.listing("0.46.2");
    gen46.core = ">=0.46.0, <1.0.0";
    rig.publish(&[gen44, gen45, gen46]);
    rig.clear_stored();

    let (code, document) = rig.install_as_core(PACKAGE_ID, &["--yes"], "0.48.0").await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, vec!["0.46.2".to_owned()]);
}
