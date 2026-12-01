//! The Claude launch-hook handler (`claude-launch-hook-v1`) across a real
//! worker, the launch-input seam and a fixture agent that logs its argv and
//! runs the injected state hook: what a launch injects, what it leaves in the
//! Claude config home, how it treats hooks an earlier `integration install`
//! registered there, and what install, uninstall, status and doctor report
//! for it (issue #2553).
//!
//! The merge of the injected hooks with the user's own happens inside Claude;
//! the real-Claude rows live in the `claude-package` job
//! (`crates/cli/tests/claude_package.rs`).

// Rust guideline compliant 2026-10-27

use protocol::{
    IntegrationDoctorParams, IntegrationInstallState, IntegrationStatusParams, PackageDigest,
    ProtocolError,
};

use std::fmt::Write as _;

use super::*;
use crate::agent::host::{
    BuiltinSource, DefinitionError, RuntimeRegistry, RuntimeSource, SourceTrust,
};
use crate::detect::generic_shell_manifest;

/// Synthetic conversation reference that cannot name an operator conversation.
const NATIVE_ID: &str = "fixture-claude-launch-conversation";

/// The argument the handler injects.
const SETTINGS_FLAG: &str = "--settings";

/// File names the handler places below the launch-input prefix.
const DOCUMENT: &str = "launch-input.claude-hooks.json";
const STATE_SCRIPT: &str = "launch-input.claude-state.sh";
const NOTIFY_SCRIPT: &str = "launch-input.claude-notify.sh";

/// The remedy every legacy-registration warning names.
const UNINSTALL_REMEDY: &str = "pohunek integration uninstall --agent claude";

/// A value no placed file or injected argument may carry.
const SECRET_MARKER: &str = "ph-secret-marker-2553";

/// A test source serving Claude as an official package, in place of the
/// builtin.
#[derive(Debug)]
struct ClaudeSource(RuntimeDefinition);

impl RuntimeSource for ClaudeSource {
    fn trust(&self) -> SourceTrust {
        SourceTrust::Official
    }

    fn load(&self) -> Result<Vec<RuntimeDefinition>, DefinitionError> {
        Ok(vec![self.0.clone()])
    }
}

/// A Claude runtime served by the launch-hook handler whose executable and
/// first argument are chosen by the test.
fn claude_host(program: &Path, script: &Path) -> RuntimeHost {
    let document = format!(
        r#"schema = 1
id = "pohunek.runtime.claude"
version = "1.0.0"
runtime_api = 1
requires = ["integration-claude-launch-hook-v1", "agent-skill-v1"]

[runtime]
id = "claude"
name = "Fixture Claude"
program = {program:?}
args = [{script:?}]
detect_manifest = "claude"
prompt_arg = false

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--resume", "{{reference}}"]

[fork]
supported = false

[native_reference]
strategy = "hook"

[integration]
handler = "claude-launch-hook-v1"
hook_schema = "identity-subagent-v1"

[config_home]
env = "CLAUDE_CONFIG_DIR"
default = ".claude"

[agent_skill]
root = "config_home"
dir = "skills"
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
    .expect("fixture Claude descriptor");
    let builtin = BuiltinSource::new("/bin/sh");
    let official = ClaudeSource(definition);
    RuntimeHost::new(RuntimeRegistry::from_sources(&[&builtin, &official]).expect("runtime host"))
}

/// How a rig launches Claude.
#[derive(Default)]
struct Launch<'a> {
    /// Extra profile arguments after the fixture script; the launch goes
    /// through the profile `claudeprofile` when set.
    profile_args: Option<&'a [&'a str]>,
    /// Profile `[env]` pairs; implies the profile.
    profile_env: &'a [(&'a str, &'a str)],
}

/// A registry serving the launch-hook Claude over a real worker.
struct Rig {
    registry: SessionRegistry,
    /// The fixture agent's argv lines, one per launch.
    launches: PathBuf,
    commands: fs::File,
    ack: PathBuf,
    state_root: PathBuf,
    /// The default Claude config home of the hermetic environment.
    home: PathBuf,
    cwd: PathBuf,
    /// The agent the rig launches: `claude` or the profile.
    agent: String,
}

impl Rig {
    fn new(tag: &str, launch: &Launch<'_>) -> Self {
        let dir = temp_dir(tag);
        let commands_path = dir.join("commands.fifo");
        let commands = hook_gate(&commands_path);
        let ack = dir.join("hook.ack");
        let launches = dir.join("launches.txt");
        let script = dir.join("claude-agent.sh");
        write_executable(
            &script,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{launches}'\n\
                 settings=''\n\
                 previous=''\n\
                 for argument do\n\
                   if [ \"$previous\" = {SETTINGS_FLAG} ]; then settings=\"$argument\"; fi\n\
                   previous=\"$argument\"\n\
                 done\n\
                 while read -r command reference < '{commands_path}'; do\n\
                   case \"$command\" in\n\
                     report) printf '{{\"session_id\":\"%s\"}}' \"$reference\" | sh \"${{settings%/*}}/{STATE_SCRIPT}\" session; printf '%s\\n' \"$reference\" >> '{ack}' ;;\n\
                     exit) exit 0 ;;\n\
                   esac\n\
                 done\n",
                launches = launches.display(),
                commands_path = commands_path.display(),
                ack = ack.display(),
            ),
        );
        let program = dir.join("claude");
        pohunek_test_support::fs::copy_shell_image(native_supersede::bash_path(), &program)
            .expect("copy the fixture agent image");
        let host = claude_host(&program, &script);
        let mut config = SessionRegistryConfig {
            shell_command: hermetic_shell(),
            stop_grace: Duration::from_millis(50),
            store_path: Some(temp_store_path(tag)),
            ..SessionRegistryConfig::default()
        };
        let mut agent = "claude".to_owned();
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
                "base = \"claude\"\npackage = \"pohunek.runtime.claude\"\ndigest = \"{}\"\nprogram = {:?}\nargs = {args:?}\n[env]\n{env}",
                crate::agent::host::fixture::PACKAGE_DIGEST,
                program.display().to_string(),
            );
            // Pinned to this rig's descriptor, not to the official fixture
            // package `temp_agents_dir_with` would pin it to.
            let agents = temp_store_path(tag)
                .parent()
                .expect("store parent")
                .join("agents");
            fs::create_dir_all(&agents).expect("create the agents directory");
            fs::write(agents.join("claudeprofile.toml"), body).expect("write the profile");
            config.agents_dir = Some(agents);
            agent = "claudeprofile".to_owned();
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
        let home = crate::test_support::thread_environment_home().join(".claude");
        fs::create_dir_all(&home).expect("create the Claude config home");
        Self {
            registry,
            launches,
            commands,
            ack,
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

    /// Reports `reference` through the injected state script, as Claude's
    /// `SessionStart` hook does, and waits until the daemon recorded it.
    async fn report(&self, session: &SessionInfo, reference: &str) {
        let mut writer = &self.commands;
        writer
            .write_all(format!("report {reference}\n").as_bytes())
            .expect("signal the fixture agent");
        wait_for_file_contains(&self.ack, reference).await;
        let (worker, _) = live_worker_and_identity(&self.registry, &session.id).await;
        let snapshot = wait_until("the reported identity in the worker journal", || async {
            let snapshot = worker.inspect().await.ok()?;
            (snapshot
                .active_identity
                .as_ref()
                .and_then(|identity| identity.native_reference.as_deref())
                == Some(reference))
            .then_some(snapshot)
        })
        .await;
        let outcome = wait_until("the daemon to settle the identity", || async {
            match Box::pin(
                self.registry
                    .apply_worker_metadata_snapshot(&session.id, &snapshot),
            )
            .await
            {
                WorkerMetadataApplyOutcome::Retryable(_) => None,
                settled => Some(settled),
            }
        })
        .await;
        assert_eq!(outcome, WorkerMetadataApplyOutcome::Applied);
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

    /// Installs the hooks the v1 installer of an earlier release wrote into
    /// `home`.
    fn install_v1(home: &Path) {
        crate::integration::install_claude(home).expect("install the v1 Claude hooks");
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

/// The hook warnings `session` carries.
fn hook_warnings(session: &SessionInfo) -> Vec<String> {
    session
        .warnings
        .iter()
        .filter(|warning| warning.kind == protocol::SessionWarningKind::Hook)
        .map(|warning| warning.message.clone())
        .collect()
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

/// The commands the injected document registers, per event.
fn registered(document: &serde_json::Value) -> Vec<(String, String)> {
    let mut commands = Vec::new();
    for (event, entries) in document["hooks"].as_object().expect("a hooks object") {
        for entry in entries.as_array().expect("hook entries") {
            for hook in entry["hooks"].as_array().expect("handlers") {
                commands.push((
                    event.clone(),
                    hook["command"].as_str().expect("a command").to_owned(),
                ));
            }
        }
    }
    commands
}

/// C1, S1: a launch over a home without an earlier install passes the private
/// hook document with `--settings`, places the two reporter scripts and the
/// document in the session's private directory with their modes, registers
/// every managed hook against the private scripts, and leaves the home
/// byte-identical; no profile environment value reaches a file or argument.
#[tokio::test]
async fn a_fresh_home_launch_injects_private_hooks_and_leaves_the_home_untouched() {
    let rig = Rig::new(
        "claude-launch-fresh",
        &Launch {
            profile_env: &[("PH_PROFILE_SECRET", SECRET_MARKER)],
            ..Launch::default()
        },
    );
    rig.settings("{\n  \"theme\": \"dark\"\n}\n");
    let before = tree(&rig.home);

    let session = rig.create().await.expect("create the session");

    let private = rig.private_dir(&session);
    let document_path = private.join(DOCUMENT);
    let argv = rig.argv_lines();
    assert_eq!(
        argv,
        [format!("{SETTINGS_FLAG} {}", document_path.display())],
        "the document is the only injected argument"
    );
    assert_eq!(mode(&document_path), 0o600);
    assert_eq!(mode(&private.join(STATE_SCRIPT)), 0o500);
    assert_eq!(mode(&private.join(NOTIFY_SCRIPT)), 0o500);
    assert_eq!(mode(&private), 0o700);
    let document: serde_json::Value =
        serde_json::from_slice(&fs::read(&document_path).expect("read the document"))
            .expect("the document is JSON");
    assert_eq!(
        document
            .as_object()
            .map(|object| object.keys().collect::<Vec<_>>()),
        Some(vec![&"hooks".to_owned()]),
        "the document sets hooks only, never disableAllHooks or another key: {document}"
    );
    let commands = registered(&document);
    let state = format!("sh '{}'", private.join(STATE_SCRIPT).display());
    let notify = format!("sh '{}'", private.join(NOTIFY_SCRIPT).display());
    let mut events: Vec<&str> = commands.iter().map(|(event, _)| event.as_str()).collect();
    events.sort_unstable();
    assert_eq!(
        events,
        [
            "SessionEnd",
            "SessionStart",
            "Stop",
            "Stop",
            "StopFailure",
            "SubagentStart",
            "SubagentStop",
            "UserPromptSubmit"
        ],
        "{document}"
    );
    assert!(
        commands
            .iter()
            .all(|(_, command)| command.starts_with(&state) || command.starts_with(&notify)),
        "every hook runs a private script: {document}"
    );
    for file in [DOCUMENT, STATE_SCRIPT, NOTIFY_SCRIPT] {
        let bytes = fs::read(private.join(file)).expect("read a placed file");
        assert!(
            !String::from_utf8_lossy(&bytes).contains(SECRET_MARKER),
            "{file} carries no profile environment value"
        );
    }
    assert!(argv.iter().all(|line| !line.contains(SECRET_MARKER)));
    assert_eq!(
        tree(&rig.home),
        before,
        "the launch writes nothing in the home"
    );
    assert!(hook_warnings(&session).is_empty(), "{:?}", session.warnings);

    rig.remove(&session).await;
}

/// C5, S2: a resume rebuilds the private files from the running daemon's
/// assets, removes a stale launch-input file and keeps `--settings` ahead of
/// the native resume arguments. A placed file another process swapped for a
/// link into the config home refuses the next resume; nothing is written
/// through the link.
#[tokio::test]
async fn a_resume_rebuilds_the_private_files_and_keeps_the_resume_arguments_last() {
    let rig = Rig::new("claude-launch-resume", &Launch::default());
    let session = rig.create().await.expect("create the session");
    rig.report(&session, NATIVE_ID).await;
    rig.stop(&session).await;

    let private = rig.private_dir(&session);
    let state = private.join(STATE_SCRIPT);
    let original = fs::read(&state).expect("read the state script");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).expect("make it writable");
    fs::write(&state, "#!/bin/sh\nexit 0\n").expect("replace the state script");
    fs::write(private.join(DOCUMENT), "{}").expect("replace the document");
    let leftover = private.join("launch-input.stale-name");
    fs::write(&leftover, "stale").expect("write a stale launch-input file");

    rig.registry
        .resume(&session.id)
        .await
        .expect("resume the conversation");
    rig.wait_for_launches(2).await;

    let document = private.join(DOCUMENT);
    assert_eq!(
        rig.argv_lines()[1],
        format!(
            "{SETTINGS_FLAG} {} --resume {NATIVE_ID}",
            document.display()
        )
    );
    assert_eq!(fs::read(&state).expect("read the state script"), original);
    assert_eq!(mode(&state), 0o500);
    let rebuilt: serde_json::Value =
        serde_json::from_slice(&fs::read(&document).expect("read the document"))
            .expect("the document is JSON");
    assert_eq!(registered(&rebuilt).len(), 8, "{rebuilt}");
    assert!(!leftover.exists(), "the stale launch-input file is removed");

    // Another process swaps the document for a link into the config home.
    rig.stop(&session).await;
    let decoy = rig.home.join("settings.json");
    fs::write(&decoy, "{\"theme\": \"dark\"}").expect("write the user's settings");
    fs::remove_file(&document).expect("remove the document");
    std::os::unix::fs::symlink(&decoy, &document).expect("link the document");
    let refused = rig
        .registry
        .resume(&session.id)
        .await
        .expect_err("a linked launch-input file refuses the resume");
    assert_eq!(refused.code, "launch_input_unavailable", "{refused:?}");
    assert_eq!(
        fs::read_to_string(&decoy).expect("read the user's settings"),
        "{\"theme\": \"dark\"}",
        "nothing is written through the link"
    );
    assert_eq!(rig.argv_lines().len(), 2, "no agent started");

    rig.registry
        .remove(&session.id)
        .await
        .expect("retire the fixture worker");
}

/// C7: profile arguments that already set `--settings`, in the pair or the
/// joined form, refuse the launch before any worker starts; the unrelated
/// `--setting-sources` passes.
#[tokio::test]
async fn profile_arguments_that_set_settings_refuse_the_launch() {
    for (tag, args) in [
        ("claude-launch-conflict-pair", &["--settings", "x.json"][..]),
        ("claude-launch-conflict-joined", &["--settings=x.json"][..]),
    ] {
        let rig = Rig::new(
            tag,
            &Launch {
                profile_args: Some(args),
                ..Launch::default()
            },
        );
        let error = create_in(&rig.registry, &rig.agent, &rig.cwd)
            .await
            .expect_err("a conflicting profile argument refuses the launch");
        assert_eq!(
            error.code, "integration_launch_arg_conflict",
            "{tag}: {error:?}"
        );
        assert!(rig.argv_lines().is_empty(), "{tag}: no agent started");
    }

    let rig = Rig::new(
        "claude-launch-setting-sources",
        &Launch {
            profile_args: Some(&["--setting-sources", "user"]),
            ..Launch::default()
        },
    );
    let session = rig.create().await.expect("create the session");
    assert!(
        rig.argv_lines()[0].starts_with(&format!("--setting-sources user {SETTINGS_FLAG} ")),
        "{:?}",
        rig.argv_lines()
    );
    rig.remove(&session).await;
}

/// M1, M2, M4: while the home still registers the hooks of a v1 install,
/// current or outdated, the launch injects nothing and warns with the
/// uninstall remedy and no install remedy; the uninstall removes only the
/// owned entries and scripts, keeps the user's own hook byte-for-byte, and the
/// next launch injects.
#[tokio::test]
async fn a_registered_v1_install_suppresses_the_injection_until_it_is_uninstalled() {
    let rig = Rig::new("claude-launch-legacy", &Launch::default());
    let user_hook = serde_json::json!({
        "hooks": [{ "type": "command", "command": "echo user-stop" }],
    });
    rig.settings(&serde_json::json!({ "hooks": { "Stop": [user_hook.clone()] } }).to_string());
    Rig::install_v1(&rig.home);

    let current = rig
        .create()
        .await
        .expect("create over a current v1 install");
    assert_eq!(rig.argv_lines()[0], "", "no injected argument");
    let warnings = hook_warnings(&current);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(UNINSTALL_REMEDY), "{warnings:?}");
    assert!(!warnings[0].contains("integration install"), "{warnings:?}");
    rig.remove(&current).await;

    // Outdated: the state script's body drifted.
    let script = rig.home.join("hooks/pohunek-agent-state.sh");
    let body = fs::read_to_string(&script).expect("read the v1 state script");
    fs::write(&script, format!("{body}\n# drifted\n")).expect("drift the v1 state script");
    let outdated = rig
        .create()
        .await
        .expect("create over an outdated v1 install");
    assert_eq!(rig.argv_lines()[1], "", "no injected argument");
    let warnings = hook_warnings(&outdated);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(UNINSTALL_REMEDY), "{warnings:?}");
    assert!(!warnings[0].contains("integration install"), "{warnings:?}");
    rig.remove(&outdated).await;

    let removed = crate::integration::uninstall_in(
        &rig.homes(),
        &protocol::RuntimeRef::claude(),
        &crate::integration::HomeSelection::Runtime,
    )
    .expect("uninstall the v1 hooks");
    assert_eq!(removed.uninstalled.len(), 1, "{removed:?}");
    let settings: serde_json::Value = serde_json::from_slice(
        &fs::read(rig.home.join("settings.json")).expect("read settings.json"),
    )
    .expect("settings.json is JSON");
    assert_eq!(
        settings["hooks"],
        serde_json::json!({ "Stop": [user_hook] }),
        "only the owned entries are removed"
    );
    assert!(!rig.home.join("hooks/pohunek-agent-state.sh").exists());

    let injected = rig.create().await.expect("create after the uninstall");
    assert!(
        rig.argv_lines()[2].starts_with(SETTINGS_FLAG),
        "{:?}",
        rig.argv_lines()
    );
    assert!(
        hook_warnings(&injected).is_empty(),
        "{:?}",
        injected.warnings
    );
    rig.remove(&injected).await;
}

/// C6: the legacy inspection reads the config home the launch resolves, so a
/// profile that relocates `CLAUDE_CONFIG_DIR` to a home with a v1 install
/// skips the injection and its warning names the profile, while the default
/// home is not consulted.
#[tokio::test]
async fn a_profile_home_is_the_one_the_legacy_inspection_reads() {
    let account = temp_dir("claude-launch-account-home");
    let account_text = account.display().to_string();
    let rig = Rig::new(
        "claude-launch-profile-home",
        &Launch {
            profile_env: &[("CLAUDE_CONFIG_DIR", &account_text)],
            ..Launch::default()
        },
    );
    Rig::install_v1(&account);

    let session = rig.create().await.expect("create through the profile");
    assert_eq!(rig.argv_lines()[0], "", "no injected argument");
    let warnings = hook_warnings(&session);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains(&format!("{UNINSTALL_REMEDY} --profile claudeprofile")),
        "{warnings:?}"
    );
    rig.remove(&session).await;

    // The v1 install in the default home does not concern the profile.
    crate::integration::uninstall_claude(&account).expect("uninstall from the account home");
    Rig::install_v1(&rig.home);
    let session = rig.create().await.expect("create through the profile");
    assert!(
        rig.argv_lines()[1].starts_with(SETTINGS_FLAG),
        "{:?}",
        rig.argv_lines()
    );
    assert!(hook_warnings(&session).is_empty(), "{:?}", session.warnings);
    rig.remove(&session).await;
}

/// C4: the user's own `disableAllHooks` is left in charge: the launch injects
/// a document without the key and warns that the user's settings disable the
/// hooks; the doctor reports `claude_hooks_disabled`.
#[tokio::test]
async fn a_user_disable_all_hooks_is_not_overridden_and_is_reported() {
    let rig = Rig::new("claude-launch-disabled", &Launch::default());
    rig.settings("{\"disableAllHooks\": true}");

    let session = rig.create().await.expect("create the session");
    let document_path = rig.private_dir(&session).join(DOCUMENT);
    assert!(
        rig.argv_lines()[0].starts_with(SETTINGS_FLAG),
        "{:?}",
        rig.argv_lines()
    );
    let document = fs::read_to_string(&document_path).expect("read the document");
    assert!(!document.contains("disableAllHooks"), "{document}");
    let warnings = hook_warnings(&session);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("disableAllHooks"), "{warnings:?}");
    rig.remove(&session).await;

    let doctor = crate::integration::doctor_in(
        &rig.homes(),
        IntegrationDoctorParams {
            agent: Some(protocol::RuntimeRef::claude()),
            ..IntegrationDoctorParams::default()
        },
        None,
    )
    .expect("doctor");
    let codes: Vec<String> = doctor.agents[0]
        .findings
        .iter()
        .map(|finding| wire(&finding.code))
        .collect();
    assert!(
        codes.iter().any(|code| code == "claude_hooks_disabled"),
        "{doctor:?}"
    );
}

/// U1: a `settings.json` the bounded inspection cannot parse does not block
/// the launch: the hooks are injected, the launch warns with the file to
/// repair, and the doctor reports a repair, never an install.
#[tokio::test]
async fn an_uninspectable_settings_file_still_injects_and_warns() {
    let rig = Rig::new("claude-launch-malformed", &Launch::default());
    rig.settings("{ not json");

    let session = rig.create().await.expect("create the session");
    assert!(
        rig.argv_lines()[0].starts_with(SETTINGS_FLAG),
        "{:?}",
        rig.argv_lines()
    );
    let warnings = hook_warnings(&session);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("the Claude settings could not be inspected"),
        "{warnings:?}"
    );
    rig.remove(&session).await;

    let doctor = crate::integration::doctor_in(
        &rig.homes(),
        IntegrationDoctorParams {
            agent: Some(protocol::RuntimeRef::claude()),
            ..IntegrationDoctorParams::default()
        },
        None,
    )
    .expect("doctor");
    let finding = doctor.agents[0]
        .findings
        .iter()
        .find(|finding| {
            finding
                .summary
                .starts_with("the Claude settings could not be inspected")
        })
        .unwrap_or_else(|| panic!("a finding names the file: {doctor:?}"));
    assert_eq!(
        wire(&finding.code),
        "provider_config_invalid",
        "{finding:?}"
    );
    assert_eq!(wire(&finding.severity), "warning", "{finding:?}");
    assert!(
        doctor.agents[0].findings.iter().all(|finding| finding
            .remediation
            .as_deref()
            .is_none_or(|remedy| !remedy.contains("integration install"))),
        "{doctor:?}"
    );
}

/// U2: an uninspectable `settings.json` beside the scripts of an earlier
/// install may still register them for Claude, so the launch injects nothing
/// and its warning says so.
#[tokio::test]
async fn an_uninspectable_settings_file_beside_v1_scripts_suppresses_the_injection() {
    let rig = Rig::new("claude-launch-malformed-legacy", &Launch::default());
    Rig::install_v1(&rig.home);
    rig.settings("{ not json");

    let session = rig.create().await.expect("create the session");
    assert_eq!(rig.argv_lines()[0], "", "no injected argument");
    let warnings = hook_warnings(&session);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("the Claude settings could not be inspected")
            && warnings[0].contains("does not inject hooks"),
        "{warnings:?}"
    );
    rig.remove(&session).await;
}

/// I1, I2, D1, D3: on a launch-handler home without an earlier install,
/// `integration install` (with and without `--skill`) writes no hook asset or
/// registration, status reports `current` with no asset paths, and the doctor
/// reports neither `hooks_not_installed` nor `install_drift`.
#[tokio::test]
async fn install_status_and_doctor_of_the_launch_handler_need_no_hook_install() {
    let rig = Rig::new("claude-launch-install", &Launch::default());
    rig.settings("{\"theme\": \"dark\"}");
    let before = tree(&rig.home);

    let installed = crate::integration::install_in(
        &rig.homes(),
        Some(&protocol::RuntimeRef::claude()),
        &crate::integration::HomeSelection::Runtime,
        &crate::integration::RetainedSchemas::default(),
    )
    .expect("install");
    assert!(installed.failed.is_empty(), "{installed:?}");
    assert_eq!(tree(&rig.home), before, "the install writes nothing");

    let with_skill = crate::integration::install_in_with(
        &rig.homes(),
        Some(&protocol::RuntimeRef::claude()),
        &crate::integration::HomeSelection::Runtime,
        &crate::integration::RetainedSchemas::default(),
        true,
    )
    .expect("install with the skill");
    assert!(with_skill.failed.is_empty(), "{with_skill:?}");
    assert!(rig.home.join("skills").is_dir(), "the skill is installed");
    assert!(!rig.home.join("hooks").exists(), "no hook asset is written");
    assert_eq!(
        fs::read_to_string(rig.home.join("settings.json")).expect("read settings.json"),
        "{\"theme\": \"dark\"}"
    );

    let status = crate::integration::status_in(
        &rig.homes(),
        IntegrationStatusParams {
            agent: Some(protocol::RuntimeRef::claude()),
            profile: None,
            all_profiles: false,
        },
    )
    .expect("status");
    let claude = &status.agents[0];
    assert_eq!(claude.state, IntegrationInstallState::Current, "{claude:?}");
    assert!(claude.expected_asset_paths.is_empty(), "{claude:?}");
    assert!(claude.warnings.is_empty(), "{claude:?}");

    let doctor = crate::integration::doctor_in(
        &rig.homes(),
        IntegrationDoctorParams {
            agent: Some(protocol::RuntimeRef::claude()),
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

/// D2: a home that still registers a v1 install gets the tolerant
/// `legacy_hooks_installed` warning finding with the uninstall remedy; it
/// never fails the doctor.
#[tokio::test]
async fn the_doctor_reports_a_registered_v1_install_as_a_legacy_warning() {
    let rig = Rig::new("claude-launch-doctor-legacy", &Launch::default());
    Rig::install_v1(&rig.home);

    let doctor = crate::integration::doctor_in(
        &rig.homes(),
        IntegrationDoctorParams {
            agent: Some(protocol::RuntimeRef::claude()),
            ..IntegrationDoctorParams::default()
        },
        None,
    )
    .expect("doctor");
    assert!(
        doctor.agents[0].ok,
        "a legacy registration never fails the doctor: {doctor:?}"
    );
    let legacy: Vec<_> = doctor.agents[0]
        .findings
        .iter()
        .filter(|finding| wire(&finding.code) == "legacy_hooks_installed")
        .collect();
    assert_eq!(legacy.len(), 1, "{doctor:?}");
    assert_eq!(wire(&legacy[0].severity), "warning");
    assert!(
        legacy[0]
            .remediation
            .as_deref()
            .is_some_and(|remedy| remedy.contains(UNINSTALL_REMEDY)),
        "{doctor:?}"
    );
    assert!(
        doctor.agents[0].findings.iter().all(|finding| !matches!(
            wire(&finding.code).as_str(),
            "hooks_not_installed" | "install_drift"
        )),
        "{doctor:?}"
    );
}
