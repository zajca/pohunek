//! The official Codex runtime package (`runtime-packages/codex`).
//!
//! Pure tests always run: they build the package directory, parse it through
//! the same path `plugin install` uses, compare it with the built-in Codex
//! descriptor and detection manifest release v0.34.2 shipped (golden copies in
//! `compat/codex/builtin-v0.34`), and check it against the compatibility lock
//! and the screens captured from a real Codex (`compat/codex/screens`).
//! The daemon-backed tests install the built archive through `pohunek plugin
//! install --catalog` against a throwaway signing key and trust anchor, so the
//! package serves `codex` with official trust; the daemon compiles no Codex in,
//! so nothing else serves it. The real-Codex tests additionally drive an actual
//! `codex` binary; see their documentation for the opt-in.

// Rust guideline compliant 2026-10-13

#![cfg(unix)]

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use captures::HomeSeed;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use package::directory::build_directory_archive;
use package::{read_archive, CatalogEntry, Limits, PackageDigest};
use pohunek_daemon::agent::host::{
    definition_from_archive, DefinitionError, DefinitionOrigin, HandlerId, HeadKeyPath,
    InputReadiness, LaunchProgram, RuntimeDefinition, TranscriptParser,
};
use pohunek_daemon::agent::{NativeReferenceStrategy, SessionRef};
use pohunek_daemon::catalog_anchor::CatalogTrust;
use pohunek_daemon::detect::{
    ActivityTransition, DetectionConfig, Detector, DetectorConfig, Manifest,
};
use pohunek_daemon::procwatch::{ProcessFact, StartIdentity};
use pohunek_daemon::session::HostTrustAnchor;
#[cfg(target_os = "linux")]
use pohunek_test_support::fs::copy_shell_image;
use pohunek_test_support::fs::write_executable;
use pohunek_test_support::process_env::ProcessEnv;
use pohunek_test_support::wait::{poll_until, wait_until};
use pohunek_test_support::workspace_root;
use protocol::{
    AgentActivity, BindingProvenance, PackageId, PackageVersion, RuntimeId, StateSource,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

#[cfg(target_os = "linux")]
#[path = "codex_package/launch_hooks.rs"]
mod launch_hooks;

#[path = "codex_package/captures.rs"]
mod captures;

#[path = "codex_package/clean_host.rs"]
mod clean_host;
#[path = "codex_package/program_status.rs"]
mod program_status;
#[path = "codex_package/screens.rs"]
mod screens;
#[path = "codex_package/wrappers.rs"]
mod wrappers;

use program_status::{
    ALTERNATE_SCREEN_FACT, BACKGROUND_FOOTER_MARK, CAPTURE_VARIABLE, OUTPUT_PAGE_BYTES,
    REDRAW_PAUSE_MS, WORKING_ROW_MARK,
};
use screens::{
    detector_for, dialog, drop_dead_strings, frame_bytes, load_frame, screen_activity,
    top_level_frames, transitions, width_frames, Meaning, BACKGROUND_RULE, DEFAULT_COLUMNS,
    POPUP_CAPTURE_COLUMNS,
};
use wrappers::write_fake_codex;

#[path = "support/capture.rs"]
mod capture;
#[path = "support/native_reference_diagnostics.rs"]
mod native_reference_diagnostics;
#[path = "support/plugin_harness.rs"]
mod plugin_harness;
#[path = "../../cli/tests/support/responses_stub.rs"]
mod responses_stub;

use native_reference_diagnostics::{NativeReferenceDiagnostics, MAX_EVENTS};
use plugin_harness::{path_str, Harness};
use pohunek_test_support::catalog::{
    attestations_for, catalog_of, host_platform, root_of, signed, test_key, ANY_CORE, RUNTIME_API,
    WINDOW_END, WINDOW_START,
};
use responses_stub::ResponsesStub;

/// Directory of the package source, relative to the workspace root.
const PACKAGE_DIR: &str = "runtime-packages/codex";

/// Compatibility lock of the package, relative to the workspace root.
const LOCK_PATH: &str = "compat/codex/compatibility-lock.json";

/// Captured screens, relative to the workspace root.
const SCREENS_DIR: &str = "compat/codex/screens";

/// Screens of the previous verified release, kept so the supported minimum
/// stays verified. Dialogs the newest release could not be recaptured for
/// (login, trust, question) live only here.
const PREVIOUS_SCREENS_DIR: &str = "compat/codex/screens/n-1";

/// Where release [`GOLDEN_TAG`] kept the built-in Codex descriptor, relative
/// to the workspace root; the golden's header names it.
const BUILTIN_DESCRIPTOR: &str = "crates/daemon/src/agent/builtin/codex.toml";

/// Where release [`GOLDEN_TAG`] kept the built-in Codex detection manifest,
/// relative to the workspace root; the golden's header names it.
const BUILTIN_MANIFEST: &str = "crates/daemon/src/detect/manifests/codex.toml";

/// Release whose built-in Codex descriptor and manifest the goldens copy.
const GOLDEN_TAG: &str = "v0.34.2";

/// Golden copy of [`BUILTIN_DESCRIPTOR`] at [`GOLDEN_TAG`], relative to the
/// workspace root.
const GOLDEN_DESCRIPTOR: &str = "compat/codex/builtin-v0.34/runtime.toml";

/// Golden copy of [`BUILTIN_MANIFEST`] at [`GOLDEN_TAG`], relative to the
/// workspace root.
const GOLDEN_MANIFEST: &str = "compat/codex/builtin-v0.34/detect.toml";

/// Name the golden descriptor's `detect_manifest` gives the built-in manifest.
const GOLDEN_MANIFEST_NAME: &str = "codex";

/// Package id the descriptor declares.
pub(super) const PACKAGE_ID: &str = "pohunek.runtime.codex";

/// Version of the package the descriptor declares.
const PACKAGE_VERSION: &str = "1.15.0";

/// Package version the golden built-in descriptor declares.
const GOLDEN_PACKAGE_VERSION: &str = "1.0.0";

fn package_dir() -> PathBuf {
    workspace_root().join(PACKAGE_DIR)
}

/// The canonical archive of the package directory and its digest.
pub(super) fn built_archive() -> (Vec<u8>, PackageDigest) {
    let bytes = build_directory_archive(&package_dir(), &Limits::DEFAULT)
        .expect("the package directory builds");
    let digest = read_archive(&bytes, &Limits::DEFAULT)
        .expect("the archive reads")
        .digest()
        .clone();
    (bytes, digest)
}

/// The definition `plugin install` derives from the package directory.
pub(super) fn installed_definition() -> RuntimeDefinition {
    let (bytes, digest) = built_archive();
    let archive = read_archive(&bytes, &Limits::DEFAULT).expect("the archive reads");
    definition_from_archive(archive.entries(), &digest)
        .expect("the daemon accepts the package descriptor")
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

/// The built-in Codex definition release v0.34.2 shipped, parsed from the
/// goldens the way the daemon parses its embedded descriptors.
fn golden_definition() -> RuntimeDefinition {
    let manifest = Manifest::parse_str(&golden_body(GOLDEN_MANIFEST, BUILTIN_MANIFEST))
        .expect("the golden manifest parses");
    RuntimeDefinition::from_toml(
        &golden_body(GOLDEN_DESCRIPTOR, BUILTIN_DESCRIPTOR),
        |package| DefinitionOrigin::Builtin {
            package: Some(package),
        },
        |name| {
            if name == GOLDEN_MANIFEST_NAME {
                Ok(Arc::new(manifest))
            } else {
                Err(DefinitionError::UnknownManifest)
            }
        },
    )
    .expect("the golden descriptor parses")
}

pub(super) fn read_lock() -> Value {
    let text = fs::read_to_string(workspace_root().join(LOCK_PATH)).expect("read the lock");
    serde_json::from_str(&text).expect("the lock is JSON")
}

/// The release the compatibility lock pins.
pub(super) fn locked_release() -> String {
    read_lock()["upstream"]["release"]
        .as_str()
        .expect("lock release")
        .to_owned()
}

fn read_toml(relative: &str) -> toml::Table {
    let text = fs::read_to_string(workspace_root().join(relative)).expect("read the TOML file");
    text.parse().expect("the file is TOML")
}

#[test]
fn the_package_directory_builds_reproducibly_with_its_declared_files() {
    let (first, digest) = built_archive();
    let (second, again) = built_archive();
    assert_eq!(first, second, "two builds produce the same bytes");
    assert_eq!(digest, again);
    let archive = read_archive(&first, &Limits::DEFAULT).expect("the archive reads");
    let paths: Vec<&str> = archive
        .entries()
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(
        paths,
        ["detect.toml", "runtime.toml", "sandbox/config.toml"],
        "the archive holds descriptor, manifest and sandbox config; the hook reporter stays core-owned and evidence lives in compat/codex"
    );
}

/// Optional variable naming an archive built by `cargo xtask package build`.
///
/// The CI job sets it; the test then requires that archive and the in-process
/// build of the same directory to carry the same digest.
const ARCHIVE_VARIABLE: &str = "POHUNEK_CODEX_PACKAGE_ARCHIVE";

#[test]
fn the_xtask_build_has_the_digest_of_the_in_process_build() {
    let Some(path) = std::env::var_os(ARCHIVE_VARIABLE) else {
        return;
    };
    let supplied = fs::read(&path).expect("read the supplied archive");
    let supplied_digest = read_archive(&supplied, &Limits::DEFAULT)
        .expect("the supplied archive reads")
        .digest()
        .clone();
    let (_bytes, digest) = built_archive();
    assert_eq!(
        supplied_digest, digest,
        "`cargo xtask package build` and the in-process build of {PACKAGE_DIR} differ"
    );
}

#[test]
fn the_descriptor_declares_the_verified_codex_launch_contract() {
    let definition = installed_definition();
    assert_eq!(definition.runtime_id().as_str(), "codex");
    assert_eq!(definition.display_name(), "Codex");
    assert_eq!(
        definition.program(),
        &LaunchProgram::Fixed("codex".to_owned())
    );
    assert!(definition.default_args().is_empty());
    assert!(
        definition.prompt_arg(),
        "the prompt is a trailing positional argument"
    );
    match &definition.binding().provenance {
        BindingProvenance::Package { package, .. } => {
            assert_eq!(package.id.as_str(), PACKAGE_ID);
            assert_eq!(package.version.as_str(), PACKAGE_VERSION);
        }
        other @ BindingProvenance::Builtin { .. } => {
            panic!("a package-served runtime, got {other:?}")
        }
    }

    let rules = definition.input_rules();
    assert!(rules.bracketed_paste, "Codex enables bracketed paste");
    assert_eq!(rules.submit_delay, Duration::from_millis(150));

    assert_eq!(
        definition.native_reference_strategy(),
        NativeReferenceStrategy::Hook,
        "the SessionStart hook reports the conversation id"
    );
    let native = definition.native().expect("native recovery is declared");
    assert!(native.assigned().is_none(), "core assigns no reference");
    let reference = SessionRef::id("0197aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee").expect("reference");
    assert_eq!(
        native.resume_argv(&reference).expect("resume"),
        ["resume", reference.value()]
    );

    assert_eq!(
        definition.integration_handler().map(HandlerId::as_str),
        Some("codex-launch-hook-v1")
    );
    assert_eq!(
        definition.hook_schema().map(|schema| schema.id),
        Some("identity-subagent-v1")
    );
    let home = definition.config_home().expect("a config home is declared");
    assert_eq!(home.env(), "CODEX_HOME");
    assert_eq!(home.default_relative(), ".codex");
    let transcripts = definition
        .transcripts()
        .expect("a transcript tree is declared");
    assert_eq!(transcripts.parser(), TranscriptParser::JsonlHeadV1);
    assert_eq!(
        transcripts.dir(),
        "sessions",
        "Codex keeps its rollouts below `sessions`"
    );
    let head = transcripts.head_paths();
    assert_eq!(
        head.id().map(HeadKeyPath::keys),
        Some(&["payload".to_owned(), "id".to_owned()][..]),
        "a rollout head keeps the session id at `payload.id`"
    );
    assert_eq!(
        head.cwd().map(HeadKeyPath::keys),
        Some(&["payload".to_owned(), "cwd".to_owned()][..]),
        "a rollout head keeps the working directory at `payload.cwd`"
    );
}

/// The same facts as data: the package descriptor and the golden built-in
/// descriptor are equal tables once the package version, the manifest
/// reference, the version probe and the transcript tree, the fields that differ
/// by design, are removed. The package version is above the golden's because
/// the package declares the transcript tree.
#[test]
fn the_package_descriptor_file_equals_the_builtin_descriptor_file() {
    let strip = |mut table: toml::Table, version: &str| {
        assert_eq!(
            table
                .remove("version")
                .as_ref()
                .and_then(toml::Value::as_str),
            Some(version)
        );
        let runtime = table
            .get_mut("runtime")
            .and_then(toml::Value::as_table_mut)
            .expect("a [runtime] table");
        assert!(runtime.remove("detect_manifest").is_some());
        runtime.remove("version_probe");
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
    let mut package = strip(
        read_toml(&format!("{PACKAGE_DIR}/runtime.toml")),
        PACKAGE_VERSION,
    );
    for section in [
        "input",
        "resume",
        "native_reference",
        "integration",
        "config_home",
        "transcripts",
    ] {
        assert!(package.contains_key(section), "[{section}] is declared");
    }
    package.remove("transcripts");
    // What a session move carries exists only in the package.
    assert!(
        package.remove("transfer").is_some(),
        "[transfer] is declared"
    );
    // The `[sandbox]` recipe table exists only in the package, not v0.34.2.
    assert!(
        package.remove("sandbox").is_some_and(|v| v.is_table()),
        "[sandbox] is declared"
    );
    // The `--no-daemon` launch input comes from the Codex handler, and the
    // placement feature exists only in the package.
    let placement = package.remove("placement").expect("a [placement] table");
    assert_eq!(placement["keep_local_handler"].as_bool(), Some(true));
    // The features the head paths and the launch handler need exist only here.
    assert!(package.remove("requires").is_some());
    // The package delivers the built-in's hooks per launch instead of
    // installing them; the rest of `[integration]` stays the built-in's.
    let integration = package
        .get_mut("integration")
        .and_then(toml::Value::as_table_mut)
        .expect("an [integration] table");
    assert_eq!(
        integration
            .insert(
                "handler".to_owned(),
                toml::Value::String("codex-hook-v1".to_owned())
            )
            .as_ref()
            .and_then(toml::Value::as_str),
        Some("codex-launch-hook-v1")
    );
    // The agent skill location exists only in the package: Codex reads user
    // skills below the user's home, shared by every Codex home.
    let agent_skill = package
        .remove("agent_skill")
        .expect("an [agent_skill] table");
    assert_eq!(agent_skill["root"].as_str(), Some("user_home"));
    assert_eq!(agent_skill["dir"].as_str(), Some(".agents/skills"));
    // `ready` is the one key the package declares that v0.34.2 does not: the
    // built-in descriptor relied on the bracketed-paste enable signal. The
    // package opts into manifest-idle readiness so the startup update popup
    // cannot take the initial prompt (#1114).
    let input = package
        .get_mut("input")
        .and_then(toml::Value::as_table_mut)
        .expect("an [input] table");
    assert_eq!(
        input.remove("ready").as_ref().and_then(toml::Value::as_str),
        Some("manifest_idle"),
        "the package waits for the manifest's idle evidence"
    );
    let golden_text = golden_body(GOLDEN_DESCRIPTOR, BUILTIN_DESCRIPTOR);
    let golden: toml::Table = golden_text.parse().expect("the golden is TOML");
    assert!(
        !golden.contains_key("transcripts"),
        "v0.34.2 declares no transcript tree"
    );
    assert!(
        golden
            .get("input")
            .and_then(toml::Value::as_table)
            .is_some_and(|input| !input.contains_key("ready")),
        "v0.34.2 declares no input readiness"
    );
    assert_eq!(package, strip(golden, GOLDEN_PACKAGE_VERSION));
}

/// Rule the package adds to the golden built-in manifest: the folder trust
/// dialog of Codex 0.160, which the built-in never matched.
const FOLDER_TRUST_RULE: &str = "folder_trust_prompt";

/// Rule the package adds to the golden built-in manifest: the startup update
/// popup of Codex 0.160, which the built-in never matched.
const UPDATE_POPUP_RULE: &str = "startup_update_prompt";

/// Rule the package adds for the hook-trust review screen (Codex 0.180.0).
const HOOKS_REVIEW_RULE: &str = "hooks_review_prompt";

/// Rule the package adds for the resume working-directory question (Codex 0.180.0).
const RESUME_DIRECTORY_RULE: &str = "resume_directory_prompt";

/// The manifest file is the golden built-in manifest of release v0.34.2 plus
/// folder, update and login/settings rules: same process matchers, and
/// every built-in rule in the same order with the same fields.
#[test]
fn the_package_manifest_preserves_builtin_rules_and_adds_startup_dialog_rules() {
    let package = read_toml(&format!("{PACKAGE_DIR}/detect.toml"));
    let golden_text = golden_body(GOLDEN_MANIFEST, BUILTIN_MANIFEST);
    let mut golden: toml::Table = golden_text.parse().expect("the golden is TOML");
    drop_dead_strings(&mut golden);
    let mut builtin_rules = package.clone();
    builtin_rules
        .get_mut("rules")
        .and_then(toml::Value::as_array_mut)
        .expect("rules")
        .retain(|rule| {
            !matches!(
                rule["id"].as_str(),
                Some(
                    FOLDER_TRUST_RULE
                        | UPDATE_POPUP_RULE
                        | HOOKS_REVIEW_RULE
                        | RESUME_DIRECTORY_RULE
                        | "startup_login_prompt"
                        | "startup_api_key_prompt"
                        | "startup_incompatible_settings_prompt"
                        | BACKGROUND_RULE
                )
            )
        });
    builtin_rules.remove("program_status");
    // The package deliberately diverges from the built-in copy in one rule: the
    // working title must name a thread or project after the spinner, so the
    // title-generation placeholder of an idle unnamed thread (`⠴ | cxw`) is not
    // a working turn (#1486).
    let golden_working = golden["rules"]
        .as_array()
        .and_then(|rules| {
            rules
                .iter()
                .find(|rule| rule["id"].as_str() == Some("osc_title_working"))
        })
        .expect("the golden working title rule")["regex"]
        .clone();
    let working = builtin_rules
        .get_mut("rules")
        .and_then(toml::Value::as_array_mut)
        .and_then(|rules| {
            rules
                .iter_mut()
                .find(|rule| rule["id"].as_str() == Some("osc_title_working"))
        })
        .expect("the package working title rule");
    assert_eq!(
        working["regex"].as_array().map(Vec::len),
        Some(1),
        "one working title pattern"
    );
    assert_eq!(
        working["regex"][0].as_str(),
        Some(r"^[\x{2800}-\x{28FF}] [^|\s]")
    );
    working["regex"] = golden_working;
    assert_eq!(builtin_rules, golden);
    let ids: Vec<&str> = package["rules"]
        .as_array()
        .expect("rules")
        .iter()
        .map(|rule| rule["id"].as_str().expect("rule id"))
        .collect();
    assert_eq!(
        ids,
        [
            "osc_title_blocked",
            "osc_title_working",
            FOLDER_TRUST_RULE,
            "startup_login_prompt",
            "startup_api_key_prompt",
            "startup_incompatible_settings_prompt",
            UPDATE_POPUP_RULE,
            HOOKS_REVIEW_RULE,
            RESUME_DIRECTORY_RULE,
            "live_strong_blocker",
            "weak_blocker",
            BACKGROUND_RULE,
            "osc_title_idle",
        ]
    );
}

// The real-Codex tests below need a `codex` on PATH and an explicit opt-in. They
// are `#[ignore]`d and fail by name, never skip, when selected without either.

/// Opt-in variable of the real-Codex tests.
const E2E_VARIABLE: &str = "POHUNEK_CODEX_E2E";

/// Profile the real-Codex tests launch through.
const PROFILE: &str = "codex-test";

/// Feature switches that keep Codex from contacting anything but the stub:
/// plugin marketplace sync (a `git fetch`), connectors and in-app updates.
const OFFLINE_FEATURES: &str =
    "plugins = false\nremote_plugin = false\nplugin_sharing = false\napps = false\nin_app_updates = false";

/// The launch argument the Codex hook handler adds to every launch.
#[cfg(target_os = "linux")]
const NO_DAEMON: &str = "--no-daemon";

/// The prompt the tests submit.
const PROMPT: &str = "say hi";

/// How long one `session wait` polls before the caller retries, in
/// milliseconds.
// timing-allowed: #1908 8000 is protocol::MAX_SESSION_WAIT_MS, the longest wait the daemon accepts, so it cannot be lengthened
const WAIT_SLICE_MS: &str = "8000";

/// Looks `name` up on `PATH` the way the daemon resolves a program.
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Fails the test, naming the opt-in, unless a real `codex` is available.
///
/// The tests are `#[ignore]`d so a run without Codex skips them with that
/// reason; a run that selects them (`--ignored`, as the `codex-package` CI job
/// does) must have the opt-in variable and a `codex` on `PATH`, and fails
/// loudly otherwise.
fn require_real_codex() {
    assert_eq!(
        std::env::var(E2E_VARIABLE).as_deref(),
        Ok("1"),
        "the real-Codex tests need {E2E_VARIABLE}=1 and the pinned `codex` on PATH"
    );
    assert!(
        find_on_path("codex").is_some(),
        "{E2E_VARIABLE}=1 but no `codex` executable is on PATH"
    );
}

/// The banner the real `codex --version` prints on stdout, run with an empty
/// environment and a throwaway home so no real configuration is read.
fn real_codex_banner() -> String {
    let home = pohunek_test_support::tempdir().expect("tempdir");
    let path = std::env::var_os("PATH").expect("PATH");
    let output = std::process::Command::new("codex")
        .arg("--version")
        .env_clear()
        .env("PATH", path)
        .env("HOME", home.path())
        .env("CODEX_HOME", home.path().join(".codex"))
        .output()
        .expect("run `codex --version`");
    assert!(output.status.success(), "codex --version failed");
    String::from_utf8(output.stdout).expect("a UTF-8 banner")
}

#[test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
fn the_real_codex_banner_is_the_locked_release_the_probe_accepts() {
    require_real_codex();
    let definition = installed_definition();
    let policy = definition.version_probe_policy().expect("a version probe");
    let banner = real_codex_banner();
    let version = policy
        .read_output(&banner)
        .unwrap_or_else(|| panic!("the package template reads the real banner {banner:?}"));
    assert_eq!(version.to_string(), locked_release(), "the pinned release");
    assert!(policy.supports(&version));
}

/// Terminates every process that belongs to one fixture.
///
/// A process belongs to the fixture when its executable, its working directory
/// or the value of one of its environment variables lies below the fixture's
/// root. That covers the session worker, Codex, and the detached `codex
/// app-server` Codex starts below `<home>/packages`, which outlives the TUI.
/// Dropping the guard reaps them, so an assertion failure or a timed-out wait
/// leaves no process behind; it must be dropped before the directories it
/// names are removed. The scan reads `/proc`, so it finds nothing elsewhere.
struct ProcessGuard {
    root: PathBuf,
}

impl ProcessGuard {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
        }
    }

    /// Whether `directory`, a `/proc/<pid>` entry, holds a process of the
    /// fixture.
    fn owns(&self, directory: &Path) -> bool {
        let below_root = |link: &str| {
            fs::read_link(directory.join(link)).is_ok_and(|path| path.starts_with(&self.root))
        };
        if below_root("exe") || below_root("cwd") {
            return true;
        }
        fs::read(directory.join("environ")).is_ok_and(|bytes| {
            bytes
                .split(|byte| *byte == 0)
                .filter_map(|entry| {
                    let separator = entry.iter().position(|byte| *byte == b'=')?;
                    Some(&entry[separator + 1..])
                })
                .any(|value| Path::new(OsStr::from_bytes(value)).starts_with(&self.root))
        })
    }

    /// The live processes of the fixture, never the test process itself. A
    /// terminated process that is not yet reaped by its parent has no
    /// executable and does not count.
    fn members(&self) -> Vec<i32> {
        let Ok(processes) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        let own = i32::try_from(std::process::id()).ok();
        processes
            .flatten()
            .filter_map(|entry| {
                let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
                (Some(pid) != own && self.owns(&entry.path())).then_some(pid)
            })
            .collect()
    }

    /// Kills the fixture's processes until none is left.
    ///
    /// # Panics
    ///
    /// Panics when a process survives until the hang guard of
    /// [`pohunek_test_support::wait::poll_until`] elapses.
    fn reap(&self) {
        poll_until("the fixture processes to end", || {
            let members = self.members();
            for pid in &members {
                // A process that exited since the scan is already gone.
                let _ = kill(Pid::from_raw(*pid), Signal::SIGKILL);
            }
            members.is_empty().then_some(())
        });
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        // A panic escaping a drop that runs during unwinding aborts the run.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.reap())).is_err() {
            eprintln!(
                "fixture processes survived the cleanup below {}",
                self.root.display()
            );
        }
    }
}

/// A real daemon with a hermetic Codex configuration pointing at a loopback
/// Responses stub, holding the official Codex package installed through a
/// signed catalog.
struct Fixture {
    /// Declared first so the fixture's processes end before the harness removes
    /// the directories they run in, on success and on unwind alike.
    processes: ProcessGuard,
    harness: Harness,
    stub: ResponsesStub,
    codex_home: PathBuf,
    /// Digest of the installed package archive.
    digest: PackageDigest,
}

impl Fixture {
    async fn start() -> Self {
        Self::start_with(HomeSeed::Stub, &[]).await
    }
    /// Writes the profile `name`, pinned to the installed package and to the
    /// fixture's Codex home. `program` replaces the runtime's `codex`.
    fn write_profile(&self, name: &str, program: Option<&Path>) {
        self.write_profile_with_env(name, program, &[], &[]);
    }

    /// [`Self::write_profile`] with the profile's fixed launch arguments.
    fn write_profile_with_args(&self, name: &str, program: Option<&Path>, args: &[String]) {
        self.write_profile_with_env(name, program, args, &[]);
    }

    /// [`Self::write_profile`] with the profile's fixed launch arguments and
    /// environment overrides beside `CODEX_HOME`.
    fn write_profile_with_env(
        &self,
        name: &str,
        program: Option<&Path>,
        args: &[String],
        env: &[(&str, &str)],
    ) {
        let program = program.map_or_else(String::new, |program| {
            format!("program = \"{}\"\n", path_str(program))
        });
        let args = if args.is_empty() {
            String::new()
        } else {
            let list = args
                .iter()
                .map(|argument| format!("\"{argument}\""))
                .collect::<Vec<_>>()
                .join(", ");
            format!("args = [{list}]\n")
        };
        let mut overrides = String::new();
        for (key, value) in env {
            overrides.push_str(key);
            overrides.push_str(" = \"");
            overrides.push_str(value);
            overrides.push_str("\"\n");
        }
        self.harness.profile(
            name,
            &format!(
                "base = \"codex\"\npackage = \"{PACKAGE_ID}\"\ndigest = \"{digest}\"\n{program}{args}\n[env]\nCODEX_HOME = \"{home}\"\n{overrides}",
                digest = self.digest.as_str(),
                home = path_str(&self.codex_home),
            ),
        );
    }

    /// Lets later sessions run shell commands without a sandbox or a prompt.
    /// The command sandbox needs unprivileged user namespaces, which a CI
    /// runner may refuse, and a background terminal only exists once the
    /// command has started.
    fn run_commands_unsandboxed(&self) {
        let path = self.codex_home.join("config.toml");
        let config = fs::read_to_string(&path).expect("config.toml");
        let relaxed = config
            .replace(
                "approval_policy = \"on-request\"",
                "approval_policy = \"never\"",
            )
            .replace(
                "sandbox_mode = \"read-only\"",
                "sandbox_mode = \"danger-full-access\"",
            );
        assert!(
            config.contains("approval_policy = \"on-request\""),
            "the approval policy key is in the config"
        );
        assert!(
            config.contains("sandbox_mode = \"read-only\""),
            "the sandbox mode key is in the config"
        );
        fs::write(path, relaxed).expect("write config.toml");
    }

    /// The inventory entry `host inspect local` reports for `profile`.
    async fn inventory_entry(&self, profile: &str) -> Value {
        let (code, host) = self.harness.json(&["host", "inspect", "local"]).await;
        assert_eq!(code, 0, "{host}");
        host["ok"]["runtimes"]
            .as_array()
            .expect("runtimes")
            .iter()
            .find(|runtime| runtime["agent"] == profile)
            .unwrap_or_else(|| panic!("the host lists {profile}: {host}"))
            .clone()
    }

    /// The installed package is the official, selected source of `codex`, and
    /// the daemon read the real executable's version through the package's
    /// probe: a runtime without a probe reports no `supported` verdict.
    async fn assert_package_serves_codex(&self) {
        let (code, listed) = self.harness.json(&["plugin", "list"]).await;
        assert_eq!(code, 0, "{listed}");
        let packages = listed["ok"]["packages"].as_array().expect("packages");
        assert_eq!(packages.len(), 1, "{listed}");
        let package = &packages[0];
        assert_eq!(package["package"]["id"], PACKAGE_ID, "{listed}");
        assert_eq!(package["origin"], "official", "{listed}");
        assert_eq!(package["enabled"], true, "{listed}");
        assert_eq!(package["selected"], true, "{listed}");
        assert_eq!(package["digest"], self.digest.as_str(), "{listed}");

        let codex = self.inventory_entry(PROFILE).await;
        assert_eq!(codex["available"], true, "{codex}");
        assert_eq!(codex["supported"], true, "{codex}");
        assert_eq!(codex["version"], locked_release(), "{codex}");
    }

    /// `session new` of `profile` in the fixture's working directory.
    async fn launch(&self, profile: &str, name: &str) -> (i32, Value) {
        let cwd = self.harness.env.cwd().to_path_buf();
        self.harness
            .json(&[
                "session",
                "new",
                "--agent",
                profile,
                "--cwd",
                path_str(&cwd),
                "--name",
                name,
            ])
            .await
    }

    async fn new_session(&self, name: &str) -> Value {
        let (code, launched) = self.launch(PROFILE, name).await;
        assert_eq!(code, 0, "{launched}");
        launched["ok"].clone()
    }

    /// `session new` of the package profile in `cwd`.
    async fn new_session_in(&self, name: &str, cwd: &Path) -> Value {
        let (code, launched) = self
            .harness
            .json(&[
                "session",
                "new",
                "--agent",
                PROFILE,
                "--cwd",
                path_str(cwd),
                "--name",
                name,
            ])
            .await;
        assert_eq!(code, 0, "{launched}");
        launched["ok"].clone()
    }

    /// Waits until the session's detected activity is `activity` and returns
    /// the session record that matched. Each wait slice is followed by a
    /// terminal-state check: the helper panics with the record once the session
    /// is `stopped`, `done` or `failed`.
    async fn wait_activity(&self, id: &str, activity: &str) -> Value {
        wait_until(&format!("activity {activity} of {id}"), || async {
            let (code, waited) = self
                .harness
                .json(&[
                    "session",
                    "wait",
                    id,
                    "--activity",
                    activity,
                    "--timeout-ms",
                    WAIT_SLICE_MS,
                ])
                .await;
            assert_eq!(code, 0, "{waited}");
            let state = waited["ok"]["session"]["state"].as_str();
            assert!(
                !matches!(state, Some("stopped" | "done" | "failed")),
                "session {id} ended while waiting for activity {activity}: {waited}"
            );
            (waited["ok"]["reason"] == "activity_matched").then(|| waited["ok"]["session"].clone())
        })
        .await
    }

    /// Waits until the session reports `activity` and the terminal title shows
    /// it: a braille spinner for working. The activity itself may come from
    /// the program-status record, which can precede the title.
    async fn wait_title_evidence(&self, id: &str, activity: &str) {
        wait_until(&format!("{activity} from the title of {id}"), || async {
            let (code, inspected) = self.harness.json(&["session", "inspect", id]).await;
            assert_eq!(code, 0, "{inspected}");
            let (title, _rows) = self.screen(id).await;
            let spinner = title.as_deref().is_some_and(|title| {
                title
                    .chars()
                    .next()
                    .is_some_and(|first| ('\u{2800}'..='\u{28ff}').contains(&first))
            });
            (inspected["ok"]["activity"] == activity && (spinner || activity != "working"))
                .then_some(())
        })
        .await;
    }

    /// The visible rows and the terminal title of the session.
    async fn screen(&self, id: &str) -> (Option<String>, Vec<String>) {
        let (code, screen) = self.harness.json(&["session", "screen", id]).await;
        assert_eq!(code, 0, "{screen}");
        let rows = screen["ok"]["visible_lines"]
            .as_array()
            .expect("visible lines")
            .iter()
            .map(|line| line.as_str().expect("line").trim_end().to_owned())
            .collect();
        let title = screen["ok"]["title"].as_str().map(str::to_owned);
        (title, rows)
    }

    /// Waits until the visible screen holds a line containing `needle`.
    async fn wait_screen_line(&self, id: &str, needle: &str) -> Vec<String> {
        wait_until(&format!("a screen line containing {needle:?}"), || async {
            let (_title, rows) = self.screen(id).await;
            rows.iter().any(|row| row.contains(needle)).then_some(rows)
        })
        .await
    }

    /// The rollout file Codex wrote for conversation `reference`, below
    /// `sessions/YYYY/MM/DD/rollout-<time>-<reference>.jsonl`.
    fn rollout_file(&self, reference: &str) -> Option<PathBuf> {
        let suffix = format!("-{reference}.jsonl");
        let mut pending = vec![self.codex_home.join("sessions")];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(&suffix))
                {
                    return Some(path);
                }
            }
        }
        None
    }

    /// Stops the session and waits until its runtime is no longer live.
    async fn stop(&self, id: &str) {
        let (code, stopped) = self.harness.json(&["session", "stop", id]).await;
        assert_eq!(code, 0, "{stopped}");
        wait_until(&format!("session {id} to stop"), || async {
            let (code, inspected) = self.harness.json(&["session", "inspect", id]).await;
            assert_eq!(code, 0, "{inspected}");
            (inspected["ok"]["runtime"]["state"] != "live").then_some(())
        })
        .await;
    }

    /// Stops the daemon and every process of the fixture, so none survives the
    /// test. The guard repeats this when a test fails before it gets here.
    async fn finish(self) {
        let Self {
            processes,
            harness,
            stub,
            ..
        } = self;
        processes.reap();
        harness.stop().await;
        processes.reap();
        assert!(
            !stub.saw_credential(),
            "no request to the stub carried an Authorization header"
        );
    }
}

/// Installs the built package archive through a catalog signed by `key`, the
/// way a host with a catalog trust anchor installs an official package, and
/// returns the archive digest.
///
/// The catalog authorizes the package id, the runtime id `codex` and the
/// digest, which is what lets the package serve a reserved runtime id.
async fn install_package(harness: &Harness, key: &ed25519_dalek::SigningKey) -> PackageDigest {
    let (bytes, digest) = built_archive();
    let archive = harness.env.root().join("codex.tar.zst");
    fs::write(&archive, bytes).expect("write the archive");
    let entry = CatalogEntry {
        package_id: PackageId::parse(PACKAGE_ID).expect("package id"),
        runtime_id: RuntimeId::parse("codex").expect("runtime id"),
        version: PackageVersion::parse(PACKAGE_VERSION).expect("package version"),
        digest: digest.clone(),
        runtime_api: RUNTIME_API,
        platforms: vec![host_platform()],
        attestations: attestations_for(&[host_platform()]),
        core: ANY_CORE.to_owned(),
    };
    let catalog = harness.env.root().join("runtime-catalog.json");
    fs::write(
        &catalog,
        signed(key, catalog_of(1, WINDOW_END, vec![entry])),
    )
    .expect("write the catalog");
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
    let package = &installed["ok"]["package"];
    assert_eq!(package["origin"], "official", "{installed}");
    assert_eq!(package["digest"], digest.as_str(), "{installed}");
    digest
}

/// The package manifest, read from the package directory, classifies the live
/// screen and title of a real session as `expected`, the activity the daemon
/// detected from the installed package.
async fn assert_package_agrees(
    fixture: &Fixture,
    definition: &RuntimeDefinition,
    id: &str,
    expected: AgentActivity,
) {
    let (title, rows) = fixture.screen(id).await;
    let columns = u16::try_from(
        rows.iter()
            .map(|row| row.chars().count())
            .max()
            .unwrap_or(0),
    )
    .unwrap_or(u16::MAX)
    .max(DEFAULT_COLUMNS);
    let seen = transitions(definition, title.as_deref(), &rows, columns);
    assert_eq!(
        seen.iter()
            .rfind(|transition| transition.source != StateSource::Process)
            .map(|transition| transition.activity),
        Some(expected),
        "the package manifest on the live screen, title {title:?}: {rows:#?}"
    );
}

/// Drives a real `codex` through the installed official package with a fresh
/// `CODEX_HOME`, a loopback Responses stub and hook trust written by pohunek's
/// own integration install, and reads every live screen and title through the
/// package manifest.
///
/// The fixture installs the built archive through a signed catalog, so the
/// launch resolves the profile's pin to the package and runs the package's
/// version probe against the real executable before it starts.
///
/// Needs a `codex` on `PATH` and `POHUNEK_CODEX_E2E=1`; the model is a
/// loopback stub, so no provider or credential is involved, and the fixture's
/// configuration switches off update checks, analytics, plugin sync and
/// connectors.
#[tokio::test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
async fn a_real_codex_session_launches_and_is_detected_through_package_facts() {
    require_real_codex();
    let package = installed_definition();
    let fixture = Fixture::start().await;

    fixture.assert_package_serves_codex().await;

    let launched = fixture.new_session("e2e").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    assert_eq!(launched["agent_base"], "codex");
    assert_eq!(launched["capabilities"]["resume"], true);
    assert_eq!(launched["capabilities"]["fork"], false);

    // Idle: the program-status record Codex writes at startup, read by the daemon; the package agrees from the title.
    let idle = fixture.wait_activity(&id, "idle").await;
    assert_eq!(idle["state_source"], "osc_progress", "{idle}");
    assert_package_agrees(&fixture, &package, &id, AgentActivity::Idle).await;

    // Input: bracketed paste, then a separate submit after the descriptor's
    // delay. The stub holds the reply so the spinner title is on screen.
    let (code, sent) = fixture
        .harness
        .json(&[
            "session",
            "input",
            &id,
            &format!("{} {PROMPT}", responses_stub::HOLD_MARKER),
        ])
        .await;
    assert_eq!(code, 0, "{sent}");
    fixture.wait_activity(&id, "working").await;
    // The byte-activity fallback reports working first; the spinner title then
    // takes over as the evidence.
    fixture.wait_title_evidence(&id, "working").await;
    assert_package_agrees(&fixture, &package, &id, AgentActivity::Working).await;

    fixture.stub.open_gate();
    fixture.wait_activity(&id, "idle").await;
    fixture
        .wait_screen_line(
            &id,
            &format!(
                "{}{}",
                responses_stub::FIRST_CHUNK,
                responses_stub::SECOND_CHUNK
            ),
        )
        .await;
    assert_package_agrees(&fixture, &package, &id, AgentActivity::Idle).await;

    // The SessionStart hook reported the launch conversation id used for
    // resume. Active-agent metadata is optional and belongs to another view.
    let diagnostics = NativeReferenceDiagnostics::new(
        fixture
            .harness
            .env
            .root()
            .join("worker/state/pohunek/workers"),
        fixture.harness.env.root().join("worker/state/pohunek/logs"),
        None,
        &id,
    );
    let reference = wait_until("the hook-reported native reference", || async {
        let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        diagnostics.observe(&inspected["ok"]);
        inspected["ok"]["native_session_id"]
            .as_str()
            .map(str::to_owned)
    })
    .await;
    let evidence = diagnostics.describe();
    assert!(evidence.contains("journal: phase="), "{evidence}");
    assert!(evidence.contains("worker admission events:"), "{evidence}");
    assert!(!evidence.contains(&reference), "native reference leaked");
    drop(diagnostics);
    assert!(
        fixture.rollout_file(&reference).is_some(),
        "Codex wrote a rollout file for the reported conversation {reference}"
    );

    fixture.stop(&id).await;
    fixture.finish().await;
}

/// Parent process id of `pid`, read from `/proc`.
fn parent_pid(pid: u64) -> u64 {
    let status =
        fs::read_to_string(format!("/proc/{pid}/status")).expect("read the process status");
    status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .and_then(|value| value.trim().parse().ok())
        .expect("a PPid line")
}

/// Deepest process tree [`ancestry`] follows.
///
/// A launcher, the agent and its helper are three levels; the bound keeps a
/// walk that never meets its target finite.
const MAX_ANCESTRY_DEPTH: usize = 16;

/// The process ids from `pid` up through its parents, ending at `ancestor` or
/// after [`MAX_ANCESTRY_DEPTH`] steps, and whether `ancestor` was reached.
fn ancestry(pid: u64, ancestor: u64) -> (Vec<u64>, bool) {
    let mut chain = vec![pid];
    while chain.len() <= MAX_ANCESTRY_DEPTH {
        let last = *chain.last().expect("a non-empty chain");
        if last == ancestor {
            return (chain, true);
        }
        if last <= 1 {
            break;
        }
        chain.push(parent_pid(last));
    }
    (chain, false)
}

/// One line per process of `chain`: id, executable and command line.
fn describe_chain(chain: &[u64]) -> String {
    chain
        .iter()
        .map(|pid| {
            let exe = fs::read_link(format!("/proc/{pid}/exe"))
                .map_or_else(|_| "?".to_owned(), |path| path.display().to_string());
            let command = fs::read(format!("/proc/{pid}/cmdline")).map_or_else(
                |_| "?".to_owned(),
                |bytes| String::from_utf8_lossy(&bytes).replace('\0', " "),
            );
            format!("{pid} exe={exe} cmdline={command}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Exercise the real worker's rejection log with payload that must stay out of
/// the bounded timeout diagnostics.
async fn assert_private_hook_diagnostics(fixture: &Fixture, id: &str, pid: u64, reference: &str) {
    let socket = fixture
        .harness
        .env
        .root()
        .join("worker/runtime/pohunek/workers")
        .join(id)
        .join("h/hook.sock");
    let poisoned_reference = format!("{reference} {PROMPT}");
    let expires_at = (time::OffsetDateTime::now_utc() + time::Duration::seconds(30))
        .format(&time::format_description::well_known::Rfc3339)
        .expect("RFC 3339 expiry");
    for sequence in 0..=MAX_EVENTS {
        let request = serde_json::json!({
            "type": "identity_report",
            "runtime_id": "foreign-runtime",
            "provider": "codex",
            "pid": pid,
            "start_identity": 1,
            "sequence": sequence,
            "expires_at": expires_at,
            "reference_kind": "id",
            "native_reference": poisoned_reference,
        });
        let stream = tokio::net::UnixStream::connect(&socket)
            .await
            .expect("connect to the private worker hook endpoint");
        let (read, mut write) = stream.into_split();
        let mut frame = serde_json::to_vec(&request).expect("serialize hook claim");
        frame.push(b'\n');
        write.write_all(&frame).await.expect("send hook claim");
        let mut reply = String::new();
        tokio::io::BufReader::new(read)
            .read_line(&mut reply)
            .await
            .expect("read hook refusal");
        let reply: Value = serde_json::from_str(&reply).expect("hook response JSON");
        assert_eq!(reply["ok"], false, "foreign runtime claim refused");
    }
    let diagnostics = NativeReferenceDiagnostics::new(
        fixture
            .harness
            .env
            .root()
            .join("worker/state/pohunek/workers"),
        fixture.harness.env.root().join("worker/state/pohunek/logs"),
        None,
        id,
    );
    let expected = format!("worker admission events: {MAX_EVENTS} shown, ");
    let evidence = wait_until("bounded redacted hook diagnostics", || async {
        let evidence = diagnostics.describe();
        let omitted = evidence.lines().find_map(|line| {
            line.strip_prefix(&expected)?
                .strip_suffix(" earlier omitted")?
                .parse::<usize>()
                .ok()
        });
        omitted.is_some_and(|count| count >= 1).then_some(evidence)
    })
    .await;
    assert!(!evidence.contains(reference), "native reference leaked");
    assert!(!evidence.contains(PROMPT), "prompt leaked");
    assert!(
        evidence.contains("reason=peer_outside_subject"),
        "the worker logged the rejection reason: {evidence}"
    );
}

/// Codex runs its hooks from the launched process or a process below it (a
/// child of the native binary an npm launcher starts), never from a shared
/// daemon. The daemon records the
/// conversation id that process reports as the session's native reference, so
/// `session resume` has something to resume with.
///
/// Needs a `codex` on `PATH` and `POHUNEK_CODEX_E2E=1`; the model is a
/// loopback stub.
#[tokio::test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
#[expect(
    clippy::too_many_lines,
    reason = "one real-agent lifecycle proves the descendant claim across a completed Working rescan and resume"
)]
async fn a_real_codex_reports_hooks_from_a_descendant_of_the_launched_process_and_resume_has_its_reference(
) {
    require_real_codex();
    let fixture = Fixture::start().await;

    let launched = fixture.new_session("hooks").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    fixture.wait_activity(&id, "idle").await;
    let (code, sent) = fixture
        .harness
        .json(&["session", "input", &id, PROMPT])
        .await;
    assert_eq!(code, 0, "{sent}");
    fixture
        .wait_screen_line(
            &id,
            &format!(
                "{}{}",
                responses_stub::FIRST_CHUNK,
                responses_stub::SECOND_CHUNK
            ),
        )
        .await;

    let reported = wait_until("the hook-reported native reference", || async {
        let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        inspected["ok"]["native_session_id"]
            .is_string()
            .then(|| inspected["ok"].clone())
    })
    .await;
    let launch_pid = reported["pid"].as_u64().expect("the launch process id");
    let reporter_pid = reported["active_agent_pid"]
        .as_u64()
        .expect("the reporting process id");
    let (chain, reached) = ancestry(reporter_pid, launch_pid);
    let tree = describe_chain(&chain);
    eprintln!("process chain from the reporter up to the launch process:\n{tree}");
    assert!(
        reached,
        "the reporting process descends from the launched process; its ancestry:\n{tree}"
    );
    let reference = reported["native_session_id"]
        .as_str()
        .expect("the native reference")
        .to_owned();
    assert_eq!(
        reported["active_agent_session_id"], reference,
        "the nested reporter's id is the session's reference: {reported}"
    );
    assert!(
        fixture.rollout_file(&reference).is_some(),
        "Codex wrote a rollout file for the reported conversation {reference}"
    );

    assert_private_hook_diagnostics(&fixture, &id, reporter_pid, &reference).await;
    fixture.wait_activity(&id, "idle").await;
    let requests_before_working = fixture.stub.started();
    let replies_before_working = fixture.stub.finished();

    let (code, sent) = fixture
        .harness
        .json(&[
            "session",
            "input",
            &id,
            &format!("{} {PROMPT}", responses_stub::HOLD_MARKER),
        ])
        .await;
    assert_eq!(code, 0, "{sent}");
    fixture.wait_activity(&id, "working").await;
    wait_until("the second model response is held", || async {
        (fixture.stub.started() > requests_before_working
            && fixture.stub.finished() == replies_before_working
            && !fixture
                .stub
                .bodies_containing(responses_stub::HOLD_MARKER)
                .is_empty())
        .then_some(())
    })
    .await;

    // Rename the real kernel cwd only after Working. Procwatch publishes its
    // cwd after reconciling identity, so observing the new path is a completed
    // rescan barrier. Recreate the old path for the CLI fixture's own commands.
    // The held response prevents a later turn-end hook masking replacement.
    let cwd = fixture.harness.env.cwd();
    let rescanned_cwd = fixture.harness.env.root().join("work-after-working");
    fs::rename(cwd, &rescanned_cwd).expect("rename the live process cwd");
    fs::DirBuilder::new()
        .mode(plugin_harness::PRIVATE_MODE)
        .create(cwd)
        .expect("restore the private CLI command cwd");
    let after_rescan = wait_until("procwatch reconciled the Working turn", || async {
        let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        (inspected["ok"]["cwd"] == path_str(&rescanned_cwd)
            && inspected["ok"]["cwd_source"] == "procwatch")
            .then(|| inspected["ok"].clone())
    })
    .await;
    assert_eq!(
        after_rescan["active_agent_pid"], reporter_pid,
        "{after_rescan}"
    );
    assert_eq!(
        after_rescan["active_agent_session_id"], reference,
        "{after_rescan}"
    );
    assert_eq!(
        after_rescan["native_session_id"], reference,
        "{after_rescan}"
    );
    eprintln!("the reported descendant survived a completed Working rescan");
    fs::remove_dir(cwd).expect("remove the empty CLI cwd placeholder");
    fs::rename(&rescanned_cwd, cwd).expect("restore the agent's original cwd");
    wait_until("procwatch restored the original cwd", || async {
        let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        (inspected["ok"]["cwd"] == path_str(cwd) && inspected["ok"]["cwd_source"] == "procwatch")
            .then_some(())
    })
    .await;
    fixture.stub.open_gate();
    fixture.wait_activity(&id, "idle").await;
    eprintln!("the held Working turn completed after restoring the cwd");

    fixture.stop(&id).await;
    let (code, resumed) = fixture.harness.json(&["session", "resume", &id]).await;
    assert_eq!(code, 0, "{resumed}");
    fixture.wait_activity(&id, "idle").await;
    let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
    assert_eq!(code, 0, "{inspected}");
    assert_eq!(
        inspected["ok"]["native_session_id"], reference,
        "the resumed session keeps the conversation it resumed: {inspected}"
    );
    fixture.stop(&id).await;
    fixture.finish().await;
}

/// Two sessions on one `CODEX_HOME` each get their own native reference, no
/// managed app-server daemon exists, and stopping one session leaves the
/// other's turn running to its reply.
///
/// Needs a `codex` on `PATH` and `POHUNEK_CODEX_E2E=1`; the model is a
/// loopback stub.
#[tokio::test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
async fn two_real_codex_sessions_on_one_codex_home_do_not_share_a_daemon() {
    require_real_codex();
    let fixture = Fixture::start().await;

    let first = fixture.new_session("first").await["id"]
        .as_str()
        .expect("first session id")
        .to_owned();
    // Two codex processes starting together on a fresh home race in Codex's
    // own database migration and one exits 1; the second starts once the
    // first is idle.
    fixture.wait_activity(&first, "idle").await;
    let other_cwd = fixture.harness.env.root().join("other-work");
    fs::create_dir(&other_cwd).expect("second working directory");
    let second = fixture.new_session_in("second", &other_cwd).await["id"]
        .as_str()
        .expect("second session id")
        .to_owned();
    fixture.wait_activity(&second, "idle").await;

    let mut references = Vec::new();
    for id in [&first, &second] {
        let (code, sent) = fixture
            .harness
            .json(&["session", "input", id, PROMPT])
            .await;
        assert_eq!(code, 0, "{sent}");
        let reported = wait_until(&format!("the native reference of {id}"), || async {
            let (code, inspected) = fixture.harness.json(&["session", "inspect", id]).await;
            assert_eq!(code, 0, "{inspected}");
            inspected["ok"]["native_session_id"]
                .as_str()
                .map(str::to_owned)
        })
        .await;
        references.push(reported);
        fixture.wait_activity(id, "idle").await;
    }
    assert_ne!(
        references[0], references[1],
        "each session reports its own conversation"
    );

    let daemons: Vec<String> = fixture
        .processes
        .members()
        .into_iter()
        .filter_map(|pid| fs::read(format!("/proc/{pid}/cmdline")).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
        .filter(|command| command.contains("--managed-daemon"))
        .collect();
    assert!(
        daemons.is_empty(),
        "a managed daemon is running: {daemons:?}"
    );

    let replies_before = fixture.stub.finished();
    let (code, sent) = fixture
        .harness
        .json(&[
            "session",
            "input",
            &second,
            &format!("{} {PROMPT}", responses_stub::HOLD_MARKER),
        ])
        .await;
    assert_eq!(code, 0, "{sent}");
    fixture.wait_activity(&second, "working").await;
    wait_until("the second session's model response is held", || async {
        (!fixture
            .stub
            .bodies_containing(responses_stub::HOLD_MARKER)
            .is_empty()
            && fixture.stub.finished() == replies_before)
            .then_some(())
    })
    .await;

    fixture.stop(&first).await;
    let (code, inspected) = fixture.harness.json(&["session", "inspect", &second]).await;
    assert_eq!(code, 0, "{inspected}");
    assert_eq!(
        inspected["ok"]["runtime"]["state"], "live",
        "stopping the first session leaves the second running: {inspected}"
    );
    fixture.stub.open_gate();
    fixture.wait_activity(&second, "idle").await;
    fixture
        .wait_screen_line(
            &second,
            &format!(
                "{}{}",
                responses_stub::FIRST_CHUNK,
                responses_stub::SECOND_CHUNK
            ),
        )
        .await;

    fixture.stop(&second).await;
    fixture.finish().await;
}

/// A tool approval prompt of the real Codex is blocked through the title and
/// through the screen, for the daemon and for the package manifest.
#[tokio::test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
async fn a_real_codex_approval_prompt_is_blocked_by_title_and_screen() {
    require_real_codex();
    let package = installed_definition();
    let fixture = Fixture::start().await;

    let launched = fixture.new_session("approval").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    fixture.wait_activity(&id, "idle").await;

    let (code, sent) = fixture
        .harness
        .json(&[
            "session",
            "input",
            &id,
            &format!("{} run it", responses_stub::APPROVAL_MARKER),
        ])
        .await;
    assert_eq!(code, 0, "{sent}");
    // The title and the program-status record of one prompt arrive separately;
    // whichever comes first names the source.
    let blocked = fixture.wait_activity(&id, "blocked").await;
    assert!(
        ["osc_title", "osc_progress"].contains(&blocked["state_source"].as_str().unwrap_or("")),
        "{blocked}"
    );
    let rows = fixture
        .wait_screen_line(&id, "Would you like to run the following command?")
        .await;
    assert!(
        rows.iter()
            .any(|row| row.contains(responses_stub::APPROVAL_COMMAND)),
        "the prompt names the command: {rows:#?}"
    );
    assert_package_agrees(&fixture, &package, &id, AgentActivity::Blocked).await;
    assert_eq!(
        screen_activity(&package, &rows, DEFAULT_COLUMNS),
        Some(AgentActivity::Blocked),
        "the screen text alone is blocked too"
    );

    fixture.stop(&id).await;
    fixture.finish().await;
}

/// `codex` is a reserved runtime id: an install trusted only by its digest is
/// refused, so the package serves it through a signed catalog alone.
#[tokio::test]
async fn installing_the_package_by_digest_is_refused_because_codex_is_reserved() {
    let harness = Harness::start().await;
    let (bytes, digest) = built_archive();
    let archive = harness.env.root().join("codex.tar.zst");
    fs::write(&archive, bytes).expect("write the archive");
    let (code, refused) = harness
        .json(&[
            "plugin",
            "install",
            path_str(&archive),
            "--sha256",
            digest.as_str(),
            "--yes",
        ])
        .await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(refused["err"]["code"], "package_id_reserved", "{refused}");
    harness.stop().await;
}

/// Renders `runtime-packages/codex/sandbox/config.toml` from the built package
/// archive against the loopback Responses stub and drives the locked `codex`
/// binary with its own `workspace-write` command sandbox enabled (row A17),
/// confirming keys such as `supports_websockets = false` are accepted and a
/// non-escalated shell command executes when unprivileged user namespaces are
/// available (falling back to a normal prompt turn when `AppArmor` restricts
/// them).
#[test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
fn a_real_codex_loads_the_rendered_sandbox_config_and_runs_a_command() {
    require_real_codex();
    let definition = installed_definition();
    let recipe = definition.sandbox().expect("codex sandbox recipe");
    let raw = recipe
        .file_bytes("sandbox/config.toml")
        .expect("sandbox/config.toml bytes");
    let template = std::str::from_utf8(raw).expect("UTF-8 config.toml");
    let stub = ResponsesStub::start();
    let rendered = template.replace("{base_url}", &stub.base_url());
    assert!(
        rendered.contains("supports_websockets = false"),
        "rendered config must keep supports_websockets = false"
    );

    let root = pohunek_test_support::tempdir().expect("tempdir");
    let codex_home = root.path().join(".codex");
    let workdir = root.path().join("work");
    fs::create_dir_all(&codex_home).expect("mkdir CODEX_HOME");
    fs::create_dir_all(&workdir).expect("mkdir workdir");
    let cfg_path = codex_home.join("config.toml");
    fs::write(&cfg_path, &rendered).expect("write rendered config.toml");
    fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600))
        .expect("chmod 0600 config.toml");

    let userns_restricted =
        fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .is_ok_and(|raw| raw.trim() == "1");
    let prompt = if userns_restricted {
        "hello"
    } else {
        responses_stub::SANDBOX_COMMAND_MARKER
    };

    let path = std::env::var_os("PATH").expect("PATH");
    let output = std::process::Command::new("codex")
        .args([
            "-a",
            "never",
            "exec",
            "--skip-git-repo-check",
            "--sandbox",
            "workspace-write",
            "-m",
            responses_stub::MODEL_ID,
            "--color",
            "never",
            prompt,
        ])
        .current_dir(&workdir)
        .env_clear()
        .env("PATH", path)
        .env("HOME", root.path())
        .env("CODEX_HOME", &codex_home)
        .env("CODEX_PROXY_API_KEY", "pohunek-proxy-placeholder")
        .output()
        .expect("run codex exec with rendered sandbox config");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "codex exec failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    let min_requests = if userns_restricted { 1 } else { 2 };
    assert!(
        stub.started() >= min_requests,
        "expected loopback stub round trip (>= {min_requests}), got {} request(s):\nstderr:\n{stderr}",
        stub.started()
    );
    if !userns_restricted {
        assert!(
            workdir.join("sandboxed.txt").is_file(),
            "A17: codex must run the command inside workspace-write sandbox:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}

#[test]
fn codex_sandbox_recipe_declares_global_npm_layouts_and_gateway_model_forwarding() {
    let definition = installed_definition();
    let recipe = definition.sandbox().expect("codex sandbox recipe");
    let programs: Vec<(&str, &str, &[String])> = recipe
        .programs()
        .iter()
        .map(|program| (program.root(), program.exec(), program.siblings()))
        .collect();
    let sibling = ["codex-code-mode-host".to_owned()];
    for (root, exec) in [
        (
            "/usr/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-x64",
            "vendor/x86_64-unknown-linux-musl/bin/codex",
        ),
        (
            "/usr/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-arm64",
            "vendor/aarch64-unknown-linux-musl/bin/codex",
        ),
        (
            "/usr/local/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-x64",
            "vendor/x86_64-unknown-linux-musl/bin/codex",
        ),
        (
            "/usr/local/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-arm64",
            "vendor/aarch64-unknown-linux-musl/bin/codex",
        ),
    ] {
        assert!(
            programs
                .iter()
                .any(|(r, e, s)| *r == root && *e == exec && *s == sibling.as_slice()),
            "missing global npm layout ({root}, {exec}) in {programs:?}"
        );
    }

    let api_key_rule = recipe
        .logins()
        .iter()
        .find(|rule| {
            format!("{:?}", rule.source()) == "ApiKey"
                && format!("{:?}", rule.protocol()) == "Some(Responses)"
        })
        .expect("api-key responses rule");
    assert!(
        api_key_rule.args().is_empty(),
        "api-key rule must remain model-free"
    );
    assert!(
        !recipe.needs_model(api_key_rule),
        "api-key rule must not require {{model}}"
    );

    let gateway_rule = recipe
        .logins()
        .iter()
        .find(|rule| {
            format!("{:?}", rule.source()) == "Gateway"
                && format!("{:?}", rule.protocol()) == "Some(Responses)"
        })
        .expect("gateway responses rule");
    assert!(
        gateway_rule.args().is_empty(),
        "gateway rule must not require {{model}} unconditionally"
    );
    assert_eq!(gateway_rule.model_args(), ["--model", "{model}"]);
    assert!(
        !recipe.needs_model(gateway_rule),
        "gateway rule forwards {{model}} only when the login declares a model"
    );
}
