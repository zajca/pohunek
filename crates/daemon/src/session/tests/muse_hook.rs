//! The Muse hook handler across a real worker, the launch-input seam and a fake
//! `muse-bin-<release>` that runs the overlay's hooks with a cleared environment.
//!
//! UNVERIFIED: the payload fixtures under `integration/muse/fixtures` and the
//! managed hooks file layout come from the Muse documentation and the MIT SDK
//! schema (release 1.4.13), not from a capture of a real Muse run.

// Rust guideline compliant 2026-10-27

use protocol::ProtocolError;

use super::*;
use crate::agent::host::{
    BuiltinSource, DefinitionError, RuntimeRegistry, RuntimeSource, SourceTrust,
};
use crate::detect::generic_shell_manifest;
use protocol::PackageDigest;

/// Root session id of the fixture payloads.
const ROOT: &str = "aaaaaaaa-0000-4000-8000-000000000001";
/// Root session id after `/clear` in the fixture payloads.
const CLEARED: &str = "bbbbbbbb-0000-4000-8000-000000000002";
/// File name of the fake Muse executable; a release binary is named this way.
const MUSE_BIN: &str = "muse-bin-1.4.13-R0";

/// A test source serving the Muse runtime as an official package.
#[derive(Debug)]
struct MuseSource(RuntimeDefinition);

impl RuntimeSource for MuseSource {
    fn trust(&self) -> SourceTrust {
        SourceTrust::Official
    }

    fn load(&self) -> Result<Vec<RuntimeDefinition>, DefinitionError> {
        Ok(vec![self.0.clone()])
    }
}

fn muse_host(
    program: &Path,
    script: &Path,
    extra_args: &[&str],
    declare_home: bool,
) -> RuntimeHost {
    let config_home = if declare_home {
        "[config_home]\nenv = \"XDG_CONFIG_HOME\"\nsubdir = \"muse\"\ndefault = \".config/muse\"\n"
    } else {
        ""
    };
    let args: Vec<String> = std::iter::once(script.display().to_string())
        .chain(extra_args.iter().map(|arg| (*arg).to_owned()))
        .collect();
    let document = format!(
        r#"schema = 1
id = "pohunek.runtime.muse"
version = "1.0.0"
runtime_api = 1
requires = ["config-home-subdir-v1", "integration-muse-hook-v1"]

[runtime]
id = "muse"
name = "Muse Code"
program = {program:?}
args = {args:?}
detect_manifest = "codex"
prompt_arg = false

[input]
bracketed_paste = true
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
handler = "muse-hook-v1"
hook_schema = "identity-subagent-v1"

{config_home}"#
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
    .expect("fixture Muse descriptor");
    let builtin = BuiltinSource::new("/bin/sh");
    let official = MuseSource(definition);
    RuntimeHost::new(RuntimeRegistry::from_sources(&[&builtin, &official]).expect("runtime host"))
}

/// A launch backed by a real worker and a fake Muse.
struct Rig {
    registry: SessionRegistry,
    session: SessionInfo,
    commands: fs::File,
    acks: PathBuf,
    hook_runs: PathBuf,
    launches: PathBuf,
    state_root: PathBuf,
    muse_home: PathBuf,
    /// The daemon's log directory; the overlay passes its hook trace to the
    /// reporter for runs that have no handshake to take the worker's from.
    log_dir: PathBuf,
}

impl Rig {
    /// `settings` is written as the Muse `settings.json` before the launch.
    async fn new(
        tag: &str,
        settings: Option<&str>,
        extra_args: &[&str],
    ) -> Result<Self, ProtocolError> {
        Self::start(tag, settings, extra_args, None, true).await
    }

    /// [`Self::new`] launched from a profile whose `[env]` is `profile_env`.
    async fn with_profile_env(
        tag: &str,
        settings: Option<&str>,
        profile_env: (&str, &Path),
    ) -> Result<Self, ProtocolError> {
        Self::start(tag, settings, &[], Some(profile_env), true).await
    }

    /// [`Self::new`] for a descriptor that declares no `[config_home]`.
    async fn without_config_home(tag: &str) -> Result<Self, ProtocolError> {
        Self::start(tag, None, &[], None, false).await
    }

    async fn start(
        tag: &str,
        settings: Option<&str>,
        extra_args: &[&str],
        profile_env: Option<(&str, &Path)>,
        declare_home: bool,
    ) -> Result<Self, ProtocolError> {
        let dir = temp_dir(tag);
        let xdg = PathBuf::from(
            crate::test_support::thread_environment_variable("XDG_CONFIG_HOME")
                .expect("the hermetic environment names XDG_CONFIG_HOME"),
        );
        let muse_home = xdg.join("muse");
        fs::create_dir_all(&muse_home).expect("create the Muse config home");
        if let Some(settings) = settings {
            fs::write(muse_home.join("settings.json"), settings).expect("write the settings");
        }
        let commands = hook_gate(&dir.join("commands.fifo"));
        let acks = dir.join("acks.txt");
        let hook_runs = dir.join("hook-runs.txt");
        let launches = dir.join("launches.txt");
        let script = dir.join("muse-agent.sh");
        write_executable(
            &script,
            &fake_muse(&dir.join("commands.fifo"), &acks, &hook_runs, &launches),
        );
        let program = dir.join(MUSE_BIN);
        pohunek_test_support::fs::copy_shell_image(native_supersede::bash_path(), &program)
            .expect("copy the fixture agent image");
        let host = muse_host(&program, &script, extra_args, declare_home);
        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).expect("create the log directory");
        let mut config = SessionRegistryConfig {
            shell_command: hermetic_shell(),
            store_path: Some(temp_store_path(tag)),
            log_dir: Some(log_dir.clone()),
            ..SessionRegistryConfig::default()
        };
        let mut agent = "muse";
        if let Some((name, value)) = profile_env {
            let body = format!(
                "base = \"muse\"\npackage = \"pohunek.runtime.muse\"\ndigest = \"{}\"\nprogram = {:?}\nargs = {:?}\n[env]\n{name} = {:?}\n",
                crate::agent::host::fixture::PACKAGE_DIGEST,
                program.display().to_string(),
                vec![script.display().to_string()],
                value.display().to_string()
            );
            config.agents_dir = Some(temp_agents_dir_with(tag, "musenv", &body));
            agent = "musenv";
        }
        let (runtime_root, state_root) = test_worker_roots(&config);
        config.supervision = Some(crate::session::test_supervision(&runtime_root, &state_root));
        config.worker_runtime_root = Some(runtime_root.clone());
        config.worker_state_root = Some(state_root.clone());
        let spawner: Arc<dyn crate::runtime::WorkerLauncher> = Arc::new(
            crate::runtime::InProcessWorkerLauncher::new(runtime_root, state_root.clone()),
        );
        let registry = SessionRegistry::new_with_runtimes_and_launcher(
            config,
            host,
            spawner,
            Arc::new(ReadableHost::new()),
        );
        let session = registry
            .create(SessionNewParams {
                agent: agent.to_owned(),
                cwd: Some(dir.clone()),
                ..params()
            })
            .await?;
        wait_for_file_contains(&launches, "overlay=").await;
        Ok(Self {
            registry,
            session,
            commands,
            acks,
            hook_runs,
            launches,
            state_root,
            muse_home,
            log_dir,
        })
    }

    /// Runs the hooks of `event` with `payload` as Muse would, in a cleared
    /// environment, and waits until the fake Muse finished them.
    async fn fire(&self, event: &str, payload: &str, root: &str) {
        self.fire_file(event, &fixture_path(payload), root).await;
    }

    /// [`Self::fire`] with the payload read from `fixture`.
    async fn fire_file(&self, event: &str, fixture: &Path, root: &str) {
        self.signal("fire", event, fixture, root).await;
    }

    /// [`Self::fire`] in the environment of a conversation created by `/clear`:
    /// none of the variables the launch listed.
    async fn fire_bare(&self, event: &str, payload: &str, root: &str) {
        self.signal("fire_bare", event, &fixture_path(payload), root)
            .await;
    }

    async fn signal(&self, command: &str, event: &str, fixture: &Path, root: &str) {
        let before = fs::read_to_string(&self.acks)
            .unwrap_or_default()
            .lines()
            .count();
        let mut writer = &self.commands;
        writer
            .write_all(format!("{command} {event} {} {root}\n", fixture.display()).as_bytes())
            .expect("signal the fake Muse");
        wait_until("the hooks to finish", || async {
            let now = fs::read_to_string(&self.acks)
                .unwrap_or_default()
                .lines()
                .count();
            (now > before).then_some(())
        })
        .await;
    }

    /// The exit status and combined output size of every hook command the fake
    /// Muse ran, one `rc=<status> bytes=<count>` line per hook.
    fn hook_runs(&self) -> Vec<String> {
        fs::read_to_string(&self.hook_runs)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Asserts that exactly `count` hook commands ran and every one exited 0
    /// without writing to stdout or stderr.
    fn assert_hooks_quiet(&self, count: usize) {
        assert_eq!(
            self.hook_runs(),
            vec!["rc=0 bytes=0".to_owned(); count],
            "every reporter run exits 0 and prints nothing"
        );
    }

    async fn worker(&self) -> Worker {
        live_worker_and_identity(&self.registry, &self.session.id)
            .await
            .0
    }

    /// Waits until the worker's active identity names `reference`.
    async fn wait_identity(&self, reference: &str) -> pohunek_worker_protocol::InspectSnapshot {
        let worker = self.worker().await;
        wait_until("the worker to hold the reported identity", || async {
            let snapshot = worker.inspect().await.ok()?;
            let named = snapshot
                .active_identity
                .as_ref()
                .and_then(|identity| identity.native_reference.as_deref());
            (named == Some(reference)).then_some(snapshot)
        })
        .await
    }

    fn overlay_path(&self) -> PathBuf {
        self.state_root.join(&self.session.id.0).join(
            pohunek_platform::paths::launch_input_file_name("muse-hooks.json"),
        )
    }

    fn handshake_path(&self) -> PathBuf {
        self.state_root.join(&self.session.id.0).join(
            pohunek_platform::paths::launch_input_file_name("muse-handshake.json"),
        )
    }

    /// The trace the reporter writes to when it has no handshake: the one the
    /// overlay names.
    fn daemon_trace(&self) -> String {
        fs::read_to_string(
            self.log_dir
                .join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME),
        )
        .unwrap_or_default()
    }

    fn trace(&self) -> String {
        let trace = self
            .state_root
            .join(&self.session.id.0)
            .join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME);
        fs::read_to_string(trace).unwrap_or_default()
    }

    async fn finish(&self) {
        self.registry
            .stop(&self.session.id)
            .await
            .expect("stop the fixture session");
        self.registry.settle_transactions().await;
    }

    async fn remove(&self) {
        self.registry
            .remove(&self.session.id)
            .await
            .expect("remove the fixture session");
    }
}

/// Absolute path of the payload fixture `name`.
fn fixture_path(name: &str) -> PathBuf {
    pohunek_test_support::manifest_dir()
        .join("src/integration/muse/fixtures")
        .join(format!("{name}.json"))
}

/// The fake `muse-bin-<release>`: logs its launch, reads the `-c
/// managed_hooks_env_vars` list and the overlay named by
/// `TBH_MANAGED_HOOKS_PATH`, and on `fire` runs the overlay's hooks for an
/// event in a cleared environment that keeps only the listed variables plus
/// `MUSE_SESSION_ID` and `MUSE_THREAD_ID`, with the payload on stdin. `fire_bare`
/// runs them without the listed variables, as Muse 1.4.14 does for the
/// conversation a `/clear` creates. Each hook's
/// exit status and combined output size is appended to `hook_runs`; the hook
/// runs as a direct child so its `$PPID` is the fake Muse.
fn fake_muse(fifo: &Path, acks: &Path, hook_runs: &Path, launches: &Path) -> String {
    format!(
        r#"#!/bin/bash
printf '%s\n' "$*" >> '{launches}'
printf 'overlay=%s\n' "${{TBH_MANAGED_HOOKS_PATH:-}}" >> '{launches}'
names=
prev=
for arg in "$@"; do
  if [ "$prev" = "-c" ]; then
    case "$arg" in
      managed_hooks_env_vars=*)
        names=$(python3 -I -c 'import json,sys; print(" ".join(json.loads(sys.argv[1].split("=", 1)[1])))' "$arg") ;;
    esac
  fi
  prev=$arg
done
hook_commands() {{
  python3 -I -c 'import json,sys
overlay = json.load(open(sys.argv[1]))
for entry in overlay["hooks"].get(sys.argv[2], []):
    for hook in entry["hooks"]:
        print(hook["command"])' "$TBH_MANAGED_HOOKS_PATH" "$1"
}}
while read -r command event payload root < '{fifo}'; do
  case "$command" in
    fire|fire_bare)
      assign=
      listed=$names
      [ "$command" = fire_bare ] && listed=
      for name in $listed; do
        value=$(printenv "$name") || continue
        assign="$assign $name=$(printf '%q' "$value")"
      done
      while IFS= read -r hook; do
        eval "env -i$assign MUSE_SESSION_ID=$root MUSE_THREAD_ID=$root $hook" < "$payload" > '{hook_runs}.out' 2>&1
        status=$?
        printf 'rc=%s bytes=%s\n' "$status" "$(wc -c < '{hook_runs}.out' | tr -d ' ')" >> '{hook_runs}'
      done < <(hook_commands "$event")
      printf 'fired %s\n' "$event" >> '{acks}' ;;
    exit) exit 0 ;;
  esac
done
"#,
        fifo = fifo.display(),
        acks = acks.display(),
        hook_runs = hook_runs.display(),
        launches = launches.display(),
    )
}

#[tokio::test]
async fn a_root_session_start_binds_and_reminder_or_child_threads_are_refused() {
    let rig = Rig::new("muse-bind", None, &[])
        .await
        .expect("create the Muse session");

    rig.fire("SessionStart", "session_start_reminder", ROOT)
        .await;
    rig.fire("SessionStart", "session_start_child", ROOT).await;
    rig.fire("SessionStart", "session_start_unknown_source", ROOT)
        .await;
    rig.fire("SessionStart", "session_start_startup", ROOT)
        .await;

    let snapshot = rig.wait_identity(ROOT).await;
    assert!(
        snapshot.launch_identity.is_some(),
        "the muse-bin process is the launch process"
    );
    rig.assert_hooks_quiet(4);
    let trace = rig.trace();
    for reason in ["reminder_thread", "thread_not_root", "source_unknown"] {
        assert!(
            trace.contains(reason),
            "a trace line names {reason}: {trace}"
        );
    }
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn clear_rebinds_the_session_to_the_new_conversation() {
    let rig = Rig::new("muse-clear", None, &[])
        .await
        .expect("create the Muse session");
    rig.fire("SessionStart", "session_start_startup", ROOT)
        .await;
    rig.wait_identity(ROOT).await;

    // Muse 1.4.14 starts the hooks of the conversation `/clear` creates without
    // the variables the launch listed.
    rig.fire_bare("SessionStart", "session_start_clear", CLEARED)
        .await;

    rig.wait_identity(CLEARED).await;
    for source in [
        "session_start_resume",
        "session_start_fork",
        "session_start_compact",
    ] {
        rig.fire_bare("SessionStart", "session_start_clear", CLEARED)
            .await;
        rig.wait_identity(CLEARED).await;
        rig.fire_bare("SessionStart", source, ROOT).await;
        rig.wait_identity(ROOT).await;
    }

    // Subagent reports take the same route.
    rig.fire_bare("SubagentStart", "subagent_start", CLEARED)
        .await;
    let worker = rig.worker().await;
    let running = wait_until("the subagent start to journal", || async {
        let snapshot = worker.inspect().await.ok()?;
        (!snapshot.subagents.is_empty()).then_some(snapshot)
    })
    .await;
    assert_eq!(running.subagents[0].parent_id.as_deref(), Some(CLEARED));
    rig.assert_hooks_quiet(2 + 6 + 1);
    rig.finish().await;
    rig.remove().await;
}

/// `base`, a handshake file's content, with `mutate` applied.
fn handshake_with(base: &[u8], mutate: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
    let mut document: serde_json::Value = serde_json::from_slice(base).expect("handshake JSON");
    mutate(&mut document);
    serde_json::to_vec(&document).expect("encode")
}

/// Turns a valid handshake file into an unusable one.
type Break = Box<dyn Fn(&Rig, &Path)>;

/// A [`Break`] that writes `valid` with `mutate` applied.
fn rewrite(valid: &[u8], mutate: fn(&mut serde_json::Value)) -> Break {
    let valid = valid.to_vec();
    Box::new(move |_rig, path| write_private(path, &handshake_with(&valid, mutate)))
}

/// The number of lines in `trace` whose `reason` is `reason` and whose `detail`
/// is `detail` (`None`: the line has no detail).
fn trace_lines(trace: &str, reason: &str, detail: Option<&str>) -> usize {
    trace
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| {
            entry["reason"].as_str() == Some(reason) && entry["detail"].as_str() == detail
        })
        .count()
}

/// `(label, trace reason, trace detail, how to break the file)` for every way the
/// reporter refuses a handshake before it reaches the worker; `valid` is the
/// worker's own content.
fn handshake_breakages(
    valid: &[u8],
) -> Vec<(&'static str, &'static str, Option<&'static str>, Break)> {
    vec![
        (
            "missing",
            "handshake_missing",
            Some("absent"),
            Box::new(|_rig, path| fs::remove_file(path).expect("remove")),
        ),
        (
            "group-readable",
            "handshake_unsafe",
            Some("mode"),
            Box::new(|_rig, path| {
                fs::set_permissions(path, fs::Permissions::from_mode(0o640)).expect("chmod");
            }),
        ),
        (
            "symlink",
            "handshake_unsafe",
            Some("symlink"),
            Box::new(|_rig, path| {
                let target = path.with_file_name("elsewhere");
                fs::rename(path, &target).expect("move");
                std::os::unix::fs::symlink(&target, path).expect("link");
            }),
        ),
        (
            "fifo",
            "handshake_unsafe",
            Some("not_regular"),
            Box::new(|_rig, path| {
                fs::remove_file(path).expect("remove");
                nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).expect("fifo");
            }),
        ),
        (
            "hard link",
            "handshake_unsafe",
            Some("links"),
            Box::new(|_rig, path| {
                fs::hard_link(path, path.with_file_name("alias")).expect("link");
            }),
        ),
        (
            "oversized",
            "handshake_too_large",
            None,
            Box::new(|_rig, path| write_private(path, &vec![b' '; 64 * 1024])),
        ),
        (
            "not json",
            "handshake_invalid",
            Some("not_json"),
            Box::new(|_rig, path| write_private(path, b"not json")),
        ),
        (
            "missing field",
            "handshake_invalid",
            Some("worker_socket_path"),
            rewrite(valid, |document| {
                document
                    .as_object_mut()
                    .expect("handshake object")
                    .remove("worker_socket_path");
            }),
        ),
        (
            "another version",
            "handshake_invalid",
            Some("version"),
            rewrite(valid, |document| {
                document["version"] = 2.into();
            }),
        ),
        (
            "another session",
            "handshake_session_mismatch",
            None,
            rewrite(valid, |document| {
                document["session_id"] = "s-another".into();
            }),
        ),
    ]
}

#[tokio::test]
async fn a_cleared_hook_without_a_trustworthy_handshake_reports_nothing_and_leaves_a_trace() {
    let rig = Rig::new("muse-handshake-refused", None, &[])
        .await
        .expect("create the Muse session");
    rig.fire("SessionStart", "session_start_startup", ROOT)
        .await;
    rig.wait_identity(ROOT).await;
    let path = rig.handshake_path();
    let valid = fs::read(&path).expect("handshake");

    let cases = handshake_breakages(&valid);
    for (label, reason, detail, break_file) in cases {
        let before = trace_lines(&rig.daemon_trace(), reason, detail);
        // The file is replaced by a private copy of the worker's content first.
        for entry in fs::read_dir(path.parent().expect("dir")).expect("list") {
            let entry = entry.expect("entry");
            if entry.file_name() == "alias" || entry.file_name() == "elsewhere" {
                fs::remove_file(entry.path()).expect("remove helper");
            }
        }
        let _ = fs::remove_file(&path);
        write_private(&path, &valid);
        break_file(&rig, &path);

        rig.fire_bare("SessionStart", "session_start_clear", CLEARED)
            .await;

        assert_eq!(
            trace_lines(&rig.daemon_trace(), reason, detail),
            before + 1,
            "{label}: one trace line names {reason} {detail:?}: {}",
            rig.daemon_trace()
        );
        let snapshot = rig.worker().await.inspect().await.expect("inspect");
        assert_eq!(
            snapshot
                .active_identity
                .as_ref()
                .and_then(|identity| identity.native_reference.as_deref()),
            Some(ROOT),
            "{label}: no report reaches the worker"
        );
    }

    // A handshake of another worker instance is trusted as a file and refused
    // by the worker, which is the authority on its own instance id.
    let _ = fs::remove_file(&path);
    write_private(
        &path,
        &handshake_with(&valid, |document| {
            document["worker_instance_id"] = "runtime-stale".into();
        }),
    );
    let refused = trace_lines(&rig.trace(), "worker_refused", None);
    rig.fire_bare("SessionStart", "session_start_clear", CLEARED)
        .await;
    assert_eq!(
        trace_lines(&rig.trace(), "worker_refused", None),
        refused + 1,
        "a stale instance id is refused: {}",
        rig.trace()
    );
    rig.assert_hooks_quiet(1 + 10 + 1);
    rig.finish().await;
    rig.remove().await;
}

/// Writes `bytes` to `path` as an owner-private file.
fn write_private(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).expect("write");
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("chmod");
}

#[tokio::test]
async fn a_resume_rewrites_the_handshake_for_the_new_instance_and_removal_deletes_it() {
    let rig = Rig::new("muse-handshake-resume", None, &[])
        .await
        .expect("create the Muse session");
    rig.fire("SessionStart", "session_start_startup", ROOT)
        .await;
    let snapshot = rig.wait_identity(ROOT).await;
    assert!(snapshot.native_reference.is_some());
    let worker = rig.worker().await;
    let settled = worker.inspect().await.expect("inspect");
    wait_until("daemon to settle the Muse identity", || async {
        match Box::pin(
            rig.registry
                .apply_worker_metadata_snapshot(&rig.session.id, &settled),
        )
        .await
        {
            WorkerMetadataApplyOutcome::Retryable(_) => None,
            settled => Some(settled),
        }
    })
    .await;
    let first = fs::read(rig.handshake_path()).expect("handshake");
    rig.finish().await;

    rig.registry
        .resume(&rig.session.id)
        .await
        .expect("resume the conversation");
    wait_until("the relaunch to log its argv", || async {
        let log = fs::read_to_string(&rig.launches).unwrap_or_default();
        (log.matches(&format!("resume {ROOT}")).count() == 1).then_some(())
    })
    .await;
    let second = fs::read(rig.handshake_path()).expect("handshake");
    assert_ne!(first, second, "the new worker instance has its own id");
    let first: serde_json::Value = serde_json::from_slice(&first).expect("first");
    let second: serde_json::Value = serde_json::from_slice(&second).expect("second");
    assert_ne!(first["worker_instance_id"], second["worker_instance_id"]);
    assert_eq!(second["session_id"], rig.session.id.0.as_str());
    assert_eq!(second["native_reference_kind"], "id");

    // A cleared hook after the resume rebinds through the rewritten file.
    rig.fire_bare("SessionStart", "session_start_clear", CLEARED)
        .await;
    rig.wait_identity(CLEARED).await;
    rig.finish().await;
    rig.remove().await;
    assert!(
        !rig.handshake_path().exists(),
        "the handshake is deleted with the session"
    );
}

#[tokio::test]
async fn subagent_start_and_stop_journal_and_complete_without_a_role_or_reminders() {
    let rig = Rig::new("muse-subagent", None, &[])
        .await
        .expect("create the Muse session");
    rig.fire("SessionStart", "session_start_startup", ROOT)
        .await;
    rig.wait_identity(ROOT).await;

    rig.fire("SubagentStart", "subagent_start_reminder", ROOT)
        .await;
    rig.fire("SubagentStart", "subagent_start", ROOT).await;
    let worker = rig.worker().await;
    let running = wait_until("the subagent start to journal", || async {
        let snapshot = worker.inspect().await.ok()?;
        (!snapshot.subagents.is_empty()).then_some(snapshot)
    })
    .await;
    assert_eq!(running.subagents.len(), 1, "the reminder child is dropped");
    assert_eq!(running.subagents[0].id, "sub-1");
    assert_eq!(running.subagents[0].agent_type, None, "Muse names no role");
    assert_eq!(running.subagents[0].parent_id.as_deref(), Some(ROOT));

    rig.fire("SubagentStop", "subagent_stop", ROOT).await;
    wait_until("the subagent to complete", || async {
        let snapshot = worker.inspect().await.ok()?;
        snapshot
            .subagents
            .iter()
            .all(|subagent| subagent.finished_at_ms.is_some())
            .then_some(())
    })
    .await;
    assert!(rig.trace().contains("reminder_thread"));
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn create_and_every_resume_carry_the_overlay_env_and_the_variable_list_once() {
    let rig = Rig::new("muse-resume", None, &[])
        .await
        .expect("create the Muse session");
    rig.fire("SessionStart", "session_start_startup", ROOT)
        .await;
    let snapshot = rig.wait_identity(ROOT).await;
    assert!(snapshot.native_reference.is_some());
    let worker = rig.worker().await;
    let settled = worker.inspect().await.expect("inspect");
    let outcome = wait_until("daemon to settle the Muse identity", || async {
        match Box::pin(
            rig.registry
                .apply_worker_metadata_snapshot(&rig.session.id, &settled),
        )
        .await
        {
            WorkerMetadataApplyOutcome::Retryable(_) => None,
            settled => Some(settled),
        }
    })
    .await;
    assert_eq!(outcome, WorkerMetadataApplyOutcome::Applied);
    rig.finish().await;

    for round in 1..=2 {
        rig.registry
            .resume(&rig.session.id)
            .await
            .expect("resume the conversation");
        wait_until("the relaunch to log its argv", || async {
            let log = fs::read_to_string(&rig.launches).unwrap_or_default();
            (log.matches(&format!("resume {ROOT}")).count() == round).then_some(())
        })
        .await;
        rig.finish().await;
    }

    let log = fs::read_to_string(&rig.launches).expect("launch log");
    let launches: Vec<&str> = log.lines().filter(|line| line.starts_with("-c ")).collect();
    assert_eq!(launches.len(), 3, "create and two resumes: {log}");
    for line in &launches {
        assert_eq!(line.matches("managed_hooks_env_vars").count(), 1, "{line}");
        assert!(
            !line.contains("\"PATH\""),
            "the variable list stays the reporter's names: {line}"
        );
    }
    assert!(launches[1].ends_with(&format!("resume {ROOT}")));
    assert_eq!(
        log.matches(&format!("overlay={}", rig.overlay_path().display()))
            .count(),
        3,
        "every launch selects the overlay: {log}"
    );
    rig.remove().await;
}

#[tokio::test]
async fn the_overlay_and_reporter_live_in_the_state_directory_with_private_modes() {
    let rig = Rig::new("muse-placement", None, &[])
        .await
        .expect("create the Muse session");
    let overlay = rig.overlay_path();
    let reporter = overlay.with_file_name(pohunek_platform::paths::launch_input_file_name(
        "muse-reporter.sh",
    ));

    assert_eq!(
        fs::metadata(&overlay)
            .expect("overlay")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&reporter)
            .expect("reporter")
            .permissions()
            .mode()
            & 0o777,
        0o500
    );
    let text = fs::read_to_string(&overlay).expect("overlay text");
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("overlay JSON");
    let command = parsed["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .expect("command");
    let handshake = rig.handshake_path();
    assert_eq!(
        command,
        format!(
            "'{}' session '{}' '{}' '{}' '{}'",
            reporter.display(),
            rig.session.id.0,
            handshake.display(),
            rig.log_dir
                .join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME)
                .display(),
            pohunek_platform::logging::config::HOOK_TRACE_MAX_FILE_BYTES,
        )
    );
    assert_eq!(
        fs::metadata(&handshake)
            .expect("the worker wrote the handshake before the agent started")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        overlay.starts_with(&rig.state_root),
        "outside TMPDIR, worktree and config home"
    );
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn a_foreign_managed_hooks_file_is_kept_verbatim_and_ours_is_appended() {
    let dir = temp_dir("muse-foreign-file");
    let foreign = dir.join("policy-hooks.json");
    fs::write(
        &foreign,
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"policy-check"}]}],"Stop":[{"hooks":[{"type":"command","command":"audit"}]}]}}"#,
    )
    .expect("foreign file");
    let settings = format!(
        r#"{{"schema_version":1,"managed_hooks_path":{:?},"managed_hooks_env_vars":["MY_AUDIT_TOKEN_DIR"]}}"#,
        foreign.display().to_string()
    );
    let rig = Rig::new("muse-foreign", Some(&settings), &[])
        .await
        .expect("create the Muse session");

    let parsed: serde_json::Value =
        serde_json::from_slice(&fs::read(rig.overlay_path()).expect("overlay")).expect("JSON");
    let start = parsed["hooks"]["SessionStart"].as_array().expect("events");
    assert_eq!(start.len(), 2);
    assert_eq!(start[0]["hooks"][0]["command"], "policy-check");
    assert_eq!(parsed["hooks"]["Stop"][0]["hooks"][0]["command"], "audit");
    assert!(parsed["hooks"]["SubagentStop"].is_array());
    let log = fs::read_to_string(&rig.launches).expect("launch log");
    assert!(
        log.contains("MY_AUDIT_TOKEN_DIR"),
        "the user's list is unioned: {log}"
    );
    assert!(log.contains("POHUNEK_SESSION_ID"), "{log}");
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn the_profile_env_selected_managed_file_wins_over_the_settings_path() {
    let dir = temp_dir("muse-env-selected");
    let from_env = dir.join("env-hooks.json");
    let from_settings = dir.join("settings-hooks.json");
    fs::write(
        &from_env,
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"env-selected"}]}]}}"#,
    )
    .expect("env file");
    fs::write(
        &from_settings,
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"settings-selected"}]}]}}"#,
    )
    .expect("settings file");
    let settings = format!(
        r#"{{"schema_version":1,"managed_hooks_path":{:?}}}"#,
        from_settings.display().to_string()
    );
    let rig = Rig::with_profile_env(
        "muse-env-selected",
        Some(&settings),
        ("TBH_MANAGED_HOOKS_PATH", &from_env),
    )
    .await
    .expect("create the Muse session");

    let parsed: serde_json::Value =
        serde_json::from_slice(&fs::read(rig.overlay_path()).expect("overlay")).expect("JSON");
    assert_eq!(
        parsed["hooks"]["Stop"][0]["hooks"][0]["command"], "env-selected",
        "the profile env names the file Muse reads"
    );
    assert!(parsed["hooks"]["SessionStart"].is_array());
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn an_empty_profile_value_leaves_the_settings_path_in_charge() {
    let dir = temp_dir("muse-env-empty");
    let from_settings = dir.join("settings-hooks.json");
    fs::write(
        &from_settings,
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"settings-selected"}]}]}}"#,
    )
    .expect("settings file");
    let settings = format!(
        r#"{{"schema_version":1,"managed_hooks_path":{:?}}}"#,
        from_settings.display().to_string()
    );
    let rig = Rig::with_profile_env(
        "muse-env-empty",
        Some(&settings),
        ("TBH_MANAGED_HOOKS_PATH", Path::new("")),
    )
    .await
    .expect("create the Muse session");

    let parsed: serde_json::Value =
        serde_json::from_slice(&fs::read(rig.overlay_path()).expect("overlay")).expect("JSON");
    assert_eq!(
        parsed["hooks"]["Stop"][0]["hooks"][0]["command"], "settings-selected",
        "an empty variable is unset, so Muse reads the settings path"
    );
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn an_unresolvable_config_home_refuses_the_launch() {
    let error = Rig::with_profile_env(
        "muse-home-unresolved",
        None,
        ("XDG_CONFIG_HOME", Path::new("relative-config")),
    )
    .await
    .err()
    .expect("a relative XDG_CONFIG_HOME leaves the declared config home unresolved");
    assert_eq!(error.code, "launch_input_unavailable");
}

#[tokio::test]
async fn an_unreadable_or_unparsable_foreign_file_refuses_the_launch() {
    for (tag, body) in [
        ("muse-foreign-garbage", Some("not json")),
        ("muse-foreign-missing", None),
    ] {
        let dir = temp_dir(tag);
        let foreign = dir.join("policy-hooks.json");
        if let Some(body) = body {
            fs::write(&foreign, body).expect("foreign file");
        }
        let settings = format!(
            r#"{{"schema_version":1,"managed_hooks_path":{:?}}}"#,
            foreign.display().to_string()
        );
        let error = Rig::new(tag, Some(&settings), &[])
            .await
            .err()
            .expect("refused");
        assert_eq!(error.code, "integration_overlay_unavailable", "{tag}");
    }
}

#[tokio::test]
async fn a_launch_argument_that_sets_an_overlay_key_is_refused() {
    for (tag, arg) in [
        ("muse-dup-vars", "managed_hooks_env_vars=[\"X\"]"),
        ("muse-dup-path", "managed_hooks_path=/etc/acme/policy.json"),
    ] {
        let error = Rig::new(tag, None, &["-c", arg])
            .await
            .err()
            .expect("refused");
        assert_eq!(error.code, "integration_launch_arg_conflict", "{tag}");
    }
}

#[tokio::test]
async fn a_descriptor_without_a_config_home_refuses_the_launch() {
    let error = Rig::without_config_home("muse-no-home")
        .await
        .err()
        .expect("refused: the settings file that may name a policy file cannot be found");
    assert_eq!(error.code, "integration_overlay_unavailable");
    assert!(error.msg.contains("config_home"), "{}", error.msg);
}

#[tokio::test]
async fn a_directory_or_fifo_as_the_foreign_file_refuses_the_launch() {
    for tag in ["muse-foreign-dir", "muse-foreign-fifo"] {
        let dir = temp_dir(tag);
        let foreign = dir.join("policy-hooks.json");
        if tag.ends_with("dir") {
            fs::create_dir(&foreign).expect("directory");
        } else {
            nix::unistd::mkfifo(&foreign, nix::sys::stat::Mode::S_IRWXU).expect("fifo");
        }
        let settings = format!(
            r#"{{"schema_version":1,"managed_hooks_path":{:?}}}"#,
            foreign.display().to_string()
        );
        let error = Rig::new(tag, Some(&settings), &[])
            .await
            .err()
            .expect("refused without blocking on the fifo");
        assert_eq!(error.code, "integration_overlay_unavailable", "{tag}");
        assert!(error.msg.contains("is not a regular file"), "{}", error.msg);
    }
}

#[tokio::test]
async fn status_and_doctor_report_a_misshapen_hooks_file_that_a_launch_would_refuse() {
    let dir = temp_dir("muse-status-misshapen");
    let foreign = dir.join("policy-hooks.json");
    fs::write(&foreign, r#"{"hooks":{}}"#).expect("foreign file");
    let settings = format!(
        r#"{{"schema_version":1,"managed_hooks_path":{:?}}}"#,
        foreign.display().to_string()
    );
    let rig = Rig::new("muse-status-misshapen", Some(&settings), &[])
        .await
        .expect("create the Muse session");
    let homes = crate::integration::ConfigHomes::new(
        rig.registry.profiles().clone(),
        rig.registry
            .inspect_base_environment(&rig.registry.search_path_snapshot()),
    );
    let agent = protocol::RuntimeRef::from_wire("muse");
    let status = |homes: &crate::integration::ConfigHomes| {
        crate::integration::status_in(
            homes,
            protocol::IntegrationStatusParams {
                agent: Some(agent.clone()),
                profile: None,
                all_profiles: false,
            },
        )
        .expect("status")
        .agents
        .remove(0)
    };
    assert_eq!(
        status(&homes).state,
        protocol::IntegrationInstallState::Current
    );

    fs::write(&foreign, r#"{"hooks":[]}"#).expect("break the foreign file");

    let broken = status(&homes);
    assert_eq!(broken.state, protocol::IntegrationInstallState::Outdated);
    assert_eq!(
        broken.recovery,
        protocol::IntegrationRecovery::RepairConfiguration
    );
    let doctor = crate::integration::doctor_in(
        &homes,
        protocol::IntegrationDoctorParams {
            agent: Some(agent.clone()),
            profile: None,
            all_profiles: false,
        },
        crate::agent::process_search_path().as_deref(),
    )
    .expect("doctor");
    assert!(
        !doctor.agents[0].ok,
        "an error finding fails the diagnosis: {:?}",
        doctor.agents[0]
    );
    assert!(
        doctor.agents[0].findings.iter().any(|finding| {
            finding.summary.contains("policy-hooks.json")
                && finding.severity == protocol::IntegrationFindingSeverity::Error
        }),
        "an error finding names the misshapen file: {:?}",
        doctor.agents[0].findings
    );
    let error = crate::integration::install_in(
        &homes,
        Some(&agent),
        &crate::integration::HomeSelection::Runtime,
        &crate::integration::RetainedSchemas::default(),
    )
    .expect_err("install refuses the file a launch would refuse");
    assert_eq!(error.code, "integration_overlay_unavailable");
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn malformed_hook_input_exits_quietly_and_names_its_reason_in_the_trace() {
    let rig = Rig::new("muse-malformed", None, &[])
        .await
        .expect("create the Muse session");
    let oversized = temp_dir("muse-malformed-big").join("big.json");
    fs::write(
        &oversized,
        format!(r#"{{"pad":"{}"}}"#, "x".repeat(70 * 1024)),
    )
    .expect("big");

    rig.fire("SessionStart", "malformed_not_json", ROOT).await;
    rig.fire("SessionStart", "malformed_empty", ROOT).await;
    rig.fire_file("SessionStart", &oversized, ROOT).await;
    rig.fire("SessionStart", "session_start_no_session_id", ROOT)
        .await;
    rig.fire("SubagentStart", "subagent_start_no_id", ROOT)
        .await;
    rig.fire("SessionStart", "session_start_startup", "").await;

    rig.assert_hooks_quiet(6);
    let trace = rig.trace();
    for reason in [
        "not_json",
        "empty",
        "input_too_large",
        "session_id_missing",
        "subagent_id_missing",
        "muse_session_missing",
    ] {
        assert!(
            trace.contains(reason),
            "a trace line names {reason}: {trace}"
        );
    }
    assert!(
        rig.worker()
            .await
            .inspect()
            .await
            .expect("inspect")
            .active_identity
            .is_none(),
        "no malformed input binds an identity"
    );
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn install_status_and_uninstall_write_nothing_into_the_muse_home() {
    let settings = r#"{"schema_version":1,"mcp_servers":{}}"#;
    let rig = Rig::new("muse-lifecycle", Some(settings), &[])
        .await
        .expect("create the Muse session");
    let settings_path = rig.muse_home.join("settings.json");
    let before = fs::read(&settings_path).expect("settings");
    let names_before = fs::read_dir(&rig.muse_home).expect("home").count();
    let homes = crate::integration::ConfigHomes::new(
        rig.registry.profiles().clone(),
        rig.registry
            .inspect_base_environment(&rig.registry.search_path_snapshot()),
    );
    let agent = protocol::RuntimeRef::from_wire("muse");

    let installed = crate::integration::install_in(
        &homes,
        Some(&agent),
        &crate::integration::HomeSelection::Runtime,
        &crate::integration::RetainedSchemas::default(),
    )
    .expect("install");
    assert_eq!(installed.installed.len(), 1);
    assert!(installed.installed[0].config_paths.is_empty());
    let status = crate::integration::status_in(
        &homes,
        protocol::IntegrationStatusParams {
            agent: Some(agent.clone()),
            profile: None,
            all_profiles: false,
        },
    )
    .expect("status");
    assert_eq!(status.agents.len(), 1);
    assert_eq!(
        status.agents[0].state,
        protocol::IntegrationInstallState::Current
    );
    let removed = crate::integration::uninstall_in(
        &homes,
        &agent,
        &crate::integration::HomeSelection::Runtime,
    )
    .expect("uninstall");
    assert_eq!(removed.uninstalled.len(), 1);
    assert!(removed.uninstalled[0].removed_paths.is_empty());

    assert_eq!(fs::read(&settings_path).expect("settings"), before);
    assert_eq!(
        fs::read_dir(&rig.muse_home).expect("home").count(),
        names_before
    );
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn a_malformed_settings_file_refuses_the_launch() {
    let error = Rig::new("muse-bad-settings", Some("{broken"), &[])
        .await
        .err()
        .expect("refused");
    assert_eq!(error.code, "integration_overlay_unavailable");
}

#[tokio::test]
async fn reporter_asset_reads_exactly_the_listed_pohunek_variables() {
    let asset = include_str!("../../integration/muse/reporter.sh");
    // Names the script sets for itself rather than reads from the hook
    // environment.
    let own = ["POHUNEK_AGENT_PID", "POHUNEK_HOOK_ACTION"];
    let mut read: Vec<&str> = asset
        .split(|ch: char| !(ch.is_ascii_uppercase() || ch == '_' || ch.is_ascii_digit()))
        .filter(|word| word.starts_with("POHUNEK_") && word.len() > "POHUNEK_".len())
        .filter(|word| !own.contains(word) && !word.starts_with("POHUNEK_INTEGRATION"))
        .collect();
    read.sort_unstable();
    read.dedup();
    let mut listed: Vec<&str> = crate::integration::muse_hook_env_vars().to_vec();
    listed.sort_unstable();
    assert_eq!(read, listed);
}

#[tokio::test]
async fn an_oversized_or_misshapen_foreign_file_refuses_the_launch() {
    let oversized = format!(r#"{{"pad":"{}"}}"#, "x".repeat(70 * 1024));
    for (tag, body) in [
        ("muse-foreign-big", oversized.as_str()),
        ("muse-foreign-hooks-array", r#"{"hooks":[]}"#),
        (
            "muse-foreign-event-null",
            r#"{"hooks":{"SessionStart":null}}"#,
        ),
    ] {
        let dir = temp_dir(tag);
        let foreign = dir.join("policy-hooks.json");
        fs::write(&foreign, body).expect("foreign file");
        let settings = format!(
            r#"{{"schema_version":1,"managed_hooks_path":{:?}}}"#,
            foreign.display().to_string()
        );
        let error = Rig::new(tag, Some(&settings), &[])
            .await
            .err()
            .expect("refused");
        assert_eq!(error.code, "integration_overlay_unavailable", "{tag}");
        assert!(
            error.msg.contains("policy-hooks.json"),
            "the message names the file: {}",
            error.msg
        );
    }
}
