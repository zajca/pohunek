//! End-to-end contracts of the production catalog trust anchor.
//!
//! Every test starts a real `pohunekd` placed in a clean directory beside
//! the anchor file the scenario gives it, in a hermetic XDG/HOME environment,
//! and drives the real `pohunek plugin install --catalog` against it. The
//! daemon reads its anchor the way a release install does (from the directory
//! of its own executable), so these tests cover anchor resolution, the
//! file-safety policy, catalog verification and the fail-closed paths end to
//! end. Signing keys are generated inside each test process from random bytes
//! and never leave it.

// Rust guideline compliant 2026-10-13

#![cfg(unix)]

use std::cell::OnceCell;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use package::{
    archive_digest, build_archive, read_archive, AnchorFile, ArchiveEntry, CatalogEntry,
    IndexChannel, Limits, PackageDigest, ANCHOR_FILE_NAME, INDEX_CHANNEL_FILE_NAME,
    MAX_ANCHOR_BYTES,
};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::fs::{write_executable, write_file};
use pohunek_test_support::spawned_daemon::{use_test_core_version_tokio, use_test_host_view_tokio};
use pohunek_test_support::wait::{guard, wait_until, HANG_GUARD};
use pohunek_test_support::{bin_exe, thread_scoped_tempdir, worker_binary};
use protocol::{PackageId, PackageVersion, RuntimeId};
use serde_json::{json, Value};
use tokio::net::UnixStream;

use pohunek_test_support::catalog::{
    anchor_for, anchor_with, attestations_for, catalog_of, host_platform, key_id, root_of, signed,
    test_key, ANY_CORE, RUNTIME_API, WINDOW_END, WINDOW_START,
};

/// Package id of the fixture archive; it serves a non-reserved runtime id.
const PACKAGE_ID: &str = "acme.runtime.pi";

/// Runtime id the fixture package serves.
const RUNTIME: &str = "pi";

/// Program the fixture runtime launches; it only has to exist.
const PROGRAM: &str = "/bin/sh";

/// Name of the daemon executable copied into the scenario's directory.
const DAEMON_NAME: &str = "pohunekd";

/// Bytes that are not a zstd frame: the decoder refuses them immediately.
const NOT_AN_ARCHIVE: &[u8] = b"these bytes are not a zstd frame";

const DETECT_MANIFEST: &str = r#"[[rules]]
id = "idle_prompt"
state = "idle"
priority = 100
region = "whole_recent"
any = [{ contains = "ready" }]
"#;

fn runtime_document(version: &str) -> String {
    format!(
        r#"schema = 1
id = "{PACKAGE_ID}"
version = "{version}"
runtime_api = 1

[runtime]
id = "{RUNTIME}"
name = "Pi"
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

/// A package archive on disk with the digest the daemon will see.
pub(crate) struct Built {
    pub(crate) path: PathBuf,
    pub(crate) digest: PackageDigest,
}

pub(crate) fn entry_for(built: &Built, version: &str, platform: &str, core: &str) -> CatalogEntry {
    CatalogEntry {
        package_id: PackageId::parse(PACKAGE_ID).expect("package id"),
        runtime_id: RuntimeId::parse(RUNTIME).expect("runtime id"),
        version: PackageVersion::parse(version).expect("version"),
        digest: built.digest.clone(),
        runtime_api: RUNTIME_API,
        platforms: vec![platform.to_owned()],
        attestations: attestations_for(&[platform.to_owned()]),
        core: core.to_owned(),
    }
}

/// What a scenario puts beside the daemon executable.
pub(crate) enum Anchor {
    /// No anchor file.
    None,
    /// A file with `bytes` and the permission bits `mode`.
    File { bytes: Vec<u8>, mode: u32 },
    /// A symbolic link to a valid anchor stored elsewhere.
    Link { bytes: Vec<u8> },
    /// A valid file with another hard link.
    HardLink { bytes: Vec<u8> },
    /// A FIFO at the anchor path.
    Fifo,
    /// A directory at the anchor path.
    Directory,
    /// A valid anchor inside a directory writable by another account.
    UnsafeDirectory { bytes: Vec<u8> },
    /// A valid anchor with a native macOS ACL entry.
    #[cfg(target_os = "macos")]
    Acl { bytes: Vec<u8>, entry: &'static str },
}

/// File below the environment root that receives the daemon's stderr.
const DAEMON_LOG_NAME: &str = "daemon.log";

/// Log line a `test-util` daemon writes when it observes the host through the
/// test-host process view.
const TEST_HOST_VIEW_LOG_LINE: &str = "observing the host through the test-host process view";

/// Puts the daemon executable at `daemon` as a hard link to the one copy of
/// `source` this test thread holds under the temporary root.
///
/// The binary is hundreds of megabytes and every installation needs it beside
/// its own anchor file, so a copy per installation makes a scenario with many
/// of them slow. The build output itself may be on another filesystem, and the
/// installations share an inode: a scenario must not write to the daemon or
/// change its mode.
fn place_daemon(source: &Path, daemon: &Path) {
    thread_local! {
        static STAGED: OnceCell<PathBuf> = const { OnceCell::new() };
    }
    STAGED.with(|staged| {
        let staged = staged.get_or_init(|| {
            let copy = thread_scoped_tempdir("daemon").join(DAEMON_NAME);
            write_executable(&copy, fs::read(source).expect("read the daemon binary"))
                .expect("copy the daemon binary");
            copy
        });
        fs::hard_link(staged, daemon).expect("link the daemon binary");
    });
}

/// A clean installation: a real daemon in a hermetic environment, with the
/// `pohunek` CLI pointed at it.
pub(crate) struct Install {
    pub(crate) env: TestEnv,
    _daemon: tokio::process::Child,
}

/// The plugin index channel file beside the anchor: `bytes` with the
/// permission bits `mode`.
pub(crate) struct Channel<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) mode: u32,
}

impl Install {
    async fn start(anchor: &Anchor) -> Self {
        Self::start_with_channel(anchor, None).await
    }

    pub(crate) async fn start_with_channel(anchor: &Anchor, channel: Option<Channel<'_>>) -> Self {
        Self::start_with_core(anchor, channel, None).await
    }

    /// Spawns the daemon, additionally matching index entries as core
    /// `core` (a semantic version) when one is given, so a scenario can
    /// drive selection as an older or newer host than this build.
    #[expect(
        clippy::too_many_lines,
        reason = "one fixture setup walks the release directory, anchor, channel and spawn in sequence"
    )]
    pub(crate) async fn start_with_core(
        anchor: &Anchor,
        channel: Option<Channel<'_>>,
        core: Option<&str>,
    ) -> Self {
        let env = TestEnv::new().expect("create the hermetic environment");
        let release = env.root().join("release");
        fs::create_dir(&release).expect("create the release directory");
        fs::set_permissions(&release, fs::Permissions::from_mode(0o755))
            .expect("release directory mode");
        let daemon = release.join(DAEMON_NAME);
        let source = bin_exe("pohunek").with_file_name(DAEMON_NAME);
        assert!(
            source.is_file(),
            "{} is missing; build it with `cargo build -p pohunek-daemon --bins`",
            source.display()
        );
        place_daemon(&source, &daemon);
        let anchor_path = release.join(ANCHOR_FILE_NAME);
        match anchor {
            Anchor::None => {}
            Anchor::File { bytes, mode } => {
                write_file(&anchor_path, bytes).expect("write the anchor");
                fs::set_permissions(&anchor_path, fs::Permissions::from_mode(*mode))
                    .expect("anchor mode");
            }
            Anchor::Link { bytes } => {
                let real = env.root().join("real-anchor.json");
                write_file(&real, bytes).expect("write the anchor target");
                fs::set_permissions(&real, fs::Permissions::from_mode(0o644)).expect("anchor mode");
                symlink(&real, &anchor_path).expect("link the anchor");
            }
            Anchor::HardLink { bytes } => {
                write_file(&anchor_path, bytes).expect("write the anchor");
                fs::hard_link(&anchor_path, release.join("second-anchor-link"))
                    .expect("link the anchor again");
            }
            Anchor::Fifo => {
                nix::unistd::mkfifo(
                    &anchor_path,
                    nix::sys::stat::Mode::from_bits_truncate(0o644),
                )
                .expect("create the anchor FIFO");
            }
            Anchor::Directory => {
                fs::create_dir(&anchor_path).expect("create the anchor directory");
            }
            Anchor::UnsafeDirectory { bytes } => {
                write_file(&anchor_path, bytes).expect("write the anchor");
                fs::set_permissions(&release, fs::Permissions::from_mode(0o775))
                    .expect("make the release directory group-writable");
            }
            #[cfg(target_os = "macos")]
            Anchor::Acl { bytes, entry } => {
                write_file(&anchor_path, bytes).expect("write the anchor");
                let status = std::process::Command::new("/bin/chmod")
                    .env_clear()
                    .current_dir(&release)
                    .args(["+a", entry])
                    .arg(&anchor_path)
                    .status()
                    .expect("apply native ACL entry");
                assert!(status.success(), "apply native ACL entry: {entry}");
            }
        }
        if let Some(channel) = channel {
            let channel_path = release.join(INDEX_CHANNEL_FILE_NAME);
            write_file(&channel_path, channel.bytes).expect("write the channel");
            fs::set_permissions(&channel_path, fs::Permissions::from_mode(channel.mode))
                .expect("channel mode");
        }
        let log =
            fs::File::create(env.root().join(DAEMON_LOG_NAME)).expect("create the daemon log");
        let mut command = env.tokio_command(&daemon);
        command
            .env("SHELL", "/bin/sh")
            .env("POHUNEK_WORKER_LAUNCHER", "subprocess")
            .env("POHUNEK_WORKER_BIN", worker_binary())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .kill_on_drop(true);
        // A session removal on this daemon is decided by this install's own
        // fixture, not by a non-dumpable process another test left behind (#2592).
        use_test_host_view_tokio(&mut command);
        if let Some(core) = core {
            use_test_core_version_tokio(&mut command, core);
        }
        let mut child = command.spawn().expect("spawn the daemon");
        let socket = env.runtime_dir().join("pohunek/daemon.sock");
        let connected = wait_until("the daemon control socket accepts connections", || async {
            UnixStream::connect(&socket).await.ok()
        });
        tokio::select! {
            _stream = connected => {}
            status = child.wait() => panic!("daemon exited before readiness: {status:?}"),
        }
        let log = fs::read_to_string(env.root().join(DAEMON_LOG_NAME)).unwrap_or_default();
        assert!(
            log.contains(TEST_HOST_VIEW_LOG_LINE),
            "the daemon selected the test-host view:\n{log}"
        );
        Self {
            env,
            _daemon: child,
        }
    }

    pub(crate) fn archive(&self, version: &str) -> Built {
        let entries = [
            ArchiveEntry {
                path: "runtime.toml".to_owned(),
                contents: runtime_document(version).into_bytes(),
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
        let path = self.env.root().join(format!("pi-{version}.tar.zst"));
        fs::write(&path, bytes).expect("write the archive");
        Built { path, digest }
    }

    pub(crate) fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.env.root().join(name);
        fs::write(&path, bytes).expect("write the file");
        path
    }

    /// Runs `pohunek <arguments> --json` and returns the exit code and the
    /// single JSON document on stdout.
    pub(crate) async fn run_with_env(&self, arguments: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut command = self
            .env
            .tokio_command(pohunek_test_support::bin_exe("pohunek"));
        command.args(arguments).envs(extra.iter().copied());
        guard(
            &format!("the pohunek child for {arguments:?} to exit (hang guard {HANG_GUARD:?})"),
            command.output(),
        )
        .await
        .expect("run pohunek")
    }

    pub(crate) async fn json(&self, arguments: &[&str]) -> (i32, Value) {
        let mut all = arguments.to_vec();
        all.push("--json");
        let output = guard(
            &format!("the pohunek child for {all:?} to exit (hang guard {HANG_GUARD:?})"),
            self.env
                .tokio_command(bin_exe("pohunek"))
                .args(&all)
                .output(),
        )
        .await
        .expect("run the pohunek binary");
        let document = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout of {all:?} is one JSON document ({error}): {} / {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output.status.code().expect("exit code"), document)
    }

    /// `plugin install <archive> --catalog <catalog> --yes`.
    pub(crate) async fn install_catalog(&self, built: &Built, catalog: &Path) -> (i32, Value) {
        self.json(&[
            "plugin",
            "install",
            path_str(&built.path),
            "--catalog",
            path_str(catalog),
            "--yes",
        ])
        .await
    }

    /// The installed packages as `plugin list` reports them.
    pub(crate) async fn packages(&self) -> Vec<Value> {
        let (code, document) = self.json(&["plugin", "list"]).await;
        assert_eq!(code, 0, "{document}");
        document["ok"]["packages"]
            .as_array()
            .expect("packages")
            .clone()
    }

    /// The `catalog_trust_anchor` check of `pohunek doctor`.
    async fn trust_check(&self) -> Value {
        self.doctor_check("catalog_trust_anchor")
            .await
            .expect("doctor reports the trust anchor")
    }

    /// The doctor check `name`, if the daemon reports it.
    async fn doctor_check(&self, name: &str) -> Option<Value> {
        let (_code, document) = self.json(&["doctor"]).await;
        document["ok"]["checks"]
            .as_array()
            .unwrap_or_else(|| panic!("doctor lists checks: {document}"))
            .iter()
            .find(|check| check["name"] == name)
            .cloned()
    }

    /// Whether `host inspect local` reports plugin index installs.
    async fn index_installs_supported(&self) -> bool {
        let (code, hosts) = self.json(&["host", "inspect", "local"]).await;
        assert_eq!(code, 0, "{hosts}");
        hosts["ok"]["package_install_index_supported"] == true
    }

    /// Asserts a refused install: the typed error code, nothing recorded.
    async fn assert_refused(&self, outcome: (i32, Value), code: &str) {
        let (exit, document) = outcome;
        assert_eq!(exit, 1, "{document}");
        assert_eq!(document["err"]["code"], code, "{document}");
        assert!(
            self.packages().await.is_empty(),
            "a refused catalog install records nothing"
        );
    }
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

#[tokio::test]
async fn a_release_catalog_installs_the_package_as_official_in_a_clean_environment() {
    let key = test_key();
    let secondary = test_key();
    let revoked = test_key();
    let first = root_of(&key, WINDOW_START, WINDOW_END);
    let second = root_of(&secondary, WINDOW_START, WINDOW_END);
    let revoked_id = key_id(&revoked);
    let anchor = AnchorFile::new(
        vec![first.clone(), second.clone()],
        vec![revoked_id.clone()],
    )
    .expect("multi-root anchor");
    let anchor_bytes = anchor.to_bytes().expect("anchor bytes");
    let reversed = AnchorFile::new(vec![second, first], vec![revoked_id])
        .expect("reversed multi-root anchor")
        .to_bytes()
        .expect("reversed anchor bytes");
    assert_eq!(
        anchor_bytes, reversed,
        "root order cannot change anchor bytes"
    );
    assert!(anchor_bytes.ends_with(b"}\n"), "canonical anchor newline");
    let install = Install::start(&Anchor::File {
        bytes: anchor_bytes,
        mode: 0o644,
    })
    .await;
    let built = install.archive("1.0.0");
    let catalog = install.write(
        "runtime-catalog.json",
        &signed(
            &key,
            catalog_of(
                5,
                WINDOW_END,
                vec![entry_for(&built, "1.0.0", &host_platform(), ANY_CORE)],
            ),
        ),
    );

    let (code, document) = install.install_catalog(&built, &catalog).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(document["ok"]["status"], "installed", "{document}");
    assert_eq!(
        document["ok"]["package"]["origin"], "official",
        "{document}"
    );

    let packages = install.packages().await;
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0]["origin"], "official");
    assert_eq!(packages[0]["enabled"], true);
    assert_eq!(packages[0]["selected"], true);
    assert_eq!(packages[0]["digest"], built.digest.as_str());

    let (code, hosts) = install.json(&["host", "inspect", "local"]).await;
    assert_eq!(code, 0, "{hosts}");
    assert!(
        hosts["ok"]["supported_agents"]
            .as_array()
            .expect("supported_agents")
            .iter()
            .any(|agent| agent == RUNTIME),
        "the official package serves its runtime: {hosts}"
    );

    let check = install.trust_check().await;
    assert_eq!(check["status"], "ok", "{check}");

    // The persisted sequence rejects an older catalog for the same archive.
    let older = install.write(
        "older-catalog.json",
        &signed(
            &key,
            catalog_of(
                4,
                WINDOW_END,
                vec![entry_for(&built, "1.0.0", &host_platform(), ANY_CORE)],
            ),
        ),
    );
    let (code, document) = install.install_catalog(&built, &older).await;
    assert_eq!(code, 1, "{document}");
    assert_eq!(document["err"]["code"], "package_untrusted", "{document}");
}

#[tokio::test]
async fn release_anchor_read_modes_still_authorize_official_packages() {
    let key = test_key();
    for mode in [0o600, 0o640, 0o444] {
        let install = Install::start(&file_anchor(anchor_for(&key), mode)).await;
        let built = install.archive("1.0.0");
        let catalog = install.write(
            "runtime-catalog.json",
            &signed(
                &key,
                catalog_of(
                    1,
                    WINDOW_END,
                    vec![entry_for(&built, "1.0.0", &host_platform(), ANY_CORE)],
                ),
            ),
        );
        let (code, document) = install.install_catalog(&built, &catalog).await;
        assert_eq!(code, 0, "mode {mode:o}: {document}");
        assert_eq!(document["ok"]["package"]["origin"], "official");
        let check = install.trust_check().await;
        assert_eq!(check["status"], "ok", "mode {mode:o}: {check}");
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn release_anchor_acl_entries_follow_the_native_file_safety_policy() {
    let key = test_key();
    for (entry, expected_status) in [
        ("everyone allow write", "fail"),
        (
            "everyone allow read,write,append,delete,writeattr,writesecurity",
            "fail",
        ),
        ("everyone deny delete", "ok"),
        ("everyone allow read", "ok"),
    ] {
        let install = Install::start(&Anchor::Acl {
            bytes: anchor_for(&key),
            entry,
        })
        .await;
        let check = install.trust_check().await;
        assert_eq!(check["status"], expected_status, "{entry}: {check}");
    }
}

#[tokio::test]
async fn without_an_anchor_file_catalog_installs_stay_unavailable_and_explicit_digests_work() {
    let key = test_key();
    let install = Install::start(&Anchor::None).await;
    let built = install.archive("1.0.0");
    let catalog = install.write(
        "runtime-catalog.json",
        &signed(
            &key,
            catalog_of(
                1,
                WINDOW_END,
                vec![entry_for(&built, "1.0.0", &host_platform(), ANY_CORE)],
            ),
        ),
    );

    let outcome = install.install_catalog(&built, &catalog).await;
    install
        .assert_refused(outcome, "official_trust_unavailable")
        .await;
    let check = install.trust_check().await;
    assert_eq!(check["status"], "warn", "{check}");

    let (code, document) = install
        .json(&[
            "plugin",
            "install",
            path_str(&built.path),
            "--sha256",
            built.digest.as_str(),
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(document["ok"]["package"]["origin"], "explicit_digest");
}

fn edited_anchor(bytes: &[u8], edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut document: Value = serde_json::from_slice(bytes).expect("valid anchor document");
    edit(&mut document);
    serde_json::to_vec(&document).expect("edited anchor document")
}

fn malformed_anchor_documents(valid: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        (
            "malformed public key with a secret-looking value",
            edited_anchor(valid, |document| {
                document["roots"][0]["public_key"] = json!("secret-looking-text");
            }),
        ),
        (
            "empty root validity window",
            edited_anchor(valid, |document| {
                let not_before = document["roots"][0]["not_before"].clone();
                document["roots"][0]["not_after"] = not_before;
            }),
        ),
        (
            "empty root list",
            edited_anchor(valid, |document| {
                document["roots"] = json!([]);
            }),
        ),
        (
            "repeated root",
            edited_anchor(valid, |document| {
                let root = document["roots"][0].clone();
                document["roots"].as_array_mut().expect("roots").push(root);
            }),
        ),
        (
            "unknown anchor member",
            edited_anchor(valid, |document| {
                document["extra"] = json!(1);
            }),
        ),
        (
            "unknown root member",
            edited_anchor(valid, |document| {
                document["roots"][0]["extra"] = json!(1);
            }),
        ),
        (
            "unsupported anchor schema",
            edited_anchor(valid, |document| {
                document["schema_version"] = json!(2);
            }),
        ),
        (
            "duplicate JSON key",
            br#"{"schema_version":1,"schema_version":1,"roots":[],"revoked_key_ids":[]}"#.to_vec(),
        ),
        (
            "floating-point schema version",
            br#"{"schema_version":1.0,"roots":[],"revoked_key_ids":[]}"#.to_vec(),
        ),
        ("trailing JSON content", [valid, b" trailing"].concat()),
    ]
}

fn file_anchor(bytes: Vec<u8>, mode: u32) -> Anchor {
    Anchor::File { bytes, mode }
}

#[tokio::test]
async fn an_anchor_that_cannot_be_trusted_fails_closed_and_doctor_reports_it() {
    let key = test_key();
    let valid = anchor_for(&key);
    let other_id = key_id(&test_key());
    let mismatched = String::from_utf8(valid.clone())
        .expect("utf-8")
        .replace(key_id(&key).as_str(), other_id.as_str())
        .into_bytes();
    let mut scenarios: Vec<(&str, Anchor)> = vec![
        ("malformed json", file_anchor(b"{ not json".to_vec(), 0o644)),
        ("empty file", file_anchor(Vec::new(), 0o644)),
        (
            "key id that does not match its key",
            file_anchor(mismatched, 0o644),
        ),
        (
            "oversized file",
            file_anchor(vec![b' '; MAX_ANCHOR_BYTES + 1], 0o644),
        ),
        ("group-writable file", file_anchor(valid.clone(), 0o664)),
        ("world-writable file", file_anchor(valid.clone(), 0o666)),
        (
            "group-writable release directory",
            Anchor::UnsafeDirectory {
                bytes: valid.clone(),
            },
        ),
        (
            "hard-linked file",
            Anchor::HardLink {
                bytes: valid.clone(),
            },
        ),
        ("FIFO instead of a file", Anchor::Fifo),
        ("directory instead of a file", Anchor::Directory),
        (
            "symbolic link to a valid anchor",
            Anchor::Link {
                bytes: valid.clone(),
            },
        ),
    ];
    scenarios.extend(
        malformed_anchor_documents(&valid)
            .into_iter()
            .map(|(label, bytes)| (label, file_anchor(bytes, 0o644))),
    );
    for (label, anchor) in &scenarios {
        let install = Install::start(anchor).await;
        let built = install.archive("1.0.0");
        let catalog = install.write(
            "runtime-catalog.json",
            &signed(
                &key,
                catalog_of(
                    1,
                    WINDOW_END,
                    vec![entry_for(&built, "1.0.0", &host_platform(), ANY_CORE)],
                ),
            ),
        );
        let outcome = install.install_catalog(&built, &catalog).await;
        install
            .assert_refused(outcome, "official_trust_anchor_invalid")
            .await;
        let check = install.trust_check().await;
        assert_eq!(check["status"], "fail", "{label}: {check}");
        let detail = check["detail"].as_str().expect("detail");
        assert!(
            detail.contains("trust anchor"),
            "{label}: the detail names the anchor: {detail}"
        );
        assert!(
            !detail.contains("secret-looking-text"),
            "{label}: the detail must not reveal anchor content: {detail}"
        );
        assert!(
            !detail.contains(path_str(install.env.root())),
            "{label}: the detail must not reveal installation paths: {detail}"
        );
        // The daemon keeps serving local trust while the anchor is refused.
        let (code, document) = install
            .json(&[
                "plugin",
                "install",
                path_str(&built.path),
                "--sha256",
                built.digest.as_str(),
                "--yes",
            ])
            .await;
        assert_eq!(code, 0, "{label}: {document}");
    }
}

#[tokio::test]
async fn a_catalog_that_does_not_verify_installs_nothing() {
    let key = test_key();
    let install = Install::start(&Anchor::File {
        bytes: anchor_for(&key),
        mode: 0o644,
    })
    .await;
    let built = install.archive("1.0.0");
    let other_built = install.archive("2.0.0");
    let platform = host_platform();
    let entries = || vec![entry_for(&built, "1.0.0", &platform, ANY_CORE)];

    let good = signed(&key, catalog_of(1, WINDOW_END, entries()));

    // One altered byte of the signed content.
    let tampered = String::from_utf8(good.clone())
        .expect("utf-8")
        .replace("\"sequence\": 1", "\"sequence\": 2");
    assert_ne!(
        tampered.as_bytes(),
        good.as_slice(),
        "the tamper changed the document"
    );
    let path = install.write("tampered.json", tampered.as_bytes());
    let outcome = install.install_catalog(&built, &path).await;
    install.assert_refused(outcome, "package_untrusted").await;

    // Signed by a key the anchor does not hold.
    let path = install.write(
        "other-key.json",
        &signed(&test_key(), catalog_of(1, WINDOW_END, entries())),
    );
    let outcome = install.install_catalog(&built, &path).await;
    install.assert_refused(outcome, "package_untrusted").await;

    // A catalog whose `expires_at` has passed.
    let path = install.write("expired.json", &signed(&key, catalog_of(1, 1, entries())));
    let outcome = install.install_catalog(&built, &path).await;
    install.assert_refused(outcome, "package_untrusted").await;

    // A catalog that revokes the digest of its own entry is invalid as a whole.
    let mut revoking = catalog_of(1, WINDOW_END, entries());
    revoking.revoked_digests = vec![built.digest.clone()];
    let path = install.write("revoked-digest.json", &signed(&key, revoking));
    let outcome = install.install_catalog(&built, &path).await;
    install.assert_refused(outcome, "package_untrusted").await;

    // A catalog that revokes its own signer.
    let mut self_revoking = catalog_of(1, WINDOW_END, entries());
    self_revoking.revoked_key_ids = vec![key_id(&key)];
    let path = install.write("self-revoking.json", &signed(&key, self_revoking));
    let outcome = install.install_catalog(&built, &path).await;
    install.assert_refused(outcome, "package_untrusted").await;

    // A valid catalog that does not list this archive.
    let path = install.write(
        "other-digest.json",
        &signed(
            &key,
            catalog_of(
                1,
                WINDOW_END,
                vec![entry_for(&other_built, "2.0.0", &platform, ANY_CORE)],
            ),
        ),
    );
    let outcome = install.install_catalog(&built, &path).await;
    install.assert_refused(outcome, "package_untrusted").await;

    // A valid catalog entry for another platform or another core range.
    let path = install.write(
        "other-platform.json",
        &signed(
            &key,
            catalog_of(
                1,
                WINDOW_END,
                vec![entry_for(
                    &built,
                    "1.0.0",
                    "riscv64-unknown-linux-gnu",
                    ANY_CORE,
                )],
            ),
        ),
    );
    let outcome = install.install_catalog(&built, &path).await;
    install
        .assert_refused(outcome, "package_incompatible")
        .await;
    let path = install.write(
        "other-core.json",
        &signed(
            &key,
            catalog_of(
                1,
                WINDOW_END,
                vec![entry_for(&built, "1.0.0", &platform, ">=999.0.0")],
            ),
        ),
    );
    let outcome = install.install_catalog(&built, &path).await;
    install
        .assert_refused(outcome, "package_incompatible")
        .await;

    // The unmodified catalog still installs: none of the refusals above left
    // the host in a state that blocks a good one.
    let path = install.write("good.json", &good);
    let (code, document) = install.install_catalog(&built, &path).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(
        document["ok"]["package"]["origin"], "official",
        "{document}"
    );
}

#[tokio::test]
async fn bytes_a_valid_catalog_does_not_list_are_refused_before_they_are_decoded() {
    let key = test_key();
    let install = Install::start(&Anchor::File {
        bytes: anchor_for(&key),
        mode: 0o644,
    })
    .await;
    let built = install.archive("1.0.0");
    let platform = host_platform();
    let catalog = install.write(
        "runtime-catalog.json",
        &signed(
            &key,
            catalog_of(
                1,
                WINDOW_END,
                vec![entry_for(&built, "1.0.0", &platform, ANY_CORE)],
            ),
        ),
    );
    let unlisted = Built {
        path: install.write("unlisted.tar.zst", NOT_AN_ARCHIVE),
        digest: archive_digest(NOT_AN_ARCHIVE).expect("raw digest"),
    };

    // Trust refuses the unlisted digest; the bytes never reach the decoder,
    // which would report an invalid archive.
    let outcome = install.install_catalog(&unlisted, &catalog).await;
    install.assert_refused(outcome, "package_untrusted").await;

    // Once a verified catalog lists the same bytes, they pass trust and the
    // decoder refuses them.
    let listing = install.write(
        "listing-catalog.json",
        &signed(
            &key,
            catalog_of(
                2,
                WINDOW_END,
                vec![entry_for(&unlisted, "1.0.0", &platform, ANY_CORE)],
            ),
        ),
    );
    let outcome = install.install_catalog(&unlisted, &listing).await;
    install
        .assert_refused(outcome, "package_archive_invalid")
        .await;

    // The refusals recorded no trust state: the first catalog still installs
    // the archive it lists.
    let (code, document) = install.install_catalog(&built, &catalog).await;
    assert_eq!(code, 0, "{document}");
    assert_eq!(
        document["ok"]["package"]["origin"], "official",
        "{document}"
    );
}

#[tokio::test]
async fn an_anchor_that_revokes_the_signer_or_whose_root_window_has_passed_refuses_the_catalog() {
    let key = test_key();
    for (label, anchor) in [
        (
            "root revoked by the anchor",
            anchor_with(&key, WINDOW_START, WINDOW_END, vec![key_id(&key)]),
        ),
        (
            "root window in the past",
            anchor_with(&key, WINDOW_START, WINDOW_START + 1, Vec::new()),
        ),
        (
            "root window in the future",
            anchor_with(&key, WINDOW_END - 1, WINDOW_END, Vec::new()),
        ),
    ] {
        let install = Install::start(&Anchor::File {
            bytes: anchor,
            mode: 0o644,
        })
        .await;
        let built = install.archive("1.0.0");
        let catalog = install.write(
            "runtime-catalog.json",
            &signed(
                &key,
                catalog_of(
                    1,
                    WINDOW_END,
                    vec![entry_for(&built, "1.0.0", &host_platform(), ANY_CORE)],
                ),
            ),
        );
        let outcome = install.install_catalog(&built, &catalog).await;
        assert_eq!(outcome.0, 1, "{label}: {}", outcome.1);
        assert_eq!(outcome.1["err"]["code"], "package_untrusted", "{label}");
        assert!(install.packages().await.is_empty(), "{label}");
        // A usable anchor that rejects this catalog is still a loaded anchor.
        let check = install.trust_check().await;
        assert_eq!(check["status"], "ok", "{label}: {check}");
    }
}

#[tokio::test]
async fn the_plugin_index_channel_beside_the_anchor_enables_installs_by_index() {
    let key = test_key();
    let other = test_key();
    let channel_for = |endorser: &ed25519_dalek::SigningKey| {
        IndexChannel::new(key_id(endorser))
            .to_bytes()
            .expect("channel bytes")
    };

    // A channel naming an anchor root is loaded.
    let loaded = channel_for(&key);
    let install = Install::start_with_channel(
        &file_anchor(anchor_for(&key), 0o644),
        Some(Channel {
            bytes: &loaded,
            mode: 0o644,
        }),
    )
    .await;
    let check = install
        .doctor_check("plugin_index_channel")
        .await
        .expect("a loaded anchor reports the channel");
    assert_eq!(check["status"], "ok", "{check}");
    assert!(install.index_installs_supported().await);

    // No channel file: a warning, installs by id off, catalog installs intact.
    let install = Install::start(&file_anchor(anchor_for(&key), 0o644)).await;
    let check = install
        .doctor_check("plugin_index_channel")
        .await
        .expect("a loaded anchor reports the channel");
    assert_eq!(check["status"], "warn", "{check}");
    assert!(!install.index_installs_supported().await);

    // A channel that names no anchor root, or that the policy refuses, fails
    // and leaves catalog installs alone.
    let unknown_endorser = channel_for(&other);
    for (name, bytes, mode) in [
        ("an endorser outside the anchor", &unknown_endorser, 0o644),
        ("a group-writable channel", &loaded, 0o664),
        ("a malformed channel", &b"{}".to_vec(), 0o644),
    ] {
        let install = Install::start_with_channel(
            &file_anchor(anchor_for(&key), 0o644),
            Some(Channel { bytes, mode }),
        )
        .await;
        let check = install
            .doctor_check("plugin_index_channel")
            .await
            .expect("a loaded anchor reports the channel");
        assert_eq!(check["status"], "fail", "{name}: {check}");
        assert!(!install.index_installs_supported().await, "{name}");
        let anchor_check = install.trust_check().await;
        assert_eq!(anchor_check["status"], "ok", "{name}: {anchor_check}");
        let built = install.archive("1.0.0");
        let catalog = install.write(
            "runtime-catalog.json",
            &signed(
                &key,
                catalog_of(
                    1,
                    WINDOW_END,
                    vec![entry_for(&built, "1.0.0", &host_platform(), ANY_CORE)],
                ),
            ),
        );
        let (code, document) = install.install_catalog(&built, &catalog).await;
        assert_eq!(code, 0, "{name}: {document}");
    }

    // Without an anchor the channel is not read and not reported.
    let install = Install::start_with_channel(
        &Anchor::None,
        Some(Channel {
            bytes: &loaded,
            mode: 0o644,
        }),
    )
    .await;
    assert!(install.doctor_check("plugin_index_channel").await.is_none());
    assert!(!install.index_installs_supported().await);
}
