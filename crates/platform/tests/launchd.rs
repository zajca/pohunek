//! Exercises the launchd backends against the real `gui/<uid>` domain.
//!
//! Every test derives its own namespace from a fresh temporary directory, so
//! labels never collide with a real installation or a parallel test, and a
//! drop guard boots out every label the test created. The daemon agent tests
//! use a temporary `LaunchAgents` directory; production passes
//! `~/Library/LaunchAgents`, which these tests never touch.
//!
//! The tests are not ignored: the macOS CI job runs them, and a missing GUI
//! domain fails them instead of skipping.
#![cfg(target_os = "macos")]

// Rust guideline compliant 2026-10-13

use std::collections::BTreeMap;
use std::future::Future;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use pohunek_platform::process::{
    HostInspector, ProcessIdentity, ProcessInspector as _, StartIdentity,
};
use pohunek_platform::supervisor::launchd::{job_path_sources, LaunchdDaemon, LaunchdSupervisor};
use pohunek_platform::supervisor::{
    DaemonSupervisor as _, Error, JobDefinition, JobExit, JobLogs, JobSpec, Namespace,
    RestartPolicy, ServiceId, ServiceObservation, ServiceState, Supervisor as _, WorkerKey,
};
use pohunek_test_support::wait;

mod support;

/// Deadline of one `launchctl` command; generous for loaded CI runners.
const COMMAND_DEADLINE: Duration = Duration::from_secs(30);

/// Longest wait for launchd to spawn a job's process.
const SPAWN_WAIT: Duration = Duration::from_secs(30);

/// launchd's reap margin after `ExitTimeOut`, mirrored from the backend.
const ABSENCE_MARGIN: Duration = Duration::from_secs(5);

/// Delay between observation polls.
const POLL: Duration = Duration::from_millis(100);

/// Start, inspect and retire cycles that give a concurrent inspection repeated
/// chances to land between a job's bootout and its definition removal.
const RETIRE_RACE_CYCLES: usize = 20;

/// uid far outside the range macOS assigns, so `gui/<uid>` never exists.
const ABSENT_UID: u32 = 4_000_000;

/// Worker that runs until launchd stops it.
const SLEEPING_WORKER: &str = "/bin/sleep 600 & wait";

/// Worker whose process exits on its own shortly after it starts.
///
/// Three seconds leave the 100 ms observation poll ample time to see it run.
/// The background job keeps `bash` itself as the main process; a lone simple
/// command would be `exec`ed and no longer match the definition's executable.
const EXITING_WORKER: &str = "/bin/sleep 3 & wait";

/// Worker that ends with the status the test writes into `$HOME/go`.
///
/// It holds still until the file is non-empty, so the exit watch is armed
/// before the process can end. The file is published by rename, and the loop
/// runs inside the job, not in the test.
const TRIGGERED_WORKER: &str =
    r#"while [ ! -s "$HOME/go" ]; do /bin/sleep 0.1; done; exit "$(cat "$HOME/go")""#;

/// Worker that leaves an orphaned copy of itself for launchd to adopt.
///
/// The inner subshell is a fork of `bash` with the worker's argv and never
/// `exec`s (the trailing `true` prevents it); its parent subshell exits, so
/// launchd (PID 1) adopts it and two processes match one job.
const DUPLICATED_WORKER: &str = "( ( /bin/sleep 600; true ) & ); /bin/sleep 600 & wait";

/// Worker that ignores `SIGTERM` and keeps a child in its process group.
const STUBBORN_WORKER: &str = "trap '' TERM; /bin/sleep 600 & wait";

fn uid() -> u32 {
    nix::unistd::getuid().as_raw()
}

fn launchctl(arguments: &[&str]) -> std::process::ExitStatus {
    // Empty environment and `/` as the working directory, like the backend's
    // own launchctl runner: the tool addresses launchd through the mach bootstrap
    // port, not through any variable.
    Command::new("/bin/launchctl")
        .env_clear()
        .current_dir("/")
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("launchctl runs")
}

/// Fails the test unless the per-user GUI domain exists.
fn require_gui_domain() {
    let domain = format!("gui/{}", uid());
    assert!(
        launchctl(&["print", &domain]).success(),
        "launchd domain {domain} is unavailable; these tests need a logged-in GUI session"
    );
}

/// One test's namespace, directories, and cleanup.
struct Fixture {
    root: PathBuf,
    namespace: Namespace,
    definitions: PathBuf,
    logs: PathBuf,
    supervisor: LaunchdSupervisor,
    /// Labels loaded outside the supervisor, booted out on drop.
    extra_labels: Vec<String>,
    _temporary: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        require_gui_domain();
        let temporary = pohunek_test_support::tempdir().expect("temporary directory");
        // `/var` is a symlink on macOS; trusted directories never follow one.
        let root = std::fs::canonicalize(temporary.path()).expect("canonical root");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
            .expect("private root");
        let namespace = Namespace::derive(uid(), &root.join("state"), &root.join("runtime"));
        let definitions = root.join("state/pohunek/launchd");
        let logs = root.join("logs/launchd");
        let supervisor = LaunchdSupervisor::new(
            namespace.clone(),
            uid(),
            definitions.clone(),
            logs.clone(),
            COMMAND_DEADLINE,
        )
        .expect("valid supervisor");
        Self {
            root,
            namespace,
            definitions,
            logs,
            supervisor,
            extra_labels: Vec::new(),
            _temporary: temporary,
        }
    }

    fn worker(&self, key: &WorkerKey, script: &str, exit_timeout: Duration) -> JobDefinition {
        JobDefinition::new(JobSpec {
            executable: PathBuf::from("/bin/bash"),
            arguments: vec![
                "-c".to_owned(),
                script.to_owned(),
                "pohunek-test-worker".to_owned(),
                "--session-id".to_owned(),
                key.session_id().to_owned(),
                "--worker-generation".to_owned(),
                key.generation().to_owned(),
            ],
            environment: BTreeMap::from([(
                "HOME".to_owned(),
                self.root.to_str().expect("UTF-8 root").to_owned(),
            )]),
            working_directory: self.root.clone(),
            logs: Some(self.supervisor.worker_logs(key)),
            start_timeout: Duration::from_secs(10),
            exit_timeout,
            restart: RestartPolicy::Never,
            open_files: 1_024,
        })
        .expect("valid worker definition")
    }

    fn definition_path(&self, key: &WorkerKey) -> PathBuf {
        self.definitions
            .join(format!("{}.plist", self.namespace.worker_label(key)))
    }

    /// Writes a plist into the definitions directory and optionally loads it.
    fn plant(&mut self, file_name: &str, contents: &[u8], load: Option<&str>) {
        // The supervisor creates its private definitions directory only when
        // it first registers a job, so a plant before that creates it `0700`.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.definitions)
            .expect("definitions directory created");
        let path = self.definitions.join(file_name);
        std::fs::write(&path, contents).expect("definition written");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("definition mode set");
        if let Some(label) = load {
            self.extra_labels.push(label.to_owned());
            let domain = format!("gui/{}", uid());
            let status = launchctl(&["bootstrap", &domain, path.to_str().expect("UTF-8 path")]);
            assert!(status.success(), "bootstrap of {label} failed: {status}");
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let mut labels = self.extra_labels.clone();
        if let Ok(entries) = std::fs::read_dir(&self.definitions) {
            for entry in entries.flatten() {
                if let Some(label) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_suffix(".plist"))
                {
                    labels.push(label.to_owned());
                }
            }
        }
        for label in labels {
            // Teardown only: an already absent label is the desired state.
            let _status = launchctl(&["bootout", &format!("gui/{}/{label}", uid())]);
        }
    }
}

fn key(session: &str, generation: &str) -> WorkerKey {
    WorkerKey::new(session, generation).expect("valid worker key")
}

fn plist_document(label: &str, program: &[&str]) -> Vec<u8> {
    let mut job = plist::Dictionary::new();
    job.insert("Label".to_owned(), plist::Value::String(label.to_owned()));
    job.insert(
        "ProgramArguments".to_owned(),
        plist::Value::Array(
            program
                .iter()
                .map(|value| plist::Value::String((*value).to_owned()))
                .collect(),
        ),
    );
    job.insert("RunAtLoad".to_owned(), plist::Value::Boolean(true));
    job.insert(
        "ExitTimeOut".to_owned(),
        plist::Value::Integer(plist::Integer::from(2_u64)),
    );
    let mut bytes = Vec::new();
    plist::Value::Dictionary(job)
        .to_writer_xml(&mut bytes)
        .expect("plist renders");
    bytes
}

/// Polls `inspect` until the observation satisfies `ready`.
async fn wait_for<F>(
    mut inspect: impl FnMut() -> F,
    ready: impl Fn(&ServiceObservation) -> bool,
) -> ServiceObservation
where
    F: Future<Output = Result<ServiceObservation, Error>>,
{
    let deadline = Instant::now() + SPAWN_WAIT;
    loop {
        match inspect().await {
            Ok(observation) if ready(&observation) => return observation,
            Ok(_) | Err(Error::Race { .. }) => {}
            Err(error) => panic!("inspection failed: {error}"),
        }
        assert!(
            Instant::now() < deadline,
            "job never reached the expected state"
        );
        tokio::time::sleep(POLL).await;
    }
}

fn running(observation: &ServiceObservation) -> bool {
    observation.state == ServiceState::Running && observation.process.is_some()
}

async fn wait_gone(identities: &[ProcessIdentity], deadline: Instant) {
    let inspector = HostInspector::new();
    loop {
        let alive = identities
            .iter()
            .filter(|identity| inspector.is_running(**identity).expect("liveness"))
            .count();
        if alive == 0 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{alive} job processes outlived retirement"
        );
        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test]
async fn start_inspect_and_retire_one_worker() {
    let fixture = Fixture::new();
    let key = key("s-1001", "abcd2345");
    let id = key.service_id();
    let definition = fixture.worker(&key, SLEEPING_WORKER, Duration::from_secs(5));

    fixture
        .supervisor
        .start(&id, &definition)
        .await
        .expect("worker starts");
    let observation = wait_for(|| fixture.supervisor.inspect(&id), running).await;
    assert_eq!(observation.id, id);
    assert_eq!(observation.definition, Some(definition.facts()));
    let process = observation.process.expect("running worker has a process");
    let inspector = HostInspector::new();
    assert_eq!(inspector.parent_pid(process.pid).expect("parent"), Some(1));

    let path = fixture.definition_path(&key);
    let mode = |path: &Path| {
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&fixture.definitions), 0o700);
    assert_eq!(mode(&fixture.logs), 0o700);

    // A second start of a loaded generation never rewrites its definition.
    let before = std::fs::read(&path).expect("definition readable");
    let other = fixture.worker(&key, "/bin/sleep 700 & wait", Duration::from_secs(5));
    assert!(matches!(
        fixture.supervisor.start(&id, &other).await,
        Err(Error::AlreadyRegistered(registered)) if registered == id
    ));
    assert_eq!(std::fs::read(&path).expect("definition readable"), before);

    fixture
        .supervisor
        .retire(&id)
        .await
        .expect("worker retires");
    assert!(matches!(
        fixture.supervisor.inspect(&id).await,
        Err(Error::NotFound(missing)) if missing == id
    ));
    wait_gone(&[process], Instant::now() + ABSENCE_MARGIN).await;
    assert!(!path.exists(), "definition removed on retirement");
    let logs = fixture.supervisor.worker_logs(&key);
    assert!(
        !logs.stdout.exists() && !logs.stderr.exists(),
        "logs removed"
    );
    assert!(matches!(
        fixture.supervisor.retire(&id).await,
        Err(Error::NotFound(_))
    ));
}

/// Kills and reaps a spawned test child on drop so a failing assertion never
/// leaks a process.
struct KillChild(std::process::Child);

impl Drop for KillChild {
    fn drop(&mut self) {
        let _killed = self.0.kill();
        let _status = self.0.wait();
    }
}

fn write_retirement_record(fixture: &Fixture, key: &WorkerKey, body: &str) -> PathBuf {
    let label = fixture.namespace.worker_label(key);
    let path = fixture.definitions.join(format!(".{label}.retirement"));
    std::fs::write(&path, body).expect("retirement record written");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("private retirement record");
    path
}

async fn assert_stopping_and_refused(
    fixture: &Fixture,
    id: &ServiceId,
    definition: &JobDefinition,
    expected_definition: Option<&pohunek_platform::supervisor::DefinitionFacts>,
) {
    let observation = fixture
        .supervisor
        .inspect(id)
        .await
        .expect("pending retirement is visible as stopping");
    assert_eq!(observation.id, *id);
    assert_eq!(observation.state, ServiceState::Stopping);
    assert_eq!(observation.process, None);
    assert_eq!(observation.definition.as_ref(), expected_definition);
    let discovered = fixture
        .supervisor
        .discover()
        .await
        .expect("lenient discovery includes stopping worker");
    assert!(discovered
        .iter()
        .any(|obs| obs.id == *id && obs.state == ServiceState::Stopping));
    let strict = fixture
        .supervisor
        .discover_strict()
        .await
        .expect("strict discovery includes stopping worker");
    assert!(strict
        .iter()
        .any(|obs| obs.id == *id && obs.state == ServiceState::Stopping));
    assert!(matches!(
        fixture.supervisor.start(id, definition).await,
        Err(Error::AlreadyRegistered(registered)) if registered == *id
    ));
}

async fn assert_rejected_record_case(
    fixture: &Fixture,
    key: &WorkerKey,
    healthy_id: &ServiceId,
    body: &str,
    mode: u32,
    expect_operation_error: bool,
) {
    let id = key.service_id();
    let definition = fixture.worker(key, SLEEPING_WORKER, Duration::from_secs(5));
    let record = write_retirement_record(fixture, key, body);
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(mode)).expect("record mode");
    let check_err = |result: Result<(), Error>, op: &'static str| match result {
        Err(Error::Operation { operation, .. }) if expect_operation_error => {
            assert_eq!(operation, op);
        }
        Err(Error::InvalidData { operation, .. }) if !expect_operation_error => {
            assert_eq!(operation, op);
        }
        other => panic!("unexpected result for {op} (mode {mode:#o}): {other:?}"),
    };
    check_err(fixture.supervisor.inspect(&id).await.map(|_| ()), "inspect");
    check_err(fixture.supervisor.start(&id, &definition).await, "start");
    let discovered = fixture
        .supervisor
        .discover()
        .await
        .expect("lenient discovery skips rejected record and returns healthy worker");
    assert!(discovered.iter().any(|obs| obs.id == *healthy_id));
    assert!(discovered.iter().all(|obs| obs.id != id));
    assert!(matches!(
        fixture.supervisor.discover_strict().await,
        Err(Error::InvalidData {
            operation: "discover",
            ..
        })
    ));
    check_err(fixture.supervisor.retire(&id).await, "retire");
    assert!(record.exists(), "rejected record stays in place");
    std::fs::remove_file(&record).expect("cleanup rejected record");
}

async fn assert_corrupt_record_fails_closed(fixture: &Fixture, key: &WorkerKey) {
    let healthy = self::key("s-2924", "aaaa2345");
    let healthy_id = healthy.service_id();
    let healthy_def = fixture.worker(&healthy, SLEEPING_WORKER, Duration::from_secs(5));
    fixture
        .supervisor
        .start(&healthy_id, &healthy_def)
        .await
        .expect("healthy worker starts");
    wait_for(|| fixture.supervisor.inspect(&healthy_id), running).await;

    // Plant a valid `<label>.plist` alongside each rejected retirement record
    // so discovery must exclude the key rather than aborting inside `inspect`.
    let label = fixture.namespace.worker_label(key);
    let plist_path = fixture.definition_path(key);
    std::fs::write(&plist_path, plist_document(&label, &["/bin/sleep", "600"]))
        .expect("valid plist written");
    std::fs::set_permissions(&plist_path, std::fs::Permissions::from_mode(0o600))
        .expect("private plist");

    assert_rejected_record_case(
        fixture,
        key,
        &healthy_id,
        "not a retirement record\n",
        0o600,
        false,
    )
    .await;
    let valid_body = format!(
        "pohunek-launchd-retirement 1\nlabel {label}\nexit_timeout_ms 2000\nmember 42 100\n"
    );
    assert_rejected_record_case(fixture, key, &healthy_id, &valid_body, 0o644, true).await;

    assert!(plist_path.exists(), "plist stays in place");
    std::fs::remove_file(&plist_path).expect("cleanup valid plist");
    fixture
        .supervisor
        .retire(&healthy_id)
        .await
        .expect("healthy worker retires");
}

#[tokio::test]
async fn retire_finishes_a_durably_recorded_survivor_skips_reused_pids_and_rejects_corrupt_state() {
    let fixture = Fixture::new();
    let inspector = HostInspector::new();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&fixture.definitions)
        .expect("definitions directory created");

    // R1: a survivor recorded before an interrupted retirement is ended by the
    // next `retire` even when the launchd job is already absent.
    let interrupted = key("s-2924", "aaaa2342");
    let interrupted_id = interrupted.service_id();
    let interrupted_label = fixture.namespace.worker_label(&interrupted);
    let mut survivor_child = KillChild(
        Command::new("/bin/sleep")
            .arg("600")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn survivor"),
    );
    let survivor = inspector
        .identity(survivor_child.0.id())
        .expect("read survivor identity")
        .expect("survivor alive");
    let record_path = write_retirement_record(
        &fixture,
        &interrupted,
        &format!(
            "pohunek-launchd-retirement 1\nlabel {interrupted_label}\nexit_timeout_ms 2000\nmember {} {}\n",
            survivor.pid,
            survivor.start_identity.get()
        ),
    );
    let interrupted_def = fixture.worker(&interrupted, SLEEPING_WORKER, Duration::from_secs(5));
    assert_stopping_and_refused(&fixture, &interrupted_id, &interrupted_def, None).await;
    fixture
        .supervisor
        .retire(&interrupted_id)
        .await
        .expect("resumed retirement finishes recorded survivor");
    let _status = survivor_child.0.wait().expect("reap survivor");
    assert!(!record_path.exists(), "durable record removed after exit");
    assert!(matches!(
        fixture.supervisor.inspect(&interrupted_id).await,
        Err(Error::NotFound(missing)) if missing == interrupted_id
    ));

    // R2: a live process whose PID matches but start identity differs is skipped.
    let reused = key("s-2924", "aaaa2343");
    let reused_id = reused.service_id();
    let reused_label = fixture.namespace.worker_label(&reused);
    let bystander_child = KillChild(
        Command::new("/bin/sleep")
            .arg("600")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn bystander"),
    );
    let bystander = inspector
        .identity(bystander_child.0.id())
        .expect("read bystander identity")
        .expect("bystander alive");
    let reused_record = write_retirement_record(
        &fixture,
        &reused,
        &format!(
            "pohunek-launchd-retirement 1\nlabel {reused_label}\nexit_timeout_ms 2000\nmember {} {}\n",
            bystander.pid,
            bystander.start_identity.get().wrapping_add(1)
        ),
    );
    fixture
        .supervisor
        .retire(&reused_id)
        .await
        .expect("retirement skips reused PID");
    assert!(
        inspector.is_running(bystander).expect("bystander liveness"),
        "reused PID must never be signalled"
    );
    assert!(!reused_record.exists(), "record removed after skipping");
    drop(bystander_child);

    // R4: a corrupt record fails closed across inspect, start, strict
    // discovery, and retire without removing the record.
    assert_corrupt_record_fails_closed(&fixture, &key("s-2924", "aaaa2344")).await;
}

/// Sends `SIGKILL` to `identity` on drop if it is still running so a failed
/// assertion never leaks a detached test child.
struct KillIdentity(ProcessIdentity);

impl Drop for KillIdentity {
    fn drop(&mut self) {
        let inspector = HostInspector::new();
        if inspector.is_running(self.0).unwrap_or(false) {
            if let Ok(pid) = i32::try_from(self.0.pid) {
                let _killed = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
    }
}

async fn wait_for_ready_child(
    inspector: &HostInspector,
    main_pid: u32,
    ready: &Path,
) -> ProcessIdentity {
    wait::wait_until("worker child armed SIGTERM trap", || async {
        if !ready.exists() {
            return None;
        }
        let children = inspector.descendants(main_pid).expect("descendants");
        let child = children.first()?;
        assert_eq!(
            child.pgid, main_pid,
            "the child shares the job's process group"
        );
        Some(child.identity())
    })
    .await
}

async fn wait_until_absent(target: &str, label: &str) {
    let description = format!("bootout to unload {label}");
    wait::wait_until(&description, || async {
        let status = tokio::process::Command::new("/bin/launchctl")
            .env_clear()
            .current_dir("/")
            .args(["print", target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await
            .expect("launchctl runs");
        (status.code() == Some(113)).then_some(())
    })
    .await;
}

#[tokio::test]
async fn interrupted_retire_after_bootout_stays_stopping_until_next_retire_kills_survivor() {
    let fixture = Fixture::new();
    let key = key("s-2924", "aaab2345");
    let id = key.service_id();
    let label = fixture.namespace.worker_label(&key);
    let ready = fixture.root.join("child-ready");
    // The main process exits immediately on `SIGTERM` so `bootout` completes
    // promptly while the child (inheriting `SIG_IGN` across `exec`) stays
    // alive until `ExitTimeOut` elapses and `end_group` sends `SIGKILL`.
    let script = format!(
        r#"/bin/sh -c "trap '' TERM; printf ok > '{}.tmp' && mv '{}.tmp' '{}'; exec /bin/sleep 600" & wait"#,
        ready.display(),
        ready.display(),
        ready.display()
    );
    // Generous margin so `first retire` cannot race `wait_until_absent` on a
    // loaded CI runner; the first retire exits `bootout` immediately on
    // `SIGTERM`, so only the second retire waits this span.
    let exit_timeout = Duration::from_secs(15);
    let definition = fixture.worker(&key, &script, exit_timeout);
    fixture
        .supervisor
        .start(&id, &definition)
        .await
        .expect("worker starts");
    let main = wait_for(|| fixture.supervisor.inspect(&id), running)
        .await
        .process
        .expect("running worker has a process");
    let inspector = HostInspector::new();
    let child = wait_for_ready_child(&inspector, main.pid, &ready).await;
    let _child_guard = KillIdentity(child);

    let domain_target = format!("gui/{}/{label}", uid());
    let interrupted = tokio::select! {
        result = fixture.supervisor.retire(&id) => {
            panic!("first retire completed before interruption: {result:?}");
        }
        () = wait_until_absent(&domain_target, &label) => true,
    };
    assert!(interrupted);

    let record_path = fixture.definitions.join(format!(".{label}.retirement"));
    let definition_path = fixture.definition_path(&key);
    assert!(
        inspector.is_running(child).expect("child liveness"),
        "SIGTERM-ignoring survivor must stay alive after interrupted retire"
    );
    assert!(record_path.exists(), "durable retirement record remains");
    assert!(definition_path.exists(), "definition plist remains");

    let facts = definition.facts();
    assert_stopping_and_refused(&fixture, &id, &definition, Some(&facts)).await;

    // The second retire reads the durable record, kills the survivor with
    // `SIGKILL`, and removes the record, plist, and logs.
    fixture
        .supervisor
        .retire(&id)
        .await
        .expect("second retire finishes survivor");
    wait_gone(&[main, child], Instant::now() + ABSENCE_MARGIN).await;
    assert!(!record_path.exists(), "durable retirement record removed");
    assert!(!definition_path.exists(), "definition plist removed");
    let logs = fixture.supervisor.worker_logs(&key);
    assert!(
        !logs.stdout.exists() && !logs.stderr.exists(),
        "logs removed"
    );
    assert!(matches!(
        fixture.supervisor.inspect(&id).await,
        Err(Error::NotFound(missing)) if missing == id
    ));
    assert!(fixture
        .supervisor
        .discover_strict()
        .await
        .expect("strict discovery is empty after retirement")
        .is_empty());
}

#[tokio::test]
async fn inspecting_a_worker_while_it_retires_never_reports_invalid_data() {
    let fixture = Fixture::new();
    let key = key("s-1002", "abcd2345");
    let id = key.service_id();
    let definition = fixture.worker(&key, SLEEPING_WORKER, Duration::from_secs(5));

    // Retirement boots the job out before it removes the definition, so an
    // inspection between the two sees a vanished job, never an invalid one.
    // Each cycle gives the inspection another chance to land in that window.
    for _ in 0..RETIRE_RACE_CYCLES {
        fixture
            .supervisor
            .start(&id, &definition)
            .await
            .expect("worker starts");
        wait_for(|| fixture.supervisor.inspect(&id), running).await;

        let inspecting = async {
            loop {
                match fixture.supervisor.inspect(&id).await {
                    Ok(_) | Err(Error::Race { .. }) => {}
                    Err(Error::NotFound(missing)) => {
                        assert_eq!(missing, id);
                        return;
                    }
                    Err(error) => panic!("inspection during retirement failed: {error}"),
                }
            }
        };
        // A failed retire panics inside the join instead of leaving the
        // inspection loop waiting for a job that never goes away.
        let retiring = async {
            fixture
                .supervisor
                .retire(&id)
                .await
                .expect("worker retires");
        };
        tokio::join!(retiring, inspecting);
    }
}

#[tokio::test]
async fn a_loaded_worker_without_its_definition_is_invalid_data() {
    let mut fixture = Fixture::new();
    let key = key("s-1002", "abcd2347");
    let id = key.service_id();
    // The definition is removed below, so the drop guard needs the label to
    // boot the job out when an assertion fails before the retirement.
    fixture
        .extra_labels
        .push(fixture.namespace.worker_label(&key));
    let definition = fixture.worker(&key, SLEEPING_WORKER, Duration::from_secs(5));

    fixture
        .supervisor
        .start(&id, &definition)
        .await
        .expect("worker starts");
    wait_for(|| fixture.supervisor.inspect(&id), running).await;
    std::fs::remove_file(fixture.definition_path(&key)).expect("definition removed");

    // The job stays loaded, so the missing definition is damage, not a
    // vanished job.
    let inspected = fixture.supervisor.inspect(&id).await;
    assert!(
        matches!(
            inspected,
            Err(Error::InvalidData {
                operation: "inspect",
                ..
            })
        ),
        "a loaded job without a definition is invalid data: {inspected:?}"
    );
    fixture
        .supervisor
        .retire(&id)
        .await
        .expect("worker retires");
}

#[tokio::test]
async fn an_exited_worker_stays_loaded_without_a_process_and_is_never_proven_ended() {
    let fixture = Fixture::new();
    let key = key("s-1002", "abcd2346");
    let id = key.service_id();
    let definition = fixture.worker(&key, EXITING_WORKER, Duration::from_secs(5));

    fixture
        .supervisor
        .start(&id, &definition)
        .await
        .expect("worker starts");
    wait_for(|| fixture.supervisor.inspect(&id), running).await;
    let observation = wait_for(
        || fixture.supervisor.inspect(&id),
        |observation| observation.process.is_none(),
    )
    .await;

    // launchd keeps the label loaded after the process exits and does not
    // say so; a loaded label without a process is never `Stopped`.
    assert_eq!(observation.state, ServiceState::Unknown);
    assert_eq!(observation.definition, Some(definition.facts()));
    fixture
        .supervisor
        .retire(&id)
        .await
        .expect("worker retires");
    assert!(matches!(
        fixture.supervisor.inspect(&id).await,
        Err(Error::NotFound(missing)) if missing == id
    ));
}

#[tokio::test]
async fn discovery_ignores_foreign_other_namespace_and_malformed_definitions() {
    let mut fixture = Fixture::new();
    let own = key("s-2001", "efgh2345");
    let own_id = own.service_id();
    let definition = fixture.worker(&own, SLEEPING_WORKER, Duration::from_secs(5));
    fixture
        .supervisor
        .start(&own_id, &definition)
        .await
        .expect("worker starts");

    let foreign = format!("com.example.pohunek-test.{}", fixture.namespace);
    fixture.plant(
        &format!("{foreign}.plist"),
        &plist_document(&foreign, &["/bin/sleep", "600"]),
        Some(&foreign),
    );
    let other_namespace = Namespace::derive(uid(), &fixture.root.join("other"), &fixture.root);
    let other = other_namespace.worker_label(&key("s-2002", "ijkl2345"));
    fixture.plant(
        &format!("{other}.plist"),
        &plist_document(&other, &["/bin/sleep", "600"]),
        Some(&other),
    );
    let malformed = fixture.namespace.worker_label(&key("s-2003", "mnop2345"));
    fixture.plant(&format!("{malformed}.plist"), b"not a plist", None);
    let mismatched = fixture.namespace.worker_label(&key("s-2004", "qrst2345"));
    fixture.plant(
        &format!("{mismatched}.plist"),
        &plist_document(&foreign, &["/bin/sleep", "600"]),
        None,
    );

    wait_for(|| fixture.supervisor.inspect(&own_id), running).await;
    let discovery = fixture
        .supervisor
        .discover_definitions()
        .await
        .expect("discovery succeeds");
    let ids: Vec<&ServiceId> = discovery
        .observations
        .iter()
        .map(|observation| &observation.id)
        .collect();
    assert_eq!(ids, [&own_id]);
    let mut rejected = discovery.rejected.clone();
    rejected.sort();
    let mut expected = vec![format!("{malformed}.plist"), format!("{mismatched}.plist")];
    expected.sort();
    assert_eq!(rejected, expected);
    let captured = support::LogCapture::default();
    let observations = {
        let _capture = captured.install();
        fixture.supervisor.discover().await.expect("discovery")
    };
    assert_eq!(observations.len(), 1);
    let mut warned = captured.rejected_entries();
    warned.sort();
    assert_eq!(
        warned, expected,
        "the trait discovery warns about every rejected definition"
    );

    // Foreign jobs stay loaded; discovery never touches them.
    let domain = format!("gui/{}", uid());
    assert!(launchctl(&["print", &format!("{domain}/{foreign}")]).success());
    assert!(launchctl(&["print", &format!("{domain}/{other}")]).success());

    fixture
        .supervisor
        .retire(&own_id)
        .await
        .expect("worker retires");
    assert!(fixture
        .supervisor
        .discover()
        .await
        .expect("discovery")
        .is_empty());
}

#[tokio::test]
async fn strict_discovery_refuses_only_rejected_definitions_of_its_namespace() {
    let mut fixture = Fixture::new();
    let other_namespace = Namespace::derive(uid(), &fixture.root.join("other"), &fixture.root);
    let other = other_namespace.worker_label(&key("s-2101", "abcd2345"));
    fixture.plant(&format!("{other}.plist"), b"not a plist", None);
    fixture.plant("com.example.unrelated.plist", b"not a plist", None);
    let malformed = fixture.namespace.worker_label(&key("s-2102", "efgh2345"));
    fixture.plant(&format!("{malformed}.plist"), b"not a plist", None);
    let mismatched = fixture.namespace.worker_label(&key("s-2103", "ijkl2345"));
    fixture.plant(
        &format!("{mismatched}.plist"),
        &plist_document(&other, &["/bin/sleep", "600"]),
        None,
    );
    let unsafe_mode = fixture.namespace.worker_label(&key("s-2104", "mnop2345"));
    fixture.plant(
        &format!("{unsafe_mode}.plist"),
        &plist_document(&unsafe_mode, &["/bin/sleep", "600"]),
        None,
    );
    std::fs::set_permissions(
        fixture.definitions.join(format!("{unsafe_mode}.plist")),
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("unsafe definition mode set");

    // A rejected definition of this namespace may belong to a loaded job whose
    // process is never matched, so the destructive discovery refuses it.
    for label in [&malformed, &mismatched, &unsafe_mode] {
        assert!(
            matches!(
                fixture.supervisor.discover_strict().await,
                Err(Error::InvalidData {
                    operation: "discover",
                    ..
                })
            ),
            "{label} must refuse the strict discovery"
        );
        assert!(fixture
            .supervisor
            .discover()
            .await
            .expect("the lenient discovery only warns")
            .is_empty());
        std::fs::remove_file(fixture.definitions.join(format!("{label}.plist")))
            .expect("rejected definition removed");
    }
    // Foreign and other-namespace definitions never refuse it.
    assert!(fixture
        .supervisor
        .discover_strict()
        .await
        .expect("foreign definitions are ignored")
        .is_empty());
}

#[tokio::test]
async fn strict_discovery_holds_a_loaded_worker_whose_definition_is_set_aside() {
    let mut fixture = Fixture::new();
    // No worker was ever registered: the missing directory is an empty registry.
    assert!(!fixture.definitions.exists());
    assert!(fixture
        .supervisor
        .discover_strict()
        .await
        .expect("a missing definitions directory is empty")
        .is_empty());

    // An absent label's set-aside definition runs nothing and stays in place.
    let idle = fixture.namespace.worker_label(&key("s-2201", "abcd2345"));
    let idle_parked = format!(".{idle}.plist.replaced");
    fixture.plant(
        &idle_parked,
        &plist_document(&idle, &["/bin/sleep", "600"]),
        None,
    );
    assert!(fixture
        .supervisor
        .discover_strict()
        .await
        .expect("an absent set-aside worker is not a loaded job")
        .is_empty());
    assert!(fixture.definitions.join(&idle_parked).exists());

    // A crash between setting a loaded job's definition aside and publishing
    // its successor leaves the job loaded without `<label>.plist`.
    let loaded = key("s-2202", "efgh2345");
    let id = loaded.service_id();
    let label = fixture.namespace.worker_label(&loaded);
    fixture.extra_labels.push(label.clone());
    let definition = fixture.worker(&loaded, SLEEPING_WORKER, Duration::from_secs(5));
    fixture
        .supervisor
        .start(&id, &definition)
        .await
        .expect("worker starts");
    wait_for(|| fixture.supervisor.inspect(&id), running).await;
    let path = fixture.definition_path(&loaded);
    let parked = fixture.definitions.join(format!(".{label}.plist.replaced"));
    std::fs::rename(&path, &parked).expect("definition set aside");

    assert!(
        matches!(
            fixture.supervisor.discover_strict().await,
            Err(Error::Race {
                operation: "discover"
            })
        ),
        "a loaded set-aside worker must hold the strict discovery"
    );
    assert!(fixture
        .supervisor
        .discover()
        .await
        .expect("the lenient discovery omits it")
        .is_empty());
    assert!(
        parked.exists(),
        "discovery never moves a set-aside definition"
    );

    std::fs::rename(&parked, &path).expect("definition put back");
    let observations = fixture
        .supervisor
        .discover_strict()
        .await
        .expect("the settled worker is discovered");
    assert_eq!(
        observations
            .iter()
            .map(|observation| &observation.id)
            .collect::<Vec<_>>(),
        [&id]
    );
    fixture
        .supervisor
        .retire(&id)
        .await
        .expect("worker retires");
}

#[tokio::test]
async fn an_absent_domain_is_domain_unavailable() {
    let fixture = Fixture::new();
    let supervisor = LaunchdSupervisor::new(
        fixture.namespace.clone(),
        ABSENT_UID,
        fixture.definitions.clone(),
        fixture.logs.clone(),
        COMMAND_DEADLINE,
    )
    .expect("valid supervisor");
    let key = key("s-3001", "uvwx2345");
    let id = key.service_id();
    // Both supervisors share the namespace and directories, so the fixture's
    // definition names the logs this one expects.
    let definition = fixture.worker(&key, SLEEPING_WORKER, Duration::from_secs(5));
    let domain = format!("gui/{ABSENT_UID}");
    assert!(matches!(
        supervisor.start(&id, &definition).await,
        Err(Error::DomainUnavailable { domain: found }) if found == domain
    ));
    assert!(!fixture.definition_path(&key).exists());
    assert!(matches!(
        supervisor.inspect(&id).await,
        Err(Error::DomainUnavailable { .. })
    ));
    assert!(matches!(
        supervisor.retire(&id).await,
        Err(Error::DomainUnavailable { .. })
    ));
}

#[tokio::test]
async fn exit_timeout_ends_a_term_ignoring_process_group() {
    let fixture = Fixture::new();
    let key = key("s-4001", "yzab2345");
    let id = key.service_id();
    let exit_timeout = Duration::from_secs(2);
    let definition = fixture.worker(&key, STUBBORN_WORKER, exit_timeout);
    fixture
        .supervisor
        .start(&id, &definition)
        .await
        .expect("worker starts");
    let main = wait_for(|| fixture.supervisor.inspect(&id), running)
        .await
        .process
        .expect("running worker has a process");
    let inspector = HostInspector::new();
    let deadline = Instant::now() + SPAWN_WAIT;
    let child = loop {
        let children = inspector.descendants(main.pid).expect("descendants");
        if let Some(child) = children.first() {
            assert_eq!(
                child.pgid, main.pid,
                "the child shares the job's process group"
            );
            break child.identity();
        }
        assert!(Instant::now() < deadline, "worker never spawned its child");
        tokio::time::sleep(POLL).await;
    };

    let started = Instant::now();
    fixture
        .supervisor
        .retire(&id)
        .await
        .expect("worker retires");
    let elapsed = started.elapsed();
    wait_gone(&[main, child], started + exit_timeout + ABSENCE_MARGIN).await;
    // `SIGTERM` is ignored, so only the `ExitTimeOut` `SIGKILL` ends the main
    // process; launchd only sends `SIGTERM` to the rest of the group, so the
    // child ends only because retirement kills the captured group.
    assert!(
        elapsed >= exit_timeout.mul_f32(0.75),
        "retirement took {elapsed:?}, shorter than ExitTimeOut"
    );
    let label = fixture.namespace.worker_label(&key);
    assert!(
        !fixture
            .definitions
            .join(format!(".{label}.retirement"))
            .exists(),
        "durable retirement record must be removed after clean retirement"
    );
}

#[tokio::test]
async fn daemon_agent_installs_replaces_and_uninstalls() {
    let fixture = Fixture::new();
    let agents = fixture.root.join("LaunchAgents");
    let daemon = LaunchdDaemon::new(&fixture.namespace, uid(), agents.clone(), COMMAND_DEADLINE)
        .expect("valid daemon manager");
    // The daemon is matched by launchd parentage, executable, and exact argv.
    // A bare `/bin/sleep 600` would also match the foreign jobs a concurrent
    // discovery test loads, so the argv carries this fixture's namespace.
    let definition = |script: &str| {
        JobDefinition::new(JobSpec {
            executable: PathBuf::from("/bin/bash"),
            arguments: vec![
                "-c".to_owned(),
                script.to_owned(),
                "pohunek-test-daemon".to_owned(),
                fixture.namespace.as_str().to_owned(),
            ],
            environment: BTreeMap::new(),
            working_directory: fixture.root.clone(),
            logs: Some(pohunek_platform::supervisor::JobLogs {
                stdout: fixture.root.join("daemon.out.log"),
                stderr: fixture.root.join("daemon.err.log"),
            }),
            start_timeout: Duration::from_secs(10),
            exit_timeout: Duration::from_secs(5),
            restart: RestartPolicy::OnFailure {
                throttle: Duration::from_secs(1),
            },
            open_files: 1_024,
        })
        .expect("valid daemon definition")
    };
    let label = fixture.namespace.daemon_label();
    let _cleanup = Bootout(label.clone());
    let path = agents.join(format!("{label}.plist"));

    let first = definition(SLEEPING_WORKER);
    daemon.install(&first).await.expect("daemon installs");
    let observation = wait_for(|| daemon.inspect(), running).await;
    assert_eq!(observation.definition, Some(first.facts()));
    let first_process = observation.process.expect("running daemon");
    assert!(matches!(
        daemon.install(&first).await,
        Err(Error::AlreadyRegistered(_))
    ));

    let second = definition("/bin/sleep 700 & wait");
    daemon.replace(&second).await.expect("daemon replaced");
    let observation = wait_for(|| daemon.inspect(), running).await;
    assert_eq!(observation.definition, Some(second.facts()));
    let second_process = observation.process.expect("running daemon");
    assert_ne!(second_process, first_process);
    wait_gone(&[first_process], Instant::now() + ABSENCE_MARGIN).await;

    daemon.uninstall().await.expect("daemon uninstalls");
    assert!(matches!(daemon.inspect().await, Err(Error::NotFound(_))));
    assert!(!path.exists(), "agent definition removed");
    wait_gone(&[second_process], Instant::now() + ABSENCE_MARGIN).await;
    daemon.uninstall().await.expect("absent daemon uninstalls");
}

/// A loaded job without a `PATH` of its own runs with the `PATH` launchd gives
/// it, and the reader returns exactly the value that job received.
#[tokio::test]
async fn a_loaded_job_without_a_path_reports_the_path_it_received() {
    let fixture = Fixture::new();
    let agents = fixture.root.join("LaunchAgents");
    let daemon = LaunchdDaemon::new(&fixture.namespace, uid(), agents, COMMAND_DEADLINE)
        .expect("valid daemon manager");
    let label = fixture.namespace.daemon_label();
    let _cleanup = Bootout(label.clone());
    let received = fixture.root.join("received-path");
    // The job records the `PATH` it was started with, and sets none itself.
    let script = format!("printf '%s' \"$PATH\" > '{}'", received.display());
    let definition = JobDefinition::new(JobSpec {
        executable: PathBuf::from("/bin/sh"),
        arguments: vec![
            "-c".to_owned(),
            script,
            "pohunek-test-daemon".to_owned(),
            fixture.namespace.as_str().to_owned(),
        ],
        environment: BTreeMap::new(),
        working_directory: fixture.root.clone(),
        logs: Some(JobLogs {
            stdout: fixture.root.join("path.out.log"),
            stderr: fixture.root.join("path.err.log"),
        }),
        start_timeout: Duration::from_secs(10),
        exit_timeout: Duration::from_secs(5),
        restart: RestartPolicy::OnFailure {
            throttle: Duration::from_secs(1),
        },
        open_files: 1_024,
    })
    .expect("valid daemon definition");
    daemon.install(&definition).await.expect("daemon installs");

    let received_value = wait::wait_until("the job's PATH record", || async {
        std::fs::read_to_string(&received)
            .ok()
            .filter(|text| !text.is_empty())
    })
    .await;
    // The job runs with the domain's `PATH` when one is set, else its own default.
    let sources = job_path_sources(uid(), &label, COMMAND_DEADLINE)
        .await
        .expect("the job's PATH sources are read");
    let resolved = sources
        .domain
        .or(sources.loaded_default)
        .expect("a loaded job reports a PATH");
    assert_eq!(
        resolved, received_value,
        "the reader returns what the job received"
    );
    assert!(!received_value.is_empty(), "the job received a PATH");
}

#[tokio::test]
async fn daemon_replace_without_an_agent_definition_is_not_found() {
    let fixture = Fixture::new();
    let agents = fixture.root.join("LaunchAgents");
    let daemon = LaunchdDaemon::new(&fixture.namespace, uid(), agents.clone(), COMMAND_DEADLINE)
        .expect("valid daemon manager");
    let definition = JobDefinition::new(JobSpec {
        executable: PathBuf::from("/bin/bash"),
        arguments: vec![
            "-c".to_owned(),
            SLEEPING_WORKER.to_owned(),
            "pohunek-test-daemon".to_owned(),
            fixture.namespace.as_str().to_owned(),
        ],
        environment: BTreeMap::new(),
        working_directory: fixture.root.clone(),
        logs: Some(pohunek_platform::supervisor::JobLogs {
            stdout: fixture.root.join("daemon.out.log"),
            stderr: fixture.root.join("daemon.err.log"),
        }),
        start_timeout: Duration::from_secs(10),
        exit_timeout: Duration::from_secs(5),
        restart: RestartPolicy::OnFailure {
            throttle: Duration::from_secs(1),
        },
        open_files: 1_024,
    })
    .expect("valid daemon definition");
    let label = fixture.namespace.daemon_label();
    let _cleanup = Bootout(label.clone());

    let replaced = daemon.replace(&definition).await;
    assert!(matches!(replaced, Err(Error::NotFound(_))), "{replaced:?}");
    assert!(
        !agents.exists(),
        "replace never creates the agents directory"
    );

    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&agents)
        .expect("agents directory");
    let replaced = daemon.replace(&definition).await;
    assert!(matches!(replaced, Err(Error::NotFound(_))), "{replaced:?}");
    assert_eq!(
        std::fs::read_dir(&agents).expect("agents listing").count(),
        0,
        "replace never writes an agent definition"
    );
    assert!(matches!(daemon.inspect().await, Err(Error::NotFound(_))));
}

#[tokio::test]
async fn daemon_replace_resumes_after_a_crash_left_the_agent_set_aside() {
    let fixture = Fixture::new();
    let agents = fixture.root.join("LaunchAgents");
    let daemon = LaunchdDaemon::new(&fixture.namespace, uid(), agents.clone(), COMMAND_DEADLINE)
        .expect("valid daemon manager");
    let definition = |script: &str| {
        JobDefinition::new(JobSpec {
            executable: PathBuf::from("/bin/bash"),
            arguments: vec![
                "-c".to_owned(),
                script.to_owned(),
                "pohunek-test-daemon".to_owned(),
                fixture.namespace.as_str().to_owned(),
            ],
            environment: BTreeMap::new(),
            working_directory: fixture.root.clone(),
            logs: Some(pohunek_platform::supervisor::JobLogs {
                stdout: fixture.root.join("daemon.out.log"),
                stderr: fixture.root.join("daemon.err.log"),
            }),
            start_timeout: Duration::from_secs(10),
            exit_timeout: Duration::from_secs(5),
            restart: RestartPolicy::OnFailure {
                throttle: Duration::from_secs(1),
            },
            open_files: 1_024,
        })
        .expect("valid daemon definition")
    };
    let label = fixture.namespace.daemon_label();
    let _cleanup = Bootout(label.clone());
    let path = agents.join(format!("{label}.plist"));
    // The fixed name `register` sets a replaced definition aside under.
    let parked = agents.join(format!(".{label}.plist.replaced"));
    let listing = || {
        let mut names: Vec<_> = std::fs::read_dir(&agents)
            .expect("agents listing")
            .map(|entry| entry.expect("agent entry").file_name())
            .collect();
        names.sort();
        names
    };

    daemon
        .install(&definition(SLEEPING_WORKER))
        .await
        .expect("daemon installs");
    wait_for(|| daemon.inspect(), running).await;

    // A replacement that crashed after `bootout` and the set-aside leaves the
    // agent stopped with no `<label>.plist`.
    assert!(launchctl(&["bootout", &format!("gui/{}/{label}", uid())]).success());
    std::fs::rename(&path, &parked).expect("agent set aside");
    let second = definition("/bin/sleep 700 & wait");
    daemon.replace(&second).await.expect("replacement resumes");
    let observation = wait_for(|| daemon.inspect(), running).await;
    assert_eq!(observation.definition, Some(second.facts()));
    assert_eq!(
        listing(),
        vec![std::ffi::OsString::from(format!("{label}.plist"))]
    );

    // A crash after publishing leaves both files; the set-aside one is stale.
    std::fs::copy(&path, &parked).expect("stale set-aside copy");
    std::fs::set_permissions(&parked, std::fs::Permissions::from_mode(0o600))
        .expect("private copy");
    let third = definition("/bin/sleep 800 & wait");
    daemon.replace(&third).await.expect("daemon replaced");
    let observation = wait_for(|| daemon.inspect(), running).await;
    assert_eq!(observation.definition, Some(third.facts()));
    assert_eq!(
        listing(),
        vec![std::ffi::OsString::from(format!("{label}.plist"))]
    );

    // Uninstall removes a set-aside definition too, so none survives.
    std::fs::copy(&path, &parked).expect("stale set-aside copy");
    daemon.uninstall().await.expect("daemon uninstalls");
    assert!(listing().is_empty(), "{:?}", listing());
}

/// Boots one label out when dropped.
struct Bootout(String);

impl Drop for Bootout {
    fn drop(&mut self) {
        // Teardown only: an already absent label is the desired state.
        let _status = launchctl(&["bootout", &format!("gui/{}/{}", uid(), self.0)]);
    }
}

#[tokio::test]
async fn retire_refuses_a_job_with_several_matching_processes() {
    let fixture = Fixture::new();
    let key = key("s-5001", "cdef2345");
    let id = key.service_id();
    let definition = fixture.worker(&key, DUPLICATED_WORKER, Duration::from_secs(5));

    fixture
        .supervisor
        .start(&id, &definition)
        .await
        .expect("worker starts");
    let deadline = Instant::now() + SPAWN_WAIT;
    loop {
        match fixture.supervisor.inspect(&id).await {
            Err(Error::InvalidData { .. }) => break,
            Ok(_) | Err(Error::Race { .. }) => {}
            Err(error) => panic!("inspection failed: {error}"),
        }
        assert!(Instant::now() < deadline, "the orphan was never adopted");
        tokio::time::sleep(POLL).await;
    }

    assert!(matches!(
        fixture.supervisor.retire(&id).await,
        Err(Error::InvalidData {
            operation: "retire",
            ..
        })
    ));
    assert!(
        fixture.definition_path(&key).exists(),
        "an ambiguous job keeps its definition"
    );
    // The drop guard boots the label out; launchd then signals the job's
    // process group, which the orphan still belongs to.
}

#[tokio::test]
async fn start_replaces_a_leftover_definition_of_an_absent_label() {
    let mut fixture = Fixture::new();
    let key = key("s-5002", "ghij2345");
    let id = key.service_id();
    let label = fixture.namespace.worker_label(&key);
    pohunek_platform::filesystem::TrustedDir::open_or_create_absolute(&fixture.definitions, 0o700)
        .expect("private definitions directory");
    fixture.plant(
        &format!("{label}.plist"),
        &plist_document(&label, &["/bin/sleep", "600"]),
        None,
    );
    let definition = fixture.worker(&key, SLEEPING_WORKER, Duration::from_secs(5));

    fixture
        .supervisor
        .start(&id, &definition)
        .await
        .expect("worker starts over a leftover definition");
    let observation = wait_for(|| fixture.supervisor.inspect(&id), running).await;
    assert_eq!(observation.definition, Some(definition.facts()));
    let entries: Vec<_> = std::fs::read_dir(&fixture.definitions)
        .expect("definitions listing")
        .map(|entry| entry.expect("definition entry").file_name())
        .collect();
    assert_eq!(
        entries,
        vec![std::ffi::OsString::from(format!("{label}.plist"))]
    );

    fixture
        .supervisor
        .retire(&id)
        .await
        .expect("worker retires");
}

/// Starts a triggered worker and arms its exit watch.
async fn armed_worker(fixture: &Fixture, key: &WorkerKey) -> (ServiceId, ProcessIdentity) {
    let id = key.service_id();
    let definition = fixture.worker(key, TRIGGERED_WORKER, Duration::from_secs(5));
    fixture
        .supervisor
        .start(&id, &definition)
        .await
        .expect("worker starts");
    let observation = wait_for(|| fixture.supervisor.inspect(&id), running).await;
    let process = observation.process.expect("running worker has a process");
    fixture
        .supervisor
        .watch_exit(&id, process)
        .await
        .expect("exit watch arms");
    (id, process)
}

/// Lets a triggered worker exit with `status` and waits until its process is
/// gone.
async fn release_worker(fixture: &Fixture, id: &ServiceId, status: &str) {
    let staged = fixture.root.join("go.staged");
    std::fs::write(&staged, status).expect("trigger staged");
    std::fs::rename(&staged, fixture.root.join("go")).expect("trigger published");
    wait_for(
        || fixture.supervisor.inspect(id),
        |observation| observation.process.is_none(),
    )
    .await;
}

#[tokio::test]
async fn a_worker_that_exits_with_a_status_reports_it_until_retirement() {
    let fixture = Fixture::new();
    let key = key("s-1301", "abcd2356");
    let (id, process) = armed_worker(&fixture, &key).await;

    release_worker(&fixture, &id, "3").await;

    let evidence = fixture
        .supervisor
        .exit_evidence(&id)
        .await
        .expect("evidence readable")
        .expect("a failed exit is evidence");
    assert_eq!(evidence.result(), "exit-code");
    assert_eq!(evidence.exit(), Some(JobExit::Code(3)));
    // The kernel delivers the event once; the decoded result answers every read.
    assert_eq!(
        fixture.supervisor.exit_evidence(&id).await.expect("again"),
        Some(evidence)
    );
    assert_eq!(
        fixture.supervisor.exit_status(&id).await.expect("status"),
        Some(JobExit::Code(3))
    );
    // A second watch for a generation with a record keeps the first record.
    fixture
        .supervisor
        .watch_exit(&id, process)
        .await
        .expect("a second watch is a no-op");
    assert_eq!(
        fixture.supervisor.exit_status(&id).await.expect("kept"),
        Some(JobExit::Code(3))
    );

    fixture
        .supervisor
        .retire(&id)
        .await
        .expect("worker retires");
    assert!(matches!(
        fixture.supervisor.exit_evidence(&id).await,
        Err(Error::NotFound(missing)) if missing == id
    ));
    assert!(matches!(
        fixture.supervisor.exit_status(&id).await,
        Err(Error::NotFound(missing)) if missing == id
    ));
    // The process is gone: arming a watch on it is a race, never an exit.
    assert!(matches!(
        fixture.supervisor.watch_exit(&id, process).await,
        Err(Error::Race { .. })
    ));
}

#[tokio::test]
async fn a_killed_worker_reports_the_signal() {
    let fixture = Fixture::new();
    let key = key("s-1302", "abcd2352");
    let (id, process) = armed_worker(&fixture, &key).await;

    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(process.pid).expect("pid fits")),
        nix::sys::signal::Signal::SIGKILL,
    )
    .expect("worker killed");
    wait_for(
        || fixture.supervisor.inspect(&id),
        |observation| observation.process.is_none(),
    )
    .await;

    let evidence = fixture
        .supervisor
        .exit_evidence(&id)
        .await
        .expect("evidence readable")
        .expect("a signal is evidence");
    assert_eq!(evidence.result(), "signal");
    assert_eq!(evidence.exit(), Some(JobExit::Signal(9)));
    assert_eq!(
        fixture.supervisor.exit_status(&id).await.expect("status"),
        Some(JobExit::Signal(9))
    );
}

#[tokio::test]
async fn a_clean_exit_and_an_unwatched_worker_leave_no_evidence() {
    let fixture = Fixture::new();
    let clean = key("s-1303", "abcd2353");
    let (clean_id, _) = armed_worker(&fixture, &clean).await;
    release_worker(&fixture, &clean_id, "0").await;

    assert_eq!(
        fixture
            .supervisor
            .exit_evidence(&clean_id)
            .await
            .expect("evidence readable"),
        None,
        "a clean end is no evidence"
    );
    assert_eq!(
        fixture
            .supervisor
            .exit_status(&clean_id)
            .await
            .expect("status"),
        Some(JobExit::Code(0))
    );

    // A job whose watch was never armed has no record, running or not.
    let unwatched = key("s-1304", "abcd2354");
    let unwatched_id = unwatched.service_id();
    let definition = fixture.worker(&unwatched, SLEEPING_WORKER, Duration::from_secs(5));
    fixture
        .supervisor
        .start(&unwatched_id, &definition)
        .await
        .expect("worker starts");
    let observation = wait_for(|| fixture.supervisor.inspect(&unwatched_id), running).await;
    let process = observation.process.expect("running worker has a process");
    assert_eq!(
        fixture
            .supervisor
            .exit_evidence(&unwatched_id)
            .await
            .expect("evidence readable"),
        None
    );

    // A process whose identity changed is refused, and leaves no record.
    let substituted = ProcessIdentity {
        pid: process.pid,
        start_identity: StartIdentity::new(process.start_identity.get().wrapping_add(1)),
    };
    assert!(matches!(
        fixture
            .supervisor
            .watch_exit(&unwatched_id, substituted)
            .await,
        Err(Error::Race { .. })
    ));
    assert_eq!(
        fixture
            .supervisor
            .exit_status(&unwatched_id)
            .await
            .expect("status"),
        None
    );

    // An unregistered generation is not found.
    let absent = key("s-1305", "abcd2355").service_id();
    assert!(matches!(
        fixture.supervisor.exit_evidence(&absent).await,
        Err(Error::NotFound(missing)) if missing == absent
    ));
}
