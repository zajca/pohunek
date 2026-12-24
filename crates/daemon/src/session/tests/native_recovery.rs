//! Codex hook recovery across a real worker journal and durable daemon store.

// Rust guideline compliant 2026-10-09

use super::*;
use crate::agent::host::{
    BuiltinSource, DefinitionError, RuntimeRegistry, RuntimeSource, SourceTrust,
};
use crate::detect::generic_shell_manifest;
use protocol::PackageDigest;

/// Synthetic conversation reference that cannot name an operator conversation.
const NATIVE_ID: &str = "fixture-codex-conversation";
/// A later conversation selected inside the same verified Codex process.
const SWITCHED_ID: &str = "fixture-codex-switched";

/// A test source serving Codex as an official package, in place of the builtin.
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

/// Builds a Codex hook runtime whose executable is selected by this test.
pub(super) fn codex_host(program: &std::path::Path, script: &std::path::Path) -> RuntimeHost {
    codex_host_with_handler(program, script, "codex-hook-v1")
}

/// [`codex_host`] whose descriptor names the integration `handler`.
pub(super) fn codex_host_with_handler(
    program: &std::path::Path,
    script: &std::path::Path,
    handler: &str,
) -> RuntimeHost {
    let document = format!(
        r#"schema = 1
id = "pohunek.runtime.codex"
version = "1.0.0"
runtime_api = 1
requires = ["naming-launch-args-v1"]

[runtime]
id = "codex"
name = "Fixture Codex"
program = {program:?}
args = [{script:?}]
detect_manifest = "codex"
prompt_arg = true

[input]
bracketed_paste = true
submit_delay_ms = 0
text_policy = "unrestricted"

[naming]
launch_args = ["--name", "{{session_name}}"]

[resume]
supported = true
reference_kind = "id"
args = ["resume", "{{reference}}"]

[fork]
supported = true
args = ["fork", "{{reference}}"]

[native_reference]
strategy = "hook"

[integration]
handler = "{handler}"
hook_schema = "identity-subagent-v1"

[config_home]
env = "CODEX_HOME"
default = ".codex"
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

/// A launch backed by a real worker, official-shaped Codex hook and store.
pub(super) struct Rig {
    pub(super) registry: SessionRegistry,
    host: RuntimeHost,
    launcher: Arc<dyn crate::runtime::WorkerLauncher>,
    pub(super) config: SessionRegistryConfig,
    pub(super) session: SessionInfo,
    commands: fs::File,
    ack: PathBuf,
    pub(super) launches: PathBuf,
    store_path: PathBuf,
    program: PathBuf,
    script: PathBuf,
}

impl Rig {
    pub(super) async fn new(tag: &str, verified_launch: bool) -> Self {
        Self::named(tag, verified_launch, None).await
    }

    /// [`Rig::new`] for a session created with the display `name`.
    pub(super) async fn named(tag: &str, verified_launch: bool, name: Option<&str>) -> Self {
        Self::build(tag, verified_launch, name, None).await
    }

    /// [`Rig::new`] for a session launched through a profile over `codex`
    /// whose arguments are the fixture script followed by `extra_args`.
    pub(super) async fn profiled(tag: &str, extra_args: &[&str]) -> Self {
        Self::build(tag, true, None, Some(extra_args)).await
    }

    async fn build(
        tag: &str,
        verified_launch: bool,
        name: Option<&str>,
        profile_args: Option<&[&str]>,
    ) -> Self {
        let dir = temp_dir(tag);
        let commands_path = dir.join("commands.fifo");
        let commands = hook_gate(&commands_path);
        let ack = dir.join("hook.ack");
        let launch_log_path = dir.join("launches.txt");
        let script = dir.join("codex-agent.sh");
        let adapter = crate::integration::runnable_script("codex", "pohunek-agent-state.sh");
        write_executable(
            &script,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{launches}'\n\
                 printf 'env=%s\\n' \"${{TEST_LAUNCH_INPUT:-}}\" >> '{launches}'\n\
                 while read -r command reference < '{commands_path}'; do\n\
                   case \"$command\" in\n\
                     report) printf '{{\"session_id\":\"%s\"}}' \"$reference\" | sh '{adapter}' session; printf '%s\\n' \"$reference\" >> '{ack}' ;;\n\
                     exit) exit 0 ;;\n\
                   esac\n\
                 done\n",
                launches = launch_log_path.display(),
                commands_path = commands_path.display(),
                adapter = adapter.display(),
                ack = ack.display(),
            ),
        );
        let program = if verified_launch {
            let copied = dir.join("codex");
            pohunek_test_support::fs::copy_shell_image(native_supersede::bash_path(), &copied)
                .expect("copy the fixture agent image");
            copied
        } else {
            native_supersede::bash_path()
        };
        let host = codex_host(&program, &script);
        let store_path = temp_store_path(tag);
        let mut config = SessionRegistryConfig {
            shell_command: hermetic_shell(),
            stop_grace: Duration::from_millis(50),
            store_path: Some(store_path.clone()),
            ..SessionRegistryConfig::default()
        };
        let mut agent = "codex";
        if let Some(extra_args) = profile_args {
            let launch_args: Vec<String> = std::iter::once(script.display().to_string())
                .chain(extra_args.iter().map(|arg| (*arg).to_owned()))
                .collect();
            let body = format!(
                "base = \"codex\"\npackage = \"pohunek.runtime.codex\"\ndigest = \"{}\"\nprogram = {:?}\nargs = {:?}\n",
                crate::agent::host::fixture::PACKAGE_DIGEST,
                program.display().to_string(),
                launch_args
            );
            let agents = temp_store_path(tag)
                .parent()
                .expect("store parent")
                .join("agents");
            fs::create_dir_all(&agents).expect("create agents dir");
            fs::write(agents.join("codexprofile.toml"), body).expect("write profile");
            config.agents_dir = Some(agents);
            agent = "codexprofile";
        }
        let (runtime_root, state_root) = test_worker_roots(&config);
        config.supervision = Some(crate::session::test_supervision(&runtime_root, &state_root));
        config.worker_runtime_root = Some(runtime_root.clone());
        config.worker_state_root = Some(state_root.clone());
        let launcher: Arc<dyn crate::runtime::WorkerLauncher> = Arc::new(
            crate::runtime::InProcessWorkerLauncher::new(runtime_root, state_root),
        );
        let registry = Self::registry(&config, &host, &launcher);
        let session = registry
            .create(SessionNewParams {
                agent: agent.to_owned(),
                name: name.map(str::to_owned),
                cwd: Some(dir),
                ..params()
            })
            .await
            .expect("create Codex session");
        assert_eq!(
            session.native_session_id, None,
            "hook runtime starts unbound"
        );
        // The agent logs its argv line as its first act. A scenario that stops
        // the session before then would race the exec of the fixture image and
        // find no launch marker to compare against.
        wait_for_file_contains(&launch_log_path, "\n").await;
        Self {
            registry,
            host,
            launcher,
            config,
            session,
            commands,
            ack,
            launches: launch_log_path,
            store_path,
            program,
            script,
        }
    }

    /// Rebuilds the daemon over the same store with a Codex descriptor that
    /// names the integration `handler`, so the next launch is served by a
    /// different definition than the one the session was created under.
    pub(super) async fn serve_with_handler(&mut self, handler: &str) {
        self.detach_daemon().await;
        self.host = codex_host_with_handler(&self.program, &self.script, handler);
        self.adopt_daemon().await;
    }

    fn registry(
        config: &SessionRegistryConfig,
        host: &RuntimeHost,
        launcher: &Arc<dyn crate::runtime::WorkerLauncher>,
    ) -> SessionRegistry {
        SessionRegistry::new_with_runtimes_and_launcher(
            config.clone(),
            host.clone(),
            Arc::clone(launcher),
            Arc::new(ReadableHost::new()),
        )
    }

    pub(super) async fn report(&self, reference: &str) -> pohunek_worker_protocol::InspectSnapshot {
        let mut writer = &self.commands;
        writer
            .write_all(format!("report {reference}\n").as_bytes())
            .expect("signal fixture agent");
        wait_for_file_contains(&self.ack, reference).await;
        let (worker, _) = live_worker_and_identity(&self.registry, &self.session.id).await;
        wait_until(
            "Codex hook identity to enter the worker journal",
            || async {
                let snapshot = worker.inspect().await.ok()?;
                let matches = snapshot
                    .active_identity
                    .as_ref()
                    .and_then(|identity| identity.native_reference.as_deref())
                    == Some(reference);
                matches.then_some(snapshot)
            },
        )
        .await
    }

    pub(super) async fn settle(&self, snapshot: &pohunek_worker_protocol::InspectSnapshot) {
        let outcome = wait_until("daemon to settle Codex worker identity", || async {
            match Box::pin(
                self.registry
                    .apply_worker_metadata_snapshot(&self.session.id, snapshot),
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

    pub(super) fn durable_record(&self) -> crate::store::SessionRecord {
        crate::store::Store::new(self.store_path.clone())
            .load_sessions()
            .expect("load session store")
            .into_iter()
            .find(|record| record.session_id == self.session.id.0)
            .expect("durable Codex record")
    }

    pub(super) async fn detach_daemon(&mut self) {
        let report = self.registry.shutdown().await;
        assert!(report.is_quiescent(), "{report:?}");
        let entry = self
            .registry
            .inner
            .sessions
            .write()
            .await
            .remove(&self.session.id)
            .expect("live session");
        entry.cancel_runtime_watchers();
        drop(entry);
    }

    pub(super) async fn adopt_daemon(&mut self) {
        let next = Self::registry(&self.config, &self.host, &self.launcher);
        next.reconcile_workers()
            .await
            .expect("adopt live Codex worker");
        self.registry = next;
    }

    pub(super) async fn restart(&mut self) {
        self.detach_daemon().await;
        self.adopt_daemon().await;
    }

    /// The metadata store the daemon writes.
    pub(super) fn store_path(&self) -> PathBuf {
        self.store_path.clone()
    }

    /// How many times the fixture agent was launched.
    pub(super) fn launch_count(&self) -> usize {
        fs::read_to_string(&self.launches)
            .expect("launch marker")
            .lines()
            .filter(|line| line.starts_with("env="))
            .count()
    }

    /// Waits until the fixture agent was launched `count` times.
    pub(super) async fn wait_for_launches(&self, count: usize) {
        wait_until("the fixture agent to be launched", || async {
            (self.launch_count() >= count).then_some(())
        })
        .await;
        assert_eq!(self.launch_count(), count);
    }

    /// Stops the session if it runs and removes it, whatever its custody
    /// allows: a session this host does not own stays for the test to drop.
    pub(super) async fn remove_any(&self) {
        let _ = self.registry.stop(&self.session.id).await;
        self.registry.settle_transactions().await;
        let _ = self.registry.remove(&self.session.id).await;
    }

    /// The journal file of the session's current worker generation.
    fn session_journal(&self) -> PathBuf {
        self.config
            .worker_state_root
            .as_ref()
            .expect("worker state root")
            .join(&self.session.id.0)
            .join(format!(
                "{}.json",
                self.durable_record()
                    .runtime
                    .worker_id
                    .expect("recorded worker")
            ))
    }

    /// Stops the daemon's own worker metadata watcher, so no metadata apply
    /// imports the worker's snapshot below; the terminal commit under test is
    /// then the only reader of the switching evidence.
    async fn stop_metadata_watcher(&self) {
        let watcher = {
            let sessions = self.registry.inner.sessions.write().await;
            sessions
                .get(&self.session.id)
                .expect("live session")
                .runtime_watch_cancel
                .clone()
        };
        watcher.cancel();
    }

    /// Commits a terminal exit the way `record_exit` is called by the stop
    /// path (`stopped_by_user`) and by the natural-exit watcher, which retries
    /// a commit that lost a race with a concurrent change of the session.
    async fn commit_terminal_exit(&self, exit: RuntimeExit, stopped_by_user: bool) {
        wait_until(
            "the fixture session commits its terminal outcome",
            || async move {
                Box::pin(self.registry.record_exit(
                    &self.session.id,
                    exit,
                    stopped_by_user,
                    None,
                    None,
                ))
                .await
                .expect("terminal commit of the fixture session")
                .then_some(())
            },
        )
        .await;
    }

    /// Stops the session and waits for the acknowledgement of its terminal
    /// outcome, which the stop leaves to a background transaction: the worker
    /// rewrites its journal and the daemon retires the generation. A caller
    /// that corrupts or reads the journal first races that rewrite.
    pub(super) async fn finish(&self) {
        self.registry
            .stop(&self.session.id)
            .await
            .expect("stop the fixture session");
        self.registry.settle_transactions().await;
    }

    pub(super) async fn remove(&self) {
        // A copy another host claimed may hold newer work; a scenario is done
        // with it all the same.
        self.registry
            .remove_with_consent(
                &self.session.id,
                crate::session::UnconfirmedCleanup::Refuse,
                true,
            )
            .await
            .expect("retire fixture worker");
    }

    async fn refused_resume_code(&self) -> String {
        let before = self
            .registry
            .inspect(&self.session.id)
            .await
            .expect("stopped fixture session");
        let launches = fs::read_to_string(&self.launches).expect("initial launch marker");
        let error = self
            .registry
            .resume(&self.session.id)
            .await
            .expect_err("untrusted Codex identity cannot resume");
        let after = self
            .registry
            .inspect(&self.session.id)
            .await
            .expect("session remains after refusal");
        self.remove().await;
        assert_eq!(
            after
                .runtime
                .as_ref()
                .map(|runtime| runtime.runtime_generation),
            before
                .runtime
                .as_ref()
                .map(|runtime| runtime.runtime_generation),
            "refused recovery must not create a runtime generation"
        );
        assert_eq!(
            fs::read_to_string(&self.launches).expect("launch marker after refusal"),
            launches,
            "refused recovery must not launch another agent"
        );
        error.code
    }
}

#[tokio::test]
async fn a_missing_codex_hook_claim_reports_native_identity_missing() {
    let rig = Rig::new("codex-no-native-report", true).await;
    let (worker, _) = live_worker_and_identity(&rig.registry, &rig.session.id).await;
    let snapshot = worker.inspect().await.expect("worker snapshot");
    assert!(snapshot.active_identity.is_none());
    assert!(snapshot.launch_identity.is_none());
    assert!(snapshot.native_reference.is_none());
    rig.finish().await;

    assert_eq!(rig.refused_resume_code().await, "native_identity_missing");
}

#[tokio::test]
async fn an_unreadable_codex_generation_journal_is_not_classified_as_a_missing_claim() {
    let rig = Rig::new("codex-unreadable-native", true).await;
    rig.finish().await;
    let record = rig.durable_record();
    let journal = rig
        .config
        .worker_state_root
        .as_ref()
        .expect("worker state root")
        .join(&rig.session.id.0)
        .join(format!(
            "{}.json",
            record.runtime.worker_id.expect("recorded worker")
        ));
    let original = fs::read(&journal).expect("terminal worker journal");
    fs::write(&journal, b"invalid journal").expect("corrupt fixture journal");

    let error = rig
        .registry
        .resume(&rig.session.id)
        .await
        .expect_err("journal cannot prove absence");
    assert_eq!(error.code, "native_identity_evidence_unavailable");

    fs::write(&journal, original).expect("restore fixture journal");
    rig.remove().await;
}

/// The acknowledgement a stop leaves behind rewrites the worker journal: a
/// journal corrupted while that acknowledgement is still pending is replaced by
/// the worker's valid one, and a resume then finds no claim instead of an
/// unreadable journal. `finish` therefore must not return before the
/// acknowledgement is done.
#[tokio::test]
async fn finish_waits_for_the_terminal_acknowledgement_it_scheduled() {
    let rig = Rig::new("codex-finish-waits", true).await;
    let gate = rig
        .registry
        .hold_next_terminal_acknowledgement(&rig.session.id);
    let finish = rig.finish();
    tokio::pin!(finish);
    tokio::select! {
        biased;
        () = gate.entered.notified() => {}
        () = &mut finish => panic!("finish returned before the acknowledgement was held"),
    }
    tokio::select! {
        biased;
        () = &mut finish => panic!("finish returned while its acknowledgement was held"),
        () = std::future::ready(()) => {}
    }
    gate.release.notify_one();
    finish.await;

    let journal = pohunek_session_worker::Journal::new(rig.session_journal())
        .load()
        .expect("terminal worker journal");
    assert!(
        journal.terminal_acknowledged,
        "the acknowledgement reached the worker before finish returned"
    );
}

#[tokio::test]
async fn a_codex_journal_identity_without_a_verified_launch_stays_unbound() {
    let rig = Rig::new("codex-unverified-native", false).await;
    let snapshot = rig.report(NATIVE_ID).await;
    assert!(
        snapshot.launch_identity.is_none(),
        "launch remains unverified"
    );
    assert!(
        snapshot.native_reference.is_none(),
        "no launch reference promoted"
    );
    rig.settle(&snapshot).await;

    let current = rig
        .registry
        .inspect(&rig.session.id)
        .await
        .expect("inspect");
    assert_eq!(current.active_agent_session_id.as_deref(), Some(NATIVE_ID));
    assert_eq!(current.native_session_id, None);
    let durable = rig.durable_record();
    assert_eq!(durable.info.native_session_id, None);
    assert_eq!(
        durable
            .recovery
            .expect("recovery binding")
            .native_session_id,
        None,
    );
    rig.finish().await;
    assert_eq!(
        rig.refused_resume_code().await,
        "native_identity_unverified"
    );
}

#[tokio::test]
async fn an_expired_unverified_codex_claim_is_diagnosed_as_unverified_not_missing() {
    let rig = Rig::new("codex-expired-native", false).await;
    let _snapshot = rig.report(NATIVE_ID).await;
    rig.finish().await;
    // The worker keeps the report in its journal while the snapshot filters
    // the claim once its lease has lapsed. The daemon down for longer than the
    // lease must still diagnose the existing report as unverified.
    let journal = rig
        .config
        .worker_state_root
        .as_ref()
        .expect("worker state root")
        .join(&rig.session.id.0)
        .join(format!(
            "{}.json",
            rig.durable_record()
                .runtime
                .worker_id
                .expect("recorded worker")
        ));
    let mut value: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal).expect("worker journal")).expect("decode");
    let expired = (OffsetDateTime::now_utc() - time::Duration::seconds(5))
        .format(&Rfc3339)
        .expect("format expired claim expiry");
    value["active_identity"]["expires_at"] = expired.into();
    fs::write(
        &journal,
        serde_json::to_vec(&value).expect("encode journal"),
    )
    .expect("expire the journaled claim");
    let lapsed = serde_json::from_slice::<serde_json::Value>(&fs::read(&journal).expect("re-read"))
        .expect("decode lapsed journal");
    assert_eq!(
        lapsed["active_identity"]["native_reference"], NATIVE_ID,
        "the report stays journaled"
    );

    assert_eq!(
        rig.refused_resume_code().await,
        "native_identity_unverified",
        "an expired report is still evidence, never absence"
    );
}

#[tokio::test]
async fn a_verified_codex_launch_identity_survives_daemon_restart_and_resume() {
    let mut rig = Rig::new("codex-verified-native", true).await;
    let snapshot = rig.report(NATIVE_ID).await;
    assert!(
        snapshot.launch_identity.is_some(),
        "launch process verified"
    );
    assert!(
        snapshot.native_reference.is_some(),
        "worker journals native reference"
    );
    rig.settle(&snapshot).await;
    assert_eq!(
        rig.durable_record().info.native_session_id.as_deref(),
        Some(NATIVE_ID)
    );

    rig.restart().await;
    let adopted = rig
        .registry
        .inspect(&rig.session.id)
        .await
        .expect("adopted session");
    assert_eq!(adopted.native_session_id.as_deref(), Some(NATIVE_ID));
    rig.finish().await;
    rig.registry
        .resume(&rig.session.id)
        .await
        .expect("resume Codex conversation");
    wait_for_file_contains(&rig.launches, &format!("resume {NATIVE_ID}")).await;
    rig.finish().await;
    rig.remove().await;
}

#[tokio::test]
async fn a_foreign_codex_reference_is_rejected_with_a_typed_process_reason() {
    let rig = Rig::new("codex-foreign-native", true).await;
    let snapshot = rig.report(NATIVE_ID).await;
    rig.settle(&snapshot).await;
    let mut foreign = snapshot;
    let foreign_process = pohunek_worker_protocol::ProcessIdentity {
        pid: u32::MAX,
        start_identity: 1,
    };
    foreign
        .active_identity
        .as_mut()
        .expect("reported active identity")
        .process = foreign_process;
    let reference = foreign
        .native_reference
        .as_mut()
        .expect("journaled native reference");
    reference.process = foreign_process;
    reference.sequence += 1;
    reference.native_reference = SWITCHED_ID.to_owned();

    let claims = super::super::reconcile::IdentityClaims::from_snapshot(&foreign);
    let failure = super::super::reconcile::validate_identity_claims(&ReadableHost::new(), &claims)
        .expect_err("foreign process cannot claim this PTY");
    assert_eq!(
        failure.reason_and_retryability(),
        ("active_identity_process_invalid", false)
    );
    assert_eq!(
        rig.registry
            .apply_worker_metadata_snapshot(&rig.session.id, &foreign)
            .await,
        WorkerMetadataApplyOutcome::Discarded
    );
    let durable = rig.durable_record();
    rig.finish().await;
    rig.remove().await;
    assert_eq!(durable.info.native_session_id.as_deref(), Some(NATIVE_ID));
    assert_eq!(
        durable
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some(NATIVE_ID)
    );
}

#[tokio::test]
async fn a_verified_codex_conversation_switch_must_replace_the_durable_reference() {
    let mut rig = Rig::new("codex-switched-native", true).await;
    let first = rig.report(NATIVE_ID).await;
    assert!(first.launch_identity.is_some());
    rig.settle(&first).await;

    let switched = rig.report(SWITCHED_ID).await;
    assert_eq!(
        switched
            .native_reference
            .as_ref()
            .map(|reference| reference.native_reference.as_str()),
        Some(SWITCHED_ID),
        "the worker journals the launch process's latest conversation"
    );
    rig.settle(&switched).await;
    rig.restart().await;
    let adopted = rig
        .registry
        .inspect(&rig.session.id)
        .await
        .expect("adopted session");
    let durable = rig.durable_record();
    rig.finish().await;
    rig.remove().await;

    assert_eq!(adopted.native_session_id.as_deref(), Some(SWITCHED_ID));
    assert_eq!(durable.info.native_session_id.as_deref(), Some(SWITCHED_ID));
    assert_eq!(
        durable
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some(SWITCHED_ID)
    );
}

#[tokio::test]
async fn a_hook_switch_during_daemon_outage_supersedes_the_older_stored_target() {
    let mut rig = Rig::new("codex-switch-during-outage", true).await;
    let first = rig.report(NATIVE_ID).await;
    rig.settle(&first).await;
    assert_eq!(
        rig.durable_record().info.native_session_id.as_deref(),
        Some(NATIVE_ID)
    );
    let (worker, _) = live_worker_and_identity(&rig.registry, &rig.session.id).await;
    rig.detach_daemon().await;

    let mut writer = &rig.commands;
    writer
        .write_all(format!("report {SWITCHED_ID}\n").as_bytes())
        .expect("switch agent conversation while daemon is absent");
    wait_for_file_contains(&rig.ack, SWITCHED_ID).await;
    let switched = wait_until("worker to journal switch during daemon outage", || async {
        let snapshot = worker.inspect().await.ok()?;
        (snapshot
            .native_reference
            .as_ref()
            .is_some_and(|reference| reference.native_reference == SWITCHED_ID))
        .then_some(snapshot)
    })
    .await;
    assert_eq!(
        switched
            .launch_identity
            .as_ref()
            .map(|identity| identity.native_reference.as_str()),
        Some(NATIVE_ID),
        "the immutable launch claim still names the first conversation"
    );
    assert_eq!(
        rig.durable_record().info.native_session_id.as_deref(),
        Some(NATIVE_ID),
        "no daemon observed the switch"
    );
    let mut projected = rig.durable_record();
    super::super::reconcile::import_native_reference(&mut projected, &switched);
    assert_eq!(
        projected.info.native_session_id.as_deref(),
        Some(SWITCHED_ID),
        "the newer report is admissible against the older store"
    );
    drop(worker);

    rig.adopt_daemon().await;
    let adopted = rig
        .registry
        .inspect(&rig.session.id)
        .await
        .expect("adopted");
    let durable = rig.durable_record();
    assert_eq!(adopted.native_session_id.as_deref(), Some(SWITCHED_ID));
    assert_eq!(durable.info.native_session_id.as_deref(), Some(SWITCHED_ID));
    assert_eq!(
        durable
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some(SWITCHED_ID)
    );
    rig.finish().await;
    rig.registry
        .resume(&rig.session.id)
        .await
        .expect("resume switched conversation after outage");
    wait_for_file_contains(&rig.launches, &format!("resume {SWITCHED_ID}")).await;
    rig.finish().await;
    rig.remove().await;
}

/// Reads the terminal outcome the worker journaled for a natural exit.
fn journaled_exit(value: &serde_json::Value) -> RuntimeExit {
    let outcome = &value["outcome"];
    let exit_code = outcome["exit_code"]
        .as_i64()
        .and_then(|code| i32::try_from(code).ok());
    let signal = outcome["signal"].as_str().map(ToOwned::to_owned);
    RuntimeExit {
        exit_code,
        success: exit_code == Some(0) && signal.is_none(),
    }
}

/// Rewrites the live worker's journal into the shape a previous release
/// journaled: no separately journaled native reference, and when
/// `keep_schema` is `false` also no delivered hook schema, so the daemon
/// re-projects the volatile claim with the schema of the session's pinned
/// runtime. The switch of the verified launch process survives only as the
/// leased active-identity claim.
fn write_legacy_journal(
    journal: &std::path::Path,
    keep_schema: bool,
    patch: impl FnOnce(&mut serde_json::Value),
) {
    let mut value: serde_json::Value =
        serde_json::from_slice(&fs::read(journal).expect("worker journal")).expect("decode");
    value["native_reference_claim"] = serde_json::Value::Null;
    if !keep_schema {
        value["hook_schema"] = serde_json::Value::Null;
    }
    patch(&mut value);
    fs::write(
        journal,
        serde_json::to_vec(&value).expect("encode legacy journal"),
    )
    .expect("persist legacy journal");
}

/// Runs a fixture conversation switch that the daemon never imported, joined
/// by the fixture agent's natural exit, and hands the rig to the caller with
/// the worker's controller lease released.
///
/// The lease release is how a generated worker cannot be asked: once the sole
/// controller is released, every control request of the held connection fails
/// its lease validation, so the terminal commit under test reads the worker's
/// journal as its only evidence. The daemon's own metadata watcher is stopped
/// before the switch is reported, so no metadata apply imports it first.
///
/// `patch` adjusts the journaled claim before the legacy rewrite, and
/// `keep_schema` controls whether the delivered hook schema id stays in the
/// journal. Returns the journaled terminal outcome with its decoded journal,
/// so a test can restore patched claim fields before the removal proof.
type LegacySwitch = (Rig, serde_json::Value, RuntimeExit);

async fn switched_legacy_session(
    tag: &str,
    keep_schema: bool,
    patch: impl FnOnce(&mut serde_json::Value),
) -> LegacySwitch {
    let rig = Rig::new(tag, true).await;
    let first = rig.report(NATIVE_ID).await;
    rig.settle(&first).await;
    assert_eq!(
        rig.durable_record().info.native_session_id.as_deref(),
        Some(NATIVE_ID)
    );
    rig.stop_metadata_watcher().await;
    let _switched = rig.report(SWITCHED_ID).await;
    assert_eq!(
        rig.durable_record().info.native_session_id.as_deref(),
        Some(NATIVE_ID),
        "the daemon has not imported the switch before the terminal commit"
    );

    // The fixture agent's shell exits; the current worker journals its
    // terminal outcome with the promoted reference of the switch still in
    // memory before the test rewrites the journal into the previous shape.
    let mut writer = &rig.commands;
    writer
        .write_all(b"exit\n")
        .expect("signal fixture agent exit");
    let journal = rig.session_journal();
    wait_until("the worker to journal the fixture agent's exit", || async {
        let bytes = fs::read(&journal).ok()?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        value["phase"]
            .as_str()
            .filter(|phase| *phase == "terminal")
            .map(|_| ())
    })
    .await;

    let value: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal).expect("terminal journal")).expect("decode");
    assert_eq!(
        value["active_identity"]["native_reference"].as_str(),
        Some(SWITCHED_ID),
        "the volatile claim of the switch is journaled"
    );
    write_legacy_journal(&journal, keep_schema, patch);
    let exit = journaled_exit(&value);

    let (worker, _) = live_worker_and_identity(&rig.registry, &rig.session.id).await;
    worker
        .release_controller()
        .await
        .expect("release the fixture controller lease");
    assert!(
        worker.inspect().await.is_err(),
        "a released controller lease leaves the worker unaskable"
    );
    (rig, value, exit)
}

/// Asserts that a terminal commit of a legacy journal adopted the switched
/// conversation, then that resume relaunches from it.
async fn assert_resume_recovered_switched(rig: &Rig) {
    let durable = rig.durable_record();
    rig.registry
        .resume(&rig.session.id)
        .await
        .expect("resume the native recovery target");
    wait_for_file_contains(&rig.launches, &format!("resume {SWITCHED_ID}")).await;
    rig.finish().await;
    let recovered = rig
        .registry
        .inspect(&rig.session.id)
        .await
        .expect("recovered session before removal");
    rig.remove().await;
    assert_eq!(durable.info.native_session_id.as_deref(), Some(SWITCHED_ID));
    assert_eq!(
        durable
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some(SWITCHED_ID),
        "the durable resume binding names the switched conversation"
    );
    assert_eq!(
        recovered.native_session_id.as_deref(),
        Some(SWITCHED_ID),
        "the recovered session relaunched from the switched conversation"
    );
}

/// A previous-release worker keeps a mid-session conversation switch only as
/// the leased active-identity claim of its journal. Its controller lease was
/// released, so the stop's final commit reads that journal as its only
/// evidence, and resume relaunches the switched conversation, never the
/// conversation the daemon last imported.
#[tokio::test]
async fn an_unreported_legacy_switch_survives_the_explicit_stop() {
    let (rig, _value, exit) =
        switched_legacy_session("codex-legacy-switch-stop", true, |_| {}).await;

    assert!(
        rig.registry.stop(&rig.session.id).await.is_err(),
        "the unaskable worker cannot answer its stop RPC"
    );
    Box::pin(rig.commit_terminal_exit(exit, true)).await;
    let stopped = rig
        .registry
        .inspect(&rig.session.id)
        .await
        .expect("stopped fixture session");
    assert_eq!(
        stopped.native_session_id.as_deref(),
        Some(SWITCHED_ID),
        "the stop's terminal commit imports the journaled switch"
    );

    assert_resume_recovered_switched(&rig).await;
}

/// The same final commit as the explicit stop, for a natural exit, with a
/// journal that names no hook schema: the fallback claim is validated with
/// the schema of the session's pinned runtime.
#[tokio::test]
async fn an_unreported_legacy_switch_survives_the_natural_exit() {
    let (rig, _value, exit) =
        switched_legacy_session("codex-legacy-switch-exit", false, |_| {}).await;

    Box::pin(rig.commit_terminal_exit(exit, false)).await;
    let ended = rig
        .registry
        .inspect(&rig.session.id)
        .await
        .expect("ended fixture session");
    assert_eq!(
        ended.native_session_id.as_deref(),
        Some(SWITCHED_ID),
        "the natural exit's final commit imports the journaled switch"
    );

    assert_resume_recovered_switched(&rig).await;
}

/// Restores the journaled claim's process to the journal child it named, so a
/// claim field patched by a negative scenario reads as valid journal evidence
/// again before the removal proves its journal.
fn restore_claim_child_process(value: &mut serde_json::Value) {
    value["active_identity"]["process"] = value["child"].clone();
}

/// A claim of another process than the verified launch process never
/// promotes the durable recovery target, not even through the last commit of
/// the stopped runtime.
#[tokio::test]
async fn a_terminal_stop_never_imports_a_foreign_switch_process() {
    let (rig, _value, exit) =
        switched_legacy_session("codex-legacy-switch-foreign-stop", true, |value| {
            value["active_identity"]["process"]["pid"] = 999.into();
            value["active_identity"]["process"]["start_identity"] = "9990".into();
        })
        .await;

    let snapshot = rig
        .registry
        .generation_journal_snapshot(&rig.durable_record())
        .await
        .expect("patched foreign-process journal remains readable");
    assert_eq!(
        snapshot
            .active_identity
            .expect("foreign claim remains in the journal")
            .process
            .pid,
        999,
    );

    assert!(
        rig.registry.stop(&rig.session.id).await.is_err(),
        "the unaskable worker cannot answer its stop RPC"
    );
    Box::pin(rig.commit_terminal_exit(exit, true)).await;

    let durable = rig.durable_record();
    assert_eq!(
        durable.info.native_session_id.as_deref(),
        Some(NATIVE_ID),
        "a foreign-process switch never promotes the recovery target"
    );
    assert_eq!(
        durable
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some(NATIVE_ID)
    );

    let journal = rig.session_journal();
    write_legacy_journal(&journal, true, restore_claim_child_process);
    rig.remove().await;
}

/// A claim whose sequence is older than the accepted report of the same
/// worker process never promotes the durable recovery target, not even
/// through the last commit of the stopped runtime.
#[tokio::test]
async fn a_terminal_stop_never_imports_a_stale_switch() {
    let (rig, _value, exit) =
        switched_legacy_session("codex-legacy-switch-stale-stop", true, |value| {
            value["active_identity"]["sequence"] = 0.into();
        })
        .await;

    assert!(
        rig.registry.stop(&rig.session.id).await.is_err(),
        "the unaskable worker cannot answer its stop RPC"
    );
    Box::pin(rig.commit_terminal_exit(exit, true)).await;

    let durable = rig.durable_record();
    assert_eq!(
        durable.info.native_session_id.as_deref(),
        Some(NATIVE_ID),
        "a stale switch never promotes the recovery target"
    );
    assert_eq!(
        durable
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some(NATIVE_ID)
    );
    rig.remove().await;
}
