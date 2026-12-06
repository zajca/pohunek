//! The official Pi runtime package (`runtime-packages/pi`).
//!
//! Pure tests always run: they build the package directory, parse it through
//! the same path `plugin install` uses, and check it against the compatibility
//! lock, the fixture screens captured from a real Pi, and the session-file
//! layouts the existence check searches. The real-Pi tests drive an actual
//! `pi` binary through the installed package; see their documentation for the
//! opt-in.

// Rust guideline compliant 2026-10-12

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use std::time::{Duration, Instant};

use package::directory::build_directory_archive;
use package::{read_archive, Limits, PackageDigest};
use pohunek_daemon::agent::host::{
    definition_from_archive, InputReadiness, LaunchProgram, RuntimeDefinition,
};
use pohunek_daemon::agent::{
    LaunchView, NativeReferenceStrategy, ReferenceCheckFailure, ReferenceExistence, RefusalPhase,
    SessionRef,
};
use pohunek_daemon::detect::{DetectionConfig, Detector, DetectorConfig};
use pohunek_daemon::procwatch::{ProcessFact, StartIdentity};
use pohunek_test_support::catalog::test_key;
use pohunek_test_support::wait::wait_until;
use pohunek_test_support::workspace_root;
use protocol::{AgentActivity, BindingProvenance, StateSource};
use serde_json::Value;

#[path = "support/capture.rs"]
mod capture;
#[path = "support/model_stub.rs"]
mod model_stub;
#[path = "support/pi_catalog.rs"]
mod pi_catalog;
#[path = "support/plugin_harness.rs"]
mod plugin_harness;

use model_stub::ModelStub;
use plugin_harness::{path_str, Harness};

/// Directory of the package source, relative to the workspace root.
const PACKAGE_DIR: &str = "runtime-packages/pi";

/// Compatibility lock of the package, relative to the workspace root.
const LOCK_PATH: &str = "compat/pi/compatibility-lock.json";

/// Package id the descriptor declares.
const PACKAGE_ID: &str = "pohunek.runtime.pi";

/// Profile the real-Pi tests launch through by default.
const PROFILE: &str = "pi-test";

/// Profile that holds Pi's start behind a gate.
const GATED_PROFILE: &str = "pi-gated";

/// Directory of the session worker logs below the harness root.
const WORKER_LOG_DIR: &str = "worker/state/pohunek/logs";

fn package_dir() -> PathBuf {
    workspace_root().join(PACKAGE_DIR)
}

/// The canonical archive of the package directory and its digest.
fn built_archive() -> (Vec<u8>, PackageDigest) {
    let bytes = build_directory_archive(&package_dir(), &Limits::DEFAULT)
        .expect("the package directory builds");
    let digest = read_archive(&bytes, &Limits::DEFAULT)
        .expect("the archive reads")
        .digest()
        .clone();
    (bytes, digest)
}

/// The definition `plugin install` derives from the package directory.
fn installed_definition() -> RuntimeDefinition {
    let (bytes, digest) = built_archive();
    let archive = read_archive(&bytes, &Limits::DEFAULT).expect("the archive reads");
    definition_from_archive(archive.entries(), &digest)
        .expect("the daemon accepts the package descriptor")
}

fn read_lock() -> Value {
    let text = fs::read_to_string(workspace_root().join(LOCK_PATH)).expect("read the lock");
    serde_json::from_str(&text).expect("the lock is JSON")
}

#[test]
fn the_package_directory_builds_reproducibly_with_only_its_two_files() {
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
        ["detect.toml", "runtime.toml"],
        "the archive holds only descriptor and manifest; evidence lives in compat/pi"
    );
}

#[test]
fn the_descriptor_declares_the_verified_pi_launch_contract() {
    let definition = installed_definition();
    assert_eq!(definition.runtime_id().as_str(), "pi");
    assert_eq!(definition.display_name(), "Pi");
    assert_eq!(definition.program(), &LaunchProgram::Fixed("pi".to_owned()));
    assert!(definition.default_args().is_empty());
    assert!(
        definition.prompt_arg(),
        "the prompt is a positional argument"
    );
    match &definition.binding().provenance {
        BindingProvenance::Package { package, .. } => {
            assert_eq!(package.id.as_str(), PACKAGE_ID);
            assert_eq!(package.version.as_str(), "1.5.0");
            assert_eq!(
                definition
                    .integration_handler()
                    .map(pohunek_daemon::agent::host::HandlerId::as_str),
                Some("pi-launch-hook-v1")
            );
            assert_eq!(
                definition.hook_schema().map(|schema| schema.id),
                Some("identity-prompt-v1")
            );
        }
        other @ BindingProvenance::Builtin { .. } => {
            panic!("a package-served runtime, got {other:?}")
        }
    }

    let rules = definition.input_rules();
    assert!(rules.bracketed_paste, "Pi enables bracketed paste");
    assert_eq!(rules.submit_delay, Duration::from_millis(150));
    assert_eq!(
        definition.input_readiness(),
        InputReadiness::ScreenIdle,
        "the idle editor frame, not the bracketed-paste enable, shows readiness"
    );

    // Pi reads its name as the next element of `--name`: the pair form hands
    // it over as two elements and withholds a name that starts with a dash.
    assert!(definition.declares_naming());
    assert_eq!(
        definition.naming_args("Refactor auth"),
        Some(vec!["--name".to_owned(), "Refactor auth".to_owned()])
    );
    assert_eq!(definition.naming_args("--offline"), None);

    assert_eq!(
        definition.native_reference_strategy(),
        NativeReferenceStrategy::Assigned
    );
    let native = definition.native().expect("native recovery is declared");
    let reference = SessionRef::id("0197aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee").expect("reference");
    assert_eq!(
        native.assigned().expect("assigned").launch_argv(&reference),
        ["--session-id", reference.value()]
    );
    assert_eq!(
        native.resume_argv(&reference).expect("resume"),
        ["--session", reference.value()]
    );
}

#[test]
fn the_supported_range_equals_the_compatibility_lock() {
    let definition = installed_definition();
    let policy = definition
        .version_probe_policy()
        .expect("the descriptor declares a version probe");
    assert_eq!(
        definition
            .version_probe_parser()
            .map(pohunek_daemon::agent::host::HandlerId::as_str),
        Some("semver-v1")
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

    let release = locked_release();
    let release = pohunek_daemon::agent::host::ProbeVersion::parse(&release)
        .expect("the locked release is MAJOR.MINOR.PATCH");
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
    assert!(
        policy.supports(
            &pohunek_daemon::agent::host::ProbeVersion::parse("1.1.0").expect("a release")
        ),
        "a later 1.x release lies in the supported range"
    );
}

/// Lays out `<root>/sessions/<project>/<timestamp>_<reference>.jsonl` the way
/// Pi 1.0.2 writes it and returns the root.
fn pi_agent_dir(project: &str, file: &str) -> tempfile::TempDir {
    let root = pohunek_test_support::tempdir().expect("tempdir");
    let directory = root.path().join("sessions").join(project);
    fs::create_dir_all(&directory).expect("create the project directory");
    fs::write(directory.join(file), b"{}\n").expect("write the session file");
    root
}

fn existence_check(
    definition: &RuntimeDefinition,
    reference: &str,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<(), ReferenceCheckFailure> {
    let reference = SessionRef::id(reference).expect("reference");
    definition
        .native()
        .and_then(|native| native.assigned())
        .expect("assigned reference")
        .existence()
        .verify(&reference, env)
}

/// The file name Pi 1.0.2 produced for `--session-id <id>` in a PTY
/// (`<ISO time with : and . as ->_<id>.jsonl`) below `--<cwd with / as ->--`.
const REAL_REFERENCE: &str = "0197aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee";
const REAL_FILE_NAME: &str = "2026-10-04T19-18-34-412Z_0197aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee.jsonl";
const REAL_PROJECT_DIR: &str = "--tmp-project--";

#[test]
fn the_existence_check_finds_a_conversation_by_the_real_pi_file_layout() {
    let definition = installed_definition();
    let root = pi_agent_dir(REAL_PROJECT_DIR, REAL_FILE_NAME);
    let dir = root.path().to_owned();
    let env =
        move |name: &str| (name == "PI_CODING_AGENT_DIR").then(|| dir.clone().into_os_string());

    existence_check(&definition, REAL_REFERENCE, &env).expect("the session file is found");
    assert_eq!(
        existence_check(&definition, "0197aaaa-bbbb-7ccc-8ddd-ffffffffffff", &env),
        Err(ReferenceCheckFailure::Missing),
        "another reference names no conversation"
    );
    assert_eq!(
        existence_check(&definition, "eeeeeeeeeeee", &env),
        Err(ReferenceCheckFailure::Missing),
        "a partial id is not a reference: the separator before the id must match"
    );
}

#[test]
fn the_existence_check_resolves_the_agent_directory_like_pi() {
    let definition = installed_definition();
    let home = pohunek_test_support::tempdir().expect("tempdir");
    let agent = home
        .path()
        .join(".pi/agent/sessions")
        .join(REAL_PROJECT_DIR);
    fs::create_dir_all(&agent).expect("create the default agent directory");
    fs::write(agent.join(REAL_FILE_NAME), b"{}\n").expect("write the session file");

    // PI_CODING_AGENT_DIR unset: the default `~/.pi/agent` below HOME.
    let home_dir = home.path().to_owned();
    let from_home = move |name: &str| (name == "HOME").then(|| home_dir.clone().into_os_string());
    existence_check(&definition, REAL_REFERENCE, &from_home).expect("found below ~/.pi/agent");

    // PI_CODING_AGENT_DIR set elsewhere: that directory wins and is empty.
    let empty = pohunek_test_support::tempdir().expect("tempdir");
    let (home_dir, empty_dir) = (home.path().to_owned(), empty.path().to_owned());
    let redirected = move |name: &str| match name {
        "HOME" => Some(home_dir.clone().into_os_string()),
        "PI_CODING_AGENT_DIR" => Some(empty_dir.clone().into_os_string()),
        _ => None,
    };
    assert_eq!(
        existence_check(&definition, REAL_REFERENCE, &redirected),
        Err(ReferenceCheckFailure::Missing)
    );

    // Neither variable: nothing to search.
    assert_eq!(
        existence_check(&definition, REAL_REFERENCE, &|_name: &str| None),
        Err(ReferenceCheckFailure::RootUnavailable)
    );
}

#[test]
fn the_existence_check_refuses_a_symlinked_project_directory() {
    let definition = installed_definition();
    let root = pohunek_test_support::tempdir().expect("tempdir");
    let elsewhere = pohunek_test_support::tempdir().expect("tempdir");
    fs::write(elsewhere.path().join(REAL_FILE_NAME), b"{}\n").expect("write the file");
    fs::create_dir_all(root.path().join("sessions")).expect("create sessions");
    std::os::unix::fs::symlink(
        elsewhere.path(),
        root.path().join("sessions").join(REAL_PROJECT_DIR),
    )
    .expect("symlink");
    let dir = root.path().to_owned();
    let env =
        move |name: &str| (name == "PI_CODING_AGENT_DIR").then(|| dir.clone().into_os_string());
    assert!(
        existence_check(&definition, REAL_REFERENCE, &env).is_err(),
        "a conversation behind a symlink is never accepted"
    );
}

/// The existence check Pi's package declares, as recovery and a first launch
/// run it.
fn pi_existence(definition: &RuntimeDefinition) -> ReferenceExistence {
    definition
        .native()
        .and_then(|native| native.assigned())
        .expect("assigned reference")
        .existence()
        .clone()
}

/// A `--session-dir` directory the way Pi 1.0.2 fills it: the session files
/// sit directly in it, as a PTY run with `PI_CODING_AGENT_SESSION_DIR` showed.
fn pi_session_dir(file: &str) -> tempfile::TempDir {
    let dir = pohunek_test_support::tempdir().expect("tempdir");
    fs::write(dir.path().join(file), b"{}\n").expect("write the session file");
    dir
}

#[test]
fn the_existence_check_follows_the_session_dir_variable() {
    let definition = installed_definition();
    let agent = pi_agent_dir(REAL_PROJECT_DIR, "unrelated.jsonl");
    let store = pi_session_dir(REAL_FILE_NAME);
    let (agent_dir, store_dir) = (agent.path().to_owned(), store.path().to_owned());
    let env = move |name: &str| match name {
        "PI_CODING_AGENT_DIR" => Some(agent_dir.clone().into_os_string()),
        "PI_CODING_AGENT_SESSION_DIR" => Some(store_dir.clone().into_os_string()),
        _ => None,
    };
    existence_check(&definition, REAL_REFERENCE, &env)
        .expect("the session file is found in the variable's directory");

    // Pi keeps the files directly in that directory and never looks below it.
    let nested = pohunek_test_support::tempdir().expect("tempdir");
    fs::create_dir(nested.path().join(REAL_PROJECT_DIR)).expect("create a subdirectory");
    fs::write(
        nested.path().join(REAL_PROJECT_DIR).join(REAL_FILE_NAME),
        b"{}\n",
    )
    .expect("write a nested session file");
    let nested_dir = nested.path().to_owned();
    let below = move |name: &str| {
        (name == "PI_CODING_AGENT_SESSION_DIR").then(|| nested_dir.clone().into_os_string())
    };
    assert_eq!(
        existence_check(&definition, REAL_REFERENCE, &below),
        Err(ReferenceCheckFailure::Missing)
    );

    // An empty variable is unset, as for Pi; a relative one is refused.
    let agent_dir = agent.path().to_owned();
    let empty = move |name: &str| match name {
        "PI_CODING_AGENT_DIR" => Some(agent_dir.clone().into_os_string()),
        "PI_CODING_AGENT_SESSION_DIR" => Some(std::ffi::OsString::new()),
        _ => None,
    };
    assert_eq!(
        existence_check(&definition, REAL_REFERENCE, &empty),
        Err(ReferenceCheckFailure::Missing),
        "the agent directory's store holds no such session"
    );
    let relative = |name: &str| {
        (name == "PI_CODING_AGENT_SESSION_DIR").then(|| std::ffi::OsString::from("pi-sessions"))
    };
    assert_eq!(
        existence_check(&definition, REAL_REFERENCE, &relative),
        Err(ReferenceCheckFailure::StoreEnvRelative)
    );
}

/// Runs the relocation check of the Pi package against a launch of `args` in
/// `cwd` whose environment is `vars`.
fn relocation(
    definition: &RuntimeDefinition,
    vars: &[(&str, &Path)],
    args: &[&str],
    cwd: &Path,
) -> Result<(), ReferenceCheckFailure> {
    let vars: Vec<(String, std::ffi::OsString)> = vars
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.as_os_str().to_owned()))
        .collect();
    let env = move |name: &str| {
        vars.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    pi_existence(definition).check_relocation(&LaunchView {
        env: &env,
        args: &args,
        cwd,
    })
}

#[test]
fn a_launch_whose_pi_keeps_its_sessions_elsewhere_is_refused() {
    let definition = installed_definition();
    let agent = pohunek_test_support::tempdir().expect("agent dir");
    let project = pohunek_test_support::tempdir().expect("project");
    let store = pohunek_test_support::tempdir().expect("session dir");
    let agent_only = [("PI_CODING_AGENT_DIR", agent.path())];
    let with_store = [
        ("PI_CODING_AGENT_DIR", agent.path()),
        ("PI_CODING_AGENT_SESSION_DIR", store.path()),
    ];
    let cwd = project.path();
    assert_eq!(relocation(&definition, &agent_only, &[], cwd), Ok(()));

    // The flag wins over everything in Pi, in both spellings Pi's parser and
    // a careless profile could produce.
    for args in [&["--session-dir", "/x"][..], &["--session-dir=/x"][..]] {
        assert_eq!(
            relocation(&definition, &with_store, args, cwd),
            Err(ReferenceCheckFailure::RelocatedByArgument),
            "{args:?}"
        );
    }
    assert_eq!(
        relocation(&definition, &agent_only, &["--session-directory"], cwd),
        Ok(()),
        "another option is not the flag"
    );

    // `sessionDir` in the agent directory's or the project's settings.
    let global = agent.path().join("settings.json");
    let local = project.path().join(".pi/settings.json");
    fs::create_dir_all(project.path().join(".pi")).expect("create the project settings dir");
    for (settings, file) in [(&global, "agent"), (&local, "project")] {
        fs::write(settings, "\u{feff}{\"sessionDir\": \"~/pi-sessions\"}")
            .expect("write the settings");
        assert_eq!(
            relocation(&definition, &agent_only, &[], cwd),
            Err(ReferenceCheckFailure::RelocatedBySetting),
            "{file} settings"
        );
        // The variable wins over the settings in Pi, and the check follows it.
        assert_eq!(relocation(&definition, &with_store, &[], cwd), Ok(()));
        fs::remove_file(settings).expect("remove the settings");
    }

    // Values Pi treats as unset, and a file it cannot parse.
    for (contents, expected) in [
        (r#"{"sessionDir": ""}"#, Ok(())),
        (r#"{"sessionDir": null, "theme": "dark"}"#, Ok(())),
        ("", Ok(())),
        ("{not json", Err(ReferenceCheckFailure::SettingsUnreadable)),
    ] {
        fs::write(&global, contents).expect("write the settings");
        assert_eq!(
            relocation(&definition, &agent_only, &[], cwd),
            expected,
            "{contents:?}"
        );
    }
}

#[test]
fn a_refused_launch_names_the_session_dir_variable() {
    let definition = installed_definition();
    let existence = pi_existence(&definition);
    for failure in [
        ReferenceCheckFailure::RelocatedByArgument,
        ReferenceCheckFailure::RelocatedBySetting,
        ReferenceCheckFailure::SettingsUnreadable,
        ReferenceCheckFailure::StoreEnvRelative,
    ] {
        let error = existence.refusal(failure, RefusalPhase::Launch);
        assert_eq!(error.code, "agent_native_store_relocated", "{failure}");
        assert!(
            error
                .recover
                .as_deref()
                .is_some_and(|hint| hint.contains("PI_CODING_AGENT_SESSION_DIR")),
            "{failure}: {error:?}"
        );
    }
    // The flag wins over the variable in Pi, so the hint removes it first.
    let flag = existence.refusal(
        ReferenceCheckFailure::RelocatedByArgument,
        RefusalPhase::Launch,
    );
    assert!(
        flag.recover.as_deref().is_some_and(
            |hint| hint.starts_with("remove --session-dir from the agent profile args")
        ),
        "{flag:?}"
    );
    assert_eq!(
        existence
            .refusal(ReferenceCheckFailure::Missing, RefusalPhase::Launch)
            .code,
        "agent_native_reference_missing"
    );
}

#[test]
fn a_refused_recovery_says_to_undo_the_move_instead() {
    let definition = installed_definition();
    let existence = pi_existence(&definition);
    // The launch passed the refusal, so something changed since: a setting
    // appeared or the variable the launch had is gone. The hint undoes the
    // change; pointing the variable at a new directory would not find the
    // conversation.
    let setting = existence.refusal(
        ReferenceCheckFailure::RelocatedBySetting,
        RefusalPhase::Recovery,
    );
    assert_eq!(setting.code, "agent_native_store_relocated");
    let hint = setting.recover.expect("a recovery hint");
    assert!(hint.contains("remove the setting"), "{hint}");
    assert!(
        hint.contains("restore PI_CODING_AGENT_SESSION_DIR to the absolute path the session was launched with"),
        "{hint}"
    );
    assert!(!hint.contains("added after"), "{hint}");
    let relative = existence.refusal(
        ReferenceCheckFailure::StoreEnvRelative,
        RefusalPhase::Recovery,
    );
    assert!(
        relative
            .recover
            .as_deref()
            .is_some_and(|hint| hint.contains("--accept-profile-change")),
        "{relative:?}"
    );
}

/// How long the relocation check of a settings path may take; a check that
/// blocks on the path never returns, so any bound far above a file read
/// separates the two.
const SETTINGS_CHECK_BOUND: Duration = Duration::from_secs(10);

#[test]
fn a_settings_path_that_is_not_a_file_refuses_without_blocking() {
    let definition = installed_definition();
    let agent = pohunek_test_support::tempdir().expect("agent dir");
    let project = pohunek_test_support::tempdir().expect("project");
    fs::create_dir(project.path().join(".pi")).expect("create the project settings dir");
    // A repository can carry a FIFO, or a symlink to one, where Pi reads its
    // project settings.
    nix::unistd::mkfifo(
        &project.path().join(".pi/settings.json"),
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .expect("create the FIFO");
    let (agent_dir, cwd) = (agent.path().to_owned(), project.path().to_owned());
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = relocation(
            &definition,
            &[("PI_CODING_AGENT_DIR", agent_dir.as_path())],
            &[],
            &cwd,
        );
        let _ = sender.send(outcome);
    });
    assert_eq!(
        receiver.recv_timeout(SETTINGS_CHECK_BOUND),
        Ok(Err(ReferenceCheckFailure::SettingsUnreadable)),
        "the check refuses the FIFO instead of waiting for a writer"
    );

    // A directory where the file belongs is refused the same way.
    fs::remove_file(project.path().join(".pi/settings.json")).expect("remove the FIFO");
    fs::create_dir(project.path().join(".pi/settings.json")).expect("create a directory");
    let definition = installed_definition();
    assert_eq!(
        relocation(
            &definition,
            &[("PI_CODING_AGENT_DIR", agent.path())],
            &[],
            project.path()
        ),
        Err(ReferenceCheckFailure::SettingsUnreadable)
    );
}

/// A screen the way the terminal tracker receives it: cleared, then rows.
fn screen_bytes(path: &str) -> Vec<u8> {
    let text = fs::read_to_string(workspace_root().join("compat/pi/screens").join(path))
        .expect("read the fixture screen");
    let mut bytes = b"\x1b[2J\x1b[H".to_vec();
    bytes.extend_from_slice(text.trim_end_matches('\n').replace('\n', "\r\n").as_bytes());
    bytes
}

fn detector(definition: &RuntimeDefinition, now: Instant) -> Detector {
    detector_with_columns(definition, now, 100)
}

fn detector_with_columns(definition: &RuntimeDefinition, now: Instant, columns: u16) -> Detector {
    Detector::new(
        24,
        columns,
        now,
        DetectorConfig {
            launch_name: None,
            runtime_version: None,
            gate_waived: true,
            input_readiness: pohunek_daemon::agent::host::InputReadiness::default(),
            detection: DetectionConfig {
                recheck_after: Duration::from_millis(100),
                confirmations: 1,
                cap: Duration::from_millis(700),
                stable_visible_refresh: Duration::from_millis(800),
                startup_grace: Duration::ZERO,
            },
            manifest: Some(Arc::clone(definition.manifest())),
        },
    )
}

/// Directories of the captured screens, relative to `compat/pi/screens`: the
/// set of the pinned release, then the previous release's set. The previous
/// release is inside the supported range, so its screens keep being
/// classified.
const SCREEN_SETS: [&str; 2] = ["", "n-1/"];

/// Fixture screens captured from a real Pi and the activity each means.
///
/// The `Working` and `Retrying` frames keep the editor rules while a turn runs,
/// so the multi-line drafts (six lines, and a draft scrolled inside the
/// editor's height limit) are the frames whose status indicator sits furthest
/// above the footer.
const CAPTURED_SCREENS: [(&str, AgentActivity); 10] = [
    ("idle.txt", AgentActivity::Idle),
    ("idle_after_turn.txt", AgentActivity::Idle),
    ("idle_draft6.txt", AgentActivity::Idle),
    ("idle_draft_scrolled_up.txt", AgentActivity::Idle),
    ("idle_draft_scrolled_mid.txt", AgentActivity::Idle),
    ("working.txt", AgentActivity::Working),
    ("working_draft6.txt", AgentActivity::Working),
    ("working_draft_scrolled.txt", AgentActivity::Working),
    ("compaction.txt", AgentActivity::Working),
    ("retry.txt", AgentActivity::Working),
];

/// Label that tells a screen set apart in failure messages.
fn set_label(set: &str) -> String {
    if set.is_empty() {
        String::new()
    } else {
        format!(" [{}]", set.trim_end_matches('/'))
    }
}

/// [`CAPTURED_SCREENS`] of every screen set, as paths below `compat/pi/screens`.
fn captured_screens() -> Vec<(String, AgentActivity)> {
    SCREEN_SETS
        .iter()
        .flat_map(|set| captured_screens_of(set))
        .collect()
}

/// [`CAPTURED_SCREENS`] of the screen set `set`.
fn captured_screens_of(set: &str) -> Vec<(String, AgentActivity)> {
    CAPTURED_SCREENS
        .iter()
        .map(|(screen, expected)| (format!("{set}{screen}"), *expected))
        .collect()
}

#[test]
fn every_captured_screen_is_classified_by_screen_evidence() {
    let definition = installed_definition();
    for (screen, expected) in captured_screens() {
        let started = Instant::now();
        let mut detector = detector(&definition, started);
        assert_eq!(
            detector.feed(started, &screen_bytes(&screen)),
            vec![pohunek_daemon::detect::ActivityTransition {
                fallback: false,
                activity: expected,
                source: StateSource::Screen,
                blocked_kind: None,
                error: None,
            }],
            "{screen}"
        );
    }
}

#[test]
fn a_status_indicator_outranks_the_editor_rules_in_every_working_screen() {
    let definition = installed_definition();
    let started = Instant::now();
    let mut detector = detector(&definition, started);
    let mut now = started;
    // Alternating busy and plain frames: each one moves the activity, so no
    // frame is shadowed by the previous classification.
    for (screen, expected) in [
        ("idle_draft6.txt", AgentActivity::Idle),
        ("working_draft6.txt", AgentActivity::Working),
        ("idle_draft6.txt", AgentActivity::Idle),
        ("compaction.txt", AgentActivity::Working),
        ("idle.txt", AgentActivity::Idle),
        ("retry.txt", AgentActivity::Working),
    ] {
        now += Duration::from_secs(1);
        let transitions = detector.feed(now, &screen_bytes(screen));
        assert_eq!(
            transitions
                .last()
                .map(|transition| (transition.activity, transition.source)),
            Some((expected, StateSource::Screen)),
            "{screen}"
        );
    }
}

/// Rows of a captured screen.
fn screen_rows(path: &str) -> Vec<String> {
    fs::read_to_string(workspace_root().join("compat/pi/screens").join(path))
        .expect("read the fixture screen")
        .trim_end_matches('\n')
        .split('\n')
        .map(str::to_owned)
        .collect()
}

/// The activity the manifest reads from `rows` on a 100-column terminal, when
/// the screen speaks at all.
fn activity_of(definition: &RuntimeDefinition, rows: &[String]) -> Option<AgentActivity> {
    activity_at(definition, rows, 100)
}

/// [`activity_of`] on a terminal `columns` wide.
fn activity_at(
    definition: &RuntimeDefinition,
    rows: &[String],
    columns: u16,
) -> Option<AgentActivity> {
    let started = Instant::now();
    let mut detector = detector_with_columns(definition, started, columns);
    let mut bytes = b"\x1b[2J\x1b[H".to_vec();
    bytes.extend_from_slice(rows.join("\r\n").as_bytes());
    detector
        .feed(started, &bytes)
        .iter()
        .rfind(|transition| transition.source == StateSource::Screen)
        .map(|transition| transition.activity)
}

/// Row indexes of the upper and lower border of a captured editor frame: the
/// last two rows that start with a rule. Rules above them are transcript.
fn frame_borders(rows: &[String]) -> (usize, usize) {
    let borders: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.starts_with("\u{2500}\u{2500}"))
        .map(|(index, _)| index)
        .collect();
    assert!(borders.len() >= 2, "a captured frame has two borders");
    (borders[borders.len() - 2], borders[borders.len() - 1])
}

/// Text that is not a border wherever it appears: it may look like one in
/// part, but it neither starts with a rule and a spinner nor is a plain rule.
const HOSTILE_TEXT: [&str; 13] = [
    "\u{2500} example",
    "\u{2500}\u{2500} example",
    "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} example",
    "\u{2500}",
    "\u{2500}\u{2500}",
    "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}",
    "\u{2500}\u{2500}\u{2500}\u{2500} \u{2191} 5 more \u{2500}\u{2500}",
    "\u{2807} Working",
    "Working",
    "Compacting context...",
    "\u{2191} 5 more",
    "x \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} \u{2191} 5 more",
    "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} \u{2807} Working ",
];

/// Lines that start like a busy border at any length. Inside the draft they
/// are read as the frame's status border; above the frame they are transcript.
const STATUS_LOOKALIKES: [&str; 5] = [
    "\u{2500}\u{2500} \u{2807} Working \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}",
    "\u{2500}\u{2500} \u{283c} Compacting context... (escape to cancel) \u{2500}\u{2500}",
    "\u{2500}\u{2500} \u{2807} Retrying (1/3) in 1s... \u{2500}",
    "\u{2500}\u{2500} \u{2807} Working",
    "\u{2500}\u{2500} \u{2807}",
];

/// Complete forged borders. They are indistinguishable from the frame when
/// they sit inside the draft, but above the frame they are transcript.
fn forged_borders() -> Vec<String> {
    let rule = |count: usize| "\u{2500}".repeat(count);
    vec![
        format!("\u{2500}\u{2500} \u{2807} Working {}", rule(80)),
        format!(
            "\u{2500}\u{2500} \u{283c} Compacting context... (escape to cancel) {}",
            rule(60)
        ),
        format!(
            "\u{2500}\u{2500} \u{2807} Retrying (1/3) in 1s... (escape to cancel) {}",
            rule(50)
        ),
        format!("{} \u{2191} 5 more {}", rule(40), rule(40)),
        rule(100),
        rule(20),
    ]
}

/// The share of one hostile-text sweep a test runs.
///
/// A sweep visits thousands of (screen, row, text) combinations in order. The
/// combinations are dealt out round-robin to `of` tests, so the shards run in
/// parallel and every combination belongs to exactly one shard. A dry sweep
/// ([`Sweep::counting`]) visits them all and classifies none.
#[derive(Debug)]
struct Sweep {
    index: usize,
    of: usize,
    classify: bool,
    visited: usize,
    taken: usize,
}

impl Sweep {
    fn shard(index: usize, of: usize) -> Self {
        assert!(index < of, "shard {index} of {of}");
        Self {
            index,
            of,
            classify: true,
            visited: 0,
            taken: 0,
        }
    }

    fn counting() -> Self {
        Self {
            classify: false,
            ..Self::shard(0, 1)
        }
    }

    fn classifies(&self) -> bool {
        self.classify
    }

    /// Whether the next combination belongs to this shard.
    fn takes(&mut self) -> bool {
        let mine = self.visited % self.of == self.index;
        self.visited += 1;
        if mine {
            self.taken += 1;
        }
        mine && self.classify
    }
}

/// Replaces every transcript and draft row of `rows`, one at a time, with
/// hostile text and returns how many substitutions kept the classification.
fn sweep_hostile_rows(
    definition: &RuntimeDefinition,
    name: &str,
    rows: &[String],
    columns: u16,
    expected: AgentActivity,
    sweep: &mut Sweep,
) {
    if sweep.classifies() {
        assert_eq!(
            activity_at(definition, rows, columns),
            Some(expected),
            "{name} unmodified"
        );
    }
    let (upper, lower) = frame_borders(rows);
    for row in (0..lower).filter(|row| *row != upper) {
        let mut hostile: Vec<String> = HOSTILE_TEXT.iter().map(|text| (*text).to_owned()).collect();
        if row < upper {
            hostile.extend(STATUS_LOOKALIKES.iter().map(|text| (*text).to_owned()));
            hostile.extend(forged_borders());
        }
        for text in hostile {
            if !sweep.takes() {
                continue;
            }
            let mut changed = rows.to_vec();
            changed[row].clone_from(&text);
            assert_eq!(
                activity_at(definition, &changed, columns),
                Some(expected),
                "{name} row {row} replaced by {text:?}"
            );
        }
    }
}

/// A captured screen of `compat/pi/screens/widths/`: its name, terminal width
/// and the activity it means.
struct WidthFixture {
    name: String,
    columns: u16,
    rows: Vec<String>,
    expected: AgentActivity,
}

/// Every screen rendered by a real Pi at a given terminal width. The
/// file name is `<state>_w<columns>.txt`; states starting `idle`, `scroll_idle`
/// or `rule_idle` mean idle, every other state is Pi at work.
fn width_fixtures() -> Vec<WidthFixture> {
    SCREEN_SETS
        .iter()
        .flat_map(|set| width_fixtures_of(set))
        .collect()
}

/// [`width_fixtures`] of the screen set `set`; the names of an earlier set end
/// with its label.
fn width_fixtures_of(set: &str) -> Vec<WidthFixture> {
    let mut names: Vec<String> = fs::read_dir(
        workspace_root()
            .join("compat/pi/screens")
            .join(set)
            .join("widths"),
    )
    .expect("read the width fixtures")
    .map(|entry| {
        entry
            .expect("directory entry")
            .file_name()
            .into_string()
            .expect("UTF-8 file name")
    })
    .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let stem = name.strip_suffix(".txt").expect("a .txt fixture");
            let (state, columns) = stem.rsplit_once("_w").expect("a `_w<columns>` suffix");
            let idle = ["idle", "scroll_idle", "rule_idle"]
                .iter()
                .any(|prefix| state.starts_with(prefix));
            WidthFixture {
                columns: columns.parse().expect("a column count"),
                rows: screen_rows(&format!("{set}widths/{name}")),
                expected: if idle {
                    AgentActivity::Idle
                } else {
                    AgentActivity::Working
                },
                name: format!("{name}{}", set_label(set)),
            }
        })
        .collect()
}

#[test]
fn every_screen_rendered_at_every_terminal_width_is_classified_without_error() {
    let definition = installed_definition();
    let fixtures = width_fixtures();
    let widths: std::collections::BTreeSet<u16> =
        fixtures.iter().map(|fixture| fixture.columns).collect();
    assert!(
        widths.contains(&20) && widths.contains(&200) && widths.len() >= 15,
        "the fixtures span the supported widths: {widths:?}"
    );
    let busy = fixtures
        .iter()
        .filter(|fixture| fixture.expected == AgentActivity::Working)
        .count();
    assert!(busy >= 60, "busy screens captured: {busy}");
    for fixture in &fixtures {
        assert_eq!(
            activity_at(&definition, &fixture.rows, fixture.columns),
            Some(fixture.expected),
            "{}",
            fixture.name
        );
    }
}

/// Names that look like the marks the manifest reads: a braille spinner and
/// its message, the working footer, a rule and dialog hint words.
const MARKER_NAMES: [&str; 4] = [
    "\u{280B} Working...",
    "esc to interrupt",
    "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}",
    "\u{2191}\u{2193} navigate \u{00B7} enter select \u{00B7} esc cancel",
];

/// Pi draws the session name in the footer after the working directory
/// (`<pwd> \u{2022} <name>`) and cuts the line to the terminal width. A name that
/// looks like a mark of the manifest never changes what an idle editor frame
/// reads as, at any recorded width, whole or cut.
#[test]
fn a_footer_holding_a_marker_like_name_leaves_an_idle_screen_idle() {
    let definition = installed_definition();
    let mut checked = 0;
    for fixture in width_fixtures()
        .into_iter()
        .filter(|fixture| fixture.expected == AgentActivity::Idle)
    {
        let footer = fixture.rows.len() - 2;
        let pwd = fixture.rows[footer].clone();
        assert!(
            !pwd.starts_with('\u{2500}'),
            "{}: the footer row",
            fixture.name
        );
        for name in MARKER_NAMES {
            let mut rows = fixture.rows.clone();
            rows[footer] = format!("{pwd} \u{2022} {name}")
                .chars()
                .take(usize::from(fixture.columns))
                .collect();
            assert_eq!(
                activity_at(&definition, &rows, fixture.columns),
                Some(AgentActivity::Idle),
                "{} with the name {name:?}: {:?}",
                fixture.name,
                rows[footer]
            );
            checked += 1;
        }
    }
    assert!(checked >= 100, "idle screens checked: {checked}");
}

#[test]
fn a_busy_border_shortened_by_the_terminal_width_is_never_idle() {
    let definition = installed_definition();
    // Pi 1.0.2 closes a busy border with `width - status - 4` columns: one
    // column for Retrying at 24 columns and Compacting at 36, two at 50.
    let closing_rule = |fixture: &WidthFixture| {
        let (upper, _) = frame_borders(&fixture.rows);
        fixture.rows[upper]
            .chars()
            .rev()
            .take_while(|ch| *ch == '\u{2500}')
            .count()
    };
    let fixtures = width_fixtures();
    let shortest = fixtures
        .iter()
        .filter(|fixture| fixture.expected == AgentActivity::Working)
        .map(closing_rule)
        .min()
        .expect("busy fixtures exist");
    assert_eq!(shortest, 1, "a captured busy border closes with one rule");
    for fixture in fixtures
        .iter()
        .filter(|fixture| fixture.expected == AgentActivity::Working && closing_rule(fixture) < 10)
    {
        assert_ne!(
            activity_at(&definition, &fixture.rows, fixture.columns),
            Some(AgentActivity::Idle),
            "{}",
            fixture.name
        );
    }
}

#[test]
fn a_column_zero_rule_in_the_transcript_never_stands_in_for_the_upper_border() {
    let definition = installed_definition();
    let fixtures: Vec<WidthFixture> = width_fixtures()
        .into_iter()
        .filter(|fixture| fixture.name.starts_with("rule_"))
        .collect();
    assert!(fixtures.len() >= 9, "rule screens captured");
    for fixture in &fixtures {
        let (upper, _) = frame_borders(&fixture.rows);
        assert!(
            fixture.rows[..upper]
                .iter()
                .any(|row| !row.is_empty() && row.chars().all(|ch| ch == '\u{2500}')),
            "{} has a rule above the editor",
            fixture.name
        );
        assert_eq!(
            activity_at(&definition, &fixture.rows, fixture.columns),
            Some(fixture.expected),
            "{}",
            fixture.name
        );
    }
}

/// Generates one test per shard index and records the indexes in `$indexes`, so a
/// coverage test can prove every shard of [`SWEEP_SHARDS`] exists.
macro_rules! sweep_shards {
    ($indexes:ident, $sweep:ident, $set:expr, $($name:ident: $index:expr),+ $(,)?) => {
        const $indexes: &[usize] = &[$($index),+];
        $(
            #[test]
            fn $name() {
                $sweep($set, &mut Sweep::shard($index, SWEEP_SHARDS));
            }
        )+
    };
}

/// Parts each hostile-text sweep is split into.
const SWEEP_SHARDS: usize = 6;

sweep_shards!(
    HOSTILE_TEXT_SHARDS,
    hostile_text_never_changes_the_classification_of,
    SCREEN_SETS[0],
    hostile_text_in_the_transcript_or_the_draft_never_changes_the_classification_part_0: 0,
    hostile_text_in_the_transcript_or_the_draft_never_changes_the_classification_part_1: 1,
    hostile_text_in_the_transcript_or_the_draft_never_changes_the_classification_part_2: 2,
    hostile_text_in_the_transcript_or_the_draft_never_changes_the_classification_part_3: 3,
    hostile_text_in_the_transcript_or_the_draft_never_changes_the_classification_part_4: 4,
    hostile_text_in_the_transcript_or_the_draft_never_changes_the_classification_part_5: 5,
);

sweep_shards!(
    HOSTILE_TEXT_PREVIOUS_SHARDS,
    hostile_text_never_changes_the_classification_of,
    SCREEN_SETS[1],
    hostile_text_never_changes_the_classification_of_the_previous_release_part_0: 0,
    hostile_text_never_changes_the_classification_of_the_previous_release_part_1: 1,
    hostile_text_never_changes_the_classification_of_the_previous_release_part_2: 2,
    hostile_text_never_changes_the_classification_of_the_previous_release_part_3: 3,
    hostile_text_never_changes_the_classification_of_the_previous_release_part_4: 4,
    hostile_text_never_changes_the_classification_of_the_previous_release_part_5: 5,
);

/// Border-like text (rules, scroll markers, status lookalikes) in the
/// transcript or the draft never changes the classification of a captured
/// editor screen. Text that starts like a selector line is the documented
/// exception: see [`a_draft_reads_idle_unless_it_reproduces_a_selector_list_or_a_dialog_hint`].
///
/// Only the share `sweep` selects is classified; sibling tests run the rest.
fn hostile_text_never_changes_the_classification_of(set: &str, sweep: &mut Sweep) {
    let definition = installed_definition();
    for (screen, expected) in captured_screens_of(set) {
        sweep_hostile_rows(
            &definition,
            &screen,
            &screen_rows(&screen),
            100,
            expected,
            sweep,
        );
    }
    // The narrowest terminal, one whose busy borders close with one rule, and
    // the transcript-rule screens at 24 columns.
    for fixture in width_fixtures_of(set).iter().filter(|fixture| {
        fixture.columns == 20
            || (fixture.columns == 36 && fixture.name.starts_with("compaction"))
            || (fixture.columns == 24 && fixture.name.starts_with("rule_"))
    }) {
        sweep_hostile_rows(
            &definition,
            &fixture.name,
            &fixture.rows,
            fixture.columns,
            fixture.expected,
            sweep,
        );
    }
}

/// The shards together cover every row of every screen: a dry sweep visits
/// each combination once, and the shards split exactly those combinations.
#[test]
fn the_hostile_text_shards_cover_every_row_of_every_screen_set() {
    let every_shard: Vec<usize> = (0..SWEEP_SHARDS).collect();
    assert_eq!(
        HOSTILE_TEXT_SHARDS.to_vec(),
        every_shard,
        "a test exists for every shard"
    );
    assert_eq!(
        HOSTILE_TEXT_PREVIOUS_SHARDS.to_vec(),
        every_shard,
        "a test exists for every shard"
    );
    for set in SCREEN_SETS {
        let mut dry = Sweep::counting();
        hostile_text_never_changes_the_classification_of(set, &mut dry);
        assert!(
            dry.visited > 3500 / SCREEN_SETS.len(),
            "the sweep covers every row of {set:?}: {}",
            dry.visited
        );
        let shares: usize = (0..SWEEP_SHARDS)
            .map(|index| {
                let mut share = Sweep::shard(index, SWEEP_SHARDS);
                share.classify = false;
                hostile_text_never_changes_the_classification_of(set, &mut share);
                share.taken
            })
            .sum();
        assert_eq!(
            shares, dry.visited,
            "the shards of {set:?} partition the sweep"
        );
    }
}

/// What an overlay screen of `compat/pi/screens/overlays/` waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayKind {
    /// A prompt that waits for an answer: an extension dialog (also raised by
    /// a permission check mid-turn), the project trust or missing session cwd
    /// prompt, or a login step.
    Dialog,
    /// A selector the owner opened (model, session, tree, fork, settings).
    Selector,
    /// A question Pi prints before its interface starts, outside any frame.
    Unframed,
}

/// A screen a real Pi drew in place of its editor, named
/// `<blocked|selector|unframed>_<what>_w<columns>.txt`.
struct OverlayFixture {
    name: String,
    kind: OverlayKind,
    columns: u16,
    rows: Vec<String>,
}

/// Every overlay screen, captured by driving a real Pi in a terminal of each
/// width with real key presses (model calls answered by a loopback stub).
fn overlay_fixtures() -> Vec<OverlayFixture> {
    SCREEN_SETS
        .iter()
        .flat_map(|set| overlay_fixtures_of(set))
        .collect()
}

/// [`overlay_fixtures`] of the screen set `set`; the names of an earlier set
/// end with its label.
fn overlay_fixtures_of(set: &str) -> Vec<OverlayFixture> {
    let mut names: Vec<String> = fs::read_dir(
        workspace_root()
            .join("compat/pi/screens")
            .join(set)
            .join("overlays"),
    )
    .expect("read the overlay fixtures")
    .map(|entry| {
        entry
            .expect("directory entry")
            .file_name()
            .into_string()
            .expect("UTF-8 file name")
    })
    .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let stem = name.strip_suffix(".txt").expect("a .txt fixture");
            let (state, columns) = stem.rsplit_once("_w").expect("a `_w<columns>` suffix");
            let kind = match state.split_once('_').expect("a `<kind>_` prefix").0 {
                "blocked" => OverlayKind::Dialog,
                "selector" => OverlayKind::Selector,
                "unframed" => OverlayKind::Unframed,
                other => panic!("unknown overlay kind {other} in {name}"),
            };
            OverlayFixture {
                kind,
                columns: columns.parse().expect("a column count"),
                rows: screen_rows(&format!("{set}overlays/{name}")),
                name: format!("{name}{}", set_label(set)),
            }
        })
        .collect()
}

#[test]
fn no_overlay_reads_idle_at_any_terminal_width() {
    let definition = installed_definition();
    let fixtures = overlay_fixtures();
    let widths: std::collections::BTreeSet<u16> =
        fixtures.iter().map(|fixture| fixture.columns).collect();
    assert!(
        widths.contains(&20) && widths.contains(&200) && widths.len() >= 10,
        "the overlays span the supported widths: {widths:?}"
    );
    assert!(
        fixtures.len() >= 140,
        "overlays captured: {}",
        fixtures.len()
    );
    for fixture in &fixtures {
        assert_ne!(
            activity_at(&definition, &fixture.rows, fixture.columns),
            Some(AgentActivity::Idle),
            "{}",
            fixture.name
        );
    }
}

#[test]
fn a_prompt_that_waits_for_an_answer_reads_blocked_at_every_width() {
    let definition = installed_definition();
    let dialogs: Vec<OverlayFixture> = overlay_fixtures()
        .into_iter()
        .filter(|fixture| fixture.kind == OverlayKind::Dialog)
        .collect();
    assert!(dialogs.len() >= 120, "dialogs captured: {}", dialogs.len());
    let mut clipped = 0_usize;
    for fixture in &dialogs {
        // A prompt taller than the terminal can lose its bottom rows: its
        // lower border, and in some cases its key hint; Pi drew no frame to
        // read then.
        let expected = if frame_closes_the_screen(&fixture.rows) {
            Some(AgentActivity::Blocked)
        } else {
            clipped += 1;
            None
        };
        assert_eq!(
            activity_at(&definition, &fixture.rows, fixture.columns),
            expected,
            "{}",
            fixture.name
        );
    }
    assert!(
        clipped <= 10 * SCREEN_SETS.len(),
        "dialogs without a frame: {clipped}"
    );
}

/// Whether the last plain border of `rows` is followed by at most four
/// lines: the frame (and its footer, if any) ends the screen.
fn frame_closes_the_screen(rows: &[String]) -> bool {
    let mut rows = rows.to_vec();
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    rows.iter()
        .rposition(|row| row.chars().count() >= 20 && row.chars().all(|ch| ch == '\u{2500}'))
        .is_some_and(|lower| rows.len() - lower - 1 <= 4)
}

#[test]
fn a_selector_the_owner_opened_and_an_unframed_question_match_no_rule() {
    let definition = installed_definition();
    for fixture in overlay_fixtures()
        .iter()
        .filter(|fixture| fixture.kind != OverlayKind::Dialog)
    {
        assert_eq!(
            activity_at(&definition, &fixture.rows, fixture.columns),
            None,
            "{}",
            fixture.name
        );
    }
}

#[test]
fn a_dialog_opened_from_the_idle_editor_is_published_as_blocked_and_closes_to_idle() {
    let definition = installed_definition();
    let started = Instant::now();
    let mut detector = detector(&definition, started);
    let mut now = started;
    for (screen, expected) in [
        ("idle_after_turn.txt", AgentActivity::Idle),
        (
            "overlays/blocked_permission_midturn_w100.txt",
            AgentActivity::Blocked,
        ),
        ("idle_after_turn.txt", AgentActivity::Idle),
        (
            "overlays/blocked_project_trust_w100.txt",
            AgentActivity::Blocked,
        ),
        ("working.txt", AgentActivity::Working),
        (
            "overlays/blocked_login_api_key_w100.txt",
            AgentActivity::Blocked,
        ),
    ] {
        now += Duration::from_secs(1);
        let transitions = detector.feed(now, &screen_bytes(screen));
        assert_eq!(
            transitions
                .last()
                .map(|transition| (transition.activity, transition.source)),
            Some((expected, StateSource::Screen)),
            "{screen}"
        );
    }
}

sweep_shards!(
    OVERLAY_SHARDS,
    transcript_text_never_changes_an_overlay_of,
    SCREEN_SETS[0],
    transcript_text_never_changes_a_dialog_or_a_selector_part_0: 0,
    transcript_text_never_changes_a_dialog_or_a_selector_part_1: 1,
    transcript_text_never_changes_a_dialog_or_a_selector_part_2: 2,
    transcript_text_never_changes_a_dialog_or_a_selector_part_3: 3,
    transcript_text_never_changes_a_dialog_or_a_selector_part_4: 4,
    transcript_text_never_changes_a_dialog_or_a_selector_part_5: 5,
);

sweep_shards!(
    OVERLAY_PREVIOUS_SHARDS,
    transcript_text_never_changes_an_overlay_of,
    SCREEN_SETS[1],
    transcript_text_never_changes_an_overlay_of_the_previous_release_part_0: 0,
    transcript_text_never_changes_an_overlay_of_the_previous_release_part_1: 1,
    transcript_text_never_changes_an_overlay_of_the_previous_release_part_2: 2,
    transcript_text_never_changes_an_overlay_of_the_previous_release_part_3: 3,
    transcript_text_never_changes_an_overlay_of_the_previous_release_part_4: 4,
    transcript_text_never_changes_an_overlay_of_the_previous_release_part_5: 5,
);

/// The transcript sweep over the overlays of the set `set`, for the share
/// `sweep` selects.
fn transcript_text_never_changes_an_overlay_of(set: &str, sweep: &mut Sweep) {
    let definition = installed_definition();
    // Screens whose frame shows both borders; a taller overlay has no
    // transcript rows above it.
    let framed = |fixture: &&OverlayFixture| {
        fixture
            .rows
            .iter()
            .filter(|row| row.starts_with("\u{2500}\u{2500}"))
            .count()
            >= 2
    };
    for fixture in overlay_fixtures_of(set)
        .iter()
        .filter(|fixture| fixture.columns == 100)
        .filter(framed)
    {
        let (upper, _) = frame_borders(&fixture.rows);
        let mut hostile: Vec<String> = HOSTILE_TEXT.iter().map(|text| (*text).to_owned()).collect();
        hostile.extend(STATUS_LOOKALIKES.iter().map(|text| (*text).to_owned()));
        hostile.extend(forged_borders());
        hostile.extend(
            [
                "> quoted",
                " \u{2192} Yes",
                " \u{2191}\u{2193} navigate  enter select  escape/ctrl+c cancel",
            ]
            .map(str::to_owned),
        );
        let expected = sweep
            .classifies()
            .then(|| activity_at(&definition, &fixture.rows, fixture.columns));
        for row in 0..upper {
            for text in &hostile {
                if !sweep.takes() {
                    continue;
                }
                let mut changed = fixture.rows.clone();
                changed[row].clone_from(text);
                assert_eq!(
                    Some(activity_at(&definition, &changed, fixture.columns)),
                    expected,
                    "{} row {row} replaced by {text:?}",
                    fixture.name
                );
            }
        }
    }
}

/// The overlay shards cover every transcript row of every screen set.
#[test]
fn the_overlay_shards_cover_every_transcript_row_of_every_screen_set() {
    let every_shard: Vec<usize> = (0..SWEEP_SHARDS).collect();
    assert_eq!(
        OVERLAY_SHARDS.to_vec(),
        every_shard,
        "a test exists for every shard"
    );
    assert_eq!(
        OVERLAY_PREVIOUS_SHARDS.to_vec(),
        every_shard,
        "a test exists for every shard"
    );
    for set in SCREEN_SETS {
        let mut dry = Sweep::counting();
        transcript_text_never_changes_an_overlay_of(set, &mut dry);
        assert!(
            dry.visited > 2000 / SCREEN_SETS.len(),
            "the sweep covers every transcript row of {set:?}: {}",
            dry.visited
        );
        let shares: usize = (0..SWEEP_SHARDS)
            .map(|index| {
                let mut share = Sweep::shard(index, SWEEP_SHARDS);
                share.classify = false;
                transcript_text_never_changes_an_overlay_of(set, &mut share);
                share.taken
            })
            .sum();
        assert_eq!(
            shares, dry.visited,
            "the shards of {set:?} partition the sweep"
        );
    }
}

/// `rows` with the first draft line of its editor frame replaced by `text`.
fn with_draft(rows: &[String], text: &str) -> Vec<String> {
    let (upper, lower) = frame_borders(rows);
    assert!(upper + 1 < lower, "the draft has a line");
    let mut changed = rows.to_vec();
    text.clone_into(&mut changed[upper + 1]);
    changed
}

#[test]
fn a_draft_reads_idle_unless_it_reproduces_a_selector_list_or_a_dialog_hint() {
    let definition = installed_definition();
    let rows = screen_rows("idle_draft6.txt");
    // A quote, a lone cursor or a line that only mentions the markers is
    // draft text: Pi is idle.
    for text in [
        "> quoted reply",
        ">",
        "\u{2192} next",
        " \u{2192} Yes",
        "\u{203a} item",
        "see > below",
        "a \u{2192} b",
        "press enter to submit",
    ] {
        assert_eq!(
            activity_of(&definition, &with_draft(&rows, text)),
            Some(AgentActivity::Idle),
            "{text:?}"
        );
    }
    // A cursor row together with a row indented by two spaces is what a
    // selector list draws; such a draft withholds idle.
    let mut list = with_draft(&rows, "\u{2192} first");
    let (upper, _) = frame_borders(&list);
    list[upper + 2] = "  second".to_owned();
    assert_eq!(activity_of(&definition, &list), None);
    // A draft that reproduces a dialog's key hint reads as the dialog.
    assert_eq!(
        activity_of(
            &definition,
            &with_draft(&rows, " enter submit  escape/ctrl+c cancel")
        ),
        Some(AgentActivity::Blocked)
    );
}

#[test]
fn a_turn_that_ends_with_a_quoted_draft_is_published_idle() {
    let definition = installed_definition();
    let started = Instant::now();
    let mut detector = detector(&definition, started);
    let mut now = started;
    let quote = "> quoted reply";
    for (rows, expected) in [
        (
            with_draft(&screen_rows("idle_draft6.txt"), quote),
            AgentActivity::Idle,
        ),
        (
            with_draft(&screen_rows("working_draft6.txt"), quote),
            AgentActivity::Working,
        ),
        (
            with_draft(&screen_rows("idle_draft6.txt"), quote),
            AgentActivity::Idle,
        ),
    ] {
        now += Duration::from_secs(1);
        let mut bytes = b"\x1b[2J\x1b[H".to_vec();
        bytes.extend_from_slice(rows.join("\r\n").as_bytes());
        let transitions = detector.feed(now, &bytes);
        assert_eq!(
            transitions
                .last()
                .map(|transition| (transition.activity, transition.source)),
            Some((expected, StateSource::Screen)),
            "{rows:#?}"
        );
    }
}

#[test]
fn the_review_counterexamples_keep_their_classification() {
    let definition = installed_definition();
    // A literal status line in place of the first transcript reply.
    let mut rows = screen_rows("idle_draft6.txt");
    rows[3] =
        "\u{2500}\u{2500} \u{2807} Working \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}".to_owned();
    assert_eq!(activity_of(&definition, &rows), Some(AgentActivity::Idle));
    // A draft line that begins with a box-drawing dash.
    let mut rows = screen_rows("idle_draft6.txt");
    rows[15] = "\u{2500} example".to_owned();
    assert_eq!(activity_of(&definition, &rows), Some(AgentActivity::Idle));
    // The same draft line while Pi is busy.
    let mut rows = screen_rows("working_draft6.txt");
    rows[15] = "\u{2500} example".to_owned();
    assert_eq!(
        activity_of(&definition, &rows),
        Some(AgentActivity::Working)
    );
}

#[test]
fn an_editor_screen_without_its_footer_or_a_foreign_rule_pair_is_not_idle() {
    let definition = installed_definition();
    let started = Instant::now();
    let rule = "\u{2500}".repeat(40);
    for (name, screen) in [
        // The rules alone, no footer below the lower rule.
        ("no footer", format!("text\r\n{rule}\r\n\r\n{rule}")),
        // A rule pair followed by more output than a footer holds.
        (
            "output below",
            format!("{rule}\r\n\r\n{rule}\r\na\r\nb\r\nc\r\nd\r\ne"),
        ),
        // A lone rule has no editor frame.
        ("one rule", format!("text\r\n{rule}\r\nfooter")),
    ] {
        let mut detector = detector(&definition, started);
        let transitions = detector.feed(started, format!("\x1b[2J\x1b[H{screen}").as_bytes());
        assert!(
            transitions
                .iter()
                .all(|transition| transition.source != StateSource::Screen),
            "{name}: only the byte-activity fallback may speak: {transitions:?}"
        );
    }
}

#[test]
fn a_screen_without_pi_chrome_is_never_classified() {
    let definition = installed_definition();
    let started = Instant::now();
    let mut detector = detector(&definition, started);
    for screen in [
        &b"\x1b[2J\x1b[Huser@host:~$ ls\r\nCargo.toml  src\r\nuser@host:~$ "[..],
        // A rule of ordinary text-mode output that carries no editor frame.
        &b"\x1b[2J\x1b[H-----\r\nWorking directory clean\r\n"[..],
    ] {
        let transitions = detector.feed(started, screen);
        assert!(
            transitions
                .iter()
                .all(|transition| transition.source != StateSource::Screen),
            "only the byte-activity fallback may speak for a foreign screen: {transitions:?}"
        );
    }
}

fn process(comm: &str, cmdline: &[&str]) -> ProcessFact {
    ProcessFact {
        pid: 4242,
        pgid: 4242,
        ppid: 1,
        start_identity: StartIdentity::new(1),
        comm: comm.to_owned(),
        cmdline: cmdline
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
    }
}

#[test]
fn the_process_matchers_accept_only_the_observed_pi_process_forms() {
    let definition = installed_definition();
    let matchers = definition
        .manifest()
        .process_matchers()
        .expect("the manifest declares process matchers");

    // Steady state: Pi retitles itself, so both the kernel name and the argv
    // are `pi`, the argv padded with empty entries.
    let padded: Vec<&str> = std::iter::once("pi")
        .chain(std::iter::repeat_n("", 20))
        .collect();
    assert!(matchers.matches(&process("pi", &padded)));
    // The first moments: node running the installed bundle.
    for cli in [
        "/usr/lib/node_modules/pi/packages/coding-agent/dist/bundle/cli.js",
        "/opt/lib/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js",
    ] {
        assert!(
            matchers.matches(&process("node", &["node", cli, "--session-id", "x"])),
            "{cli}"
        );
    }

    for (comm, cmdline) in [
        ("node", vec!["node", "/work/app/dist/bundle/cli.js"]),
        ("node", vec!["node", "/work/server.js", "coding-agent"]),
        ("python3", vec!["python3", "pi.py"]),
        ("pipe", vec!["pipe"]),
        ("zsh", vec!["zsh", "-c", "pi"]),
    ] {
        assert!(
            !matchers.matches(&process(comm, &cmdline)),
            "{comm} {cmdline:?}"
        );
    }
}

/// Opt-in variable of the real-Pi tests.
const E2E_VARIABLE: &str = "POHUNEK_PI_E2E";

/// Optional variable naming an archive built by `cargo xtask package build`.
///
/// The real-Pi test installs that file and requires its digest to equal the
/// digest of the in-process build of the same directory.
const ARCHIVE_VARIABLE: &str = "POHUNEK_PI_PACKAGE_ARCHIVE";

/// Placeholder API key of the loopback provider; the stub never checks it.
const STUB_KEY: &str = "stub";

/// Name of the provider the Pi configuration points at the stub.
const STUB_PROVIDER: &str = "stub";

/// The prompt the test submits.
const PROMPT: &str = "say hi";

/// Looks `name` up on `PATH` the way the daemon resolves a program.
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Fails the test, naming the opt-in, unless a real `pi` is available.
///
/// The test is `#[ignore]`d so a run without Pi skips it with that reason; a
/// run that selects it (`--ignored`, as the `pi package` CI job does) must have
/// the opt-in variable and a `pi` on `PATH`, and fails loudly otherwise.
fn require_real_pi() {
    assert_eq!(
        std::env::var(E2E_VARIABLE).as_deref(),
        Ok("1"),
        "the real-Pi test needs {E2E_VARIABLE}=1 and the pinned `pi` on PATH"
    );
    assert!(
        find_on_path("pi").is_some(),
        "{E2E_VARIABLE}=1 but no `pi` executable is on PATH"
    );
}

/// The release the compatibility lock pins.
fn locked_release() -> String {
    let lock = read_lock();
    lock["upstream"]["release"]
        .as_str()
        .expect("lock release")
        .to_owned()
}

/// A real daemon with a hermetic Pi configuration pointing at a loopback
/// model stub.
struct Fixture {
    harness: Harness,
    stub: ModelStub,
    digest: PackageDigest,
    archive: PathBuf,
    sessions_dir: PathBuf,
    key: ed25519_dalek::SigningKey,
}

impl Fixture {
    async fn start() -> Self {
        let key = test_key();
        Self::over(
            Harness::start_with_trust(pi_catalog::trust(&key)).await,
            key,
        )
    }

    /// [`Self::start`] over a durable daemon, so a restart on the same root
    /// keeps the session records and adopts the workers still running.
    async fn start_durable() -> Self {
        let key = test_key();
        Self::over(
            Harness::start_durable_with_trust(pi_catalog::trust(&key)).await,
            key,
        )
    }

    /// Restarts the daemon on the same root. The installed package, the Pi
    /// configuration and the model stub stay; the new daemon reconciles the
    /// workers the previous one left running.
    async fn restart_daemon(self) -> Self {
        let Self {
            harness,
            stub,
            digest,
            archive,
            sessions_dir,
            key,
        } = self;
        Self {
            harness: harness.restart().await,
            stub,
            digest,
            archive,
            sessions_dir,
            key,
        }
    }

    /// A fixture over `harness`: a loopback model stub, the Pi configuration
    /// that points at it, and the package archive written to the root.
    fn over(harness: Harness, key: ed25519_dalek::SigningKey) -> Self {
        let stub = ModelStub::start();
        let agent_dir = harness.env.home().join(".pi/agent");
        fs::create_dir_all(&agent_dir).expect("create the Pi agent directory");
        fs::write(
            agent_dir.join("models.json"),
            serde_json::json!({
                "providers": {
                    STUB_PROVIDER: {
                        "baseUrl": stub.base_url(),
                        "api": "openai-completions",
                        "apiKey": STUB_KEY,
                        "models": [{ "id": model_stub::MODEL_ID }],
                    }
                }
            })
            .to_string(),
        )
        .expect("write models.json");
        fs::write(
            agent_dir.join("settings.json"),
            serde_json::json!({
                "defaultProvider": STUB_PROVIDER,
                "defaultModel": model_stub::MODEL_ID,
            })
            .to_string(),
        )
        .expect("write settings.json");

        let (bytes, digest) = built_archive();
        let archive = if let Some(path) = std::env::var_os(ARCHIVE_VARIABLE) {
            let path = PathBuf::from(path);
            let supplied = fs::read(&path).expect("read the supplied archive");
            let supplied_digest = read_archive(&supplied, &Limits::DEFAULT)
                .expect("the supplied archive reads")
                .digest()
                .clone();
            assert_eq!(
                supplied_digest, digest,
                "`cargo xtask package build` and the in-process build of {PACKAGE_DIR} differ"
            );
            path
        } else {
            let path = harness.env.root().join("pi.tar.zst");
            fs::write(&path, bytes).expect("write the archive");
            path
        };
        Self {
            sessions_dir: agent_dir.join("sessions"),
            harness,
            stub,
            digest,
            archive,
            key,
        }
    }

    /// Installs the package through a signed catalog, the way a host with the
    /// release's catalog trust anchor installs the official package.
    async fn install(&self) {
        pi_catalog::install(&self.harness, &self.archive, &self.digest, &self.key).await;
    }

    /// Writes the profile the sessions launch through: it pins the installed
    /// digest and keeps Pi off the network.
    fn write_profile(&self) {
        self.write_named_profile(PROFILE, "", "");
    }

    /// Writes profile `name` with extra top-level `args` and `[env]` lines.
    fn write_named_profile(&self, name: &str, args: &str, env: &str) {
        self.harness.profile(
            name,
            &format!(
                "base = \"pi\"\npackage = \"{PACKAGE_ID}\"\ndigest = \"{}\"\n{args}\n[env]\nPI_OFFLINE = \"1\"\nPI_SKIP_VERSION_CHECK = \"1\"\nPI_TELEMETRY = \"0\"\n{env}",
                self.digest
            ),
        );
    }

    /// Writes the profile [`GATED_PROFILE`]: the real `pi` behind a wrapper
    /// that holds Pi's start until the returned FIFO is written, so a client
    /// can attach before Pi prints anything. `pi --version` is not held.
    fn write_gated_profile(&self) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let real = find_on_path("pi").expect("a `pi` on PATH");
        let gate = self.harness.env.root().join("pi-gate");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&gate)
                .status()
                .expect("run mkfifo")
                .success(),
            "create the gate FIFO"
        );
        let wrapper = self.harness.env.root().join("gated-pi");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n[ \"$1\" = --version ] || read -r _ < \"{}\"\nexec \"{}\" \"$@\"\n",
                gate.display(),
                real.display()
            ),
        )
        .expect("write the gating wrapper");
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))
            .expect("make the wrapper executable");
        self.write_named_profile(
            GATED_PROFILE,
            &format!("program = \"{}\"\n", wrapper.display()),
            "",
        );
        gate
    }

    /// Launches a session of [`GATED_PROFILE`]; Pi starts once `gate` is
    /// released.
    async fn new_gated_session(&self, name: &str) -> String {
        let cwd = self.harness.env.cwd().to_path_buf();
        let (code, launched) = self.launch(GATED_PROFILE, name, &cwd).await;
        assert_eq!(code, 0, "{launched}");
        launched["ok"]["id"]
            .as_str()
            .expect("session id")
            .to_owned()
    }

    async fn new_session(&self, name: &str) -> Value {
        let cwd = self.harness.env.cwd().to_path_buf();
        let (code, launched) = self.launch(PROFILE, name, &cwd).await;
        assert_eq!(code, 0, "{launched}");
        launched["ok"].clone()
    }

    /// Runs `session new` of `profile` in `cwd` and returns its exit code and
    /// JSON document.
    async fn launch(&self, profile: &str, name: &str, cwd: &Path) -> (i32, Value) {
        self.harness
            .json(&[
                "session",
                "new",
                "--agent",
                profile,
                "--cwd",
                path_str(cwd),
                "--name",
                name,
            ])
            .await
    }

    /// Waits until the session's detected activity is `activity` and returns
    /// the session record that matched.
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
                    "8000",
                ])
                .await;
            assert_eq!(code, 0, "{waited}");
            (waited["ok"]["reason"] == "activity_matched").then(|| waited["ok"]["session"].clone())
        })
        .await
    }

    /// The visible terminal lines of the session.
    async fn screen(&self, id: &str) -> Vec<String> {
        let (code, screen) = self.harness.json(&["session", "screen", id]).await;
        assert_eq!(code, 0, "{screen}");
        screen["ok"]["visible_lines"]
            .as_array()
            .expect("visible lines")
            .iter()
            .map(|line| line.as_str().expect("line").trim_end().to_owned())
            .collect()
    }

    /// Waits until the visible screen holds a line containing `needle`.
    async fn wait_screen_line(&self, id: &str, needle: &str) -> Vec<String> {
        wait_until(&format!("a screen line containing {needle:?}"), || async {
            let lines = self.screen(id).await;
            lines
                .iter()
                .any(|line| line.contains(needle))
                .then_some(lines)
        })
        .await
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

    /// The worker's log events for session `id`, oldest first.
    fn worker_events(&self, id: &str) -> Vec<Value> {
        let path = self
            .harness
            .env
            .root()
            .join(WORKER_LOG_DIR)
            .join(format!("pohunek-session-{id}.jsonl"));
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .map(|event| event["fields"].clone())
            .collect()
    }

    /// Every `*.jsonl` file below the Pi sessions directory.
    fn session_files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let Ok(projects) = fs::read_dir(&self.sessions_dir) else {
            return files;
        };
        for project in projects {
            let project = project.expect("project entry").path();
            for entry in fs::read_dir(&project).expect("read a project directory") {
                let path = entry.expect("session entry").path();
                if path
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")
                {
                    files.push(path);
                }
            }
        }
        files.sort();
        files
    }

    /// The session file whose name ends with `_<reference>.jsonl`.
    fn session_file(&self, reference: &str) -> Option<PathBuf> {
        let suffix = format!("_{reference}.jsonl");
        self.session_files().into_iter().find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&suffix))
        })
    }
}

/// The first JSON line of a Pi session file.
fn session_header(path: &Path) -> Value {
    let text = fs::read_to_string(path).expect("read the session file");
    let line = text.lines().next().expect("a header line");
    serde_json::from_str(line).expect("the header is JSON")
}

/// The probe ran the real `pi --version` and the daemon accepts the release.
async fn check_inventory(fixture: &Fixture) {
    let (code, host) = fixture.harness.json(&["host", "inspect", "local"]).await;
    assert_eq!(code, 0, "{host}");
    let pi = host["ok"]["runtimes"]
        .as_array()
        .expect("runtimes")
        .iter()
        .find(|runtime| runtime["agent"] == "pi")
        .expect("the package serves the pi runtime")
        .clone();
    assert_eq!(pi["available"], true, "{pi}");
    assert_eq!(pi["supported"], true, "{pi}");
    assert_eq!(
        pi["version"],
        locked_release(),
        "the real Pi is the locked release"
    );
}

/// Launches through the installed package, detects idle, submits a prompt,
/// detects working while the stub holds the reply, and returns the session id,
/// its assigned reference and the session file Pi wrote.
async fn launch_and_converse(fixture: &Fixture) -> (String, String, PathBuf) {
    let harness = &fixture.harness;
    let launched = fixture.new_session("e2e").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    assert_eq!(launched["agent_base"], "pi");
    assert_eq!(launched["capabilities"]["resume"], true);
    assert_eq!(launched["capabilities"]["fork"], false);
    let reference = launched["native_session_id"]
        .as_str()
        .expect("the daemon assigned a native reference")
        .to_owned();

    // Detection: Pi's program-status record when the release reports one, else
    // the idle editor rule of the real screen.
    let idle = fixture.wait_activity(&id, "idle").await;
    assert_eq!(idle["state_source"], recorded_source(), "{idle}");
    // The pohunek name reached Pi as `--name e2e`: its footer shows it.
    fixture.wait_screen_line(&id, "\u{2022} e2e").await;
    assert_eq!(fixture.stub.started(), 0, "no model request yet");

    // Input: bracketed paste then a separate submit; the stub holds the reply
    // so the working rule is on screen.
    let (code, sent) = harness.json(&["session", "input", &id, PROMPT]).await;
    assert_eq!(code, 0, "{sent}");
    let working = fixture.wait_activity(&id, "working").await;
    assert_eq!(working["state_source"], recorded_source(), "{working}");
    let lines = fixture.screen(&id).await;
    assert!(
        lines.iter().any(|line| line.contains("Working")),
        "the working rule is on screen: {lines:#?}"
    );
    assert_eq!(fixture.stub.started(), 1, "one model request");
    fixture.stub.open_gate();
    fixture.wait_activity(&id, "idle").await;
    fixture
        .wait_screen_line(
            &id,
            &format!("{}{}", model_stub::FIRST_CHUNK, model_stub::SECOND_CHUNK),
        )
        .await;

    // The session file Pi wrote carries the reference the daemon assigned.
    let file = fixture
        .session_file(&reference)
        .expect("Pi wrote <timestamp>_<reference>.jsonl below its sessions directory");
    let header = session_header(&file);
    assert_eq!(header["type"], "session");
    assert_eq!(header["id"], reference.as_str());
    assert_eq!(
        header["cwd"],
        harness.env.cwd().to_str().expect("utf-8 cwd"),
        "Pi names the project directory after the launch cwd"
    );

    // The pin keeps the package installed while the session exists.
    let (code, refused) = harness
        .json(&["plugin", "uninstall", PACKAGE_ID, "--yes"])
        .await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(refused["err"]["code"], "package_referenced");
    (id, reference, file)
}

/// Stops the session and resumes it: the conversation comes back from Pi's
/// session file without a new model request.
async fn check_resume(fixture: &Fixture, id: &str) {
    fixture.stop(id).await;
    let (code, resumed) = fixture.harness.json(&["session", "resume", id]).await;
    assert_eq!(code, 0, "{resumed}");
    fixture.wait_activity(id, "idle").await;
    let restored = fixture.wait_screen_line(id, PROMPT).await;
    assert!(
        restored
            .iter()
            .any(|line| line.contains(model_stub::FIRST_CHUNK)),
        "the earlier turn is on screen after resume: {restored:#?}"
    );
    assert_eq!(fixture.stub.started(), 1, "resume makes no model request");
}

/// Sends `/reload` and proves the extension reports again from the new
/// runtime: the user extension sees `session_start reload`, a second identity
/// report is accepted, and the session keeps the same active agent, process,
/// reported conversation id and native id even when the old runtime sends no
/// release.
async fn check_reload(fixture: &Fixture, id: &str, reference: &str, marker: &Path) {
    let (code, sent) = fixture
        .harness
        .json(&["session", "input", id, "/reload"])
        .await;
    assert_eq!(code, 0, "{sent}");
    wait_until(
        "the injected extension to re-report after reload",
        || async {
            (fixture
                .worker_events(id)
                .iter()
                .filter(|event| {
                    event["identity.operation"] == "identity_report"
                        && event["identity.accepted"] == true
                })
                .count()
                >= 2)
                .then_some(())
        },
    )
    .await;
    // Pi's own extension runtime delivers `session_start reload` to the user
    // extension after the injected extension has already reported, so wait for
    // the line instead of racing it with a single read.
    wait_until("the user extension to see the reload startup", || async {
        fs::read_to_string(marker)
            .is_ok_and(|text| text.contains("session_start reload"))
            .then_some(())
    })
    .await;
    let events = fs::read_to_string(marker).expect("the user extension wrote its events");
    assert!(
        events.contains("session_start reload"),
        "the user extension saw the reload startup: {events}"
    );
    let (code, reloaded) = fixture.harness.json(&["session", "inspect", id]).await;
    assert_eq!(code, 0, "{reloaded}");
    assert_eq!(
        reloaded["ok"]["active_agent"], "pi",
        "the reloaded extension kept the active agent: {reloaded}"
    );
    assert_eq!(
        reloaded["ok"]["active_agent_pid"], reloaded["ok"]["pid"],
        "the active agent is still the launched Pi process: {reloaded}"
    );
    assert_eq!(
        reloaded["ok"]["active_agent_session_id"], reference,
        "the reloaded extension kept the reported conversation: {reloaded}"
    );
    assert_eq!(
        reloaded["ok"]["native_session_id"], reference,
        "the identity survives a reload: {reloaded}"
    );
}

/// Every file and directory below `agent_dir` except Pi's own `sessions`
/// subtree, with each file's bytes.
fn agent_tree_without_sessions(
    agent_dir: &Path,
) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut tree = std::collections::BTreeMap::new();
    let mut pending = vec![agent_dir.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).expect("read a directory of the agent tree") {
            let path = entry.expect("a directory entry").path();
            let relative = path
                .strip_prefix(agent_dir)
                .expect("an entry below the agent directory")
                .to_path_buf();
            if relative.starts_with("sessions") {
                continue;
            }
            if fs::symlink_metadata(&path).expect("metadata").is_dir() {
                tree.insert(relative, None);
                pending.push(path);
            } else {
                tree.insert(relative, Some(fs::read(&path).expect("read a file")));
            }
        }
    }
    tree
}

/// A user extension writes one line per event it observed, outside the agent
/// directory, so coexistence is visible after Pi exits.
fn write_user_marker_extension(fixture: &Fixture, marker: &Path) -> PathBuf {
    let extensions = fixture.harness.env.home().join(".pi/agent/extensions");
    fs::create_dir_all(&extensions).expect("create the extensions directory");
    let path = extensions.join("user-marker.js");
    fs::write(
        &path,
        format!(
            "import {{ appendFileSync }} from \"node:fs\";\n\
             const marker = {marker};\n\
             export default function (pi) {{\n\
               pi.on(\"session_start\", (event) => appendFileSync(marker, `session_start ${{event.reason}}\\n`));\n\
               pi.on(\"input\", (event) => appendFileSync(marker, `input ${{event.source}}\\n`));\n\
             }}\n",
            marker = serde_json::to_string(marker.to_str().expect("UTF-8 marker path"))
                .expect("quote the marker path"),
        ),
    )
    .expect("write the user extension");
    path
}

/// Seeds the files a Pi first run creates in its config home, so the tree
/// comparison after a session sees only writes of the launch or of the
/// extensions. `lastChangelogVersion` is the locked release, which Pi would
/// otherwise add to `settings.json` on its first start.
fn seed_initialized_pi_home(fixture: &Fixture) {
    let agent_dir = fixture.harness.env.home().join(".pi/agent");
    let settings_path = agent_dir.join("settings.json");
    let mut settings: Value =
        serde_json::from_slice(&fs::read(&settings_path).expect("read the fixture settings.json"))
            .expect("the fixture settings.json is JSON");
    settings["lastChangelogVersion"] = Value::String(locked_release());
    fs::write(
        &settings_path,
        serde_json::to_vec_pretty(&settings).expect("settings JSON"),
    )
    .expect("write the initialized settings.json");
    for name in ["auth.json", "models-store.json"] {
        fs::write(agent_dir.join(name), "{}").expect("write a first-run Pi file");
    }
}

/// A real Pi loads the user's own extension beside the injected one: the user
/// marker sees `session_start`, the typed prompt and a `/reload`, the session
/// reports the assigned native id and prompt acceptance, its identity survives
/// the reload, its activity stays `working`, `idle` and `blocked` with the
/// injected extension loaded, and the agent directory outside `sessions/` is
/// byte-identical afterwards.
///
/// Needs a `pi` on `PATH` and `POHUNEK_PI_E2E=1`; the model is a loopback
/// stub.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn a_real_pi_loads_the_user_extension_beside_the_injected_one() {
    require_real_pi();
    let fixture = Fixture::start().await;
    fixture.install().await;
    fixture.write_profile();

    let agent_dir = fixture.harness.env.home().join(".pi/agent");
    let marker = fixture.harness.env.root().join("user-extension-events");
    let user_extension = write_user_marker_extension(&fixture, &marker);
    assert!(user_extension.is_file(), "the user extension is discovered");
    let dialog_marker = fixture.harness.env.root().join("approved");
    write_confirm_extension(&fixture, &dialog_marker);
    seed_initialized_pi_home(&fixture);
    let before = agent_tree_without_sessions(&agent_dir);

    let launched = fixture.new_session("coexist").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    let reference = launched["native_session_id"]
        .as_str()
        .expect("the daemon assigned a native reference")
        .to_owned();
    fixture.wait_activity(&id, "idle").await;
    wait_until("the user extension to see session_start", || async {
        fs::read_to_string(&marker)
            .is_ok_and(|text| text.contains("session_start startup"))
            .then_some(())
    })
    .await;

    let (code, sent) = fixture
        .harness
        .json(&[
            "session",
            "input",
            &id,
            PROMPT,
            "--until",
            "working",
            "--timeout",
            "8000",
        ])
        .await;
    assert_eq!(code, 0, "{sent}");
    assert_eq!(
        sent["ok"]["submitted"], true,
        "the prompt was submitted: {sent}"
    );
    wait_until(
        "the injected extension to record prompt acceptance",
        || async {
            (fixture
                .worker_events(&id)
                .iter()
                .filter(|event| event["prompt.outcome"] == "applied")
                .count()
                >= 1)
                .then_some(())
        },
    )
    .await;
    wait_until("the user extension to see the typed prompt", || async {
        fs::read_to_string(&marker)
            .is_ok_and(|text| text.contains("input interactive"))
            .then_some(())
    })
    .await;

    fixture.wait_activity(&id, "working").await;
    fixture.stub.open_gate();
    fixture.wait_activity(&id, "idle").await;
    let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
    assert_eq!(code, 0, "{inspected}");
    assert_eq!(
        inspected["ok"]["native_session_id"],
        reference.as_str(),
        "the reported identity is the assigned id: {inspected}"
    );

    // `/reload` starts the extension runtime again (`session_start reload`).
    // The replacement's report must be accepted even when the old runtime sends
    // no release, and a late release must not clear it; `process.hrtime`
    // supplies the order across runtimes.
    check_reload(&fixture, &id, &reference, &marker).await;

    let (code, sent) = fixture
        .harness
        .json(&["session", "input", &id, &format!("/{CONFIRM_COMMAND}")])
        .await;
    assert_eq!(code, 0, "{sent}");
    let blocked = fixture.wait_activity(&id, "blocked").await;
    assert!(
        ["screen", "osc_progress"].contains(&blocked["state_source"].as_str().unwrap_or("")),
        "{blocked}"
    );
    assert!(!activity_matches(&fixture, &id, "idle").await);

    fixture.stop(&id).await;
    assert_eq!(
        agent_tree_without_sessions(&agent_dir),
        before,
        "the launch and the extension write nothing in the Pi config home"
    );
    assert!(!dialog_marker.exists(), "no dialog was answered");
    fixture.harness.stop().await;
}

/// Drives a real `pi` through the installed package: launch, detect, input,
/// stop, resume and the existence check against Pi's own session files.
///
/// Needs a `pi` on `PATH` and `POHUNEK_PI_E2E=1`; the model is a loopback
/// stub, so no provider, credential or network is involved.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn a_real_pi_session_launches_is_detected_and_resumes() {
    require_real_pi();
    let fixture = Fixture::start().await;
    fixture.install().await;
    fixture.write_profile();

    check_inventory(&fixture).await;
    let (id, _reference, file) = launch_and_converse(&fixture).await;
    check_resume(&fixture, &id).await;

    // The existence check follows Pi's files: without the session file the
    // daemon refuses before launching anything.
    fixture.stop(&id).await;
    fs::remove_file(&file).expect("remove the session file");
    let (code, refused) = fixture.harness.json(&["session", "resume", &id]).await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "agent_native_reference_missing",
        "{refused}"
    );

    fixture.harness.stop().await;
}

/// Pi has no credential for any provider but the loopback stub: the throwaway
/// HOME holds no `auth.json`, its `models.json` names only the stub on
/// loopback, and no variable of the environment the daemon hands its children
/// has a credential-like name.
fn check_only_the_stub_is_configured(fixture: &Fixture) {
    assert!(
        !fixture
            .harness
            .env
            .home()
            .join(".pi/agent/auth.json")
            .exists(),
        "no stored provider credential"
    );
    let models = fs::read_to_string(fixture.harness.env.home().join(".pi/agent/models.json"))
        .expect("read models.json");
    let models: Value = serde_json::from_str(&models).expect("models.json is JSON");
    let providers = models["providers"].as_object().expect("providers");
    assert_eq!(
        providers.keys().collect::<Vec<_>>(),
        [STUB_PROVIDER],
        "the stub is the only configured provider"
    );
    let base_url = providers[STUB_PROVIDER]["baseUrl"]
        .as_str()
        .expect("stub base url");
    assert!(
        base_url.starts_with("http://127.0.0.1:"),
        "the stub endpoint is loopback: {base_url}"
    );
    let credential_variables: Vec<String> = fixture
        .harness
        .env
        .command("env")
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .expect("list the child environment")
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name.to_owned()))
        .filter(|name| {
            let upper = name.to_ascii_uppercase();
            ["API_KEY", "TOKEN", "SECRET", "CREDENTIAL"]
                .iter()
                .any(|word| upper.contains(word))
        })
        .collect();
    assert!(
        credential_variables.is_empty(),
        "a child of the test environment sees credential variables: {credential_variables:?}"
    );
}

/// The worker instance and runtime generation `session inspect` reports for
/// the live runtime of `id`.
async fn runtime_identity(fixture: &Fixture, id: &str) -> (String, String) {
    let (code, inspected) = fixture.harness.json(&["session", "inspect", id]).await;
    assert_eq!(code, 0, "{inspected}");
    let runtime = &inspected["ok"]["runtime"];
    (
        scalar(&runtime["worker_instance_id"]),
        scalar(&runtime["runtime_generation"]),
    )
}

/// A host with the locked Pi launches a session and resumes it after the
/// daemon restarted: once with the worker still running (the new daemon adopts
/// the same worker instance and generation) and once after the session stopped
/// (the new daemon resumes it from Pi's session file in a new worker). Only the
/// first turn reaches a model, and that model is the loopback stub; adoption
/// and resume send none.
///
/// A restart is `Harness::restart`, not the exit of a `pohunekd` process: the
/// server, the session registry and the event log are rebuilt, and the new
/// registry reconciles the durable store against the worker sockets, the worker
/// journals and the supervisor jobs. The launcher of the first daemon is
/// carried over as the stand-in for the service manager that outlives a daemon,
/// so native job inspection is not exercised.
///
/// Needs a `pi` on `PATH` and `POHUNEK_PI_E2E=1`.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn a_real_pi_session_resumes_after_a_daemon_restart() {
    require_real_pi();
    let fixture = Fixture::start_durable().await;
    fixture.install().await;
    fixture.write_profile();
    check_only_the_stub_is_configured(&fixture);

    check_inventory(&fixture).await;
    let (id, reference, file) = launch_and_converse(&fixture).await;
    assert_eq!(
        fixture.stub.started(),
        1,
        "the first turn is the only request"
    );

    // The daemon restarts while Pi runs: the new daemon adopts the session.
    let before = runtime_identity(&fixture, &id).await;
    let fixture = fixture.restart_daemon().await;
    let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
    assert_eq!(code, 0, "{inspected}");
    assert_eq!(inspected["ok"]["runtime"]["state"], "live", "{inspected}");
    assert_eq!(
        runtime_identity(&fixture, &id).await,
        before,
        "the new daemon adopted the surviving worker instead of launching another"
    );
    assert_eq!(inspected["ok"]["native_session_id"], reference.as_str());
    fixture.wait_activity(&id, "idle").await;
    let adopted = fixture.wait_screen_line(&id, PROMPT).await;
    assert!(
        adopted
            .iter()
            .any(|line| line.contains(model_stub::FIRST_CHUNK)),
        "the earlier turn is on screen after adoption: {adopted:#?}"
    );
    assert_eq!(fixture.stub.started(), 1, "adoption makes no model request");

    // The session stops, the daemon restarts again, and the new daemon
    // resumes the conversation from Pi's session file.
    fixture.stop(&id).await;
    let fixture = fixture.restart_daemon().await;
    assert!(file.is_file(), "Pi's session file outlives the restarts");
    let (code, resumed) = fixture.harness.json(&["session", "resume", &id]).await;
    assert_eq!(code, 0, "{resumed}");
    fixture.wait_activity(&id, "idle").await;
    assert_ne!(
        runtime_identity(&fixture, &id).await,
        before,
        "the resume launched a new worker, so the identity check tells it from adoption"
    );
    let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
    assert_eq!(code, 0, "{inspected}");
    assert_eq!(
        inspected["ok"]["native_session_id"],
        reference.as_str(),
        "the resume keeps the conversation's reference"
    );
    let restored = fixture.wait_screen_line(&id, PROMPT).await;
    assert!(
        restored
            .iter()
            .any(|line| line.contains(model_stub::FIRST_CHUNK)),
        "the earlier turn is on screen after the resume: {restored:#?}"
    );
    assert_eq!(
        fixture.stub.started(),
        1,
        "resume after a restart makes no model request"
    );

    fixture.stop(&id).await;
    fixture.harness.stop().await;
}

/// Pi's idle editor frame is its input readiness, so a launch with initial
/// input waits for the real editor and the prompt reaches the model once.
/// Pi fires `input` for that positional prompt, so the first prompt carries
/// its acceptance mark too.
///
/// Needs a `pi` on `PATH` and `POHUNEK_PI_E2E=1`; the model is a loopback
/// stub.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn a_real_pi_launch_submits_its_initial_input_once_the_editor_shows() {
    require_real_pi();
    let fixture = Fixture::start().await;
    fixture.install().await;
    fixture.write_profile();
    fixture.stub.open_gate();

    let marker = fixture.harness.env.root().join("initial-input-events");
    write_user_marker_extension(&fixture, &marker);

    let cwd = fixture.harness.env.cwd().to_path_buf();
    let (code, launched) = fixture
        .harness
        .json(&[
            "session",
            "new",
            "--agent",
            PROFILE,
            "--cwd",
            path_str(&cwd),
            "--name",
            "initial-input",
            "--input",
            PROMPT,
        ])
        .await;
    assert_eq!(code, 0, "{launched}");
    let id = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    fixture
        .wait_screen_line(
            &id,
            &format!("{}{}", model_stub::FIRST_CHUNK, model_stub::SECOND_CHUNK),
        )
        .await;
    assert_eq!(fixture.stub.started(), 1, "one model request");
    assert_eq!(
        fixture.stub.bodies_containing(PROMPT).len(),
        1,
        "the model request carries the initial input"
    );
    let events = fs::read_to_string(&marker).expect("the user extension wrote its events");
    assert!(
        events.contains("session_start startup"),
        "the user extension loaded: {events}"
    );
    assert!(
        events.contains("input interactive"),
        "Pi fires input for its positional prompt: {events}"
    );
    assert!(
        fixture
            .worker_events(&id)
            .iter()
            .any(|event| event["prompt.outcome"] == "applied"),
        "the first prompt is reported as accepted"
    );

    fixture.stop(&id).await;
    fixture.harness.stop().await;
}

/// A Pi session that never reached its first model reply has no session file,
/// so recovery refuses instead of relaunching an empty conversation.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn a_real_pi_session_without_a_turn_has_nothing_to_resume() {
    require_real_pi();
    let fixture = Fixture::start().await;
    fixture.install().await;
    fixture.write_profile();

    let launched = fixture.new_session("unprompted").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    let reference = launched["native_session_id"]
        .as_str()
        .expect("native reference")
        .to_owned();
    fixture.wait_activity(&id, "idle").await;
    assert!(
        fixture.session_file(&reference).is_none(),
        "Pi writes no session file before the first reply"
    );

    fixture.stop(&id).await;
    let (code, refused) = fixture.harness.json(&["session", "resume", &id]).await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "agent_native_reference_missing",
        "{refused}"
    );
    fixture.harness.stop().await;
}

/// Name of the extension command that opens a confirm dialog.
const CONFIRM_COMMAND: &str = "pohunek-confirm";

/// Writes an agent-directory extension whose command opens a confirm dialog
/// and writes `marker` only when the dialog is answered Yes.
fn write_confirm_extension(fixture: &Fixture, marker: &Path) {
    let extensions = fixture.harness.env.home().join(".pi/agent/extensions");
    fs::create_dir_all(&extensions).expect("create the extensions directory");
    fs::write(
        extensions.join("confirm.ts"),
        format!(
            "import {{ writeFileSync }} from \"node:fs\";\n\
             export default function (pi) {{\n\
               pi.registerCommand({CONFIRM_COMMAND:?}, {{\n\
                 description: \"Ask before writing the marker\",\n\
                 handler: async (_args, ctx) => {{\n\
                   if (await ctx.ui.confirm(\"Allow tool call?\", \"bash: touch marker\")) {{\n\
                     writeFileSync({marker:?}, \"approved\\n\");\n\
                   }}\n\
                 }},\n\
               }});\n\
             }}\n",
            marker = marker.to_str().expect("UTF-8 marker path"),
        ),
    )
    .expect("write the confirm extension");
}

/// Asks once, for `activity`, and returns whether it matched within the wait.
async fn activity_matches(fixture: &Fixture, id: &str, activity: &str) -> bool {
    let (code, waited) = fixture
        .harness
        .json(&[
            "session",
            "wait",
            id,
            "--activity",
            activity,
            "--timeout-ms",
            "3000",
        ])
        .await;
    assert_eq!(code, 0, "{waited}");
    waited["ok"]["reason"] == "activity_matched"
}

/// A dialog of a real Pi extension waits for the owner: the session reads
/// `blocked` from the screen (and never `idle`) until the editor returns, and
/// a project with its own extensions reads `blocked` at startup while Pi asks
/// whether to trust it. Neither prompt is answered, so neither marker exists.
///
/// Needs a `pi` on `PATH` and `POHUNEK_PI_E2E=1`; no model is involved.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn a_real_pi_dialog_or_trust_prompt_reads_blocked_never_idle() {
    require_real_pi();
    let fixture = Fixture::start().await;
    fixture.install().await;
    fixture.write_profile();
    let marker = fixture.harness.env.root().join("approved");
    write_confirm_extension(&fixture, &marker);

    let launched = fixture.new_session("dialog").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    fixture.wait_activity(&id, "idle").await;
    let (code, sent) = fixture
        .harness
        .json(&["session", "input", &id, &format!("/{CONFIRM_COMMAND}")])
        .await;
    assert_eq!(code, 0, "{sent}");
    let blocked = fixture.wait_activity(&id, "blocked").await;
    // Pi writes the blocked record before it draws the dialog, so the first
    // match may carry either source.
    assert!(
        ["screen", "osc_progress"].contains(&blocked["state_source"].as_str().unwrap_or("")),
        "{blocked}"
    );
    let lines = fixture.wait_screen_line(&id, "Allow tool call?").await;
    assert!(
        !activity_matches(&fixture, &id, "idle").await,
        "the open dialog is never idle: {lines:#?}"
    );
    fixture.stop(&id).await;

    // A project with its own extension makes Pi ask for trust before it
    // starts; the extension would write the marker when it loads.
    let project = fixture.harness.env.root().join("project");
    fs::create_dir_all(project.join(".pi/extensions")).expect("create the project extensions");
    fs::write(
        project.join(".pi/extensions/project.ts"),
        format!(
            "import {{ writeFileSync }} from \"node:fs\";\n\
             writeFileSync({marker:?}, \"loaded\\n\");\n\
             export default function () {{}}\n",
            marker = marker.to_str().expect("UTF-8 marker path"),
        ),
    )
    .expect("write the project extension");
    let (code, launched) = fixture.launch(PROFILE, "trust", &project).await;
    assert_eq!(code, 0, "{launched}");
    let trust = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let blocked = fixture.wait_activity(&trust, "blocked").await;
    assert_eq!(blocked["state_source"], "screen", "{blocked}");
    fixture
        .wait_screen_line(&trust, "Trust project folder?")
        .await;
    assert!(!activity_matches(&fixture, &trust, "idle").await);
    fixture.stop(&trust).await;

    assert!(!marker.exists(), "no prompt was answered");
    fixture.harness.stop().await;
}

/// A Pi told to keep its sessions in `PI_CODING_AGENT_SESSION_DIR` writes
/// them directly in that directory, and the existence check follows it, so the
/// session resumes from there.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn a_real_pi_session_in_the_session_dir_variable_resumes() {
    require_real_pi();
    let fixture = Fixture::start().await;
    fixture.install().await;
    let store = fixture.harness.env.root().join("pi-sessions");
    fs::create_dir_all(&store).expect("create the session directory");
    fixture.write_named_profile(
        PROFILE,
        "",
        &format!(
            "PI_CODING_AGENT_SESSION_DIR = \"{}\"\n",
            store.to_str().expect("UTF-8 path")
        ),
    );

    let launched = fixture.new_session("session-dir").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    let reference = launched["native_session_id"]
        .as_str()
        .expect("assigned reference")
        .to_owned();
    fixture.wait_activity(&id, "idle").await;
    let (code, sent) = fixture
        .harness
        .json(&["session", "input", &id, PROMPT])
        .await;
    assert_eq!(code, 0, "{sent}");
    fixture.wait_activity(&id, "working").await;
    fixture.stub.open_gate();
    fixture.wait_activity(&id, "idle").await;
    fixture
        .wait_screen_line(
            &id,
            &format!("{}{}", model_stub::FIRST_CHUNK, model_stub::SECOND_CHUNK),
        )
        .await;
    let suffix = format!("_{reference}.jsonl");
    let written: Vec<PathBuf> = fs::read_dir(&store)
        .expect("read the session directory")
        .map(|entry| entry.expect("entry").path())
        .collect();
    assert!(
        written.iter().any(|path| path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(&suffix))),
        "Pi wrote the session directly in the variable's directory: {written:?}"
    );
    assert!(
        fixture.session_files().is_empty(),
        "nothing in the agent directory's store"
    );

    check_resume(&fixture, &id).await;
    fixture.stop(&id).await;
    fixture.harness.stop().await;
}

/// A launch whose Pi would keep its sessions where the existence check cannot
/// follow (a `sessionDir` setting, the `--session-dir` flag) is refused before
/// Pi starts, with the variable that resolves it; the variable wins over the
/// setting, so setting it launches.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn a_real_pi_with_its_sessions_elsewhere_is_refused_at_launch() {
    require_real_pi();
    let fixture = Fixture::start().await;
    fixture.install().await;
    let store = fixture.harness.env.root().join("pi-sessions");
    fs::create_dir_all(&store).expect("create the session directory");
    let store_path = store.to_str().expect("UTF-8 path");
    let settings = fixture.harness.env.home().join(".pi/agent/settings.json");
    let mut configured: Value =
        serde_json::from_str(&fs::read_to_string(&settings).expect("read settings"))
            .expect("settings JSON");
    configured["sessionDir"] = Value::String(store_path.to_owned());
    fs::write(&settings, configured.to_string()).expect("write settings");
    fixture.write_profile();
    fixture.write_named_profile(
        "pi-flag",
        &format!("args = [\"--session-dir\", \"{store_path}\"]\n"),
        "",
    );
    fixture.write_named_profile(
        "pi-variable",
        "",
        &format!("PI_CODING_AGENT_SESSION_DIR = \"{store_path}\"\n"),
    );
    let cwd = fixture.harness.env.cwd().to_path_buf();

    for (profile, case) in [
        (PROFILE, "sessionDir setting"),
        ("pi-flag", "--session-dir"),
    ] {
        let (code, refused) = fixture.launch(profile, "refused", &cwd).await;
        assert_eq!(code, 1, "{case}: {refused}");
        assert_eq!(
            refused["err"]["code"], "agent_native_store_relocated",
            "{case}: {refused}"
        );
        assert!(
            refused["err"]["recover"]
                .as_str()
                .is_some_and(|hint| hint.contains("PI_CODING_AGENT_SESSION_DIR")),
            "{case}: {refused}"
        );
    }
    let (code, listed) = fixture.harness.json(&["session", "list"]).await;
    assert_eq!(code, 0, "{listed}");
    assert_eq!(
        listed["ok"].as_array().map(Vec::len),
        Some(0),
        "a refused launch leaves no session: {listed}"
    );

    let (code, launched) = fixture.launch("pi-variable", "variable", &cwd).await;
    assert_eq!(code, 0, "{launched}");
    let id = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    fixture.wait_activity(&id, "idle").await;
    fixture.stop(&id).await;
    fixture.harness.stop().await;
}

/// First release of Pi that reports its state as OSC 7501 program status.
const PROGRAM_STATUS_RELEASE: (u64, u64) = (1, 1);

/// Directory of the program-status sequence goldens, relative to the workspace
/// root.
const SEQUENCE_DIR: &str = "compat/pi/screens/sequences";

/// Set to rewrite the sequence goldens from the run instead of comparing.
const UPDATE_GOLDENS_VARIABLE: &str = "POHUNEK_PI_UPDATE_GOLDENS";

/// Whether the `pi` on `PATH` reports program status; an earlier release is
/// classified from the screen alone.
fn pi_reports_program_status() -> bool {
    let pi = find_on_path("pi").expect("a `pi` on PATH");
    let output = std::process::Command::new(pi)
        .arg("--version")
        .output()
        .expect("run `pi --version`");
    let version = String::from_utf8(output.stdout).expect("UTF-8 version");
    let mut parts = version.trim().split('.').map(str::parse::<u64>);
    let major = parts.next().and_then(Result::ok).expect("major version");
    let minor = parts.next().and_then(Result::ok).expect("minor version");
    (major, minor) >= PROGRAM_STATUS_RELEASE
}

/// The `state_source` a state read from the editor frame or the record has.
fn recorded_source() -> &'static str {
    if pi_reports_program_status() {
        "osc_progress"
    } else {
        "screen"
    }
}

/// Lets the gated Pi of [`Fixture::write_gated_profile`] start. The wrapper
/// is already blocked reading the FIFO, so opening it for writing returns.
async fn release_gate(gate: &Path) {
    let gate = gate.to_path_buf();
    tokio::task::spawn_blocking(move || fs::write(gate, b"\n").expect("release the gate"))
        .await
        .expect("the gate task");
}

/// Bytes requested per `session output` page.
const OUTPUT_PAGE_BYTES: &str = "65536";

/// A JSON number or string as command-line text.
fn scalar(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// The retained output of a session, read from offset 0 in explicit pages so
/// that a long run cannot push the first records out of a newest-tail read.
struct OutputReader {
    id: String,
    worker_instance_id: String,
    runtime_generation: String,
    cursor: String,
    bytes: Vec<u8>,
}

impl OutputReader {
    /// Opens a reader on the live runtime of `id`, or `None` once its
    /// terminal is gone.
    async fn open(fixture: &Fixture, id: &str) -> Option<Self> {
        let (code, tail) = fixture.harness.json(&["session", "output", id]).await;
        if code != 0 {
            return None;
        }
        let ok = &tail["ok"];
        Some(Self {
            id: id.to_owned(),
            worker_instance_id: ok["worker_instance_id"]
                .as_str()
                .expect("worker instance id")
                .to_owned(),
            runtime_generation: scalar(&ok["runtime_generation"]),
            cursor: "0".to_owned(),
            bytes: Vec::new(),
        })
    }

    /// Appends every page after the cursor until the output is read to its
    /// end.
    async fn drain(&mut self, fixture: &Fixture) {
        loop {
            let arguments = [
                "session",
                "output",
                self.id.as_str(),
                "--worker-instance-id",
                self.worker_instance_id.as_str(),
                "--runtime-generation",
                self.runtime_generation.as_str(),
                "--after-offset",
                self.cursor.as_str(),
                "--max-bytes",
                OUTPUT_PAGE_BYTES,
            ];
            let (code, page) = fixture.harness.json(&arguments).await;
            assert_eq!(code, 0, "session output page: {page}");
            let ok = &page["ok"];
            assert!(
                ok.get("gap").is_none(),
                "output history was evicted: {page}"
            );
            self.bytes.extend(capture::output_bytes(&page));
            self.cursor = scalar(&ok["next_offset"]);
            if ok["has_more"] != true {
                return;
            }
        }
    }
}

/// The whole retained output of the live session.
async fn raw_output(fixture: &Fixture, id: &str) -> Vec<u8> {
    let mut reader = OutputReader::open(fixture, id)
        .await
        .expect("session output");
    reader.drain(fixture).await;
    reader.bytes
}

/// The ordered root program-status records of the session's retained output.
async fn program_status_of(fixture: &Fixture, id: &str) -> Vec<String> {
    capture::program_status_records(&raw_output(fixture, id).await)
}

/// Compares the records of `raw` with the golden `<name>.program-status`, or
/// rewrites the golden when [`UPDATE_GOLDENS_VARIABLE`] is `1`.
fn check_sequence(name: &str, raw: &[u8]) {
    let directory = workspace_root().join(SEQUENCE_DIR);
    if std::env::var(UPDATE_GOLDENS_VARIABLE).as_deref() == Ok("1") {
        capture::write_program_status(&directory, name, raw);
        return;
    }
    let golden = fs::read_to_string(directory.join(format!("{name}.program-status")))
        .unwrap_or_else(|error| panic!("read the golden {name}: {error}"));
    let expected: Vec<&str> = golden.lines().collect();
    assert_eq!(capture::program_status_records(raw), expected, "{name}");
}

/// Pi clears its record when it exits, so no working state outlives it.
///
/// A client attached before Pi starts reads the raw stream until the terminal
/// closes it, so the records need no polling and an exit cannot slip between
/// two reads.
async fn pi_clears_its_record_on_exit(fixture: &Fixture, reports: bool) {
    let gate = fixture.write_gated_profile();
    let id = fixture.new_gated_session("quit").await;
    let client = AnsweringClient::attach(&fixture.harness.socket(), &id, false);
    wait_until("the attach to deliver its snapshot", || async {
        client.has_output().then_some(())
    })
    .await;
    release_gate(&gate).await;
    fixture.wait_activity(&id, "idle").await;
    let (code, sent) = fixture
        .harness
        .json(&["session", "input", &id, "/quit"])
        .await;
    assert_eq!(code, 0, "{sent}");
    let raw = tokio::task::spawn_blocking(move || client.finish())
        .await
        .expect("the stream reader");
    if reports {
        check_sequence("exit", &raw);
    } else {
        assert!(capture::program_status_records(&raw).is_empty());
    }
}

/// Pi's records, as the worker's probe reply enables them, cover a turn, an
/// extension dialog and a clean exit; a release without program status stays
/// on the screen.
///
/// Needs a `pi` on `PATH` and `POHUNEK_PI_E2E=1`; the model is a loopback
/// stub.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn a_real_pi_reports_its_turn_dialog_and_exit_through_program_status() {
    require_real_pi();
    let reports = pi_reports_program_status();
    let source = recorded_source();
    let fixture = Fixture::start().await;
    fixture.install().await;
    fixture.write_profile();
    let marker = fixture.harness.env.root().join("approved");
    write_confirm_extension(&fixture, &marker);

    let launched = fixture.new_session("program-status").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    let idle = fixture.wait_activity(&id, "idle").await;
    assert_eq!(idle["state_source"], source, "{idle}");

    let (code, sent) = fixture
        .harness
        .json(&["session", "input", &id, PROMPT])
        .await;
    assert_eq!(code, 0, "{sent}");
    let working = fixture.wait_activity(&id, "working").await;
    assert_eq!(working["state_source"], source, "{working}");
    fixture.stub.open_gate();
    let settled = fixture.wait_activity(&id, "idle").await;
    assert_eq!(settled["state_source"], source, "{settled}");
    if reports {
        check_sequence("turn", &raw_output(&fixture, &id).await);
    } else {
        assert!(program_status_of(&fixture, &id).await.is_empty());
    }

    let (code, sent) = fixture
        .harness
        .json(&["session", "input", &id, &format!("/{CONFIRM_COMMAND}")])
        .await;
    assert_eq!(code, 0, "{sent}");
    let blocked = fixture.wait_activity(&id, "blocked").await;
    // Pi writes the blocked record before it draws the dialog, so the first
    // match may carry either source.
    assert!(
        ["screen", "osc_progress"].contains(&blocked["state_source"].as_str().unwrap_or("")),
        "{blocked}"
    );
    if reports {
        check_sequence("dialog", &raw_output(&fixture, &id).await);
    }
    fixture.stop(&id).await;

    // A session stopped mid-run does not keep the working state its record
    // held.
    fixture.stub.close_gate();
    let busy = fixture.new_session("stopped-mid-run").await;
    let busy_id = busy["id"].as_str().expect("session id").to_owned();
    fixture.wait_activity(&busy_id, "idle").await;
    let (code, sent) = fixture
        .harness
        .json(&["session", "input", &busy_id, PROMPT])
        .await;
    assert_eq!(code, 0, "{sent}");
    let working = fixture.wait_activity(&busy_id, "working").await;
    assert_eq!(working["state_source"], source, "{working}");
    fixture.stop(&busy_id).await;
    let (code, inspected) = fixture
        .harness
        .json(&["session", "inspect", &busy_id])
        .await;
    assert_eq!(code, 0, "{inspected}");
    assert_ne!(
        inspected["ok"]["activity"], "working",
        "a stopped session is not working: {inspected}"
    );
    fixture.stub.open_gate();

    pi_clears_its_record_on_exit(&fixture, reports).await;
    assert!(!marker.exists(), "no dialog was answered");
    fixture.harness.stop().await;
}

/// Opt-in variable of the screen capture: the directory the screens are
/// written to (`compat/pi/screens` of the workspace when recording a release).
const CAPTURE_VARIABLE: &str = "POHUNEK_PI_CAPTURE_DIR";

/// Terminal widths of the recorded idle and working screens.
const STATE_WIDTHS: [u16; 18] = [
    20, 24, 30, 36, 40, 44, 46, 48, 50, 52, 56, 60, 70, 80, 100, 120, 160, 200,
];

/// Terminal widths of the recorded dialog screens.
const DIALOG_WIDTHS: [u16; 10] = [20, 24, 30, 40, 50, 60, 80, 100, 120, 200];

/// Width of the single-screen captures (`idle.txt`, `working.txt`,
/// `idle_after_turn.txt`).
const SINGLE_SCREEN_WIDTH: u16 = 100;

/// Extension commands that open the other dialog kinds, with the screen name.
const DIALOG_COMMANDS: [(&str, &str); 3] = [
    ("pohunek-select", "extension_select"),
    ("pohunek-input", "extension_input"),
    ("pohunek-editor", "extension_editor"),
];

/// Writes an agent-directory extension with a select, an input and an editor
/// dialog command.
fn write_dialog_extension(fixture: &Fixture) {
    let extensions = fixture.harness.env.home().join(".pi/agent/extensions");
    fs::create_dir_all(&extensions).expect("create the extensions directory");
    fs::write(
        extensions.join("dialogs.ts"),
        "export default function (pi) {\n\
           pi.registerCommand(\"pohunek-select\", { description: \"Select\", handler: async (_args, ctx) => { await ctx.ui.select(\"Pick one\", [\"alpha\", \"beta\"]); } });\n\
           pi.registerCommand(\"pohunek-input\", { description: \"Input\", handler: async (_args, ctx) => { await ctx.ui.input(\"Name\", \"placeholder\"); } });\n\
           pi.registerCommand(\"pohunek-editor\", { description: \"Editor\", handler: async (_args, ctx) => { await ctx.ui.editor(\"Edit text\", \"prefill\"); } });\n\
         }\n",
    )
    .expect("write the dialog extension");
}

impl Fixture {
    /// Runs `session new` of the default profile in `cwd` at `cols` columns
    /// and returns the session id.
    async fn launch_sized(&self, name: &str, cwd: &Path, cols: u16) -> String {
        let cols = cols.to_string();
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
                "--cols",
                &cols,
            ])
            .await;
        assert_eq!(code, 0, "{launched}");
        launched["ok"]["id"]
            .as_str()
            .expect("session id")
            .to_owned()
    }

    /// Waits until the visible screen of `id` draws Pi's busy border: a rule
    /// that starts `── ` and a braille spinner. Byte activity alone can read
    /// working while the editor still shows its idle frame.
    async fn wait_busy_border(&self, id: &str) -> Vec<String> {
        wait_until("Pi's busy border", || async {
            let lines = self.screen(id).await;
            lines
                .iter()
                .any(|line| {
                    line.strip_prefix("── ")
                        .and_then(|rest| rest.chars().next())
                        .is_some_and(|spinner| ('\u{2800}'..='\u{28ff}').contains(&spinner))
                })
                .then_some(lines)
        })
        .await
    }

    /// Writes the visible rows of `id` as `<name>.txt` below `directory`.
    async fn capture(&self, id: &str, directory: &Path, name: &str) {
        let rows = self.screen(id).await;
        capture::write_capture(
            directory,
            name,
            path_str(self.harness.env.root()),
            None,
            &rows,
        );
    }
}

/// Pi's program-status probe, which a terminal that supports the query
/// answers with the same bytes.
const PROBE: &[u8] = b"\x1b]7501;?\x1b\\";

/// A terminal client attached to a session. It keeps every byte of the raw
/// stream until the stream closes, and answers every 7501 probe it sees when
/// `answer` is set, as an emulator that supports the query does.
struct AnsweringClient {
    bytes: Arc<std::sync::Mutex<Vec<u8>>>,
    probes: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    _control: std::os::unix::net::UnixStream,
}

impl AnsweringClient {
    fn attach(socket: &Path, session: &str, answer: bool) -> Self {
        use std::io::{BufRead as _, Read as _, Write as _};
        use std::sync::atomic::Ordering;

        let mut control = std::os::unix::net::UnixStream::connect(socket).expect("connect");
        let params = protocol::SessionAttachParams {
            session_id: protocol::SessionId(session.to_owned()),
            initial_dimensions: None,
            origin_session_id: None,
            origin_daemon_id: None,
            origin_worker_id: None,
            ownership: None,
            client_label: None,
            stream_format: None,
            resume: None,
        };
        let request = protocol::Request::new(
            "pi-attach",
            protocol::method::SESSION_ATTACH,
            serde_json::to_value(params).expect("attach params"),
        )
        .expect("a valid request");
        writeln!(
            control,
            "{}",
            serde_json::to_string(&request).expect("serialize the request")
        )
        .expect("send session.attach");
        let mut line = String::new();
        std::io::BufReader::new(&control)
            .read_line(&mut line)
            .expect("read the attach response");
        let response: protocol::Response =
            serde_json::from_str(&line).expect("parse the attach response");
        let result: protocol::SessionAttachResult = serde_json::from_value(
            response
                .into_result()
                .unwrap_or_else(|error| panic!("session.attach: {error}")),
        )
        .expect("attach result");
        let mut raw = std::os::unix::net::UnixStream::connect(socket).expect("connect the stream");
        writeln!(raw, "{{\"attach\":\"{}\"}}", result.stream_id).expect("send the header");
        raw.set_read_timeout(Some(Duration::from_millis(100)))
            .expect("read timeout");

        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let thread = {
            let (probes, stop, bytes) =
                (Arc::clone(&probes), Arc::clone(&stop), Arc::clone(&bytes));
            std::thread::spawn(move || {
                let mut window: Vec<u8> = Vec::new();
                let mut chunk = [0_u8; 4096];
                while !stop.load(Ordering::SeqCst) {
                    let count = match raw.read(&mut chunk) {
                        Ok(0) => return,
                        Ok(count) => count,
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => return,
                    };
                    window.extend_from_slice(&chunk[..count]);
                    bytes
                        .lock()
                        .expect("client bytes")
                        .extend_from_slice(&chunk[..count]);
                    while let Some(at) = window
                        .windows(PROBE.len())
                        .position(|w| w == PROBE)
                        .filter(|_| answer)
                    {
                        window.drain(..at + PROBE.len());
                        probes.fetch_add(1, Ordering::SeqCst);
                        if raw.write_all(PROBE).is_err() {
                            return;
                        }
                    }
                    let keep = window.len().saturating_sub(PROBE.len());
                    window.drain(..keep);
                }
            })
        };
        Self {
            bytes,
            probes,
            stop,
            thread: Some(thread),
            _control: control,
        }
    }

    /// Whether the stream has delivered any byte, which means the daemon
    /// registered the attach.
    fn has_output(&self) -> bool {
        !self.bytes.lock().expect("client bytes").is_empty()
    }

    /// Every byte of the stream, read until the session's terminal closed it.
    fn finish(mut self) -> Vec<u8> {
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the stream reader");
        }
        self.bytes.lock().expect("client bytes").clone()
    }

    /// Probes the client has seen and answered.
    fn answered(&self) -> usize {
        self.probes.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for AnsweringClient {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

/// A terminal client that answers Pi's probe itself leaves Pi's records and
/// editor as they are without it: the worker is the only responder for the
/// PTY, so a reply the client sends is dropped before it reaches Pi.
///
/// Needs a `pi` on `PATH` and `POHUNEK_PI_E2E=1`; the model is a loopback
/// stub. A release that sends no probe has nothing to answer and is skipped.
#[tokio::test]
#[ignore = "needs a real `pi` on PATH; run with POHUNEK_PI_E2E=1 and --ignored"]
async fn an_attached_client_answering_the_probe_does_not_change_pis_reports() {
    require_real_pi();
    if !pi_reports_program_status() {
        return;
    }
    let fixture = Fixture::start().await;
    fixture.install().await;
    fixture.write_profile();

    let gate = fixture.write_gated_profile();
    let id = fixture.new_gated_session("attached-reply").await;
    let client = AnsweringClient::attach(&fixture.harness.socket(), &id, true);
    wait_until("the attach to deliver its snapshot", || async {
        client.has_output().then_some(())
    })
    .await;
    release_gate(&gate).await;
    let idle = fixture.wait_activity(&id, "idle").await;
    assert_eq!(idle["state_source"], "osc_progress", "{idle}");
    assert!(
        client.answered() >= 1,
        "the client saw Pi's probe, which follows the gate, and replied"
    );

    let (code, sent) = fixture
        .harness
        .json(&["session", "input", &id, PROMPT])
        .await;
    assert_eq!(code, 0, "{sent}");
    let working = fixture.wait_activity(&id, "working").await;
    assert_eq!(working["state_source"], "osc_progress", "{working}");
    fixture.stub.open_gate();
    let settled = fixture.wait_activity(&id, "idle").await;
    assert_eq!(settled["state_source"], "osc_progress", "{settled}");

    // The same records as a turn without a client, and no reply text in the
    // editor.
    check_sequence("turn", &raw_output(&fixture, &id).await);
    let screen = fixture.screen(&id).await;
    assert!(
        screen.iter().all(|row| !row.contains("7501")),
        "a probe reply reached Pi's editor: {screen:?}"
    );
    drop(client);
    fixture.stop(&id).await;
    fixture.harness.stop().await;
}

/// Records the screens of the `pi` on `PATH` that a loopback model and an
/// extension can reach: the idle, working and after-turn editor at every
/// width, the extension dialogs and Pi's project-trust question.
///
/// Needs a `pi` on `PATH`, `POHUNEK_PI_E2E=1` and `POHUNEK_PI_CAPTURE_DIR`. A
/// run of the real-Pi tests without the directory skips it: it writes files
/// instead of checking any.
#[tokio::test]
#[ignore = "records screens; run with POHUNEK_PI_E2E=1 and POHUNEK_PI_CAPTURE_DIR"]
async fn record_the_pi_screens() {
    let Some(target) = std::env::var_os(CAPTURE_VARIABLE).map(PathBuf::from) else {
        return;
    };
    require_real_pi();
    let fixture = Fixture::start().await;
    fixture.install().await;
    fixture.write_profile();
    let marker = fixture.harness.env.root().join("approved");
    write_confirm_extension(&fixture, &marker);
    write_dialog_extension(&fixture);
    let recording = capture::RecordingRoot::new("pi");
    let cwd = recording.directory("cwd");

    for width in STATE_WIDTHS {
        let id = fixture
            .launch_sized(&format!("state-{width}"), &cwd, width)
            .await;
        fixture.wait_activity(&id, "idle").await;
        fixture
            .capture(&id, &target.join("widths"), &format!("idle_w{width}"))
            .await;
        if width == SINGLE_SCREEN_WIDTH {
            fixture.capture(&id, &target, "idle").await;
        }
        let (code, sent) = fixture
            .harness
            .json(&["session", "input", &id, PROMPT])
            .await;
        assert_eq!(code, 0, "{sent}");
        fixture.wait_activity(&id, "working").await;
        fixture.wait_busy_border(&id).await;
        fixture
            .capture(&id, &target.join("widths"), &format!("working_w{width}"))
            .await;
        if width == SINGLE_SCREEN_WIDTH {
            fixture.capture(&id, &target, "working").await;
            fixture.stub.open_gate();
            fixture.wait_activity(&id, "idle").await;
            fixture
                .wait_screen_line(
                    &id,
                    &format!("{}{}", model_stub::FIRST_CHUNK, model_stub::SECOND_CHUNK),
                )
                .await;
            fixture.capture(&id, &target, "idle_after_turn").await;
            fixture.stub.close_gate();
        }
        fixture.stop(&id).await;
    }

    let project = recording.directory("project");
    fs::create_dir_all(project.join(".pi/extensions")).expect("create the project extensions");
    fs::write(
        project.join(".pi/extensions/project.ts"),
        "export default function () {}\n",
    )
    .expect("write the project extension");
    for width in DIALOG_WIDTHS {
        let overlays = target.join("overlays");
        let mut dialogs = vec![(format!("/{CONFIRM_COMMAND}"), "extension_confirm")];
        dialogs.extend(
            DIALOG_COMMANDS
                .iter()
                .map(|(command, name)| (format!("/{command}"), *name)),
        );
        for (command, name) in dialogs {
            let id = fixture
                .launch_sized(&format!("{name}-{width}"), &cwd, width)
                .await;
            fixture.wait_activity(&id, "idle").await;
            let (code, sent) = fixture
                .harness
                .json(&["session", "input", &id, &command])
                .await;
            assert_eq!(code, 0, "{sent}");
            fixture.wait_activity(&id, "blocked").await;
            fixture
                .capture(&id, &overlays, &format!("blocked_{name}_w{width}"))
                .await;
            fixture.stop(&id).await;
        }
        let id = fixture
            .launch_sized(&format!("trust-{width}"), &project, width)
            .await;
        fixture.wait_activity(&id, "blocked").await;
        fixture
            .capture(&id, &overlays, &format!("blocked_project_trust_w{width}"))
            .await;
        fixture.stop(&id).await;
    }
    fixture.harness.stop().await;
}
