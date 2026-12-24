//! A version directory with and without the programs of sandboxed sessions.

// Rust guideline compliant 2026-12-22

use pohunek_platform::paths::InstallLayout;

use super::error::Error;
use super::layout::tests::{stage_dir, write_fake};
use super::layout::{operator_release_for_test, publish, stage};

const HELPERS: [&str; 2] = ["pohunek-sandbox", "pohunek-sandbox-guest"];

#[tokio::test]
async fn the_sandbox_programs_are_installed_when_staged_and_belong_to_the_version() {
    let root = pohunek_test_support::tempdir().expect("fixture directory");
    let root = std::fs::canonicalize(root.path()).expect("a real path");
    let layout = InstallLayout::new(root.join("prefix")).expect("layout");

    // A release for a host without sandboxes stages none.
    let without = stage_dir(&root, "1.0.0");
    let staged = stage(&layout, &operator_release_for_test(&without), "1.0.0")
        .await
        .expect("stage without the programs");
    assert!(publish(&layout, &staged, "1.0.0").expect("publish"));
    let installed = layout.version_dir("1.0.0").expect("version directory");
    assert!(HELPERS.iter().all(|name| !installed.join(name).exists()));

    let with = stage_dir(&root, "2.0.0");
    for helper in HELPERS {
        write_fake(&with, helper, "2.0.0");
    }
    let staged = stage(&layout, &operator_release_for_test(&with), "2.0.0")
        .await
        .expect("stage with the programs");
    assert!(publish(&layout, &staged, "2.0.0").expect("publish"));
    let installed = layout.version_dir("2.0.0").expect("version directory");
    if cfg!(not(all(target_os = "linux", target_arch = "x86_64"))) {
        // Nothing runs them there, also when the release directory holds some.
        assert!(HELPERS.iter().all(|name| !installed.join(name).exists()));
        return;
    }
    assert!(HELPERS.iter().all(|name| installed.join(name).is_file()));

    // Each is probed like the other binaries.
    write_fake(&with, HELPERS[1], "1.9.0");
    let mismatched = stage(&layout, &operator_release_for_test(&with), "2.0.0").await;
    assert!(
        matches!(mismatched, Err(Error::VersionMismatch { .. })),
        "{:?}",
        mismatched.err()
    );

    // A published version is not the same release without one of them.
    std::fs::remove_file(with.join(HELPERS[1])).expect("remove a program");
    let staged = stage(&layout, &operator_release_for_test(&with), "2.0.0")
        .await
        .expect("stage without one program");
    let republished = publish(&layout, &staged, "2.0.0");
    assert!(
        matches!(republished, Err(Error::VersionConflict { .. })),
        "{republished:?}"
    );
}
