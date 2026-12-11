//! The Codex launch-hook handler (`codex-launch-hook-v1`) across a real
//! worker, the launch-input seam and a fixture agent that logs its argv and
//! runs the injected state hook: what a launch injects, what it leaves in the
//! Codex config home, how it treats hooks an earlier `integration install`
//! registered there, and what install, uninstall, status and doctor report
//! for it (issue #2553).
//!
//! That Codex merges the injected hooks with the user's own and runs them as
//! trusted happens inside Codex; the real-Codex rows live in the
//! `codex-package` job (`crates/cli-daemon-tests/tests/codex_package.rs`).

// Rust guideline compliant 2026-10-27

use protocol::{
    IntegrationDoctorParams, IntegrationInstallState, IntegrationStatusParams, PackageDigest,
    ProtocolError,
};
use sha2::{Digest as _, Sha256};

use std::fmt::Write as _;

use super::*;
use crate::agent::host::{
    BuiltinSource, DefinitionError, RuntimeRegistry, RuntimeSource, SourceTrust,
};
use crate::detect::generic_shell_manifest;

/// Synthetic conversation reference that cannot name an operator conversation.
const NATIVE_ID: &str = "fixture-codex-launch-conversation";

/// The arguments the handler injects.
const NO_DAEMON: &str = "--no-daemon";
const CONFIG_FLAG: &str = "-c";

/// File names the handler places below the launch-input prefix.
const STATE_SCRIPT: &str = "launch-input.codex-state.sh";
const NOTIFY_SCRIPT: &str = "launch-input.codex-notify.sh";

/// The remedy every legacy-registration warning names.
const UNINSTALL_REMEDY: &str = "pohunek integration uninstall --agent codex";

/// A value no placed file or injected argument may carry.
const SECRET_MARKER: &str = "ph-secret-marker-2553";

/// Separator the fixture agent writes after every argument it received.
const ARG_END: char = '\u{1f}';

/// The managed events: `(Codex event, trust identity name, async)`.
const MANAGED_EVENTS: [(&str, &str, bool); 7] = [
    ("SessionStart", "session_start", false),
    ("SubagentStart", "subagent_start", false),
    ("SubagentStop", "subagent_stop", false),
    ("PermissionRequest", "permission_request", false),
    ("Stop", "stop", false),
    ("PreModelRequest", "pre_model_request", true),
    ("PostModelRequest", "post_model_request", true),
];

/// The source of every trust key Codex derives for the hooks of its
/// `SessionFlags` config layer.
const SESSION_FLAGS_SOURCE: &str = "/<session-flags>/config.toml";

/// The fixture agent: logs every argument, then reports a conversation
/// through the injected state script when told to.
///
/// It finds the private directory from the first script path the `hooks=`
/// override names.
const AGENT_SCRIPT: &str = r#"#!/bin/sh
@RECORD@
private=''
for argument do
  case "$argument" in
    hooks=*) rest=${argument#*sh \'}; private=${rest%%/launch-input.*} ;;
  esac
done
while read -r command reference < '@COMMANDS@'; do
  case "$command" in
    report) printf '{"session_id":"%s"}' "$reference" | sh "$private/@STATE@" session; printf '%s\n' "$reference" >> '@ACK@' ;;
    exit) exit 0 ;;
  esac
done
"#;

/// A test source serving Codex as an official package, in place of the
/// builtin.
#[derive(Debug)]
struct CodexSource(RuntimeDefinition);

impl RuntimeSource for CodexSource {
    fn trust(&self) -> SourceTrust {
        SourceTrust::Official
    }

    fn load(&self) -> Result<Vec<RuntimeDefinition>, DefinitionError> {
        Ok(vec![self.0.clone()])
    }
}

/// A Codex runtime served by the launch-hook handler whose executable and
/// first argument are chosen by the test.
fn codex_host(program: &Path, script: &Path) -> RuntimeHost {
    let document = format!(
        r#"schema = 1
id = "pohunek.runtime.codex"
version = "1.0.0"
runtime_api = 1
requires = ["integration-codex-launch-hook-v1", "agent-skill-v1"]

[runtime]
id = "codex"
name = "Fixture Codex"
program = {program:?}
args = [{script:?}]
detect_manifest = "codex"
prompt_arg = false

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["resume", "{{reference}}"]

[fork]
supported = false

[native_reference]
strategy = "hook"

[integration]
handler = "codex-launch-hook-v1"
hook_schema = "identity-subagent-v1"

[config_home]
env = "CODEX_HOME"
default = ".codex"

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
    .expect("fixture Codex descriptor");
    let builtin = BuiltinSource::new("/bin/sh");
    let official = CodexSource(definition);
    RuntimeHost::new(RuntimeRegistry::from_sources(&[&builtin, &official]).expect("runtime host"))
}

/// How a rig launches Codex.
#[derive(Default)]
struct Launch<'a> {
    /// Extra profile arguments after the fixture script; the launch goes
    /// through the profile `codexprofile` when set.
    profile_args: Option<&'a [&'a str]>,
    /// Profile `[env]` pairs; implies the profile.
    profile_env: &'a [(&'a str, &'a str)],
}

/// A registry serving the launch-hook Codex over a real worker.
struct Rig {
    registry: SessionRegistry,
    /// The fixture agent's argv lines, one per launch.
    launches: PathBuf,
    commands: fs::File,
    ack: PathBuf,
    state_root: PathBuf,
    /// The default Codex config home of the hermetic environment.
    home: PathBuf,
    cwd: PathBuf,
    /// The agent the rig launches: `codex` or the profile.
    agent: String,
}

impl Rig {
    fn new(tag: &str, launch: &Launch<'_>) -> Self {
        let dir = temp_dir(tag);
        let commands_path = dir.join("commands.fifo");
        let commands = hook_gate(&commands_path);
        let ack = dir.join("hook.ack");
        let launches = dir.join("launches.txt");
        let script = dir.join("codex-agent.sh");
        write_executable(
            &script,
            &AGENT_SCRIPT
                .replace(
                    "@RECORD@",
                    &append_launch_record(
                        &launches,
                        "for argument do printf '%s\\037' \"$argument\"; done; printf '\\n'",
                    ),
                )
                .replace("@COMMANDS@", &commands_path.display().to_string())
                .replace("@ACK@", &ack.display().to_string())
                .replace("@STATE@", STATE_SCRIPT),
        );
        let program = dir.join("codex");
        pohunek_test_support::fs::copy_shell_image(native_supersede::bash_path(), &program)
            .expect("copy the fixture agent image");
        let host = codex_host(&program, &script);
        let mut config = SessionRegistryConfig {
            shell_command: hermetic_shell(),
            store_path: Some(temp_store_path(tag)),
            ..SessionRegistryConfig::default()
        };
        let mut agent = "codex".to_owned();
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
                "base = \"codex\"\npackage = \"pohunek.runtime.codex\"\ndigest = \"{}\"\nprogram = {:?}\nargs = {args:?}\n[env]\n{env}",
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
            fs::write(agents.join("codexprofile.toml"), body).expect("write the profile");
            config.agents_dir = Some(agents);
            agent = "codexprofile".to_owned();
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
        let home = crate::test_support::thread_environment_home().join(".codex");
        fs::create_dir_all(&home).expect("create the Codex config home");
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

    /// Writes `config` as the home's `config.toml`.
    fn config(&self, config: &str) {
        fs::write(self.home.join("config.toml"), config).expect("write config.toml");
    }

    /// Writes `hooks` as the home's `hooks.json`.
    fn user_hooks(&self, hooks: &serde_json::Value) {
        fs::write(self.home.join("hooks.json"), hooks.to_string()).expect("write hooks.json");
    }

    /// Creates a session and waits until the fixture agent logged its argv.
    async fn create(&self) -> Result<SessionInfo, ProtocolError> {
        let before = self.launched().len();
        let session = create_in(&self.registry, &self.agent, &self.cwd).await?;
        self.wait_for_launches(before + 1).await;
        Ok(session)
    }

    /// The arguments of every launch the fixture agent logged.
    fn launched(&self) -> Vec<Vec<String>> {
        let log = fs::read_to_string(&self.launches).unwrap_or_default();
        complete_lines(&log)
            .map(|line| {
                line.split(ARG_END)
                    .filter(|argument| !argument.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }

    async fn wait_for_launches(&self, count: usize) {
        wait_until("the launch to log its argv", || async {
            (self.launched().len() == count).then_some(())
        })
        .await;
    }

    /// The session's private directory in the worker state root.
    fn private_dir(&self, session: &SessionInfo) -> PathBuf {
        self.state_root.join(&session.id.0)
    }

    /// Reports `reference` through the injected state script, as Codex's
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
        crate::integration::install_codex(home).expect("install the v1 Codex hooks");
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

/// The value of the `-c` override in `argv`, which must be the only one.
fn hooks_override(argv: &[String]) -> &str {
    let values: Vec<&str> = argv
        .windows(2)
        .filter(|pair| pair[0] == CONFIG_FLAG)
        .map(|pair| pair[1].as_str())
        .collect();
    assert_eq!(values.len(), 1, "exactly one -c override: {argv:?}");
    values[0]
}

/// The `hooks` table the override sets.
fn hooks_table(argv: &[String]) -> toml::Table {
    let value = hooks_override(argv);
    let parsed: toml::Table = toml::from_str(value)
        .unwrap_or_else(|error| panic!("the override is TOML ({error}): {value}"));
    assert_eq!(
        parsed.keys().collect::<Vec<_>>(),
        ["hooks"],
        "the override sets the hooks key only: {value}"
    );
    parsed["hooks"].as_table().expect("a hooks table").clone()
}

/// The trust hash Codex derives for one command hook of `trust_event`:
/// the SHA-256 of the canonical JSON of its normalized identity.
fn trusted_hash(trust_event: &str, command: &str, run_async: bool) -> String {
    let identity = serde_json::json!({
        "event_name": trust_event,
        "hooks": [{
            "type": "command",
            "command": command,
            "timeout": 10,
            "async": run_async,
        }],
    });
    let digest = Sha256::digest(serde_json::to_vec(&identity).expect("serialize the identity"));
    format!("sha256:{digest:x}")
}

/// X1, S1: a launch over a home without an earlier install passes
/// `--no-daemon` and one `-c hooks=...` override, places the two reporter
/// scripts in the session's private directory with their modes, registers
/// every managed hook against them with a trust record whose hash is the one
/// Codex derives, and leaves the home byte-identical; no profile environment
/// value reaches a file or argument.
#[tokio::test]
async fn a_fresh_home_launch_injects_trusted_private_hooks_and_leaves_the_home_untouched() {
    let rig = Rig::new(
        "codex-launch-fresh",
        &Launch {
            profile_env: &[("PH_PROFILE_SECRET", SECRET_MARKER)],
            ..Launch::default()
        },
    );
    rig.config("notify = [\"echo\", \"user-notify\"]\n");
    rig.user_hooks(&serde_json::json!({
        "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "echo user-stop" }] }] }
    }));
    let before = tree(&rig.home);

    let session = rig.create().await.expect("create the session");

    let private = rig.private_dir(&session);
    let argv = &rig.launched()[0];
    assert_eq!(argv[..2], [NO_DAEMON, CONFIG_FLAG], "{argv:?}");
    assert_eq!(argv.len(), 3, "no other injected argument: {argv:?}");
    assert_eq!(mode(&private.join(STATE_SCRIPT)), 0o500);
    assert_eq!(mode(&private.join(NOTIFY_SCRIPT)), 0o500);
    assert_eq!(mode(&private), 0o700);

    let hooks = hooks_table(argv);
    let state = format!("sh '{}'", private.join(STATE_SCRIPT).display());
    let notify = format!("sh '{}'", private.join(NOTIFY_SCRIPT).display());
    let records = hooks["state"].as_table().expect("the trust records");
    assert_eq!(records.len(), MANAGED_EVENTS.len(), "{hooks:?}");
    for (event, trust_event, run_async) in MANAGED_EVENTS {
        let groups = hooks[event].as_array().expect("one group array");
        assert_eq!(groups.len(), 1, "{event}: one group");
        let handlers = groups[0]["hooks"].as_array().expect("handlers");
        assert_eq!(handlers.len(), 1, "{event}: one handler");
        let handler = handlers[0].as_table().expect("a handler table");
        let command = handler["command"].as_str().expect("a command");
        assert!(
            command.starts_with(&state) || command.starts_with(&notify),
            "{event} runs a private script: {command}"
        );
        assert_eq!(handler["type"].as_str(), Some("command"));
        assert_eq!(handler["timeout"].as_integer(), Some(10), "{event}");
        assert_eq!(
            handler.get("async").and_then(toml::Value::as_bool),
            run_async.then_some(true),
            "{event}: only the model-request hooks run asynchronously"
        );
        let key = format!("{SESSION_FLAGS_SOURCE}:{trust_event}:0:0");
        assert_eq!(
            records[&key]["trusted_hash"].as_str(),
            Some(trusted_hash(trust_event, command, run_async).as_str()),
            "{event}: the record trusts exactly the registered handler"
        );
    }
    let value = hooks_override(argv);
    assert!(
        !value.contains("notify =") && !argv.iter().any(|arg| arg == "notify"),
        "no notify override: {argv:?}"
    );
    assert!(
        !argv.iter().any(|arg| arg.contains("bypass")),
        "never the trust bypass: {argv:?}"
    );
    for file in [STATE_SCRIPT, NOTIFY_SCRIPT] {
        let bytes = fs::read(private.join(file)).expect("read a placed file");
        assert!(
            !String::from_utf8_lossy(&bytes).contains(SECRET_MARKER),
            "{file} carries no profile environment value"
        );
    }
    assert!(argv.iter().all(|arg| !arg.contains(SECRET_MARKER)));
    assert_eq!(
        tree(&rig.home),
        before,
        "the launch writes nothing in the home"
    );
    assert!(hook_warnings(&session).is_empty(), "{:?}", session.warnings);

    rig.remove(&session).await;
}

/// X6: the override stays below the launch-input bound for a private
/// directory path of a realistic depth, so the launch is never refused as
/// `launch_input_invalid`.
#[tokio::test]
async fn the_override_fits_the_launch_input_bound_for_a_deep_state_root() {
    let rig = Rig::new(
        "codex-launch-size-0123456789-0123456789-0123456789-0123456789-0123456789-0123456789",
        &Launch::default(),
    );
    let session = rig.create().await.expect("create the session");
    let argv = &rig.launched()[0];
    let private = rig.private_dir(&session);
    assert!(
        private.as_os_str().len() >= 150,
        "the rig's private directory is deep: {}",
        private.display()
    );
    let value = hooks_override(argv);
    // The bound is the daemon's `MAX_VALUE_BYTES`; every one of the seven
    // commands names the private directory once.
    let headroom_per_command = (4096 - value.len()) / MANAGED_EVENTS.len();
    assert!(
        headroom_per_command >= 100,
        "{} bytes leave room for a path only {headroom_per_command} bytes deeper",
        value.len()
    );
    rig.remove(&session).await;
}

/// X8, C5, S2: a resume rebuilds the private files from the running daemon's
/// assets, removes a stale launch-input file and keeps the injected arguments
/// ahead of the native resume arguments, with `--no-daemon` given once. A
/// placed file another process swapped for a link into the config home
/// refuses the next resume; nothing is written through the link.
#[tokio::test]
async fn a_resume_rebuilds_the_private_files_and_keeps_the_resume_arguments_last() {
    let rig = Rig::new("codex-launch-resume", &Launch::default());
    let session = rig.create().await.expect("create the session");
    rig.report(&session, NATIVE_ID).await;
    rig.stop(&session).await;

    let private = rig.private_dir(&session);
    let state = private.join(STATE_SCRIPT);
    let original = fs::read(&state).expect("read the state script");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).expect("make it writable");
    fs::write(&state, "#!/bin/sh\nexit 0\n").expect("replace the state script");
    let leftover = private.join("launch-input.stale-name");
    fs::write(&leftover, "stale").expect("write a stale launch-input file");

    rig.registry
        .resume(&session.id)
        .await
        .expect("resume the conversation");
    rig.wait_for_launches(2).await;

    let resumed = &rig.launched()[1];
    assert_eq!(
        resumed[..2],
        [NO_DAEMON, CONFIG_FLAG],
        "--no-daemon once, then the override: {resumed:?}"
    );
    assert_eq!(resumed[3..], ["resume", NATIVE_ID], "{resumed:?}");
    assert_eq!(
        resumed.iter().filter(|arg| *arg == NO_DAEMON).count(),
        1,
        "{resumed:?}"
    );
    assert_eq!(fs::read(&state).expect("read the state script"), original);
    assert_eq!(mode(&state), 0o500);
    assert!(!leftover.exists(), "the stale launch-input file is removed");

    // Another process swaps the notify script for a link into the config home.
    rig.stop(&session).await;
    let decoy = rig.home.join("config.toml");
    fs::write(&decoy, "model = \"m\"\n").expect("write the user's config");
    let notify = private.join(NOTIFY_SCRIPT);
    fs::remove_file(&notify).expect("remove the notify script");
    std::os::unix::fs::symlink(&decoy, &notify).expect("link the notify script");
    let refused = rig
        .registry
        .resume(&session.id)
        .await
        .expect_err("a linked launch-input file refuses the resume");
    assert_eq!(refused.code, "launch_input_unavailable", "{refused:?}");
    assert_eq!(
        fs::read_to_string(&decoy).expect("read the user's config"),
        "model = \"m\"\n",
        "nothing is written through the link"
    );
    assert_eq!(rig.launched().len(), 2, "no agent started");

    rig.registry
        .remove(&session.id)
        .await
        .expect("retire the fixture worker");
}

/// X7, X8: profile arguments that already set the `hooks` key through `-c`
/// or `--config`, in the pair, joined or dotted form, refuse the launch before
/// any worker starts; an unrelated `-c` override passes, and a profile that
/// carries `--no-daemon` itself is not given a second copy.
#[tokio::test]
async fn profile_arguments_that_set_the_hooks_key_refuse_the_launch() {
    for (tag, args) in [
        ("codex-launch-conflict-pair", &["-c", "hooks.Stop=[]"][..]),
        ("codex-launch-conflict-long", &["--config", "hooks={}"][..]),
        (
            "codex-launch-conflict-joined-long",
            &["--config=hooks.state={}"][..],
        ),
        ("codex-launch-conflict-joined-short", &["-chooks={}"][..]),
        ("codex-launch-conflict-spaced", &["-c", "hooks = {}"][..]),
        (
            "codex-launch-conflict-short-equals",
            &["-c=hooks.Stop=[]"][..],
        ),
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
        assert!(rig.launched().is_empty(), "{tag}: no agent started");
    }

    let rig = Rig::new(
        "codex-launch-other-override",
        &Launch {
            profile_args: Some(&["-c", "hooks_timeout=3", "--no-daemon"]),
            ..Launch::default()
        },
    );
    let session = rig.create().await.expect("create the session");
    let argv = &rig.launched()[0];
    assert_eq!(
        argv.iter().filter(|arg| *arg == NO_DAEMON).count(),
        1,
        "{argv:?}"
    );
    assert!(argv.contains(&"hooks_timeout=3".to_owned()), "{argv:?}");
    assert!(
        argv.iter().any(|arg| arg.starts_with("hooks={")),
        "the injected override is present: {argv:?}"
    );
    rig.remove(&session).await;
}

/// M3, M4: while the home still registers the hooks of a v1 install the
/// launch passes only `--no-daemon` and warns with the uninstall remedy and no
/// install remedy; the uninstall removes only the owned entries, scripts and
/// trust records, keeps the user's own hook and trust record byte-for-byte,
/// and the next launch injects.
#[tokio::test]
async fn a_registered_v1_install_suppresses_the_injection_until_it_is_uninstalled() {
    let rig = Rig::new("codex-launch-legacy", &Launch::default());
    let user_hook = serde_json::json!({
        "hooks": [{ "type": "command", "command": "echo user-stop" }],
    });
    rig.user_hooks(&serde_json::json!({ "hooks": { "Stop": [user_hook.clone()] } }));
    Rig::install_v1(&rig.home);

    let current = rig
        .create()
        .await
        .expect("create over a current v1 install");
    assert_eq!(rig.launched()[0], [NO_DAEMON], "only --no-daemon");
    let warnings = hook_warnings(&current);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(UNINSTALL_REMEDY), "{warnings:?}");
    assert!(!warnings[0].contains("integration install"), "{warnings:?}");
    rig.remove(&current).await;

    // Outdated: the state script's body drifted.
    let script = rig.home.join("pohunek-agent-state.sh");
    let body = fs::read_to_string(&script).expect("read the v1 state script");
    fs::write(&script, format!("{body}\n# drifted\n")).expect("drift the v1 state script");
    let outdated = rig
        .create()
        .await
        .expect("create over an outdated v1 install");
    assert_eq!(rig.launched()[1], [NO_DAEMON], "only --no-daemon");
    let warnings = hook_warnings(&outdated);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(UNINSTALL_REMEDY), "{warnings:?}");
    assert!(!warnings[0].contains("integration install"), "{warnings:?}");
    rig.remove(&outdated).await;

    let removed = crate::integration::uninstall_in(
        &rig.homes(),
        &protocol::RuntimeRef::codex(),
        &crate::integration::HomeSelection::Runtime,
    )
    .expect("uninstall the v1 hooks");
    assert_eq!(removed.uninstalled.len(), 1, "{removed:?}");
    let registration: serde_json::Value =
        serde_json::from_slice(&fs::read(rig.home.join("hooks.json")).expect("read hooks.json"))
            .expect("hooks.json is JSON");
    assert_eq!(
        registration["hooks"],
        serde_json::json!({ "Stop": [user_hook] }),
        "only the owned entries are removed"
    );
    assert!(!rig.home.join("pohunek-agent-state.sh").exists());
    let config = fs::read_to_string(rig.home.join("config.toml")).unwrap_or_default();
    assert!(
        !config.contains("trusted_hash"),
        "the owned trust records are removed: {config}"
    );

    let injected = rig.create().await.expect("create after the uninstall");
    assert_eq!(
        rig.launched()[2][..2],
        [NO_DAEMON, CONFIG_FLAG],
        "{:?}",
        rig.launched()[2]
    );
    assert!(
        hook_warnings(&injected).is_empty(),
        "{:?}",
        injected.warnings
    );
    rig.remove(&injected).await;
}

/// The legacy inspection reads the config home the launch resolves, so a
/// profile that relocates `CODEX_HOME` to a home with a v1 install skips the
/// injection and its warning names the profile, while the default home is not
/// consulted.
#[tokio::test]
async fn a_profile_home_is_the_one_the_legacy_inspection_reads() {
    let account = temp_dir("codex-launch-account-home");
    let account_text = account.display().to_string();
    let rig = Rig::new(
        "codex-launch-profile-home",
        &Launch {
            profile_env: &[("CODEX_HOME", &account_text)],
            ..Launch::default()
        },
    );
    Rig::install_v1(&account);

    let session = rig.create().await.expect("create through the profile");
    assert_eq!(rig.launched()[0], [NO_DAEMON], "only --no-daemon");
    let warnings = hook_warnings(&session);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains(&format!("{UNINSTALL_REMEDY} --profile codexprofile")),
        "{warnings:?}"
    );
    rig.remove(&session).await;

    // The v1 install in the default home does not concern the profile.
    crate::integration::uninstall_codex(&account).expect("uninstall from the account home");
    Rig::install_v1(&rig.home);
    let session = rig.create().await.expect("create through the profile");
    assert_eq!(
        rig.launched()[1][..2],
        [NO_DAEMON, CONFIG_FLAG],
        "{:?}",
        rig.launched()[1]
    );
    assert!(hook_warnings(&session).is_empty(), "{:?}", session.warnings);
    rig.remove(&session).await;
}

/// X5: the user's own `features.hooks = false` is left in charge: the launch
/// injects its override, adds no `features` key, and warns that the user's
/// config turns hooks off; the doctor reports `codex_hooks_feature_disabled`.
/// An absent `features.hooks` is the normal state and warns nothing.
#[tokio::test]
async fn a_user_features_hooks_false_is_not_overridden_and_is_reported() {
    let rig = Rig::new("codex-launch-disabled", &Launch::default());
    rig.config("[features]\nhooks = false\n");

    let session = rig.create().await.expect("create the session");
    let argv = &rig.launched()[0];
    assert_eq!(argv[..2], [NO_DAEMON, CONFIG_FLAG], "{argv:?}");
    assert!(
        !hooks_override(argv).contains("features"),
        "the override never sets a feature switch: {argv:?}"
    );
    let warnings = hook_warnings(&session);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("features.hooks"), "{warnings:?}");
    rig.remove(&session).await;

    let doctor = crate::integration::doctor_in(
        &rig.homes(),
        IntegrationDoctorParams {
            agent: Some(protocol::RuntimeRef::codex()),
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
        codes
            .iter()
            .any(|code| code == "codex_hooks_feature_disabled"),
        "{doctor:?}"
    );

    rig.config("[features]\nother = true\n");
    let session = rig.create().await.expect("create without the switch");
    assert!(hook_warnings(&session).is_empty(), "{:?}", session.warnings);
    rig.remove(&session).await;
}

/// An uninspectable `hooks.json` or `config.toml` does not block the launch:
/// the hooks are injected, the launch warns with the file to repair, and the
/// doctor reports a repair, never an install. Beside the scripts of an earlier
/// install the launch injects nothing, because the file may still register
/// them.
#[tokio::test]
async fn an_uninspectable_config_still_injects_and_warns_unless_v1_scripts_remain() {
    let rig = Rig::new("codex-launch-malformed", &Launch::default());
    rig.config("this is = = not toml");

    let session = rig.create().await.expect("create the session");
    assert_eq!(
        rig.launched()[0][..2],
        [NO_DAEMON, CONFIG_FLAG],
        "{:?}",
        rig.launched()[0]
    );
    let warnings = hook_warnings(&session);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("the Codex config could not be inspected"),
        "{warnings:?}"
    );
    rig.remove(&session).await;

    let doctor = crate::integration::doctor_in(
        &rig.homes(),
        IntegrationDoctorParams {
            agent: Some(protocol::RuntimeRef::codex()),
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
                .starts_with("the Codex config could not be inspected")
        })
        .unwrap_or_else(|| panic!("a finding names the file: {doctor:?}"));
    assert_eq!(
        wire(&finding.code),
        "provider_config_invalid",
        "{finding:?}"
    );
    assert_eq!(wire(&finding.severity), "warning", "{finding:?}");

    fs::write(rig.home.join("pohunek-agent-state.sh"), "#!/bin/sh\n").expect("leave a v1 script");
    let session = rig.create().await.expect("create beside a v1 script");
    assert_eq!(rig.launched()[1], [NO_DAEMON], "only --no-daemon");
    let warnings = hook_warnings(&session);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("does not inject hooks"),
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
    let rig = Rig::new("codex-launch-install", &Launch::default());
    rig.config("model = \"m\"\n");
    let before = tree(&rig.home);

    let installed = crate::integration::install_in(
        &rig.homes(),
        Some(&protocol::RuntimeRef::codex()),
        &crate::integration::HomeSelection::Runtime,
        &crate::integration::RetainedSchemas::default(),
    )
    .expect("install");
    assert!(installed.failed.is_empty(), "{installed:?}");
    assert_eq!(tree(&rig.home), before, "the install writes nothing");

    let with_skill = crate::integration::install_in_with(
        &rig.homes(),
        Some(&protocol::RuntimeRef::codex()),
        &crate::integration::HomeSelection::Runtime,
        &crate::integration::RetainedSchemas::default(),
        true,
    )
    .expect("install with the skill");
    assert!(with_skill.failed.is_empty(), "{with_skill:?}");
    assert!(rig.home.join("skills").is_dir(), "the skill is installed");
    assert!(!rig.home.join("hooks.json").exists(), "no registration");
    assert!(!rig.home.join("pohunek-agent-state.sh").exists());
    assert_eq!(
        fs::read_to_string(rig.home.join("config.toml")).expect("read config.toml"),
        "model = \"m\"\n"
    );

    let status = crate::integration::status_in(
        &rig.homes(),
        IntegrationStatusParams {
            agent: Some(protocol::RuntimeRef::codex()),
            profile: None,
            all_profiles: false,
        },
    )
    .expect("status");
    let codex = &status.agents[0];
    assert_eq!(codex.state, IntegrationInstallState::Current, "{codex:?}");
    assert!(codex.expected_asset_paths.is_empty(), "{codex:?}");
    assert!(codex.warnings.is_empty(), "{codex:?}");

    let doctor = crate::integration::doctor_in(
        &rig.homes(),
        IntegrationDoctorParams {
            agent: Some(protocol::RuntimeRef::codex()),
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
    let rig = Rig::new("codex-launch-doctor-legacy", &Launch::default());
    Rig::install_v1(&rig.home);

    let doctor = crate::integration::doctor_in(
        &rig.homes(),
        IntegrationDoctorParams {
            agent: Some(protocol::RuntimeRef::codex()),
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
