//! The `plugin_index` doctor check over a revoked selected version through
//! the plugin index (issues #2862 and #2866).
//!
//! When the index admits only a lower version for this host, doctor names
//! installing that version and selecting it, because `plugin update` refuses
//! a downgrade; when it admits a version at or above the selected one,
//! doctor names installing by id and selecting that version, because
//! `plugin update` takes an archive path, not a package id; when it admits
//! no version for this host, doctor names uninstalling the delisted one. The
//! rig, signing keys and loopback server are the ones of
//! [`super::plugin_index_install`]; this file only adds the scenarios.

// Rust guideline compliant 2026-12-12

#![cfg(unix)]

use package::{build_archive, read_archive, ArchiveEntry, Limits};
use pohunek_test_support::catalog::{host_platform, ANY_CORE};

use std::time::{SystemTime, UNIX_EPOCH};

use super::plugin_index_install::{
    assert_only_version_serves, err_code, Archive, Listing, Rig, DETECT_MANIFEST, PACKAGE_ID,
    PROGRAM, RUNTIME,
};

/// How far before now a fixture key record opens; the older index document
/// below is signed at half this age, between the key record opening and
/// the stored publication.
const KEY_BACK_DATE: u64 = 1_000;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs()
}

/// An archive whose `[runtime]` name carries `note`, so its bytes and
/// digest differ from the plain archive of the same declared version.
fn archive_with_note(package: &str, runtime: &str, version: &str, note: &str) -> Archive {
    let entries = [
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            contents: runtime_document_with_note(package, runtime, version, note).into_bytes(),
            executable: false,
        },
        ArchiveEntry {
            path: "detect.toml".to_owned(),
            contents: DETECT_MANIFEST.as_bytes().to_vec(),
            executable: false,
        },
    ];
    let bytes = build_archive(&entries, &Limits::DEFAULT).expect("the archive builds");
    let digest = read_archive(&bytes, &Limits::DEFAULT)
        .expect("the archive reads")
        .digest()
        .clone();
    Archive { bytes, digest }
}

/// A runtime package descriptor whose `[runtime]` name carries `note`.
fn runtime_document_with_note(package: &str, runtime: &str, version: &str, note: &str) -> String {
    format!(
        r#"schema = 1
id = "{package}"
version = "{version}"
runtime_api = 1

[runtime]
id = "{runtime}"
name = "Idx fixture{note}"
program = "{PROGRAM}"
args = []
detect_manifest = "detect.toml"
prompt_arg = true

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--session", "{{reference}}"]

[fork]
supported = false

[native_reference]
strategy = "assigned"
launch_args = ["--session-id", "{{reference}}"]

[native_reference.existence]
check = "none"
"#
    )
}

impl Rig {
    /// A listing of a prebuilt `archive` (for example a rebuilt one of the
    /// same version) served at `path` on this rig's server.
    pub(super) fn listing_for(
        &self,
        archive: Archive,
        version: &'static str,
        path: &str,
    ) -> Listing {
        Listing {
            archive,
            package: PACKAGE_ID,
            runtime: RUNTIME,
            version,
            url: self.server.url(path),
            platform: host_platform(),
            core: ANY_CORE,
        }
    }
}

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

/// When the index admits a higher version, doctor names installing by id
/// and selecting it (never the non-parsing `plugin update <id>`); the named
/// sequence must succeed on the same state.
#[tokio::test]
async fn a_revoked_version_with_a_higher_admitted_installs_and_selects_it() {
    let rig = Rig::start().await;
    rig.publish(&[rig.listing("0.1.0")]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.1.0"]);
    // De-admit 0.1.0; the index now admits only the higher 0.2.0 for this host.
    rig.publish(&[rig.listing("0.2.0")]);
    rig.refresh().await;

    let (code, status, detail) = rig.doctor_index().await;

    assert_eq!(status, "fail", "{detail}");
    assert!(
        detail.contains(&format!("pohunek plugin install {PACKAGE_ID} --yes")),
        "{detail}"
    );
    assert!(
        detail.contains(&format!(
            "pohunek plugin select {PACKAGE_ID} --version 0.2.0"
        )),
        "{detail}"
    );
    assert!(
        !detail.contains(&format!("pohunek plugin update {PACKAGE_ID}`")),
        "{detail}"
    );
    assert_ne!(code, 0, "a failed check fails doctor");

    // The named sequence is accepted: install leaves 0.1.0 selected, then
    // select moves the selection to the admitted higher version.
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.1.0"]);
    let (code, document) = rig
        .install
        .json(&["plugin", "select", PACKAGE_ID, "--version", "0.2.0"])
        .await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.2.0"]);
    let (code, status, detail) = rig.doctor_index().await;
    assert_eq!(status, "ok", "{detail}");
    assert_eq!(code, 0, "{detail}");
}

/// When the index admits no version for this host, doctor names
/// uninstalling the delisted version (never an install no entry can
/// satisfy); the named command must succeed on the same state.
#[tokio::test]
async fn a_revoked_version_without_an_admitted_version_names_uninstall() {
    let rig = Rig::start().await;
    rig.publish(&[rig.listing("0.1.0")]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    // De-admit 0.1.0 and admit nothing else for this host.
    rig.publish(&[]);
    rig.refresh().await;

    let (code, status, detail) = rig.doctor_index().await;

    assert_eq!(status, "fail", "{detail}");
    assert!(
        detail.contains("the index admits no version for this host"),
        "{detail}"
    );
    assert!(
        detail.contains(&format!(
            "pohunek plugin uninstall {PACKAGE_ID} --version 0.1.0 --yes"
        )),
        "{detail}"
    );
    assert!(!detail.contains("plugin install"), "{detail}");
    assert!(!detail.contains("plugin update"), "{detail}");
    assert_ne!(code, 0, "a failed check fails doctor");

    // The named command is accepted and clears the fail.
    let (code, document) = rig
        .install
        .json(&[
            "plugin",
            "uninstall",
            PACKAGE_ID,
            "--version",
            "0.1.0",
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "{document}");
    assert!(rig.selected_versions().await.is_empty());
    let (code, status, detail) = rig.doctor_index().await;
    assert_eq!(status, "ok", "{detail}");
    assert_eq!(code, 0, "{detail}");
}

/// When the only admitted entry carries the selected version under another
/// digest, doctor names uninstalling the delisted digest first (the registry
/// refuses a second digest of an installed id and version), then installing
/// by id and selecting by version; the named sequence must succeed on the
/// same state.
#[tokio::test]
async fn a_revoked_version_admitted_only_under_another_digest_uninstalls_first() {
    let rig = Rig::start().await;
    let first = rig.listing("0.1.0");
    let first_selector = first
        .digest()
        .as_str()
        .strip_prefix("sha256:")
        .expect("digest prefix")
        .to_owned();
    rig.publish(&[first]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    // A rebuilt archive of the same declared version: equal name, different
    // bytes and digest. It is served at the version path the first listing
    // used, so publishing replaces the bytes under that path; the index
    // entry names the rebuilt digest, so installing it by id is refused
    // while the delisted digest of the same version stays installed.
    let rebuilt = archive_with_note(PACKAGE_ID, RUNTIME, "0.1.0", " rebuilt");
    assert_ne!(rebuilt.digest.as_str(), format!("sha256:{first_selector}"));
    let listing = rig.listing_for(rebuilt, "0.1.0", "/0.1.0.tar.zst");
    rig.publish(&[listing]);
    rig.refresh().await;

    let (code, status, detail) = rig.doctor_index().await;

    assert_eq!(status, "fail", "{detail}");
    assert!(
        detail.contains(&format!(
            "pohunek plugin uninstall {PACKAGE_ID} --digest {first_selector} --yes"
        )),
        "{detail}"
    );
    assert!(
        detail.contains(&format!("pohunek plugin install {PACKAGE_ID} --yes")),
        "{detail}"
    );
    assert!(
        detail.contains(&format!(
            "pohunek plugin select {PACKAGE_ID} --version 0.1.0"
        )),
        "{detail}"
    );
    assert_ne!(code, 0, "a failed check fails doctor");

    // The named sequence is accepted: uninstall the delisted digest, then
    // install the admitted rebuild and select it.
    let (code, document) = rig
        .install
        .json(&[
            "plugin",
            "uninstall",
            PACKAGE_ID,
            "--digest",
            &first_selector,
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "{document}");
    assert!(rig.selected_versions().await.is_empty());
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    let (code, document) = rig
        .install
        .json(&["plugin", "select", PACKAGE_ID, "--version", "0.1.0"])
        .await;
    assert_eq!(code, 0, "{document}");
    let (code, status, detail) = rig.doctor_index().await;
    assert_eq!(status, "ok", "{detail}");
    assert_eq!(code, 0, "{detail}");
}

/// When the admitted higher version is already installed, installing by
/// id is an accepted no-op and doctor names selecting that digest, the
/// selector that stays unambiguous; the named sequence must succeed on
/// the same state.
#[tokio::test]
async fn a_revoked_version_with_a_higher_admitted_already_installed_selects_by_digest() {
    let rig = Rig::start().await;
    rig.publish(&[rig.listing("0.1.0"), rig.listing("0.2.0")]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.2.0"]);
    // Install 0.1.0 too, then select it: the delisted-to-be version is
    // selected while the admitted higher one is already installed.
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
    let higher = rig
        .install
        .packages()
        .await
        .into_iter()
        .find(|package| package["package"]["version"] == "0.2.0")
        .expect("the higher admitted version is installed");
    let higher_selector = higher["digest"]
        .as_str()
        .expect("digest")
        .strip_prefix("sha256:")
        .expect("digest prefix")
        .to_owned();
    // De-admit 0.1.0; the index still admits the installed 0.2.0.
    rig.publish(&[rig.listing("0.2.0")]);
    rig.refresh().await;

    let (code, status, detail) = rig.doctor_index().await;

    assert_eq!(status, "fail", "{detail}");
    assert!(
        detail.contains(&format!("pohunek plugin install {PACKAGE_ID} --yes")),
        "{detail}"
    );
    assert!(
        detail.contains(&format!(
            "pohunek plugin select {PACKAGE_ID} --digest {higher_selector}"
        )),
        "{detail}"
    );
    assert_ne!(code, 0, "a failed check fails doctor");

    // The named sequence is accepted: install by id is a no-op for the
    // already-installed digest, then select by digest moves the
    // selection and clears the fail.
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.1.0"]);
    let (code, document) = rig
        .install
        .json(&["plugin", "select", PACKAGE_ID, "--digest", &higher_selector])
        .await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.2.0"]);
    let (code, status, detail) = rig.doctor_index().await;
    assert_eq!(status, "ok", "{detail}");
    assert_eq!(code, 0, "{detail}");
}

/// When the admitted higher version is installed under an older digest
/// the index no longer admits (the index republished that version), the
/// install by id is refused while that digest stays installed, so doctor
/// names uninstalling that digest first; the named sequence must succeed
/// on the same state.
#[tokio::test]
async fn a_revoked_version_with_a_higher_admitted_under_another_digest_uninstalls_that_first() {
    let rig = Rig::start().await;
    let old_higher = rig.listing("0.2.0");
    let old_selector = old_higher
        .digest()
        .as_str()
        .strip_prefix("sha256:")
        .expect("digest prefix")
        .to_owned();
    rig.publish(&[rig.listing("0.1.0"), old_higher]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.2.0"]);
    let (code, document) = rig
        .install(&format!("{PACKAGE_ID}@0.1.0"), &["--yes"])
        .await;
    assert_eq!(code, 0, "{document}");
    let (code, document) = rig
        .install
        .json(&["plugin", "select", PACKAGE_ID, "--version", "0.1.0"])
        .await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.1.0"]);
    // The index republishes 0.2.0 under a new digest and drops 0.1.0.
    // The rebuilt archive is served at the version path, so publishing
    // replaces the bytes under that path and the entry names the new
    // digest while the older 0.2.0 digest stays installed.
    let rebuilt = archive_with_note(PACKAGE_ID, RUNTIME, "0.2.0", " rebuilt");
    let listing = rig.listing_for(rebuilt, "0.2.0", "/0.2.0.tar.zst");
    rig.publish(&[listing]);
    rig.refresh().await;

    let (code, status, detail) = rig.doctor_index().await;

    assert_eq!(status, "fail", "{detail}");
    assert!(
        detail.contains(&format!(
            "pohunek plugin uninstall {PACKAGE_ID} --digest {old_selector} --yes"
        )),
        "{detail}"
    );
    assert!(
        detail.contains(&format!("pohunek plugin install {PACKAGE_ID} --yes")),
        "{detail}"
    );
    assert!(
        detail.contains(&format!(
            "pohunek plugin select {PACKAGE_ID} --version 0.2.0"
        )),
        "{detail}"
    );
    assert!(
        detail.contains("end the session that uses it first"),
        "{detail}"
    );
    assert_ne!(code, 0, "a failed check fails doctor");

    // The named sequence is accepted: uninstall the older 0.2.0 digest,
    // install the admitted rebuild by id, then select it.
    let (code, document) = rig
        .install
        .json(&[
            "plugin",
            "uninstall",
            PACKAGE_ID,
            "--digest",
            &old_selector,
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.1.0"]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    let (code, document) = rig
        .install
        .json(&["plugin", "select", PACKAGE_ID, "--version", "0.2.0"])
        .await;
    assert_eq!(code, 0, "{document}");
    let (code, status, detail) = rig.doctor_index().await;
    assert_eq!(status, "ok", "{detail}");
    assert_eq!(code, 0, "{detail}");
}

/// When the admitted lower version is installed under an older digest
/// the index no longer admits (the index republished that version), the
/// pinned install is refused while that digest stays installed, so
/// doctor names uninstalling that digest first; the named sequence must
/// succeed on the same state.
#[tokio::test]
async fn a_revoked_version_with_a_lower_admitted_under_another_digest_uninstalls_that_first() {
    let rig = Rig::start().await;
    let old_lower = rig.listing("0.1.0");
    let old_selector = old_lower
        .digest()
        .as_str()
        .strip_prefix("sha256:")
        .expect("digest prefix")
        .to_owned();
    rig.publish(&[old_lower, rig.listing("0.2.0")]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.2.0"]);
    let (code, document) = rig
        .install(&format!("{PACKAGE_ID}@0.1.0"), &["--yes"])
        .await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.2.0"]);
    // The index republishes 0.1.0 under a new digest and drops 0.2.0.
    let rebuilt = archive_with_note(PACKAGE_ID, RUNTIME, "0.1.0", " rebuilt");
    let listing = rig.listing_for(rebuilt, "0.1.0", "/0.1.0.tar.zst");
    rig.publish(&[listing]);
    rig.refresh().await;

    let (code, status, detail) = rig.doctor_index().await;

    assert_eq!(status, "fail", "{detail}");
    assert!(
        detail.contains("the index admits only 0.1.0 for this host"),
        "{detail}"
    );
    assert!(
        detail.contains(&format!(
            "pohunek plugin uninstall {PACKAGE_ID} --digest {old_selector} --yes"
        )),
        "{detail}"
    );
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
    assert!(
        detail.contains("end the session that uses it first"),
        "{detail}"
    );
    assert_ne!(code, 0, "a failed check fails doctor");

    // The named sequence is accepted: uninstall the older 0.1.0 digest,
    // install the admitted rebuild pinned, then select it.
    let (code, document) = rig
        .install
        .json(&[
            "plugin",
            "uninstall",
            PACKAGE_ID,
            "--digest",
            &old_selector,
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(rig.selected_versions().await, ["0.2.0"]);
    let (code, document) = rig
        .install(&format!("{PACKAGE_ID}@0.1.0"), &["--yes"])
        .await;
    assert_eq!(code, 0, "{document}");
    let (code, document) = rig
        .install
        .json(&["plugin", "select", PACKAGE_ID, "--version", "0.1.0"])
        .await;
    assert_eq!(code, 0, "{document}");
    let (code, status, detail) = rig.doctor_index().await;
    assert_eq!(status, "ok", "{detail}");
    assert_eq!(code, 0, "{detail}");
}

/// An update authorized by an index file that no longer lists the new digest
/// is refused, whichever file carries it: an older document that still lists
/// the digest is below the stored high-water mark, and a current document that
/// omits it authorizes nothing. Either way nothing is replaced and the
/// installed package keeps launching.
#[tokio::test]
async fn an_update_to_a_digest_the_stored_index_no_longer_lists_is_refused() {
    let rig = Rig::start().await;
    rig.publish(&[rig.listing("0.1.0")]);
    let (code, document) = rig.install(PACKAGE_ID, &["--yes"]).await;
    assert_eq!(code, 0, "{document}");
    let second = rig.listing("0.2.0");
    let second_file = rig.install.write("0.2.0.tar.zst", &second.archive.bytes);
    let second_path = second_file.to_str().expect("utf-8 path").to_owned();
    let older = rig.install.write(
        "older-index.json",
        &rig.keys.document(
            &rig.keys.key,
            now() - KEY_BACK_DATE / 2,
            vec![second.entry()],
        ),
    );
    let older_path = older.to_str().expect("utf-8 path").to_owned();
    let current = rig.install.write(
        "current-index.json",
        &rig.keys.signed(vec![rig.listing("0.1.0").entry()]),
    );
    let current_path = current.to_str().expect("utf-8 path").to_owned();
    // The stored copy lists 0.1.0 only and is newer than the older document.
    rig.refresh().await;

    for (name, index, code_name) in [
        (
            "an index below the stored mark",
            &older_path,
            "package_index_rollback",
        ),
        (
            "an index that omits the digest",
            &current_path,
            "package_untrusted",
        ),
    ] {
        let (code, document) = rig
            .install
            .json(&[
                "plugin",
                "update",
                PACKAGE_ID,
                &second_path,
                "--index",
                index,
                "--yes",
            ])
            .await;
        assert_ne!(code, 0, "{name} is refused: {document}");
        assert_eq!(err_code(&document), code_name, "{name}: {document}");
        assert_only_version_serves(&rig, "0.1.0").await;
    }
}
