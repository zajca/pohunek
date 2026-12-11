//! The Pi launch-hook handler (`pi-launch-hook-v1`) across a real worker, the
//! launch-input seam and a fixture agent that logs its argv: what a launch
//! injects, what it leaves in the Pi config home, and what install, status and
//! doctor report for it (issue #2643).
//!
//! The coexistence of the injected extension with the user's own extensions
//! happens inside Pi; the real-Pi row lives in the `pi-package` job
//! (`crates/cli-daemon-tests/tests/pi_package.rs`).

// Rust guideline compliant 2026-11-01

use std::fmt::Write as _;

use protocol::{
    IntegrationDoctorParams, IntegrationInstallState, IntegrationStatusParams, PackageDigest,
    ProtocolError,
};

use super::*;
use crate::agent::host::{
    BuiltinSource, DefinitionError, RuntimeRegistry, RuntimeSource, SourceTrust,
};
use crate::detect::generic_shell_manifest;

/// The argument the handler injects.
const EXTENSION_FLAG: &str = "-e";

/// File name the handler places below the launch-input prefix.
const EXTENSION: &str = "launch-input.pi-pohunek.js";

/// A value no placed file or injected argument may carry.
const SECRET_MARKER: &str = "ph-secret-marker-2643";

/// A test source serving Pi as an official package, in place of the builtin.
#[derive(Debug)]
struct PiSource(RuntimeDefinition);

impl RuntimeSource for PiSource {
    fn trust(&self) -> SourceTrust {
        SourceTrust::Official
    }

    fn load(&self) -> Result<Vec<RuntimeDefinition>, DefinitionError> {
        Ok(vec![self.0.clone()])
    }
}

/// A Pi runtime served by the launch-hook handler whose executable and first
/// argument are chosen by the test.
fn pi_host(program: &Path, script: &Path) -> RuntimeHost {
    let document = format!(
        r#"schema = 1
id = "pohunek.runtime.pi"
version = "1.5.0"
runtime_api = 1
requires = ["integration-pi-launch-hook-v1"]

[runtime]
id = "pi"
name = "Fixture Pi"
program = {program:?}
args = [{script:?}]
detect_manifest = "pi"
prompt_arg = false

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--session", "{{reference}}"]

[native_reference]
strategy = "assigned"
launch_args = ["--session-id", "{{reference}}"]

[native_reference.existence]
check = "file"
root_env = "PI_CODING_AGENT_DIR"
root_home = ".pi/agent"
dir = "sessions"
file_name = "_{{reference}}.jsonl"
name_match = "ends_with"
max_depth = 1

[integration]
handler = "pi-launch-hook-v1"
hook_schema = "identity-prompt-v1"

[config_home]
env = "PI_CODING_AGENT_DIR"
default = ".pi/agent"
"#
    );
    let definition = RuntimeDefinition::from_toml(
        &document,
        |package| DefinitionOrigin::Package {
            package,
            digest: PackageDigest::parse(crate::agent::host::fixture::PACKAGE_DIGEST)
                .expect("fixture digest"),
        },
        |_name| Ok(Arc::new(generic_shell_manifest().clone())),
    )
    .expect("fixture Pi descriptor");
    let builtin = BuiltinSource::new("/bin/sh");
    let official = PiSource(definition);
    RuntimeHost::new(RuntimeRegistry::from_sources(&[&builtin, &official]).expect("runtime host"))
}

/// How a rig launches Pi.
#[derive(Default)]
struct Launch<'a> {
    /// Extra profile arguments after the fixture script; the launch goes
    /// through the profile `piprofile` when set.
    profile_args: Option<&'a [&'a str]>,
    /// Profile `[env]` pairs; implies the profile.
    profile_env: &'a [(&'a str, &'a str)],
}

/// A registry serving the launch-hook Pi over a real worker.
struct Rig {
    registry: SessionRegistry,
    /// The fixture agent's argv lines, one per launch.
    launches: PathBuf,
    state_root: PathBuf,
    /// The default Pi config home of the hermetic environment.
    home: PathBuf,
    cwd: PathBuf,
    /// The agent the rig launches: `pi` or the profile.
    agent: String,
}

impl Rig {
    fn new(tag: &str, launch: &Launch<'_>) -> Self {
        let dir = temp_dir(tag);
        let launches = dir.join("launches.txt");
        let script = dir.join("pi-agent.sh");
        write_executable(
            &script,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{launches}'\n\
                 while :; do sleep 1; done\n",
                launches = launches.display(),
            ),
        );
        let program = dir.join("pi");
        pohunek_test_support::fs::copy_shell_image(native_supersede::bash_path(), &program)
            .expect("copy the fixture agent image");
        let host = pi_host(&program, &script);
        let mut config = SessionRegistryConfig {
            shell_command: hermetic_shell(),
            store_path: Some(temp_store_path(tag)),
            ..SessionRegistryConfig::default()
        };
        let mut agent = "pi".to_owned();
        if launch.profile_args.is_some() || !launch.profile_env.is_empty() {
            let args: Vec<String> = std::iter::once(script.display().to_string())
                .chain(
                    launch
                        .profile_args
                        .unwrap_or_default()
                        .iter()
                        .map(|arg| (*arg).to_owned()),
                )
                .collect();
            let env = launch
                .profile_env
                .iter()
                .fold(String::new(), |mut env, (name, value)| {
                    let _ = writeln!(env, "{name} = {value:?}");
                    env
                });
            let body = format!(
                "base = \"pi\"\npackage = \"pohunek.runtime.pi\"\ndigest = \"{}\"\nprogram = {:?}\nargs = {args:?}\n[env]\n{env}",
                crate::agent::host::fixture::PACKAGE_DIGEST,
                program.display().to_string(),
            );
            let agents = temp_store_path(tag)
                .parent()
                .expect("store parent")
                .join("agents");
            fs::create_dir_all(&agents).expect("create the agents directory");
            fs::write(agents.join("piprofile.toml"), body).expect("write the profile");
            config.agents_dir = Some(agents);
            agent = "piprofile".to_owned();
        }
        let (runtime_root, state_root) = test_worker_roots(&config);
        config.supervision = Some(crate::session::test_supervision(&runtime_root, &state_root));
        config.worker_runtime_root = Some(runtime_root.clone());
        config.worker_state_root = Some(state_root.clone());
        let worker_launcher: Arc<dyn crate::runtime::WorkerLauncher> = Arc::new(
            crate::runtime::InProcessWorkerLauncher::new(runtime_root, state_root.clone()),
        );
        let registry = SessionRegistry::new_with_runtimes_and_launcher(
            config,
            host,
            worker_launcher,
            Arc::new(ReadableHost::new()),
        );
        let home = crate::test_support::thread_environment_home().join(".pi/agent");
        fs::create_dir_all(&home).expect("create the Pi config home");
        Self {
            registry,
            launches,
            state_root,
            home,
            cwd: dir,
            agent,
        }
    }

    /// Writes `settings` as the home's `settings.json`.
    fn settings(&self, settings: &str) {
        fs::write(self.home.join("settings.json"), settings).expect("write settings.json");
    }

    /// Creates a session and waits until the fixture agent logged its argv.
    async fn create(&self) -> Result<SessionInfo, ProtocolError> {
        let before = self.argv_lines().len();
        let session = create_in(&self.registry, &self.agent, &self.cwd).await?;
        self.wait_for_launches(before + 1).await;
        Ok(session)
    }

    /// The argv lines the fixture agent logged.
    fn argv_lines(&self) -> Vec<String> {
        fs::read_to_string(&self.launches)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    async fn wait_for_launches(&self, count: usize) {
        wait_until("the launch to log its argv", || async {
            (self.argv_lines().len() == count).then_some(())
        })
        .await;
    }

    /// The session's private directory in the worker state root.
    fn private_dir(&self, session: &SessionInfo) -> PathBuf {
        self.state_root.join(&session.id.0)
    }

    async fn stop(&self, session: &SessionInfo) {
        self.registry
            .stop(&session.id)
            .await
            .expect("stop the fixture session");
        self.registry.settle_transactions().await;
    }

    async fn remove(&self, session: &SessionInfo) {
        self.stop(session).await;
        self.registry
            .remove(&session.id)
            .await
            .expect("retire the fixture worker");
    }

    fn homes(&self) -> crate::integration::ConfigHomes {
        self.registry
            .integration_homes(&self.registry.search_path_snapshot())
            .expect("config homes")
    }
}

/// The wire name of a finding code or severity, so a scenario names the
/// values clients see.
fn wire(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .expect("a finding enum serializes as a string")
}

/// Every file and directory below `root` with each file's bytes.
fn tree(root: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut tree = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).expect("read a directory of the tree") {
            let path = entry.expect("a directory entry").path();
            let relative = path
                .strip_prefix(root)
                .expect("an entry below the root")
                .to_path_buf();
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

/// The mode bits of `path`.
fn mode(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("metadata of a placed file")
        .permissions()
        .mode()
        & 0o777
}

/// C1: a launch over a fresh home passes the private extension with `-e`,
/// places it with its mode and bytes, and leaves the home byte-identical; no
/// profile environment value reaches a file or argument.
#[tokio::test]
async fn a_fresh_home_launch_injects_the_private_extension_and_leaves_the_home_untouched() {
    let rig = Rig::new(
        "pi-launch-fresh",
        &Launch {
            profile_env: &[("PH_PROFILE_SECRET", SECRET_MARKER)],
            ..Launch::default()
        },
    );
    rig.settings("{\n  \"theme\": \"dark\"\n}\n");
    let before = tree(&rig.home);

    let session = rig.create().await.expect("create the session");

    let private = rig.private_dir(&session);
    let extension = private.join(EXTENSION);
    let reference = session
        .native_session_id
        .as_deref()
        .expect("the daemon assigned a native reference");
    let argv = rig.argv_lines();
    assert_eq!(
        argv,
        [format!(
            "{EXTENSION_FLAG} {} --session-id {reference}",
            extension.display()
        )],
        "the extension is the only injected argument"
    );
    assert_eq!(mode(&extension), 0o600);
    assert_eq!(mode(&private), 0o700);
    assert_eq!(
        fs::read(&extension).expect("read the extension"),
        crate::integration::PI_LAUNCH_HOOK_EXTENSION.as_bytes(),
        "the placed file is the compiled asset"
    );
    let bytes = fs::read(&extension).expect("read the placed file");
    assert!(!String::from_utf8_lossy(&bytes).contains(SECRET_MARKER));
    assert!(argv.iter().all(|line| !line.contains(SECRET_MARKER)));
    assert_eq!(
        tree(&rig.home),
        before,
        "the launch writes nothing in the home"
    );
    assert!(
        session
            .warnings
            .iter()
            .all(|warning| warning.kind != protocol::SessionWarningKind::Hook),
        "{:?}",
        session.warnings
    );

    rig.remove(&session).await;
}

/// C5: a resume rebuilds the private extension from the running daemon's
/// asset, removes a stale launch-input file and keeps `-e` ahead of the
/// native resume arguments.
#[tokio::test]
async fn a_resume_rebuilds_the_private_extension_and_keeps_the_session_arguments_last() {
    let rig = Rig::new("pi-launch-resume", &Launch::default());
    let session = rig.create().await.expect("create the session");
    let reference = session
        .native_session_id
        .as_deref()
        .expect("the daemon assigned a native reference")
        .to_owned();
    rig.stop(&session).await;

    let sessions = rig.home.join("sessions").join("fixture-project");
    fs::create_dir_all(&sessions).expect("create the Pi sessions directory");
    fs::write(
        sessions.join(format!("2026-01-01T00-00-00-000Z_{reference}.jsonl")),
        "",
    )
    .expect("write the Pi session file");

    let private = rig.private_dir(&session);
    let extension = private.join(EXTENSION);
    let original = fs::read(&extension).expect("read the extension");
    fs::set_permissions(&extension, fs::Permissions::from_mode(0o700)).expect("make it writable");
    fs::write(&extension, "export default function () {}\n").expect("replace the extension");
    let leftover = private.join("launch-input.stale-name");
    fs::write(&leftover, "stale").expect("write a stale launch-input file");

    rig.registry
        .resume(&session.id)
        .await
        .expect("resume the conversation");
    rig.wait_for_launches(2).await;

    assert_eq!(
        rig.argv_lines()[1],
        format!(
            "{EXTENSION_FLAG} {} --session {reference}",
            extension.display()
        )
    );
    assert_eq!(fs::read(&extension).expect("read the extension"), original);
    assert_eq!(mode(&extension), 0o600);
    assert!(!leftover.exists(), "the stale launch-input file is removed");

    rig.remove(&session).await;
}

/// C7: a profile that turns discovered extensions off still gets the explicit
/// one, because `--no-extensions` never drops an `-e` path.
#[tokio::test]
async fn a_profile_no_extensions_flag_still_injects() {
    let rig = Rig::new(
        "pi-launch-no-extensions",
        &Launch {
            profile_args: Some(&["--no-extensions"]),
            ..Launch::default()
        },
    );
    let session = rig.create().await.expect("create the session");
    let extension = rig.private_dir(&session).join(EXTENSION);
    let reference = session
        .native_session_id
        .as_deref()
        .expect("the daemon assigned a native reference");
    assert_eq!(
        rig.argv_lines()[0],
        format!(
            "--no-extensions {EXTENSION_FLAG} {} --session-id {reference}",
            extension.display()
        )
    );
    rig.remove(&session).await;
}

/// The launch hook does not read the config home, so a `~` value Pi itself
/// accepts must not refuse the launch.
#[tokio::test]
async fn a_tilde_config_home_is_not_refused_at_launch() {
    let rig = Rig::new(
        "pi-launch-tilde-home",
        &Launch {
            profile_env: &[("PI_CODING_AGENT_DIR", "~/pi-agent")],
            ..Launch::default()
        },
    );
    let session = rig
        .create()
        .await
        .expect("a tilde config home does not refuse the launch");
    let extension = rig.private_dir(&session).join(EXTENSION);
    assert!(
        rig.argv_lines()[0].contains(&extension.display().to_string()),
        "the extension is still injected: {:?}",
        rig.argv_lines()
    );
    rig.remove(&session).await;
}

/// I1, I2, D1, D3: `integration install` writes no hook asset or registration,
/// status reports `current` with no asset paths, and the doctor reports
/// neither `hooks_not_installed` nor `install_drift`.
#[tokio::test]
async fn install_status_and_doctor_of_the_pi_launch_handler_need_no_hook_install() {
    let rig = Rig::new("pi-launch-install", &Launch::default());
    rig.settings("{\"theme\": \"dark\"}");
    let before = tree(&rig.home);
    let pi = protocol::RuntimeRef::from_wire("pi");

    let installed = crate::integration::install_in(
        &rig.homes(),
        Some(&pi),
        &crate::integration::HomeSelection::Runtime,
        &crate::integration::RetainedSchemas::default(),
    )
    .expect("install");
    assert!(installed.failed.is_empty(), "{installed:?}");
    assert_eq!(tree(&rig.home), before, "the install writes nothing");

    let status = crate::integration::status_in(
        &rig.homes(),
        IntegrationStatusParams {
            agent: Some(pi.clone()),
            profile: None,
            all_profiles: false,
        },
    )
    .expect("status");
    let pi_report = &status.agents[0];
    assert_eq!(
        pi_report.state,
        IntegrationInstallState::Current,
        "{pi_report:?}"
    );
    assert!(pi_report.expected_asset_paths.is_empty(), "{pi_report:?}");
    assert!(pi_report.warnings.is_empty(), "{pi_report:?}");

    let doctor = crate::integration::doctor_in(
        &rig.homes(),
        IntegrationDoctorParams {
            agent: Some(pi),
            ..IntegrationDoctorParams::default()
        },
        None,
    )
    .expect("doctor");
    let findings = &doctor.agents[0].findings;
    assert!(
        findings.iter().all(|finding| !matches!(
            wire(&finding.code).as_str(),
            "hooks_not_installed" | "install_drift"
        )),
        "{findings:?}"
    );
}
