//! Installing from a directory that holds sandbox programs, as a build directory
//! of the workspace does.

// Rust guideline compliant 2026-12-23

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use pohunek_cli::service::{layout, VERSION};
use pohunek_platform::paths::InstallLayout;

const SHIPS_HELPERS: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));
const HELPER: &str = "pohunek-sandbox-guest";

/// A program that answers `--version` as `name` of `version`.
fn program(directory: &Path, name: &str, version: &str) {
    let path = directory.join(name);
    std::fs::write(&path, format!("#!/bin/sh\necho '{name} {version}'\n")).expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("make it runnable");
}

/// A helper is installed where releases ship them, and one of another version
/// is refused there by name with the command that builds it. Elsewhere it is
/// left alone.
#[tokio::test]
async fn a_stray_helper_stops_no_install_it_is_not_part_of() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let root = directory.path().canonicalize().expect("a real path");
    let from = root.join("build");
    std::fs::create_dir(&from).expect("create the build directory");
    for binary in layout::BINARIES {
        program(&from, binary, VERSION);
    }
    let prefix = InstallLayout::new(root.join("prefix")).expect("a layout");

    program(&from, HELPER, "0.0.0");
    let source = layout::operator_release(&prefix, &from).expect("a source");
    let staged = layout::stage(&prefix, &source, VERSION).await;
    if SHIPS_HELPERS {
        let refused = staged.expect_err("a stale helper");
        let said = refused.to_string();
        assert!(
            said.contains(&from.join(HELPER).display().to_string()),
            "{said}"
        );
        let remedy = refused.hint().expect("a remedy");
        assert!(remedy.contains("cargo build"), "{remedy}");
    } else {
        let staged = staged.expect("the helper is not installed here");
        assert!(!staged.path().join(HELPER).exists());
    }

    program(&from, HELPER, VERSION);
    let source = layout::operator_release(&prefix, &from).expect("a source");
    let staged = layout::stage(&prefix, &source, VERSION)
        .await
        .expect("a matching helper");
    assert_eq!(staged.path().join(HELPER).exists(), SHIPS_HELPERS);
}
