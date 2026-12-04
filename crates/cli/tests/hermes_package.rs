//! The official Hermes runtime package (`runtime-packages/hermes`) and
//! the Hermes operator lifecycle that takes its assets from that package.
//!
//! Every scenario builds package archives, installs them through the CLI and
//! daemon using a throwaway signed catalog, and drives `pohunek integration`
//! against a controlled Hermes executable. The packaged operator skill carries
//! one extra line, so installed bytes prove which source supplied them.
//!
//! One opt-in scenario drives a real pinned Hermes through the selected package
//! and the public session commands against a loopback model provider.

// Rust guideline compliant 2026-10-12

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use package::{build_archive, read_archive, ArchiveEntry, CatalogEntry, Limits, PackageDigest};
use pohunek_daemon::agent::host::{definition_from_archive, HandlerId, ProbeVersion};
use pohunek_daemon::catalog_anchor::CatalogTrust;
use pohunek_daemon::session::HostTrustAnchor;
use pohunek_test_support::bin_exe;
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::fs::write_executable;
use pohunek_test_support::process_env::ProcessEnv;
use pohunek_test_support::wait::{guard, wait_until};
use pohunek_test_support::workspace_root;
use protocol::{PackageId, PackageVersion, RuntimeId};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[path = "support/hermes_provider.rs"]
mod hermes_provider;
#[path = "support/interpreter.rs"]
mod interpreter;
#[path = "support/plugin_harness.rs"]
mod plugin_harness;
#[path = "../../daemon/tests/support/service_file.rs"]
mod service_file;
#[path = "support/setup_release.rs"]
mod setup_release;
#[path = "support/worker_identity_answers.rs"]
mod worker_identity_answers;

use hermes_provider::{write_home, HermesProvider};
use plugin_harness::{path_str, Harness};
use pohunek_test_support::catalog::{
    attestations_for, catalog_of, host_platform, root_of, signed, test_key, ANY_CORE, RUNTIME_API,
    WINDOW_END, WINDOW_START,
};
use worker_identity_answers::identity_answered_events;

/// Directory of the package, relative to the workspace root.
const PACKAGE_DIR: &str = "runtime-packages/hermes";

/// Compatibility lock of the package, relative to the workspace root.
const LOCK_PATH: &str = "compat/hermes/compatibility-lock.json";

/// Where release [`GOLDEN_TAG`] kept the built-in Hermes detection manifest,
/// relative to the workspace root; the golden's header names it.
const BUILTIN_MANIFEST: &str = "crates/daemon/src/detect/manifests/hermes.toml";

/// Where release [`GOLDEN_TAG`] kept the built-in Hermes descriptor, relative
/// to the workspace root; the golden's header names it.
const BUILTIN_DESCRIPTOR: &str = "crates/daemon/src/agent/builtin/hermes.toml";

/// Release whose built-in Hermes descriptor and manifest the goldens copy.
const GOLDEN_TAG: &str = "v0.34.2";

/// Golden copy of [`BUILTIN_DESCRIPTOR`] at [`GOLDEN_TAG`], relative to the
/// workspace root.
const GOLDEN_DESCRIPTOR: &str = "compat/hermes/builtin-v0.34/runtime.toml";

/// Golden copy of [`BUILTIN_MANIFEST`] at [`GOLDEN_TAG`], relative to the
/// workspace root.
const GOLDEN_MANIFEST: &str = "compat/hermes/builtin-v0.34/detect.toml";

/// The `active_turn_prompt` rule of the built-in copy at [`GOLDEN_TAG`].
const GOLDEN_ACTIVE_TURN_PROMPT: &str = "# Hermes staff symbol. The bottom-lines bound prevents old transcript chrome\n# from keeping the session working after the prompt returns to idle.\n[[rules]]\nid = \"active_turn_prompt\"\nstate = \"working\"\npriority = 700\nregion = \"bottom_non_empty_lines(8)\"\nline_regex = ['^\\s*⚕\\s+(?:❯|>|\\$|#|›|»|→)\\s*$']\n";

/// The one rule in which the package deliberately diverges from the built-in
/// copy: the staff prompt, bare or followed by the interrupt placeholder
/// Hermes paints into an empty composer during a turn, counts as working only
/// as the last non-empty line, so an old transcript prompt exposed by a partial
/// idle redraw never reads as a working frame (#1486, #1524).
const PACKAGE_ACTIVE_TURN_PROMPT: &str = "# Hermes staff symbol, and an empty composer shows the interrupt placeholder\n# after it (the compact layout, below 64 columns, drops the arrow). The empty\n# composer is always one row high, so a narrow terminal clips the placeholder\n# instead of wrapping it. The prompt must be the last non-empty line apart from\n# the rule chrome drawn below it: old transcript chrome that holds a staff\n# prompt neither keeps the session working after the prompt returns to idle nor\n# reads as a working frame while an idle redraw has erased and not yet\n# reprinted the lines below it.\n[[rules]]\nid = \"active_turn_prompt\"\nstate = \"working\"\npriority = 700\nregion = \"bottom_non_empty_lines(8)\"\nregex = ['(?:\\A|\\n)[ \\t]*⚕[ \\t]+(?:(?:❯|>|\\$|#|›|»|→)[ \\t]*(?:msg=interrupt[^\\n]*)?|msg=interrupt[^\\n]*)(?:\\n[ \\t]*─+[ \\t]*)*\\z']\n";

/// Package id the descriptor declares.
const PACKAGE_ID: &str = "pohunek.runtime.hermes";

/// Version of the package the descriptor declares.
const PACKAGE_VERSION: &str = "1.3.1";

/// Profile that pins the runtime package in the installation scenario.
const PROFILE: &str = "hermes-package-test";

/// The exact allowlisted operator payload of the closed sidecar.
const OPERATOR_PAYLOAD: [&str; 8] = [
    "plugin.yaml",
    "__init__.py",
    "cli.py",
    "hooks.py",
    "policy.py",
    "redact.py",
    "tools.py",
    "skills/pohunek/SKILL.md",
];

/// Operator skill path whose fixture bytes differ from the package directory's copy.
const SKILL_PATH: &str = "skills/pohunek/SKILL.md";

/// Line appended to the packaged skill so installed bytes identify their source.
const PACKAGE_SKILL_LINE: &str = "\n<!-- packaged by the hermes_package fixture -->\n";

/// Placeholder the operator `__init__.py` must contain exactly once.
const POLICY_TOKEN: &str = "__POHUNEK_POLICY_PATH__";

/// Error code of every Hermes operator action that needs a package while none is installed.
const NOT_INSTALLED: &str = "hermes_package_not_installed";

/// Name of the ownership marker in the managed plugin root.
const MARKER_NAME: &str = ".pohunek-owned.json";

/// Explicit opt-in for the real pinned Hermes package scenario.
const REAL_HERMES_VARIABLE: &str = "POHUNEK_HERMES_E2E";

/// Absolute executable path produced by `scripts/provision-hermes-compat`.
const HERMES_BINARY_VARIABLE: &str = "POHUNEK_HERMES_BIN";

/// The exact safe prompt submitted through the public session input command.
///
/// It does not contain [`REAL_TURN_RESPONSE`], so the response marker on the
/// screen can only come from the model reply, never from the echoed prompt.
const REAL_TURN_PROMPT: &str = "Reply with the Hermes package turn marker.";

/// Deterministic response emitted by the loopback Hermes provider.
const REAL_TURN_RESPONSE: &str = "HERMES_PACKAGE_TURN_OK";

/// Seconds the paused Hermes startup and its provider-named child may take to
/// meet the test-owned barrier. It bounds a hung real Hermes start instead of
/// letting the scenario wait forever; a cold Python import fits well within it.
const STARTUP_BARRIER_SECONDS: u64 = 20;

fn package_dir() -> PathBuf {
    workspace_root().join(PACKAGE_DIR)
}

fn read_toml(relative: &str) -> toml::Table {
    fs::read_to_string(workspace_root().join(relative))
        .expect("read the TOML file")
        .parse()
        .expect("the file is TOML")
}

/// Contents of the golden file `golden` below its header.
///
/// The header names `source`, the file the golden copies, and [`GOLDEN_TAG`];
/// the rest of the file is that source's bytes at the tag.
fn golden_body(golden: &str, source: &str) -> String {
    let text = fs::read_to_string(workspace_root().join(golden)).expect("read the golden");
    let header = format!(
        "# Golden copy of {source} at tag {GOLDEN_TAG}.\n\
         # Do not edit: the parity tests compare the runtime package with these bytes.\n\n"
    );
    text.strip_prefix(&header)
        .unwrap_or_else(|| panic!("{golden} starts with its header naming {source}"))
        .to_owned()
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// One operator payload file as the package directory holds it.
fn operator_file(path: &str) -> Vec<u8> {
    fs::read(package_dir().join("operator").join(path)).expect("read operator payload")
}

fn entry_mut<'a>(entries: &'a mut [ArchiveEntry], path: &str) -> &'a mut ArchiveEntry {
    entries
        .iter_mut()
        .find(|entry| entry.path == path)
        .unwrap_or_else(|| panic!("archive entry {path}"))
}

fn entry<'a>(entries: &'a [ArchiveEntry], path: &str) -> &'a [u8] {
    &entries
        .iter()
        .find(|entry| entry.path == path)
        .unwrap_or_else(|| panic!("archive entry {path}"))
        .contents
}

/// Replaces one operator payload file and its recorded digest in `operator.toml`.
fn replace_operator_file(entries: &mut [ArchiveEntry], path: &str, contents: Vec<u8>) {
    let payload = entry_mut(entries, &format!("operator/{path}"));
    let previous = sha256_hex(&payload.contents);
    let current = sha256_hex(&contents);
    payload.contents = contents;
    let sidecar = entry_mut(entries, "operator.toml");
    let text = String::from_utf8(sidecar.contents.clone()).expect("sidecar UTF-8");
    assert_eq!(text.matches(&previous).count(), 1, "one digest for {path}");
    sidecar.contents = text.replacen(&previous, &current, 1).into_bytes();
}

/// Sets the package version in the runtime descriptor.
fn set_version(entries: &mut [ArchiveEntry], version: &str) {
    let runtime = entry_mut(entries, "runtime.toml");
    let descriptor = String::from_utf8(runtime.contents.clone()).expect("descriptor UTF-8");
    let declared = format!("version = \"{PACKAGE_VERSION}\"");
    assert_eq!(descriptor.matches(&declared).count(), 1);
    runtime.contents = descriptor
        .replacen(&declared, &format!("version = \"{version}\""), 1)
        .into_bytes();
}

/// The package as archive entries, with a distinguishable operator skill.
fn package_entries() -> Vec<ArchiveEntry> {
    let root = package_dir();
    let mut entries = Vec::new();
    for (path, file) in [
        ("detect.toml", root.join("detect.toml")),
        ("runtime.toml", root.join("runtime.toml")),
        ("operator.toml", root.join("operator.toml")),
    ] {
        entries.push(ArchiveEntry {
            path: path.to_owned(),
            contents: fs::read(file).expect("read package file"),
            executable: false,
        });
    }
    for path in OPERATOR_PAYLOAD {
        entries.push(ArchiveEntry {
            path: format!("operator/{path}"),
            contents: operator_file(path),
            executable: false,
        });
    }
    let mut skill = operator_file(SKILL_PATH);
    skill.extend_from_slice(PACKAGE_SKILL_LINE.as_bytes());
    replace_operator_file(&mut entries, SKILL_PATH, skill);
    entries
}

/// Builds archive entries into their canonical archive and content digest.
fn archive_of(entries: &[ArchiveEntry]) -> (Vec<u8>, PackageDigest) {
    let bytes = build_archive(entries, &Limits::DEFAULT).expect("the package archive builds");
    let digest = read_archive(&bytes, &Limits::DEFAULT)
        .expect("the archive reads")
        .digest()
        .clone();
    (bytes, digest)
}

/// Builds the package directory into its canonical archive and content digest.
fn built_archive() -> (Vec<u8>, PackageDigest) {
    archive_of(&package_entries())
}

fn catalog_entry(version: &str, digest: &PackageDigest) -> CatalogEntry {
    let platform = host_platform();
    CatalogEntry {
        package_id: PackageId::parse(PACKAGE_ID).expect("package id"),
        runtime_id: RuntimeId::parse("hermes").expect("runtime id"),
        version: PackageVersion::parse(version).expect("package version"),
        digest: digest.clone(),
        runtime_api: RUNTIME_API,
        platforms: vec![platform.clone()],
        attestations: attestations_for(std::slice::from_ref(&platform)),
        core: ANY_CORE.to_owned(),
    }
}

/// Directory the harness's workers write their JSONL logs to.
fn worker_log_dir(harness: &Harness) -> PathBuf {
    harness.env.root().join("worker/state/pohunek/logs")
}

/// Starts a daemon whose host trusts the throwaway catalog signing key.
async fn trusted_harness(key: &ed25519_dalek::SigningKey) -> Harness {
    let trust = HostTrustAnchor::new(vec![root_of(key, WINDOW_START, WINDOW_END)], Vec::new())
        .expect("the test trust anchor");
    Harness::start_with_trust(CatalogTrust::Loaded(trust)).await
}

/// Writes `entries` as signed catalog `sequence` and returns the catalog path.
fn write_catalog(
    harness: &Harness,
    key: &ed25519_dalek::SigningKey,
    sequence: u64,
    entries: Vec<CatalogEntry>,
) -> PathBuf {
    let catalog = harness
        .env
        .root()
        .join(format!("runtime-catalog-{sequence}.json"));
    fs::write(
        &catalog,
        signed(key, catalog_of(sequence, WINDOW_END, entries)),
    )
    .expect("write the signed catalog");
    catalog
}

/// Writes one package archive below the harness root.
fn write_archive(harness: &Harness, name: &str, bytes: &[u8]) -> PathBuf {
    let archive = harness.env.root().join(name);
    fs::write(&archive, bytes).expect("write the package archive");
    archive
}

/// Installs a newer Hermes version, which the registry enables and selects.
async fn update_package(harness: &Harness, archive: &Path, catalog: &Path, digest: &PackageDigest) {
    let (code, updated) = harness
        .json(&[
            "plugin",
            "update",
            PACKAGE_ID,
            path_str(archive),
            "--catalog",
            path_str(catalog),
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "install Hermes package version: {updated:#}");
    assert_eq!(updated["ok"]["package"]["digest"], digest.as_str());
}

/// Selects one installed Hermes package version.
async fn select_package(harness: &Harness, digest: &PackageDigest) {
    let (code, selected) = harness
        .json(&["plugin", "select", PACKAGE_ID, "--digest", digest.as_str()])
        .await;
    assert_eq!(code, 0, "select Hermes package: {selected:#}");
}

/// Installs the assistant context package of `version` by digest, as the owner
/// does before the first `pohunek assistant`; with `update` it installs next to
/// the selected version and selects the new one, as `plugin update` does.
async fn install_assistant_context_package(
    harness: &Harness,
    dir: &Path,
    version: &str,
    update: bool,
) {
    let manifest = format!("schema = 1\nid = \"pohunek.context.assistant\"\nversion = \"{version}\"\nruntime_api = 1\nrequires = [\"package-context-v1\"]\n\n[context]\ndir = \"bundle\"\n");
    let context = [
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            contents: manifest.into_bytes(),
            executable: false,
        },
        ArchiveEntry {
            path: "bundle/index.md".to_owned(),
            contents: b"# Index\n".to_vec(),
            executable: false,
        },
        ArchiveEntry {
            path: "bundle/assistant/system.md".to_owned(),
            contents: b"---\ntype: PromptTemplate\nid: assistant/system\ntitle: Contract\ndescription: Fixture contract.\nsource_kind: manual\nintents: [help]\n---\n\n## Safety\n\n- Never print secrets.\n\n## Navigation\n\n1. Start at the index.\n".to_vec(),
            executable: false,
        },
    ];
    let (context_bytes, context_digest) = archive_of(&context);
    let context_archive = dir.join(format!("assistant-context-{version}.tar.zst"));
    fs::write(&context_archive, context_bytes).expect("write the context archive");
    let verb = if update { "update" } else { "install" };
    let mut arguments = vec!["plugin", verb];
    if update {
        arguments.push("pohunek.context.assistant");
    }
    arguments.extend([
        path_str(&context_archive),
        "--sha256",
        context_digest.as_str().trim_start_matches("sha256:"),
        "--yes",
    ]);
    let (code, installed) = harness.json(&arguments).await;
    assert_eq!(code, 0, "{installed}");
}

/// Reports which package the daemon selected for the reserved `hermes` id.
async fn selected_package(harness: &Harness, digest: &PackageDigest) {
    let (code, listed) = harness.json(&["plugin", "list"]).await;
    assert_eq!(code, 0, "{listed}");
    let packages = listed["ok"]["packages"].as_array().expect("package list");
    assert_eq!(packages.len(), 1, "{listed}");
    let package = &packages[0];
    assert_eq!(package["package"]["id"], PACKAGE_ID, "{listed}");
    assert_eq!(package["origin"], "official", "{listed}");
    assert_eq!(package["enabled"], true, "{listed}");
    assert_eq!(package["selected"], true, "{listed}");
    assert_eq!(package["digest"], digest.as_str(), "{listed}");
}

/// Removes one installed Hermes package version from the registry.
async fn uninstall_package(harness: &Harness, digest: &PackageDigest) {
    let (code, removed) = harness
        .json(&[
            "plugin",
            "uninstall",
            PACKAGE_ID,
            "--digest",
            digest.as_str(),
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "remove Hermes package: {removed:#}");
}

/// Installs `bytes` again through a fresh signed catalog `sequence`.
async fn reinstall_package(
    harness: &Harness,
    key: &ed25519_dalek::SigningKey,
    sequence: u64,
    bytes: &[u8],
    digest: &PackageDigest,
) {
    let archive = write_archive(harness, &format!("hermes-{sequence}.tar.zst"), bytes);
    let catalog = write_catalog(
        harness,
        key,
        sequence,
        vec![catalog_entry(PACKAGE_VERSION, digest)],
    );
    let (code, installed) = harness
        .json(&[
            "plugin",
            "install",
            path_str(&archive),
            "--catalog",
            path_str(&catalog),
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "reinstall Hermes package: {installed:#}");
    assert_eq!(installed["ok"]["package"]["digest"], digest.as_str());
}

/// Writes a profile pinned to the installed package and an isolated probe binary.
fn write_profile(harness: &Harness, digest: &PackageDigest, program: &Path) {
    harness.profile(
        PROFILE,
        &format!(
            "base = \"hermes\"\npackage = \"{PACKAGE_ID}\"\ndigest = \"{}\"\nprogram = \"{}\"\n",
            digest.as_str(),
            path_str(program),
        ),
    );
}

/// Makes a probe binary that prints one Hermes release banner.
fn write_probe(harness: &Harness, name: &str, banner: &str) -> PathBuf {
    let path = harness.env.root().join(name);
    write_executable(
        &path,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then printf '%s\\n' '{banner}'; exit 0; fi\nexit 97\n"
        ),
    )
    .expect("write the probe executable");
    path
}

/// Checks package version support through `pohunek host inspect`.
async fn inspect_profile_version(harness: &Harness, expected_version: &str, supported: bool) {
    let (code, host) = harness.json(&["host", "inspect", "local"]).await;
    assert_eq!(code, 0, "{host}");
    let runtime = host["ok"]["runtimes"]
        .as_array()
        .expect("runtime inventory")
        .iter()
        .find(|runtime| runtime["agent"] == PROFILE)
        .unwrap_or_else(|| panic!("host inventory contains {PROFILE}: {host}"));
    assert_eq!(runtime["available"], true, "{host}");
    assert_eq!(runtime["version"], expected_version, "{host}");
    assert_eq!(runtime["supported"], supported, "{host}");
}

/// Resolves the explicitly provisioned, private real Hermes executable.
fn require_real_hermes() -> PathBuf {
    assert_eq!(
        std::env::var(REAL_HERMES_VARIABLE).as_deref(),
        Ok("1"),
        "the real Hermes scenario needs {REAL_HERMES_VARIABLE}=1"
    );
    let path =
        PathBuf::from(std::env::var_os(HERMES_BINARY_VARIABLE).unwrap_or_else(|| {
            panic!("{HERMES_BINARY_VARIABLE} must name the provisioned Hermes")
        }));
    assert!(path.is_absolute(), "Hermes executable path is absolute");
    assert_eq!(
        fs::canonicalize(&path).expect("canonicalize pinned Hermes"),
        path,
        "Hermes executable path has no symlink components"
    );
    let metadata = fs::metadata(&path).expect("stat pinned Hermes");
    assert!(metadata.is_file(), "Hermes is a regular executable");
    assert!(
        metadata.permissions().mode() & 0o111 != 0,
        "Hermes is executable"
    );
    assert_eq!(
        metadata.permissions().mode() & 0o022,
        0,
        "Hermes is private"
    );
    assert!(
        metadata.uid() == 0 || metadata.uid() == nix::unistd::Uid::effective().as_raw(),
        "Hermes is owned by root or the test user"
    );
    path
}

/// The session worker journal for `session_id`, found below the private test root.
fn worker_journal(root: &Path, session_id: &str) -> Value {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(directory).expect("read private E2E state directory");
        for entry in entries {
            let entry = entry.expect("read private E2E state entry");
            let file_type = entry.file_type().expect("inspect private E2E state entry");
            if file_type.is_dir() {
                pending.push(entry.path());
                continue;
            }
            if !file_type.is_file() || entry.path().extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Ok(bytes) = fs::read(entry.path()) else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if value["schema_version"].is_number() && value["session_id"] == session_id {
                return value;
            }
        }
    }
    panic!("the real worker journal exists for the paused E2E session");
}

/// A pinned Hermes CLI command against the private Hermes home, with the
/// scenario's PATH and the loopback provider as its fail-closed proxy.
fn hermes_cli(
    harness: &Harness,
    hermes_bin: &Path,
    hermes_home: &Path,
    path: &str,
    provider: &HermesProvider,
) -> tokio::process::Command {
    let mut command = harness.env.tokio_command(hermes_bin);
    command.env("HERMES_HOME", hermes_home).env("PATH", path);
    command.envs(provider.proxy_env());
    command
}

/// The id of the one session in Hermes' own session store that holds the user
/// turn `prompt`, read through the pinned `hermes sessions export`.
///
/// This is the native conversation id as Hermes itself records it, so it is
/// independent of what the hook reporter told Pohunek.
async fn hermes_stored_session(mut export: tokio::process::Command, prompt: &str) -> String {
    export.args(["sessions", "export", "-", "--format", "jsonl"]);
    let output = guard("the pinned Hermes session export", export.output())
        .await
        .expect("run the pinned Hermes session export");
    assert!(
        output.status.success(),
        "Hermes session export succeeds: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let exported = String::from_utf8(output.stdout).expect("Hermes session export is UTF-8");
    let holding_turn: Vec<String> = exported
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("Hermes export line is JSON"))
        .filter(|session| {
            session["messages"].as_array().is_some_and(|messages| {
                messages
                    .iter()
                    .any(|message| message["role"] == "user" && message["content"] == prompt)
            })
        })
        .map(|session| {
            session["id"]
                .as_str()
                .expect("Hermes session id is a string")
                .to_owned()
        })
        .collect();
    let [id] = holding_turn.as_slice() else {
        panic!("exactly one stored Hermes session holds the turn: {holding_turn:?}");
    };
    id.clone()
}

/// Installs the built package through a throwaway signed catalog.
async fn install_official(
    harness: &Harness,
    key: &ed25519_dalek::SigningKey,
) -> (Vec<u8>, PackageDigest, PathBuf, PathBuf) {
    let (bytes, digest) = built_archive();
    let archive = write_archive(harness, "hermes.tar.zst", &bytes);
    let catalog = write_catalog(
        harness,
        key,
        1,
        vec![catalog_entry(PACKAGE_VERSION, &digest)],
    );

    let (code, installed) = harness
        .json(&[
            "plugin",
            "install",
            path_str(&archive),
            "--catalog",
            path_str(&catalog),
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "{installed}");
    assert_eq!(installed["ok"]["status"], "installed", "{installed}");
    assert_eq!(
        installed["ok"]["package"]["origin"], "official",
        "{installed}"
    );
    assert_eq!(installed["ok"]["package"]["digest"], digest.as_str());

    let archive_entries = read_archive(&bytes, &Limits::DEFAULT).expect("the archive reads");
    let paths: Vec<&str> = archive_entries
        .entries()
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(
        paths,
        [
            "detect.toml",
            "operator.toml",
            "operator/__init__.py",
            "operator/cli.py",
            "operator/hooks.py",
            "operator/plugin.yaml",
            "operator/policy.py",
            "operator/redact.py",
            "operator/skills/pohunek/SKILL.md",
            "operator/tools.py",
            "runtime.toml"
        ]
    );

    (bytes, digest, archive, catalog)
}

/// Requires the descriptor's version probe, as the daemon parses it from the
/// built package, to accept exactly the lock's `supported` range, and the lock
/// to name this package and runtime.
fn assert_supported_range_equals_the_lock(lock: &Value, locked_release: &str) {
    let (bytes, digest) = built_archive();
    let archive = read_archive(&bytes, &Limits::DEFAULT).expect("the archive reads");
    let definition = definition_from_archive(archive.entries(), &digest)
        .expect("the daemon accepts the package descriptor");
    let policy = definition
        .version_probe_policy()
        .expect("the descriptor declares a version probe");
    assert_eq!(
        definition.version_probe_parser().map(HandlerId::as_str),
        Some("semver-line-v1")
    );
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
        ProbeVersion::parse(locked_release).expect("the locked release is MAJOR.MINOR.PATCH");
    assert!(
        policy.supports(release),
        "the locked release lies in the supported range"
    );
    assert!(
        !policy.supports(
            policy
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

/// Checks the exact locked release, a later 0.x release and the first release
/// outside the range.
async fn assert_supported_boundary(
    harness: &Harness,
    digest: &PackageDigest,
    locked_release: &str,
    locked_banner: &str,
) {
    let supported_probe = write_probe(harness, "hermes-supported", locked_banner);
    write_profile(harness, digest, &supported_probe);
    inspect_profile_version(harness, locked_release, true).await;

    let later_probe = write_probe(harness, "hermes-later", "Hermes Agent v0.21.0 (2026.9.1)");
    write_profile(harness, digest, &later_probe);
    inspect_profile_version(harness, "0.21.0", true).await;

    let unsupported_probe = write_probe(harness, "hermes-next", "Hermes Agent v1.0.0 (future)");
    write_profile(harness, digest, &unsupported_probe);
    inspect_profile_version(harness, "1.0.0", false).await;
    write_profile(harness, digest, &supported_probe);
    inspect_profile_version(harness, locked_release, true).await;
}

/// Confirms unsigned reserved-id and corrupt archive inputs leave selection untouched.
async fn assert_failed_installs_preserve_selection(
    harness: &Harness,
    digest: &PackageDigest,
    bytes: &[u8],
    archive: &Path,
    catalog: &Path,
) {
    let (code, refused) = harness
        .json(&[
            "plugin",
            "install",
            path_str(archive),
            "--sha256",
            digest.as_str(),
            "--yes",
        ])
        .await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "package_runtime_not_claimable",
        "a correct digest cannot authorize a reserved runtime id: {refused}"
    );
    selected_package(harness, digest).await;

    let corrupt_archive = harness.env.root().join("hermes-corrupt.tar.zst");
    let mut corrupt_bytes = bytes.to_vec();
    corrupt_bytes[0] ^= 0xff;
    fs::write(&corrupt_archive, corrupt_bytes).expect("write the corrupt archive");
    let (code, refused) = harness
        .json(&[
            "plugin",
            "install",
            path_str(&corrupt_archive),
            "--catalog",
            path_str(catalog),
            "--yes",
        ])
        .await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "package_untrusted",
        "bytes the catalog does not list are refused before decoding: {refused}"
    );
    selected_package(harness, digest).await;
}

/// Every file below `root`, keyed by path, with its bytes and permission bits.
fn tree(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, u32)> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let path = entry.expect("directory entry").path();
            let metadata = fs::symlink_metadata(&path).expect("entry metadata");
            if metadata.is_dir() {
                pending.push(path);
            } else {
                let mode = metadata.permissions().mode() & 0o7777;
                files.insert(path.clone(), (fs::read(&path).expect("read file"), mode));
            }
        }
    }
    files
}

/// Snapshot of every file a Hermes lifecycle action may change.
#[derive(Debug, PartialEq, Eq)]
struct DiskState {
    plugins: BTreeMap<PathBuf, (Vec<u8>, u32)>,
    policies: BTreeMap<PathBuf, (Vec<u8>, u32)>,
}

/// A controlled Hermes 0.20.0 installation for the explicit default profile.
struct HermesFixture {
    hermes_home: PathBuf,
    plugin_root: PathBuf,
    policy_dir: PathBuf,
    hermes_bin: PathBuf,
    pohunek_bin: PathBuf,
    enable_failure: PathBuf,
    version_banner: PathBuf,
}

impl HermesFixture {
    fn new(env: &TestEnv) -> Self {
        let hermes_home = env.home().join(".hermes");
        let install_bin = env.root().join("hermes-install/venv/bin");
        let python_bin = env.root().join("hermes-install/python/bin");
        for directory in [
            hermes_home.join("profiles/default"),
            hermes_home.join("profiles"),
            hermes_home.clone(),
            install_bin.clone(),
            install_bin.parent().expect("venv parent").to_path_buf(),
            install_bin
                .parent()
                .expect("venv parent")
                .parent()
                .expect("install parent")
                .join("python"),
            python_bin.clone(),
        ] {
            fs::create_dir_all(&directory).expect("create Hermes fixture directory");
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
                .expect("set Hermes fixture directory mode");
        }
        write_executable(
            python_bin.join("python3"),
            format!("exec '{}' \"$@\"", interpreter::python().display()),
        )
        .expect("write controlled Hermes Python");
        symlink("../../python/bin/python3", install_bin.join("python3"))
            .expect("link contained Hermes Python runtime");

        let plugin_root = hermes_home.join("plugins/operators/pohunek");
        let state_file = env.root().join("hermes-plugin-state");
        let enable_failure = env.root().join("fail-hermes-enable");
        let version_banner = env.root().join("hermes-version-banner");
        fs::write(&state_file, "disabled\n").expect("initialize Hermes plugin state");
        fs::write(&version_banner, "Hermes Agent v0.20.0 (2026.8.3)\n")
            .expect("initialize the Hermes version banner");
        let hermes_bin = install_bin.join("hermes");
        write_executable(
            &hermes_bin,
            format!(
                "case \"$*\" in\n--version) /bin/cat '{}' ;;\n'plugins list --json') if [ -d '{}' ]; then printf '[{{\"name\":\"pohunek\",\"status\":\"%s\",\"source\":\"user\"}}]\\n' \"$(/bin/cat '{}')\"; else printf '%s\\n' '[]'; fi ;;\n'plugins enable pohunek --no-allow-tool-override') if [ -e '{}' ]; then /bin/rm -f '{}'; exit 90; fi; printf '%s\\n' enabled > '{}' ;;\n'plugins disable pohunek') printf '%s\\n' disabled > '{}' ;;\n*) exit 90 ;;\nesac",
                version_banner.display(),
                plugin_root.display(),
                state_file.display(),
                enable_failure.display(),
                enable_failure.display(),
                state_file.display(),
                state_file.display(),
            ),
        )
        .expect("write controlled Hermes executable");
        Self {
            hermes_home,
            plugin_root,
            policy_dir: env.state_home().join("pohunek/policies/hermes"),
            hermes_bin,
            pohunek_bin: bin_exe("pohunek"),
            enable_failure,
            version_banner,
        }
    }

    /// Makes `hermes --version` print `banner`.
    fn set_version_banner(&self, banner: &str) {
        fs::write(&self.version_banner, format!("{banner}\n"))
            .expect("write the Hermes version banner");
    }

    /// Arguments of one Hermes lifecycle action for the default profile.
    fn args<'a>(&'a self, action: &'a str) -> Vec<&'a str> {
        vec![
            "integration",
            action,
            "--agent",
            "hermes",
            "--hermes-profile",
            "default",
            "--hermes-bin",
            path_str(&self.hermes_bin),
        ]
    }

    fn install_args(&self) -> Vec<&str> {
        let mut args = self.args("install");
        args.extend([
            "--pohunek-bin",
            path_str(&self.pohunek_bin),
            "--access-mode",
            "manage",
            "--allow-host",
            "local",
        ]);
        args
    }

    async fn install(&self, harness: &Harness) -> Value {
        let (code, installed) = harness.json(&self.install_args()).await;
        assert_eq!(code, 0, "Hermes integration install: {installed:#}");
        installed["ok"].clone()
    }

    async fn update(&self, harness: &Harness) -> Value {
        let (code, updated) = harness.json(&self.args("update")).await;
        assert_eq!(code, 0, "Hermes integration update: {updated:#}");
        updated["ok"].clone()
    }

    async fn status(&self, harness: &Harness) -> Value {
        let (code, status) = harness.json(&self.args("status")).await;
        assert_eq!(code, 0, "Hermes integration status: {status:#}");
        status["ok"].clone()
    }

    /// Runs doctor, whose exit code reports health, and returns its envelope.
    async fn doctor(&self, harness: &Harness) -> Value {
        let (code, doctor) = harness.json(&self.args("doctor")).await;
        let healthy = doctor["ok"]["doctor"]["ok"] == true;
        assert_eq!(code, i32::from(!healthy), "doctor exit code: {doctor:#}");
        doctor["ok"].clone()
    }

    /// Runs `args`, which must fail with `code`, and returns the error object.
    async fn refused(&self, harness: &Harness, args: &[&str], code: &str, context: &str) -> Value {
        let (exit, refused) = harness.json(args).await;
        assert_eq!(exit, 1, "{context}: {refused:#}");
        assert_eq!(refused["err"]["code"], code, "{context}: {refused:#}");
        refused["err"].clone()
    }

    /// Refuses install and update with `code`, asserts nothing changed on disk,
    /// and returns the install error object.
    async fn refuses_install_and_update(
        &self,
        harness: &Harness,
        code: &str,
        context: &str,
    ) -> Value {
        let before = self.disk();
        let install = self.install_args();
        let refused = self.refused(harness, &install, code, context).await;
        assert_eq!(self.disk(), before, "{context}: install changed nothing");
        let update = self.args("update");
        let refused_update = self.refused(harness, &update, code, context).await;
        assert_eq!(self.disk(), before, "{context}: update changed nothing");
        assert_eq!(refused["recover"], refused_update["recover"], "{context}");
        refused
    }

    /// Refuses an install over an unrelated plugin directory and preserves it.
    async fn refuses_unowned_collision(&self, harness: &Harness) {
        fs::create_dir_all(&self.plugin_root).expect("create colliding plugin directory");
        for directory in [
            self.plugin_root.parent().expect("operator parent"),
            self.plugin_root.as_path(),
        ] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
                .expect("make plugin directory private");
        }
        let owner_file = self.plugin_root.join("owner-file");
        fs::write(&owner_file, b"preserve").expect("write unrelated plugin data");
        fs::set_permissions(&owner_file, fs::Permissions::from_mode(0o600))
            .expect("make collision file private");
        let install = self.install_args();
        self.refused(
            harness,
            &install,
            "hermes_plugin_collision",
            "unowned plugin collision",
        )
        .await;
        assert_eq!(
            fs::read(&owner_file).expect("preserved collision"),
            b"preserve"
        );
        fs::remove_dir_all(&self.plugin_root).expect("remove fixture collision");
    }

    /// A failed Hermes enable during update restores the previous files and state.
    async fn assert_failed_enable_rolls_back(&self, harness: &Harness) {
        let before = self.disk();
        fs::write(&self.enable_failure, b"fail").expect("arm one Hermes enable failure");
        let mut update = self.args("update");
        update.extend(["--access-mode", "full"]);
        self.refused(
            harness,
            &update,
            "hermes_command_failed",
            "a failed Hermes enable rolls the update back",
        )
        .await;
        assert!(
            !self.enable_failure.exists(),
            "the update attempted exactly the failing enable"
        );
        assert_eq!(
            self.disk(),
            before,
            "the rolled back update changed nothing"
        );
        assert_eq!(
            self.status(harness).await["enabled"],
            true,
            "the rollback restores the enabled plugin"
        );
    }

    fn disk(&self) -> DiskState {
        DiskState {
            plugins: tree(&self.hermes_home.join("plugins")),
            policies: tree(&self.policy_dir),
        }
    }

    fn marker(&self) -> Value {
        serde_json::from_slice(&fs::read(self.plugin_root.join(MARKER_NAME)).expect("read marker"))
            .expect("parse marker")
    }

    /// Rewrites the ownership marker in the shape a CLI that rendered the
    /// operator payload from its own binary wrote: marker `version` 1 records
    /// the eight-file inventory without the core reporter (whose file is
    /// removed) and no operator digest, version 2 records no `source`, version
    /// 3 records `source=embedded`, and none records a package. The asset
    /// checksums stay those of the installed files.
    fn write_embedded_marker(&self, version: u64) {
        let mut marker = self.marker();
        if version == 1 {
            marker = previous_inventory_marker(&marker);
            let reporter = self.plugin_root.join("_pohunek_reporter.py");
            if reporter.exists() {
                fs::remove_file(reporter).expect("remove the reporter absent from version 1");
            }
        }
        let fields = marker.as_object_mut().expect("marker object");
        fields.remove("package_id");
        fields.remove("package_digest");
        fields.insert("version".to_owned(), Value::from(version));
        match version {
            1 => {}
            2 => {
                fields.remove("source");
            }
            3 => {
                fields.insert("source".to_owned(), Value::from("embedded"));
            }
            _ => panic!("no embedded marker version {version}"),
        }
        let path = self.plugin_root.join(MARKER_NAME);
        fs::write(
            &path,
            serde_json::to_vec_pretty(&marker).expect("serialize marker"),
        )
        .expect("write embedded marker");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("private marker");
    }

    /// The canonical path of the only policy file, which the installer derives
    /// from the state home.
    fn policy_path(&self) -> PathBuf {
        let policies: Vec<_> = fs::read_dir(&self.policy_dir)
            .expect("read policy directory")
            .map(|entry| entry.expect("policy entry").path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect();
        assert_eq!(policies.len(), 1, "exactly one installed policy");
        fs::canonicalize(&policies[0]).expect("canonical policy path")
    }
}

/// One doctor check as `(status, recovery_hint)`.
fn check<'a>(envelope: &'a Value, code: &str) -> (&'a str, &'a str) {
    let check = envelope["doctor"]["checks"]
        .as_array()
        .expect("doctor checks")
        .iter()
        .find(|check| check["code"] == code)
        .unwrap_or_else(|| panic!("doctor check {code}: {envelope:#}"));
    (
        check["status"].as_str().expect("check status"),
        check["recovery_hint"].as_str().expect("check hint"),
    )
}

/// The `provenance` an envelope reports for a package-backed install of `digest`.
fn package_provenance(digest: &PackageDigest) -> Value {
    serde_json::json!({
        "source": "package",
        "package_id": PACKAGE_ID,
        "package_digest": digest.as_str(),
    })
}

/// The `provenance` an envelope reports for an install from the CLI's sidecar.
fn embedded_provenance() -> Value {
    serde_json::json!({ "source": "embedded" })
}

/// Asserts that status and doctor both report `expected` as the recorded source.
async fn assert_reported_provenance(
    harness: &Harness,
    hermes: &HermesFixture,
    expected: &Value,
    context: &str,
) {
    let status = hermes.status(harness).await;
    assert_eq!(&status["provenance"], expected, "{context}: {status:#}");
    let doctor = hermes.doctor(harness).await;
    assert_eq!(&doctor["provenance"], expected, "{context}: {doctor:#}");
}

/// Runs update and asserts that its result, status, and doctor report `expected`.
async fn assert_update_reports(
    harness: &Harness,
    hermes: &HermesFixture,
    expected: &Value,
    context: &str,
) {
    let updated = hermes.update(harness).await;
    assert_eq!(&updated["provenance"], expected, "{context}: {updated:#}");
    assert_reported_provenance(harness, hermes, expected, context).await;
}

/// Asserts the source findings that status and doctor report for one state.
async fn assert_source_findings(
    harness: &Harness,
    hermes: &HermesFixture,
    missing: bool,
    error: Option<&str>,
    context: &str,
) {
    let status = hermes.status(harness).await;
    if error.is_some() {
        assert_eq!(
            status["outdated"], false,
            "{context}: source loss is not outdated"
        );
    }
    assert_eq!(
        status["package_source_missing"], missing,
        "{context}: {status:#}"
    );
    assert_eq!(
        status["package_source_error"],
        error.map_or(Value::Null, Value::from),
        "{context}: {status:#}"
    );
    let doctor = hermes.doctor(harness).await;
    assert_eq!(
        doctor["package_source_missing"], missing,
        "{context}: {doctor:#}"
    );
    assert_eq!(
        doctor["package_source_error"],
        error.map_or(Value::Null, Value::from),
        "{context}: {doctor:#}"
    );
    let (source, _) = check(&doctor, "asset_source");
    assert_eq!(
        source,
        if error.is_some() { "fail" } else { "pass" },
        "{context}: asset_source fails exactly when a source error exists: {doctor:#}"
    );
    if error.is_some() {
        assert_eq!(
            doctor["outdated"], false,
            "{context}: source loss is not outdated"
        );
        assert_ne!(
            check(&doctor, "asset_current").0,
            "fail",
            "{context}: doctor does not offer an update that cannot succeed: {doctor:#}"
        );
        assert_eq!(
            check(&doctor, "hermes_version").0,
            "not_run",
            "{context}: without a package range the version is not judged: {doctor:#}"
        );
        assert_eq!(doctor["doctor"]["ok"], false, "{context}");
    }
}

/// Doctor's `asset_source` hint is the recovery install and update report.
async fn assert_source_hint(harness: &Harness, hermes: &HermesFixture, code: &str) {
    let doctor = hermes.doctor(harness).await;
    let install = hermes.install_args();
    let refused = hermes
        .refused(harness, &install, code, "install refusal for the hint")
        .await;
    assert_eq!(
        check(&doctor, "asset_source").1,
        refused["recover"].as_str().expect("recovery hint"),
        "{doctor:#}"
    );
}

/// With no Hermes package installed, install and update refuse with the typed
/// error and change nothing, status and doctor report it, and its hint names
/// the official package install.
async fn assert_package_not_installed(
    harness: &Harness,
    hermes: &HermesFixture,
    recorded_package: bool,
    context: &str,
) {
    let refused = hermes
        .refuses_install_and_update(harness, NOT_INSTALLED, context)
        .await;
    assert_source_findings(
        harness,
        hermes,
        recorded_package,
        Some(NOT_INSTALLED),
        context,
    )
    .await;
    assert_eq!(refused["class"], "configuration", "{context}: {refused:#}");
    let install_step = protocol::official_package_install_only_step(&RuntimeId::hermes());
    assert!(
        refused["recover"]
            .as_str()
            .is_some_and(|hint| hint.starts_with(&install_step)),
        "{context}: the hint names the official package install: {refused:#}"
    );
    assert!(
        !refused["recover"]
            .as_str()
            .is_some_and(|hint| hint.contains("plugin enable")),
        "{context}: no installed package exists to enable: {refused:#}"
    );
    assert_source_hint(harness, hermes, NOT_INSTALLED).await;
}

/// A barrier failure lists the worker's identity latency events and nothing else.
#[test]
fn a_barrier_failure_report_lists_the_workers_identity_latency_events_without_payload() {
    let logs = pohunek_test_support::tempdir().expect("log directory");
    let answered = |answer_us: u64| {
        serde_json::json!({"fields": {
            "message": "identity report answered in {identity.answer_us} us, journal write {identity.persist_us} us",
            "identity.accepted": true, "identity.delivered": true,
            "identity.lock_wait_us": 7, "identity.persist_us": 40, "identity.answer_us": answer_us,
        }})
        .to_string()
    };
    let noise = serde_json::json!({"fields": {
        "message": "background snapshot cleared: {background.reason}", "secret": "must-not-print",
    }})
    .to_string();
    let lines: Vec<String> = (0..40).map(&answered).collect();
    fs::write(
        logs.path().join("pohunek-session-s-1.jsonl"),
        format!("{noise}\n{}\n", lines.join("\n")),
    )
    .expect("write worker log");

    let events = identity_answered_events(logs.path());

    assert_eq!(
        events[0],
        "worker identity answers: 32 shown, 8 earlier omitted"
    );
    assert_eq!(events.len(), 33);
    assert_eq!(
        events[32],
        "worker event: identity answered accepted=Some(true) delivered=Some(true) lock_wait_us=Some(7) persist_us=Some(40) answer_us=Some(39)"
    );
    assert!(!events.join("\n").contains("must-not-print"));
    assert_eq!(
        identity_answered_events(&logs.path().join("missing"))[0],
        "worker identity answers: log directory unavailable"
    );
}

/// Verifies the installed official Hermes package and its failure boundaries.
#[tokio::test]
async fn the_signed_hermes_package_is_selected_and_failed_installs_preserve_it() {
    let strip_package_specific_fields = |mut table: toml::Table| {
        let runtime = table
            .get_mut("runtime")
            .and_then(toml::Value::as_table_mut)
            .expect("a [runtime] table");
        assert!(runtime.remove("detect_manifest").is_some());
        assert!(runtime.remove("version_probe").is_some());
        // The package version moves with every package release; the golden
        // keeps the built-in descriptor's own.
        assert!(table.remove("version").is_some());
        // The placement feature exists only in the package descriptor.
        table.remove("requires");
        table.remove("placement");
        // The frozen built-in descriptor declares fork data the package
        // does not carry.
        table.remove("fork");
        if let Some(reference) = table
            .get_mut("native_reference")
            .and_then(toml::Value::as_table_mut)
        {
            reference.remove("assign_fork");
        }
        table
    };
    let golden_descriptor: toml::Table = golden_body(GOLDEN_DESCRIPTOR, BUILTIN_DESCRIPTOR)
        .parse()
        .expect("the golden descriptor is TOML");
    let mut package =
        strip_package_specific_fields(read_toml(&format!("{PACKAGE_DIR}/runtime.toml")));
    // `ready` and `startup_grace_ms` are the keys the package declares that the
    // v0.34 built-in descriptor does not: the built-in relied on the
    // bracketed-paste enable signal and on the host's grace alone.
    let input = package
        .get_mut("input")
        .and_then(toml::Value::as_table_mut)
        .expect("an [input] table");
    assert_eq!(
        input.remove("ready").as_ref().and_then(toml::Value::as_str),
        Some("screen_idle"),
        "the rendered Hermes prompt is its only input readiness signal"
    );
    assert!(
        input
            .remove("startup_grace_ms")
            .and_then(|grace| grace.as_integer())
            .is_some_and(|grace| grace > 0),
        "Hermes declares the grace a first start after install needs"
    );
    assert_eq!(package, strip_package_specific_fields(golden_descriptor));

    let package_manifest =
        fs::read_to_string(package_dir().join("detect.toml")).expect("package manifest");
    assert_eq!(
        package_manifest,
        golden_body(GOLDEN_MANIFEST, BUILTIN_MANIFEST)
            .replace(GOLDEN_ACTIVE_TURN_PROMPT, PACKAGE_ACTIVE_TURN_PROMPT),
        "the package differs from the built-in copy only in `active_turn_prompt`"
    );

    let lock: Value = serde_json::from_slice(
        &fs::read(workspace_root().join(LOCK_PATH)).expect("read compatibility lock"),
    )
    .expect("the compatibility lock is JSON");
    let locked_release = lock["upstream"]["release"]
        .as_str()
        .expect("locked release");
    assert_eq!(locked_release, "0.20.0");
    assert_supported_range_equals_the_lock(&lock, locked_release);
    let locked_banner = lock["cli_checks"]
        .as_array()
        .expect("CLI checks")
        .iter()
        .find(|check| check["id"] == "version")
        .and_then(|check| check["required_text"][0].as_str())
        .expect("the lock has a required version banner");

    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (bytes, digest, archive, catalog) = install_official(&harness, &key).await;
    selected_package(&harness, &digest).await;
    assert_supported_boundary(&harness, &digest, locked_release, locked_banner).await;
    assert_failed_installs_preserve_selection(&harness, &digest, &bytes, &archive, &catalog).await;
    harness.stop().await;
}

/// Runs one pinned Hermes turn through the selected official package and the public PTY API.
#[tokio::test]
#[ignore = "needs a real `hermes` from a provisioned stage; set POHUNEK_HERMES_E2E=1 and POHUNEK_HERMES_BIN, then use --ignored"]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end scenario asserts the package-to-screen boundary"
)]
async fn a_real_hermes_turn_uses_the_selected_package_and_public_session_screen() {
    let _process_env = ProcessEnv::lock();
    let hermes_bin = require_real_hermes();
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, digest, _, _) = install_official(&harness, &key).await;
    selected_package(&harness, &digest).await;

    let hermes_home = harness.env.root().join("hermes-home");
    let provider = HermesProvider::start(REAL_TURN_RESPONSE);
    write_home(&hermes_home, &provider);
    let probe_dir = harness.env.root().join("python-probe");
    fs::create_dir_all(&probe_dir).expect("create private Python probe directory");
    let hermes_operator_root = hermes_home.join("plugins/operators");
    let child_bin = harness.env.root().join("provider-child-bin");
    fs::create_dir_all(&child_bin).expect("create provider child fixture");
    let hermes_python = hermes_bin
        .parent()
        .expect("Hermes bin directory")
        .join("python");
    symlink(
        hermes_bin
            .parent()
            .expect("Hermes bin directory")
            .parent()
            .expect("Hermes virtual environment")
            .join("lib"),
        harness.env.root().join("lib"),
    )
    .expect("make the provisioned Python libraries available beside the child interpreter");
    let mut python_probe = tokio::process::Command::new(&hermes_python);
    python_probe
        .env_clear()
        .args(["-c", "import site; print(site.getsitepackages()[0])"]);
    let python_probe = guard(
        "the provisioned Hermes Python site-packages query",
        python_probe.output(),
    )
    .await
    .expect("query provisioned Hermes Python site-packages");
    assert!(
        python_probe.status.success(),
        "query provisioned Hermes Python site-packages"
    );
    let python_site_packages = PathBuf::from(
        String::from_utf8(python_probe.stdout)
            .expect("Hermes Python site-packages path is UTF-8")
            .trim(),
    );
    assert!(python_site_packages.is_absolute());
    let child_hermes = child_bin.join("hermes");
    fs::copy(&hermes_python, &child_hermes)
        .expect("copy the Hermes Python interpreter as a provider-named executable");
    fs::copy(
        hermes_bin
            .parent()
            .expect("Hermes bin directory")
            .parent()
            .expect("Hermes virtual environment")
            .join("pyvenv.cfg"),
        child_bin.join("pyvenv.cfg"),
    )
    .expect("copy the provisioned Hermes virtual-environment configuration");
    fs::set_permissions(&child_hermes, fs::Permissions::from_mode(0o700))
        .expect("make provider-named child executable private");
    let barrier = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind the test-owned startup barrier");
    let barrier_address = barrier.local_addr().expect("read startup barrier address");
    let probe_marker = harness.env.root().join("python-probe-loaded");
    let one_shot_marker = harness.env.root().join("python-probe-consumed");
    let child_marker = harness.env.root().join("provider-child-status");
    let child_script = harness.env.root().join("provider-child.py");
    fs::write(
        &child_script,
        format!(
            r"import json, os, sys
def actual_executable():
    if sys.platform == 'linux':
        return os.readlink('/proc/self/exe')
    return sys.executable
with open({child_marker:?}, 'w', encoding='ascii') as status:
    status.write('started\n')
try:
    from pohunek._pohunek_reporter import Reporter
    import socket
    reporter = Reporter('hermes')
    def blocking_send(endpoint, message):
        # The subject is the worker's verdict on the claim, so the child waits
        # for that answer without the reporter's hook budget; the test's own
        # startup barrier bounds the wait.
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            client.connect(endpoint)
            client.sendall((json.dumps(message, separators=(',', ':')) + '\n').encode('utf-8'))
            response = bytearray()
            while b'\n' not in response:
                chunk = client.recv(4096)
                if not chunk:
                    break
                response.extend(chunk)
        return json.loads(bytes(response).split(b'\n', 1)[0]) if response else None
    identity_responses = []
    send_errors = []
    def capture_worker_identity(endpoint, message):
        try:
            response = blocking_send(endpoint, message)
        except BaseException as send_error:
            send_errors.append(type(send_error).__name__)
            raise
        if endpoint == reporter._worker_socket and message.get('type') == 'identity_report':
            identity_responses.append(response)
        return response
    reporter._send = capture_worker_identity
    with open({child_marker:?}, 'a', encoding='ascii') as status:
        status.write('reporter_active=' + str(reporter.active) + '\n')
        status.write('executable=' + os.path.basename(actual_executable()) + '\n')
    reporter.identity('s4b-provider-child-spoof')
    if not identity_responses:
        raise RuntimeError('the worker did not answer the identity report; send errors=' + ','.join(send_errors) + '; reporter failures=' + str(reporter.failures) + '; worker sends=' + json.dumps(reporter.worker_sends))
    claim_response = identity_responses[-1]
    barrier = socket.create_connection(({host:?}, {port}), timeout={STARTUP_BARRIER_SECONDS})
    barrier.sendall((str(os.getpid()) + ' ' + str(reporter.active) + ' ' + str(reporter.failures) + ' ' + os.path.basename(actual_executable()) + ' ' + str(os.getppid()) + ' ' + str(claim_response.get('launch_identity_accepted')) + ' ' + str(claim_response.get('launch_identity_status')) + '\n').encode('ascii'))
    barrier.recv(1)
    barrier.close()
except BaseException as error:
    with open({child_marker:?}, 'a', encoding='ascii') as status:
        status.write('error=' + type(error).__name__ + ': ' + str(error) + '\n')
    raise
",
            child_marker = child_marker.to_string_lossy(),
            host = barrier_address.ip().to_string(),
            port = barrier_address.port(),
        ),
    )
    .expect("write test-owned Python provider child");
    let sitecustomize = format!(
        r"import os, subprocess, sys
open({probe_marker:?}, 'a', encoding='ascii').write('argv0=' + os.path.basename(sys.argv[0]) + ';version_flag=' + str(any(arg in ('--version', 'version', '-V', '--help', '-h') for arg in sys.argv[1:])) + ';argc=' + str(len(sys.argv)) + '\n')
if os.environ.get('HERMES_TEST_CHILD_PROBE') == '1' and not any(arg in ('--version', 'version', '-V', '--help', '-h') for arg in sys.argv[1:]):
    try:
        marker_fd = os.open({one_shot_marker:?}, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    except FileExistsError:
        marker_fd = None
    if marker_fd is not None:
        os.close(marker_fd)
        try:
            child = subprocess.Popen([{child_hermes:?}, {child_script:?}], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, close_fds=True)
            open({child_marker:?}, 'a', encoding='ascii').write('spawned\n')
            child.wait(timeout={STARTUP_BARRIER_SECONDS})
        except BaseException as error:
            open({child_marker:?}, 'a', encoding='ascii').write('parent_error=' + type(error).__name__ + '\n')
            raise
",
        child_hermes = child_hermes.to_string_lossy(),
        child_script = child_script.to_string_lossy(),
        probe_marker = probe_marker.to_string_lossy(),
        one_shot_marker = one_shot_marker.to_string_lossy(),
        child_marker = child_marker.to_string_lossy(),
    );
    fs::write(probe_dir.join("sitecustomize.py"), sitecustomize)
        .expect("write test-owned Python startup probe");
    let path = format!(
        "{}:/usr/bin:/bin",
        hermes_bin.parent().expect("Hermes bin directory").display()
    );
    let mut proxy_env = String::new();
    for (name, value) in provider.proxy_env() {
        writeln!(proxy_env, "{name} = \"{value}\"").expect("write to a string");
    }
    harness.profile(
        PROFILE,
        &format!(
            "base = \"hermes\"\npackage = \"{PACKAGE_ID}\"\ndigest = \"{}\"\nprogram = \"{}\"\n[env]\nHERMES_HOME = \"{}\"\nPATH = \"{}\"\nPYTHONPATH = \"{}:{}:{}\"\nHERMES_TEST_CHILD_PROBE = \"1\"\nDBUS_SESSION_BUS_ADDRESS = \"unix:path={}/unreachable-dbus\"\n{}",
            digest.as_str(),
            path_str(&hermes_bin),
            path_str(&hermes_home),
            path,
            path_str(&probe_dir),
            path_str(&hermes_operator_root),
            path_str(&python_site_packages),
            path_str(harness.env.root()),
            proxy_env,
        ),
    );

    inspect_profile_version(&harness, "0.20.0", true).await;

    let install = harness
        .json(&[
            "integration",
            "install",
            "--agent",
            "hermes",
            "--hermes-home",
            path_str(&hermes_home),
            "--hermes-bin",
            path_str(&hermes_bin),
            "--pohunek-bin",
            path_str(&bin_exe("pohunek")),
            "--access-mode",
            "manage",
            "--allow-host",
            "local",
        ])
        .await;
    assert_eq!(
        install.0, 0,
        "install package operator plugin: {}",
        install.1
    );
    let plugin_root = hermes_operator_root.join("pohunek");
    let marker: Value = serde_json::from_slice(
        &fs::read(plugin_root.join(".pohunek-owned.json")).expect("package marker"),
    )
    .expect("package marker JSON");
    assert_eq!(marker["source"], "package");
    assert_eq!(marker["package_id"], PACKAGE_ID);
    assert_eq!(
        marker["package_digest"],
        digest.as_str().trim_start_matches("sha256:")
    );
    let installed_skill = fs::read(plugin_root.join(SKILL_PATH)).expect("read installed skill");
    assert_eq!(
        installed_skill,
        entry(&package_entries(), &format!("operator/{SKILL_PATH}")),
        "the real Hermes plugin receives the skill of the selected package"
    );
    assert_ne!(
        installed_skill,
        operator_file(SKILL_PATH),
        "the installed skill comes from the fixture archive, not the package directory"
    );
    let mut plugin_list = hermes_cli(&harness, &hermes_bin, &hermes_home, &path, &provider);
    plugin_list.args(["plugins", "list", "--json"]);
    let plugin_list = guard("the pinned Hermes plugin list", plugin_list.output())
        .await
        .expect("list installed Hermes plugins");
    assert!(
        plugin_list.status.success(),
        "Hermes plugin list succeeds: {}",
        String::from_utf8_lossy(&plugin_list.stderr)
    );
    let plugins: Value = serde_json::from_slice(&plugin_list.stdout).expect("Hermes plugin list");
    assert!(
        plugins.as_array().is_some_and(|entries| {
            entries
                .iter()
                .any(|plugin| plugin["name"] == "pohunek" && plugin["status"] == "enabled")
        }),
        "the package-sourced Pohunek plugin is enabled: {plugins}"
    );

    let cwd = harness.env.cwd().to_path_buf();
    let mut launch = harness.env.tokio_command(bin_exe("pohunek"));
    launch
        .args([
            "session",
            "new",
            "--agent",
            PROFILE,
            "--cwd",
            path_str(&cwd),
            "--name",
            "hermes-package-turn",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut launch = launch.spawn().expect("start Hermes session launch");
    let Ok(accepted) = tokio::time::timeout(
        std::time::Duration::from_secs(STARTUP_BARRIER_SECONDS),
        barrier.accept(),
    )
    .await
    else {
        // A launch that already exited cannot be killed; its output is still collected.
        // lifecycle-result-allowed: #1601 a launch that already exited cannot be killed
        let _ = launch.kill().await;
        let output = guard("the stopped session launch", launch.wait_with_output())
            .await
            .expect("collect failed launch");
        panic!(
            "Python startup probe did not reach its barrier; probe={}, launch_exit={:?}, \
             launch_stdout={}, launch_stderr={}, child_status={}, provider: {}\n{}",
            fs::read_to_string(&probe_marker).unwrap_or_else(|_| "not imported".to_owned()),
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            fs::read_to_string(&child_marker).unwrap_or_else(|_| "not started".to_owned()),
            provider.diagnostics(),
            identity_answered_events(&worker_log_dir(&harness)).join("\n"),
        );
    };
    let (mut probe, _) = accepted.expect("accept startup probe");
    let child_pid = guard("the provider child claim line", async {
        let mut line = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            probe
                .read_exact(&mut byte)
                .await
                .expect("read provider child pid");
            if byte[0] == b'\n' {
                break line;
            }
            line.push(byte[0]);
        }
    })
    .await;
    let child_claim = String::from_utf8(child_pid).expect("provider child claim text");
    let mut child_claim = child_claim.split_ascii_whitespace();
    let child_pid = child_claim.next().expect("provider child pid");
    assert!(child_pid.bytes().all(|byte| byte.is_ascii_digit()));
    let reporter_active = child_claim.next().expect("child reporter active state");
    let reporter_failures = child_claim.next().expect("child reporter failure count");
    let child_executable = child_claim.next().expect("child executable basename");
    let child_parent_pid = child_claim.next().expect("child parent pid");
    let child_launch_accepted = child_claim.next().expect("worker launch acceptance");
    let child_launch_status = child_claim.next().expect("worker launch status");
    assert_eq!(
        reporter_active, "True",
        "child reporter has the worker identity context"
    );
    assert_eq!(
        reporter_failures, "0",
        "child identity report was delivered"
    );
    assert_eq!(
        child_executable, "hermes",
        "child executable has provider basename"
    );
    assert_eq!(
        child_launch_accepted, "False",
        "the worker rejects the provider-named descendant as launch identity"
    );
    assert_eq!(child_launch_status, "rejected");
    assert!(
        child_claim.next().is_none(),
        "child claim has no extra fields"
    );
    let listed = wait_until("the paused Hermes session registration", || async {
        provider.assert_healthy();
        let (code, sessions) = harness.json(&["session", "list"]).await;
        assert_eq!(
            code, 0,
            "list sessions while Hermes startup is paused: {sessions}"
        );
        sessions["ok"]
            .as_array()?
            .iter()
            .find(|session| session["name"] == "hermes-package-turn")
            .and_then(|session| session["id"].as_str())
            .map(str::to_owned)
    })
    .await;
    let (code, paused_inspect) = harness.json(&["session", "inspect", &listed]).await;
    assert_eq!(code, 0, "inspect paused Hermes session: {paused_inspect}");
    assert!(
        paused_inspect["ok"]["native_session_id"].is_null(),
        "the provider-named child claim must not become durable before the root reports"
    );
    assert_eq!(
        child_parent_pid,
        paused_inspect["ok"]["pid"]
            .as_u64()
            .expect("PTY root pid")
            .to_string(),
        "the provider-named reporter is a direct child of the PTY root"
    );
    assert_ne!(child_pid, child_parent_pid);
    let journal = worker_journal(harness.env.root(), &listed);
    assert!(
        journal["launch_identity"].is_null(),
        "the durable worker journal does not accept the provider-named child"
    );
    let child = child_pid.parse::<u32>().expect("child pid");
    assert!(
        journal["pending_launch_claims"]
            .as_array()
            .is_none_or(|claims| claims
                .iter()
                .all(|claim| claim["identity"]["process"]["pid"] != child)),
        "the frozen-root rule refuses the child's claim without keeping it pending: {}",
        journal["pending_launch_claims"]
    );
    probe
        .write_all(&[1])
        .await
        .expect("release the test-owned startup barrier");
    drop(probe);
    let launched_output = guard("the Hermes session launch", launch.wait_with_output())
        .await
        .expect("finish Hermes session launch");
    let code = launched_output
        .status
        .code()
        .expect("session launch exit code");
    let launched: Value = serde_json::from_slice(&launched_output.stdout).unwrap_or_else(|error| {
        panic!(
            "session launch JSON ({error}): {}",
            String::from_utf8_lossy(&launched_output.stdout)
        )
    });
    assert_eq!(
        code,
        0,
        "launch package-pinned Hermes: {launched}; sessions: {}; provider: {}",
        harness.json(&["session", "list"]).await.1,
        provider.diagnostics()
    );
    let session_id = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    assert_eq!(launched["ok"]["agent_base"], "hermes");

    let (code, initial_screen) = harness.json(&["session", "screen", &session_id]).await;
    assert_eq!(code, 0, "read initial Hermes screen: {initial_screen}");
    let (code, initial_inspect) = harness.json(&["session", "inspect", &session_id]).await;
    assert_eq!(code, 0, "inspect initial Hermes session: {initial_inspect}");
    assert_eq!(initial_inspect["ok"]["agent_base"], "hermes");
    wait_until("the real Hermes welcome screen", || async {
        provider.assert_healthy();
        let (code, screen) = harness.json(&["session", "screen", &session_id]).await;
        assert_eq!(code, 0, "read Hermes screen: {screen}");
        let visible = screen["ok"]["visible_lines"]
            .as_array()
            .expect("visible Hermes lines");
        visible
            .iter()
            .filter_map(Value::as_str)
            .any(|line| line.contains("Welcome to Hermes Agent!"))
            .then_some(())
    })
    .await;

    let (code, sent) = harness
        .json(&["session", "input", &session_id, REAL_TURN_PROMPT])
        .await;
    assert_eq!(code, 0, "submit safe Hermes prompt: {sent}");
    wait_until("the model response in the public Hermes screen", || async {
        provider.assert_healthy();
        let (code, screen) = harness.json(&["session", "screen", &session_id]).await;
        assert_eq!(code, 0, "read Hermes response screen: {screen}");
        let visible = screen["ok"]["visible_lines"]
            .as_array()
            .expect("visible Hermes lines");
        visible
            .iter()
            .filter_map(Value::as_str)
            .any(|line| line.contains(REAL_TURN_RESPONSE))
            .then_some(())
    })
    .await;
    wait_until("the real Hermes session to become idle", || async {
        provider.assert_healthy();
        let (code, inspected) = harness.json(&["session", "inspect", &session_id]).await;
        assert_eq!(code, 0, "inspect Hermes session: {inspected}");
        (inspected["ok"]["activity"] == "idle").then_some(())
    })
    .await;
    provider.assert_turn(REAL_TURN_PROMPT);
    let native_id = hermes_stored_session(
        hermes_cli(&harness, &hermes_bin, &hermes_home, &path, &provider),
        REAL_TURN_PROMPT,
    )
    .await;
    let (code, reported) = harness.json(&["session", "inspect", &session_id]).await;
    assert_eq!(code, 0, "inspect reported Hermes identity: {reported}");
    assert_eq!(
        reported["ok"]["native_session_id"], native_id,
        "the installed Hermes reporter supplies the conversation id Hermes stored the turn under"
    );
    assert_ne!(
        native_id, "s4b-provider-child-spoof",
        "the descendant identity claim must not replace the real Hermes root identity"
    );
    let journal = worker_journal(harness.env.root(), &session_id);
    let launch_identity = &journal["launch_identity"];
    assert_eq!(
        launch_identity["provider"], "hermes",
        "the worker accepts the Hermes root's launch claim: {}",
        journal["pending_launch_claims"]
    );
    assert_eq!(
        launch_identity["process"]["pid"], reported["ok"]["pid"],
        "the accepted launch process is the PTY root running the frozen entrypoint"
    );
    assert_eq!(
        launch_identity["native_reference"], native_id,
        "the hook-reported native reference is the accepted launch reference"
    );

    let (code, stopped) = harness.json(&["session", "stop", &session_id]).await;
    assert_eq!(code, 0, "stop Hermes session: {stopped}");
    let (code, resumed) = harness.json(&["session", "resume", &session_id]).await;
    assert_eq!(
        code, 0,
        "resume the reported Hermes conversation: {resumed}"
    );
    wait_until("the resumed Hermes session to become idle", || async {
        provider.assert_healthy();
        let (code, inspected) = harness.json(&["session", "inspect", &session_id]).await;
        assert_eq!(code, 0, "inspect resumed Hermes session: {inspected}");
        (inspected["ok"]["activity"] == "idle").then_some(())
    })
    .await;
    let (code, resumed_inspect) = harness.json(&["session", "inspect", &session_id]).await;
    assert_eq!(
        code, 0,
        "inspect resumed Hermes identity: {resumed_inspect}"
    );
    assert_eq!(resumed_inspect["ok"]["native_session_id"], native_id);
    assert_eq!(
        hermes_stored_session(
            hermes_cli(&harness, &hermes_bin, &hermes_home, &path, &provider),
            REAL_TURN_PROMPT,
        )
        .await,
        native_id,
        "resume continues the stored Hermes conversation"
    );
    provider.assert_turn(REAL_TURN_PROMPT);
    let (code, resumed_screen) = harness.json(&["session", "screen", &session_id]).await;
    assert_eq!(code, 0, "read resumed Hermes screen: {resumed_screen}");
    assert!(resumed_screen["ok"]["visible_lines"]
        .as_array()
        .expect("resumed Hermes visible lines")
        .iter()
        .filter_map(Value::as_str)
        .any(|line| line.contains(REAL_TURN_RESPONSE)));

    let (code, removed) = harness.json(&["session", "rm", &session_id]).await;
    assert_eq!(code, 0, "remove Hermes session and worker: {removed}");
    let (code, missing) = harness.json(&["session", "inspect", &session_id]).await;
    assert_eq!(code, 1, "removed Hermes session is absent: {missing}");
    harness.stop().await;
}

/// Fills the profile's test-owned bytecode cache (`PYTHONPYCACHEPREFIX`, so the
/// verified stage stays unwritten). Hermes compiles the modules it imports
/// before its prompt renders, which on a slow runner outlasts the host's input
/// startup grace. A launch without input waits for the idle prompt under the
/// hang guard only, so the launch under test finds the cache filled and its
/// grace covers just the flush and render.
async fn warm_hermes_bytecode(harness: &Harness, provider: &HermesProvider, cwd: &Path) {
    let (code, warm) = harness
        .json(&[
            "session",
            "new",
            "--agent",
            PROFILE,
            "--cwd",
            path_str(cwd),
            "--name",
            "hermes-bytecode-warmup",
        ])
        .await;
    assert_eq!(code, 0, "launch the Hermes warm-up session: {warm}");
    let warm_id = warm["ok"]["id"]
        .as_str()
        .expect("warm-up session id")
        .to_owned();
    wait_until(
        "the warm-up Hermes session to show its idle prompt",
        || async {
            provider.assert_healthy();
            let (code, inspected) = harness.json(&["session", "inspect", &warm_id]).await;
            assert_eq!(code, 0, "inspect the warm-up Hermes session: {inspected}");
            (inspected["ok"]["activity"] == "idle").then_some(())
        },
    )
    .await;
    let (code, removed) = harness.json(&["session", "rm", &warm_id]).await;
    assert_eq!(code, 0, "remove the warm-up Hermes session: {removed}");
    let (code, missing) = harness.json(&["session", "inspect", &warm_id]).await;
    assert_eq!(code, 1, "the warm-up Hermes session is gone: {missing}");
}

/// The rendered Hermes prompt is its input readiness, so a launch with initial
/// input waits through the real Hermes start, which flushes the terminal's
/// queued input, and the prompt reaches the model as the one turn.
#[tokio::test]
#[ignore = "needs a real `hermes` from a provisioned stage; set POHUNEK_HERMES_E2E=1 and POHUNEK_HERMES_BIN, then use --ignored"]
async fn a_real_hermes_launch_submits_its_initial_input_once_the_prompt_shows() {
    let _process_env = ProcessEnv::lock();
    let hermes_bin = require_real_hermes();
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, digest, _, _) = install_official(&harness, &key).await;
    selected_package(&harness, &digest).await;

    let hermes_home = harness.env.root().join("hermes-home");
    let provider = HermesProvider::start(REAL_TURN_RESPONSE);
    write_home(&hermes_home, &provider);
    let path = format!(
        "{}:/usr/bin:/bin",
        hermes_bin.parent().expect("Hermes bin directory").display()
    );
    let mut proxy_env = String::new();
    for (name, value) in provider.proxy_env() {
        writeln!(proxy_env, "{name} = \"{value}\"").expect("write to a string");
    }
    harness.profile(
        PROFILE,
        &format!(
            "base = \"hermes\"\npackage = \"{PACKAGE_ID}\"\ndigest = \"{}\"\nprogram = \"{}\"\n[env]\nHERMES_HOME = \"{}\"\nPATH = \"{}\"\nDBUS_SESSION_BUS_ADDRESS = \"unix:path={}/unreachable-dbus\"\nPYTHONPYCACHEPREFIX = \"{}/python-cache\"\n{}",
            digest.as_str(),
            path_str(&hermes_bin),
            path_str(&hermes_home),
            path,
            path_str(harness.env.root()),
            path_str(harness.env.root()),
            proxy_env,
        ),
    );

    let cwd = harness.env.cwd().to_path_buf();
    warm_hermes_bytecode(&harness, &provider, &cwd).await;

    let (code, launched) = harness
        .json(&[
            "session",
            "new",
            "--agent",
            PROFILE,
            "--cwd",
            path_str(&cwd),
            "--name",
            "hermes-initial-input",
            "--input",
            REAL_TURN_PROMPT,
        ])
        .await;
    assert_eq!(
        code,
        0,
        "launch Hermes with initial input: {launched}; provider: {}",
        provider.diagnostics()
    );
    let session_id = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    wait_until("the model response to the initial input", || async {
        provider.assert_healthy();
        let (code, screen) = harness.json(&["session", "screen", &session_id]).await;
        assert_eq!(code, 0, "read Hermes response screen: {screen}");
        screen["ok"]["visible_lines"]
            .as_array()
            .expect("visible Hermes lines")
            .iter()
            .filter_map(Value::as_str)
            .any(|line| line.contains(REAL_TURN_RESPONSE))
            .then_some(())
    })
    .await;
    provider.assert_turn(REAL_TURN_PROMPT);

    let (code, removed) = harness.json(&["session", "rm", &session_id]).await;
    assert_eq!(code, 0, "remove Hermes session and worker: {removed}");
    harness.stop().await;
}

/// The integration's Hermes version gate is the selected package's declared
/// range, read with the launch gate's grammar: a release in the range with
/// other build metadata than the locked banner installs and passes doctor, and
/// the first release above the range is refused with nothing written.
#[tokio::test]
async fn the_integration_accepts_the_package_range_not_one_banner() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    install_official(&harness, &key).await;
    let hermes = HermesFixture::new(&harness.env);
    let probe =
        read_toml(&format!("{PACKAGE_DIR}/runtime.toml"))["runtime"]["version_probe"].clone();
    let bound = |field: &str| {
        probe[field]
            .as_str()
            .unwrap_or_else(|| panic!("version_probe.{field}"))
            .to_owned()
    };
    let (min, below) = (bound("min"), bound("below"));

    hermes.set_version_banner(&format!("Hermes Agent v{min} (rebuilt) · local 0123abcd"));
    hermes.install(&harness).await;
    let doctor = hermes.doctor(&harness).await;
    assert_eq!(check(&doctor, "hermes_version").0, "pass", "{doctor:#}");

    hermes.set_version_banner(&format!("Hermes Agent v{below} (future)"));
    hermes
        .refuses_install_and_update(&harness, "hermes_unsupported_version", "above the range")
        .await;
    let doctor = hermes.doctor(&harness).await;
    assert_eq!(check(&doctor, "hermes_version").0, "fail", "{doctor:#}");
    harness.stop().await;
}

/// A package-backed install writes the package bytes, provenance, and policy binding.
#[tokio::test]
async fn package_backed_install_writes_the_selected_package_bytes() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, digest, _, _) = install_official(&harness, &key).await;
    let hermes = HermesFixture::new(&harness.env);
    hermes.refuses_unowned_collision(&harness).await;

    let installed = hermes.install(&harness).await;
    assert_eq!(
        installed["provenance"],
        package_provenance(&digest),
        "install reports the package it rendered from: {installed:#}"
    );
    assert_reported_provenance(
        &harness,
        &hermes,
        &package_provenance(&digest),
        "package install",
    )
    .await;
    let package = package_entries();
    let packaged_skill = entry(&package, &format!("operator/{SKILL_PATH}"));
    let installed_skill =
        fs::read(hermes.plugin_root.join(SKILL_PATH)).expect("read installed skill");
    assert_eq!(
        installed_skill, packaged_skill,
        "the package supplies the skill"
    );
    assert_ne!(
        installed_skill,
        operator_file(SKILL_PATH),
        "the installed skill comes from the fixture archive, not the package directory"
    );
    for path in OPERATOR_PAYLOAD
        .iter()
        .filter(|path| !matches!(**path, "__init__.py" | SKILL_PATH))
    {
        assert_eq!(
            fs::read(hermes.plugin_root.join(path)).expect("read installed payload"),
            entry(&package, &format!("operator/{path}")),
            "{path} comes from the package"
        );
    }

    let marker = hermes.marker();
    assert_eq!(marker["version"], 3);
    assert_eq!(marker["source"], "package");
    assert_eq!(marker["package_id"], PACKAGE_ID);
    assert_eq!(
        marker["package_digest"],
        digest.as_str().trim_start_matches("sha256:")
    );
    assert_eq!(
        marker["operator_sha256"],
        sha256_hex(entry(&package, "operator.toml")),
        "the marker records the package sidecar"
    );
    assert_eq!(
        marker["assets"][SKILL_PATH],
        sha256_hex(packaged_skill),
        "the marker checksums the installed package skill"
    );

    let recorded_home = marker["hermes_home"].as_str().expect("marker Hermes home");
    assert_eq!(
        Path::new(recorded_home),
        fs::canonicalize(&hermes.hermes_home).expect("canonical Hermes home"),
        "the marker records the selected Hermes home"
    );
    // The installer keys the policy by the target home below the state home.
    let expected_policy = fs::canonicalize(&hermes.policy_dir)
        .expect("canonical policy directory")
        .join(format!("{}.json", sha256_hex(recorded_home.as_bytes())));
    assert_eq!(hermes.policy_path(), expected_policy);
    assert_eq!(marker["policy_path"], path_str(&expected_policy));
    let init = fs::read_to_string(hermes.plugin_root.join("__init__.py")).expect("read init");
    assert!(!init.contains(POLICY_TOKEN));
    assert!(
        init.contains(&format!(
            "POLICY_PATH = {}",
            serde_json::to_string(path_str(&expected_policy)).expect("policy literal")
        )),
        "the policy token binds the state-home policy path"
    );
    assert_source_findings(&harness, &hermes, false, None, "fresh package install").await;

    let marker_bytes = fs::read(hermes.plugin_root.join(".pohunek-owned.json")).expect("marker");
    hermes.install(&harness).await;
    assert_eq!(
        fs::read(hermes.plugin_root.join(".pohunek-owned.json")).expect("marker"),
        marker_bytes,
        "a repeated install is idempotent"
    );

    hermes.assert_failed_enable_rolls_back(&harness).await;
    harness.stop().await;
}

/// No usable selection fails closed without claiming a recorded source was lost.
#[tokio::test]
async fn an_unusable_selection_without_an_install_is_a_typed_source_error() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, digest, _, _) = install_official(&harness, &key).await;
    let hermes = HermesFixture::new(&harness.env);

    let mut alternate = package_entries();
    set_version(&mut alternate, "1.3.2");
    let (bytes, alternate_digest) = archive_of(&alternate);
    let archive = write_archive(&harness, "hermes-1.3.2.tar.zst", &bytes);
    let catalog = write_catalog(
        &harness,
        &key,
        2,
        vec![catalog_entry("1.3.2", &alternate_digest)],
    );
    update_package(&harness, &archive, &catalog, &alternate_digest).await;
    let (code, removed) = harness
        .json(&[
            "plugin",
            "uninstall",
            PACKAGE_ID,
            "--digest",
            alternate_digest.as_str(),
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "remove selected alternate version: {removed:#}");
    let (code, listed) = harness.json(&["plugin", "list"]).await;
    assert_eq!(code, 0, "list unselected Hermes package: {listed:#}");
    let remaining = listed["ok"]["packages"]
        .as_array()
        .expect("package list")
        .iter()
        .find(|package| package["package"]["id"] == PACKAGE_ID)
        .expect("original package remains installed");
    assert_eq!(remaining["selected"], false);

    assert_source_findings(
        &harness,
        &hermes,
        false,
        Some("hermes_package_not_selected"),
        "unselected package without an install",
    )
    .await;
    let refused = hermes
        .refuses_install_and_update(
            &harness,
            "hermes_package_not_selected",
            "unselected package",
        )
        .await;
    assert_eq!(refused["class"], "configuration", "{refused:#}");
    assert_source_hint(&harness, &hermes, "hermes_package_not_selected").await;
    assert!(!hermes.plugin_root.exists());

    select_package(&harness, &digest).await;
    let registry_root = harness.plugins.clone();
    fs::set_permissions(&registry_root, fs::Permissions::from_mode(0o770))
        .expect("make the registry root group-writable");
    assert_source_findings(
        &harness,
        &hermes,
        false,
        Some("hermes_package_registry_unreadable"),
        "unsafe registry root",
    )
    .await;
    let refused = hermes
        .refuses_install_and_update(
            &harness,
            "hermes_package_registry_unreadable",
            "unsafe registry root",
        )
        .await;
    assert_eq!(refused["class"], "runtime", "{refused:#}");
    assert_source_hint(&harness, &hermes, "hermes_package_registry_unreadable").await;
    fs::set_permissions(&registry_root, fs::Permissions::from_mode(0o700))
        .expect("restore the registry root mode");

    hermes.install(&harness).await;
    assert_eq!(hermes.marker()["source"], "package");
    harness.stop().await;
}

/// Tampered, missing, and extra files in the installed package root fail closed
/// as integrity errors.
async fn assert_damaged_roots_are_refused(
    harness: &Harness,
    hermes: &HermesFixture,
    digest: &PackageDigest,
) {
    let operator_root = harness.root_of(digest).join("files/operator");
    for (path, damage) in [
        ("tools.py", Some(b"tampered".as_slice())),
        ("redact.py", None),
        ("extra.py", Some(b"extra".as_slice())),
    ] {
        let file = operator_root.join(path);
        let original = fs::read(&file).ok();
        match damage {
            Some(bytes) => {
                fs::write(&file, bytes).expect("write package file");
                fs::set_permissions(&file, fs::Permissions::from_mode(0o600))
                    .expect("private package file");
            }
            None => fs::remove_file(&file).expect("remove package file"),
        }
        let context = format!("damaged package root ({path})");
        assert_source_findings(
            harness,
            hermes,
            true,
            Some("hermes_invalid_asset"),
            &context,
        )
        .await;
        hermes
            .refuses_install_and_update(harness, "hermes_invalid_asset", &context)
            .await;
        match original {
            Some(bytes) => {
                fs::write(&file, bytes).expect("restore package file");
                fs::set_permissions(&file, fs::Permissions::from_mode(0o600))
                    .expect("restore package mode");
            }
            None => fs::remove_file(&file).expect("remove extra package file"),
        }
    }
}

/// Records catalog sequence 2, which revokes `revoked`, by installing Hermes
/// 1.3.2 through it unselected, and returns the digest of 1.3.2.
async fn record_revoking_catalog(
    harness: &Harness,
    key: &ed25519_dalek::SigningKey,
    revoked: &PackageDigest,
) -> PackageDigest {
    let mut alternate = package_entries();
    set_version(&mut alternate, "1.3.2");
    let (bytes, alternate_digest) = archive_of(&alternate);
    let archive = write_archive(harness, "hermes-1.3.2.tar.zst", &bytes);
    let mut revoking = catalog_of(
        2,
        WINDOW_END,
        vec![catalog_entry("1.3.2", &alternate_digest)],
    );
    revoking.revoked_digests = vec![revoked.clone()];
    let catalog = harness.env.root().join("runtime-catalog-revoking.json");
    fs::write(&catalog, signed(key, revoking)).expect("write the revoking catalog");
    let (code, installed) = harness
        .json(&[
            "plugin",
            "install",
            path_str(&archive),
            "--catalog",
            path_str(&catalog),
            "--no-enable",
            "--yes",
        ])
        .await;
    assert_eq!(code, 0, "record the revoking catalog: {installed:#}");
    alternate_digest
}

/// A later catalog that revokes the selected Hermes digest is learned offline
/// of the daemon's launch path too: the operator source refuses the revoked
/// package with a hint that names `plugin select`, and nothing is selected on
/// its own.
#[tokio::test]
async fn a_later_catalog_that_revokes_the_selected_package_refuses_the_operator_source() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, digest, _, _) = install_official(&harness, &key).await;
    let hermes = HermesFixture::new(&harness.env);
    hermes.install(&harness).await;

    record_revoking_catalog(&harness, &key, &digest).await;

    assert_source_findings(
        &harness,
        &hermes,
        true,
        Some("hermes_package_revoked"),
        "revoked selected package",
    )
    .await;
    let refused = hermes
        .refuses_install_and_update(&harness, "hermes_package_revoked", "revoked package")
        .await;
    assert_eq!(refused["class"], "configuration", "{refused:#}");
    assert_source_hint(&harness, &hermes, "hermes_package_revoked").await;

    let (code, doctor) = harness.json(&["plugin", "doctor"]).await;
    assert_eq!(code, 1, "a doctor with findings exits 1: {doctor:#}");
    assert!(
        doctor["ok"]["findings"]
            .as_array()
            .expect("findings")
            .iter()
            .any(|finding| finding["kind"] == "revoked" && finding["digest"] == digest.as_str()),
        "plugin doctor reports the revoked package: {doctor:#}"
    );
    let text = harness.run(&["plugin", "doctor"]).await;
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    assert!(
        text.contains("revoked") && text.contains("pohunek plugin select"),
        "the doctor table names the select recovery: {text}"
    );
    let (code, refused_select) = harness
        .json(&["plugin", "select", PACKAGE_ID, "--digest", digest.as_str()])
        .await;
    assert_ne!(code, 0, "{refused_select:#}");
    assert_eq!(refused_select["err"]["code"], "package_revoked");
}

/// A revoked digest that is the only installed version of its package has no
/// version to select: the doctor table names the install of a release that
/// carries a new package (case table row 4 of #2080).
#[tokio::test]
async fn a_revoked_package_that_is_the_only_installed_version_names_the_release_recovery() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, digest, _, _) = install_official(&harness, &key).await;
    let alternate_digest = record_revoking_catalog(&harness, &key, &digest).await;
    uninstall_package(&harness, &alternate_digest).await;

    let (code, listed) = harness.json(&["plugin", "list"]).await;
    assert_eq!(code, 0, "{listed:#}");
    assert_eq!(
        listed["ok"]["packages"].as_array().map(Vec::len),
        Some(1),
        "the revoked digest is the only installed version: {listed:#}"
    );
    let doctor = harness.run(&["plugin", "doctor"]).await;
    let text = String::from_utf8_lossy(&doctor.stdout).into_owned();
    assert!(
        text.contains("revoked") && text.contains("install a release that carries a new package"),
        "the doctor table names the release recovery: {text}"
    );
    harness.stop().await;
}

/// Losing the recorded package keeps status informative, refuses update, and allows uninstall.
#[tokio::test]
async fn losing_the_recorded_package_refuses_update_without_mutation() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, digest, _, _) = install_official(&harness, &key).await;
    let hermes = HermesFixture::new(&harness.env);
    hermes.install(&harness).await;

    let (code, disabled) = harness
        .json(&["plugin", "disable", PACKAGE_ID, "--digest", digest.as_str()])
        .await;
    assert_eq!(code, 0, "disable Hermes package: {disabled:#}");
    hermes
        .refuses_install_and_update(&harness, "hermes_package_not_selected", "disabled package")
        .await;
    assert_source_findings(
        &harness,
        &hermes,
        true,
        Some("hermes_package_not_selected"),
        "disabled package",
    )
    .await;
    assert_source_hint(&harness, &hermes, "hermes_package_not_selected").await;
    let tools = hermes.plugin_root.join("tools.py");
    let tools_bytes = fs::read(&tools).expect("installed tools");
    let mut edited = tools_bytes.clone();
    edited.extend_from_slice(b"\n# owner edit\n");
    fs::write(&tools, &edited).expect("edit installed tools");
    let doctor = hermes.doctor(&harness).await;
    let (integrity, hint) = check(&doctor, "asset_integrity");
    assert_eq!(integrity, "fail", "{doctor:#}");
    assert!(
        hint.starts_with("restore the Hermes operator source"),
        "a modified install without a usable source is not told to update first: {doctor:#}"
    );
    fs::write(&tools, &tools_bytes).expect("restore installed tools");
    let (code, enabled) = harness
        .json(&["plugin", "enable", PACKAGE_ID, "--digest", digest.as_str()])
        .await;
    assert_eq!(code, 0, "restore Hermes package: {enabled:#}");
    assert_source_findings(&harness, &hermes, false, None, "re-enabled package").await;

    assert_damaged_roots_are_refused(&harness, &hermes, &digest).await;
    assert_source_findings(&harness, &hermes, false, None, "repaired package root").await;

    uninstall_package(&harness, &digest).await;
    assert_source_findings(
        &harness,
        &hermes,
        true,
        Some(NOT_INSTALLED),
        "removed package",
    )
    .await;
    let marker_before = fs::read(hermes.plugin_root.join(MARKER_NAME)).expect("marker");
    let policy_before = fs::read(hermes.policy_path()).expect("policy");
    let before = hermes.disk();
    let mut update = hermes.args("update");
    update.extend(["--access-mode", "full"]);
    hermes
        .refused(
            &harness,
            &update,
            NOT_INSTALLED,
            "update refuses without the recorded package",
        )
        .await;
    assert_eq!(
        hermes.disk(),
        before,
        "the source-loss refusal changed nothing"
    );
    assert_eq!(
        fs::read(hermes.plugin_root.join(MARKER_NAME)).expect("marker"),
        marker_before
    );
    assert_eq!(
        fs::read(hermes.policy_path()).expect("policy"),
        policy_before
    );
    assert_source_hint(&harness, &hermes, NOT_INSTALLED).await;

    let (code, uninstalled) = harness.json(&hermes.args("uninstall")).await;
    assert_eq!(
        code, 0,
        "marker-backed uninstall survives missing source: {uninstalled:#}"
    );
    assert_eq!(
        uninstalled["ok"]["provenance"],
        Value::Null,
        "an uninstalled plugin records no source: {uninstalled:#}"
    );
    assert!(!hermes.plugin_root.exists());
    harness.stop().await;
}

/// Update moves a package-backed install to a newly selected package version.
#[tokio::test]
async fn update_moves_an_install_to_the_newly_selected_package() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, first, _, _) = install_official(&harness, &key).await;
    let hermes = HermesFixture::new(&harness.env);
    let installed = hermes.install(&harness).await;
    assert_eq!(installed["provenance"], package_provenance(&first));
    assert_source_findings(&harness, &hermes, false, None, "package D1").await;
    assert_eq!(hermes.status(&harness).await["outdated"], false);

    let mut second = package_entries();
    set_version(&mut second, "1.3.2");
    let mut skill = entry(&second, &format!("operator/{SKILL_PATH}")).to_vec();
    skill.extend_from_slice(b"\n<!-- second package version -->\n");
    replace_operator_file(&mut second, SKILL_PATH, skill.clone());
    let (bytes, second_digest) = archive_of(&second);
    let archive = write_archive(&harness, "hermes-1.3.2.tar.zst", &bytes);
    let catalog = write_catalog(
        &harness,
        &key,
        2,
        vec![catalog_entry("1.3.2", &second_digest)],
    );
    update_package(&harness, &archive, &catalog, &second_digest).await;
    let status = hermes.status(&harness).await;
    assert_eq!(status["outdated"], true, "a newer selection outdates D1");
    assert_source_findings(&harness, &hermes, false, None, "package D1, D2 selected").await;
    assert_update_reports(&harness, &hermes, &package_provenance(&second_digest), "D2").await;
    let marker = hermes.marker();
    assert_eq!(
        marker["package_digest"],
        second_digest.as_str().trim_start_matches("sha256:")
    );
    assert_eq!(
        marker["operator_sha256"],
        sha256_hex(entry(&second, "operator.toml"))
    );
    assert_eq!(
        fs::read(hermes.plugin_root.join(SKILL_PATH)).expect("installed skill"),
        skill
    );
    assert_eq!(hermes.status(&harness).await["outdated"], false);
    harness.stop().await;
}

/// Runs `pohunek <arguments> --json` in `env` without a daemon and returns
/// the exit code and the JSON document on stdout.
async fn json_without_daemon(env: &TestEnv, arguments: &[&str]) -> (i32, Value) {
    let mut command = env.tokio_command(bin_exe("pohunek"));
    command.args(arguments).arg("--json");
    let output = guard("the pohunek binary to finish", command.output())
        .await
        .expect("run the pohunek binary");
    let document = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout of {arguments:?} is one JSON document ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    (output.status.code().expect("exit code"), document)
}

/// On a host where no daemon ever created the package registry, install and
/// update refuse with the typed error, status and doctor report it, and none
/// of them creates the registry or writes a plugin or policy file.
async fn assert_no_registry_is_not_installed() {
    let env = TestEnv::new().expect("hermetic test environment");
    let hermes = HermesFixture::new(&env);
    let registry_root = env.state_home().join("pohunek/plugins");
    assert!(
        !registry_root.exists(),
        "no daemon ran, so no registry exists"
    );
    let untouched = hermes.disk();
    let (code, refused) = json_without_daemon(&env, &hermes.install_args()).await;
    assert_eq!(code, 1, "install without a registry: {refused:#}");
    assert_eq!(refused["err"]["code"], NOT_INSTALLED, "{refused:#}");
    assert_eq!(refused["err"]["class"], "configuration", "{refused:#}");
    let hint = refused["err"]["recover"].as_str().expect("recovery hint");
    assert!(
        hint.starts_with(&protocol::official_package_install_only_step(
            &RuntimeId::hermes()
        )),
        "{refused:#}"
    );
    let (code, refused_update) = json_without_daemon(&env, &hermes.args("update")).await;
    assert_eq!(code, 1, "update without a registry: {refused_update:#}");
    assert_eq!(
        refused_update["err"]["code"], NOT_INSTALLED,
        "{refused_update:#}"
    );
    assert_eq!(refused_update["err"]["recover"], refused["err"]["recover"]);
    let (code, status) = json_without_daemon(&env, &hermes.args("status")).await;
    assert_eq!(code, 0, "status without a registry: {status:#}");
    assert_eq!(status["ok"]["installed"], false, "{status:#}");
    assert_eq!(
        status["ok"]["package_source_error"], NOT_INSTALLED,
        "{status:#}"
    );
    assert_eq!(status["ok"]["package_source_missing"], false, "{status:#}");
    let (code, doctor) = json_without_daemon(&env, &hermes.args("doctor")).await;
    assert_eq!(code, 1, "doctor without a registry fails: {doctor:#}");
    assert_eq!(check(&doctor["ok"], "asset_source"), ("fail", hint));
    assert_eq!(hermes.disk(), untouched, "no registry: nothing was written");
    assert!(
        !registry_root.exists(),
        "the CLI never creates the package registry"
    );
}

/// Without an installed Hermes package no operator plugin is installed: the
/// CLI has no other source for the operator payload.
#[tokio::test]
async fn without_a_hermes_package_install_refuses_and_writes_nothing() {
    assert_no_registry_is_not_installed().await;

    let key = test_key();
    let harness = trusted_harness(&key).await;
    let hermes = HermesFixture::new(&harness.env);
    let untouched = hermes.disk();
    assert!(
        untouched.plugins.is_empty() && untouched.policies.is_empty(),
        "the fixture starts without plugin or policy files: {untouched:?}"
    );
    assert_package_not_installed(
        &harness,
        &hermes,
        false,
        "an empty registry the daemon created",
    )
    .await;
    assert_eq!(hermes.disk(), untouched, "no package: nothing was written");

    let (_, digest, _, _) = install_official(&harness, &key).await;
    uninstall_package(&harness, &digest).await;
    assert_package_not_installed(
        &harness,
        &hermes,
        false,
        "the registry holds no Hermes package",
    )
    .await;
    assert_eq!(
        hermes.disk(),
        untouched,
        "a registry without Hermes: nothing was written"
    );
    harness.stop().await;
}

/// An install whose marker records the operator payload of the CLI binary
/// (marker version 1 or 2, or version 3 with `source=embedded`) stays manageable
/// without a package: status and doctor report the missing package with its
/// install hint, `update` moves it to the package once one is installed, and
/// `uninstall` needs no package.
#[tokio::test]
async fn an_embedded_install_reports_the_missing_package_and_moves_to_it_on_update() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (bytes, digest, _, _) = install_official(&harness, &key).await;
    let hermes = HermesFixture::new(&harness.env);
    hermes.install(&harness).await;
    uninstall_package(&harness, &digest).await;

    // Version 1 drops the core reporter file, so it comes last.
    for version in [3, 2, 1] {
        hermes.write_embedded_marker(version);
        let context = format!("embedded marker v{version} without a package");
        assert_reported_provenance(&harness, &hermes, &embedded_provenance(), &context).await;
        let status = hermes.status(&harness).await;
        assert_eq!(status["installed"], true, "{context}: {status:#}");
        assert_eq!(status["modified"], false, "{context}: {status:#}");
        assert_package_not_installed(&harness, &hermes, false, &context).await;
    }

    reinstall_package(&harness, &key, 2, &bytes, &digest).await;
    let status = hermes.status(&harness).await;
    assert_eq!(
        status["outdated"], true,
        "a selected package outdates an embedded install: {status:#}"
    );
    assert_source_findings(&harness, &hermes, false, None, "embedded install, package").await;
    let doctor = hermes.doctor(&harness).await;
    let (current, hint) = check(&doctor, "asset_current");
    assert_eq!(current, "fail", "{doctor:#}");
    assert!(hint.contains("selected source"), "{doctor:#}");
    assert_update_reports(
        &harness,
        &hermes,
        &package_provenance(&digest),
        "update moves an embedded install to the package",
    )
    .await;
    let marker = hermes.marker();
    assert_eq!(marker["version"], 3);
    assert_eq!(marker["source"], "package");
    assert_eq!(marker["package_id"], PACKAGE_ID);
    assert_eq!(
        marker["package_digest"],
        digest.as_str().trim_start_matches("sha256:")
    );
    assert_eq!(hermes.status(&harness).await["outdated"], false);

    hermes.write_embedded_marker(2);
    uninstall_package(&harness, &digest).await;
    assert_reported_provenance(
        &harness,
        &hermes,
        &embedded_provenance(),
        "embedded marker v2 before uninstall",
    )
    .await;
    let (code, uninstalled) = harness.json(&hermes.args("uninstall")).await;
    assert_eq!(
        code, 0,
        "an embedded install uninstalls without the package: {uninstalled:#}"
    );
    assert_eq!(
        uninstalled["ok"]["provenance"],
        Value::Null,
        "{uninstalled:#}"
    );
    assert!(!hermes.plugin_root.exists());
    assert!(
        !hermes.disk().policies.keys().any(|path| path
            .extension()
            .is_some_and(|extension| extension == "json")),
        "uninstall removes the managed policy"
    );
    harness.stop().await;
}

/// Runs `pohunek` with an ambient `HERMES_HOME` the lifecycle must not read.
async fn run_isolated(harness: &Harness, ambient: &Path, arguments: &[&str]) -> Output {
    let mut command = harness.env.tokio_command(bin_exe("pohunek"));
    command.env("HERMES_HOME", ambient).args(arguments);
    guard("the pohunek binary to finish", command.output())
        .await
        .expect("run the pohunek binary")
}

/// The `ok` object of a successful JSON envelope.
fn ok_of(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "status={:?}, stdout={}, stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value = serde_json::from_slice(&output.stdout).expect("parse JSON envelope");
    envelope["ok"].clone()
}

/// The `err` object of a failed JSON envelope.
fn err_of(output: &Output) -> Value {
    assert!(
        !output.status.success(),
        "expected command failure, stdout={}",
        String::from_utf8_lossy(&output.stdout)
    );
    let envelope: Value =
        serde_json::from_slice(&output.stdout).expect("parse JSON error envelope");
    envelope["err"].clone()
}

/// Writes `marker` as the private ownership marker at `path`.
fn write_marker(path: &Path, marker: &Value) {
    fs::write(
        path,
        serde_json::to_vec_pretty(marker).expect("serialize marker"),
    )
    .expect("write marker");
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("private marker");
}

/// Rewrites `marker` into the eight-file inventory of marker version 1, which
/// records no provenance and no core reporter.
fn previous_inventory_marker(marker: &Value) -> Value {
    let mut previous = marker.clone();
    previous["version"] = Value::from(1);
    let fields = previous.as_object_mut().expect("marker object");
    for field in ["operator_sha256", "source", "package_id", "package_digest"] {
        fields.remove(field);
    }
    previous["assets"]
        .as_object_mut()
        .expect("asset map")
        .remove("_pohunek_reporter.py");
    previous
}

/// The package-backed operator lifecycle through the `pohunek` binary against
/// a controlled Hermes, with an ambient `HERMES_HOME` that must not be read:
/// status, wildcard confirmation, install, policy damage, update, provenance
/// drift, invalid markers, modified assets, an older release's assets, the
/// previous eight-file inventory, the core reporter, and confirmed uninstall.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the lifecycle contract is exercised as one complete isolated sequence"
)]
async fn the_package_backed_hermes_lifecycle_is_isolated_and_model_free() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, digest, _, _) = install_official(&harness, &key).await;
    let hermes = HermesFixture::new(&harness.env);
    let ambient = harness.env.root().join("ambient-must-not-be-read");
    let plugin_root = hermes.plugin_root.clone();
    let marker_path = plugin_root.join(MARKER_NAME);
    let with_json = |action: &str| {
        let mut arguments = hermes.args(action);
        arguments.push("--json");
        arguments
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<String>>()
    };
    let status_json = with_json("status");
    let status_json: Vec<&str> = status_json.iter().map(String::as_str).collect();
    let doctor_json = with_json("doctor");
    let doctor_json: Vec<&str> = doctor_json.iter().map(String::as_str).collect();
    let update_json = with_json("update");
    let update_json: Vec<&str> = update_json.iter().map(String::as_str).collect();
    let uninstall_json = with_json("uninstall");
    let uninstall_json: Vec<&str> = uninstall_json.iter().map(String::as_str).collect();

    let absent = ok_of(&run_isolated(&harness, &ambient, &status_json).await);
    assert_eq!(absent["installed"], false);

    let mut wildcard = hermes.args("install");
    wildcard.extend([
        "--pohunek-bin",
        path_str(&hermes.pohunek_bin),
        "--access-mode",
        "manage",
        "--allow-host",
        "*",
        "--json",
    ]);
    assert_eq!(
        err_of(&run_isolated(&harness, &ambient, &wildcard).await)["code"],
        "hermes_wildcard_confirmation_required"
    );

    let mut install = hermes.install_args();
    install.push("--json");
    let installed = ok_of(&run_isolated(&harness, &ambient, &install).await);
    assert_eq!(installed["installed"], true);
    assert_eq!(installed["modified"], false);
    assert!(!plugin_root.join("__pycache__").exists());
    let marker = hermes.marker();
    let package = package_entries();
    let operator_manifest = entry(&package, "operator.toml");
    assert_eq!(marker["version"], 3);
    assert_eq!(marker["source"], "package");
    assert_eq!(
        marker["package_digest"],
        digest.as_str().trim_start_matches("sha256:")
    );
    assert_eq!(marker["operator_sha256"], sha256_hex(operator_manifest));
    let sidecar: toml::Value =
        toml::from_str(std::str::from_utf8(operator_manifest).expect("sidecar UTF-8"))
            .expect("parse closed operator sidecar");
    let payload = sidecar["payload"].as_array().expect("payload list");
    assert_eq!(payload.len(), 8, "the sidecar pins the exact payload");
    assert!(payload.iter().all(|record| {
        record["path"]
            .as_str()
            .is_some_and(|path| path != "_pohunek_reporter.py")
    }));
    assert_eq!(
        marker["assets"].as_object().expect("marker assets").len(),
        9
    );

    let status_text = run_isolated(&harness, &ambient, &hermes.args("status")).await;
    assert!(
        status_text.status.success(),
        "status={:?}, stdout={}, stderr={}",
        status_text.status.code(),
        String::from_utf8_lossy(&status_text.stdout),
        String::from_utf8_lossy(&status_text.stderr)
    );
    let status_text = String::from_utf8(status_text.stdout).expect("status text");
    assert!(status_text.contains("installed=true, enabled=true, modified=false"));
    assert!(status_text.contains(&format!("source: package {PACKAGE_ID} {}", digest.as_str())));
    let status = ok_of(&run_isolated(&harness, &ambient, &status_json).await);
    assert_eq!(status["modified"], false);
    assert_eq!(status["outdated"], false);

    let policy_path = hermes.policy_path();
    let policy_bytes = fs::read(&policy_path).expect("read installed policy");
    fs::remove_file(&policy_path).expect("remove policy for status check");
    assert_eq!(
        err_of(&run_isolated(&harness, &ambient, &status_json).await)["code"],
        "hermes_io_failed"
    );
    fs::write(&policy_path, b"{invalid-policy").expect("write corrupt policy");
    fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o600)).expect("policy mode");
    assert_eq!(
        err_of(&run_isolated(&harness, &ambient, &status_json).await)["code"],
        "hermes_invalid_policy"
    );
    fs::write(&policy_path, policy_bytes).expect("restore installed policy");
    fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o600)).expect("policy mode");

    let mut full = update_json.clone();
    full.splice(full.len() - 1..full.len() - 1, ["--access-mode", "full"]);
    let update = ok_of(&run_isolated(&harness, &ambient, &full).await);
    assert_eq!(update["modified"], false);
    assert_eq!(update["access_mode"], "full");

    // Sidecar provenance drift keeps the installed payload intact but requires
    // the operator-visible update path to refresh its ownership marker.
    let clean_marker_bytes = fs::read(&marker_path).expect("read clean ownership marker");
    let clean_marker: Value =
        serde_json::from_slice(&clean_marker_bytes).expect("parse clean ownership marker");
    let installed_files = clean_marker["assets"]
        .as_object()
        .expect("managed asset map")
        .keys()
        .map(|relative| {
            (
                relative.clone(),
                fs::read(plugin_root.join(relative)).expect("read installed asset"),
            )
        })
        .collect::<Vec<_>>();
    let policy_before_invalid_markers = fs::read(&policy_path).expect("read installed policy");

    let mut stale_provenance = clean_marker.clone();
    let operator_digest = stale_provenance["operator_sha256"]
        .as_str()
        .expect("operator digest")
        .to_owned();
    let replacement = if operator_digest.starts_with('0') {
        '1'
    } else {
        '0'
    };
    stale_provenance["operator_sha256"] =
        Value::from(format!("{replacement}{}", &operator_digest[1..]));
    write_marker(&marker_path, &stale_provenance);
    let stale_status = ok_of(&run_isolated(&harness, &ambient, &status_json).await);
    assert_eq!(stale_status["outdated"], true);
    assert_eq!(stale_status["modified"], false);
    let stale_doctor = run_isolated(&harness, &ambient, &doctor_json).await;
    assert!(!stale_doctor.status.success());
    let stale_doctor: Value =
        serde_json::from_slice(&stale_doctor.stdout).expect("parse stale doctor envelope");
    assert_eq!(check(&stale_doctor["ok"], "asset_current").0, "fail");
    assert_eq!(
        ok_of(&run_isolated(&harness, &ambient, &update_json).await)["modified"],
        false
    );
    let restored_status = ok_of(&run_isolated(&harness, &ambient, &status_json).await);
    assert_eq!(restored_status["outdated"], false);
    assert_eq!(restored_status["modified"], false);

    for description in ["missing digest", "invalid digest"] {
        let mut invalid_marker = clean_marker.clone();
        if description == "missing digest" {
            invalid_marker
                .as_object_mut()
                .expect("ownership marker object")
                .remove("operator_sha256");
        } else {
            invalid_marker["operator_sha256"] = Value::from("invalid-digest");
        }
        write_marker(&marker_path, &invalid_marker);
        assert_eq!(
            err_of(&run_isolated(&harness, &ambient, &status_json).await)["code"],
            "hermes_invalid_marker",
            "status rejects a marker with {description}"
        );
        assert_eq!(
            err_of(&run_isolated(&harness, &ambient, &update_json).await)["code"],
            "hermes_invalid_marker",
            "update rejects a marker with {description}"
        );
        for (relative, expected) in &installed_files {
            assert_eq!(
                fs::read(plugin_root.join(relative))
                    .expect("read asset after invalid marker rejection"),
                expected.as_slice(),
                "invalid marker rejection preserves {relative}"
            );
        }
        assert_eq!(
            fs::read(&policy_path).expect("read policy after invalid marker rejection"),
            policy_before_invalid_markers,
            "invalid marker rejection preserves the installed policy"
        );
    }
    fs::write(&marker_path, &clean_marker_bytes).expect("restore clean ownership marker");
    fs::set_permissions(&marker_path, fs::Permissions::from_mode(0o600)).expect("marker mode");

    fs::write(plugin_root.join("tools.py"), b"# explicitly modified\n")
        .expect("mutate managed plugin");
    assert_eq!(
        err_of(&run_isolated(&harness, &ambient, &update_json).await)["code"],
        "hermes_modified_confirmation_required"
    );
    let mut confirmed_update = update_json.clone();
    confirmed_update.insert(confirmed_update.len() - 1, "--confirm-modified");
    assert_eq!(
        ok_of(&run_isolated(&harness, &ambient, &confirmed_update).await)["modified"],
        true
    );
    assert_eq!(
        ok_of(&run_isolated(&harness, &ambient, &status_json).await)["modified"],
        false
    );

    // An untouched install written by an older release: the assets and the
    // ownership marker agree with each other but not with the selected package.
    let older_tools = [
        fs::read(plugin_root.join("tools.py")).expect("read tools"),
        b"\n# written by an older release\n".to_vec(),
    ]
    .concat();
    fs::write(plugin_root.join("tools.py"), &older_tools).expect("older asset");
    fs::set_permissions(
        plugin_root.join("tools.py"),
        fs::Permissions::from_mode(0o600),
    )
    .expect("asset mode");
    let mut marker = hermes.marker();
    marker["assets"]["tools.py"] = Value::from(sha256_hex(&older_tools));
    write_marker(&marker_path, &marker);
    let outdated = ok_of(&run_isolated(&harness, &ambient, &status_json).await);
    assert_eq!(outdated["outdated"], true);
    assert_eq!(outdated["modified"], false);
    let outdated_doctor = run_isolated(&harness, &ambient, &hermes.args("doctor")).await;
    let doctor_text = String::from_utf8_lossy(&outdated_doctor.stdout).into_owned()
        + String::from_utf8_lossy(&outdated_doctor.stderr).as_ref();
    assert!(
        doctor_text.contains("asset_current"),
        "the doctor names the failing check: {doctor_text}"
    );
    // The command the doctor recommends, with the original target flags and no
    // install-only options, is accepted and clears the outdated state.
    assert!(
        doctor_text.contains("pohunek integration update --agent hermes"),
        "{doctor_text}"
    );
    assert_eq!(
        ok_of(&run_isolated(&harness, &ambient, &update_json).await)["modified"],
        false
    );
    assert_eq!(
        ok_of(&run_isolated(&harness, &ambient, &status_json).await)["outdated"],
        false
    );

    // The eight-file inventory of marker version 1 remains readable for a safe
    // update and uninstall, but is always outdated.
    let reporter_path = plugin_root.join("_pohunek_reporter.py");
    let previous_marker = previous_inventory_marker(&hermes.marker());
    fs::remove_file(&reporter_path).expect("remove reporter absent from previous inventory");
    write_marker(&marker_path, &previous_marker);
    let previous_status = ok_of(&run_isolated(&harness, &ambient, &status_json).await);
    assert_eq!(previous_status["outdated"], true);
    assert_eq!(previous_status["modified"], false);
    let mut arbitrary_inventory = previous_marker.clone();
    arbitrary_inventory["assets"]["arbitrary.py"] = Value::from("0".repeat(64));
    write_marker(&marker_path, &arbitrary_inventory);
    assert_eq!(
        err_of(&run_isolated(&harness, &ambient, &status_json).await)["code"],
        "hermes_invalid_marker"
    );
    write_marker(&marker_path, &previous_marker);
    assert_eq!(
        ok_of(&run_isolated(&harness, &ambient, &update_json).await)["modified"],
        false
    );
    assert_eq!(
        ok_of(&run_isolated(&harness, &ambient, &status_json).await)["outdated"],
        false
    );

    let doctor = ok_of(&run_isolated(&harness, &ambient, &doctor_json).await);
    assert_eq!(doctor["doctor"]["ok"], true, "{doctor:#}");
    assert_eq!(
        doctor["doctor"]["checks"].as_array().map(Vec::len),
        Some(17)
    );

    fs::write(&reporter_path, b"# private reporter mutation sentinel\n")
        .expect("mutate the reserved core reporter asset");
    assert_eq!(
        ok_of(&run_isolated(&harness, &ambient, &status_json).await)["modified"],
        true,
        "status treats a changed core reporter as a modified managed asset"
    );
    let reporter_doctor = run_isolated(&harness, &ambient, &doctor_json).await;
    let reporter_doctor_text = String::from_utf8_lossy(&reporter_doctor.stdout).into_owned()
        + String::from_utf8_lossy(&reporter_doctor.stderr).as_ref();
    let reporter_doctor: Value =
        serde_json::from_slice(&reporter_doctor.stdout).expect("parse reporter doctor output");
    assert_eq!(reporter_doctor["ok"]["doctor"]["ok"], false);
    assert_eq!(check(&reporter_doctor["ok"], "asset_integrity").0, "fail");
    assert!(
        !reporter_doctor_text.contains("private reporter mutation sentinel"),
        "doctor does not expose modified reporter contents"
    );

    fs::write(plugin_root.join("hooks.py"), b"# explicitly modified\n")
        .expect("mutate managed plugin before uninstall");
    let previous_uninstall_marker = previous_inventory_marker(&hermes.marker());
    fs::remove_file(&reporter_path).expect("remove asset absent from previous inventory");
    write_marker(&marker_path, &previous_uninstall_marker);
    assert_eq!(
        err_of(&run_isolated(&harness, &ambient, &uninstall_json).await)["code"],
        "hermes_modified_confirmation_required"
    );
    fs::remove_file(&policy_path).expect("remove the original external policy before uninstall");
    let mut confirmed_uninstall = uninstall_json.clone();
    confirmed_uninstall.insert(confirmed_uninstall.len() - 1, "--confirm-modified");
    let uninstalled = ok_of(&run_isolated(&harness, &ambient, &confirmed_uninstall).await);
    assert_eq!(uninstalled["installed"], false);
    assert!(
        !ambient.exists(),
        "the lifecycle never touched the ambient Hermes home"
    );
    harness.stop().await;
}

/// Signed packages whose sidecar contract is violated never reach the plugin tree.
#[tokio::test]
async fn sidecar_violations_in_a_signed_package_fail_install() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let (_, digest, _, _) = install_official(&harness, &key).await;
    let hermes = HermesFixture::new(&harness.env);
    hermes.install(&harness).await;

    let init_path = "__init__.py";
    let init = String::from_utf8(operator_file(init_path)).expect("init UTF-8");
    assert_eq!(init.matches(POLICY_TOKEN).count(), 1);
    let mut cases: Vec<(&str, Vec<ArchiveEntry>)> = Vec::new();

    let mut extra = package_entries();
    extra.push(ArchiveEntry {
        path: "operator/x.py".to_owned(),
        contents: b"print('unlisted')\n".to_vec(),
        executable: false,
    });
    cases.push(("an unlisted operator file", extra));

    let mut mismatch = package_entries();
    let tools_digest = sha256_hex(entry(&mismatch, "operator/tools.py"));
    let sidecar = entry_mut(&mut mismatch, "operator.toml");
    let text = String::from_utf8(sidecar.contents.clone()).expect("sidecar UTF-8");
    sidecar.contents = text
        .replacen(&tools_digest, &"0".repeat(64), 1)
        .into_bytes();
    cases.push(("a mismatched sidecar digest", mismatch));

    let mut tokenless = package_entries();
    replace_operator_file(
        &mut tokenless,
        init_path,
        init.replacen(POLICY_TOKEN, "\"/fixed/policy.json\"", 1)
            .into_bytes(),
    );
    cases.push(("an init without the policy token", tokenless));

    let mut repeated = package_entries();
    replace_operator_file(
        &mut repeated,
        init_path,
        format!("{init}\nSECOND_POLICY_PATH = {POLICY_TOKEN}\n").into_bytes(),
    );
    cases.push(("an init with the policy token twice", repeated));

    // The daemon accepts other probe arguments, but the integration runs only
    // the fixed `hermes --version`, so it would check another output.
    let mut probe_args = package_entries();
    let descriptor = entry_mut(&mut probe_args, "runtime.toml");
    let text = String::from_utf8(descriptor.contents.clone()).expect("descriptor UTF-8");
    assert!(text.contains(r#"args = ["--version"], min"#), "{text}");
    descriptor.contents = text
        .replacen(r#"args = ["--version"], min"#, r#"args = ["-V"], min"#, 1)
        .into_bytes();
    cases.push(("a version probe with other arguments", probe_args));

    let mut published = Vec::new();
    for (index, (name, mut entries)) in cases.into_iter().enumerate() {
        // Above the installed package version, so each case is a new version.
        let version = format!("1.3.{}", index + 2);
        set_version(&mut entries, &version);
        let (bytes, case_digest) = archive_of(&entries);
        let archive = write_archive(&harness, &format!("hermes-{version}.tar.zst"), &bytes);
        published.push((name, version, case_digest, archive));
    }
    let catalog = write_catalog(
        &harness,
        &key,
        2,
        published
            .iter()
            .map(|(_, version, case_digest, _)| catalog_entry(version, case_digest))
            .collect(),
    );
    for (name, _, case_digest, archive) in &published {
        update_package(&harness, archive, &catalog, case_digest).await;
        assert_source_findings(&harness, &hermes, true, Some("hermes_invalid_asset"), name).await;
        hermes
            .refuses_install_and_update(&harness, "hermes_invalid_asset", name)
            .await;
    }
    assert_source_hint(&harness, &hermes, "hermes_invalid_asset").await;

    select_package(&harness, &digest).await;
    assert_source_findings(&harness, &hermes, false, None, "valid package reselected").await;
    harness.stop().await;
}

/// The command that installs the official Hermes package from an extracted
/// release archive, as a recovery hint names it.
const RELEASE_INSTALL_COMMAND: &str =
    "`pohunek plugin install runtime/packages/hermes.tar.zst --catalog runtime/runtime-catalog.json`";

/// System directories the clean host's `PATH` searches after its fake
/// `hermes`: they hold the shell and `sleep` the fake runs, and no agent
/// runtime of a test host.
const SYSTEM_PATH: &str = "/usr/bin:/bin";

/// The daemon serves `hermes` from nothing but the official package. On a host
/// whose `PATH` finds a `hermes` of the locked release, a bare `session new
/// --agent hermes` is refused with the release install as the hint and the
/// assistant finds no capable agent; after the catalog install the same
/// request launches a session pinned to the package, and the assistant picks
/// `hermes`.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario walks the whole install, launch and uninstall refusal sequence"
)]
async fn hermes_launches_only_from_the_installed_official_package() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let mut path = ProcessEnv::lock();
    let fakes = pohunek_test_support::tempdir().expect("create the fake hermes directory");
    let lock: Value = serde_json::from_slice(
        &fs::read(workspace_root().join(LOCK_PATH)).expect("read compatibility lock"),
    )
    .expect("the compatibility lock is JSON");
    let release = lock["upstream"]["release"]
        .as_str()
        .expect("locked release");
    let banner = lock["upstream"]["version_output"]
        .as_str()
        .expect("locked version output")
        .replace("{release}", release);
    write_executable(
        fakes.path().join("hermes"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then printf '%s\\n' '{banner}'; exit 0; fi\nexec sleep 30\n"
        ),
    )
    .expect("write the fake hermes");
    let mut search = std::ffi::OsString::from(fakes.path());
    search.push(":");
    search.push(SYSTEM_PATH);
    path.set("PATH", search);
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let cwd = harness.env.cwd().to_path_buf();
    let launch = || async {
        harness
            .json(&[
                "session",
                "new",
                "--agent",
                "hermes",
                "--cwd",
                path_str(&cwd),
            ])
            .await
    };
    let assistant = || async {
        harness
            .json(&[
                "assistant",
                "--print-prompt",
                "--no-snapshot",
                "--no-start-daemon",
            ])
            .await
    };

    let (code, refused) = launch().await;
    assert_eq!(code, 1, "no runtime serves hermes: {refused}");
    assert_eq!(
        refused["err"]["code"], "agent_profile_not_found",
        "{refused}"
    );
    let hint = refused["err"]["recover"].as_str().expect("a recovery hint");
    assert!(hint.contains(RELEASE_INSTALL_COMMAND), "{hint}");
    let (code, refused) = assistant().await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(refused["err"]["code"], "no_capable_agent", "{refused}");
    let hint = refused["err"]["recover"].as_str().expect("a recovery hint");
    assert!(hint.contains("`hermes`"), "{hint}");
    assert!(
        hint.contains("pohunek plugin install runtime/packages/<runtime>.tar.zst --catalog runtime/runtime-catalog.json"),
        "{hint}"
    );
    assert!(!hint.contains("on the daemon's PATH"), "{hint}");
    // A bare hook install names only the runtimes whose hooks the daemon
    // installs: the CLI installs the Hermes operator plugin, with its own
    // target selection.
    let (code, refused) = harness.json(&["integration", "install"]).await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "integration_no_managed_runtime",
        "{refused}"
    );
    let hint = refused["err"]["recover"].as_str().expect("a recovery hint");
    assert!(!hint.contains("hermes"), "{hint}");

    let (_, digest, _, _) = install_official(&harness, &key).await;
    let (code, launched) = launch().await;
    assert_eq!(code, 0, "{launched}");
    assert_eq!(launched["ok"]["agent_base"], "hermes", "{launched}");
    let id = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    // The session pins the package digest, so the package cannot go away
    // under it.
    let (code, refused) = harness
        .json(&["plugin", "uninstall", PACKAGE_ID, "--yes"])
        .await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(refused["err"]["code"], "package_referenced", "{refused}");
    selected_package(&harness, &digest).await;
    // The agent is selected; the knowledge bundle comes from the context package.
    let (_, no_bundle) = assistant().await;
    assert_eq!(
        no_bundle["err"]["code"], "assistant_package_missing",
        "{no_bundle}"
    );
    // A bundle older than the serving daemon (which reports `0.0.0-test`)
    // names the command that updates it; one at the daemon's version carries
    // no note.
    install_assistant_context_package(&harness, &cwd, "0.0.0-alpha.1", false).await;
    let (code, picked) = assistant().await;
    assert_eq!(code, 0, "{picked}");
    assert_eq!(picked["ok"]["agent"], "hermes", "{picked}");
    let note = picked["ok"]["knowledge_bundle_note"]
        .as_str()
        .expect("an older bundle carries a note");
    assert!(note.contains("0.0.0-alpha.1"), "{note}");
    assert!(note.contains("pohunek setup"), "{note}");
    let human = harness
        .run(&[
            "assistant",
            "--print-prompt",
            "--no-snapshot",
            "--no-start-daemon",
        ])
        .await;
    assert!(
        String::from_utf8_lossy(&human.stderr).contains("note: the assistant package"),
        "{human:?}"
    );
    assert!(
        !String::from_utf8_lossy(&human.stdout).contains("note:"),
        "the note stays off stdout: {human:?}"
    );
    // A bundle version that is not semantic never counts as older.
    install_assistant_context_package(&harness, &cwd, "nightly", true).await;
    let (code, unordered) = assistant().await;
    assert_eq!(code, 0, "{unordered}");
    assert!(
        unordered["ok"].get("knowledge_bundle_note").is_none(),
        "{unordered}"
    );
    install_assistant_context_package(&harness, &cwd, "0.0.0-test", true).await;
    let (code, current) = assistant().await;
    assert_eq!(code, 0, "{current}");
    assert!(
        current["ok"].get("knowledge_bundle_note").is_none(),
        "{current}"
    );

    let (code, stopped) = harness.json(&["session", "stop", &id]).await;
    assert_eq!(code, 0, "{stopped}");
    harness.stop().await;
}

// --- `plugin install --release` on a host with and without a daemon ---

/// Directory of the extracted daemon archive below the environment root.
const RELEASE_DIR: &str = "release";

/// Builds an extracted daemon archive that carries the Hermes package among
/// the release runtimes, signed by `key`. `alter` edits the staged tree
/// before it is sealed, so the archive verifies and the edit reaches the
/// release daemon's own checks.
fn sealed_release(
    env: &TestEnv,
    key: &ed25519_dalek::SigningKey,
    alter: impl FnOnce(&Path),
) -> PathBuf {
    let release = env.root().join(RELEASE_DIR);
    setup_release::stage_binaries(&release);
    let runtimes: Vec<&str> = setup_release::RELEASE_RUNTIMES
        .iter()
        .copied()
        .chain(["hermes"])
        .collect();
    setup_release::sign_runtimes(&release, key, &runtimes);
    alter(&release);
    setup_release::seal(&release);
    release
}

/// Runs `pohunek plugin install --release` against `release` with no daemon.
fn install_release(env: &TestEnv, release: &Path, extra: &[&str]) -> Output {
    env.command(bin_exe("pohunek"))
        .args(["plugin", "install", "--release", path_str(release)])
        .args(["--runtime", "hermes", "--json"])
        .args(extra)
        .output()
        .expect("run the pohunek binary")
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is one JSON document ({error}): {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// A host without a daemon or a service installs the Hermes package from an
/// extracted daemon archive; the Hermes integration then installs from it and
/// its doctor passes `asset_source`.
#[test]
fn a_cli_only_host_installs_the_release_package_and_the_integration_uses_it() {
    let env = TestEnv::new().expect("hermetic test environment");
    let hermes = HermesFixture::new(&env);
    let release = sealed_release(&env, &test_key(), |_| {});
    let plugins = env.state_home().join("pohunek/plugins");

    let output = install_release(&env, &release, &["--yes"]);

    assert!(output.status.success(), "{}", json_of(&output));
    let document = json_of(&output);
    assert_eq!(document["ok"]["route"], "offline", "{document:#}");
    assert_eq!(document["ok"]["packages"][0]["runtime"], "hermes");
    assert_eq!(document["ok"]["packages"][0]["status"], "present");
    assert!(plugins.join("registry.json").exists());
    assert!(
        !env.config_home().join("pohunek/service.toml").exists(),
        "no service is installed"
    );

    let installed = env
        .command(bin_exe("pohunek"))
        .args(hermes.install_args())
        .arg("--json")
        .output()
        .expect("run the pohunek binary");
    assert!(installed.status.success(), "{}", json_of(&installed));
    let doctor = env
        .command(bin_exe("pohunek"))
        .args(hermes.args("doctor"))
        .arg("--json")
        .output()
        .expect("run the pohunek binary");
    assert_eq!(check(&json_of(&doctor)["ok"], "asset_source").0, "pass");
    assert!(
        note_of(&json_of(&doctor)["ok"], "asset_source").is_none(),
        "the package this release ships raises no version note"
    );
}

/// The `note` of the doctor check `code`, when it carries one.
fn note_of<'a>(envelope: &'a Value, code: &str) -> Option<&'a str> {
    envelope["doctor"]["checks"]
        .as_array()
        .expect("doctor checks")
        .iter()
        .find(|entry| entry["code"] == code)
        .and_then(|entry| entry["note"].as_str())
}

/// A host whose installed Hermes package is not the version this release
/// ships (a CLI upgraded without the matching package) passes `asset_source`
/// with a note that names the recovery, and the doctor stays `ok`.
#[test]
fn doctor_notes_a_selected_package_that_is_not_the_one_this_release_ships() {
    let env = TestEnv::new().expect("hermetic test environment");
    let hermes = HermesFixture::new(&env);
    let key = test_key();
    // `second_release` replaces the staged release, so stage the first one.
    sealed_release(&env, &key, |_| {});
    let release = second_release(&env, &key, "1.2.9");
    assert!(install_release(&env, &release, &["--yes"]).status.success());
    let installed = env
        .command(bin_exe("pohunek"))
        .args(hermes.install_args())
        .arg("--json")
        .output()
        .expect("run the pohunek binary");
    assert!(installed.status.success(), "{}", json_of(&installed));

    let doctor = env
        .command(bin_exe("pohunek"))
        .args(hermes.args("doctor"))
        .arg("--json")
        .output()
        .expect("run the pohunek binary");

    let document = json_of(&doctor);
    assert_eq!(check(&document["ok"], "asset_source").0, "pass");
    assert_eq!(document["ok"]["doctor"]["ok"], true, "{document:#}");
    let note = note_of(&document["ok"], "asset_source").expect("a version note");
    assert!(
        note.contains("plugin install --release") && note.contains("integration update"),
        "{note}"
    );
}

/// Without `--yes` and without a terminal the run is refused before anything
/// runs, and nothing is written.
#[test]
fn an_offline_release_install_without_consent_changes_nothing() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |_| {});

    let output = install_release(&env, &release, &[]);

    assert!(!output.status.success());
    assert_eq!(
        json_of(&output)["err"]["code"],
        "release_install_consent_required"
    );
    assert!(!env.state_home().join("pohunek/plugins").exists());
}

/// A package archive altered before sealing passes the archive check and is
/// refused by the release daemon's own catalog digest check.
#[test]
fn an_altered_package_archive_is_refused_by_the_release_daemon() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |release| {
        // A well-formed archive the catalog does not list.
        let archive = release.join("runtime/packages/hermes.tar.zst");
        let mut entries = package_entries();
        set_version(&mut entries, "1.9.0");
        let (bytes, _digest) = archive_of(&entries);
        fs::write(&archive, bytes).expect("swap in an unlisted archive");
    });

    let output = install_release(&env, &release, &["--yes"]);

    assert!(!output.status.success());
    let error = json_of(&output)["err"].clone();
    assert_eq!(error["code"], "release_install_blocked", "{error:#}");
    assert!(
        error["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains("hermes") && msg.contains("package_untrusted")),
        "{error:#}"
    );
    assert!(!env.state_home().join("pohunek/plugins").exists());
}

/// A catalog altered before sealing fails its signature in the release daemon.
#[test]
fn an_altered_catalog_is_refused_by_the_release_daemon() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |release| {
        let catalog = release.join("runtime/runtime-catalog.json");
        let text = fs::read_to_string(&catalog).expect("the catalog");
        let altered = text.replacen("\"sequence\": 1", "\"sequence\": 9", 1);
        assert_ne!(altered, text, "the fixture alters the catalog");
        fs::write(&catalog, altered).expect("alter the catalog");
    });

    let output = install_release(&env, &release, &["--yes"]);

    assert!(!output.status.success());
    assert_eq!(json_of(&output)["err"]["code"], "release_install_blocked");
    assert!(!env.state_home().join("pohunek/plugins").exists());
}

/// A member changed after sealing fails the archive verification, and the
/// release daemon never runs.
#[test]
fn a_package_archive_altered_after_sealing_is_refused_before_anything_runs() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |_| {});
    let archive = release.join("runtime/packages/hermes.tar.zst");
    let mut bytes = fs::read(&archive).expect("the archive");
    bytes.push(0);
    fs::write(&archive, bytes).expect("alter the archive");

    let output = install_release(&env, &release, &["--yes"]);

    assert!(!output.status.success());
    let error = json_of(&output)["err"].clone();
    assert_eq!(error["code"], "release_install_blocked", "{error:#}");
    assert!(
        error["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains("failed its verification")),
        "{error:#}"
    );
    assert!(!env.state_home().join("pohunek/plugins").exists());
}

/// A release of another version than this pohunek is refused before its
/// daemon plans anything.
#[test]
fn a_release_of_another_version_is_refused() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |release| {
        write_executable(
            release.join("pohunekd"),
            "[ \"$1\" = --version ] && echo 'pohunekd 0.0.1'",
        )
        .expect("write the other-version daemon");
    });

    let output = install_release(&env, &release, &["--yes"]);

    assert!(!output.status.success());
    let error = json_of(&output)["err"].clone();
    assert_eq!(error["code"], "release_install_blocked", "{error:#}");
    assert!(
        error["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains("does not match this pohunek")),
        "{error:#}"
    );
    assert!(!env.state_home().join("pohunek/plugins").exists());
}

/// A running daemon owns the registry: the install goes over `package.install`
/// with the release's own archive and catalog, and no offline step runs.
#[tokio::test]
async fn a_running_daemon_installs_the_release_package_over_its_rpc() {
    let key = test_key();
    let harness = trusted_harness(&key).await;
    let release = harness.env.root().join(RELEASE_DIR);
    fs::create_dir_all(&release).expect("the release directory");
    setup_release::sign_runtimes(&release, &key, &["hermes"]);

    let (code, installed) = harness
        .json(&[
            "plugin",
            "install",
            "--release",
            path_str(&release),
            "--runtime",
            "hermes",
            "--yes",
        ])
        .await;

    assert_eq!(code, 0, "{installed:#}");
    assert_eq!(installed["ok"]["package"]["package"]["id"], PACKAGE_ID);
    let registry = harness.registry();
    assert!(
        registry
            .packages()
            .iter()
            .any(|record| record.identity().id.as_str() == PACKAGE_ID),
        "the daemon recorded the package"
    );
}

/// Replaces the staged release with one whose Hermes package is the
/// fixture package at `version` (a different archive than the built one) under
/// a catalog at sequence 2.
fn second_release(env: &TestEnv, key: &ed25519_dalek::SigningKey, version: &str) -> PathBuf {
    fs::remove_dir_all(env.root().join(RELEASE_DIR)).expect("remove the first release");
    let version = version.to_owned();
    sealed_release(env, key, move |release| {
        let mut entries = package_entries();
        if version != PACKAGE_VERSION {
            set_version(&mut entries, &version);
        }
        let (bytes, digest) = archive_of(&entries);
        fs::write(release.join("runtime/packages/hermes.tar.zst"), bytes).expect("archive");
        let catalog = catalog_of(2, WINDOW_END, vec![catalog_entry(&version, &digest)]);
        fs::write(
            release.join("runtime/runtime-catalog.json"),
            signed(key, catalog),
        )
        .expect("catalog");
    })
}

/// The same version under another digest than the installed one is refused
/// before consent, naming the real next step, and changes nothing.
#[test]
fn a_release_with_the_installed_version_under_another_digest_is_refused_before_consent() {
    let env = TestEnv::new().expect("hermetic test environment");
    let key = test_key();
    let first = sealed_release(&env, &key, |_| {});
    assert!(install_release(&env, &first, &["--yes"]).status.success());
    let registry =
        fs::read(env.state_home().join("pohunek/plugins/registry.json")).expect("registry");
    let second = second_release(&env, &key, PACKAGE_VERSION);

    let output = install_release(&env, &second, &["--yes"]);

    assert!(!output.status.success());
    let error = json_of(&output)["err"].clone();
    assert_eq!(error["code"], "release_install_blocked", "{error:#}");
    let message = error["msg"].as_str().expect("message");
    assert!(
        message.contains("plugin_update_same_version_other_digest")
            && message.contains("new version"),
        "{error:#}"
    );
    assert_eq!(
        fs::read(env.state_home().join("pohunek/plugins/registry.json")).expect("registry"),
        registry
    );
}

/// The next release's package is installed beside the old one and selected.
#[test]
fn a_release_with_a_newer_package_version_installs_beside_the_old_one() {
    let env = TestEnv::new().expect("hermetic test environment");
    let key = test_key();
    let first = sealed_release(&env, &key, |_| {});
    assert!(install_release(&env, &first, &["--yes"]).status.success());
    let second = second_release(&env, &key, "1.4.0");

    let output = install_release(&env, &second, &["--yes"]);

    assert!(output.status.success(), "{}", json_of(&output));
    let document = json_of(&output);
    assert_eq!(document["ok"]["packages"][0]["version"], "1.4.0");
    assert_eq!(
        document["ok"]["preview"]["packages"][0]["status"],
        "install"
    );
    let registry = fs::read_to_string(env.state_home().join("pohunek/plugins/registry.json"))
        .expect("registry");
    assert!(
        registry.contains("1.3.1") && registry.contains("1.4.0"),
        "{registry}"
    );
}

/// An unpinned official profile is bound by the same step; the preview in
/// the result names it before the apply.
#[test]
fn the_release_install_previews_and_reports_the_profile_pin_it_applies() {
    let env = TestEnv::new().expect("hermetic test environment");
    let profiles = env.config_home().join("pohunek/agents");
    fs::create_dir_all(&profiles).expect("profiles directory");
    fs::set_permissions(&profiles, fs::Permissions::from_mode(0o700)).expect("owner-only");
    let profile = profiles.join("hermes-official.toml");
    fs::write(&profile, "base = \"hermes\"\n").expect("profile");
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).expect("owner-only");
    let release = sealed_release(&env, &test_key(), |_| {});

    let output = install_release(&env, &release, &["--yes"]);

    assert!(output.status.success(), "{}", json_of(&output));
    let document = json_of(&output);
    assert_eq!(
        document["ok"]["preview"]["profiles"][0]["name"],
        "hermes-official"
    );
    assert_eq!(document["ok"]["preview"]["profiles"][0]["status"], "bind");
    assert_eq!(document["ok"]["profiles"][0]["status"], "bound");
    assert!(fs::read_to_string(&profile)
        .expect("profile")
        .contains("digest"));
}

/// The text result names the profile the step bound, as the JSON result does.
#[test]
fn the_text_result_of_the_release_install_names_the_bound_profile() {
    let env = TestEnv::new().expect("hermetic test environment");
    let profiles = env.config_home().join("pohunek/agents");
    fs::create_dir_all(&profiles).expect("profiles directory");
    fs::set_permissions(&profiles, fs::Permissions::from_mode(0o700)).expect("owner-only");
    let profile = profiles.join("hermes-official.toml");
    fs::write(&profile, "base = \"hermes\"\n").expect("profile");
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).expect("owner-only");
    let release = sealed_release(&env, &test_key(), |_| {});

    let output = env
        .command(bin_exe("pohunek"))
        .args(["plugin", "install", "--release", path_str(&release)])
        .args(["--runtime", "hermes", "--yes"])
        .output()
        .expect("run the pohunek binary");

    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.lines().any(
            |line| line.starts_with("installed: profile hermes-official (hermes)")
                && line.ends_with("bound")
        ),
        "{text}"
    );
}

/// A release daemon whose apply reports another catalog trust state than the
/// preview promised is an incomplete install, not a success.
#[test]
fn an_apply_that_leaves_another_catalog_state_than_previewed_is_incomplete() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |release| {
        // Wraps the release daemon so that an apply reports the catalog as
        // already current instead of recorded.
        let daemon = release.join("pohunekd");
        let real = release.join("pohunekd.real");
        fs::rename(&daemon, &real).expect("move the daemon aside");
        write_executable(
            &daemon,
            "#!/bin/sh\nreal=\"${0%/*}/pohunekd.real\"\n\
             case \"$*\" in\n\
             *ensure-official-runtimes*--dry-run*) exec \"$real\" \"$@\" ;;\n\
             *ensure-official-runtimes*) \"$real\" \"$@\" | sed 's/\"catalog\": *\"recorded\"/\"catalog\":\"current\"/' ;;\n\
             *) exec \"$real\" \"$@\" ;;\n\
             esac\n",
        )
        .expect("write the wrapper");
    });

    let output = install_release(&env, &release, &["--yes"]);

    assert!(!output.status.success(), "{}", json_of(&output));
    let error = json_of(&output)["err"].clone();
    assert_eq!(error["code"], "release_install_incomplete", "{error:#}");
    assert!(
        error["msg"]
            .as_str()
            .expect("message")
            .contains("catalog trust state"),
        "{error:#}"
    );
}

/// A daemon that holds the instance lock without answering its socket owns
/// the registry: the apply is refused as a blocked install, not as an
/// incomplete one, and nothing is written.
#[test]
fn a_held_daemon_lock_blocks_the_offline_release_install() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |_| {});
    let runtime = env.runtime_dir().join("pohunek");
    fs::create_dir_all(&runtime).expect("runtime directory");
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).expect("owner-only");
    let _running = pohunek_daemon::lock::InstanceLock::acquire(&runtime.join("daemon.lock"))
        .expect("a daemon holds the instance lock");

    let output = install_release(&env, &release, &["--yes"]);

    assert!(!output.status.success());
    let error = json_of(&output)["err"].clone();
    assert_eq!(error["code"], "release_install_blocked", "{error:#}");
    assert!(
        error["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains("holds the instance lock")),
        "{error:#}"
    );
    assert!(!env.state_home().join("pohunek/plugins").exists());
}

/// Writes the installed `service.toml` of a service at `version`.
fn write_installed_service(env: &TestEnv, version: &str) -> PathBuf {
    let config = env.config_home().join("pohunek");
    fs::create_dir_all(&config).expect("config directory");
    let path = config.join("service.toml");
    for root in [
        env.state_home().join("pohunek"),
        env.runtime_dir().join("pohunek"),
    ] {
        fs::create_dir_all(&root).expect("service root");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("owner-only");
    }
    service_file::write_service_file_at(
        &path,
        env.root(),
        &env.state_home().join("pohunek"),
        &env.runtime_dir().join("pohunek"),
        &env.cache_home().join("pohunek").join("session-tmp"),
        &["PATH".to_owned()],
        version,
    );
    path
}

/// A service of another version owns the registry through its own release:
/// the offline install is refused before anything runs.
#[test]
fn an_installed_service_of_another_version_blocks_the_offline_release_install() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |_| {});
    write_installed_service(&env, "0.0.1");

    let output = install_release(&env, &release, &["--yes"]);

    assert!(!output.status.success());
    let error = json_of(&output)["err"].clone();
    assert_eq!(error["code"], "release_install_blocked", "{error:#}");
    assert!(
        error["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains("service runs version 0.0.1")),
        "{error:#}"
    );
    assert!(!env.state_home().join("pohunek/plugins").exists());
}

/// A stopped service of this version installs the package offline and its
/// service file is left as it was.
#[test]
fn a_stopped_service_of_this_version_installs_the_release_package_offline() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |_| {});
    let service = write_installed_service(&env, env!("CARGO_PKG_VERSION"));
    let before = fs::read(&service).expect("service file");

    let output = install_release(&env, &release, &["--yes"]);

    assert!(output.status.success(), "{}", json_of(&output));
    assert_eq!(json_of(&output)["ok"]["route"], "offline");
    assert_eq!(fs::read(&service).expect("service file"), before);
}

/// A pending service transaction stops the install before anything runs.
#[test]
fn a_pending_service_transaction_blocks_the_offline_release_install() {
    let env = TestEnv::new().expect("hermetic test environment");
    let release = sealed_release(&env, &test_key(), |_| {});
    let state = env.state_home().join("pohunek");
    fs::create_dir_all(&state).expect("state directory");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).expect("owner-only state");
    let record = pohunek_cli::service::record::Record {
        schema_version: pohunek_cli::service::record::SCHEMA_VERSION,
        operation: pohunek_cli::service::record::Operation::Install,
        version: "9.9.9-pending".to_owned(),
        prefix: env.home().join(".local"),
        previous_version: None,
        version_dir_preexisted: false,
        config_backup: None,
        step: pohunek_cli::service::record::Step::Started,
        rolling_back: false,
        runtime_stop: false,
        runtime_backup: None,
        launchd_default_path: None,
        launchd_boot_identity: None,
        accepted_risks: None,
        refresh: None,
    };
    pohunek_cli::service::record::Store::new(state)
        .save(&record)
        .expect("record the pending transaction");

    let output = install_release(&env, &release, &["--yes"]);

    assert!(!output.status.success());
    let error = json_of(&output)["err"].clone();
    assert_eq!(error["code"], "release_install_blocked", "{error:#}");
    assert!(
        error["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains("interrupted install")),
        "{error:#}"
    );
    assert!(!env.state_home().join("pohunek/plugins").exists());
}
