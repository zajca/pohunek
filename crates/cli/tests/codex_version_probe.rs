//! The version probe the official Codex runtime package declares: the supported
//! range against the compatibility lock, and what the probe reads from a banner
//! (releases, build-channel pre-releases, and everything it must not read).

// Rust guideline compliant 2026-12-04

#![cfg(unix)]

use pohunek_daemon::agent::host::HandlerId;
use pohunek_daemon::agent::host::ProbeVersion;

use super::codex_package::{installed_definition, locked_release, read_lock, PACKAGE_ID};

#[test]
fn the_supported_range_equals_the_compatibility_lock() {
    let definition = installed_definition();
    let policy = definition
        .version_probe_policy()
        .expect("the descriptor declares a version probe");
    assert_eq!(
        definition.version_probe_parser().map(HandlerId::as_str),
        Some("semver-prerelease-line-v1")
    );
    assert!(policy.has_line_template());
    assert!(
        policy.reads_prereleases(),
        "the bundled CLI reports build channels"
    );
    assert_eq!(policy.args(), ["--version"]);

    let lock = read_lock();
    assert_eq!(lock["package"], PACKAGE_ID);
    assert_eq!(lock["runtime"], definition.runtime_id().as_str());
    assert_eq!(lock["supported"]["min"], policy.min().to_string());
    assert_eq!(
        lock["supported"]["below"],
        policy
            .below()
            .expect("the official runtime bounds its range")
            .to_string()
    );

    let release =
        ProbeVersion::parse(&locked_release()).expect("the locked release is MAJOR.MINOR.PATCH");
    assert!(
        policy.supports(&release),
        "the locked release lies in the supported range"
    );
    assert!(
        !policy.supports(
            &policy
                .below()
                .expect("the official runtime bounds its range")
        ),
        "the first release above the range is unsupported"
    );
    let next_major = policy
        .min()
        .to_string()
        .split('.')
        .next()
        .and_then(|major| major.parse::<u64>().ok())
        .expect("the minimum's major release")
        + 1;
    assert_eq!(
        policy
            .below()
            .expect("the official runtime bounds its range")
            .to_string(),
        format!("{next_major}.0.0"),
        "the range runs from the verified minimum to the next major release"
    );
}

#[test]
fn the_version_probe_reads_the_codex_banner_and_nothing_else() {
    let definition = installed_definition();
    let policy = definition.version_probe_policy().expect("a version probe");
    let supported = |output: &str| {
        policy
            .read_output(output)
            .map(|version| policy.supports(&version))
    };

    // The banner `codex --version` prints on stdout (stderr carries warnings
    // the probe does not read).
    assert_eq!(supported("codex-cli 0.164.0\n"), Some(true));
    assert_eq!(supported("codex-cli 0.164.9"), Some(true));
    assert_eq!(
        supported("codex-cli 0.163.9"),
        Some(false),
        "below the range"
    );
    assert_eq!(
        supported("codex-cli 0.165.0"),
        Some(true),
        "a later 0.x release is inside the range"
    );
    assert_eq!(supported("codex-cli 0.166.1"), Some(true));
    assert_eq!(
        supported("codex-cli 0.171.0-alpha.13.2"),
        Some(true),
        "a pre-release of a later release is inside the range"
    );
    assert_eq!(
        supported("codex-cli 1.0.0"),
        Some(false),
        "the next major is outside the range"
    );
    assert_eq!(
        supported("codex-cli 0.164.0-alpha.1"),
        Some(false),
        "a pre-release sorts before the release it leads to, so it is below the minimum"
    );
    assert_eq!(
        supported("codex-cli 1.0.0-alpha.1"),
        Some(false),
        "a pre-release of the first unsupported release is outside the range"
    );

    for unreadable in [
        "",
        "0.164.0",
        "codex 0.164.0",
        "codex-cli 0.164.0-",
        "codex-cli 0.164.0-01",
        "codex-cli 0.164",
        "codex-cli v0.164.0",
        "Codex CLI 0.164.0",
        "WARNING: proceeding\ncodex-cli 0.164.0",
    ] {
        assert_eq!(supported(unreadable), None, "{unreadable:?}");
    }
}
